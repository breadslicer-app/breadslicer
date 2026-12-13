/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Per-window bridge between the Slice control panel and the scene document. It
//! pushes the panel's view into the window: the printer and resin pickers, the
//! format dropdown and the first-layer-height field. It applies the user's
//! picks to the document, which marks it save-dirty. It keeps the Export button
//! off while the held slice no longer matches what the profiles resolve to,
//! re-reading them when one is saved (#296).

use std::cell::RefCell;
use std::rc::Rc;

use sc_print_primitives::{
    AdaptiveLayers, MaterialId, OutputFormatBinding, PositiveFiniteMm, PrinterId,
};
use sc_sla_formats::PrinterFileFormat;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::MainWindow;
use crate::export_print_file::export_button_enabled;
use crate::preferences_bus::{PreferencesBus, PreferencesChange, Subscription};
use crate::print_selection::PrintDefaults;
use crate::profile_catalog::ProfileCatalog;
use crate::scene_document::{SceneDocument, SceneEvent, SceneSubscription};
use crate::slice_projection::current_layer_values;
use crate::slice_result::{LayerValues, SliceParams, layers_changed};
use crate::slice_selection::{
    FirstLayerHeightInput, PickerModel, format_first_layer_height, parse_first_layer_height,
    slice_panel_view,
};

pub(crate) struct SlicePanelBridge {
    catalog: Rc<RefCell<Rc<ProfileCatalog>>>,
    bus: Rc<PreferencesBus>,
    document: Rc<SceneDocument>,
    ui: slint::Weak<MainWindow>,
    // The ordered ids behind each picker's options, so a picked index resolves
    // back to a profile id.
    printer_ids: RefCell<Vec<PrinterId>>,
    resin_ids: RefCell<Vec<MaterialId>>,
    // The same for the print-format selector, whose handle is the printer
    // profile's own binding.
    print_format_bindings: RefCell<Vec<OutputFormatBinding>>,
    // The printer file of the selected format row, which an export writes.
    // `None` while no row is selected.
    selected_format: RefCell<Option<PrinterFileFormat>>,
    // The printer that the panel shows; a format pick is remembered against it.
    shown_printer: RefCell<Option<PrinterId>>,
    // What the profiles on disk resolve to for the selection in force, so the
    // export gate reads them once per selection, not on every scene edit.
    current_layers: RefCell<LayerValuesCache>,
    // RAII subscriptions kept alive for the window's lifetime; dropping the
    // bridge unsubscribes both.
    document_sub: RefCell<Option<SceneSubscription>>,
    bus_sub: RefCell<Option<Subscription>>,
    // Told after each refresh: the Send card follows the printer in use and
    // the slice held (#631).
    refreshed: RefCell<Option<Rc<dyn Fn()>>>,
}

impl SlicePanelBridge {
    /// Builds the bridge, wires the pick callbacks, subscribes to the document
    /// and the preferences bus, and performs the first refresh. The returned
    /// handle must be kept alive for the window's lifetime (it owns the 2
    /// subscriptions).
    pub(crate) fn install(
        ui: &MainWindow,
        catalog: Rc<RefCell<Rc<ProfileCatalog>>>,
        bus: Rc<PreferencesBus>,
        document: Rc<SceneDocument>,
    ) -> Rc<Self> {
        let bridge = Rc::new(Self {
            catalog,
            bus,
            document,
            ui: ui.as_weak(),
            printer_ids: RefCell::new(Vec::new()),
            resin_ids: RefCell::new(Vec::new()),
            print_format_bindings: RefCell::new(Vec::new()),
            selected_format: RefCell::new(None),
            shown_printer: RefCell::new(None),
            current_layers: RefCell::new(LayerValuesCache::default()),
            document_sub: RefCell::new(None),
            bus_sub: RefCell::new(None),
            refreshed: RefCell::new(None),
        });

        {
            let bridge = bridge.clone();
            ui.on_slice_printer_picked(move |index| bridge.on_printer_picked(index));
        }
        {
            let bridge = bridge.clone();
            ui.on_slice_resin_picked(move |index| bridge.on_resin_picked(index));
        }
        {
            let bridge = bridge.clone();
            ui.on_slice_print_format_picked(move |index| bridge.on_print_format_picked(index));
        }
        {
            let bridge = bridge.clone();
            ui.on_slice_first_layer_height_edited(move |text| {
                bridge.on_first_layer_height_edited(&text)
            });
        }
        {
            let bridge = bridge.clone();
            ui.on_slice_adaptive_layers_changed(move |on, min, max| {
                bridge.on_adaptive_layers_changed(on, min, max)
            });
        }
        {
            // The anti-aliasing (#799): the one Preferences sets, here where
            // the slice is made.
            let bus = bridge.bus.clone();
            ui.on_slice_aa_picked(move |index| {
                let level = crate::aa_level::aa_level_from_combo_index(index);
                bus.update(move |snap| {
                    snap.aa_level = level;
                    PreferencesChange::AaLevel
                });
            });
        }

        {
            // Z anti-aliasing (#814), next to the anti-aliasing.
            let bus = bridge.bus.clone();
            ui.on_slice_z_aa_toggled(move |on| {
                bus.update(move |snap| {
                    snap.z_aa = on;
                    PreferencesChange::AaLevel
                });
            });
        }
        {
            // Mixing the resin before the first layer (#692).
            let bus = bridge.bus.clone();
            ui.on_slice_mix_resin_toggled(move |on| {
                bus.update(move |snap| {
                    snap.mix_resin = on;
                    PreferencesChange::MixResin
                });
            });
        }
        {
            let weak = Rc::downgrade(&bridge);
            let sub = bridge.document.subscribe(move |event| {
                let Some(bridge) = weak.upgrade() else {
                    return;
                };
                if let Some(update) = PanelUpdate::for_scene_event(event) {
                    bridge.apply(update);
                }
            });
            *bridge.document_sub.borrow_mut() = Some(sub);
        }
        {
            let weak = Rc::downgrade(&bridge);
            let sub = bridge.bus.subscribe(move |_snap, change| {
                let Some(bridge) = weak.upgrade() else {
                    return;
                };
                if let Some(update) = PanelUpdate::for_preferences_change(*change) {
                    bridge.apply(update);
                }
            });
            *bridge.bus_sub.borrow_mut() = Some(sub);
        }

        bridge.refresh();
        bridge
    }

    fn apply(&self, update: PanelUpdate) {
        match update {
            PanelUpdate::Full => self.refresh(),
            PanelUpdate::Profiles => {
                self.current_layers.borrow_mut().forget();
                self.refresh();
            }
            PanelUpdate::ExportGate => self.refresh_export_enabled(),
        }
    }

    /// Rebuilds the pickers, the format dropdown and the first-layer-height
    /// field from the scene and the app-wide preferences, and pushes them into
    /// the window.
    fn refresh(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let snapshot = self.bus.snapshot();
        let catalog = self.catalog.borrow().clone();
        let view = slice_panel_view(
            &self.document.print_selection(),
            &PrintDefaults::from(&snapshot),
            &snapshot.output_format_by_printer,
            &snapshot.favourite_printers,
            &snapshot.favourite_resins,
            &catalog,
        );
        let printer = view.printer();
        let resin = view.resin();
        let formats = view.print_format();

        let shown_printer = printer.selected_option().map(|option| option.id.clone());
        // A printer that takes a print over the network shows Send (#630).
        let network = shown_printer
            .as_ref()
            .and_then(|id| catalog.printers().iter().find(|entry| &entry.id == id))
            .and_then(|entry| entry.network.clone());
        ui.set_slice_send_shown(network == Some(sc_print_primitives::NetworkProtocol::Sdcp));
        let format_labels: Vec<SharedString> = formats
            .options
            .iter()
            .map(|option| SharedString::from(option.label.as_str()))
            .collect();
        let selected_format = usize::try_from(formats.selected)
            .ok()
            .and_then(|index| formats.options.get(index))
            .map(|option| option.format);

        // Options before index: writing a fresh model can clamp the index,
        // which is bound in both directions, so the explicit index write must
        // follow.
        ui.set_slice_printer_options(labels_model(printer));
        ui.set_slice_printer_current_index(printer.selected);
        ui.set_slice_resin_options(labels_model(resin));
        ui.set_slice_resin_current_index(resin.selected);
        ui.set_slice_print_format_options(ModelRc::new(VecModel::from(format_labels)));
        ui.set_slice_print_format_current_index(formats.selected);
        let mut notes = formats.refusals.clone();
        if let Some(note) = selected_format.and_then(ramp_note) {
            notes.push(note);
        }
        ui.set_slice_print_format_note(notes.join("\n").into());
        ui.set_slice_first_layer_height_text(
            format_first_layer_height(view.first_layer_height()).into(),
        );
        let adaptive = self.document.print_selection().adaptive_layers;
        let shown = adaptive.unwrap_or(AdaptiveLayers::DEFAULT);
        ui.set_slice_adaptive_on(adaptive.is_some());
        ui.set_slice_adaptive_min(shown.min_mm.value() as f32);
        ui.set_slice_adaptive_max(shown.max_mm.value() as f32);
        ui.set_slice_adaptive_note(adaptive_note(selected_format).into());
        // Mixing the resin (#692) shows for a format that writes it.
        ui.set_slice_mix_resin_shown(selected_format.is_some_and(PrinterFileFormat::mixes_resin));
        // A slice takes the adaptive layers only for a format that keeps
        // them (#60): the runs read the format shown here.
        self.document.set_print_format(selected_format);

        *self.printer_ids.borrow_mut() = printer.options.iter().map(|o| o.id.clone()).collect();
        *self.resin_ids.borrow_mut() = resin.options.iter().map(|o| o.id.clone()).collect();
        *self.print_format_bindings.borrow_mut() =
            formats.options.iter().map(|o| o.binding.clone()).collect();
        *self.selected_format.borrow_mut() = selected_format;
        *self.shown_printer.borrow_mut() = shown_printer;

        self.refresh_export_enabled();
    }

    /// Recomputes whether the export can run, and pushes it to the window. It
    /// leaves the pickers as they are, so it serves the changes that do not
    /// rebuild them.
    fn refresh_export_enabled(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let snapshot = self.bus.snapshot();
        ui.set_slice_aa_index(crate::aa_level::aa_combo_index(snapshot.aa_level));
        // The held slice exports with the anti-aliasing in force (#19): one
        // reopened, brought back for its plate, or with the level changed.
        self.document.follow_aa_level(snapshot.aa_level);
        ui.set_slice_z_aa(snapshot.z_aa);
        self.document.follow_z_aa(snapshot.z_aa);
        ui.set_slice_mix_resin(snapshot.mix_resin);
        self.document.follow_mix_resin(snapshot.mix_resin);
        let selection = self
            .document
            .print_selection()
            .in_force(&PrintDefaults::from(&snapshot));
        let current = SliceParams::for_selection(
            &selection,
            snapshot.aa_level,
            self.document.scene_revision(),
            *self.selected_format.borrow(),
        )
        .map(|params| SliceParams {
            plate: self.document.slice_plate(),
            ..params
        });
        let held = self.document.slice_params();
        let geometry_changed = held
            .as_ref()
            .is_some() && self.document.held_slice_changed();
        // A profile saved in place keeps its id: compare what it resolves to.
        let layers_changed = match (&held, &current) {
            (Some(_), Some(current)) => layers_changed(
                self.document.slice_layer_values(),
                self.current_layers
                    .borrow_mut()
                    .get(current, current_layer_values),
            ),
            _ => false,
        };

        ui.set_slice_export_enabled(export_button_enabled(
            held.as_ref(),
            current.as_ref(),
            geometry_changed,
            layers_changed,
            self.selected_format.borrow().is_some(),
        ));
        let refreshed = self.refreshed.borrow().clone();
        if let Some(refreshed) = refreshed {
            refreshed();
        }
    }

    /// Calls `then` after each refresh of the panel.
    pub(crate) fn on_refreshed(&self, then: Rc<dyn Fn()>) {
        *self.refreshed.borrow_mut() = Some(then);
    }

    /// The app's preferences.
    pub(crate) fn bus(&self) -> Rc<PreferencesBus> {
        self.bus.clone()
    }

    /// The profiles loaded.
    pub(crate) fn catalog(&self) -> Rc<ProfileCatalog> {
        self.catalog.borrow().clone()
    }

    /// The printer and the resin a slice would run with now.
    pub(crate) fn in_force(&self) -> (Option<PrinterId>, Option<MaterialId>) {
        let selection = self
            .document
            .print_selection()
            .in_force(&PrintDefaults::from(&self.bus.snapshot()));
        (
            selection.printer().in_force().cloned(),
            selection.resin().in_force().cloned(),
        )
    }

    /// The printer the slice held was made for, if one is held.
    pub(crate) fn sliced_printer(&self) -> Option<PrinterId> {
        self.document.slice_params().map(|params| params.printer)
    }

    /// Puts `printer`, and `resin` when given, in use, as picking them in
    /// the panel would.
    pub(crate) fn use_profiles(&self, printer: &PrinterId, resin: Option<&MaterialId>) {
        let snapshot = self.bus.snapshot();
        self.document.set_selected_printer(None);
        if snapshot.default_printer.as_ref() != Some(printer) {
            let printer = printer.clone();
            self.bus.update(move |snapshot| {
                snapshot.default_printer = Some(printer);
                PreferencesChange::DefaultPrinter
            });
        }
        if let Some(resin) = resin {
            self.document.set_selected_resin(None);
            if self.bus.snapshot().default_resin.as_ref() != Some(resin) {
                let resin = resin.clone();
                self.bus.update(move |snapshot| {
                    snapshot.default_resin = Some(resin);
                    PreferencesChange::DefaultResin
                });
            }
        }
        self.refresh();
    }

    /// Returns the printer file of the selected format row, or `None` while no
    /// row is selected.
    pub(crate) fn selected_print_format(&self) -> Option<PrinterFileFormat> {
        *self.selected_format.borrow()
    }

    /// One printer in use everywhere (#623): the one picked here is the
    /// app's, so the plate, Preferences and this panel never disagree.
    fn on_printer_picked(&self, index: i32) {
        let Some(id) = resolve(&self.printer_ids.borrow(), index) else {
            return;
        };
        self.document.set_selected_printer(None);
        if self.bus.snapshot().default_printer.as_ref() == Some(&id) {
            self.refresh();
            return;
        }
        self.bus.update(move |snapshot| {
            snapshot.default_printer = Some(id);
            PreferencesChange::DefaultPrinter
        });
    }

    /// One resin in use everywhere, as the printer (#623).
    fn on_resin_picked(&self, index: i32) {
        let Some(id) = resolve(&self.resin_ids.borrow(), index) else {
            return;
        };
        self.document.set_selected_resin(None);
        if self.bus.snapshot().default_resin.as_ref() == Some(&id) {
            self.refresh();
            return;
        }
        self.bus.update(move |snapshot| {
            snapshot.default_resin = Some(id);
            PreferencesChange::DefaultResin
        });
    }

    /// Records the picked printer file on the document, so it travels into the
    /// project file on save, and against the printer it was picked for, so
    /// selecting that printer again restores it.
    fn on_print_format_picked(&self, index: i32) {
        let Some(binding) = resolve(&self.print_format_bindings.borrow(), index) else {
            return;
        };
        if let Some(printer) = self.shown_printer.borrow().clone() {
            let binding = binding.clone();
            self.bus.update(move |snapshot| {
                snapshot.output_format_by_printer.insert(printer, binding);
                PreferencesChange::OutputFormat
            });
        }
        if self.document.set_selected_output_format(Some(binding)) {
            self.refresh();
        }
    }

    /// Applies the adaptive layers switch or one of its heights to the
    /// document (#60): off clears them; on keeps the two heights, the thinner
    /// first, and a height that is not a length keeps the one held.
    fn on_adaptive_layers_changed(&self, on: bool, min: f32, max: f32) {
        let layers = on.then(|| {
            let held = self
                .document
                .print_selection()
                .adaptive_layers
                .unwrap_or(AdaptiveLayers::DEFAULT);
            // The field shows micrometres; the float it hands over is rounded
            // back to them.
            let length = |value: f32, fallback: PositiveFiniteMm| {
                PositiveFiniteMm::new((f64::from(value) * 1000.0).round() / 1000.0)
                    .unwrap_or(fallback)
            };
            AdaptiveLayers::new(length(min, held.min_mm), length(max, held.max_mm))
        });
        if self.document.set_selected_adaptive_layers(layers) {
            self.refresh();
        }
    }

    /// Applies a first-layer-height edit to the document: an empty field clears
    /// the scene's own height, a valid millimetre value sets it, and other text
    /// leaves the value as it is, so the user can finish typing a number.
    fn on_first_layer_height_edited(&self, text: &str) {
        let changed = match parse_first_layer_height(text) {
            FirstLayerHeightInput::Clear => self.document.set_selected_first_layer_height(None),
            FirstLayerHeightInput::Set(height) => {
                self.document.set_selected_first_layer_height(Some(height))
            }
            FirstLayerHeightInput::Invalid => false,
        };
        // A refresh would rewrite the field while the user types. The export
        // gate updates: it compares the new height with the height of the held
        // slice.
        if changed {
            self.refresh_export_enabled();
        }
    }
}

/// What the profiles resolve to for 1 selection: the [`LayerValues`] a slice
/// of it is cut with, read from disk once and kept until the selection changes
/// or the profiles do.
#[derive(Default)]
struct LayerValuesCache {
    entry: Option<(LayerValuesKey, Option<LayerValues>)>,
}

/// The inputs [`LayerValues`] resolve from: the printer, the resin and the
/// per-print first-layer height.
type LayerValuesKey = (PrinterId, MaterialId, Option<PositiveFiniteMm>);

impl LayerValuesCache {
    /// Returns the values for `params`, resolving them with `resolve` only when
    /// the selection differs from the one held.
    fn get(
        &mut self,
        params: &SliceParams,
        resolve: impl FnOnce(&SliceParams) -> Option<LayerValues>,
    ) -> Option<LayerValues> {
        let key = (
            params.printer.clone(),
            params.resin.clone(),
            params.first_layer_height,
        );
        match &self.entry {
            Some((held, values)) if *held == key => *values,
            _ => {
                let values = resolve(params);
                self.entry = Some((key, values));
                values
            }
        }
    }

    /// Drops the held values, so the next [`get`](Self::get) reads the profiles
    /// again.
    fn forget(&mut self) {
        self.entry = None;
    }
}

/// The part of the Slice panel that a change makes stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelUpdate {
    /// The pickers, the format dropdown, the first-layer-height field and the
    /// export gate.
    Full,
    /// A profile changed on disk: what the profiles resolve to, then all of
    /// [`Full`](Self::Full). A saved name shows in the pickers, a saved value
    /// may no longer match the held slice.
    Profiles,
    /// Only whether the export can run.
    ExportGate,
}

impl PanelUpdate {
    /// Returns the update that a document event needs, if any.
    fn for_scene_event(event: SceneEvent) -> Option<Self> {
        match event {
            // The scene's own choices change with the scene.
            SceneEvent::Installed | SceneEvent::Cleared => Some(Self::Full),
            // The held slice may stop describing the plate.
            SceneEvent::Mutated | SceneEvent::Restructured | SceneEvent::SliceChanged => {
                Some(Self::ExportGate)
            }
            SceneEvent::SelectionChanged
            | SceneEvent::UndoStackChanged
            | SceneEvent::DirtyChanged
            | SceneEvent::Painted
            | SceneEvent::PlatesChanged => None,
        }
    }

    /// Returns the update that a preference change needs, if any.
    fn for_preferences_change(change: PreferencesChange) -> Option<Self> {
        match change {
            PreferencesChange::DefaultPrinter | PreferencesChange::DefaultResin => Some(Self::Full),
            // The format labels and the note come from `ctr!`.
            PreferencesChange::Language => Some(Self::Full),
            // The held slice takes the new level (#19) in the export gate's
            // refresh: its contours stay.
            PreferencesChange::AaLevel => Some(Self::ExportGate),
            // The box follows a change made elsewhere (#692).
            PreferencesChange::MixResin => Some(Self::ExportGate),
            PreferencesChange::Profiles => Some(Self::Profiles),
            // A format pick calls the bus while it borrows `shown_printer`,
            // which a refresh writes.
            PreferencesChange::OutputFormat => None,
            PreferencesChange::Theme
            | PreferencesChange::MenuLayout
            | PreferencesChange::ObjectListPanel
            | PreferencesChange::SliceControlPanel
            | PreferencesChange::SliceViewPanel
            | PreferencesChange::LastOpenDir
            | PreferencesChange::LastExportDir
            | PreferencesChange::ExportNameTemplate
            | PreferencesChange::StartDialog
            | PreferencesChange::RepairOnImport
            | PreferencesChange::ReloadOnChange
            | PreferencesChange::CheckUpdates
            | PreferencesChange::DeadZones
            | PreferencesChange::RecentFiles
            | PreferencesChange::ResinPrices
            | PreferencesChange::NetworkPrinters
            | PreferencesChange::PrescanSupports
            | PreferencesChange::SmoothModels
            | PreferencesChange::FrameRate
            | PreferencesChange::Gizmo
            | PreferencesChange::Projection
            | PreferencesChange::LiftModelsOnPlate
            | PreferencesChange::OverhangMap
            | PreferencesChange::FixAllRepeat
            | PreferencesChange::Controls
            | PreferencesChange::HideRaftsUnderPlate
            | PreferencesChange::SupportLinesUnderPlate
            | PreferencesChange::SupportView
            | PreferencesChange::DiagnosticLog
            | PreferencesChange::SilencedMessages => None,
        }
    }
}

/// What the adaptive layers do in `format` (#60): nothing to say for one
/// that keeps a height per layer, or before one is picked.
fn adaptive_note(format: Option<PrinterFileFormat>) -> String {
    match format {
        Some(format) if !format.keeps_layer_heights() => crate::i18n::ctr!(
            "SlicePanel",
            "This format keeps one layer height: the print is sliced with every layer at the layer height."
        )
        .to_string(),
        _ => String::new(),
    }
}

/// What a format that cannot keep the exposure stepping down over the
/// transition layers prints them at (#96), or `None` for one that keeps it.
fn ramp_note(format: PrinterFileFormat) -> Option<String> {
    (!format.keeps_exposure_ramp()).then(|| {
        crate::i18n::ctr!(
            "SlicePanel",
            "This format keeps one exposure for the bottom layers and one for the rest: the transition layers print at the normal exposure."
        )
        .to_string()
    })
}

/// Resolves a picked option index into the id at that position, or `None` when
/// the index is negative or out of range.
fn resolve<Id: Clone>(ids: &[Id], index: i32) -> Option<Id> {
    usize::try_from(index)
        .ok()
        .and_then(|i| ids.get(i).cloned())
}

/// Turns a picker's option labels into a Slint string model.
fn labels_model<Id>(model: &PickerModel<Id>) -> ModelRc<SharedString> {
    let labels: Vec<SharedString> = model
        .options
        .iter()
        .map(|option| SharedString::from(option.label.as_str()))
        .collect();
    ModelRc::new(VecModel::from(labels))
}

#[cfg(test)]
mod panel_update_tests {
    use super::*;

    #[test]
    fn each_scene_event_gives_its_update() {
        let expected = [
            (SceneEvent::Installed, Some(PanelUpdate::Full)),
            (SceneEvent::Cleared, Some(PanelUpdate::Full)),
            (SceneEvent::Mutated, Some(PanelUpdate::ExportGate)),
            (SceneEvent::Restructured, Some(PanelUpdate::ExportGate)),
            (SceneEvent::SliceChanged, Some(PanelUpdate::ExportGate)),
            (SceneEvent::SelectionChanged, None),
            (SceneEvent::UndoStackChanged, None),
            (SceneEvent::DirtyChanged, None),
        ];
        for (event, update) in expected {
            assert_eq!(PanelUpdate::for_scene_event(event), update, "{event:?}");
        }
    }

    #[test]
    fn each_preferences_change_gives_its_update() {
        let expected = [
            (PreferencesChange::DefaultPrinter, Some(PanelUpdate::Full)),
            (PreferencesChange::DefaultResin, Some(PanelUpdate::Full)),
            (PreferencesChange::AaLevel, Some(PanelUpdate::ExportGate)),
            (PreferencesChange::OutputFormat, None),
            (PreferencesChange::Theme, None),
            (PreferencesChange::MenuLayout, None),
            (PreferencesChange::Language, Some(PanelUpdate::Full)),
            (PreferencesChange::ObjectListPanel, None),
            (PreferencesChange::SliceControlPanel, None),
            (PreferencesChange::SliceViewPanel, None),
            (PreferencesChange::LastOpenDir, None),
            (PreferencesChange::StartDialog, None),
            (PreferencesChange::RepairOnImport, None),
            (PreferencesChange::ReloadOnChange, None),
            (PreferencesChange::DeadZones, None),
            (PreferencesChange::RecentFiles, None),
            (PreferencesChange::PrescanSupports, None),
            (PreferencesChange::SmoothModels, None),
            (PreferencesChange::FrameRate, None),
            (PreferencesChange::Gizmo, None),
            (PreferencesChange::Projection, None),
            (PreferencesChange::LiftModelsOnPlate, None),
            (PreferencesChange::OverhangMap, None),
            (PreferencesChange::FixAllRepeat, None),
            (PreferencesChange::Controls, None),
            (PreferencesChange::HideRaftsUnderPlate, None),
            (PreferencesChange::SupportLinesUnderPlate, None),
            (PreferencesChange::DiagnosticLog, None),
            (PreferencesChange::SilencedMessages, None),
            (PreferencesChange::Profiles, Some(PanelUpdate::Profiles)),
        ];
        for (change, update) in expected {
            assert_eq!(
                PanelUpdate::for_preferences_change(change),
                update,
                "{change:?}"
            );
        }
    }

    #[test]
    fn a_remembered_format_needs_no_update() {
        assert_eq!(
            PanelUpdate::for_preferences_change(PreferencesChange::OutputFormat),
            None,
        );
    }
}

#[cfg(test)]
mod layer_values_cache_tests {
    use std::cell::Cell;

    use sc_print_primitives::{AaLevel, ScaleCompensation};

    use super::*;
    use crate::scene_document::SceneRevision;

    fn params(resin: &str) -> SliceParams {
        SliceParams {
            printer: PrinterId::new("elegoo-mars-5").expect("valid id"),
            resin: MaterialId::new(resin).expect("valid id"),
            first_layer_height: None,
            adaptive_layers: None,
            aa_level: AaLevel::Off,
            geometry: SceneRevision::from_top_edit_id(None),
            plate: 0,
            plate_key: None,
        }
    }

    fn values() -> LayerValues {
        let height = PositiveFiniteMm::new(0.05).expect("valid length");
        LayerValues {
            layer_height: height,
            first_layer_height: height,
            scale: ScaleCompensation::NONE,
        }
    }

    #[test]
    fn the_profiles_are_read_once_per_selection_until_forgotten() {
        let reads = Cell::new(0);
        let resolve = |_: &SliceParams| {
            reads.set(reads.get() + 1);
            Some(values())
        };
        let mut cache = LayerValuesCache::default();

        assert_eq!(cache.get(&params("generic-standard"), resolve), Some(values()));
        assert_eq!(cache.get(&params("generic-standard"), resolve), Some(values()));
        assert_eq!(reads.get(), 1, "a scene edit must not read the disk");

        cache.get(&params("generic-abs-like"), resolve);
        assert_eq!(reads.get(), 2, "another resin reads its profile");

        // A profile saved in Preferences (#296).
        cache.forget();
        cache.get(&params("generic-abs-like"), resolve);
        assert_eq!(reads.get(), 3, "a saved profile is read again");
    }
}

#[cfg(test)]
mod bridge_tests {
    use slint::Model;

    use super::*;
    use crate::i18n::ctr;
    use crate::language::InstalledTranslations;
    use crate::preferences_bus::PreferencesSnapshot;
    use crate::test_support::catalog_entries::printer_entry;
    use crate::test_support::language_pick::pick_language;
    use crate::test_support::slint_thread::on_fresh_slint_thread;
    use crate::ui_language::UiLanguage;

    /// Send to printer (#630) shows for a printer that takes a print over the
    /// network, and for no other.
    #[test]
    fn send_to_printer_shows_for_a_network_printer_alone() {
        let shown = on_fresh_slint_thread(|| {
            let sdcp = PrinterId::new("network-printer").expect("valid printer id");
            let plain = PrinterId::new("plain-printer").expect("valid printer id");
            let bus = PreferencesBus::new(PreferencesSnapshot {
                default_printer: Some(sdcp.clone()),
                ..PreferencesSnapshot::for_tests()
            });
            let catalog = ProfileCatalog::from_entries(
                vec![
                    crate::profile_catalog::PrinterCatalogEntry {
                        network: Some(sc_print_primitives::NetworkProtocol::Sdcp),
                        ..printer_entry(sdcp, "Elegoo", [120.0, 68.0, 150.0])
                    },
                    printer_entry(plain.clone(), "Other", [120.0, 68.0, 150.0]),
                ],
                Vec::new(),
            );
            let window = MainWindow::new().expect("the headless platform creates a main window");
            let _bridge = SlicePanelBridge::install(
                &window,
                Rc::new(RefCell::new(Rc::new(catalog))),
                bus.clone(),
                SceneDocument::new(),
            );
            let with_network = window.get_slice_send_shown();
            bus.update(move |snapshot| {
                snapshot.default_printer = Some(plain);
                PreferencesChange::DefaultPrinter
            });
            (with_network, window.get_slice_send_shown())
        });
        assert_eq!(shown, (true, false));
    }

    /// The adaptive layers switch and its heights reach the document's own
    /// choices (#60), the thinner first; the note tells when the format
    /// shown keeps one layer height, and the document learns that format.
    #[test]
    fn the_adaptive_layers_switch_sets_the_document_and_tells_what_the_format_does() {
        use sc_print_primitives::{FormatKind, NonEmptyString, OutputFormatBindings};
        use sc_sla_formats::{CtbVariant, GooVersion};

        let shown = on_fresh_slint_thread(|| {
            let printer = PrinterId::new("listed-printer").expect("valid printer id");
            let bus = PreferencesBus::new(PreferencesSnapshot {
                default_printer: Some(printer.clone()),
                ..PreferencesSnapshot::for_tests()
            });
            let catalog = |format: FormatKind, version: &str| {
                let entry = crate::profile_catalog::PrinterCatalogEntry {
                    output_formats: OutputFormatBindings::new(OutputFormatBinding {
                        format,
                        version: Some(NonEmptyString::new(version).expect("a version")),
                    }),
                    ..printer_entry(printer.clone(), "Alpha", [120.0, 68.0, 150.0])
                };
                Rc::new(ProfileCatalog::from_entries(vec![entry], Vec::new()))
            };
            let catalogs = Rc::new(RefCell::new(catalog(FormatKind::Goo, "v3.0")));
            let window = MainWindow::new().expect("the headless platform creates a main window");
            let document = SceneDocument::new();
            let bridge =
                SlicePanelBridge::install(&window, catalogs.clone(), bus.clone(), document.clone());
            let off = (window.get_slice_adaptive_on(), document.print_format());

            window.invoke_slice_adaptive_layers_changed(true, 0.2, 0.05);
            let on = (
                window.get_slice_adaptive_on(),
                document.print_selection().adaptive_layers,
                window.get_slice_adaptive_note().to_string(),
            );

            *catalogs.borrow_mut() = catalog(FormatKind::Ctb, "v5");
            bridge.apply(PanelUpdate::Profiles);
            let ctb = (
                document.print_format(),
                window.get_slice_adaptive_note().to_string(),
            );

            window.invoke_slice_adaptive_layers_changed(false, 0.05, 0.2);
            let cleared = (
                window.get_slice_adaptive_on(),
                document.print_selection().adaptive_layers,
            );
            (off, on, ctb, cleared)
        });
        let (off, on, ctb, cleared) = shown;
        let mm = |value| PositiveFiniteMm::new(value).expect("a length");
        assert_eq!(off, (false, Some(PrinterFileFormat::Goo(GooVersion::V3_0))));
        assert!(on.0);
        assert_eq!(on.1, Some(AdaptiveLayers::new(mm(0.05), mm(0.2))));
        assert!(on.2.contains("one layer height"), "{}", on.2);
        assert_eq!(ctb.0, Some(PrinterFileFormat::Ctb(CtbVariant::PlainV5)));
        assert_eq!(ctb.1, "");
        assert_eq!(cleared, (false, None));
    }

    #[test]
    fn a_language_change_pushes_the_format_labels_again() {
        let (labels, expected) = on_fresh_slint_thread(|| {
            let printer = PrinterId::new("listed-printer").expect("valid printer id");
            let bus = PreferencesBus::new(PreferencesSnapshot {
                default_printer: Some(printer.clone()),
                ..PreferencesSnapshot::for_tests()
            });
            let catalog = ProfileCatalog::from_entries(
                vec![printer_entry(printer, "Alpha", [120.0, 68.0, 150.0])],
                Vec::new(),
            );
            let window = MainWindow::new().expect("the headless platform creates a main window");
            let _ui_language = UiLanguage::follow(InstalledTranslations::proven_by(&window), &bus);
            let _bridge = SlicePanelBridge::install(
                &window,
                Rc::new(RefCell::new(Rc::new(catalog))),
                bus.clone(),
                SceneDocument::new(),
            );
            window.set_slice_print_format_options(ModelRc::new(VecModel::from(vec![
                SharedString::from("sentinel"),
            ])));
            pick_language(&bus, "es");
            let labels: Vec<String> = window
                .get_slice_print_format_options()
                .iter()
                .map(|label| label.to_string())
                .collect();
            (labels, ctr!("SlicePanel", ".goo (V3.0)").to_string())
        });
        assert_eq!(labels, [expected]);
    }

    #[test]
    fn export_stays_off_while_the_profiles_resolve_other_layer_values() {
        // A resin saved with another scale compensation keeps its id, so only
        // the values it resolves to tell that the held slice is stale (#296).
        use sc_print_glue::PlateContours;
        use sc_print_primitives::{ScaleCompensation, ScaleCompensationPercent};
        use sc_sl1cer::contour::{ContourLayer, ContourStack};
        use sc_sl1cer::profile::LayerSchedule;

        use crate::slice_result::SliceResult;
        use crate::test_support::documents::loaded_document;

        let (with_held_values, with_other_values) = on_fresh_slint_thread(|| {
            let printer = PrinterId::new("elegoo-mars-5").expect("valid id");
            let resin = MaterialId::new("siraya-tech-craft-high-clear").expect("valid id");
            let snapshot = PreferencesSnapshot {
                default_printer: Some(printer.clone()),
                default_resin: Some(resin.clone()),
                ..PreferencesSnapshot::for_tests()
            };
            let aa_level = snapshot.aa_level;
            let bus = PreferencesBus::new(snapshot);
            let catalog = ProfileCatalog::from_entries(
                vec![printer_entry(
                    printer.clone(),
                    "Elegoo",
                    [153.36, 77.76, 165.0],
                )],
                Vec::new(),
            );
            let (document, _) = loaded_document();
            let params = SliceParams {
                printer,
                resin,
                first_layer_height: None,
                adaptive_layers: None,
                aa_level,
                geometry: document.scene_revision(),
                plate: 0,
                plate_key: None,
            };
            let current = current_layer_values(&params).expect("the bundled profiles resolve");
            let hold = |layers: LayerValues| {
                let schedule = LayerSchedule::uniform(0.05, 0.05, 1).expect("a 1-layer schedule");
                let stack = ContourStack::new_unchecked(vec![ContourLayer::new(0.05, vec![])]);
                document.set_slice_result(SliceResult {
                    contours: PlateContours::new(stack, schedule).expect("1 layer for 1 layer"),
                    token: String::new(),
                    params: params.clone(),
                    layers: Some(layers),
                });
            };
            hold(current);
            let window = MainWindow::new().expect("the headless platform creates a main window");
            let _bridge = SlicePanelBridge::install(
                &window,
                Rc::new(RefCell::new(Rc::new(catalog))),
                bus.clone(),
                document.clone(),
            );
            let with_held_values = window.get_slice_export_enabled();

            let shifted = ScaleCompensationPercent::new(current.scale.x.value() + 0.5)
                .expect("within +-10 %");
            hold(LayerValues {
                scale: ScaleCompensation {
                    x: shifted,
                    ..current.scale
                },
                ..current
            });
            (with_held_values, window.get_slice_export_enabled())
        });
        assert!(with_held_values, "a current slice can be exported");
        assert!(!with_other_values, "a stale slice cannot");
    }
}
