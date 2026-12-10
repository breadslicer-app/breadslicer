/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Per-window driver for the Slice action.
//!
//! The Slice button snapshots the scene and the chosen inputs on the UI thread,
//! then runs the projection and the slicing engine on a worker thread so the
//! event loop stays responsive. Progress is published through shared atomics
//! that a `slint::Timer` polls into the modal; the finished result is deposited
//! into a slot and picked up on the UI thread via `invoke_slice_finished`. A
//! `CancelToken` lets the modal's Cancel button stop the run between layers.
//!
//! The window's `slicing-in-progress` property is the single gate: the button
//! is disabled while it is set, and it is cleared on every exit path
//! (completion, cancellation, error, worker panic). The worker wraps its body
//! in `catch_unwind` so a panic still deposits a result and the modal always
//! closes.
//!
//! Right after the engine finishes, the worker reviews the models' stacks
//! (`crate::review`, #90) before merging them, and the findings travel to
//! the Review card with the slice. The review is part of the run: the
//! progress bar counts its layers, and Cancel stops it. A review that fails
//! leaves the slice as it is.
//!
//! The cavities marked to fill in the Review card (#132) travel with the run:
//! the worker cuts them on the run's schedule, reviews them as model and
//! merges them into the plate, so the preview, the printer file and its
//! estimates all cure them. A Slice press with fills to change re-slices
//! even when nothing else changed. What the review takes off the layers by
//! itself (#432) is cut from the model leaves and the fills and merged with
//! them, which removes it from all three. So do the small islands the
//! person chose to delete (#462): they travel with the run as decisions, and
//! a Slice press with deletions to change re-slices too.
//!
//! A slice the slicer refuses for meshes that are not closed offers Repair on
//! its card (#407): the Repair driver repairs those objects only and, once they
//! slice, starts the slice again without asking to overwrite, since the
//! person already asked for it. A slice started that way that is refused
//! again offers no Repair, so nothing loops.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bread_review::{CavityFill, fill_stack};
use sc_print_glue::{
    PlateContours, SlicingParams, SupportOwners, slice_input_fingerprint, slice_plate,
};
use sc_print_primitives::{
    AaLevel, AdaptiveLayers, MaterialId, PositiveFiniteMm, PrinterId, ScaleCompensation,
};
use sc_scene::{NodeId, Scene};
use sc_sl1cer::error::{InvalidLeafGeometry, LeafValidationFailure, SliceSceneError};
use sc_sl1cer::{CancelToken, SliceProgress};
use slint::ComponentHandle;

use crate::MainWindow;
use crate::error_dialog::{DialogManager, ErrorTexts};
use crate::i18n::ctr;
use crate::mesh_loader::panic_message;
use crate::preferences_bus::PreferencesBus;
use crate::print_selection::PrintDefaults;
use crate::repair_report::object_names_by_leaf;
use crate::repair_run::RepairRun;
use crate::review::{ReviewOutcome, SupportSet, erased_stack, review_slices_deleting};
use crate::review_panel::ReviewPanel;
use crate::scene_document::{SceneDocument, SceneEvent, SceneRevision};
use crate::slice_projection::{SliceFailure, current_layer_values, load_selected_profiles};
use crate::slice_result::{
    LayerValues, ReSliceDecision, SliceParams, SliceResult, decide_re_slice, layers_changed,
};
use crate::support_persist;

/// Cadence of the UI-side progress poll while a slice is in flight.
const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What the "already up to date" hint says: the slice is current, and the
/// anti-aliasing an export draws with (#809).
fn up_to_date_text(aa: AaLevel) -> String {
    match aa {
        AaLevel::Off => {
            ctr!("SlicePanel", "Slice is up to date. Anti-aliasing is off.").to_string()
        }
        level => ctr!(
            "SlicePanel",
            "Slice is up to date. Anti-aliasing x{} is applied when you export.",
            level.factor()
        )
        .to_string(),
    }
}

/// How long the "already up to date" hint stays up after an unchanged Slice
/// press before it fades back out.
const UP_TO_DATE_HINT_DURATION: Duration = Duration::from_secs(10);

/// How often the Supports tab looks whether its forces need measuring again
/// (#245).
const FORCES_POLL: Duration = Duration::from_millis(400);

/// How long the scene stands still in the Supports tab before its forces are
/// measured on their own (#245): a hand edit after another does not slice
/// in between.
const FORCES_SETTLE: Duration = Duration::from_millis(1500);

/// Shared completed/total layer counters: the worker writes them, the UI polls
/// them into the modal. Both count plate layers, not the engine's layer-slices
/// (one per leaf and layer, #355), so the modal's total is the layer count the
/// Result card shows. `completed` climbs monotonically (`fetch_max`); `total`
/// is the run's fixed denominator. `reviewing` is raised once every layer is
/// cut, and then `completed` starts over, counting the layers checked (#432).
#[derive(Default)]
struct SliceProgressCell {
    completed: AtomicU32,
    total: AtomicU32,
    reviewing: AtomicBool,
}

impl SliceProgressCell {
    /// Publishes an engine report in plate layers. Reports arrive out of
    /// order from the layer tasks, so `completed` only ever rises.
    fn record(&self, progress: SliceProgress) {
        self.completed
            .fetch_max(progress.layers_completed() as u32, Ordering::Relaxed);
        self.total.store(progress.layers as u32, Ordering::Relaxed);
    }

    /// Starts counting the layers the review checks.
    fn start_review(&self) {
        self.completed.store(0, Ordering::Relaxed);
        self.reviewing.store(true, Ordering::Relaxed);
    }

    /// Publishes `done` layers checked. They arrive out of order from the
    /// layer tasks, so the count only ever rises.
    fn record_review(&self, done: usize) {
        self.completed.fetch_max(done as u32, Ordering::Relaxed);
    }
}

/// A completed slice, already merged, fingerprinted and reviewed on the worker
/// thread so the event loop never does that work.
struct CompletedSlice {
    contours: PlateContours,
    token: String,
    review: ReviewOutcome,
    /// The values the run's profiles resolved to (#280).
    layers: Option<LayerValues>,
    /// The leaves sliced from a repaired copy of their mesh (#610).
    repaired: Vec<NodeId>,
}

/// The worker's finished payload, past the engine's raw per-leaf output: a
/// completed, merged, fingerprinted slice, or a cancellation. The slice is
/// boxed so a cancellation does not carry its size; one allocation per run.
enum SliceRunOutcome {
    Completed(Box<CompletedSlice>),
    Cancelled,
}

type SliceSlot = Arc<Mutex<Option<Result<SliceRunOutcome, SliceFailure>>>>;

/// What asked for a slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SliceTrigger {
    /// The Slice button.
    Button,
    /// The Review card's Fix All, which promised a new slice (#156).
    FixAll,
    /// A Repair asked for from the card of a refused slice (#407).
    Repair,
    /// Analyze islands, from the Supports tab (#525).
    Islands,
    /// The analysis again, after the Repair it made on its own when the
    /// slicer refused a mesh (#526).
    IslandsRepaired,
    /// Export every plate, slicing each in turn (#549).
    EveryPlate,
    /// The forces of the Supports tab, measured on their own once the scene
    /// stands still (#245): quiet, and given way to any other slice.
    Forces,
}

impl SliceTrigger {
    /// Whether the person already asked for this slice, so a held one is
    /// replaced without asking.
    fn asked_for(self) -> bool {
        matches!(
            self,
            Self::FixAll
                | Self::Repair
                | Self::Islands
                | Self::IslandsRepaired
                | Self::EveryPlate
                | Self::Forces
        )
    }

    /// Whether the slice analyzes the islands for the Supports tab.
    fn for_islands(self) -> bool {
        matches!(self, Self::Islands | Self::IslandsRepaired)
    }
}

/// Told whether the slice in flight landed (#549).
type Landed = Box<dyn FnOnce(bool)>;

/// The slices of the plates not held now, with their reviews, for this many
/// plates (#547).
type KeptSlices = (u32, HashMap<u32, (SliceResult, ReviewOutcome)>);

pub(crate) struct SliceRun {
    ui: slint::Weak<MainWindow>,
    bus: Rc<PreferencesBus>,
    document: Rc<SceneDocument>,
    dialogs: Rc<DialogManager>,
    // The Review card, which receives each completed slice's findings.
    review: Rc<ReviewPanel>,
    // Repairs the objects a refused slice names (#407).
    repair: Rc<RepairRun>,
    // The viewport, whose plates a slice of one of several is cut from
    // (#547).
    ctrl: Rc<crate::viewport::ViewportController>,
    // What asked for the slice in flight.
    trigger: Cell<SliceTrigger>,
    // Whether the islands analysis in flight was started by Generate, which
    // goes on to support every island once it lands (#606).
    islands_after: Cell<bool>,
    // Whether the slice about to start runs without the modal (#606): the
    // ones Generate's islands step makes.
    quiet: Cell<bool>,
    progress: Arc<SliceProgressCell>,
    slot: SliceSlot,
    // The current run's cancel token, so the modal's Cancel can trip it. `None`
    // when no slice is in flight.
    cancel: RefCell<Option<CancelToken>>,
    // Inputs of the in-flight run, captured at launch so the finished handler
    // can record them alongside the produced contours. `None` when no slice is
    // in flight.
    pending_params: RefCell<Option<SliceParams>>,
    // The ids of the Review card's fills the in-flight run cures, for the
    // card once it lands.
    pending_fills: RefCell<Vec<u64>>,
    // The islands the in-flight run deletes (#462), for the card once it
    // lands.
    pending_deletes: RefCell<Vec<crate::review_marks::FindingKey>>,
    // Poll timer driving the modal's progress readout. Behind an `Rc` so its
    // own callback can stop it through a `Weak` without a cycle.
    poll_timer: Rc<slint::Timer>,
    // Told when the slice in flight lands, or fails (#549): whether the
    // document now holds it.
    landed: RefCell<Option<Landed>>,
    // Slicing every plate in turn (#547).
    every_plate: Cell<bool>,
    // The slices of the plates not held now, with their reviews (#547):
    // making a plate the active one again brings its slice back while
    // nothing on it changed. For this many plates.
    plate_slices: RefCell<KeptSlices>,
    // Follows the plates, to bring a plate's slice back.
    plates_watch: RefCell<Option<crate::scene_document::SceneSubscription>>,
    // Single-shot timer that lowers the "already up to date" hint after a
    // delay. Restarted on each unchanged press so repeated presses keep it
    // visible; stopped when a real slice starts.
    tooltip_timer: Rc<slint::Timer>,
    // Looks whether the Supports tab's forces need measuring (#245), and
    // whether a Slice press that waited can go (#750).
    forces_timer: slint::Timer,
    // The Slice button pressed while the supports were being made, or a
    // quiet run held the slicer (#750): it slices once they are done.
    press_waits: Cell<bool>,
    // The scene and plate the Supports tab has stood still on, since when.
    forces_still: Cell<Option<(SceneRevision, u32, std::time::Instant)>>,
    // The scene and plate last measured on their own: a slice that fails is
    // not tried again on the same scene.
    forces_tried: Cell<Option<(SceneRevision, u32)>>,
    // The scene the quiet slice in flight was cut from.
    forces_launched: Cell<Option<SceneRevision>>,
    // A slice asked for while the quiet one ran (#245): it is cancelled and
    // this one starts once it lands, quiet or not.
    after_forces: Cell<Option<(SliceTrigger, bool)>>,
}

impl SliceRun {
    /// Wires the Slice / Cancel / finished callbacks and returns the driver,
    /// which the caller keeps alive for the window's lifetime.
    pub(crate) fn install(
        ui: &MainWindow,
        bus: Rc<PreferencesBus>,
        document: Rc<SceneDocument>,
        dialogs: Rc<DialogManager>,
        review: Rc<ReviewPanel>,
        repair: Rc<RepairRun>,
        ctrl: Rc<crate::viewport::ViewportController>,
    ) -> Rc<Self> {
        let run = Rc::new(Self {
            ui: ui.as_weak(),
            bus,
            document,
            dialogs,
            review,
            repair,
            ctrl,
            trigger: Cell::new(SliceTrigger::Button),
            islands_after: Cell::new(false),
            quiet: Cell::new(false),
            progress: Arc::new(SliceProgressCell::default()),
            slot: Arc::new(Mutex::new(None)),
            cancel: RefCell::new(None),
            pending_params: RefCell::new(None),
            pending_fills: RefCell::new(Vec::new()),
            pending_deletes: RefCell::new(Vec::new()),
            poll_timer: Rc::new(slint::Timer::default()),
            landed: RefCell::new(None),
            every_plate: Cell::new(false),
            plate_slices: RefCell::new((1, HashMap::new())),
            plates_watch: RefCell::new(None),
            tooltip_timer: Rc::new(slint::Timer::default()),
            forces_timer: slint::Timer::default(),
            press_waits: Cell::new(false),
            forces_still: Cell::new(None),
            forces_tried: Cell::new(None),
            forces_launched: Cell::new(None),
            after_forces: Cell::new(None),
        });
        {
            // The forces of the Supports tab, measured on their own (#245).
            let weak = Rc::downgrade(&run);
            run.forces_timer
                .start(slint::TimerMode::Repeated, FORCES_POLL, move || {
                    if let Some(run) = weak.upgrade() {
                        run.forces_tick();
                    }
                });
        }
        {
            let run = run.clone();
            ui.on_slice_requested(move || run.start());
        }
        {
            // Fix All (#156) slices again on its own: no overwrite to confirm.
            let weak = Rc::downgrade(&run);
            run.review.set_reslice(move || {
                weak.upgrade().is_some_and(|run| {
                    // The islands Generate supports slice again quietly (#606).
                    run.quiet.set(run.review.runs_quietly());
                    let started = run.start_with(SliceTrigger::FixAll);
                    run.quiet.set(false);
                    started
                })
            });
        }
        {
            // Generate finds the islands it left and supports them (#606).
            let weak = Rc::downgrade(&run);
            run.review.supports().set_after_generate(move || {
                weak.upgrade()
                    .is_some_and(|run| run.islands_after_generate())
            });
        }
        {
            let weak = Rc::downgrade(&run);
            ui.on_support_islands_analyze_requested(move || {
                if let Some(run) = weak.upgrade() {
                    run.start_with(SliceTrigger::Islands);
                }
            });
        }
        {
            let run = run.clone();
            ui.on_slice_cancel_requested(move || run.cancel());
        }
        {
            let run = run.clone();
            ui.on_slice_finished(move || run.finish());
        }
        {
            let weak = Rc::downgrade(&run);
            ui.on_slice_every_plate_requested(move || {
                if let Some(run) = weak.upgrade() {
                    run.slice_every_plate();
                }
            });
        }
        {
            // Another plate made active brings its slice back (#547).
            let weak = Rc::downgrade(&run);
            let watch = run.document.subscribe(move |event| {
                let Some(run) = weak.upgrade() else {
                    return;
                };
                match event {
                    SceneEvent::PlatesChanged => {
                        run.bring_back_plate_slice();
                    }
                    SceneEvent::Installed | SceneEvent::Cleared => {
                        run.plate_slices.borrow_mut().1.clear();
                    }
                    _ => {}
                }
            });
            *run.plate_slices_watch() = Some(watch);
        }
        run
    }

    fn plate_slices_watch(
        &self,
    ) -> std::cell::RefMut<'_, Option<crate::scene_document::SceneSubscription>> {
        self.plates_watch.borrow_mut()
    }

    /// Keeps the slice held now, with its review, aside for its plate while
    /// another plate's is held (#547).
    fn keep_held_slice(&self) {
        let (Some(held), Some(outcome)) = (self.document.held_slice(), self.review.held_outcome())
        else {
            return;
        };
        let count = self.document.plates().count();
        let mut kept = self.plate_slices.borrow_mut();
        if kept.0 != count {
            *kept = (count, HashMap::new());
        }
        kept.1.insert(held.params.plate, (held, outcome));
    }

    /// Brings back the slice of the plate to slice now, kept aside, when
    /// nothing on that plate changed since and the profiles in force still
    /// give it (#547). Says whether it did.
    fn bring_back_plate_slice(&self) -> bool {
        let Some(ui) = self.ui.upgrade() else {
            return false;
        };
        let plates = self.document.plates();
        if plates.count() < 2 || ui.get_slicing_in_progress() || self.review.fixing() {
            return false;
        }
        let plate = self.document.slice_plate();
        if self
            .document
            .slice_params()
            .is_some_and(|held| held.plate == plate)
        {
            return false;
        }
        let Some((kept, outcome)) = ({
            let mut kept = self.plate_slices.borrow_mut();
            if kept.0 != plates.count() {
                *kept = (plates.count(), HashMap::new());
            }
            kept.1.remove(&plate)
        }) else {
            return false;
        };
        let snapshot = self.bus.snapshot();
        let selection = self
            .document
            .print_selection()
            .in_force(&PrintDefaults::from(&snapshot));
        let current = SliceParams::for_selection(
            &selection,
            snapshot.aa_level,
            self.document.scene_revision(),
            self.document.print_format(),
        )
        .map(|params| SliceParams { plate, ..params });
        let still = kept.params.plate_key.is_some()
            && self.document.plate_key(plate) == kept.params.plate_key
            && current.as_ref().is_some_and(|current| {
                decide_re_slice(
                    Some(&kept.params),
                    current,
                    false,
                    layers_changed(kept.layers, current_layer_values(current)),
                ) == ReSliceDecision::Unchanged
            });
        if !still {
            return false;
        }
        self.keep_held_slice();
        let layer_count = kept.contours.schedule().total_layers();
        let replaced = self.document.set_slice_result(kept);
        self.review.slice_replaced(replaced);
        ui.set_slice_layer_count(layer_count as i32);
        ui.set_selected_layer_index(layer_count.saturating_sub(1) as f32);
        // Its review again, asking nothing.
        self.review.slice_started(false, true);
        self.review.show(outcome);
        crate::breadcrumbs::note(&format!("slice: plate {plate}'s slice brought back"));
        true
    }

    /// Handles a Slice press. Resolves the inputs in force, then decides
    /// against the held result: a first slice or a changed input launches the
    /// run (a change first confirms the overwrite); an unchanged press does
    /// nothing. A no-op while a slice is already in flight; an error dialog
    /// when no printer or no resin is in force (the button gates both, but the
    /// checks keep the path safe).
    fn start(self: &Rc<Self>) {
        self.start_with(SliceTrigger::Button);
    }

    /// [`start`](Self::start), for what `trigger` says: a slice the person
    /// already asked for (Fix All, or a Repair from a refused slice's card)
    /// launches on a changed input without asking to overwrite the held one.
    /// Returns whether a slice started.
    /// After Generate (#606): the islands analysis, whose review goes on to
    /// support every island. Without a printer and a resin there is no
    /// slice to analyze, and Generate says nothing more. Tells whether the
    /// analysis started.
    fn islands_after_generate(self: &Rc<Self>) -> bool {
        let snapshot = self.bus.snapshot();
        let selection = self
            .document
            .print_selection()
            .in_force(&PrintDefaults::from(&snapshot));
        if SliceParams::for_selection(
            &selection,
            snapshot.aa_level,
            self.document.scene_revision(),
            self.document.print_format(),
        )
        .is_none()
        {
            return false;
        }
        crate::breadcrumbs::note("slice: the islands after Generate");
        self.quiet.set(true);
        let started = self.start_with(SliceTrigger::Islands);
        self.islands_after.set(started);
        self.quiet.set(false);
        started
    }

    fn start_with(self: &Rc<Self>, trigger: SliceTrigger) -> bool {
        let Some(ui) = self.ui.upgrade() else {
            return false;
        };
        // The quiet slice of the forces gives way to any other (#245).
        if ui.get_slicing_in_progress()
            && self.trigger.get() == SliceTrigger::Forces
            && trigger != SliceTrigger::Forces
        {
            self.cancel();
            self.after_forces.set(Some((trigger, self.quiet.get())));
            return true;
        }
        // The Slice button while supports are being made, or while a quiet
        // run (the islands after Generate, Fix All) holds the slicer: it
        // slices once they are done, and says so (#750).
        if trigger == SliceTrigger::Button && self.press_must_wait(&ui) {
            if !self.press_waits.replace(true) {
                crate::breadcrumbs::note("slice: the press waits for the supports");
            }
            ui.set_status_notice(ctr!(
                "Workspace",
                "Slicing starts as soon as the supports are ready."
            ));
            return true;
        }
        // While Fix All runs, the Slice button and a Repair wait: the slices
        // of its passes come from the run itself (#390, #163).
        if ui.get_slicing_in_progress() || (trigger != SliceTrigger::FixAll && self.review.fixing())
        {
            return false;
        }
        let snapshot = self.bus.snapshot();
        let selection = self
            .document
            .print_selection()
            .in_force(&PrintDefaults::from(&snapshot));
        let Some(mut current) = SliceParams::for_selection(
            &selection,
            snapshot.aa_level,
            self.document.scene_revision(),
            self.document.print_format(),
        ) else {
            if trigger != SliceTrigger::Forces {
                self.dialogs.show_error(missing_selection_texts);
            }
            return false;
        };

        current.plate = self.document.slice_plate();
        // What sticks out of the plate would not print whole: no slice of it
        // to export, and Arrange all puts it back (#628).
        if matches!(trigger, SliceTrigger::Button | SliceTrigger::EveryPlate)
            && (self.tell_parts_past_plate(current.plate)
                || self.tell_parts_on_dead_zones(current.plate))
        {
            return false;
        }
        // The plate's own slice, kept aside, while still current (#547).
        if self.bring_back_plate_slice() {
            if trigger != SliceTrigger::Forces {
                self.show_up_to_date_hint(current.aa_level);
            }
            return false;
        }
        let held = self.document.slice_params();
        let geometry_changed = held.as_ref().is_some() && self.document.held_slice_changed();
        // A profile edited in place keeps its id: read what it resolves to now.
        let layers_changed = held.is_some()
            && layers_changed(
                self.document.slice_layer_values(),
                current_layer_values(&current),
            );
        match decide_re_slice(held.as_ref(), &current, geometry_changed, layers_changed) {
            ReSliceDecision::FirstSlice => self.launch(current, trigger),
            // Fills to add or drop: the scene is the same, the slice is not.
            ReSliceDecision::Unchanged if self.review.fills_pending() => {
                self.launch(current, trigger)
            }
            // Islands to delete or bring back (#462): the same.
            ReSliceDecision::Unchanged if self.review.deletes_pending() => {
                self.launch(current, trigger)
            }
            ReSliceDecision::Unchanged if trigger == SliceTrigger::Forces => false,
            // The held slice already shows the islands: their marks again.
            ReSliceDecision::Unchanged if trigger.for_islands() => {
                self.review.publish_islands();
                false
            }
            ReSliceDecision::Unchanged => {
                // The held slice already matches the inputs; nothing to
                // recompute. Surface the transient "up to date" hint.
                self.show_up_to_date_hint(current.aa_level);
                false
            }
            ReSliceDecision::Changed if trigger.asked_for() => self.launch(current, trigger),
            // Another plate's slice is held: it is kept aside, nothing to
            // overwrite (#547).
            ReSliceDecision::Changed if held.as_ref().is_some_and(|h| h.plate != current.plate) => {
                self.launch(current, trigger)
            }
            ReSliceDecision::Changed => {
                let this = self.clone();
                self.dialogs.show_slice_overwrite_confirm(move || {
                    this.launch(current, trigger);
                });
                false
            }
        }
    }

    /// Whether something on plate `plate` sticks out of it (past its edge,
    /// or above the printer's height; a raft's edge does not count), and
    /// when it does, the card that names it and offers Arrange all.
    fn tell_parts_past_plate(&self, plate: u32) -> bool {
        let volume = self.ctrl.build_volume();
        let plates = self.document.plates();
        let sessions = self.document.support_sessions();
        let hidden = self.document.hidden_leaves();
        let past = self
            .document
            .with_scene(|spatial| {
                let past = crate::support_edges::past_on(
                    spatial,
                    &volume,
                    plates,
                    &|leaf| support_persist::model_of(&sessions, leaf),
                    support_persist::raft_top_mm(spatial, &sessions),
                    Some(plate),
                    crate::support_edges::Reach::Everything,
                );
                let names = object_names_by_leaf(spatial.graph());
                past.iter()
                    // A hidden model is not sliced (#16).
                    .filter(|id| !hidden.contains(id))
                    .map(|id| names.get(id).cloned().unwrap_or_default())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        if past.is_empty() {
            return false;
        }
        crate::breadcrumbs::note(&format!("slice: {} past the plate, refused", past.len()));
        let count = past.len();
        let details = past.join("\n");
        let ui = self.ui.clone();
        self.dialogs.show_error_with_action(
            move || ErrorTexts {
                heading: ctr!("SliceDialog", "Models past the plate"),
                context: None,
                message: ctr!(
                    "SliceDialog",
                    "{} model(s) or their supports reach past the plate and would not print whole. Press Arrange all to put everything on the plate, then slice.",
                    count
                ),
                details: details.as_str().into(),
            },
            || ctr!("SliceDialog", "Arrange all"),
            move || arrange_all_from_slice(&ui),
        );
        true
    }

    /// Whether something on plate `plate` stands over a dead zone of the
    /// printer's screen (#783), and when it does, the card that names it
    /// and offers Arrange all, which keeps away from the zones.
    fn tell_parts_on_dead_zones(&self, plate: u32) -> bool {
        let zones = self.ctrl.dead_zones();
        if zones.is_empty() {
            return false;
        }
        let volume = self.ctrl.build_volume();
        let plates = self.document.plates();
        let sessions = self.document.support_sessions();
        let hidden = self.document.hidden_leaves();
        let on = self
            .document
            .with_scene(|spatial| {
                let on = crate::dead_zones::standing_on(
                    spatial,
                    &volume,
                    plates,
                    &|leaf| support_persist::model_of(&sessions, leaf),
                    plate,
                    &zones,
                );
                let names = object_names_by_leaf(spatial.graph());
                on.iter()
                    .filter(|id| !hidden.contains(id))
                    .map(|id| names.get(id).cloned().unwrap_or_default())
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default();
        if on.is_empty() {
            return false;
        }
        crate::breadcrumbs::note(&format!("slice: {} on a dead zone, refused", on.len()));
        let count = on.len();
        let details = on.join("\n");
        let ui = self.ui.clone();
        self.dialogs.show_error_with_action(
            move || ErrorTexts {
                heading: ctr!("SliceDialog", "Models on a dead zone"),
                context: None,
                message: ctr!(
                    "SliceDialog",
                    "{} model(s), their supports or rafts stand on a dead zone of the screen, where nothing cures. Press Arrange all to move them off, then slice.",
                    count
                ),
                details: details.as_str().into(),
            },
            || ctr!("SliceDialog", "Arrange all"),
            move || arrange_all_from_slice(&ui),
        );
        true
    }

    /// Slices the active plate for every plate's slice or export (#547,
    /// #549), and tells `then` what came of it: once the slice lands, or at
    /// once when none was needed or could start.
    pub(crate) fn slice_then(self: &Rc<Self>, then: impl FnOnce(PlateSliced) + 'static) {
        type Then = Box<dyn FnOnce(PlateSliced)>;
        let then: Rc<RefCell<Option<Then>>> = Rc::new(RefCell::new(Some(Box::new(then))));
        let on_land = then.clone();
        *self.landed.borrow_mut() = Some(Box::new(move |landed| {
            if let Some(then) = on_land.borrow_mut().take() {
                then(if landed {
                    PlateSliced::Sliced
                } else {
                    PlateSliced::Failed
                });
            }
        }));
        if self.start_with(SliceTrigger::EveryPlate) {
            return;
        }
        // No slice started: none was needed, or one could not start.
        self.landed.borrow_mut().take();
        let current = self.document.slice_params().is_some_and(|held| {
            held.plate == self.document.slice_plate() && !self.document.held_slice_changed()
        });
        if let Some(then) = then.borrow_mut().take() {
            then(if current {
                PlateSliced::UpToDate
            } else {
                PlateSliced::Failed
            });
        }
    }

    /// Slices each plate with models on it in turn (#547), those already up
    /// to date left as they are, and says which it sliced and which were.
    pub(crate) fn slice_every_plate(self: &Rc<Self>) {
        if self.every_plate.get() {
            return;
        }
        let plates = self.ctrl.plates_in_use();
        if plates.is_empty() {
            return;
        }
        self.every_plate.set(true);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_slice_every_plate_note(Default::default());
        }
        let run = self.clone();
        let spawned = slint::spawn_local(async move {
            let document = run.document.clone();
            let back_to = document.plates().active();
            let names = document.plate_names();
            let name = |plate: u32| names.get(plate as usize).cloned().unwrap_or_default();
            let mut sliced = Vec::new();
            let mut current = Vec::new();
            let mut failed = Vec::new();
            for plate in plates {
                document.set_active_plate(plate);
                let (tx, rx) = futures_channel::oneshot::channel();
                run.slice_then(move |outcome| {
                    let _ = tx.send(outcome);
                });
                match rx.await.unwrap_or(PlateSliced::Failed) {
                    PlateSliced::Sliced => sliced.push(name(plate)),
                    PlateSliced::UpToDate => current.push(name(plate)),
                    PlateSliced::Failed => {
                        // The slice said why, or was cancelled.
                        failed.push(name(plate));
                        break;
                    }
                }
            }
            document.set_active_plate(back_to);
            run.every_plate.set(false);
            let mut lines = Vec::new();
            if !current.is_empty() {
                lines.push(ctr!("SliceDialog", "{}: up to date", current.join(" - ")).to_string());
            }
            if !sliced.is_empty() {
                lines.push(ctr!("SliceDialog", "{}: sliced", sliced.join(" - ")).to_string());
            }
            if !failed.is_empty() {
                lines.push(ctr!("SliceDialog", "{}: not sliced", failed.join(" - ")).to_string());
            }
            crate::breadcrumbs::note(&format!("slice: every plate, {}", lines.join("; ")));
            // In the Slice card, under its button: no card to close.
            if let Some(ui) = run.ui.upgrade() {
                ui.set_slice_every_plate_note(lines.join("\n").into());
            }
        });
        if let Err(err) = spawned {
            self.every_plate.set(false);
            eprintln!("Failed to spawn the every-plate slice: {err}");
        }
    }

    /// Tells whoever waits for the slice in flight whether it landed.
    fn tell_landed(&self, landed: bool) {
        let then = self.landed.borrow_mut().take();
        if let Some(then) = then {
            then(landed);
        }
    }

    /// Clones the scene, resets the modal readout, captures the run's inputs,
    /// and spawns the worker. Reached for a first slice, or once a re-slice
    /// over stale data is confirmed. The scene clone and the geometry marker
    /// are taken together here so the marker recorded with the result matches
    /// the geometry actually sliced.
    /// Returns whether the slice started.
    fn launch(self: &Rc<Self>, mut current: SliceParams, trigger: SliceTrigger) -> bool {
        let Some(ui) = self.ui.upgrade() else {
            return false;
        };
        let sessions = self.document.support_sessions();
        let plates = self.document.plates();
        // One plate of several: its objects alone, at the origin.
        let Some((scene, origin)) = self.ctrl.scene_of_plate(current.plate) else {
            return false;
        };
        let Some((supports, mut support_sets)) = self.document.with_scene(|spatial| {
            (
                support_persist::support_owners(spatial, &sessions),
                support_persist::review_sets(spatial, &sessions),
            )
        }) else {
            return false;
        };
        support_sets.retain(|set| scene.node(set.leaf).is_some());
        // A plate with nothing on it has nothing to slice (#547).
        let bare = plates.count() > 1
            && scene
                .reachable_leaves(
                    sc_scene::CsgPolicy::Descend,
                    sc_scene::ReferencePolicy::Refuse,
                )
                .is_ok_and(|leaves| leaves.is_empty());
        if bare {
            if trigger == SliceTrigger::Forces {
                return false;
            }
            let name = self
                .document
                .plate_names()
                .get(current.plate as usize)
                .cloned()
                .unwrap_or_default();
            self.dialogs.show_error(move || ErrorTexts {
                heading: ctr!("ErrorDialog", "Cannot slice"),
                context: None,
                message: ctr!(
                    "ErrorDialog",
                    "Nothing stands on “{}” to slice. Pick another plate in the scene panel, or move models onto this one.",
                    name
                ),
                details: Default::default(),
            });
            return false;
        }
        // A real slice supersedes the "up to date" hint, and what a slice of
        // every plate said, unless it is that run's own (#547).
        self.hide_up_to_date_hint();
        if !self.every_plate.get() {
            ui.set_slice_every_plate_note(Default::default());
        }
        current.geometry = self.document.scene_revision();
        current.plate_key = self.document.plate_key(current.plate);

        self.progress.completed.store(0, Ordering::Relaxed);
        self.progress.total.store(0, Ordering::Relaxed);
        self.progress.reviewing.store(false, Ordering::Relaxed);
        ui.set_slice_reviewing(false);
        ui.set_slice_completed(0);
        ui.set_slice_total(0);
        ui.set_slice_progress(0.0);
        ui.set_slice_quiet(self.quiet.get());
        ui.set_slicing_in_progress(true);

        let cancel = CancelToken::new();
        *self.cancel.borrow_mut() = Some(cancel.clone());
        *self.pending_params.borrow_mut() = Some(current.clone());
        self.trigger.set(trigger);
        self.forces_launched
            .set((trigger == SliceTrigger::Forces).then(|| self.document.scene_revision()));
        self.review
            // A slice of every plate asks nothing on the way (#549).
            .slice_started(
                trigger == SliceTrigger::FixAll,
                trigger.for_islands()
                    || trigger == SliceTrigger::EveryPlate
                    || trigger == SliceTrigger::Forces,
            );
        let patches = self.review.fills_for_slice();
        *self.pending_fills.borrow_mut() = patches.ids;
        let deleted = self.review.deletes_for_slice();
        *self.pending_deletes.borrow_mut() = deleted.clone();

        self.start_poll();
        // The raft the scene's supports stand on, for the review (#131).
        let raft_top_mm = self.review.raft_top_mm();
        let bare_tip_mm = Some(self.review.born_tip_mm());
        self.spawn(
            scene,
            SliceInputs {
                printer: current.printer,
                resin: current.resin,
                first_layer_height: current.first_layer_height,
                adaptive_layers: current.adaptive_layers,
                aa_level: current.aa_level,
                raft_top_mm,
                bare_tip_mm,
                supports,
                support_sets,
                fills: patches.fills,
                deleted,
                origin,
            },
            cancel,
        );
        true
    }

    /// Spawns the worker: run the projection + slicing, then deposit the result
    /// and wake the UI thread. `catch_unwind` converts a panic into a deposited
    /// error so the modal always closes.
    fn spawn(&self, scene: Scene, inputs: SliceInputs, cancel: CancelToken) {
        let slot = self.slot.clone();
        let progress = self.progress.clone();
        let ui = self.ui.clone();
        crate::breadcrumbs::started("slice");
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_slice(&scene, &inputs, &cancel, &progress)
            }))
            .unwrap_or_else(|payload| Err(SliceFailure::Panicked(panic_message(&payload))));
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            let _ = ui.upgrade_in_event_loop(|ui| ui.invoke_slice_finished());
        });
    }

    /// Starts the modal's progress poll. Stops itself once the window's
    /// `slicing-in-progress` flips false (the finished handler), mirroring the
    /// load-progress poll.
    fn start_poll(&self) {
        let progress = self.progress.clone();
        let ui_weak = self.ui.clone();
        let timer_weak = Rc::downgrade(&self.poll_timer);
        self.poll_timer.start(
            slint::TimerMode::Repeated,
            PROGRESS_POLL_INTERVAL,
            move || {
                let Some(ui) = ui_weak.upgrade() else {
                    if let Some(timer) = timer_weak.upgrade() {
                        timer.stop();
                    }
                    return;
                };
                if !ui.get_slicing_in_progress() {
                    if let Some(timer) = timer_weak.upgrade() {
                        timer.stop();
                    }
                    return;
                }
                let completed = progress.completed.load(Ordering::Relaxed);
                let total = progress.total.load(Ordering::Relaxed);
                ui.set_slice_reviewing(progress.reviewing.load(Ordering::Relaxed));
                ui.set_slice_completed(completed as i32);
                ui.set_slice_total(total as i32);
                ui.set_slice_progress(if total == 0 {
                    0.0
                } else {
                    completed as f32 / total as f32
                });
            },
        );
    }

    /// Requests cancellation of the in-flight slice, if any. The worker
    /// observes the token between layers and returns a cancelled outcome.
    fn cancel(&self) {
        if let Some(token) = self.cancel.borrow().as_ref() {
            token.cancel();
        }
    }

    /// Raises the "already up to date" hint and schedules its dismissal.
    /// Restarting the single-shot timer keeps the hint up for the full delay
    /// when the user presses Slice again while it is still showing.
    ///
    /// The hint names the anti-aliasing in force (#809): a level changed
    /// since the slice leaves it current, because only the exported file
    /// draws with it.
    fn show_up_to_date_hint(&self, aa: AaLevel) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.set_slice_up_to_date_text(up_to_date_text(aa).into());
        ui.set_slice_up_to_date(true);
        let ui_weak = self.ui.clone();
        self.tooltip_timer.start(
            slint::TimerMode::SingleShot,
            UP_TO_DATE_HINT_DURATION,
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_slice_up_to_date(false);
                }
            },
        );
    }

    /// Lowers the "already up to date" hint at once and cancels its pending
    /// dismissal.
    fn hide_up_to_date_hint(&self) {
        self.tooltip_timer.stop();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_slice_up_to_date(false);
        }
    }

    /// Drains the deposited result on the UI thread: closes the modal, and
    /// either reports a completed slice, silently discards a cancelled one, or
    /// surfaces the failure.
    /// Says which models were sliced from a repaired copy of their mesh
    /// (#610): the plate printed anyway, and the model keeps its errors until
    /// repaired in Prepare.
    fn tell_repaired_for_slice(&self, leaves: &[NodeId]) {
        if leaves.is_empty() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let names = self
            .document
            .with_scene(|spatial| object_names_by_leaf(spatial.graph()))
            .unwrap_or_default();
        let list: Vec<String> = leaves
            .iter()
            .map(|leaf| names.get(leaf).cloned().unwrap_or_else(|| "?".to_owned()))
            .collect();
        crate::breadcrumbs::note(&format!("slice: {} repaired for slicing", list.len()));
        ui.set_status_notice(ctr!(
            "Workspace",
            "Sliced although {} has mesh errors: a repaired copy was sliced. Repair it in Prepare to keep the fix.",
            list.join(", ")
        ));
    }

    fn finish(self: &Rc<Self>) {
        self.finish_run();
        // A slice asked for while the quiet one of the forces ran (#245).
        if let Some((trigger, quiet)) = self.after_forces.take() {
            self.quiet.set(quiet);
            self.start_with(trigger);
            self.quiet.set(false);
        }
    }

    fn finish_run(self: &Rc<Self>) {
        let taken = self
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        *self.cancel.borrow_mut() = None;
        // Whether Generate asked for this analysis (#606): only a review
        // that lands goes on, and a slice repaired on its own keeps it.
        let forces = self.trigger.get() == SliceTrigger::Forces;
        let islands_after = if forces {
            false
        } else {
            self.islands_after.replace(false)
        };
        let pending = self.pending_params.borrow_mut().take();
        let fill_ids = std::mem::take(&mut *self.pending_fills.borrow_mut());
        let deleted = std::mem::take(&mut *self.pending_deletes.borrow_mut());
        if let Some(ui) = self.ui.upgrade() {
            ui.set_slicing_in_progress(false);
            ui.set_slice_quiet(false);
        }
        let Some(result) = taken else {
            return;
        };
        let ended = match &result {
            Ok(SliceRunOutcome::Completed(completed)) => format!(
                "ok, {} layers",
                completed.contours.schedule().total_layers()
            ),
            Ok(SliceRunOutcome::Cancelled) => "cancelled".to_owned(),
            Err(err) => format!("failed: {err}"),
        };
        crate::breadcrumbs::finished("slice", &ended);
        match result {
            Ok(SliceRunOutcome::Completed(completed)) => {
                if let Some(params) = pending {
                    // Another plate's slice held: kept aside for it (#547).
                    if self
                        .document
                        .slice_params()
                        .is_some_and(|held| held.plate != params.plate)
                    {
                        self.keep_held_slice();
                    }
                    let layer_count = completed.contours.schedule().total_layers();
                    let replaced = self.document.set_slice_result(SliceResult {
                        contours: completed.contours,
                        token: completed.token,
                        params,
                        layers: completed.layers,
                    });
                    // A Fix All run keeps the slice of before its press, for
                    // Cancel (#163).
                    self.review.slice_replaced(replaced);
                    // Size and enable the height slider, parking the selected
                    // layer at the top.
                    if let Some(ui) = self.ui.upgrade() {
                        ui.set_slice_layer_count(layer_count as i32);
                        ui.set_selected_layer_index(layer_count.saturating_sub(1) as f32);
                    }
                    // After the slice is stored: the panel ties the findings
                    // to the slice now held, which cured these fills.
                    self.review.fills_landed(fill_ids);
                    self.review.deletes_landed(deleted);
                    self.review.support_islands_once_shown(islands_after);
                    self.review.show(completed.review);
                    self.tell_repaired_for_slice(&completed.repaired);
                    self.tell_landed(true);
                } else {
                    self.tell_landed(false);
                }
            }
            Ok(SliceRunOutcome::Cancelled) => {
                self.tell_landed(false);
                // The forces cut short are measured again once still (#245).
                if forces {
                    self.forces_tried.set(None);
                    if let Some(ui) = self.ui.upgrade() {
                        ui.set_stress_recalculating(false);
                    }
                }
                // A cancelled run carries no data; any prior result stays.
                // A Fix All run whose slice this was is cancelled with it
                // (#163).
                self.review.slice_ended_without_result(true);
            }
            Err(err) => {
                self.tell_landed(false);
                self.review.slice_ended_without_result(false);
                // A slice nobody asked for says nothing (#245): the forces
                // wait for the next change.
                if forces {
                    if let Some(ui) = self.ui.upgrade() {
                        ui.set_stress_recalculating(false);
                    }
                    crate::breadcrumbs::note(&format!("slice: forces not measured: {err}"));
                    return;
                }
                // The objects a failure names, as the object list names them
                // now.
                let names = self
                    .document
                    .with_scene(|spatial| object_names_by_leaf(spatial.graph()))
                    .unwrap_or_default();
                // An analysis of the islands repairs on its own and goes on
                // (#526): the person asked for the islands, not for a card.
                if self.trigger.get() == SliceTrigger::Islands
                    && let Some(leaves) = repairable_leaves(&err)
                {
                    crate::breadcrumbs::note("slice: the islands analysis repairs on its own");
                    let weak = Rc::downgrade(self);
                    let started = self.repair.repair_for_slice(&leaves, move || {
                        if let Some(run) = weak.upgrade() {
                            run.quiet.set(run.islands_after.get());
                            run.start_with(SliceTrigger::IslandsRepaired);
                            run.quiet.set(false);
                        }
                    });
                    if started {
                        self.islands_after.set(islands_after);
                        return;
                    }
                }
                // A slice that a Repair started offers no Repair again.
                let to_repair = repairable_leaves(&err).filter(|_| {
                    !matches!(
                        self.trigger.get(),
                        SliceTrigger::Repair | SliceTrigger::IslandsRepaired
                    )
                });
                match to_repair {
                    Some(leaves) => {
                        let weak = Rc::downgrade(self);
                        self.dialogs.show_error_with_action(
                            move || slice_failure_texts(&err, &names, true),
                            || ctr!("ErrorDialog", "Repair"),
                            move || {
                                if let Some(run) = weak.upgrade() {
                                    run.repair_and_slice(&leaves);
                                }
                            },
                        );
                    }
                    None => self
                        .dialogs
                        .show_error(move || slice_failure_texts(&err, &names, false)),
                }
            }
        }
    }
}

impl SliceRun {
    /// Whether a Slice press has to wait (#750): models whose supports are
    /// on their way (a move that makes them again, a Generate), or a quiet
    /// run holding the slicer that is not the forces (those give way).
    fn press_must_wait(&self, ui: &MainWindow) -> bool {
        let quiet_slice = ui.get_slicing_in_progress()
            && !matches!(
                self.trigger.get(),
                SliceTrigger::Button | SliceTrigger::EveryPlate | SliceTrigger::Forces
            );
        quiet_slice
            || self.review.fixing()
            || ui.get_support_gen_in_progress()
            || self.document.supports_wanted().is_some()
    }

    /// Measures the forces of the Supports tab on their own (#245): once the
    /// scene stood still for [`FORCES_SETTLE`], with supports in force, a
    /// FORCES card to fill and nothing else working, a quiet slice of the
    /// plate when the one held is not the scene as it stands. A change, or
    /// leaving the tab, cancels it while it runs.
    pub(crate) fn forces_tick(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        // A Slice press that waited for the supports (#750).
        if self.press_waits.get() && !self.press_must_wait(&ui) {
            self.press_waits.set(false);
            ui.set_status_notice(Default::default());
            crate::breadcrumbs::note("slice: the press that waited goes");
            self.start_with(SliceTrigger::Button);
            return;
        }
        let revision = self.document.scene_revision();
        let plate = self.document.slice_plate();
        let in_supports = ui.get_workspace_section() == crate::WorkspaceSection::Supports;
        if ui.get_slicing_in_progress() {
            if self.trigger.get() == SliceTrigger::Forces
                && (!in_supports
                    || self.forces_launched.get() != Some(revision)
                    || self.ctrl.is_mid_gesture())
            {
                self.cancel();
            }
            self.forces_still.set(None);
            return;
        }
        let wanted = in_supports
            && (ui.get_stress_open() || ui.get_stress_paint())
            && self.document.is_loaded()
            && !ui.get_loading()
            && !ui.get_saving_in_progress()
            && !ui.get_repairing_in_progress()
            && !ui.get_support_gen_in_progress()
            && !ui.get_hollow_busy()
            && !ui.get_arranging()
            && !self.review.fixing()
            && !self.ctrl.is_mid_gesture()
            && self.review.supports().any_set_in_force();
        let held_now = self
            .document
            .slice_params()
            .is_some_and(|held| held.plate == plate)
            && !self.document.held_slice_changed();
        if !wanted || held_now || self.forces_tried.get() == Some((revision, plate)) {
            self.forces_still.set(None);
            // Clear a stale recalculating flag when we are in Supports and no
            // edit or reinforce is still in flight (for example, supports were
            // removed or the slice already matches the scene).
            if in_supports
                && !wanted
                && !ui.get_support_gen_in_progress()
                && !ui.get_stress_reinforcing()
            {
                ui.set_stress_recalculating(false);
            }
            return;
        }
        // Right after Reinforce (`stress_recalculating` already set), skip the
        // idle settle delay so the re-slice starts immediately.
        if !ui.get_stress_recalculating() {
            match self.forces_still.get() {
                Some((r, p, since)) if r == revision && p == plate => {
                    if since.elapsed() < FORCES_SETTLE {
                        return;
                    }
                }
                _ => {
                    self.forces_still
                        .set(Some((revision, plate, std::time::Instant::now())));
                    return;
                }
            }
        }
        self.forces_still.set(None);
        self.forces_tried.set(Some((revision, plate)));
        self.quiet.set(true);
        if self.start_with(SliceTrigger::Forces) {
            ui.set_stress_recalculating(true);
            crate::breadcrumbs::note("slice: the forces of the Supports tab");
        } else {
            ui.set_stress_recalculating(false);
        }
        self.quiet.set(false);
    }

    /// The card's Repair (#407): repairs `leaves` and, once they slice,
    /// slices again.
    fn repair_and_slice(self: &Rc<Self>, leaves: &[NodeId]) {
        let weak = Rc::downgrade(self);
        self.repair.repair_for_slice(leaves, move || {
            if let Some(run) = weak.upgrade() {
                run.start_with(SliceTrigger::Repair);
            }
        });
    }
}

/// The objects that Repair may make sliceable, when `failure` is the slicer
/// refusing meshes: every object it refused, unless all have vertices that
/// are not numbers, which Repair can't fix. `None` for any other failure.
fn repairable_leaves(failure: &SliceFailure) -> Option<Vec<NodeId>> {
    let SliceFailure::Slice(SliceSceneError::LeavesValidationFailed(failures)) = failure else {
        return None;
    };
    failures
        .iter()
        .any(|f| !matches!(f.geometry, InvalidLeafGeometry::Vertices(_)))
        .then(|| failures.iter().map(|f| f.leaf).collect())
}

/// The texts of the dialog that refuses a slice with no printer or no resin.
fn missing_selection_texts() -> ErrorTexts {
    ErrorTexts {
        heading: ctr!("ErrorDialog", "Cannot slice"),
        context: None,
        message: ctr!(
            "ErrorDialog",
            "Choose a printer and a resin before slicing."
        ),
        details: Default::default(),
    }
}

/// The texts of the dialog that reports a failed slice run. `names` holds the
/// object-list name of each object, for a failure that names objects;
/// `offers_repair`, whether the card has a Repair button (#407).
fn slice_failure_texts(
    failure: &SliceFailure,
    names: &HashMap<NodeId, String>,
    offers_repair: bool,
) -> ErrorTexts {
    if let SliceFailure::Slice(SliceSceneError::LeavesValidationFailed(failures)) = failure
        && !failures.is_empty()
    {
        return invalid_objects_texts(failures, names, failure, offers_repair);
    }
    ErrorTexts {
        heading: ctr!("ErrorDialog", "Slicing failed"),
        context: None,
        message: failure.to_string().into(),
        details: Default::default(),
    }
}

/// The texts for objects whose meshes the slicer refused: which objects, and
/// what to do. The slicer's own words go in the details.
fn invalid_objects_texts(
    failures: &[LeafValidationFailure],
    names: &HashMap<NodeId, String>,
    failure: &SliceFailure,
    offers_repair: bool,
) -> ErrorTexts {
    let name = |f: &LeafValidationFailure| {
        names
            .get(&f.leaf)
            .cloned()
            .or_else(|| f.leaf_name.clone())
            .unwrap_or_else(|| ctr!("ErrorDialog", "Object {}", f.leaf.get()).to_string())
    };
    // Repair cannot give a vertex a coordinate: such a model has to be
    // exported again.
    let bad_numbers =
        |f: &&LeafValidationFailure| matches!(f.geometry, InvalidLeafGeometry::Vertices(_));
    let (heading, message) = match failures {
        [only] if bad_numbers(&only) => (
            ctr!("ErrorDialog", "Can't slice “{}”", name(only)),
            ctr!(
                "ErrorDialog",
                "“{}” has vertices whose coordinates are not numbers. Repair can't fix that: export the model again from its 3D app and open it again.",
                name(only)
            ),
        ),
        [only] if offers_repair => (
            ctr!("ErrorDialog", "Can't slice “{}”", name(only)),
            ctr!(
                "ErrorDialog",
                "“{}” is not a closed mesh: it has holes, cracks or faces that don't line up. Press Repair to fix it and slice again.",
                name(only)
            ),
        ),
        [only] => (
            ctr!("ErrorDialog", "Can't slice “{}”", name(only)),
            ctr!(
                "ErrorDialog",
                "“{}” is not a closed mesh: it has holes, cracks or faces that don't line up. Press Repair meshes in the Transform tab, then slice again.",
                name(only)
            ),
        ),
        _ => {
            let listed: Vec<String> = failures.iter().map(name).collect();
            let message = if failures.iter().all(|f| bad_numbers(&f)) {
                ctr!(
                    "ErrorDialog",
                    "These objects have vertices whose coordinates are not numbers: {}. Repair can't fix that: export them again from their 3D app.",
                    listed.join(", ")
                )
            } else if offers_repair {
                ctr!(
                    "ErrorDialog",
                    "These objects are not closed meshes: {}. Press Repair to fix them and slice again.",
                    listed.join(", ")
                )
            } else {
                ctr!(
                    "ErrorDialog",
                    "These objects are not closed meshes: {}. Press Repair meshes in the Transform tab, then slice again.",
                    listed.join(", ")
                )
            };
            (
                ctr!(
                    "ErrorDialog",
                    "Can't slice {n} object",
                    "Can't slice {n} objects",
                    failures.len()
                ),
                message,
            )
        }
    };
    ErrorTexts {
        heading,
        context: None,
        message,
        details: failure.to_string().into(),
    }
}

/// What a run slices with, besides the scene.
struct SliceInputs {
    printer: PrinterId,
    resin: MaterialId,
    first_layer_height: Option<PositiveFiniteMm>,
    /// The adaptive layer heights to slice with (#60).
    adaptive_layers: Option<AdaptiveLayers>,
    aa_level: AaLevel,
    /// The top of the raft the scene's supports stand on, for the review
    /// (#131).
    raft_top_mm: Option<f64>,
    /// The contact of the tips a plate with no set would get (#444).
    bare_tip_mm: Option<f64>,
    /// The support leaves and the model each stands on, which the scale
    /// compensation scales them with (#227).
    supports: SupportOwners,
    /// What the review reads of the supports made here (#432).
    support_sets: Vec<SupportSet>,
    /// The cavities to fill (#132).
    fills: Vec<Arc<CavityFill>>,
    /// The small islands to delete (#462).
    deleted: Vec<crate::review_marks::FindingKey>,
    /// Where the sliced plate's centre stands in the scene (#547).
    origin: [f64; 2],
}

/// Loads the profiles and runs the shared slicing service, publishing progress
/// into `progress` as layers complete, then cuts the fills on the run's
/// schedule and reviews the models with them, then merges them all with
/// what the review took off the layers. Cancel stops the review too.
fn run_slice(
    scene: &Scene,
    inputs: &SliceInputs,
    cancel: &CancelToken,
    progress: &SliceProgressCell,
) -> Result<SliceRunOutcome, SliceFailure> {
    let (printer_profile, resin_profile) = load_selected_profiles(&inputs.printer, &inputs.resin)?;
    let layers = LayerValues::resolve(&printer_profile, &resin_profile, inputs.first_layer_height);
    let params = SlicingParams {
        layer_height_request: None,
        first_layer_height: inputs.first_layer_height,
        aa_level: inputs.aa_level,
        adaptive: inputs.adaptive_layers,
    };
    let run = slice_plate(
        scene,
        &printer_profile,
        &resin_profile,
        &params,
        &inputs.supports,
        cancel,
        |p: SliceProgress| progress.record(p),
    )
    .map_err(SliceFailure::from)?;
    match run {
        sc_print_glue::SliceRun::Cancelled => Ok(SliceRunOutcome::Cancelled),
        sc_print_glue::SliceRun::Completed(plate) => {
            progress.start_review();
            let filled = fill_stack(inputs.fills.iter().map(|fill| &**fill), plate.schedule());
            let review = review_slices_deleting(
                &plate,
                filled.as_ref(),
                &inputs.support_sets,
                // The raft is scaled in Z with its supports.
                inputs
                    .raft_top_mm
                    .map(|top| plate.compensated_height_mm(top)),
                crate::review::PlateReading {
                    bare_tip_mm: inputs.bare_tip_mm,
                    origin: inputs.origin,
                },
                &inputs.deleted,
                cancel,
                &|done| progress.record_review(done),
            );
            crate::breadcrumbs::note(&format!(
                "slice: reviewed ok={}",
                matches!(review, ReviewOutcome::Reviewed { .. })
            ));
            if review == ReviewOutcome::Cancelled || cancel.is_cancelled() {
                return Ok(SliceRunOutcome::Cancelled);
            }
            let erased = match &review {
                ReviewOutcome::Reviewed { erased, .. } => erased_stack(
                    plate.leaves(),
                    &inputs.support_sets,
                    filled.as_ref(),
                    erased,
                    plate.schedule(),
                ),
                _ => None,
            };
            let scale = plate.scale_compensation();
            let repaired: Vec<NodeId> = plate
                .leaves()
                .iter()
                .filter(|slices| slices.was_repaired())
                .map(|slices| slices.leaf())
                .collect();
            let contours = plate
                .merge_with(filled.into_iter().chain(erased))
                .map_err(|_| SliceFailure::SliceMerge)?;
            // The resin the layers cure (#115, #434), measured here once so
            // the Slice tab's estimate reads it at once.
            sc_print_glue::export::measure_cured_resin(
                &contours,
                &printer_profile,
                inputs.aa_level,
            );
            if cancel.is_cancelled() {
                return Ok(SliceRunOutcome::Cancelled);
            }
            capture(scene, contours, scale, review, layers)
                .map(|completed| CompletedSlice {
                    repaired,
                    ..completed
                })
                .map(|completed| SliceRunOutcome::Completed(Box::new(completed)))
        }
    }
}

/// What came of slicing one plate of every plate's (#547).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlateSliced {
    /// It was sliced now.
    Sliced,
    /// Its slice was up to date: nothing was sliced.
    UpToDate,
    /// It could not be sliced, or the slice was cancelled.
    Failed,
}

/// Fingerprints the slice inputs off the event loop, with the scale
/// compensation the leaves were cut under, and wraps the merged plate contours
/// and their review for the UI hand-off. The review's outcome never decides
/// whether the slice completes.
fn capture(
    scene: &Scene,
    contours: PlateContours,
    scale: ScaleCompensation,
    review: ReviewOutcome,
    layers: Option<LayerValues>,
) -> Result<CompletedSlice, SliceFailure> {
    let token = slice_input_fingerprint(scene, contours.schedule(), scale)
        .map_err(SliceFailure::Fingerprint)?
        .to_token();
    Ok(CompletedSlice {
        contours,
        token,
        review,
        layers,
        repaired: Vec::new(),
    })
}

/// Arrange all from a card of Slice (#628, #783): Arrange works in Prepare
/// alone, so the window goes there first, as a click on its tab would.
fn arrange_all_from_slice(ui: &slint::Weak<MainWindow>) {
    if let Some(ui) = ui.upgrade() {
        ui.set_workspace_section(crate::WorkspaceSection::Transform);
        ui.invoke_section_change_requested(crate::WorkspaceSection::Transform);
        ui.invoke_arrange_requested(false);
    }
}

#[cfg(test)]
mod capture_tests {
    use super::*;

    use sc_sl1cer::contour::{ClosedRing, ContourLayer, ContourStack, Polygon};
    use sc_sl1cer::geom2d::Point2D;
    use sc_sl1cer::profile::LayerSchedule;

    use sc_print_primitives::ScaleCompensationPercent;

    use crate::test_support::scenes::cube_scene;

    const NONE: ScaleCompensation = ScaleCompensation::NONE;

    fn schedule() -> LayerSchedule {
        LayerSchedule::uniform(0.05, 0.05, 2).expect("a positive, non-empty schedule")
    }

    /// Builds a CCW triangle as 1 solid layer plus an empty layer, standing in
    /// for a merged plate stack.
    fn triangle_stack() -> ContourStack {
        let outer = ClosedRing::new(
            [(0.0, 0.0), (10.0, 0.0), (0.0, 10.0)]
                .into_iter()
                .map(|(x, y)| Point2D::new(x, y))
                .collect(),
        );
        let triangle = Polygon::new(outer, vec![]).expect("the outer ring is CCW");
        let solid = ContourLayer::new(0.025, vec![triangle]);
        let void = ContourLayer::new(0.075, vec![]);
        ContourStack::new(vec![solid, void]).expect("z is strictly increasing")
    }

    fn contours() -> PlateContours {
        PlateContours::new(triangle_stack(), schedule())
            .expect("2 layers pair with a 2-layer schedule")
    }

    fn clean_review() -> ReviewOutcome {
        ReviewOutcome::Reviewed {
            tips: None,
            findings: Vec::new(),
            fills: Vec::new(),
            erased: CavityFill::default(),
            islands: Vec::new(),
            took: Duration::ZERO,
            frame: Default::default(),
            growths: Vec::new(),
            loads: Default::default(),
        }
    }

    #[test]
    fn capture_carries_the_stack_and_fingerprints_the_scene() {
        let scene = cube_scene();
        let completed = capture(&scene, contours(), NONE, clean_review(), None).expect("capture");
        assert_eq!(completed.contours.stack().layers().len(), 2);
        assert_eq!(completed.contours.schedule(), &schedule());
        assert_eq!(
            completed.token,
            slice_input_fingerprint(&scene, &schedule(), NONE)
                .expect("the cube fingerprints")
                .to_token(),
        );
    }

    #[test]
    fn capture_fingerprints_the_scale_the_leaves_were_cut_under() {
        // A reopened project compares the token against the compensation the
        // profiles hold then (#295), so the token must carry the run's own.
        let scene = cube_scene();
        let percent = |value| ScaleCompensationPercent::new(value).expect("within +-10 %");
        let scale = ScaleCompensation {
            x: percent(0.5),
            y: percent(0.5),
            z: percent(0.0),
        };
        let completed = capture(&scene, contours(), scale, clean_review(), None).expect("capture");
        assert_eq!(
            completed.token,
            slice_input_fingerprint(&scene, &schedule(), scale)
                .expect("the cube fingerprints")
                .to_token(),
        );
        assert_ne!(
            completed.token,
            capture(&scene, contours(), NONE, clean_review(), None)
                .expect("a capture without compensation")
                .token,
        );
    }

    #[test]
    fn capture_is_deterministic() {
        let scene = cube_scene();
        let first = capture(&scene, contours(), NONE, clean_review(), None).expect("first capture");
        let second =
            capture(&scene, contours(), NONE, clean_review(), None).expect("second capture");
        assert_eq!(first.token, second.token);
    }

    #[test]
    fn capture_fails_when_the_scene_has_no_geometry() {
        // An empty scene has no sliceable leaf, so the fingerprint, and thus
        // the capture, cannot be computed.
        let result = capture(&Scene::new(), contours(), NONE, clean_review(), None);
        assert!(matches!(result, Err(SliceFailure::Fingerprint(_))));
    }

    #[test]
    fn a_failed_review_still_completes_the_slice() {
        let scene = cube_scene();
        let failed = ReviewOutcome::Failed("the checks fell over".to_owned());
        let completed =
            capture(&scene, contours(), NONE, failed.clone(), None).expect("the slice lands");
        assert_eq!(completed.contours.stack().layers().len(), 2);
        assert_eq!(completed.review, failed);
        assert_eq!(
            completed.token,
            capture(&scene, contours(), NONE, clean_review(), None)
                .expect("a reviewed capture")
                .token,
        );
    }
}

#[cfg(test)]
mod dialog_text_tests {
    use super::*;

    #[test]
    fn a_missing_selection_asks_for_a_printer_and_a_resin() {
        let texts = missing_selection_texts();
        assert_eq!(texts.heading, "Cannot slice");
        assert_eq!(texts.context, None);
        assert_eq!(
            texts.message,
            "Choose a printer and a resin before slicing."
        );
        assert_eq!(texts.details, "");
    }

    #[test]
    fn a_failed_run_shows_its_failure() {
        let texts = slice_failure_texts(&SliceFailure::EmptySceneGeometry, &HashMap::new(), false);
        assert_eq!(texts.heading, "Slicing failed");
        assert_eq!(texts.context, None);
        assert_eq!(texts.message, "The scene has no geometry to slice.");
        assert_eq!(texts.details, "");
    }

    /// A scene of 1 open triangle named `name`, and the failure slicing it
    /// gives.
    fn open_object(name: &str) -> (Scene, SliceFailure) {
        use sc_mesh_core::IndexedMesh;
        use sc_mesh_core::primitives::{IndexedTriangle, Vertex};
        use sc_mesh_core::transform::Transform3D;
        use sc_scene::{LeafPayload, SceneMetadata};

        let mut graph = Scene::new();
        let root = graph.add_group(None, Transform3D::Identity);
        graph.add_root(root).unwrap();
        let mesh = IndexedMesh {
            meta: None,
            vertices: [[0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [0.0, 1.0, 2.0]]
                .into_iter()
                .map(Vertex::new)
                .collect(),
            faces: vec![IndexedTriangle::from_raw_indices([0, 1, 2])],
        };
        let leaf = graph
            .add_leaf(
                Some(SceneMetadata {
                    name: Some(name.to_string()),
                    comment: None,
                }),
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(mesh)),
            )
            .unwrap();
        graph.add_child(root, leaf).unwrap();
        let failure = SliceFailure::Slice(SliceSceneError::LeavesValidationFailed(vec![
            LeafValidationFailure {
                leaf,
                leaf_name: None,
                geometry: InvalidLeafGeometry::Manifold(Vec::new()),
            },
        ]));
        (graph, failure)
    }

    #[test]
    fn a_refused_object_is_named_with_what_to_do() {
        let (graph, failure) = open_object("Wolf");
        let texts = slice_failure_texts(&failure, &object_names_by_leaf(&graph), false);
        assert_eq!(texts.heading, "Can't slice “Wolf”");
        assert_eq!(
            texts.message,
            "“Wolf” is not a closed mesh: it has holes, cracks or faces that don't line up. Press Repair meshes in the Transform tab, then slice again."
        );
        // The slicer's own words stay in the details.
        assert!(
            texts.details.contains("mesh validation failed"),
            "{}",
            texts.details
        );
    }

    #[test]
    fn several_refused_objects_are_listed() {
        let (graph, failure) = open_object("Wolf");
        let SliceFailure::Slice(SliceSceneError::LeavesValidationFailed(mut failures)) = failure
        else {
            unreachable!()
        };
        let leaf = failures[0].leaf;
        failures.push(LeafValidationFailure {
            leaf,
            leaf_name: None,
            geometry: InvalidLeafGeometry::Vertices(Vec::new()),
        });
        let failure = SliceFailure::Slice(SliceSceneError::LeavesValidationFailed(failures));
        let texts = slice_failure_texts(&failure, &object_names_by_leaf(&graph), false);
        assert_eq!(texts.heading, "Can't slice 2 objects");
        assert_eq!(
            texts.message,
            "These objects are not closed meshes: Wolf, Wolf. Press Repair meshes in the Transform tab, then slice again."
        );
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;

    use sc_mesh_core::transform::Transform3D;
    use sc_mesh_fixtures::unit_cube_mesh;
    use sc_scene::LeafPayload;

    use crate::test_support::scenes::cube_scene;

    /// Builds a plate of 4 unit cubes, each its own leaf, as a model with
    /// its supports and raft slices as several leaves.
    fn four_leaf_scene() -> Scene {
        let mut scene = cube_scene();
        for _ in 0..3 {
            let leaf = scene
                .add_leaf(
                    None,
                    Transform3D::Identity,
                    LeafPayload::Mesh(Arc::new(unit_cube_mesh())),
                )
                .expect("inline-mesh leaf");
            scene.add_root(leaf).expect("fresh leaf becomes a root");
        }
        scene
    }

    fn inputs() -> SliceInputs {
        SliceInputs {
            printer: PrinterId::new("elegoo-saturn-4-ultra").expect("valid id"),
            resin: MaterialId::new("generic-standard").expect("valid id"),
            first_layer_height: None,
            adaptive_layers: None,
            aa_level: AaLevel::Off,
            raft_top_mm: None,
            bare_tip_mm: None,
            supports: SupportOwners::new(),
            fills: Vec::new(),
            deleted: Vec::new(),
            support_sets: Vec::new(),
            origin: [0.0; 2],
        }
    }

    /// The bar counts the layers again while the review checks them, out of
    /// order as they come, and it never goes back.
    #[test]
    fn the_review_counts_its_layers_from_zero() {
        let cell = SliceProgressCell::default();
        cell.total.store(100, Ordering::Relaxed);
        cell.completed.store(100, Ordering::Relaxed);
        cell.start_review();
        assert!(cell.reviewing.load(Ordering::Relaxed));
        assert_eq!(cell.completed.load(Ordering::Relaxed), 0);
        cell.record_review(7);
        cell.record_review(3);
        assert_eq!(cell.completed.load(Ordering::Relaxed), 7);
        assert_eq!(cell.total.load(Ordering::Relaxed), 100);
    }

    /// A slice with adaptive layers (#60) is cut, reviewed and held on one
    /// variable schedule: the one the selection resolves again, which the
    /// export and a saved project check it against.
    #[test]
    fn an_adaptive_slice_is_reviewed_and_held_on_the_schedule_it_resolves_to() {
        use sc_mesh_core::transform::AffineTransform3D;
        use sc_print_primitives::AdaptiveLayers;

        let place = AffineTransform3D::from_translation([0.0, 0.0, 2.0])
            .compose(&AffineTransform3D::from_uniform_scale(4.0));
        let mut scene = Scene::new();
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Affine(place),
                LeafPayload::Mesh(Arc::new(unit_cube_mesh())),
            )
            .expect("inline-mesh leaf");
        scene.add_root(leaf).expect("fresh leaf becomes a root");
        let inputs = SliceInputs {
            adaptive_layers: Some(AdaptiveLayers::DEFAULT),
            ..inputs()
        };

        let outcome = run_slice(
            &scene,
            &inputs,
            &CancelToken::new(),
            &SliceProgressCell::default(),
        )
        .expect("the cube slices");

        let SliceRunOutcome::Completed(completed) = outcome else {
            panic!("not cancelled");
        };
        let schedule = completed.contours.schedule();
        assert!(!schedule.is_uniform());
        assert!(
            matches!(completed.review, ReviewOutcome::Reviewed { .. }),
            "{:?}",
            completed.review
        );
        let resolved = crate::slice_projection::resolve_current_schedule(
            &inputs.printer,
            &inputs.resin,
            None,
            inputs.adaptive_layers,
            &scene,
        )
        .expect("the selection resolves");
        assert_eq!(&resolved, schedule);
    }

    /// The modal counts the plate's layers, the count the Result card shows,
    /// not one per leaf and layer (#355), and it ends full.
    #[test]
    fn progress_counts_the_plate_layers_and_ends_full() {
        let progress = SliceProgressCell::default();
        let outcome = run_slice(
            &four_leaf_scene(),
            &inputs(),
            &CancelToken::new(),
            &progress,
        )
        .expect("the cubes slice");
        let SliceRunOutcome::Completed(completed) = outcome else {
            panic!("not cancelled");
        };
        let layers = completed.contours.schedule().total_layers();
        assert!(layers > 1, "layers: {layers}");
        assert_eq!(progress.total.load(Ordering::Relaxed), layers);
        assert_eq!(progress.completed.load(Ordering::Relaxed), layers);
    }

    /// A cancelled run still stops cleanly and never counts past the plate.
    #[test]
    fn a_cancelled_run_stays_within_the_plate_layers() {
        let progress = SliceProgressCell::default();
        let cancel = CancelToken::new();
        cancel.cancel();
        let outcome = run_slice(&four_leaf_scene(), &inputs(), &cancel, &progress)
            .expect("cancellation is a clean stop");
        assert!(matches!(outcome, SliceRunOutcome::Cancelled));
        assert!(
            progress.completed.load(Ordering::Relaxed) <= progress.total.load(Ordering::Relaxed)
        );
    }

    /// Reports arrive out of order from the layer tasks: the published count
    /// never steps back, and it is in plate layers.
    #[test]
    fn record_publishes_plate_layers_and_never_steps_back() {
        let cell = SliceProgressCell::default();
        let report = |completed| SliceProgress {
            completed,
            total: 2800,
            layers: 700,
        };
        cell.record(report(1400));
        cell.record(report(8));
        assert_eq!(cell.completed.load(Ordering::Relaxed), 350);
        assert_eq!(cell.total.load(Ordering::Relaxed), 700);
        cell.record(report(2800));
        assert_eq!(cell.completed.load(Ordering::Relaxed), 700);
    }
}

#[cfg(test)]
#[path = "tests_repair_on_slice.rs"]
mod tests_repair_on_slice;

#[cfg(test)]
#[path = "tests_repair_keeps_supports.rs"]
mod tests_repair_keeps_supports;

#[cfg(test)]
#[path = "tests_slice_plates.rs"]
mod tests_slice_plates;
