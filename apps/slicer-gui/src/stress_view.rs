/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The stress view (#245): the peel loads of the held slice's review, shown
//! in the FORCES card over the view and painted on the scene.
//!
//! One scale for all of it: the share of what a tip is estimated to hold
//! ([`bread_review::TipLoad::utilization`]). The chart draws each layer's
//! force as a bar in the colour of its most loaded tip; the models are
//! painted by height in the colour of the layer there; each support in the
//! colour of the pull on its own tip when the layer on show peels, or of
//! the hardest over the print while the slider stands on the last layer. A
//! layer the plate holds, and a support no peel reaches, stay plain. With
//! several plates, the models of the plate sliced alone are painted.
//!
//! A support picked with the Select tool, or clicked in the Slice tab,
//! draws its tip's load along the print over the chart, with a line where
//! all its tip holds stands. A click on the scene in the Slice tab goes to
//! the layer it lands on.
//!
//! The loads are estimates, not calibrated with prints yet (#246): the card
//! says so.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bread_review::PlateLoads;
use sc_print_glue::PlateFrame;
use sc_scene::node::NodeId;
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};

use crate::MainWindow;
use crate::i18n::ctr;
use crate::mesh_render::{
    Overlay, OverlayMesh, OverlayTint, STRESS_BANDS, StressBands, StressPaint, Tints, load_tint,
};
use crate::support_frame::{FrameShares, Shares, frame_shares, tip_radii};
use crate::support_persist::{DrawnSet, sets_in_force};
use crate::viewport::ViewportController;

/// How often the supports are looked at, for an edit made since the
/// review; a move of the layer slider is heard at once (#936).
const LAYER_LOOK: Duration = Duration::from_millis(120);

/// The chart's picture, in pixels: twice the card's chart, so it stays
/// sharp on a scaled screen.
pub(crate) const CHART_W: u32 = 960;
pub(crate) const CHART_H: u32 = 172;

/// How near a support's tip and the review's must be to be one tip, mm: the
/// review reads the tips the sessions give, through the same frame.
const SAME_TIP_MM: f64 = 1e-3;

/// How near a picked support's point and its tip must be, mm.
const PICKED_TIP_MM: f64 = 0.05;

/// The colours of the load (the 3D view's, `stress_color` in the shader).
const LOW: [f32; 3] = [0.30, 0.78, 0.46];
const MID: [f32; 3] = [0.96, 0.84, 0.30];
const HIGH: [f32; 3] = [0.93, 0.24, 0.22];
/// A layer the plate holds: the slate of the supports.
const PLAIN: [f32; 3] = [0.42, 0.47, 0.54];

/// The colour of a share of what a tip holds.
pub(crate) fn load_color(share: f64) -> [f32; 3] {
    let s = share.clamp(0.0, 1.0) as f32;
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
    if s < 0.5 {
        mix(LOW, MID, s * 2.0)
    } else {
        mix(MID, HIGH, (s - 0.5) * 2.0)
    }
}

/// The force of each layer as bars, each in the colour of `share` there:
/// the hardest of the layers each column stands for. Plain where the plate
/// holds all of a column.
pub(crate) fn chart_pixels(force_n: &[f64], share: &[f64]) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (CHART_W as usize, CHART_H as usize);
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(CHART_W, CHART_H);
    let n = force_n.len();
    if n == 0 {
        return buffer;
    }
    let top = force_n.iter().copied().fold(0.0, f64::max);
    let pixels = buffer.make_mut_slice();
    for x in 0..w {
        let from = x * n / w;
        let to = ((x + 1) * n / w).max(from + 1).min(n);
        let force = force_n[from..to].iter().copied().fold(0.0, f64::max);
        let worst = share
            .get(from..to.min(share.len()))
            .map_or(0.0, |s| s.iter().copied().fold(0.0, f64::max));
        let tall = if top > 0.0 {
            ((force / top) * h as f64).round() as usize
        } else {
            0
        }
        .min(h);
        let rgb = if worst > 0.0 {
            load_color(worst)
        } else {
            PLAIN
        };
        for y in (h - tall)..h {
            // The top two pixels brighter, so the curve reads as a line.
            let (lift, alpha) = if y < h - tall + 3 {
                (0.18, 255)
            } else {
                (0.0, 200)
            };
            let c = rgb.map(|v| ((v + lift).min(1.0) * 255.0).round() as u8);
            pixels[y * w + x] = Rgba8Pixel {
                r: c[0],
                g: c[1],
                b: c[2],
                a: alpha,
            };
        }
    }
    buffer
}

/// The models' bands of height: the share of the most loaded tip on each
/// layer, laid on [`STRESS_BANDS`] even bands from the plate to `tops`' last.
pub(crate) fn height_bands(share: &[f64], tops: &[f64], plate: Option<u32>) -> Option<StressBands> {
    let top = *tops.last()?;
    if top.is_nan() || top <= 0.0 {
        return None;
    }
    let mut bands = vec![0.0f32; STRESS_BANDS];
    let band_of = |z: f64| ((z / top) * STRESS_BANDS as f64).clamp(0.0, STRESS_BANDS as f64);
    let mut bottom = 0.0;
    for (layer, &upper) in tops.iter().enumerate() {
        let value = share.get(layer).copied().unwrap_or(0.0) as f32;
        let from = band_of(bottom).floor() as usize;
        let to = (band_of(upper).ceil() as usize)
            .max(from + 1)
            .min(STRESS_BANDS);
        for band in &mut bands[from.min(STRESS_BANDS - 1)..to] {
            *band = band.max(value);
        }
        bottom = upper;
    }
    Some(StressBands {
        bottom_mm: 0.0,
        top_mm: top as f32,
        bands,
        plate,
    })
}

/// Which support of which set each tip of the loads is, by index in
/// [`PlateLoads::tips`].
pub(crate) fn tip_owners(
    loads: &PlateLoads,
    frame: &PlateFrame,
    sets: &[DrawnSet],
) -> Vec<Option<(usize, String)>> {
    let key = |p: [f64; 3]| p.map(|v| (v / SAME_TIP_MM).round() as i64);
    let mut owners: HashMap<[i64; 3], (usize, String)> = HashMap::new();
    for (set, drawn) in sets.iter().enumerate() {
        for piece in drawn.session.pieces() {
            for contact in &piece.contacts {
                let at = frame.point_mm(drawn.leaf, contact.named_at());
                owners
                    .entry(key(at))
                    .or_insert_with(|| (set, piece.id.clone()));
            }
        }
    }
    loads
        .tips
        .iter()
        .map(|tip| owners.get(&key(tip.at_mm)).cloned())
        .collect()
}

/// The supports of each set to paint, each with the share of what its tips
/// hold that the hardest pull on them uses: over the print, or over the
/// layers up to `at`, so moving down the layers a support keeps the colour
/// of what it has held so far. Only those a peel reaches.
pub(crate) fn support_shares(
    loads: &PlateLoads,
    owners: &[Option<(usize, String)>],
    sets: usize,
    at: Option<usize>,
) -> Vec<Vec<(String, f64)>> {
    let mut by_set: Vec<HashMap<String, f64>> = vec![HashMap::new(); sets];
    for (k, (tip, owner)) in loads.tips.iter().zip(owners).enumerate() {
        let Some((set, id)) = owner else {
            continue;
        };
        let share = match at {
            None => tip.utilization(),
            Some(layer) if tip.capacity_n.mid > 0.0 => {
                loads.tip_load_up_to(k, layer) / tip.capacity_n.mid
            }
            Some(_) => 0.0,
        };
        if share <= 0.0 {
            continue;
        }
        let slot = by_set[*set].entry(id.clone()).or_insert(0.0);
        *slot = slot.max(share);
    }
    by_set
        .into_iter()
        .map(|shares| {
            let mut shares: Vec<(String, f64)> = shares.into_iter().collect();
            shares.sort_by(|a, b| a.0.cmp(&b.0));
            shares
        })
        .collect()
}

/// Each support of the sets drawn once over itself (#936), with the set and
/// the id of each piece and whether it has a tip: a step of the layer slider
/// only picks each one's colour ([`support_tints`]). The supports on the
/// plate come last, so where a branch meets its trunk the trunk shows over
/// the branch's end inside it.
pub(crate) struct SupportPieces {
    pub(crate) pieces: Overlay,
    pub(crate) ids: Vec<(usize, String, bool)>,
}

/// The pieces of `sets`: what the drawing of the paint costs, once a set.
pub(crate) fn support_pieces(sets: &[DrawnSet]) -> SupportPieces {
    let mut others = Vec::new();
    let mut trunks = Vec::new();
    for (set, drawn) in sets.iter().enumerate() {
        for piece in drawn.session.pieces() {
            // With the foot: on a raft a support stands on a cone, which
            // takes its colour instead of showing the raft's through it.
            let Ok(mesh) = drawn
                .session
                .own_drawing_of(std::slice::from_ref(&piece.id))
            else {
                continue;
            };
            if mesh.faces().is_empty() {
                continue;
            }
            let into = if drawn.session.is_trunk(&piece.id) {
                &mut trunks
            } else {
                &mut others
            };
            into.push((
                Arc::new(crate::support_run::overlay_of(&mesh, OverlayTint::Load0)),
                (set, piece.id, !piece.contacts.is_empty()),
            ));
        }
    }
    let (pieces, ids): (Vec<Arc<OverlayMesh>>, Vec<_>) = others.into_iter().chain(trunks).unzip();
    SupportPieces {
        pieces: pieces.into(),
        ids,
    }
}

/// The colour of each of `pieces` for `shares`: a support with a share in
/// the colour of its load, any other with a tip in the colour of no load
/// (moving through the layers, a support does not come and go between
/// painted and plain), the rest (a brace nothing pulls) left out.
pub(crate) fn support_tints(pieces: &SupportPieces, shares: &[Vec<(String, f64)>]) -> Tints {
    let by_set: Vec<HashMap<&str, f64>> = shares
        .iter()
        .map(|list| list.iter().map(|(id, u)| (id.as_str(), *u)).collect())
        .collect();
    pieces
        .ids
        .iter()
        .map(
            |(set, id, tip)| match by_set.get(*set).and_then(|shares| shares.get(id.as_str())) {
                Some(share) => Some(load_tint(*share)),
                None => tip.then_some(OverlayTint::Load0),
            },
        )
        .collect()
}

/// The paint of `sets` for `shares`, each painted support a piece in its
/// colour, as the view draws it.
#[cfg(test)]
pub(crate) fn support_overlay(sets: &[DrawnSet], shares: &[Vec<(String, f64)>]) -> Overlay {
    let pieces = support_pieces(sets);
    let tints = support_tints(&pieces, shares);
    pieces
        .pieces
        .iter()
        .zip(tints.iter())
        .filter_map(|(piece, tint)| {
            tint.map(|tint| {
                Arc::new(OverlayMesh {
                    tint,
                    ..(**piece).clone()
                })
            })
        })
        .collect()
}

/// The sets a drawing of the pieces is of: their sessions, by address.
fn sets_key(sets: &[DrawnSet]) -> Vec<usize> {
    sets.iter()
        .map(|drawn| Arc::as_ptr(&drawn.session) as usize)
        .collect()
}

/// Where the thread drawing the pieces leaves them.
type PiecesSlot = Arc<Mutex<Option<SupportPieces>>>;

/// What the view holds of the review on show.
struct Held {
    loads: Arc<PlateLoads>,
    /// Which support each tip is.
    owners: Vec<Option<(usize, String)>>,
    sets: Vec<DrawnSet>,
    /// The slice's plate frame.
    frame: PlateFrame,
    /// How much more each support's tips hold than when the loads were
    /// measured, by set and id: a tip made wider since (Reinforce) holds
    /// more with the same pull.
    grown: HashMap<(usize, String), f64>,
}

impl Held {
    /// What [`support_shares`] paints, with the tips made wider since the
    /// loads were measured holding more.
    fn tip_shares(&self, at: Option<usize>) -> Vec<Vec<(String, f64)>> {
        let mut shares = support_shares(&self.loads, &self.owners, self.sets.len(), at);
        for (set, list) in shares.iter_mut().enumerate() {
            for (id, share) in list.iter_mut() {
                if let Some(grown) = self.grown.get(&(set, id.clone())) {
                    *share /= grown;
                }
            }
        }
        shares
    }

    /// The weak spots Reinforce works on (#247, #812): those the frame
    /// finds, and the tips whose own pull paints them red.
    fn weak(&self, found: &FrameShares) -> Vec<Vec<crate::support_frame::WeakSpot>> {
        let mut weak = found.weak();
        weak.resize(self.sets.len(), Vec::new());
        crate::support_frame::with_tip_pull(&mut weak, &self.tip_shares(None));
        weak
    }
}

/// The frame check running (#244): the review it is for, its cancel flag,
/// and where it leaves what it found.
struct Checking {
    generation: u64,
    cancel: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<Option<FrameShares>>>>,
}

/// Each support's utilisation in `extra` raises its share in `shares`.
fn raise(shares: &mut [Vec<(String, f64)>], extra: &Shares) {
    for (list, more) in shares.iter_mut().zip(extra) {
        for (id, u) in more {
            match list.iter_mut().find(|(own, _)| own == id) {
                Some(slot) => slot.1 = slot.1.max(*u),
                None => list.push((id.clone(), *u)),
            }
        }
        list.sort_by(|a, b| a.0.cmp(&b.0));
    }
}

/// The stress view of one window.
/// The weak supports of each set, by the leaf of the set (#247).
pub(crate) struct StressView {
    ui: slint::Weak<MainWindow>,
    ctrl: Rc<ViewportController>,
    held: RefCell<Option<Held>>,
    /// The bands and the supports' paint of the review on show, once drawn.
    paint: RefCell<StressPaint>,
    /// The supports picked with the Select tool: their sets' leaves and
    /// their tips.
    picked: RefCell<Vec<(NodeId, [f64; 3])>>,
    /// Moves with each review shown: colours for an older one are dropped.
    generation: Cell<u64>,
    /// The supports drawn once (#936), with the sets they are of.
    pieces: RefCell<Option<(Vec<usize>, Arc<SupportPieces>)>>,
    /// The pieces being drawn, of those sets.
    drawing: RefCell<Option<(Vec<usize>, PiecesSlot)>>,
    /// Each piece's colour, with the review and the pieces it is for.
    tints: RefCell<Option<(u64, usize, Tints)>>,
    poll: slint::Timer,
    /// Follows the layer on show, for the supports' paint.
    layer_poll: slint::Timer,
    /// The review and the layer the supports' paint was last asked for:
    /// `None` for the hardest pull over the print.
    layer_asked: Cell<Option<(u64, Option<usize>)>>,
    /// The frame check running, and what the last one found (#244).
    checking: RefCell<Option<Checking>>,
    checked: RefCell<Option<(u64, Arc<FrameShares>)>>,
    check_poll: slint::Timer,
    /// Supports Reinforce found a widening does not help (#247): left out
    /// of what the card offers to reinforce.
    no_help: Rc<RefCell<std::collections::HashSet<(NodeId, String)>>>,
    /// The scene the supports' paint last followed: an edit of the supports
    /// draws the paint again on their new shape at once.
    followed: Cell<Option<crate::scene_document::SceneRevision>>,
    /// A press of Reinforce is landing: once its supports are in the
    /// scene, the frame is checked again on them, so their colours show
    /// what they hold now.
    check_when_followed: Cell<bool>,
    /// A Reinforce press that presses again by itself while something is
    /// weak (#940), and how a press is made.
    presses: RefCell<Option<Presses>>,
    press: RefCell<Option<Rc<dyn Fn() -> bool>>>,
}

/// Reinforce pressing again by itself (#940): after each press lands and
/// the forces are measured again on it, another press while a support is
/// still weak, up to the most presses Settings allows. The presses are one
/// step to undo.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Presses {
    /// The presses still allowed after the one being made.
    left: u32,
    /// The presses made so far, the one being made included.
    made: u32,
    /// How many steps of history there were when the press being made
    /// started: it lands as one more.
    undo_before: Option<usize>,
    /// Whether its supports are in the scene.
    landed: bool,
}

/// What follows a measure of the forces while Reinforce presses (#940).
#[derive(Debug, PartialEq)]
enum AfterCheck {
    /// The press being made is not in yet: the presses go on.
    Wait(Presses),
    /// The presses end; `join` the press that landed to those before it.
    Stop { join: bool },
    /// Another press, after `join`ing as for [`AfterCheck::Stop`].
    Again { join: bool, next: Presses },
}

impl Presses {
    /// What follows a measure of the forces that finds `weak` supports to
    /// reinforce, with `undo_len` steps of history, while a press is being
    /// `planning` or its edit made.
    fn after_check(self, planning: bool, undo_len: usize, weak: usize) -> AfterCheck {
        if !self.landed {
            return if planning {
                AfterCheck::Wait(self)
            } else {
                // It made nothing.
                AfterCheck::Stop { join: false }
            };
        }
        // Anything but this press in history since it started: an edit in
        // between stops the presses, and is not joined to them.
        if self.undo_before.map(|before| before + 1) != Some(undo_len) {
            return AfterCheck::Stop { join: false };
        }
        let join = self.made > 1;
        if weak == 0 || self.left == 0 {
            return AfterCheck::Stop { join };
        }
        AfterCheck::Again {
            join,
            next: Presses {
                left: self.left - 1,
                made: self.made + 1,
                undo_before: None,
                landed: false,
            },
        }
    }
}

impl std::fmt::Debug for StressView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StressView").finish_non_exhaustive()
    }
}

impl StressView {
    pub(crate) fn new(ui: &MainWindow, ctrl: Rc<ViewportController>) -> Rc<Self> {
        let view = Rc::new(Self {
            ui: ui.as_weak(),
            ctrl,
            held: RefCell::new(None),
            paint: RefCell::new(StressPaint::default()),
            picked: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            pieces: RefCell::new(None),
            drawing: RefCell::new(None),
            tints: RefCell::new(None),
            poll: slint::Timer::default(),
            layer_poll: slint::Timer::default(),
            layer_asked: Cell::new(None),
            checking: RefCell::new(None),
            checked: RefCell::new(None),
            check_poll: slint::Timer::default(),
            no_help: Rc::default(),
            followed: Cell::new(None),
            check_when_followed: Cell::new(false),
            presses: RefCell::new(None),
            press: RefCell::new(None),
        });
        let weak = Rc::downgrade(&view);
        ui.on_stress_frame_toggled(move |_| {
            if let Some(view) = weak.upgrade() {
                view.check_frame();
            }
        });
        let weak = Rc::downgrade(&view);
        ui.on_stress_paint_toggled(move |_| {
            if let Some(view) = weak.upgrade() {
                view.push_paint();
            }
        });
        let weak = Rc::downgrade(&view);
        view.ctrl.on_layer_step(move || {
            if let Some(view) = weak.upgrade() {
                view.layer_tick();
            }
        });
        let weak = Rc::downgrade(&view);
        view.ctrl.on_slice_click(move |x, y| {
            if let Some(view) = weak.upgrade() {
                view.slice_clicked(x, y);
            }
        });
        let weak = Rc::downgrade(&view);
        view.layer_poll
            .start(slint::TimerMode::Repeated, LAYER_LOOK, move || {
                if let Some(view) = weak.upgrade() {
                    view.layer_tick();
                }
            });
        view
    }

    /// Shows the loads of the review on show (`None` without one): the
    /// chart's colours and the paint of the scene. `force_n` is the chart's
    /// force of each layer.
    pub(crate) fn show(
        self: &Rc<Self>,
        loads: Option<(Arc<PlateLoads>, PlateFrame)>,
        force_n: &[f64],
    ) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        self.generation.set(self.generation.get() + 1);
        let document = self.ctrl.document();
        let Some((loads, frame)) = loads else {
            self.stop_check();
            ui.set_slice_timeline_frame_note(Default::default());
            ui.set_slice_timeline_weak_supports(0);
            *self.held.borrow_mut() = None;
            *self.paint.borrow_mut() = StressPaint::default();
            ui.set_slice_timeline_has_image(false);
            ui.set_slice_timeline_supports_caption(Default::default());
            self.show_picked(&ui);
            self.push_paint();
            return;
        };
        let share = &loads.layer_utilization;
        ui.set_slice_timeline_force_image(Image::from_rgba8(chart_pixels(force_n, share)));
        ui.set_slice_timeline_has_image(!force_n.is_empty());

        let tops: Vec<f64> = (0..loads.layer_utilization.len() as u32)
            .map_while(|layer| document.slice_layer_top_z(layer))
            .collect();
        let sets = document
            .with_scene(|spatial| sets_in_force(spatial, &document.support_sessions()))
            .unwrap_or_default();
        let owners = tip_owners(&loads, &frame, &sets);
        let plate = document
            .slice_params()
            .map(|params| params.plate)
            .filter(|_| document.plates().count() > 1);
        *self.paint.borrow_mut() = StressPaint {
            bands: height_bands(share, &tops, plate).map(Arc::new),
            supports: None,
            tints: None,
        };
        *self.held.borrow_mut() = Some(Held {
            loads,
            owners,
            sets,
            frame,
            grown: HashMap::new(),
        });
        let at = self.paint_layer(&ui);
        self.draw_supports(at);
        self.check_frame();
        self.show_picked(&ui);
        self.push_paint();
    }

    /// The layer the supports are painted at: the one on show, or `None`
    /// (the hardest pull over the print) on the last layer.
    fn paint_layer(&self, ui: &MainWindow) -> Option<usize> {
        let held = self.held.borrow();
        let count = held.as_ref()?.loads.layer_utilization.len();
        let layer = ui.get_selected_layer_index().round().max(0.0) as usize;
        (layer + 1 < count).then_some(layer)
    }

    /// Paints the supports for layer `at` (`None`: over the print): picks
    /// each one's colour, at once (#936). The supports themselves are drawn
    /// once a set, off the UI thread; until they are, nothing is painted.
    fn draw_supports(self: &Rc<Self>, at: Option<usize>) {
        let generation = self.generation.get();
        self.layer_asked.set(Some((generation, at)));
        if let Some(ui) = self.ui.upgrade() {
            ui.set_slice_timeline_supports_caption(supports_caption(at).into());
            // Supports that came with a model have no tips the loads know:
            // they stay unpainted, and the card says why (#755).
            let imported = self
                .ctrl
                .document()
                .with_scene(|spatial| {
                    (0..).map_while(|i| spatial.leaf_id_at_index(i)).any(|id| {
                        spatial
                            .graph()
                            .leaf_mesh_arc(id)
                            .is_some_and(|mesh| sc_geom::supports::is_imported_supports(mesh))
                    })
                })
                .unwrap_or(false);
            ui.set_slice_timeline_imported_note(if imported {
                ctr!(
                    "StressCard",
                    "Imported supports: not painted, their tips are not known"
                )
            } else {
                Default::default()
            });
        }
        let (shares, sets) = {
            let held = self.held.borrow();
            let Some(held) = held.as_ref() else {
                return;
            };
            let mut shares = held.tip_shares(at);
            // The frame's worst, where it was checked (#244).
            if let Some((_, found)) = self
                .checked
                .borrow()
                .as_ref()
                .filter(|(checked_for, _)| *checked_for == generation)
            {
                match at {
                    None => raise(&mut shares, &found.worst),
                    Some(layer) => {
                        for extra in found.up_to(layer) {
                            raise(&mut shares, extra);
                        }
                    }
                }
            }
            (shares, held.sets.clone())
        };
        let key = sets_key(&sets);
        let drawn = self
            .pieces
            .borrow()
            .as_ref()
            .filter(|(drawn_for, _)| *drawn_for == key)
            .map(|(_, pieces)| pieces.clone());
        let Some(pieces) = drawn else {
            // Nothing painted over the supports until they are drawn: the
            // pieces of their old shapes go at once.
            self.push_paint();
            self.draw_pieces(key, sets);
            return;
        };
        let tints = support_tints(&pieces, &shares);
        *self.tints.borrow_mut() = Some((generation, Arc::as_ptr(&pieces) as usize, tints));
        self.push_paint();
    }

    /// Draws each support of `sets` once, off the UI thread, unless they
    /// are being drawn already; then paints them.
    fn draw_pieces(self: &Rc<Self>, key: Vec<usize>, sets: Vec<DrawnSet>) {
        if self
            .drawing
            .borrow()
            .as_ref()
            .is_some_and(|(drawing_for, _)| *drawing_for == key)
        {
            return;
        }
        let slot: PiecesSlot = Arc::new(Mutex::new(None));
        *self.drawing.borrow_mut() = Some((key, slot.clone()));
        let spawned = std::thread::Builder::new()
            .name("stress-paint".to_owned())
            .spawn(move || {
                let pieces = support_pieces(&sets);
                if let Ok(mut slot) = slot.lock() {
                    *slot = Some(pieces);
                }
            });
        if spawned.is_ok() {
            self.watch_drawing();
        } else {
            *self.drawing.borrow_mut() = None;
        }
    }

    /// Checks the supports of the review on show as a frame (#244), off the
    /// UI thread, when the card's box asks for it; drops what an older
    /// review found.
    fn check_frame(self: &Rc<Self>) {
        self.stop_check();
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let generation = self.generation.get();
        let job = {
            let held = self.held.borrow();
            held.as_ref().and_then(|held| {
                (ui.get_stress_frame() && !held.loads.cases.is_empty() && !held.sets.is_empty())
                    .then(|| (held.loads.clone(), held.frame.clone(), held.sets.clone()))
            })
        };
        ui.set_slice_timeline_weak_supports(0);
        let waiting_for_forces_slice = ui.get_workspace_section()
            == crate::WorkspaceSection::Supports
            && !ui.get_slice_layers_current();
        let Some((loads, frame, sets)) = job else {
            let had = self.checked.borrow_mut().take().is_some();
            ui.set_slice_timeline_frame_note(Default::default());
            if !ui.get_slicing_in_progress() && !waiting_for_forces_slice {
                ui.set_stress_recalculating(false);
            }
            if had {
                self.draw_supports(self.paint_layer(&ui));
            }
            return;
        };
        if self
            .checked
            .borrow()
            .as_ref()
            .is_some_and(|(checked_for, _)| *checked_for == generation)
        {
            ui.set_slice_timeline_frame_note(self.frame_note().into());
            ui.set_slice_timeline_weak_supports(self.weak_count() as i32);
            if !ui.get_slicing_in_progress() && !waiting_for_forces_slice {
                ui.set_stress_recalculating(false);
            }
            return;
        }
        ui.set_slice_timeline_frame_note(ctr!("StressCard", "Analysing trunks and braces…"));
        let cancel = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(Mutex::new(None));
        *self.checking.borrow_mut() = Some(Checking {
            generation,
            cancel: cancel.clone(),
            slot: slot.clone(),
        });
        let spawned = std::thread::Builder::new()
            .name("support-frame".to_owned())
            .spawn(move || {
                let found = frame_shares(&loads, &frame, &sets, &cancel);
                if let Ok(mut slot) = slot.lock() {
                    *slot = Some(found);
                }
            });
        if spawned.is_err() {
            *self.checking.borrow_mut() = None;
            if !ui.get_slicing_in_progress() && !waiting_for_forces_slice {
                ui.set_stress_recalculating(false);
            }
            return;
        }
        let weak = Rc::downgrade(self);
        self.check_poll.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(60),
            move || {
                if let Some(view) = weak.upgrade() {
                    view.check_tick();
                }
            },
        );
    }

    /// Stops the frame check running, if any.
    fn stop_check(&self) {
        if let Some(checking) = self.checking.borrow_mut().take() {
            checking.cancel.store(true, Ordering::Relaxed);
        }
        self.check_poll.stop();
    }

    /// Takes what the frame check found, once it has.
    fn check_tick(self: &Rc<Self>) {
        let done = {
            let checking = self.checking.borrow();
            let Some(checking) = checking.as_ref() else {
                self.check_poll.stop();
                return;
            };
            let found = checking.slot.lock().ok().and_then(|mut slot| slot.take());
            found.map(|found| (checking.generation, found))
        };
        let Some((generation, found)) = done else {
            return;
        };
        self.check_poll.stop();
        *self.checking.borrow_mut() = None;
        if generation != self.generation.get() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        match found {
            Some(found) => {
                crate::breadcrumbs::note(&format!(
                    "forces: frame on {} layers in {} ms",
                    found.layers.len(),
                    found.took.as_millis()
                ));
                *self.checked.borrow_mut() = Some((generation, Arc::new(found)));
            }
            None => *self.checked.borrow_mut() = None,
        }
        ui.set_slice_timeline_frame_note(self.frame_note().into());
        ui.set_slice_timeline_weak_supports(self.weak_count() as i32);
        let waiting_for_forces_slice = ui.get_workspace_section()
            == crate::WorkspaceSection::Supports
            && !ui.get_slice_layers_current();
        let measured = !ui.get_slicing_in_progress() && !waiting_for_forces_slice;
        // A press of Reinforce planned, or its edit being made (#940).
        let pressing = ui.get_stress_reinforcing() || ui.get_stress_recalculating();
        if measured {
            ui.set_stress_recalculating(false);
        }
        self.layer_asked.set(None);
        self.draw_supports(self.paint_layer(&ui));
        if measured {
            self.press_again(pressing);
        }
    }

    /// How many weak supports Reinforce can widen: braces are left out.
    fn weak_count(&self) -> usize {
        let held = self.held.borrow();
        let checked = self.checked.borrow();
        let (Some(held), Some((checked_for, found))) = (held.as_ref(), checked.as_ref()) else {
            return 0;
        };
        if *checked_for != self.generation.get() {
            return 0;
        }
        let no_help = self.no_help.borrow();
        held.sets
            .iter()
            .zip(held.weak(found))
            .map(|(drawn, weak)| {
                weak.iter()
                    .filter(|(id, u, part)| {
                        !no_help.contains(&(drawn.leaf, id.clone()))
                            && crate::support_run::can_reinforce(&drawn.session, id, *u, *part)
                    })
                    .count()
            })
            .sum()
    }

    /// What a press of Reinforce works on (#247), once the frame of the
    /// review on show is checked and something in it is weak.
    pub(crate) fn reinforce_job(&self) -> Option<crate::support_frame::ReinforceJob> {
        let held = self.held.borrow();
        let checked = self.checked.borrow();
        let (held, (checked_for, found)) = (held.as_ref()?, checked.as_ref()?);
        if *checked_for != self.generation.get() {
            return None;
        }
        let weak = held.weak(found);
        weak.iter()
            .any(|w| !w.is_empty())
            .then(|| crate::support_frame::ReinforceJob {
                loads: held.loads.clone(),
                frame: held.frame.clone(),
                sets: held.sets.clone(),
                weak,
                tips: held.tip_shares(None),
                skip: self.no_help.borrow().clone(),
            })
    }

    /// Where Reinforce tells the supports a widening does not help.
    pub(crate) fn no_help(&self) -> Rc<RefCell<std::collections::HashSet<(NodeId, String)>>> {
        self.no_help.clone()
    }

    /// What the card says of the frame check.
    fn frame_note(&self) -> String {
        let checked = self.checked.borrow();
        let Some((_, found)) = checked.as_ref() else {
            return String::new();
        };
        let seconds = format!("{:.1}", found.took.as_secs_f64());
        match found.peak {
            Some((worst, layer)) => ctr!(
                "StressCard",
                "{} layers: worst {}% at layer {} ({} s)",
                found.layers.len(),
                (worst * 100.0).round() as i64,
                layer + 1,
                seconds
            )
            .to_string(),
            None => ctr!(
                "StressCard",
                "{} layers: nothing pulled ({} s)",
                found.layers.len(),
                seconds
            )
            .to_string(),
        }
    }

    /// Follows the layer on show, as the slider moves and now and then: the
    /// supports are painted for it at once (#936), a colour each.
    fn layer_tick(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if self.held.borrow().is_none() || !ui.get_stress_paint() {
            return;
        }
        self.follow_supports(&ui);
        let key = (self.generation.get(), self.paint_layer(&ui));
        if self.layer_asked.get() != Some(key) {
            self.draw_supports(key.1);
        }
    }

    /// Supports edited since the review on show (a tip moved, a support
    /// added or reinforced): their paint is drawn again on their new shape,
    /// with the loads measured last, until the next review measures them;
    /// the old shapes are not left painted over the new ones. Sets that
    /// came or went take the supports' paint off.
    fn follow_supports(self: &Rc<Self>, ui: &MainWindow) {
        let document = self.ctrl.document();
        let revision = document.scene_revision();
        if self.followed.get() == Some(revision) {
            return;
        }
        self.followed.set(Some(revision));
        let now = document
            .with_scene(|spatial| sets_in_force(spatial, &document.support_sessions()))
            .unwrap_or_default();
        let same_sets = {
            let held = self.held.borrow();
            let Some(held) = held.as_ref() else {
                return;
            };
            let same_leaves = held.sets.len() == now.len()
                && held.sets.iter().zip(&now).all(|(a, b)| a.leaf == b.leaf);
            if same_leaves
                && held
                    .sets
                    .iter()
                    .zip(&now)
                    .all(|(a, b)| Arc::ptr_eq(&a.session, &b.session))
            {
                return;
            }
            same_leaves
        };
        if !same_sets {
            *self.tints.borrow_mut() = None;
            self.push_paint();
            return;
        }
        if let Some(held) = self.held.borrow_mut().as_mut() {
            // A tip made wider holds more: what it held goes up with its
            // area.
            for (set, (was, is)) in held.sets.iter().zip(&now).enumerate() {
                if Arc::ptr_eq(&was.session, &is.session) {
                    continue;
                }
                let before = tip_radii(&was.session);
                for (id, radius) in tip_radii(&is.session) {
                    let Some(&old) = before.get(&id) else {
                        continue;
                    };
                    if old > 0.0 && (radius - old).abs() > 1e-9 {
                        *held.grown.entry((set, id)).or_insert(1.0) *= (radius / old).powi(2);
                    }
                }
            }
            held.sets = now;
        }
        if self.check_when_followed.take() {
            if let Some(presses) = self.presses.borrow_mut().as_mut() {
                presses.landed = true;
            }
            // The frame found before was checked on the supports as they
            // were: check it again on the ones Reinforce made.
            *self.checked.borrow_mut() = None;
            self.draw_supports(self.paint_layer(ui));
            self.check_frame();
            return;
        }
        self.draw_supports(self.paint_layer(ui));
    }

    /// A press of Reinforce is being made (#247): once its supports land,
    /// they are painted with what they hold then.
    pub(crate) fn reinforcing(&self) {
        self.check_when_followed.set(true);
        if let Some(presses) = self.presses.borrow_mut().as_mut() {
            presses.undo_before = Some(self.ctrl.document().undo_len());
            presses.landed = false;
        }
    }

    /// How a press of Reinforce is made, `false` when there is nothing to
    /// press on: what [`Self::press_again`] calls.
    pub(crate) fn set_press(&self, press: Rc<dyn Fn() -> bool>) {
        *self.press.borrow_mut() = Some(press);
    }

    /// A press of Reinforce starts (#940): it presses again by itself up to
    /// `most` times in all, 1 for this press alone.
    pub(crate) fn start_presses(&self, most: u32) {
        *self.presses.borrow_mut() = (most > 1).then_some(Presses {
            left: most - 1,
            made: 1,
            undo_before: None,
            landed: false,
        });
    }

    /// Once the forces are measured on a press that landed: joins it to the
    /// presses before it in one step to undo, and presses again while a
    /// support is weak and presses are left (#940). Anything else stops
    /// the presses: one that made nothing, an edit in between.
    fn press_again(&self, pressing: bool) {
        let Some(presses) = self.presses.borrow_mut().take() else {
            return;
        };
        let document = self.ctrl.document();
        let weak = self.weak_count();
        let after = presses.after_check(pressing, document.undo_len(), weak);
        if presses.landed {
            crate::breadcrumbs::note(&format!(
                "supports: reinforce press {} landed, {weak} weak: {after:?}",
                presses.made
            ));
        }
        let next = match after {
            AfterCheck::Wait(presses) => {
                *self.presses.borrow_mut() = Some(presses);
                return;
            }
            AfterCheck::Stop { join } => {
                if join {
                    document.join_last_steps(2);
                }
                return;
            }
            AfterCheck::Again { join, next } => {
                if join {
                    document.join_last_steps(2);
                }
                next
            }
        };
        *self.presses.borrow_mut() = Some(next);
        let press = self.press.borrow().clone();
        if !press.is_some_and(|press| press()) {
            *self.presses.borrow_mut() = None;
        }
    }

    /// A click on the scene in the Slice tab (#245): the layer it lands on
    /// is shown, and a support clicked is picked, its load drawn over the
    /// chart. A click on nothing lets the picked support go.
    fn slice_clicked(&self, x: f32, y: f32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if self.held.borrow().is_none() {
            return;
        }
        let document = self.ctrl.document();
        let shown = ui.get_selected_layer_index().round().max(0.0) as u32;
        let Some(cut) = document.slice_layer_top_z(shown) else {
            return;
        };
        let Some(hit) = self.ctrl.scene_point_below(x, y, cut as f32) else {
            self.set_picked(Vec::new());
            return;
        };
        let z = f64::from(hit.point[2]);
        let count = ui.get_slice_layer_count().max(0) as u32;
        if let Some(layer) = (0..count).find(|&k| {
            document
                .slice_layer_top_z(k)
                .is_some_and(|top| top >= z - 1e-4)
        }) && layer != shown
        {
            ui.set_selected_layer_index(layer as f32);
            ui.invoke_selected_layer_changed();
        }
        let at = hit.point.map(f64::from);
        let picked = {
            let held = self.held.borrow();
            held.as_ref().and_then(|held| {
                let drawn = held.sets.iter().find(|drawn| drawn.leaf == hit.leaf)?;
                let id = crate::support_run::support_picked_at(&drawn.session, at)?;
                drawn.session.tip_point(&id).map(|tip| (drawn.leaf, tip))
            })
        };
        self.set_picked(picked.into_iter().collect());
    }

    /// Waits for the supports' pieces, then paints them for the layer on
    /// show.
    fn watch_drawing(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.poll.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let drawing = view.drawing.borrow().clone();
                let Some((key, slot)) = drawing else {
                    view.poll.stop();
                    return;
                };
                let done = slot.lock().ok().and_then(|mut s| s.take());
                let Some(pieces) = done else {
                    return;
                };
                view.poll.stop();
                *view.drawing.borrow_mut() = None;
                *view.pieces.borrow_mut() = Some((key, Arc::new(pieces)));
                if let Some(ui) = view.ui.upgrade() {
                    view.draw_supports(view.paint_layer(&ui));
                }
            },
        );
    }

    /// Hands the scene's paint to the view, or takes it off.
    fn push_paint(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !ui.get_stress_paint() || self.held.borrow().is_none() {
            self.ctrl.set_stress(None);
            return;
        }
        let mut paint = self.paint.borrow().clone();
        // The pieces of the sets in force, with their colours for this
        // review: an older drawing is never painted over new shapes.
        let generation = self.generation.get();
        let key = self.held.borrow().as_ref().map(|held| sets_key(&held.sets));
        let pieces = self.pieces.borrow();
        if let (Some((drawn_for, pieces)), Some((painted_for, of, tints))) =
            (pieces.as_ref(), self.tints.borrow().as_ref())
            && Some(drawn_for) == key.as_ref()
            && *painted_for == generation
            && *of == Arc::as_ptr(pieces) as usize
        {
            paint.supports = Some(pieces.pieces.clone());
            paint.tints = Some(tints.clone());
        }
        self.ctrl.set_stress(Some(paint));
    }

    /// The supports picked with the Select tool changed (#245): their load
    /// is drawn over the chart.
    pub(crate) fn set_picked(&self, picked: Vec<(NodeId, [f64; 3])>) {
        *self.picked.borrow_mut() = picked;
        if let Some(ui) = self.ui.upgrade() {
            self.show_picked(&ui);
        }
    }

    /// The tip of the first picked support whose load is known, by index in
    /// the loads.
    fn picked_tip(&self) -> Option<usize> {
        let held = self.held.borrow();
        let held = held.as_ref()?;
        self.picked.borrow().iter().find_map(|(leaf, at)| {
            let set = held.sets.iter().position(|drawn| drawn.leaf == *leaf)?;
            let id = held.sets[set].session.tip_near(*at, PICKED_TIP_MM)?;
            held.owners
                .iter()
                .position(|owner| owner.as_ref() == Some(&(set, id.clone())))
        })
    }

    fn show_picked(&self, ui: &MainWindow) {
        let (path, holds_at, note) = self.picked_line().unwrap_or_default();
        ui.set_slice_timeline_support_path(path.into());
        ui.set_slice_timeline_holds_at(holds_at);
        ui.set_slice_timeline_support_note(note.into());
    }

    /// The picked support's line over the chart, where all its tip holds
    /// stands (0 to 1 from the top), and the line under the chart.
    fn picked_line(&self) -> Option<(String, f32, String)> {
        if self.picked.borrow().is_empty() {
            return None;
        }
        let Some(tip) = self.picked_tip() else {
            return Some((
                String::new(),
                -1.0,
                ctr!(
                    "StressCard",
                    "Picked support: no peel pulls on its tip in this slice."
                )
                .to_string(),
            ));
        };
        let held = self.held.borrow();
        let held = held.as_ref()?;
        let loads = &held.loads;
        let load = &loads.tips[tip];
        let capacity = load.capacity_n.mid;
        let curve = loads.tip_curves.get(tip)?;
        if curve.is_empty() || capacity <= 0.0 {
            return Some((
                String::new(),
                -1.0,
                ctr!(
                    "StressCard",
                    "Picked support: no peel pulls on its tip in this slice."
                )
                .to_string(),
            ));
        }
        let peak = f64::from(curve.iter().copied().fold(0.0f32, f32::max)) / capacity;
        let scale = peak.max(1.0);
        let layers = loads.layer_utilization.len().max(1);
        let span = (layers - 1).max(1) as f64;
        let mut path = String::new();
        for (point, n) in curve.iter().enumerate() {
            let middle =
                (point * loads.curve_layers) as f64 + (loads.curve_layers as f64 - 1.0) / 2.0;
            let x = (middle.min(span) / span * 1000.0).clamp(0.0, 1000.0);
            let y = 100.0 - (f64::from(*n) / capacity / scale).min(1.0) * 100.0;
            path.push_str(&format!(
                "{} {x:.1} {y:.2} ",
                if point == 0 { "M" } else { "L" }
            ));
        }
        let note = ctr!(
            "StressCard",
            "Picked support: hardest pull {} N on layer {}, {} of what its tip holds.",
            format!("{:.2}", load.worst_n),
            load.worst_layer + 1,
            format!("{:.0} %", load.utilization() * 100.0)
        )
        .to_string();
        Some((path, (1.0 - 1.0 / scale) as f32, note))
    }

    /// What the most loaded tip of layer `layer` takes, for the line under
    /// the chart.
    pub(crate) fn layer_note(&self, layer: usize) -> String {
        let held = self.held.borrow();
        let Some(share) = held
            .as_ref()
            .and_then(|held| held.loads.layer_utilization.get(layer).copied())
        else {
            return String::new();
        };
        if share > 0.0 {
            ctr!(
                "StressCard",
                "Most loaded tip: {} of what it holds",
                format!("{:.0} %", share * 100.0)
            )
            .to_string()
        } else {
            ctr!("StressCard", "No tip pulled: the plate holds this layer").to_string()
        }
    }
}

/// What the supports' colours tell, under the chart.
fn supports_caption(at: Option<usize>) -> String {
    match at {
        None => ctr!("StressCard", "Supports: hardest pull over the print").to_string(),
        Some(layer) => ctr!(
            "StressCard",
            "Supports: hardest pull up to layer {}",
            layer + 1
        )
        .to_string(),
    }
}

#[cfg(test)]
#[path = "tests_stress_view.rs"]
mod tests_stress_view;
