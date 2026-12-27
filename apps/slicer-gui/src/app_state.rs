/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use slint::winit_030::winit;
use slint::{CloseRequestResponse, ComponentHandle};

use crate::MainWindow;
use crate::about_window::{WiredAboutWindow, build_about_window};
use crate::app_settings::AppSettings;
use crate::app_settings::file::{LoadOutcome, SettingsFile};
use crate::arrange_run::ArrangeRun;
use crate::autosave::{Autosaver, recovery_line};
use crate::autosave_store::{AutosaveStore, OrphanRun};
use crate::clipboard::{Clipboard, clipboard_from_document_selection};
use crate::cut_run::CutRun;
use crate::default_envelope::DefaultEnvelope;
use crate::error_dialog::{ErrorTexts, InfoTexts, RecoveryChoice};
use crate::graphics_status::GraphicsUnavailable;
use crate::hollow_run::HollowRun;
use crate::i18n::ctr;
use crate::language::InstalledTranslations;
use crate::mesh_loader::{SUPPORTED_MESH_EXTENSIONS, is_project, is_supported_mesh_extension};
use crate::mesh_render::DeviceLoss;
use crate::orient_run::OrientRun;
use crate::pending_load::PendingLoad;
use crate::preferences_bus::{
    PreferencesBus, PreferencesChange, PreferencesSnapshot, Subscription,
};
use crate::preferences_window::{CardActions, SetupStart, WiredPreferences, open_preferences};
use crate::print_selection::PrintDefaults;
use crate::profile_catalog::{CatalogLoad, ProfileCatalog};
use crate::repair_run::RepairRun;
use crate::review_panel::ReviewPanel;
use crate::scene_document::SceneDocument;
use crate::scene_export::{default_export_extension, default_export_stem};
use crate::selection::{LeafId, Selection};
use crate::slice_panel::SlicePanelBridge;
use crate::slice_run::SliceRun;
use crate::split_bodies::SplitBodies;
use crate::start_dialog::{Recovery, StartDialog};
use crate::support_run::SupportRun;
use crate::ui_language::UiLanguage;
use crate::viewport::ViewportController;
use crate::window_prefs::{WindowPreferences, restore_panels};
use crate::wiring::SaveOutcome;

/// What to do only after the user's unsaved work has been handled.
enum SceneChange {
    Open(PathBuf),
    /// The scene goes and the window stays; with `start_dialog`, File >
    /// Close, the start dialog comes back, and without, File > Clear Scene,
    /// the window is left empty.
    Clear {
        start_dialog: bool,
    },
    CloseWindow,
}

mod handoff;
pub(crate) use handoff::receive as receive_handoff;

mod replace_scene_policy {
    use crate::error_dialog::{KeepChangesOffer, ReplaceSceneChoice};

    /// Pre-prompt branch chosen by `open_path_in_window` from the state of the
    /// target window and the dropped/opened path.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum OpenPathAction {
        /// Path extension is not in the supported mesh set; caller should
        /// surface an "Unsupported file type" error dialog.
        RejectUnsupported,
        /// No scene is currently loaded; caller should dispatch the path to the
        /// loader directly.
        DispatchImmediately,
        /// A scene is already loaded; caller should show the replace-scene
        /// confirmation dialog. `offer` controls which "keep your work" buttons
        /// (Save / Export) the dialog shows.
        PromptReplace { offer: KeepChangesOffer },
    }

    /// Post-prompt branch chosen from the user's reply to the replace-scene
    /// confirmation dialog.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum PostPromptAction {
        DiscardThenOpen,
        SaveThenOpen,
        ExportThenOpen,
        NoOp,
    }

    pub(crate) fn decide_open_path_action(
        supported_extension: bool,
        document_loaded: bool,
        document_is_dirty: bool,
        document_saves_in_place: bool,
    ) -> OpenPathAction {
        if !supported_extension {
            return OpenPathAction::RejectUnsupported;
        }
        if !document_loaded {
            return OpenPathAction::DispatchImmediately;
        }
        let offer = if !document_is_dirty {
            KeepChangesOffer::NothingToKeep
        } else if document_saves_in_place {
            KeepChangesOffer::SaveExisting
        } else {
            KeepChangesOffer::SaveAsNew
        };
        OpenPathAction::PromptReplace { offer }
    }

    pub(crate) fn map_replace_choice(choice: ReplaceSceneChoice) -> PostPromptAction {
        match choice {
            ReplaceSceneChoice::Discard => PostPromptAction::DiscardThenOpen,
            ReplaceSceneChoice::Save => PostPromptAction::SaveThenOpen,
            ReplaceSceneChoice::Export => PostPromptAction::ExportThenOpen,
            ReplaceSceneChoice::Cancel => PostPromptAction::NoOp,
        }
    }
}

use replace_scene_policy::{
    OpenPathAction, PostPromptAction, decide_open_path_action, map_replace_choice,
};

mod context_menu_policy {
    /// Visibility flags for the viewport's right-click context menu. Each flag
    /// controls whether the corresponding `MenuItem` is rendered in
    /// `mesh-viewer.slint`; the menu popup itself is suppressed when none of
    /// the flags are set, so a right-click on empty space with an empty
    /// clipboard does not pop an empty menu.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct ContextMenuFlags {
        pub(crate) can_copy: bool,
        pub(crate) can_paste: bool,
        pub(crate) can_delete: bool,
    }

    impl ContextMenuFlags {
        /// Reports whether at least 1 item is visible.
        pub(crate) fn any(self) -> bool {
            self.can_copy || self.can_paste || self.can_delete
        }
    }

    /// Maps the right-click state to the menu's visibility flags:
    /// - `picked_hit` (whether `pick_node_at` returned a node) drives both Copy
    ///   and Delete: both require an object under the cursor;
    /// - `clipboard_has_content` drives Paste alone.
    pub(crate) fn context_menu_flags(
        picked_hit: bool,
        clipboard_has_content: bool,
    ) -> ContextMenuFlags {
        ContextMenuFlags {
            can_copy: picked_hit,
            can_paste: clipboard_has_content,
            can_delete: picked_hit,
        }
    }
}

use context_menu_policy::context_menu_flags;

/// A step of a file drag over a main window.
#[derive(Debug, PartialEq, Eq)]
enum FileDrag {
    /// A file entered the window.
    Hovered,
    /// The file left the window, or the drag ended without a drop.
    HoverCancelled,
    /// The file was dropped on the window.
    Dropped(PathBuf),
}

impl FileDrag {
    /// Returns the drag step that `event` reports, or `None` for any other
    /// window event.
    fn from_winit(event: &winit::event::WindowEvent) -> Option<Self> {
        match event {
            winit::event::WindowEvent::HoveredFile(_) => Some(Self::Hovered),
            winit::event::WindowEvent::HoveredFileCancelled => Some(Self::HoverCancelled),
            winit::event::WindowEvent::DroppedFile(path) => Some(Self::Dropped(path.clone())),
            _ => None,
        }
    }
}

thread_local! {
    /// The Slint thread's `AppState`, for delivering a device loss raised on
    /// another thread, and the files a later launch hands over (#418).
    static DEVICE_LOST_TARGET: RefCell<Weak<AppState>> = const { RefCell::new(Weak::new()) };
}

/// A main window with the objects that live as long as it does.
/// `AppState::main_windows` holds it by value, so closing the window through
/// `on_close_requested` drops all of them in 1 step; the drop of
/// `_subscription` unregisters the window's preferences listener. Holding
/// `window` by value keeps the Slint component alive. `AppState` reaches the
/// window's controller, which holds its pending-load slot, through the window
/// id.
struct WiredMainWindow {
    window: MainWindow,
    controller: Rc<ViewportController>,
    /// Autosaves the window's scene (#18); `None` without a data folder.
    autosaver: Option<Rc<Autosaver>>,
    _subscription: Subscription,
    _drivers: WindowDrivers,
}

/// The drivers of a main window's Slice control panel and of its Slice, Repair
/// and Generate Support actions.
struct WindowDrivers {
    /// The Slice control panel's picker bridge. Held so its document and
    /// preferences-bus subscriptions live as long as the window.
    _slice_panel: Rc<SlicePanelBridge>,
    /// The Slice action driver. Held so its Slint callbacks and progress timer
    /// live as long as the window.
    _slice_run: Rc<SliceRun>,
    /// The Slice tab's Review card. Held so its callbacks and document
    /// subscription live as long as the window.
    _review_panel: Rc<ReviewPanel>,
    /// The Repair action driver. Held so its Slint callbacks live as long as
    /// the window.
    _repair_run: Rc<RepairRun>,
    _arrange_run: Rc<ArrangeRun>,
    _orient_run: Rc<OrientRun>,
    _layer_pixels: Rc<crate::layer_pixels::LayerPixels>,
    /// The Slice tab's resin cost (#101).
    _resin_cost: Rc<crate::resin_cost::ResinCostPanel>,
    /// The Slice tab's layer timeline (#94).
    _layer_timeline: Rc<crate::layer_timeline::LayerTimeline>,
    _cut_run: Rc<CutRun>,
    /// Asks about the supports a file came with (#258).
    _presupported_import: Rc<crate::presupported_import::PresupportedImport>,
    /// Repairs the models that come in and do not slice (#677).
    _repair_on_import: Rc<crate::repair_on_import::RepairOnImport>,
    _reload_from_disk: Rc<crate::reload_from_disk::ReloadRun>,
    _dead_zones: Rc<crate::dead_zones::DeadZones>,
    /// The Slice tab's layer keys (#501).
    _layer_keys: Rc<crate::layer_keys::LayerKeys>,
    _support_run: Rc<SupportRun>,
    _hollow_run: Rc<HollowRun>,
    /// Edit > Split into Bodies and Keep Only This Body. Held so its Slint
    /// callbacks and document subscription live as long as the window.
    _split_bodies: Rc<SplitBodies>,
    /// Send to printer (#630).
    _send_to_printer: Rc<crate::send_to_printer::SendToPrinter>,
}

/// Owns the app-wide state:
///
/// - the `AboutWindow`, created on first use and shared by every main window,
///   and the Preferences card, open over one main window at a time (#670);
/// - the `PreferencesBus`, which holds the preferences and notifies every live
///   window of a change;
/// - the profile catalog, the default printer's envelope, the clipboard, the
///   device-loss flag and the settings saver;
/// - strong handles to each live `MainWindow`, which keep them alive while the
///   event loop runs.
///
/// Per-window state (scene, camera, GPU renderer, per-window error dialogs)
/// stays inside `ViewportController`, 1 instance per `MainWindow`. Closures
/// installed on a `MainWindow` that need to reach `AppState` hold a
/// `Weak<AppState>`, so the window->closure->AppState->window graph forms no
/// strong-reference cycle.
pub(crate) struct AppState {
    about_window: RefCell<Option<WiredAboutWindow>>,
    /// Printer & resin (#151), and the first run (#608).
    setup_window: RefCell<Option<crate::setup_window::WiredSetupWindow>>,
    preferences_window: RefCell<Option<WiredPreferences>>,
    main_windows: RefCell<HashMap<u64, WiredMainWindow>>,
    next_window_id: Cell<u64>,
    prefs: Rc<PreferencesBus>,
    /// The merged printer and material catalog that the Preferences window and
    /// the Slice panels read. Behind a shared handle, so the Preferences window
    /// can rebuild it after a change to the user library, without a restart.
    catalog: Rc<RefCell<Rc<ProfileCatalog>>>,
    /// The plate of the app's default printer, which every window shows.
    default_envelope: Rc<DefaultEnvelope>,
    /// App-wide copy / paste clipboard. Populated from any window's current
    /// selection by `copy_selection`; consumed by the paste path which lives on
    /// the viewport controller. `None` until the user has performed the first
    /// copy.
    clipboard: RefCell<Option<Clipboard>>,
    /// The shared device's lost-device flag.
    device_loss: DeviceLoss,
    /// This run's autosaves (#18); `None` without a data folder.
    autosave: Option<Rc<AutosaveStore>>,
    /// Keeps the UI language equal to the preference. Set when the first window
    /// is created: Slint can select a language only once a component exists.
    ui_language: OnceCell<UiLanguage>,
    /// Per window, its start dialog (#381), once it has shown there: at
    /// launch, or after the person emptied the scene (#397).
    start_dialogs: RefCell<HashMap<u64, Rc<StartDialog>>>,
    /// Per window, the files of a drop not yet opened: the OS hands a drop
    /// of several files over one by one, and they open together (#384).
    dropped: RefCell<HashMap<u64, Vec<PathBuf>>>,
    /// The main window focused last: files a later launch hands over go
    /// there (#418).
    focused_window: Cell<Option<u64>>,
    /// Files later launches handed over, by what opens together, waiting
    /// for their window to be free (#418).
    handoffs: RefCell<VecDeque<crate::launch_files::LaunchGroup>>,
    /// Whether a timer will try `handoffs` again.
    handoff_retry: Cell<bool>,
    // Bus subscription owned by AppState. It runs on every `bus.update`;
    // dropping it unregisters. Stored here so it lives as long as `AppState`.
    // It holds the only `Sender` clone of the settings saver; dropping it lets
    // the saver thread observe channel-closed and exit its recv loop.
    _settings_sub: Subscription,
    // RAII handle that joins the settings-saver worker thread. Declared after
    // `_settings_sub` so the subscription's `Sender` is dropped first;
    // otherwise the join would deadlock waiting for the worker to exit while
    // the worker is still blocked on `recv`.
    _settings_saver: SettingsSaverJoin,
}

/// RAII handle joining the settings-saver thread on drop. The worker owns the
/// `AppSettings` instance and writes to disk off the Slint event-loop thread;
/// joining on drop makes the last save complete before the process exits.
struct SettingsSaverJoin {
    join: Option<JoinHandle<()>>,
}

impl Drop for SettingsSaverJoin {
    fn drop(&mut self) {
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Runs the settings-saver worker loop. Blocks on `recv`; on each wake drains
/// any further pending snapshots via `try_recv`, so a burst of rapid preference
/// changes collapses to a single `on_snapshot` call. Returns when every
/// `Sender` clone is dropped.
fn run_settings_saver_loop<F>(rx: mpsc::Receiver<PreferencesSnapshot>, mut on_snapshot: F)
where
    F: FnMut(&PreferencesSnapshot),
{
    while let Ok(mut snap) = rx.recv() {
        while let Ok(latest) = rx.try_recv() {
            snap = latest;
        }
        on_snapshot(&snap);
    }
}

/// Copies every persisted preference out of a live snapshot into the on-disk
/// settings model. The single place the 2 representations are mapped, so the
/// saver thread and its tests stay in agreement.
fn apply_snapshot_to_settings(settings: &mut AppSettings, snap: &PreferencesSnapshot) {
    settings.set_theme(snap.theme);
    settings.set_menu_layout(snap.menu_layout);
    settings.set_language(snap.language);
    settings.set_default_printer(snap.default_printer.clone());
    settings.set_default_resin(snap.default_resin.clone());
    settings.set_favourite_printers(snap.favourite_printers.clone());
    settings.set_favourite_resins(snap.favourite_resins.clone());
    settings.set_output_format_by_printer(snap.output_format_by_printer.clone());
    settings.set_aa_level(snap.aa_level);
    settings.set_z_aa(snap.z_aa);
    settings.set_prescan_supports(snap.prescan_supports);
    settings.set_smooth_models(snap.smooth_models);
    settings.set_frame_rate(snap.frame_rate);
    settings.set_gizmo_style(snap.gizmo_style);
    settings.set_gizmo_size(snap.gizmo_size);
    settings.set_orthographic_view(snap.orthographic_view);
    settings.set_lift_models_on_plate(snap.lift_models_on_plate);
    settings.set_overhang_map(snap.overhang_map);
    settings.set_fix_all_repeat(snap.fix_all_repeat);
    settings.set_controls_layout(snap.controls_layout);
    settings.set_hide_rafts_under_plate(snap.hide_rafts_under_plate);
    settings.set_support_lines_under_plate(snap.support_lines_under_plate);
    settings.set_support_view(snap.support_view);
    settings.set_silenced_messages(snap.silenced_messages.clone());
    settings.set_object_list_visible(snap.object_list_visible);
    settings.set_object_list_anchor_right(snap.object_list_anchor_right);
    settings.set_object_list_anchor_bottom(snap.object_list_anchor_bottom);
    settings.set_object_list_offset_x(snap.object_list_offset_x);
    settings.set_object_list_offset_y(snap.object_list_offset_y);
    settings.set_object_list_width(snap.object_list_width);
    settings.set_object_list_height(snap.object_list_height);
    settings.set_object_list_minimized(snap.object_list_minimized);
    settings.set_slice_panel_anchor_right(snap.slice_panel_anchor_right);
    settings.set_slice_panel_anchor_bottom(snap.slice_panel_anchor_bottom);
    settings.set_slice_panel_offset_x(snap.slice_panel_offset_x);
    settings.set_slice_panel_offset_y(snap.slice_panel_offset_y);
    settings.set_slice_panel_width(snap.slice_panel_width);
    settings.set_slice_panel_height(snap.slice_panel_height);
    settings.set_slice_view_visible(snap.slice_view_visible);
    settings.set_slice_view_anchor_right(snap.slice_view_anchor_right);
    settings.set_slice_view_anchor_bottom(snap.slice_view_anchor_bottom);
    settings.set_slice_view_offset_x(snap.slice_view_offset_x);
    settings.set_slice_view_offset_y(snap.slice_view_offset_y);
    settings.set_slice_view_width(snap.slice_view_width);
    settings.set_slice_view_height(snap.slice_view_height);
    settings.set_slice_view_minimized(snap.slice_view_minimized);
    settings.set_last_open_dir(snap.last_open_dir.clone());
    settings.set_last_export_dir(snap.last_export_dir.clone());
    settings.set_export_name_template(&snap.export_name_template);
    settings.set_show_start_dialog(snap.show_start_dialog);
    settings.set_repair_on_import(snap.repair_on_import);
    settings.set_reload_on_change(snap.reload_on_change);
    settings.set_check_updates(snap.check_updates);
    settings.set_recent_files(snap.recent_files.clone());
    settings.set_resin_prices(snap.resin_prices.clone());
    settings.set_dead_zones(snap.dead_zones.clone());
}

/// Saves the changes that `snap` makes to `base` into `file`, and returns the
/// base of the next save: the settings with `snap` applied when the save
/// succeeded, `base` when it failed, so that the next save carries the failed
/// change again.
fn save_snapshot(
    file: Option<&SettingsFile>,
    base: AppSettings,
    snap: &PreferencesSnapshot,
) -> AppSettings {
    let mut ours = base.clone();
    apply_snapshot_to_settings(&mut ours, snap);
    let saved = match file {
        Some(file) => file.save_changes(&base, &ours),
        None => Err(std::io::Error::other("no config directory available")),
    };
    match saved {
        Ok(()) => ours,
        Err(err) => {
            eprintln!("Failed to save settings: {err}");
            base
        }
    }
}

/// Spawns the settings-saver worker thread. Its first step replaces an unusable
/// file with the defaults, so that the UI thread never writes; then each
/// coalesced snapshot goes through [`save_snapshot`]. With no file (the
/// platform gives no home directory), each save logs an error.
fn spawn_settings_saver(
    file: Option<SettingsFile>,
    loaded: LoadOutcome,
) -> std::io::Result<(Sender<PreferencesSnapshot>, SettingsSaverJoin)> {
    let (tx, rx) = mpsc::channel::<PreferencesSnapshot>();
    let join = thread::Builder::new()
        .name("settings-saver".into())
        .spawn(move || {
            if let Some(file) = &file {
                file.reset_if_unusable(&loaded);
            }
            let mut base = loaded.settings();
            run_settings_saver_loop(rx, |snap| {
                base = save_snapshot(file.as_ref(), std::mem::take(&mut base), snap);
            });
        })?;
    Ok((tx, SettingsSaverJoin { join: Some(join) }))
}

/// Subscribes `window` to the preferences of `bus`: each change applies them to
/// the window, a `DefaultPrinter` or `Profiles` change also shows the default
/// plate again in `controller` (a saved printer profile can change its size or
/// name, #326), and a `Language` change makes
/// `controller` build its texts again. `envelope` and `UiLanguage` must
/// subscribe to `bus` first, so that the listener reads the new plate and the
/// new language.
/// Shows the default printer's plate in `controller`, with the printer's
/// name on its front tab.
fn show_envelope(controller: &ViewportController, envelope: &DefaultEnvelope) {
    controller.set_build_volume(envelope.current());
    controller.set_plate_printer_name(envelope.printer_name());
}

fn subscribe_window_preferences(
    bus: &Rc<PreferencesBus>,
    window: &MainWindow,
    controller: Rc<ViewportController>,
    envelope: Rc<DefaultEnvelope>,
) -> Subscription {
    let window = window.as_weak();
    bus.subscribe(move |snap, change| {
        if let Some(w) = window.upgrade() {
            w.apply_preferences(snap);
        }
        // One printer and one resin in use (#623): a scene's own choice,
        // kept from an older project, gives way to the one just picked, so
        // the plate and the print setup show the same printer.
        if matches!(change, PreferencesChange::DefaultPrinter) {
            controller.document().set_selected_printer(None);
        }
        if matches!(change, PreferencesChange::DefaultResin) {
            controller.document().set_selected_resin(None);
        }
        if matches!(
            change,
            PreferencesChange::DefaultPrinter | PreferencesChange::Profiles
        ) {
            show_envelope(&controller, &envelope);
        }
        if matches!(change, PreferencesChange::Language) {
            controller.refresh_texts();
        }
        if matches!(change, PreferencesChange::SmoothModels) {
            crate::mesh_render::set_smooth_models(snap.smooth_models);
            controller.upload_scene_again();
        }
        if matches!(change, PreferencesChange::FrameRate) {
            crate::frame_rate::set_frame_rate_cap(snap.frame_rate);
        }
        if matches!(change, PreferencesChange::Gizmo) {
            controller.set_gizmo_prefs(snap.gizmo_style, snap.gizmo_size);
        }
    })
}

impl AppState {
    /// The app, with the profile catalog that `catalog` reads.
    pub(crate) fn new(
        device_loss: DeviceLoss,
        catalog: CatalogLoad,
    ) -> Result<Rc<Self>, Box<dyn Error>> {
        let settings_file = SettingsFile::platform_default();
        let loaded = settings_file
            .as_ref()
            .map_or(LoadOutcome::NotRead, SettingsFile::load);
        let settings = loaded.settings();
        crate::startup_timing::mark("settings");
        let catalog = Rc::new(RefCell::new(Rc::new(catalog.finish())));
        crate::startup_timing::mark("profile catalog");
        crate::mesh_render::set_smooth_models(settings.smooth_models());
        crate::frame_rate::set_frame_rate_cap(settings.frame_rate());
        let snapshot = PreferencesSnapshot {
            theme: settings.theme(),
            menu_layout: settings.menu_layout(),
            language: settings.language(),
            default_printer: settings.default_printer(),
            default_resin: settings.default_resin(),
            favourite_printers: settings.favourite_printers(),
            favourite_resins: settings.favourite_resins(),
            output_format_by_printer: settings.output_format_by_printer(),
            aa_level: settings.aa_level(),
            z_aa: settings.z_aa(),
            prescan_supports: settings.prescan_supports(),
            smooth_models: settings.smooth_models(),
            frame_rate: settings.frame_rate(),
            gizmo_style: settings.gizmo_style(),
            gizmo_size: settings.gizmo_size(),
            orthographic_view: settings.orthographic_view(),
            lift_models_on_plate: settings.lift_models_on_plate(),
            overhang_map: settings.overhang_map(),
            fix_all_repeat: settings.fix_all_repeat(),
            controls_layout: settings.controls_layout(),
            hide_rafts_under_plate: settings.hide_rafts_under_plate(),
            support_lines_under_plate: settings.support_lines_under_plate(),
            support_view: settings.support_view(),
            // Never stored: the log runs until the app closes and every launch
            // starts with it off (#74).
            diagnostic_log: false,
            silenced_messages: settings.silenced_messages(),
            object_list_visible: settings.object_list_visible(),
            object_list_anchor_right: settings.object_list_anchor_right(),
            object_list_anchor_bottom: settings.object_list_anchor_bottom(),
            object_list_offset_x: settings.object_list_offset_x(),
            object_list_offset_y: settings.object_list_offset_y(),
            object_list_width: settings.object_list_width(),
            object_list_height: settings.object_list_height(),
            object_list_minimized: settings.object_list_minimized(),
            slice_panel_anchor_right: settings.slice_panel_anchor_right(),
            slice_panel_anchor_bottom: settings.slice_panel_anchor_bottom(),
            slice_panel_offset_x: settings.slice_panel_offset_x(),
            slice_panel_offset_y: settings.slice_panel_offset_y(),
            slice_panel_width: settings.slice_panel_width(),
            slice_panel_height: settings.slice_panel_height(),
            slice_view_visible: settings.slice_view_visible(),
            slice_view_anchor_right: settings.slice_view_anchor_right(),
            slice_view_anchor_bottom: settings.slice_view_anchor_bottom(),
            slice_view_offset_x: settings.slice_view_offset_x(),
            slice_view_offset_y: settings.slice_view_offset_y(),
            slice_view_width: settings.slice_view_width(),
            slice_view_height: settings.slice_view_height(),
            slice_view_minimized: settings.slice_view_minimized(),
            last_open_dir: settings.last_open_dir(),
            last_export_dir: settings.last_export_dir(),
            export_name_template: settings.export_name_template(),
            show_start_dialog: settings.show_start_dialog(),
            repair_on_import: settings.repair_on_import(),
            reload_on_change: settings.reload_on_change(),
            check_updates: settings.check_updates(),
            recent_files: settings.recent_files(),
            resin_prices: settings.resin_prices(),
            dead_zones: settings.dead_zones(),
        };
        let prefs = PreferencesBus::new(snapshot);
        // Loads and saves put their files in the recent list (#381).
        crate::recent_files::record_to(&prefs);

        // Persistence runs on a dedicated worker thread: the subscription
        // forwards each updated snapshot to it over an `mpsc` channel and the
        // worker writes to disk. Off-loading the write keeps the Slint event
        // loop responsive on slow / network-mounted / nearly-full config
        // directories.
        let (saver_tx, settings_saver) = spawn_settings_saver(settings_file, loaded)?;
        let settings_sub = prefs.subscribe(move |snap, change| {
            // A profile change leaves the snapshot as it was: nothing to write.
            if *change == PreferencesChange::Profiles {
                return;
            }
            // Channel send is non-blocking; failure means the worker has
            // already exited, which only happens at shutdown.
            let _ = saver_tx.send(snap.clone());
        });

        let default_envelope = DefaultEnvelope::new(&prefs, catalog.clone());

        let app = Rc::new(Self {
            about_window: RefCell::new(None),
            setup_window: RefCell::new(None),
            preferences_window: RefCell::new(None),
            main_windows: RefCell::new(HashMap::new()),
            next_window_id: Cell::new(0),
            prefs,
            catalog,
            default_envelope,
            clipboard: RefCell::new(None),
            dropped: RefCell::new(HashMap::new()),
            focused_window: Cell::new(None),
            handoffs: RefCell::new(VecDeque::new()),
            handoff_retry: Cell::new(false),
            device_loss,
            autosave: AutosaveStore::platform_root().map(|root| Rc::new(AutosaveStore::new(root))),
            ui_language: OnceCell::new(),
            start_dialogs: RefCell::new(HashMap::new()),
            _settings_sub: settings_sub,
            _settings_saver: settings_saver,
        });
        DEVICE_LOST_TARGET.with(|target| *target.borrow_mut() = Rc::downgrade(&app));
        crate::startup_timing::mark("app state");
        Ok(app)
    }

    /// Delivers a device loss to this thread's `AppState`, if one exists.
    pub(crate) fn dispatch_device_lost(reason: String) {
        let target = DEVICE_LOST_TARGET.with(|target| target.borrow().upgrade());
        if let Some(app) = target {
            app.on_device_lost(reason);
        }
    }

    /// Takes every window off the lost device (renderer dropped, loads refused
    /// with the reason) and tells the user once per process.
    fn on_device_lost(&self, reason: String) {
        let windows = self.main_windows.borrow();
        for wired in windows.values() {
            wired.controller.handle_rendering_teardown();
            wired.controller.loader().note_device_lost();
        }
        if !self.device_loss.take_report() {
            return;
        }
        if let Some(wired) = windows.values().next() {
            wired.controller.dialogs().show_error(move || ErrorTexts {
                heading: ctr!("ErrorDialog", "The graphics device was lost"),
                context: None,
                message: GraphicsUnavailable::DeviceLost.message().into(),
                details: reason.as_str().into(),
            });
        }
    }

    /// Creates, wires and shows a new `MainWindow`, and returns its id.
    pub(crate) fn spawn_main_window(self: &Rc<Self>) -> Result<u64, Box<dyn Error>> {
        let ui = MainWindow::new()?;
        crate::startup_timing::mark("main window component");
        crate::breadcrumbs::note("window: opened");
        self.on_first_window(&ui);
        crate::startup_timing::mark("translations");
        // Static platform flag consumed by the View menu to show the correct
        // fullscreen accelerator (Cmd+Ctrl+F on macOS, F11 elsewhere). Slint
        // has no compile-time platform branch, so the choice is made here and
        // pushed into the UI.
        ui.set_is_macos(cfg!(target_os = "macos"));
        ui.set_app_name(crate::APP_NAME.into());
        let snapshot = self.prefs.snapshot();
        ui.apply_preferences(&snapshot);
        restore_panels(&ui, &snapshot);
        let document = SceneDocument::new();
        let ctrl = Rc::new(ViewportController::new(
            &ui,
            document,
            Rc::new(PendingLoad::new()),
            self.device_loss.clone(),
            &self.prefs,
        ));
        ctrl.register_document_listener();
        ctrl.install_thumbnailer();
        crate::startup_timing::mark("viewport controller");
        // Bus listeners run on `update` only, so the window gets the current
        // build volume here, and the subscription below delivers each later
        // change.
        show_envelope(&ctrl, &self.default_envelope);

        let id = self.next_window_id.get();
        let open_app = Rc::downgrade(self);
        crate::wiring::wire_main_window(
            &ui,
            ctrl.clone(),
            self.prefs.clone(),
            Rc::new(move |path| {
                if let Some(app) = open_app.upgrade() {
                    app.replace_scene_with(id, path);
                }
            }),
            {
                let open_app = Rc::downgrade(self);
                Rc::new(move |paths| {
                    if let Some(app) = open_app.upgrade() {
                        app.open_paths_in_window(id, paths);
                    }
                })
            },
        )?;
        crate::startup_timing::mark("window wiring");
        let drivers = self.install_window_drivers(&ui, &ctrl);
        crate::startup_timing::mark("window drivers");
        self.wire_app_level_menus(&ui, &ctrl);

        self.next_window_id.set(id.wrapping_add(1));
        // A new window comes up in front, before it reports the focus.
        self.note_focus(id);
        let autosaver = self
            .autosave
            .as_ref()
            .map(|store| Autosaver::install(id, store.clone(), &ctrl, self.prefs.clone()));
        self.wire_clipboard(&ui, id);
        self.wire_context_menu(&ui, &ctrl, id);
        let subscription = subscribe_window_preferences(
            &self.prefs,
            &ui,
            ctrl.clone(),
            self.default_envelope.clone(),
        );
        self.wire_window_events(&ui, id);
        self.wire_start_dialog_again(&ctrl, id);
        crate::startup_timing::mark("window menus, autosave and events");

        crate::window_chrome::wire(&ui);
        // Open at a share of the monitor from the very first frame when the
        // platform can report its size ahead of `show()`.
        let fitted = crate::window_placement::fit_before_show(&ui);
        ui.show()?;
        crate::startup_timing::mark("window show");
        crate::window_chrome::after_show(&ui);
        // The winit window only exists once shown; set the taskbar icon here so
        // the live window matches the executable resource.
        crate::window_icon::apply(ui.window());
        if !fitted {
            crate::window_placement::fit_to_screen(&ui);
        }
        crate::startup_timing::mark("window icon and placement");
        self.main_windows.borrow_mut().insert(
            id,
            WiredMainWindow {
                window: ui,
                controller: ctrl,
                autosaver,
                _subscription: subscription,
                _drivers: drivers,
            },
        );
        Ok(id)
    }

    /// Puts the language preference in force from `ui` on, at the first call;
    /// later calls do nothing. Slint can select a language only once the thread
    /// has a component.
    fn on_first_window(&self, ui: &MainWindow) {
        self.ui_language
            .get_or_init(|| UiLanguage::follow(InstalledTranslations::proven_by(ui), &self.prefs));
    }

    /// Installs on `ui` the drivers of the Slice control panel and of the
    /// Slice, Repair and Generate Support actions, and wires the printer-file
    /// export to the control panel.
    fn install_window_drivers(
        &self,
        ui: &MainWindow,
        ctrl: &Rc<ViewportController>,
    ) -> WindowDrivers {
        let slice_panel = SlicePanelBridge::install(
            ui,
            self.catalog.clone(),
            self.prefs.clone(),
            ctrl.document(),
        );
        crate::export_print_file::wire_export_print_file(ui, ctrl.clone(), slice_panel.clone());
        let send_to_printer =
            crate::send_to_printer::SendToPrinter::install(ui, ctrl.clone(), slice_panel.clone());
        crate::printer_settings_import::wire(
            ui,
            self.catalog.clone(),
            self.prefs.clone(),
            ctrl.dialogs(),
        );
        let repair_run = RepairRun::install(ui, ctrl.document(), ctrl.dialogs(), ctrl.clone());
        let arrange_run = ArrangeRun::install(ui, ctrl.document(), ctrl.dialogs(), ctrl.clone());
        let support_run = SupportRun::install(
            ui,
            self.prefs.clone(),
            ctrl.document(),
            ctrl.dialogs(),
            ctrl.clone(),
        );
        {
            // Fill bed and Arrange measure a model with no supports yet with
            // the ones it will get (#556).
            let supports = Rc::downgrade(&support_run);
            arrange_run.set_forecast(Rc::new(move || {
                supports
                    .upgrade()
                    .map(|run| run.forecast_ctx())
                    .unwrap_or_else(|| crate::support_forecast::ForecastCtx {
                        request: Default::default(),
                        lift_to_mm: None,
                        raft_top_mm: 0.0,
                    })
            }));
        }
        let orient_run = OrientRun::install(
            ui,
            ctrl.document(),
            ctrl.dialogs(),
            ctrl.clone(),
            support_run.clone(),
        );
        let cut_run = CutRun::install(ui, ctrl.document(), ctrl.dialogs(), ctrl.clone());
        let hollow_run = HollowRun::install(ui, ctrl.document(), ctrl.dialogs(), ctrl.clone());
        hollow_run.set_repair(repair_run.clone());
        // The Review card applies its fixes through the support and hollow
        // drivers, and the Slice driver hands it each slice's findings.
        let review_panel = ReviewPanel::install(
            ui,
            self.prefs.clone(),
            ctrl.document(),
            ctrl.clone(),
            support_run.clone(),
            hollow_run.clone(),
        );
        // A suction cup's row turns the model with the Orient tool (#128).
        review_panel.set_orient(orient_run.clone());
        let slice_run = SliceRun::install(
            ui,
            self.prefs.clone(),
            ctrl.document(),
            ctrl.dialogs(),
            review_panel.clone(),
            repair_run.clone(),
            ctrl.clone(),
        );
        crate::export_print_file::wire_export_every_plate(
            ui,
            ctrl.clone(),
            slice_panel.clone(),
            slice_run.clone(),
        );
        crate::plate_sheet::wire(ui, ctrl.clone(), self.prefs.clone());
        crate::dead_pixels::wire(ui, ctrl.clone(), self.prefs.clone());
        let split_bodies = SplitBodies::install(ui, ctrl.document(), ctrl.dialogs(), ctrl.clone());
        let presupported_import = crate::presupported_import::PresupportedImport::install(
            ui,
            ctrl.document(),
            ctrl.dialogs(),
        );
        let repair_on_import = crate::repair_on_import::RepairOnImport::install(
            ctrl.document(),
            ctrl.dialogs(),
            self.prefs.clone(),
            repair_run.clone(),
            Some(presupported_import.clone()),
        );
        let reload_from_disk = crate::reload_from_disk::ReloadRun::install(
            ui,
            ctrl.document(),
            hollow_run.clone(),
            self.prefs.clone(),
            ctrl.clone(),
        );
        let dead_zones = crate::dead_zones::DeadZones::install(
            ui,
            self.prefs.clone(),
            ctrl.document(),
            ctrl.clone(),
        );
        let layer_keys = crate::layer_keys::LayerKeys::install(ui);
        let layer_pixels = crate::layer_pixels::LayerPixels::install(
            ui,
            ctrl.document(),
            ctrl.clone(),
            slice_panel.clone(),
        );
        let resin_cost = crate::resin_cost::ResinCostPanel::install(
            ui,
            self.prefs.clone(),
            ctrl.document(),
            ctrl.clone(),
        );
        let layer_timeline =
            crate::layer_timeline::LayerTimeline::install(ui, ctrl.clone(), review_panel.clone());
        {
            let stress = Rc::downgrade(layer_timeline.stress());
            support_run.on_chosen(move |picked| {
                if let Some(stress) = stress.upgrade() {
                    stress.set_picked(picked);
                }
            });
            // Reinforce weak spots (#247): what the frame found, widened.
            let stress = Rc::downgrade(layer_timeline.stress());
            let supports = Rc::downgrade(&support_run);
            let window = ui.as_weak();
            ui.on_stress_reinforce(move || {
                let (Some(stress), Some(supports), Some(ui)) =
                    (stress.upgrade(), supports.upgrade(), window.upgrade())
                else {
                    return;
                };
                if let Some(job) = stress.reinforce_job() {
                    stress.reinforcing();
                    supports.reinforce(&ui, job, stress.no_help());
                }
            });
        }
        WindowDrivers {
            _send_to_printer: send_to_printer,
            _layer_pixels: layer_pixels,
            _resin_cost: resin_cost,
            _layer_timeline: layer_timeline,
            _hollow_run: hollow_run,
            _split_bodies: split_bodies,
            _presupported_import: presupported_import,
            _repair_on_import: repair_on_import,
            _reload_from_disk: reload_from_disk,
            _dead_zones: dead_zones,
            _layer_keys: layer_keys,
            _slice_panel: slice_panel,
            _slice_run: slice_run,
            _review_panel: review_panel,
            _repair_run: repair_run,
            _arrange_run: arrange_run,
            _orient_run: orient_run,
            _cut_run: cut_run,
            _support_run: support_run,
        }
    }

    /// Binds every copy and paste entry point of window `id` (its keystrokes
    /// and the items of its context menu) to the app-wide clipboard.
    fn wire_clipboard(self: &Rc<Self>, ui: &MainWindow, id: u64) {
        // The clipboard is app-wide, so copy and paste live in AppState, but
        // the keystrokes arrive through each window's MeshViewer FocusScope.
        // The closures bound here capture the window id and a Weak back to
        // AppState.
        {
            let app_weak = Rc::downgrade(self);
            ui.on_copy_pressed(move || {
                if let Some(app) = app_weak.upgrade() {
                    app.copy_selection(id);
                }
            });
        }
        {
            let app_weak = Rc::downgrade(self);
            ui.on_paste_pressed(move || {
                if let Some(app) = app_weak.upgrade() {
                    app.paste_at_cursor(id);
                }
            });
        }
        {
            let app_weak = Rc::downgrade(self);
            ui.on_context_copy_pressed(move || {
                if let Some(app) = app_weak.upgrade() {
                    app.copy_selection(id);
                }
            });
        }
        {
            let app_weak = Rc::downgrade(self);
            ui.on_context_paste_pressed(move |x, y| {
                if let Some(app) = app_weak.upgrade() {
                    app.paste_at_pixel(id, x, y);
                }
            });
        }
    }

    /// Binds the right button of window `id` to its context menu: a click opens
    /// the menu at the press position, a drag does not.
    fn wire_context_menu(self: &Rc<Self>, ui: &MainWindow, ctrl: &Rc<ViewportController>, id: u64) {
        // Down latches the press position on the controller; up classifies the
        // gesture.
        {
            let ctrl = ctrl.clone();
            ui.on_viewport_right_pointer_down(move |x, y| {
                ctrl.on_right_pointer_down(x, y);
            });
        }
        {
            let ctrl = ctrl.clone();
            let app_weak = Rc::downgrade(self);
            ui.on_viewport_right_pointer_up(move |x, y| {
                if let Some((press_x, press_y)) = ctrl.on_right_pointer_up(x, y)
                    && let Some(app) = app_weak.upgrade()
                {
                    app.open_context_menu(id, press_x, press_y);
                }
            });
        }
    }

    /// Binds the OS events of window `id`: a close request releases the window,
    /// and a file dropped on it opens in it.
    fn wire_window_events(self: &Rc<Self>, ui: &MainWindow, id: u64) {
        {
            let app_weak = Rc::downgrade(self);
            ui.on_close_current_scene(move || {
                if let Some(app) = app_weak.upgrade() {
                    app.request_scene_close(id, false);
                }
            });
        }
        {
            let app_weak = Rc::downgrade(self);
            ui.on_clear_current_scene(move || {
                if let Some(app) = app_weak.upgrade() {
                    app.request_scene_clear(id);
                }
            });
        }
        // On OS-level close: drop our strong handle so the window's
        // `ViewportController`, `Renderer`, scene, and the preference
        // subscription can be released. Without this, hidden windows accumulate
        // for the whole session.
        {
            let app_weak = Rc::downgrade(self);
            ui.window().on_close_requested(move || {
                if let Some(app) = app_weak.upgrade() {
                    let dirty = app
                        .main_windows
                        .borrow()
                        .get(&id)
                        .is_some_and(|w| w.controller.document().is_dirty());
                    if dirty {
                        app.request_scene_close(id, true);
                        return CloseRequestResponse::KeepWindowShown;
                    }
                    drop(app.remove_window(id));
                }
                CloseRequestResponse::HideWindow
            });
        }

        // Drag-and-drop: hand the winit file events of this window's surface to
        // `on_file_drag`. winit 0.30 emits these events on Windows, macOS and
        // X11; its Wayland backend emits none.
        {
            use slint::winit_030::{EventResult, WinitWindowAccessor};
            let app_weak = Rc::downgrade(self);
            let ui_weak = ui.as_weak();
            ui.window().on_winit_window_event(move |_window, event| {
                if matches!(event, winit::event::WindowEvent::Focused(true))
                    && let Some(app) = app_weak.upgrade()
                {
                    app.note_focus(id);
                }
                if let Some(drag) = FileDrag::from_winit(event)
                    && let Some(app) = app_weak.upgrade()
                    && let Some(w) = ui_weak.upgrade()
                {
                    app.on_file_drag(&w, id, drag);
                }
                if matches!(event, winit::event::WindowEvent::Resized(_))
                    && let Some(w) = ui_weak.upgrade()
                {
                    crate::window_chrome::note_size(&w);
                }
                EventResult::Propagate
            });
        }
    }

    /// Applies a step of a file drag to window `id`: the drop overlay shows
    /// while a file hovers it, and a dropped file opens in it.
    fn on_file_drag(self: &Rc<Self>, ui: &MainWindow, id: u64, drag: FileDrag) {
        match drag {
            FileDrag::Hovered => ui.set_drop_hovering(true),
            FileDrag::HoverCancelled => ui.set_drop_hovering(false),
            FileDrag::Dropped(path) => {
                ui.set_drop_hovering(false);
                let first = {
                    let mut dropped = self.dropped.borrow_mut();
                    let batch = dropped.entry(id).or_default();
                    batch.push(path);
                    batch.len() == 1
                };
                // The other files of the drop arrive before the timer fires:
                // they open together, as one import.
                if first {
                    let app = Rc::downgrade(self);
                    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                        if let Some(app) = app.upgrade() {
                            app.open_dropped(id);
                        }
                    });
                }
            }
        }
    }

    /// Opens the files dropped on window `id` since the last time. A
    /// printer file goes to the window's Send card instead (#727). A project
    /// joins the models the window shows, with its supports
    /// ([`crate::project_add`]), and so do several dropped together; one
    /// alone on a window without models opens as Open project does.
    fn open_dropped(self: &Rc<Self>, id: u64) {
        let paths = self.dropped.borrow_mut().remove(&id).unwrap_or_default();
        let (printer_files, paths): (Vec<PathBuf>, Vec<PathBuf>) = paths
            .into_iter()
            .partition(|path| crate::send_to_printer::is_printer_file(path));
        if let Some(file) = printer_files.into_iter().next() {
            self.send_dropped(id, file);
        }
        if paths.is_empty() {
            return;
        }
        let controller = self
            .main_windows
            .borrow()
            .get(&id)
            .map(|wired| wired.controller.clone());
        if let Some(controller) = controller
            && paths.iter().any(|path| is_project(path))
            && paths.iter().all(|path| is_supported_mesh_extension(path))
        {
            if controller.loader().is_busy() {
                // What the window is reading may be what this joins.
                self.dropped
                    .borrow_mut()
                    .entry(id)
                    .or_default()
                    .splice(0..0, paths);
                let app = Rc::downgrade(self);
                slint::Timer::single_shot(handoff::BUSY_RETRY, move || {
                    if let Some(app) = app.upgrade() {
                        app.open_dropped(id);
                    }
                });
                return;
            }
            let shows_models = controller
                .document()
                .with_scene(|spatial| spatial.leaf_id_at_index(0).is_some())
                .unwrap_or(false);
            if shows_models || paths.len() > 1 {
                crate::project_add::add_files(controller, paths);
                return;
            }
        }
        self.open_paths_in_window(id, paths);
    }

    /// A printer file dropped on window `id` (#727): the Slice tab shows,
    /// with the Send card ready to name it. Without a printer that takes a
    /// print over the network there is no card, and the user is told so.
    fn send_dropped(&self, id: u64, file: PathBuf) {
        let Some((window, controller)) = self
            .main_windows
            .borrow()
            .get(&id)
            .map(|wired| (wired.window.clone_strong(), wired.controller.clone()))
        else {
            return;
        };
        if window.get_slice_send_shown() {
            window.invoke_section_change_requested(crate::WorkspaceSection::Slice);
            window.invoke_slice_send_file_dropped(file.to_string_lossy().as_ref().into());
            return;
        }
        controller.dialogs().show_info(|| InfoTexts {
            heading: ctr!("ErrorDialog", "Printer files are sent, not opened"),
            message: ctr!(
                "ErrorDialog",
                "A printer file goes to a printer from the Send to printer card of the Slice tab, which shows while the printer in use takes prints over the network."
            ),
            details: Default::default(),
        });
    }

    /// Routes an external (non-menu) open request of 1 file: a path on
    /// `argv`, a file the Finder or the start dialog opens. See
    /// [`Self::open_paths_in_window`].
    pub(crate) fn open_path_in_window(self: &Rc<Self>, window_id: u64, path: PathBuf) {
        self.open_paths_in_window(window_id, vec![path]);
    }

    /// Opens `paths` in window `window_id`, together (#384):
    ///
    /// - A file of an unsupported type is reported, and the others still
    ///   open.
    /// - A project (`.bread`) is a whole scene: it replaces the window's
    ///   ([`Self::replace_scene_with`]). It opens alone; with other files it
    ///   is not opened, and the user is told why.
    /// - Models (STL, OBJ, 3MF) join the window's scene, all as one undo
    ///   step; without a scene, they open one
    ///   ([`ViewportController::open_models`]).
    pub(crate) fn open_paths_in_window(self: &Rc<Self>, window_id: u64, paths: Vec<PathBuf>) {
        let Some(controller) = self
            .main_windows
            .borrow()
            .get(&window_id)
            .map(|wired| wired.controller.clone())
        else {
            return;
        };
        let (supported, unsupported): (Vec<PathBuf>, Vec<PathBuf>) = paths
            .into_iter()
            .partition(|path| is_supported_mesh_extension(path));
        if !unsupported.is_empty() {
            let files = unsupported
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            controller.dialogs().show_error(move || ErrorTexts {
                heading: ctr!("ErrorDialog", "Unsupported file type"),
                context: Some(ctr!("ErrorDialog", "File: {}", files)),
                message: ctr!(
                    "ErrorDialog",
                    "Only the following file types can be opened: {}",
                    SUPPORTED_MESH_EXTENSIONS.join(", ")
                ),
                details: Default::default(),
            });
        }
        if supported.iter().any(|path| is_project(path)) {
            match <[PathBuf; 1]>::try_from(supported) {
                Ok([project]) => self.replace_scene_with(window_id, project),
                Err(_) => controller.dialogs().show_info(|| InfoTexts {
                    heading: ctr!("ErrorDialog", "A project opens alone"),
                    message: ctr!(
                        "ErrorDialog",
                        "A project is a whole scene, so it opens by itself, in place of the scene. Open it alone, or drop only models to add them to the scene."
                    ),
                    details: Default::default(),
                }),
            }
            return;
        }
        controller.open_models(supported);
    }

    /// Opens `path` in place of window `window_id`'s scene: a project, the
    /// menu's Open project, a recovered scene. Branches:
    ///
    /// 1. Unrecognised window id (window closed since the request was queued):
    ///    silently drop.
    /// 2. Unsupported file extension: surface an error dialog and return.
    /// 3. Window already has a loaded scene: surface the
    ///    [`ReplaceSceneDialog`]. On Discard, close and load the new path; on
    ///    Save, run the Save flow (overwrite the project file, or Save As when
    ///    there is none) and only once the document is on disk close + load; on
    ///    Export, run the existing "Export As..." flow and only on a successful
    ///    export close + load; on Cancel, do nothing.
    /// 4. Otherwise dispatch through [`Self::dispatch_path_to_loader`], which
    ///    queues the path on the window's `PendingLoad` slot if the GPU device
    ///    isn't ready yet, or starts the load immediately if it is.
    pub(crate) fn replace_scene_with(self: &Rc<Self>, window_id: u64, path: PathBuf) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };

        let action = decide_open_path_action(
            is_supported_mesh_extension(&path),
            controller.document().is_loaded(),
            controller.document().is_dirty(),
            crate::scene_save::saves_in_place(&controller.document()),
        );
        match action {
            OpenPathAction::RejectUnsupported => {
                controller.dialogs().show_error(move || ErrorTexts {
                    heading: ctr!("ErrorDialog", "Unsupported file type"),
                    context: Some(ctr!("ErrorDialog", "File: {}", path.display())),
                    message: ctr!(
                        "ErrorDialog",
                        "Only the following file types can be opened: {}",
                        SUPPORTED_MESH_EXTENSIONS.join(", ")
                    ),
                    details: Default::default(),
                });
            }
            OpenPathAction::DispatchImmediately => {
                self.dispatch_path_to_loader(window_id, path);
            }
            OpenPathAction::PromptReplace { offer } => {
                // Replace-confirm flow. The choice callback fires on the UI
                // thread once the user picks a button. `Weak<AppState>` keeps
                // the closure non-cyclic; if the app is gone by then, every
                // branch silently drops.
                let app_weak = Rc::downgrade(self);
                let source_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                controller.dialogs().show_replace_scene_confirm(
                    source_name,
                    offer,
                    move |choice| {
                        let Some(app) = app_weak.upgrade() else {
                            return;
                        };
                        match map_replace_choice(choice) {
                            PostPromptAction::DiscardThenOpen => {
                                app.discard_then_open(window_id, path);
                            }
                            PostPromptAction::SaveThenOpen => {
                                app.save_then_change(window_id, SceneChange::Open(path));
                            }
                            PostPromptAction::ExportThenOpen => {
                                app.export_then_change(window_id, SceneChange::Open(path));
                            }
                            PostPromptAction::NoOp => {}
                        }
                    },
                );
            }
        }
    }

    /// Captures the currently-selected leaf from the focused window's
    /// [`SceneDocument`] into the app-wide clipboard. Silently does nothing if
    /// the window id is unknown (window closed since the keystroke fired), no
    /// scene is loaded, or no leaf is selected; in those cases the previous
    /// clipboard contents survive, matching the convention that only a
    /// successful copy overwrites the clipboard.
    pub(crate) fn copy_selection(&self, window_id: u64) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };
        // Copy is a Transform-section tool (it seeds a paste, which mutates the
        // scene); it stays inert in every other tab.
        if !controller.allows_layout_tools() {
            return;
        }
        let doc = controller.document();
        let Some(clipboard) = clipboard_from_document_selection(&doc) else {
            return;
        };
        *self.clipboard.borrow_mut() = Some(clipboard);
    }

    /// Pastes the app-wide clipboard's fragment into the focused window. Silent
    /// no-op when the window id is unknown, the clipboard is empty, or the
    /// controller's paste path bails (no scene loaded, no camera ready,
    /// fragment empty, cursor ray missed the build plate). On a successful
    /// paste the cascade counter is bumped so the next `Ctrl+V` offsets
    /// further; on failure the cascade stays untouched.
    pub(crate) fn paste_at_cursor(&self, window_id: u64) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };
        let mut slot = self.clipboard.borrow_mut();
        let Some(cb) = slot.as_mut() else {
            return;
        };
        if controller.paste_clipboard_at_cursor(cb) {
            cb.bump_cascade();
        }
    }

    /// Opens the context menu for a right-click at `(x, y)`. Runs the picker
    /// there; on a hit, moves the selection to that leaf so the existing
    /// `copy_selection` path applies to the hit object, and on a miss leaves
    /// the selection as it is. Computes the menu's visibility flags (Copy and
    /// Delete when something was hit, Paste when the clipboard has content) and
    /// asks the MainWindow to show the popup. Silent no-op when no item would
    /// be visible (so a right-click on empty space with an empty clipboard pops
    /// no menu).
    pub(crate) fn open_context_menu(&self, window_id: u64, x: f32, y: f32) {
        let main_windows = self.main_windows.borrow();
        let Some(wired) = main_windows.get(&window_id) else {
            return;
        };
        // The context menu only offers Copy / Paste / Delete, all
        // Transform-section tools; outside Transform there is nothing to show,
        // so a right-click there opens no menu (camera orbit on the right
        // button still works, it runs through a separate gesture path).
        if !wired.controller.allows_layout_tools() {
            return;
        }
        let hit = wired.controller.pick_node_at(x, y);
        // A right-click on one of several selected objects keeps them all, so
        // Delete acts on every one of them (#13); on any other object it
        // selects that one.
        if let Some(node_id) = hit {
            let document = wired.controller.document();
            if !document.is_selected(node_id) {
                document.set_selection(Selection::One(LeafId(node_id)));
            }
        }
        let flags = context_menu_flags(hit.is_some(), self.clipboard.borrow().is_some());
        if !flags.any() {
            return;
        }
        // Group with two models or more, Ungroup with a group among them.
        let (group, ungroup) = wired.controller.group_offers();
        wired.window.set_context_can_group(flags.can_copy && group);
        wired
            .window
            .set_context_can_ungroup(flags.can_copy && ungroup);
        wired.window.invoke_show_context_menu(
            x,
            y,
            flags.can_copy,
            flags.can_paste,
            flags.can_delete,
        );
    }

    /// Pastes the clipboard at an explicit logical pixel (the position where
    /// the right-click opened the context menu). Counterpart of
    /// `paste_at_cursor` for the menu-driven path: the cursor may have drifted
    /// inside the menu by the time the user clicks Paste, but the placement
    /// should still land at the original anchor pixel.
    pub(crate) fn paste_at_pixel(&self, window_id: u64, x: f32, y: f32) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };
        let mut slot = self.clipboard.borrow_mut();
        let Some(cb) = slot.as_mut() else {
            return;
        };
        if controller.paste_clipboard_at_pixel(cb, x, y) {
            cb.bump_cascade();
        }
    }

    /// Queues `path` for the window or starts its load. The caller must close
    /// any prior scene first.
    fn dispatch_path_to_loader(&self, window_id: u64, path: PathBuf) {
        let controller = self
            .main_windows
            .borrow()
            .get(&window_id)
            .map(|wired| wired.controller.clone());
        if let Some(controller) = controller {
            controller.dispatch_load(path);
        }
    }

    /// Clears the current scene, then dispatches the new path: the Discard
    /// choice of the replace prompt. Runs synchronously on the UI thread.
    fn discard_then_open(&self, window_id: u64, path: PathBuf) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };
        controller.on_close_scene();
        self.dispatch_path_to_loader(window_id, path);
    }

    fn finish_scene_change(self: &Rc<Self>, window_id: u64, change: SceneChange) {
        match change {
            SceneChange::Open(path) => self.discard_then_open(window_id, path),
            SceneChange::Clear { start_dialog } => {
                let ctrl = self
                    .main_windows
                    .borrow()
                    .get(&window_id)
                    .map(|w| w.controller.clone());
                if let Some(ctrl) = ctrl {
                    ctrl.on_close_scene();
                    if start_dialog {
                        self.offer_start_dialog_again(window_id);
                    }
                }
            }
            SceneChange::CloseWindow => {
                let window = self.remove_window(window_id);
                if let Some(window) = window {
                    let _ = window.window.hide();
                }
            }
        }
    }

    /// Takes window `window_id` out of the app, with its scene's autosave:
    /// the window closes with nothing left to recover.
    fn remove_window(&self, window_id: u64) -> Option<WiredMainWindow> {
        let window = self.main_windows.borrow_mut().remove(&window_id)?;
        self.start_dialogs.borrow_mut().remove(&window_id);
        crate::breadcrumbs::note("window: closed");
        if let Some(autosaver) = &window.autosaver {
            autosaver.close();
        }
        if self.main_windows.borrow().is_empty() {
            self.hide_tool_windows();
        }
        Some(window)
    }

    /// Hides the app-wide windows (Preferences, About) once the last main
    /// window has gone (#617): left open, they would keep the app running
    /// with nothing to come back to.
    fn hide_tool_windows(&self) {
        // The Preferences card goes with its window.
        drop(self.preferences_window.borrow_mut().take());
        if let Some(about) = self.about_window.borrow().as_ref() {
            let _ = about.window.hide();
        }
        // Their own dialogs (add a printer, extend a profile) have no main
        // window to return to either: the app ends, as it does when the last
        // window closes on its own.
        #[cfg(not(test))]
        let _ = slint::quit_event_loop();
    }

    /// The first run (#608): with no printer chosen yet, the window that asks
    /// for the printer, the resin and the mouse, once the app takes input.
    fn offer_welcome(self: &Rc<Self>) {
        if self.prefs.snapshot().default_printer.is_some()
            || self.catalog.borrow().printers().is_empty()
        {
            return;
        }
        let app = Rc::downgrade(self);
        crate::startup_timing::when_interactive(move || {
            let Some(app) = app.upgrade() else {
                return;
            };
            let first = app
                .main_windows
                .borrow()
                .values()
                .next()
                .map(|w| (w.window.clone_strong(), Rc::downgrade(&w.controller)));
            if let Some((window, _)) = first {
                app.show_setup(&window, true);
            }
        });
    }

    /// At start-up: offers back what earlier runs left unsaved (#18), then,
    /// once that is answered or when there was nothing to ask, the start
    /// dialog (#381) in window `free`. Without `free` the launch opened files,
    /// and there is no start dialog.
    pub(crate) fn greet(self: &Rc<Self>, free: Option<u64>) {
        self.offer_welcome();
        let app = Rc::downgrade(self);
        self.offer_recovery(free, move |recovery| {
            if let Some(app) = app.upgrade() {
                app.offer_start_dialog(free, recovery);
            }
        });
    }

    /// Shows the start dialog in window `free` once the window takes input,
    /// when this launch calls for it (`start_dialog::shows_at_launch`).
    fn offer_start_dialog(self: &Rc<Self>, free: Option<u64>, recovery: Recovery) {
        let show_at_startup = self.prefs.snapshot().show_start_dialog;
        if !crate::start_dialog::shows_at_launch(free.is_none(), show_at_startup, recovery) {
            return;
        }
        let Some(window_id) = free else {
            return;
        };
        let app = Rc::downgrade(self);
        crate::startup_timing::when_interactive(move || {
            if let Some(app) = app.upgrade() {
                app.show_start_dialog(window_id);
            }
        });
    }

    /// Shows the start dialog in window `window_id` once the person emptied
    /// its scene (#397), when `start_dialog::shows_when_emptied` lets it.
    fn offer_start_dialog_again(self: &Rc<Self>, window_id: u64) {
        let Some(window) = self
            .main_windows
            .borrow()
            .get(&window_id)
            .map(|w| w.window.clone_strong())
        else {
            return;
        };
        let show_at_startup = self.prefs.snapshot().show_start_dialog;
        if crate::start_dialog::shows_when_emptied(
            show_at_startup,
            crate::start_dialog::runs_a_job(&window),
            window.get_message_open(),
        ) {
            self.show_start_dialog(window_id);
        }
    }

    /// Lets Delete of the last object in window `id` bring the start dialog
    /// back (#397).
    fn wire_start_dialog_again(self: &Rc<Self>, ctrl: &ViewportController, id: u64) {
        let app = Rc::downgrade(self);
        ctrl.set_on_emptied(Rc::new(move || {
            if let Some(app) = app.upgrade() {
                app.offer_start_dialog_again(id);
            }
        }));
    }

    /// Shows the start dialog in window `window_id`, unless a file or an
    /// object got there first.
    fn show_start_dialog(self: &Rc<Self>, window_id: u64) {
        if !self.shows_no_object(window_id) {
            return;
        }
        let Some(window) = self
            .main_windows
            .borrow()
            .get(&window_id)
            .map(|w| w.window.clone_strong())
        else {
            return;
        };
        let installed = self.start_dialogs.borrow().get(&window_id).cloned();
        let dialog = installed.unwrap_or_else(|| {
            let app = Rc::downgrade(self);
            let dialog = StartDialog::install(
                &window,
                &self.prefs,
                Rc::new(move |path| {
                    if let Some(app) = app.upgrade() {
                        app.open_path_in_window(window_id, path);
                    }
                }),
            );
            self.start_dialogs
                .borrow_mut()
                .insert(window_id, dialog.clone());
            dialog
        });
        dialog.show();
    }

    /// At start-up: offers back the scenes that earlier runs left with
    /// unsaved changes (#18), asking in window `free`, which also takes the
    /// 1st scene recovered while it is still empty. Without `free` (the start
    /// opened files), it asks in the 1st window and recovers into new ones.
    /// `then` runs once the question is answered, or at once when there is
    /// nothing to ask.
    pub(crate) fn offer_recovery(
        self: &Rc<Self>,
        free: Option<u64>,
        then: impl FnOnce(Recovery) + 'static,
    ) {
        let Some(store) = &self.autosave else {
            then(Recovery::NothingAsked);
            return;
        };
        let orphans = store.claim_orphans(std::time::SystemTime::now());
        if orphans.is_empty() {
            then(Recovery::NothingAsked);
            return;
        }
        let host = free.or_else(|| self.main_windows.borrow().keys().min().copied());
        let Some(dialogs) = host.and_then(|id| {
            self.main_windows
                .borrow()
                .get(&id)
                .map(|w| w.controller.dialogs())
        }) else {
            then(Recovery::NothingAsked);
            return;
        };
        let now = std::time::SystemTime::now();
        let scenes = orphans
            .iter()
            .flat_map(|run| &run.entries)
            .map(|entry| recovery_line(entry, now))
            .collect();
        let app_weak = Rc::downgrade(self);
        dialogs.show_recovery(scenes, move |choice| {
            match choice {
                RecoveryChoice::Recover => {
                    if let Some(app) = app_weak.upgrade() {
                        app.recover(orphans, free);
                    }
                }
                RecoveryChoice::Discard => orphans.into_iter().for_each(OrphanRun::discard),
                // Dropped: their locks go, and the next start offers them again.
                RecoveryChoice::Later => drop(orphans),
            }
            then(Recovery::Answered(choice));
        });
    }

    /// Opens each scene of `orphans` in a window of its own: `free` for the
    /// 1st while it is still empty, new ones after. Each becomes the autosave
    /// of its window, and a run whose scenes all moved is deleted; one that
    /// could not be moved stays, to be offered again.
    fn recover(self: &Rc<Self>, orphans: Vec<OrphanRun>, mut free: Option<u64>) {
        let Some(store) = self.autosave.clone() else {
            return;
        };
        for run in orphans {
            let mut moved = true;
            for entry in &run.entries {
                let window = match free.take().filter(|id| self.is_empty_window(*id)) {
                    Some(id) => id,
                    None => match self.spawn_main_window() {
                        Ok(id) => id,
                        Err(err) => {
                            eprintln!("Failed to open a window for a recovered scene: {err}");
                            moved = false;
                            continue;
                        }
                    },
                };
                match store.adopt(entry, window) {
                    Ok(snapshot) => self.replace_scene_with(window, snapshot),
                    Err(err) => {
                        crate::breadcrumbs::note(&format!("autosave: not adopted: {err:#}"));
                        moved = false;
                        self.replace_scene_with(window, entry.snapshot.clone());
                    }
                }
            }
            if moved {
                run.discard();
            }
        }
    }

    /// Whether window `window_id` shows no scene and loads none.
    fn is_empty_window(&self, window_id: u64) -> bool {
        self.main_windows.borrow().get(&window_id).is_some_and(|w| {
            !w.controller.document().is_loaded() && !w.controller.loader().is_busy()
        })
    }

    /// Whether window `window_id` shows no object and loads none: no scene,
    /// or one the person emptied (#397).
    fn shows_no_object(&self, window_id: u64) -> bool {
        self.main_windows
            .borrow()
            .get(&window_id)
            .is_some_and(|w| !w.controller.holds_objects() && !w.controller.loader().is_busy())
    }

    /// Ends this run's autosaves, as the app exits: their folder goes unless
    /// a scene was left unsaved in it.
    pub(crate) fn finish_autosave(&self) {
        if let Some(store) = &self.autosave {
            store.finish();
        }
    }

    /// Both File > Close and the OS close button must keep dirty work until a
    /// confirmed discard or a successful, current save/export.
    fn request_scene_close(self: &Rc<Self>, window_id: u64, close_window: bool) {
        self.request_scene_change(
            window_id,
            if close_window {
                SceneChange::CloseWindow
            } else {
                SceneChange::Clear { start_dialog: true }
            },
        );
    }

    /// File > Clear Scene: as File > Close, the unsaved work asked about
    /// first, but the window is left empty, with no start dialog.
    pub(crate) fn request_scene_clear(self: &Rc<Self>, window_id: u64) {
        self.request_scene_change(
            window_id,
            SceneChange::Clear {
                start_dialog: false,
            },
        );
    }

    fn request_scene_change(self: &Rc<Self>, window_id: u64, change: SceneChange) {
        let ctrl = self
            .main_windows
            .borrow()
            .get(&window_id)
            .map(|w| w.controller.clone());
        let Some(ctrl) = ctrl else {
            return;
        };
        ctrl.on_modal_transform_finish(false);
        if !ctrl.document().is_dirty() {
            self.finish_scene_change(window_id, change);
            return;
        }
        let offer = if crate::scene_save::saves_in_place(&ctrl.document()) {
            crate::error_dialog::KeepChangesOffer::SaveExisting
        } else {
            crate::error_dialog::KeepChangesOffer::SaveAsNew
        };
        let app_weak = Rc::downgrade(self);
        ctrl.dialogs()
            .show_close_scene_confirm(offer, move |choice| {
                let Some(app) = app_weak.upgrade() else {
                    return;
                };
                match map_replace_choice(choice) {
                    PostPromptAction::DiscardThenOpen => app.finish_scene_change(window_id, change),
                    PostPromptAction::SaveThenOpen => app.save_then_change(window_id, change),
                    PostPromptAction::ExportThenOpen => app.export_then_change(window_id, change),
                    PostPromptAction::NoOp => {}
                }
            });
    }

    /// Runs the Save flow for the Save choice of the replace prompt: overwrite
    /// the document's project file, or fall back to the Save As flow when there
    /// is none. Only once the document is safely on disk does it close the
    /// current scene and dispatch the new path. A cancelled Save As dialog or a
    /// failed write leaves the current scene intact (`run_save_flow` shows the
    /// failure dialog itself). A write that completed against a document which
    /// moved on in the meantime also leaves the scene intact, and says so: the
    /// user asked to replace what they had saved, and that is not what is on
    /// disk.
    fn save_then_change(self: &Rc<Self>, window_id: u64, change: SceneChange) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };
        let doc = controller.document();
        let dialogs = controller.dialogs();
        let save_progress = controller.save_progress();
        let defaults = PrintDefaults::from(&self.prefs.snapshot());
        let app_weak = Rc::downgrade(self);
        if let Err(err) = slint::spawn_local(async move {
            let outcome =
                crate::wiring::run_save_flow(doc, dialogs.clone(), save_progress, defaults).await;
            match outcome {
                SaveOutcome::Saved => {}
                SaveOutcome::MovedOn => {
                    dialogs.show_info(|| InfoTexts {
                        heading: ctr!("SaveDialog", "Scene not replaced"),
                        message: ctr!(
                            "SaveDialog",
                            "The scene changed while saving, so the file does not hold its current state. Nothing was replaced."
                        ),
                        details: Default::default(),
                    });
                    return;
                }
                SaveOutcome::NotSaved => return,
            }
            if let Some(app) = app_weak.upgrade() {
                app.finish_scene_change(window_id, change);
            }
        }) {
            eprintln!("Failed to spawn Save & Open task: {err}");
        }
    }

    /// Runs the "Export As..." flow for the Export choice of the replace prompt
    /// and, only on a successful export, closes the current scene and
    /// dispatches the new path. A cancelled export dialog or a failed write
    /// leaves the current scene intact (`run_export_as_flow` shows the failure
    /// dialog itself).
    fn export_then_change(self: &Rc<Self>, window_id: u64, change: SceneChange) {
        let controller = {
            let main_windows = self.main_windows.borrow();
            let Some(wired) = main_windows.get(&window_id) else {
                return;
            };
            wired.controller.clone()
        };
        let doc = controller.document();
        let dialogs = controller.dialogs();
        let export_progress = controller.export_progress();
        let stem = default_export_stem(&doc);
        let ext = default_export_extension(&doc);
        let app_weak = Rc::downgrade(self);
        if let Err(err) = slint::spawn_local(async move {
            let saved =
                crate::wiring::run_export_as_flow(doc, dialogs, export_progress, stem, ext).await;
            if !saved {
                return;
            }
            if let Some(app) = app_weak.upgrade() {
                app.finish_scene_change(window_id, change);
            }
        }) {
            eprintln!("Failed to spawn Export & Open task: {err}");
        }
    }

    /// Asks GitHub whether a newer Breadslicer is out (#762), a few seconds
    /// after the window opens, unless the person turned it off in Privacy.
    /// An update installs only while nothing is unsaved or running.
    pub(crate) fn check_updates_if_asked(self: &Rc<Self>) {
        let app = Rc::downgrade(self);
        crate::update_check::set_safe_check(move || {
            let Some(app) = app.upgrade() else {
                return true;
            };
            app.main_windows.borrow().values().all(|w| {
                !w.controller.document().is_dirty()
                    && !w.window.get_loading()
                    && !w.window.get_slicing_in_progress()
                    && !w.window.get_repairing_in_progress()
            })
        });
        if self.prefs.snapshot().check_updates {
            crate::update_check::check_after(std::time::Duration::from_secs(3));
        }
    }

    fn wire_app_level_menus(self: &Rc<Self>, ui: &MainWindow, ctrl: &Rc<ViewportController>) {
        // Closures hold `Weak<AppState>`, so the MainWindow -> closure ->
        // AppState -> main_windows(MainWindow) chain forms no strong cycle.
        ui.on_support_page_requested(|page| open_in_browser(support_page_url(page)));
        // A newer release (asked for in Privacy): its page on GitHub alone.
        // A newer release (#762): its button, and Help > Check for Updates….
        crate::update_check::show_in(ui);
        // The creator's source (#745): a web address alone opens.
        ui.on_credit_link_clicked(|url| {
            let credit = crate::credit::Credit {
                source: Some(url.to_string()),
                ..Default::default()
            };
            if let Some(link) = credit.link() {
                open_in_browser(link);
            }
        });
        {
            let app = Rc::downgrade(self);
            let ui_weak = ui.as_weak();
            ui.on_show_about_requested(move || {
                if let (Some(app), Some(ui)) = (app.upgrade(), ui_weak.upgrade()) {
                    app.show_about(&ui);
                }
            });
        }
        {
            let ui_weak = ui.as_weak();
            let viewport = Rc::downgrade(ctrl);
            let bus = self.prefs.clone();
            ui.on_export_diagnostics_requested(move || {
                if let (Some(ui), Some(ctrl)) = (ui_weak.upgrade(), viewport.upgrade()) {
                    crate::diagnostics::export(&ui, ctrl.document(), ctrl.dialogs(), bus.clone());
                }
            });
        }
        {
            let app = Rc::downgrade(self);
            let ui_weak = ui.as_weak();
            ui.on_printer_chip_clicked(move || {
                if let (Some(app), Some(ui)) = (app.upgrade(), ui_weak.upgrade()) {
                    app.show_setup(&ui, false);
                }
            });
        }
        {
            let app = Rc::downgrade(self);
            let ui_weak = ui.as_weak();
            let viewport = Rc::downgrade(ctrl);
            ui.on_show_preferences_requested(move || {
                if let (Some(app), Some(ui)) = (app.upgrade(), ui_weak.upgrade()) {
                    app.show_preferences(&ui, viewport.clone());
                }
            });
        }
        {
            let app = Rc::downgrade(self);
            ui.on_new_window_requested(move || {
                let Some(app) = app.upgrade() else {
                    return;
                };
                if let Err(err) = app.spawn_main_window() {
                    eprintln!("Failed to open new window: {err}");
                }
            });
        }
        {
            // Persist and broadcast a menu-layout switch through the bus, like
            // the preferences window does for the theme. Every window
            // re-applies it and the settings saver writes it out.
            let bus = self.prefs.clone();
            ui.on_menu_layout_change_requested(move |layout| {
                bus.update(move |snap| {
                    snap.menu_layout = layout;
                    PreferencesChange::MenuLayout
                });
            });
        }
        {
            // Persist the object-list panel's visibility. It is per-window live
            // state: the bus write reaches the settings saver, and no window
            // re-applies it (see `window_prefs::restore_panels`).
            let bus = self.prefs.clone();
            ui.on_object_list_visibility_changed(move |visible| {
                bus.update(move |snap| {
                    snap.object_list_visible = visible;
                    PreferencesChange::ObjectListPanel
                });
            });
        }
        {
            // Persist the panel geometry after a drag, resize, or minimize.
            // Same per-window live handling as the visibility.
            let bus = self.prefs.clone();
            ui.on_object_list_geometry_changed(
                move |anchor_right, anchor_bottom, offset_x, offset_y, width, height, minimized| {
                    // A 0px height means the panel is auto-sizing; store it as
                    // "unset" so it keeps auto-sizing after a restart.
                    let height = if height > 0.0 { Some(height) } else { None };
                    let current = bus.snapshot();
                    if current.object_list_anchor_right == anchor_right
                        && current.object_list_anchor_bottom == anchor_bottom
                        && current.object_list_offset_x == Some(offset_x)
                        && current.object_list_offset_y == Some(offset_y)
                        && current.object_list_width == Some(width)
                        && current.object_list_height == height
                        && current.object_list_minimized == minimized
                    {
                        // A gesture that ended without changing anything (for
                        // example a plain click on the title bar) must not
                        // trigger a redundant settings write.
                        return;
                    }
                    bus.update(move |snap| {
                        snap.object_list_anchor_right = anchor_right;
                        snap.object_list_anchor_bottom = anchor_bottom;
                        snap.object_list_offset_x = Some(offset_x);
                        snap.object_list_offset_y = Some(offset_y);
                        snap.object_list_width = Some(width);
                        snap.object_list_height = height;
                        snap.object_list_minimized = minimized;
                        PreferencesChange::ObjectListPanel
                    });
                },
            );
        }
        {
            // Persist the Slice control panel geometry after a drag or resize.
            // Per-window live state, like the object-list panel.
            let bus = self.prefs.clone();
            ui.on_slice_panel_geometry_changed(
                move |anchor_right, anchor_bottom, offset_x, offset_y, width, height| {
                    // A 0px height means the panel is auto-sizing; store it as
                    // "unset" so it keeps auto-sizing after a restart.
                    let height = if height > 0.0 { Some(height) } else { None };
                    let current = bus.snapshot();
                    if current.slice_panel_anchor_right == anchor_right
                        && current.slice_panel_anchor_bottom == anchor_bottom
                        && current.slice_panel_offset_x == Some(offset_x)
                        && current.slice_panel_offset_y == Some(offset_y)
                        && current.slice_panel_width == Some(width)
                        && current.slice_panel_height == height
                    {
                        // A gesture that ended without changing anything must
                        // not trigger a redundant settings write.
                        return;
                    }
                    bus.update(move |snap| {
                        snap.slice_panel_anchor_right = anchor_right;
                        snap.slice_panel_anchor_bottom = anchor_bottom;
                        snap.slice_panel_offset_x = Some(offset_x);
                        snap.slice_panel_offset_y = Some(offset_y);
                        snap.slice_panel_width = Some(width);
                        snap.slice_panel_height = height;
                        PreferencesChange::SliceControlPanel
                    });
                },
            );
        }
        {
            // Persist the slice-view panel's visibility. Per-window live state,
            // like the object-list panel: the bus write reaches the settings
            // saver but no window re-applies it.
            let bus = self.prefs.clone();
            ui.on_slice_view_visibility_changed(move |visible| {
                bus.update(move |snap| {
                    snap.slice_view_visible = visible;
                    PreferencesChange::SliceViewPanel
                });
            });
        }
        {
            // Persist the slice-view panel geometry after a drag, resize, or
            // minimize. Same per-window live handling as the object list.
            let bus = self.prefs.clone();
            ui.on_slice_view_geometry_changed(
                move |anchor_right, anchor_bottom, offset_x, offset_y, width, height, minimized| {
                    // A 0px height means the panel is auto-sizing; store it as
                    // "unset" so it keeps auto-sizing after a restart.
                    let height = if height > 0.0 { Some(height) } else { None };
                    let current = bus.snapshot();
                    if current.slice_view_anchor_right == anchor_right
                        && current.slice_view_anchor_bottom == anchor_bottom
                        && current.slice_view_offset_x == Some(offset_x)
                        && current.slice_view_offset_y == Some(offset_y)
                        && current.slice_view_width == Some(width)
                        && current.slice_view_height == height
                        && current.slice_view_minimized == minimized
                    {
                        // A gesture that ended without changing anything must
                        // not trigger a redundant settings write.
                        return;
                    }
                    bus.update(move |snap| {
                        snap.slice_view_anchor_right = anchor_right;
                        snap.slice_view_anchor_bottom = anchor_bottom;
                        snap.slice_view_offset_x = Some(offset_x);
                        snap.slice_view_offset_y = Some(offset_y);
                        snap.slice_view_width = Some(width);
                        snap.slice_view_height = height;
                        snap.slice_view_minimized = minimized;
                        PreferencesChange::SliceViewPanel
                    });
                },
            );
        }
    }

    /// Shows the app-wide About window centred over `over`, the window that
    /// asked for it, creating it on first use and re-showing the same instance
    /// on subsequent calls. The window's bus subscription keeps it up-to-date
    /// while hidden, so no extra re-apply is needed here.
    fn show_about(&self, over: &MainWindow) {
        let mut slot = self.about_window.borrow_mut();
        if let Some(existing) = slot.as_ref() {
            let _ = existing.window.show();
            crate::window_placement::centre_over(&existing.window, over);
            return;
        }
        match build_about_window(&self.prefs) {
            Ok(wired) => {
                if let Err(err) = wired.window.show() {
                    eprintln!("Failed to show About window: {err}");
                    return;
                }
                crate::window_placement::centre_over(&wired.window, over);
                *slot = Some(wired);
            }
            Err(err) => eprintln!("Failed to create About window: {err}"),
        }
    }

    /// Shows Printer & resin over `over` (#151), a card in the window like
    /// the start dialog; with `welcome`, as the first run's three steps
    /// (#608). Made again each time, so it opens on the printer in use.
    fn show_setup(self: &Rc<Self>, over: &MainWindow, welcome: bool) {
        let import: Rc<dyn Fn()> = {
            let over = over.as_weak();
            Rc::new(move || {
                if let Some(over) = over.upgrade() {
                    over.invoke_import_printer_settings_requested();
                }
            })
        };
        // One card at a time: one open over another window closes.
        if let Some(old) = self.setup_window.borrow_mut().take() {
            drop(old);
        }
        for window in self.main_windows.borrow().values() {
            window.window.global::<crate::Picker>().set_open(false);
        }
        let wired = crate::setup_window::open_setup(
            over,
            &self.prefs,
            self.catalog.clone(),
            welcome,
            import,
        );
        *self.setup_window.borrow_mut() = Some(wired);
    }

    /// Opens Preferences over `over` (#670), a card in the window like
    /// Printer & resin; one open over another window closes. Its performance
    /// test runs in `viewport`, the 3D view of `over`.
    fn show_preferences(self: &Rc<Self>, over: &MainWindow, viewport: Weak<ViewportController>) {
        drop(self.preferences_window.borrow_mut().take());
        for window in self.main_windows.borrow().values() {
            window.window.global::<crate::Prefs>().set_open(false);
        }
        let actions = CardActions {
            open_setup: {
                let app = Rc::downgrade(self);
                let over = over.as_weak();
                Rc::new(move |start| {
                    if let (Some(app), Some(over)) = (app.upgrade(), over.upgrade()) {
                        app.show_setup_at(&over, start);
                    }
                })
            },
            import_settings: {
                let over = over.as_weak();
                Rc::new(move || {
                    if let Some(over) = over.upgrade() {
                        over.invoke_import_printer_settings_requested();
                    }
                })
            },
        };
        let wired = open_preferences(over, &self.prefs, self.catalog.clone(), viewport, actions);
        *self.preferences_window.borrow_mut() = Some(wired);
    }

    /// Opens Printer & resin over `over` where Preferences sends the person:
    /// the picker, a new printer's form, or the form of one of theirs.
    fn show_setup_at(self: &Rc<Self>, over: &MainWindow, start: SetupStart) {
        self.show_setup(over, false);
        let picker = over.global::<crate::Picker>();
        match start {
            SetupStart::Picker => {}
            SetupStart::AddPrinter => picker.invoke_add_printer_pressed(),
            SetupStart::EditPrinter(at) => {
                picker.invoke_printer_picked(at as i32);
                picker.invoke_edit_printer_pressed();
            }
            SetupStart::EditResin(at) => {
                picker.invoke_resin_picked(at as i32);
                picker.invoke_edit_resin_pressed();
            }
        }
    }
}

/// Where the top bar's support links lead.
fn support_page_url(page: crate::SupportPage) -> &'static str {
    match page {
        crate::SupportPage::Patreon => "https://www.patreon.com/cw/synrgstudio",
        crate::SupportPage::KoFi => "https://ko-fi.com/synrg",
    }
}

/// Opens a web page in the default browser, detached: a failure leaves
/// nothing to report.
pub(crate) fn open_in_browser(url: &str) {
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener).arg(url).spawn();
}

#[cfg(test)]
mod replace_scene_policy_tests {
    use super::replace_scene_policy::*;
    use crate::error_dialog::{KeepChangesOffer, ReplaceSceneChoice};

    #[test]
    fn unsupported_extension_rejects_regardless_of_load_state() {
        assert_eq!(
            decide_open_path_action(false, false, false, false),
            OpenPathAction::RejectUnsupported
        );
        assert_eq!(
            decide_open_path_action(false, true, true, true),
            OpenPathAction::RejectUnsupported
        );
    }

    #[test]
    fn supported_extension_with_no_loaded_document_dispatches_immediately() {
        assert_eq!(
            decide_open_path_action(true, false, false, false),
            OpenPathAction::DispatchImmediately
        );
        // `document_is_dirty` / `document_saves_in_place` are irrelevant when
        // nothing is loaded.
        assert_eq!(
            decide_open_path_action(true, false, true, true),
            OpenPathAction::DispatchImmediately
        );
    }

    #[test]
    fn clean_document_prompts_with_nothing_to_keep() {
        // Whether a project file exists doesn't matter when there are no
        // unsaved changes: nothing would be lost.
        assert_eq!(
            decide_open_path_action(true, true, false, false),
            OpenPathAction::PromptReplace {
                offer: KeepChangesOffer::NothingToKeep
            }
        );
        assert_eq!(
            decide_open_path_action(true, true, false, true),
            OpenPathAction::PromptReplace {
                offer: KeepChangesOffer::NothingToKeep
            }
        );
    }

    #[test]
    fn dirty_project_prompts_with_save_existing() {
        assert_eq!(
            decide_open_path_action(true, true, true, true),
            OpenPathAction::PromptReplace {
                offer: KeepChangesOffer::SaveExisting
            }
        );
    }

    #[test]
    fn dirty_non_project_prompts_with_save_as_new() {
        assert_eq!(
            decide_open_path_action(true, true, true, false),
            OpenPathAction::PromptReplace {
                offer: KeepChangesOffer::SaveAsNew
            }
        );
    }

    #[test]
    fn map_replace_choice_translates_each_user_choice() {
        assert_eq!(
            map_replace_choice(ReplaceSceneChoice::Discard),
            PostPromptAction::DiscardThenOpen
        );
        assert_eq!(
            map_replace_choice(ReplaceSceneChoice::Save),
            PostPromptAction::SaveThenOpen
        );
        assert_eq!(
            map_replace_choice(ReplaceSceneChoice::Export),
            PostPromptAction::ExportThenOpen
        );
        assert_eq!(
            map_replace_choice(ReplaceSceneChoice::Cancel),
            PostPromptAction::NoOp
        );
    }
}

#[cfg(test)]
mod context_menu_policy_tests {
    use super::context_menu_policy::*;

    #[test]
    fn pick_hit_with_empty_clipboard_enables_copy_and_delete_only() {
        let f = context_menu_flags(true, false);
        assert_eq!(
            f,
            ContextMenuFlags {
                can_copy: true,
                can_paste: false,
                can_delete: true,
            }
        );
        assert!(f.any());
    }

    #[test]
    fn no_hit_with_filled_clipboard_enables_paste_only() {
        let f = context_menu_flags(false, true);
        assert_eq!(
            f,
            ContextMenuFlags {
                can_copy: false,
                can_paste: true,
                can_delete: false,
            }
        );
        assert!(f.any());
    }

    #[test]
    fn no_hit_with_empty_clipboard_disables_everything() {
        let f = context_menu_flags(false, false);
        assert_eq!(
            f,
            ContextMenuFlags {
                can_copy: false,
                can_paste: false,
                can_delete: false,
            }
        );
        assert!(!f.any());
    }

    #[test]
    fn pick_hit_with_filled_clipboard_enables_all_three() {
        let f = context_menu_flags(true, true);
        assert!(f.can_copy);
        assert!(f.can_paste);
        assert!(f.can_delete);
        assert!(f.any());
    }
}

#[cfg(test)]
mod settings_saver_tests {
    use sc_print_primitives::{MaterialId, PrinterId};

    use super::*;
    use crate::ThemePreference;
    use crate::language::{BundledLanguage, LanguagePreference};
    use sc_print_primitives::AaLevel;

    fn snapshot_with(theme: ThemePreference) -> PreferencesSnapshot {
        PreferencesSnapshot {
            theme,
            ..PreferencesSnapshot::for_tests()
        }
    }

    #[test]
    fn apply_snapshot_copies_favourites_into_settings() {
        let mut snap = snapshot_with(ThemePreference::System);
        let printer = PrinterId::new("anycubic-photon-m3").unwrap();
        let resin = MaterialId::new("generic-abs-like").unwrap();
        snap.favourite_printers.insert(printer.clone());
        snap.favourite_resins.insert(resin.clone());

        let mut settings = AppSettings::default();
        apply_snapshot_to_settings(&mut settings, &snap);

        assert!(settings.favourite_printers().contains(&printer));
        assert!(settings.favourite_resins().contains(&resin));
    }

    #[test]
    fn apply_snapshot_copies_the_silenced_messages_into_settings() {
        let mut snap = snapshot_with(ThemePreference::System);
        snap.silenced_messages.insert("repair.summary".to_owned());

        let mut settings = AppSettings::default();
        apply_snapshot_to_settings(&mut settings, &snap);

        assert_eq!(settings.silenced_messages(), snap.silenced_messages);
    }

    #[test]
    fn apply_snapshot_copies_the_per_printer_output_format_into_settings() {
        use sc_print_primitives::{FormatKind, NonEmptyString, OutputFormatBinding};

        let mut snap = snapshot_with(ThemePreference::System);
        let printer = PrinterId::new("elegoo-mars-5").unwrap();
        let binding = OutputFormatBinding {
            format: FormatKind::Goo,
            version: Some(NonEmptyString::new("v3.0").unwrap()),
        };
        snap.output_format_by_printer
            .insert(printer.clone(), binding.clone());

        let mut settings = AppSettings::default();
        apply_snapshot_to_settings(&mut settings, &snap);

        assert_eq!(
            settings.output_format_by_printer().get(&printer),
            Some(&binding),
        );
    }

    #[test]
    fn apply_snapshot_copies_aa_level_into_settings() {
        let mut snap = snapshot_with(ThemePreference::System);
        snap.aa_level = AaLevel::X8;

        let mut settings = AppSettings::default();
        apply_snapshot_to_settings(&mut settings, &snap);

        assert_eq!(settings.aa_level(), AaLevel::X8);
    }

    #[test]
    fn apply_snapshot_copies_slice_panel_geometry_into_settings() {
        let mut snap = snapshot_with(ThemePreference::System);
        snap.slice_panel_anchor_right = true;
        snap.slice_panel_anchor_bottom = true;
        snap.slice_panel_offset_x = Some(24.0);
        snap.slice_panel_offset_y = Some(36.0);
        snap.slice_panel_width = Some(300.0);
        snap.slice_panel_height = Some(220.0);

        let mut settings = AppSettings::default();
        apply_snapshot_to_settings(&mut settings, &snap);

        assert!(settings.slice_panel_anchor_right());
        assert!(settings.slice_panel_anchor_bottom());
        assert_eq!(settings.slice_panel_offset_x(), Some(24.0));
        assert_eq!(settings.slice_panel_offset_y(), Some(36.0));
        assert_eq!(settings.slice_panel_width(), Some(300.0));
        assert_eq!(settings.slice_panel_height(), Some(220.0));
    }

    #[test]
    fn loop_exits_when_all_senders_drop() {
        let (tx, rx) = mpsc::channel::<PreferencesSnapshot>();
        drop(tx);
        // If the loop's exit condition regresses, this test hangs;
        // `AppState::drop` would deadlock the same way.
        run_settings_saver_loop(rx, |_| {
            panic!("on_snapshot must not fire when no snapshots were sent");
        });
    }

    #[test]
    fn pre_queued_snapshots_coalesce_to_the_last_one() {
        // The 3 snapshots are queued before the loop runs, so the first `recv`
        // returns 1 and `try_recv` drains the other 2 in the same wake: 1 call,
        // with the last snapshot.
        let (tx, rx) = mpsc::channel::<PreferencesSnapshot>();
        tx.send(snapshot_with(ThemePreference::Light)).unwrap();
        tx.send(snapshot_with(ThemePreference::Dark)).unwrap();
        tx.send(snapshot_with(ThemePreference::System)).unwrap();
        drop(tx);
        let mut seen = Vec::new();
        run_settings_saver_loop(rx, |snap| seen.push(snap.theme));
        assert_eq!(seen.len(), 1);
        assert!(matches!(seen[0], ThemePreference::System));
    }

    #[test]
    fn loop_coalesces_burst_to_latest_snapshot() {
        // Queue a burst of snapshots before the loop starts. The first `recv`
        // returns 1; `try_recv` drains the rest in the same wake; the loop
        // calls `on_snapshot` once with the LAST value queued. Catches
        // regressions in the inner drain (for example an off-by-one or a
        // missing while loop) that would write each snapshot.
        let (tx, rx) = mpsc::channel::<PreferencesSnapshot>();
        let mut last_width = None;
        for i in 0..16 {
            let width = Some(100.0 + i as f32);
            last_width = width;
            tx.send(PreferencesSnapshot {
                object_list_width: width,
                ..PreferencesSnapshot::for_tests()
            })
            .unwrap();
        }
        drop(tx);

        let mut calls: Vec<Option<f32>> = Vec::new();
        run_settings_saver_loop(rx, |snap| calls.push(snap.object_list_width));

        assert_eq!(calls.len(), 1, "burst must coalesce to one call");
        assert_eq!(calls[0], last_width);
    }

    #[test]
    fn saver_mapping_carries_object_list_visibility() {
        // The snapshot-to-settings mapping must copy the panel visibility so a
        // hide survives a save.
        let mut settings = AppSettings::default();
        assert!(settings.object_list_visible());

        let mut snap = snapshot_with(ThemePreference::System);
        snap.object_list_visible = false;
        apply_snapshot_to_settings(&mut settings, &snap);

        assert!(!settings.object_list_visible());
    }

    #[test]
    fn saver_mapping_carries_object_list_geometry() {
        // The mapping must copy the panel anchor, offsets, size, and minimized
        // state so a drag or resize survives a save.
        let mut settings = AppSettings::default();

        let mut snap = snapshot_with(ThemePreference::System);
        snap.object_list_anchor_right = false;
        snap.object_list_anchor_bottom = true;
        snap.object_list_offset_x = Some(40.0);
        snap.object_list_offset_y = Some(52.0);
        snap.object_list_width = Some(260.0);
        snap.object_list_height = Some(180.0);
        snap.object_list_minimized = true;
        apply_snapshot_to_settings(&mut settings, &snap);

        assert!(!settings.object_list_anchor_right());
        assert!(settings.object_list_anchor_bottom());
        assert_eq!(settings.object_list_offset_x(), Some(40.0));
        assert_eq!(settings.object_list_offset_y(), Some(52.0));
        assert_eq!(settings.object_list_width(), Some(260.0));
        assert_eq!(settings.object_list_height(), Some(180.0));
        assert!(settings.object_list_minimized());
    }

    #[test]
    fn saver_mapping_carries_slice_view_visibility() {
        // The snapshot-to-settings mapping must copy the slice-view panel
        // visibility so a hide survives a save.
        let mut settings = AppSettings::default();
        assert!(settings.slice_view_visible());

        let mut snap = snapshot_with(ThemePreference::System);
        snap.slice_view_visible = false;
        apply_snapshot_to_settings(&mut settings, &snap);

        assert!(!settings.slice_view_visible());
    }

    #[test]
    fn saver_mapping_carries_slice_view_geometry() {
        // The mapping must copy the slice-view panel anchor, offsets, size, and
        // minimized state so a drag or resize survives a save.
        let mut settings = AppSettings::default();

        let mut snap = snapshot_with(ThemePreference::System);
        snap.slice_view_anchor_right = true;
        snap.slice_view_anchor_bottom = false;
        snap.slice_view_offset_x = Some(40.0);
        snap.slice_view_offset_y = Some(52.0);
        snap.slice_view_width = Some(260.0);
        snap.slice_view_height = Some(200.0);
        snap.slice_view_minimized = true;
        apply_snapshot_to_settings(&mut settings, &snap);

        assert!(settings.slice_view_anchor_right());
        assert!(!settings.slice_view_anchor_bottom());
        assert_eq!(settings.slice_view_offset_x(), Some(40.0));
        assert_eq!(settings.slice_view_offset_y(), Some(52.0));
        assert_eq!(settings.slice_view_width(), Some(260.0));
        assert_eq!(settings.slice_view_height(), Some(200.0));
        assert!(settings.slice_view_minimized());
    }

    #[test]
    fn saver_mapping_carries_the_projection() {
        let mut settings = AppSettings::default();
        let mut snap = snapshot_with(ThemePreference::System);
        snap.orthographic_view = true;
        apply_snapshot_to_settings(&mut settings, &snap);
        assert!(settings.orthographic_view());
    }

    #[test]
    fn saver_mapping_carries_the_repeat_of_fix_all() {
        let mut settings = AppSettings::default();
        let mut snap = snapshot_with(ThemePreference::System);
        snap.fix_all_repeat = false;
        apply_snapshot_to_settings(&mut settings, &snap);
        assert!(!settings.fix_all_repeat());
    }

    #[test]
    fn saver_mapping_carries_the_rafts_under_the_plate() {
        let mut settings = AppSettings::default();
        let mut snap = snapshot_with(ThemePreference::System);
        assert!(snap.hide_rafts_under_plate);
        snap.hide_rafts_under_plate = false;
        apply_snapshot_to_settings(&mut settings, &snap);
        assert!(!settings.hide_rafts_under_plate());
        assert!(!snap.support_lines_under_plate);
        snap.support_lines_under_plate = true;
        apply_snapshot_to_settings(&mut settings, &snap);
        assert!(settings.support_lines_under_plate());
    }

    #[test]
    fn saver_mapping_carries_the_lift_of_models_on_the_plate() {
        let mut settings = AppSettings::default();
        let mut snap = snapshot_with(ThemePreference::System);
        snap.lift_models_on_plate = true;
        apply_snapshot_to_settings(&mut settings, &snap);
        assert!(settings.lift_models_on_plate());
    }

    #[test]
    fn saver_mapping_carries_last_open_dir() {
        // The mapping must copy the remembered open directory so it survives a
        // save.
        let mut settings = AppSettings::default();
        assert_eq!(settings.last_open_dir(), None);

        let mut snap = snapshot_with(ThemePreference::System);
        snap.last_open_dir = Some(PathBuf::from("/models"));
        apply_snapshot_to_settings(&mut settings, &snap);

        assert_eq!(settings.last_open_dir(), Some(PathBuf::from("/models")));
    }

    #[test]
    fn spawn_settings_saver_joins_cleanly_on_drop() {
        // Smoke test for the production spawn path: drop the sender without
        // sending any snapshot, so the worker exits via channel-closed. The
        // join in `SettingsSaverJoin::drop` must complete without hanging,
        // matching the shutdown behaviour `AppState::drop` relies on.
        let (tx, saver) =
            spawn_settings_saver(None, LoadOutcome::NotRead).expect("spawn settings-saver thread");
        drop(tx);
        drop(saver);
    }

    #[test]
    fn the_saver_replaces_an_unusable_file_first() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "this is not valid TOML").unwrap();
        let file = SettingsFile::at(path.clone());
        let loaded = file.load();

        let (tx, saver) =
            spawn_settings_saver(Some(file), loaded).expect("spawn settings-saver thread");
        drop(tx);
        drop(saver);

        let written = std::fs::read_to_string(&path).unwrap();
        let version = crate::app_settings::APP_SETTINGS_SCHEMA_VERSION;
        assert!(
            written.contains(&format!("version = {version}")),
            "got:\n{written}"
        );
    }

    /// Loads the file at `path` and starts a saver on it, as a new process of
    /// the app does.
    fn start_saver(path: PathBuf) -> (Sender<PreferencesSnapshot>, SettingsSaverJoin) {
        let file = SettingsFile::at(path);
        let loaded = file.load();
        spawn_settings_saver(Some(file), loaded).expect("spawn settings-saver thread")
    }

    #[test]
    fn two_processes_keep_each_others_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        let es = LanguagePreference::Bundled(BundledLanguage::from_code("es").unwrap());
        let (to_a, saver_a) = start_saver(path.clone());
        let (to_b, saver_b) = start_saver(path.clone());

        let a = PreferencesSnapshot {
            language: es,
            ..PreferencesSnapshot::for_tests()
        };
        to_a.send(a).unwrap();
        drop(to_a);
        drop(saver_a);
        let b = PreferencesSnapshot {
            object_list_visible: false,
            ..PreferencesSnapshot::for_tests()
        };
        to_b.send(b).unwrap();
        drop(to_b);
        drop(saver_b);

        let saved = SettingsFile::at(path).load().settings();
        assert_eq!(saved.language(), es);
        assert!(!saved.object_list_visible());
    }

    #[test]
    fn two_processes_keep_each_others_favourites() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        let x = PrinterId::new("printer-x").unwrap();
        let y = PrinterId::new("printer-y").unwrap();
        let (to_a, saver_a) = start_saver(path.clone());
        let (to_b, saver_b) = start_saver(path.clone());

        let mut a = PreferencesSnapshot::for_tests();
        a.favourite_printers.insert(x.clone());
        to_a.send(a).unwrap();
        drop(to_a);
        drop(saver_a);
        let mut b = PreferencesSnapshot::for_tests();
        b.favourite_printers.insert(y.clone());
        to_b.send(b).unwrap();
        drop(to_b);
        drop(saver_b);

        let saved = SettingsFile::at(path).load().settings();
        assert_eq!(
            saved.favourite_printers(),
            std::collections::BTreeSet::from([x, y])
        );
    }

    #[test]
    fn a_good_save_makes_the_snapshot_the_next_base() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = SettingsFile::at(tmp.path().join("settings.toml"));
        let snap = PreferencesSnapshot {
            object_list_visible: false,
            ..PreferencesSnapshot::for_tests()
        };

        let next = save_snapshot(Some(&file), AppSettings::default(), &snap);
        assert!(!next.object_list_visible());
        assert!(!file.load().settings().object_list_visible());
    }

    #[test]
    fn the_save_after_a_failed_one_carries_its_change() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        let file = SettingsFile::at(path.clone());
        // A directory that is not empty in the place of the file makes the save
        // fail.
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("blocker"), "").unwrap();
        let es = LanguagePreference::Bundled(BundledLanguage::from_code("es").unwrap());
        let first = PreferencesSnapshot {
            language: es,
            ..PreferencesSnapshot::for_tests()
        };

        let base = save_snapshot(Some(&file), AppSettings::default(), &first);
        assert_eq!(base, AppSettings::default());

        // The file comes back empty, which reads as the defaults. A base that
        // took the failed change would leave `es` out of this save.
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::write(&path, "").unwrap();
        let second = PreferencesSnapshot {
            object_list_visible: false,
            ..first
        };
        save_snapshot(Some(&file), base, &second);

        let saved = file.load().settings();
        assert_eq!(saved.language(), es);
        assert!(!saved.object_list_visible());
    }

    #[test]
    fn with_no_file_the_base_stays() {
        let snap = PreferencesSnapshot {
            object_list_visible: false,
            ..PreferencesSnapshot::for_tests()
        };
        let next = save_snapshot(None, AppSettings::default(), &snap);
        assert_eq!(next, AppSettings::default());
    }
}

#[cfg(test)]
mod subscribe_window_preferences_tests {
    use sc_mesh_fixtures::unit_cube_mesh;
    use sc_print_primitives::PrinterId;
    use sc_scene_fixtures::meshes_as_roots;
    use slint::Model;

    use super::*;
    use crate::ThemePreference;
    use crate::build_volume::{BuildVolume, NO_PRINTER_BUILD_VOLUME};
    use crate::test_support::catalog_entries::printer_entry;
    use crate::test_support::language_pick::pick_language;
    use crate::test_support::slint_thread::on_fresh_slint_thread;

    /// A main window and its controller, subscribed to `bus` after the UI
    /// language, as `spawn_main_window` does. The catalog holds 1 printer, and
    /// the default printer of `bus` is not in it, so the default plate starts
    /// as the placeholder.
    struct SubscribedWindow {
        bus: Rc<PreferencesBus>,
        window: MainWindow,
        controller: Rc<ViewportController>,
        _ui_language: UiLanguage,
        _subscription: Subscription,
    }

    fn listed_printer() -> PrinterId {
        PrinterId::new("listed-printer").expect("valid printer id")
    }

    /// The Preferences card over the window of `subscribed`, sending nowhere.
    fn test_card(subscribed: &SubscribedWindow) -> WiredPreferences {
        open_preferences(
            &subscribed.window,
            &subscribed.bus,
            Rc::new(RefCell::new(Rc::new(ProfileCatalog::from_entries(
                Vec::new(),
                Vec::new(),
            )))),
            Weak::new(),
            CardActions {
                open_setup: Rc::new(|_| {}),
                import_settings: Rc::new(|| {}),
            },
        )
    }

    fn subscribed_window() -> SubscribedWindow {
        let ghost = PrinterId::new("ghost-printer").expect("valid printer id");
        let bus = PreferencesBus::new(PreferencesSnapshot {
            default_printer: Some(ghost),
            ..PreferencesSnapshot::for_tests()
        });
        let catalog = ProfileCatalog::from_entries(
            vec![printer_entry(
                listed_printer(),
                "Alpha",
                [120.0, 68.0, 150.0],
            )],
            Vec::new(),
        );
        let envelope = DefaultEnvelope::new(&bus, Rc::new(RefCell::new(Rc::new(catalog))));
        let window = MainWindow::new().expect("the headless platform creates a main window");
        let ui_language = UiLanguage::follow(InstalledTranslations::proven_by(&window), &bus);
        let controller = Rc::new(ViewportController::new(
            &window,
            SceneDocument::new(),
            Rc::new(PendingLoad::new()),
            DeviceLoss::default(),
            &bus,
        ));
        controller.register_document_listener();
        show_envelope(&controller, &envelope);
        let subscription =
            subscribe_window_preferences(&bus, &window, controller.clone(), envelope);
        SubscribedWindow {
            bus,
            window,
            controller,
            _ui_language: ui_language,
            _subscription: subscription,
        }
    }

    fn first_object_name(window: &MainWindow) -> String {
        window
            .get_object_list()
            .row_data(0)
            .expect("the scene has an object")
            .text
            .to_string()
    }

    #[test]
    fn a_theme_change_reaches_the_window() {
        let (before, after) = on_fresh_slint_thread(|| {
            let subscribed = subscribed_window();
            let before = subscribed.window.get_theme();
            subscribed.bus.update(|snap| {
                snap.theme = ThemePreference::Dark;
                PreferencesChange::Theme
            });
            (before, subscribed.window.get_theme())
        });
        assert_eq!(before, ThemePreference::System);
        assert_eq!(after, ThemePreference::Dark);
    }

    #[test]
    fn a_default_printer_change_sets_the_new_default_plate() {
        let (before, after) = on_fresh_slint_thread(|| {
            let subscribed = subscribed_window();
            let before = subscribed.controller.build_volume();
            subscribed.bus.update(|snap| {
                snap.default_printer = Some(listed_printer());
                PreferencesChange::DefaultPrinter
            });
            (before, subscribed.controller.build_volume())
        });
        assert_eq!(before, NO_PRINTER_BUILD_VOLUME);
        assert_eq!(after, BuildVolume::new(120.0, 68.0, 150.0));
    }

    #[test]
    fn every_other_change_keeps_the_build_volume() {
        for change in [
            PreferencesChange::Theme,
            PreferencesChange::MenuLayout,
            PreferencesChange::Language,
            PreferencesChange::DefaultResin,
            PreferencesChange::OutputFormat,
            PreferencesChange::AaLevel,
            PreferencesChange::PrescanSupports,
            PreferencesChange::SmoothModels,
            PreferencesChange::FrameRate,
            PreferencesChange::Gizmo,
            PreferencesChange::Projection,
            PreferencesChange::LiftModelsOnPlate,
            PreferencesChange::OverhangMap,
            PreferencesChange::FixAllRepeat,
            PreferencesChange::Controls,
            PreferencesChange::HideRaftsUnderPlate,
            PreferencesChange::SupportLinesUnderPlate,
            PreferencesChange::SupportView,
            PreferencesChange::DiagnosticLog,
            PreferencesChange::SilencedMessages,
            PreferencesChange::ObjectListPanel,
            PreferencesChange::SliceControlPanel,
            PreferencesChange::SliceViewPanel,
            PreferencesChange::LastOpenDir,
            PreferencesChange::StartDialog,
            PreferencesChange::RepairOnImport,
            PreferencesChange::ReloadOnChange,
            PreferencesChange::CheckUpdates,
            PreferencesChange::DeadZones,
            PreferencesChange::RecentFiles,
        ] {
            let build_volume = on_fresh_slint_thread(move || {
                let subscribed = subscribed_window();
                // Not the default plate, so a push of the plate would show.
                subscribed
                    .controller
                    .set_build_volume(BuildVolume::new(10.0, 20.0, 30.0));
                subscribed.bus.update(move |_| change);
                subscribed.controller.build_volume()
            });
            assert_eq!(
                build_volume,
                BuildVolume::new(10.0, 20.0, 30.0),
                "{change:?}"
            );
        }
    }

    #[test]
    fn a_language_change_pushes_the_object_names_again() {
        let (english, spanish, expected) = on_fresh_slint_thread(|| {
            let subscribed = subscribed_window();
            subscribed
                .controller
                .install_graph_for_test(meshes_as_roots([unit_cube_mesh()]));
            pick_language(&subscribed.bus, "en");
            let english = first_object_name(&subscribed.window);
            pick_language(&subscribed.bus, "es");
            let expected = ctr!("ObjectList", "Object {}", 1).to_string();
            (english, first_object_name(&subscribed.window), expected)
        });
        assert_eq!(english, "Object 1");
        assert_ne!(spanish, english);
        assert_eq!(spanish, expected);
    }

    #[test]
    fn a_language_change_repaints_the_viewport() {
        let owed = on_fresh_slint_thread(|| {
            let subscribed = subscribed_window();
            subscribed.controller.clear_frame_state_for_test();
            pick_language(&subscribed.bus, "es");
            subscribed.controller.redraw_owed_for_test()
        });
        assert!(owed);
    }

    /// Spanish runs longer than English, and a narrow window wraps it more:
    /// the question before the diagnostic log still holds its buttons (#74).
    #[test]
    fn the_log_question_holds_its_buttons_in_a_narrow_window() {
        let around = on_fresh_slint_thread(|| {
            let subscribed = subscribed_window();
            pick_language(&subscribed.bus, "es");
            let _card = test_card(&subscribed);
            let window = &subscribed.window;
            window.window().set_size(slint::PhysicalSize::new(900, 560));
            window.show().expect("the headless platform shows it");
            let prefs = window.global::<crate::Prefs>();
            prefs.set_page(crate::preferences_window::page::PRIVACY);
            prefs.invoke_diagnostic_log_changed(true);
            crate::test_support::message_cards::card_around_primary_button(window.window())
        });
        assert_eq!(around, (true, true), "(card right of the button, below it)");
    }

    /// The whole way of Preferences > Privacy (#74): the box ticked, the
    /// question answered with Enter in the window, `session.log` started with
    /// the session so far, and the box shown on.
    #[test]
    fn turning_the_log_on_in_preferences_writes_session_log() {
        let _serial = crate::breadcrumbs::serial();
        let dir = tempfile::tempdir().expect("a temporary folder");
        let log = on_fresh_slint_thread(|| {
            crate::breadcrumbs::write_log_into(dir.path());
            crate::breadcrumbs::start(crate::VERSION, crate::diagnostics::commit());
            let subscribed = subscribed_window();
            let _card = test_card(&subscribed);
            subscribed
                .window
                .show()
                .expect("the headless platform shows it");
            let prefs = subscribed.window.global::<crate::Prefs>();
            prefs.invoke_diagnostic_log_changed(true);
            let window = subscribed.window.window();
            for event in [
                slint::platform::WindowEvent::KeyPressed {
                    text: slint::platform::Key::Return.into(),
                },
                slint::platform::WindowEvent::KeyReleased {
                    text: slint::platform::Key::Return.into(),
                },
            ] {
                window.dispatch_event(event);
            }
            crate::breadcrumbs::note("test: after turning it on");
            let log = std::fs::read_to_string(dir.path().join("session.log"));
            let shown_on = prefs.get_diagnostic_log();
            // Closes the file, so the folder can go.
            crate::breadcrumbs::set_enabled(false).expect("the trail has started");
            (log, shown_on)
        });
        let (log, shown_on) = log;
        assert!(shown_on);
        let log = log.expect("turning the log on starts session.log");
        assert!(log.contains(" start v"), "{log}");
        assert!(log.contains("test: after turning it on"), "{log}");
    }
}

#[cfg(test)]
mod file_drag_tests {
    use super::*;

    #[test]
    fn a_hovered_file_is_a_hover() {
        let event = winit::event::WindowEvent::HoveredFile(PathBuf::from("/models/cube.stl"));
        assert_eq!(FileDrag::from_winit(&event), Some(FileDrag::Hovered));
    }

    #[test]
    fn a_cancelled_hover_is_a_hover_cancel() {
        let event = winit::event::WindowEvent::HoveredFileCancelled;
        assert_eq!(FileDrag::from_winit(&event), Some(FileDrag::HoverCancelled));
    }

    #[test]
    fn a_dropped_file_keeps_its_path() {
        let event = winit::event::WindowEvent::DroppedFile(PathBuf::from("/models/cube.stl"));
        assert_eq!(
            FileDrag::from_winit(&event),
            Some(FileDrag::Dropped(PathBuf::from("/models/cube.stl")))
        );
    }

    #[test]
    fn another_window_event_is_no_drag() {
        let event = winit::event::WindowEvent::Focused(true);
        assert_eq!(FileDrag::from_winit(&event), None);
    }
}

#[cfg(test)]
mod window_wiring_tests {
    use std::sync::Arc;

    use crate::build_volume::BuildVolume;

    use sc_mesh_core::transform::Transform3D;
    use sc_mesh_fixtures::unit_cube_mesh;
    use sc_print_primitives::PrinterId;
    use sc_scene_edit::SceneFragment;
    use sc_scene_fixtures::meshes_as_roots;
    use slint::Model;
    use slint::platform::WindowEvent;

    use super::*;
    use crate::language::{BundledLanguage, LanguagePreference};
    use crate::test_support::catalog_entries::printer_entry;
    use crate::test_support::slint_thread::on_fresh_slint_thread;
    use crate::{MainWindow, WorkspaceSection};

    fn listed_printer() -> PrinterId {
        PrinterId::new("listed-printer").expect("valid printer id")
    }

    /// Builds an `AppState` that reads and writes no file. The preferences
    /// start as `snapshot`; the catalog holds 1 printer.
    fn test_app(snapshot: PreferencesSnapshot) -> Rc<AppState> {
        let prefs = PreferencesBus::new(snapshot);
        let catalog = Rc::new(RefCell::new(Rc::new(ProfileCatalog::from_entries(
            vec![printer_entry(
                listed_printer(),
                "Alpha",
                [120.0, 68.0, 150.0],
            )],
            Vec::new(),
        ))));
        let default_envelope = DefaultEnvelope::new(&prefs, catalog.clone());
        Rc::new(AppState {
            about_window: RefCell::new(None),
            setup_window: RefCell::new(None),
            preferences_window: RefCell::new(None),
            main_windows: RefCell::new(HashMap::new()),
            next_window_id: Cell::new(0),
            // These tests save no settings, so the settings listener does
            // nothing.
            _settings_sub: prefs.subscribe(|_, _| {}),
            ui_language: OnceCell::new(),
            start_dialogs: RefCell::new(HashMap::new()),
            prefs,
            catalog,
            default_envelope,
            clipboard: RefCell::new(None),
            dropped: RefCell::new(HashMap::new()),
            focused_window: Cell::new(None),
            handoffs: RefCell::new(VecDeque::new()),
            handoff_retry: Cell::new(false),
            device_loss: DeviceLoss::default(),
            // These tests autosave nothing.
            autosave: None,
            _settings_saver: SettingsSaverJoin { join: None },
        })
    }

    /// Creates a main window and its controller as `spawn_main_window` does.
    fn new_window(app: &AppState) -> (MainWindow, Rc<PendingLoad>, Rc<ViewportController>) {
        let window = MainWindow::new().expect("the headless platform creates a main window");
        let pending_load = Rc::new(PendingLoad::new());
        let controller = Rc::new(ViewportController::new(
            &window,
            SceneDocument::new(),
            pending_load.clone(),
            app.device_loss.clone(),
            &app.prefs,
        ));
        controller.register_document_listener();
        show_envelope(&controller, &app.default_envelope);
        (window, pending_load, controller)
    }

    /// Adds a main window to `app` and returns its id. The window gets its
    /// drivers and its preference listener, but no other callback, and none of
    /// the parts that need a GPU surface.
    fn add_window(app: &Rc<AppState>) -> u64 {
        let (window, _pending_load, controller) = new_window(app);
        let drivers = app.install_window_drivers(&window, &controller);
        let subscription = subscribe_window_preferences(
            &app.prefs,
            &window,
            controller.clone(),
            app.default_envelope.clone(),
        );
        let id = app.next_window_id.get();
        app.next_window_id.set(id + 1);
        app.main_windows.borrow_mut().insert(
            id,
            WiredMainWindow {
                window,
                controller,
                autosaver: None,
                _subscription: subscription,
                _drivers: drivers,
            },
        );
        id
    }

    fn window_of(app: &AppState, id: u64) -> MainWindow {
        app.main_windows.borrow()[&id].window.clone_strong()
    }

    fn controller_of(app: &AppState, id: u64) -> Rc<ViewportController> {
        app.main_windows.borrow()[&id].controller.clone()
    }

    fn load_cube(controller: &ViewportController) {
        controller.install_graph_for_test(meshes_as_roots([unit_cube_mesh()]));
    }

    /// Loads a cube into window `id`, selects it and opens the Transform
    /// section, where copy and paste work.
    fn load_selected_cube(app: &AppState, id: u64) {
        let controller = controller_of(app, id);
        load_cube(&controller);
        let leaf = controller
            .document()
            .with_scene(|scene| scene.leaf_id_at_index(0))
            .flatten()
            .expect("the cube is a leaf");
        controller
            .document()
            .set_selection(Selection::One(LeafId(leaf)));
        controller.set_section(WorkspaceSection::Transform);
    }

    fn cube_clipboard() -> Clipboard {
        Clipboard::new(SceneFragment::from_leaf_snapshot(
            Arc::new(unit_cube_mesh()),
            Transform3D::Identity,
        ))
    }

    #[test]
    fn the_drivers_list_the_default_printer_in_the_slice_panel() {
        let listed = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot {
                default_printer: Some(listed_printer()),
                ..PreferencesSnapshot::for_tests()
            });
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            (
                window.get_slice_printer_options().row_count(),
                window.get_slice_printer_current_index(),
            )
        });
        assert_eq!(listed, (1, 0));
    }

    #[test]
    fn a_slice_press_without_a_printer_says_why() {
        let headings = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            window.invoke_slice_requested();
            controller.dialogs().error_headings_for_test()
        });
        assert_eq!(headings, ["Cannot slice"]);
    }

    #[test]
    fn a_repair_press_with_a_scene_starts_a_repair() {
        let (before, after) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            load_cube(&controller);
            controller.set_section(WorkspaceSection::Transform);
            let before = window.get_repairing_in_progress();
            window.invoke_repair_requested();
            (before, window.get_repairing_in_progress())
        });
        assert_eq!((before, after), (false, true));
    }

    /// A zone preset's grid (#464) shows on at its preset's spacing, turns
    /// off and back on at the spacing shown, takes another one; the preset
    /// keeps the change as its own (#564), another preset has its own grid,
    /// and Reset to default brings the spacing that ships back. The tab
    /// starts on the first preset, "Miniatures 20~65 mm" (#490).
    #[test]
    fn a_zone_presets_grid_turns_off_and_takes_a_spacing_in_the_tab() {
        let steps = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            let read = |w: &MainWindow| {
                (
                    w.get_support_preset_index(),
                    w.get_support_grid_on(),
                    w.get_support_grid_spacing(),
                    w.get_support_grid_hint().to_string(),
                )
            };
            let mut steps = vec![read(&window)];
            // "Miniatures 20~65 mm" is the first preset, "Statues 150 mm+" the third.
            window.invoke_support_preset_picked(0);
            steps.push(read(&window));
            window.invoke_support_option_changed(12, 0.0);
            steps.push(read(&window));
            // Off, the spacing waits as it is.
            window.invoke_support_option_changed(13, 5.0);
            steps.push(read(&window));
            window.invoke_support_option_changed(12, 7.0);
            steps.push(read(&window));
            window.invoke_support_option_changed(13, 5.0);
            steps.push(read(&window));
            window.invoke_support_option_changed(13, 0.2);
            steps.push(read(&window));
            window.invoke_support_preset_picked(2);
            steps.push(read(&window));
            window.invoke_support_preset_picked(0);
            steps.push(read(&window));
            window.invoke_support_preset_revert();
            steps.push(read(&window));
            steps
        });
        let hint = |mm| format!("Recommended for this preset: {mm} mm.");
        let expected = [
            (0, true, 7.0, hint(7)),
            (0, true, 7.0, hint(7)),
            (0, false, 7.0, hint(7)),
            (0, false, 7.0, hint(7)),
            (0, true, 7.0, hint(7)),
            (0, true, 5.0, hint(7)),
            (0, true, 2.0, hint(7)),
            (2, true, 4.0, hint(4)),
            (0, true, 2.0, hint(7)),
            (0, true, 7.0, hint(7)),
        ];
        assert_eq!(steps, expected);
    }

    /// The shape panel (#564): a preset shows its support drawn, its sizes
    /// and their numbers; a number changed makes the preset the person's
    /// own, made from the built-in one, each size with its own numbers and
    /// a way back to the built-in one's; the zones take a size; and going
    /// back brings the built-in preset back.
    #[test]
    fn the_shape_panel_edits_the_preset_and_goes_back_to_it() {
        on_fresh_slint_thread(|| {
            use slint::Model;
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            let values =
                |w: &MainWindow| -> Vec<f32> { w.get_support_shape_values().iter().collect() };
            let tips = |w: &MainWindow| -> Vec<f32> {
                w.get_support_shape_sizes().iter().map(|s| s.tip).collect()
            };
            window.invoke_support_preset_picked(0);
            assert_eq!(window.get_support_preset_card_index(), 0);
            assert_eq!(
                window.get_support_shape_scope().as_str(),
                "Preset Miniatures"
            );
            assert_eq!(window.get_support_shape_size_name().as_str(), "S");
            let defaults =
                |w: &MainWindow| -> Vec<f32> { w.get_support_shape_defaults().iter().collect() };
            assert_eq!(defaults(&window), values(&window));
            assert_eq!(values(&window)[0], 0.24);
            assert_eq!(window.get_support_zone_rows().row_count(), 8);
            // The support drawn in 3D with its four numbers, and a lens on
            // its tip and one on its foot (#567).
            let numbers = |w: &MainWindow| -> Vec<i32> {
                w.get_support_shape_callouts()
                    .iter()
                    .filter(|c| c.chip)
                    .map(|c| c.field)
                    .collect()
            };
            assert_eq!(numbers(&window), [0, 2, 1, 3]);
            assert!(
                window.get_support_shape_picture().size().width > 0,
                "the support is drawn"
            );
            assert!(window.get_support_shape_tip_picture().size().width > 0);
            assert!(window.get_support_shape_foot_picture().size().width > 0);
            assert!(
                window
                    .get_support_shape_foot_callouts()
                    .iter()
                    .any(|c| c.chip && c.field == 6),
                "the foot's lens numbers its thickness"
            );
            // As a plan: the same numbers, on the plate; and back.
            assert!(!window.get_support_shape_flat());
            let words = |w: &MainWindow| -> Vec<i32> {
                w.get_support_shape_callouts()
                    .iter()
                    .filter(|c| !c.chip && c.word != 0)
                    .map(|c| c.word)
                    .collect()
            };
            assert!(!words(&window).contains(&2));
            window.invoke_support_shape_flat_picked(true);
            assert!(window.get_support_shape_flat());
            assert_eq!(numbers(&window), [0, 2, 1, 3]);
            assert!(words(&window).contains(&2), "the plan names the plate");
            window.invoke_support_shape_flat_picked(false);
            assert!(!words(&window).contains(&2));
            assert_eq!(
                window.get_support_based_on().as_str(),
                "Miniatures, as it ships"
            );
            assert!(!window.get_support_preset_resettable());

            // A thicker trunk: Miniatures keeps it as its own change, and
            // the field can go back to 1.1.
            window.invoke_support_shape_value(1, 1.3);
            assert_eq!(window.get_support_preset_card_index(), 0);
            assert_eq!(
                window.get_support_shape_scope().as_str(),
                "Preset Miniatures"
            );
            assert_eq!(
                window.get_support_based_on().as_str(),
                "Miniatures, with your changes"
            );
            // Another preset and back: the change is still there.
            assert!(window.get_support_preset_resettable());
            window.invoke_support_preset_picked(1);
            assert_eq!(
                window.get_support_based_on().as_str(),
                "Figures, as it ships"
            );
            window.invoke_support_preset_picked(0);
            assert_eq!(window.get_support_preset_card_index(), 0);
            assert_eq!(values(&window)[1], 1.3);
            assert_eq!(defaults(&window)[1], 1.1);
            window.invoke_support_shape_size_picked(0);
            assert_eq!(window.get_support_shape_size_name().as_str(), "XS");
            assert_eq!(values(&window)[1], 1.1, "XS keeps its own trunk");
            // A tip is the size's own.
            window.invoke_support_shape_value(0, 0.2);
            assert_eq!(tips(&window), [0.2, 0.24, 0.3, 0.4]);
            // The overhangs place medium tips now.
            let first_row = window.get_support_zone_rows().row_data(0);
            let built_in_size = first_row.map_or(-1, |r| r.default_size);
            assert!(built_in_size >= 0);
            window.invoke_support_zone_size(0, 2);
            assert_eq!(
                window
                    .get_support_zone_rows()
                    .row_data(0)
                    .map(|r| (r.size, r.default_size)),
                Some((2, built_in_size))
            );
            window.invoke_support_zone_spacing(0, 2.5);
            assert_eq!(
                window
                    .get_support_zone_rows()
                    .row_data(0)
                    .map(|r| r.spacing),
                Some(2.5)
            );
            // The whole preset (#363): bracing from another preset, a
            // pattern, small islands and how far a trunk looks for the plate.
            let choices =
                |w: &MainWindow| -> Vec<i32> { w.get_support_shape_choices().iter().collect() };
            assert_eq!(choices(&window)[4], 0, "Miniatures braces as auto support");
            assert_eq!(window.get_support_bracing_presets().row_count(), 5);
            window.invoke_support_shape_choice(4, 3);
            assert_eq!(choices(&window)[4], 3);
            assert_eq!(values(&window)[9], 2.0, "the tall object's braces");
            window.invoke_support_shape_choice(1, 2);
            assert_eq!(choices(&window)[1], 2);
            assert_eq!(choices(&window)[4], -1, "no longer one of them");
            window.invoke_support_shape_choice(5, 0);
            assert_eq!(choices(&window)[5], 0);
            window.invoke_support_shape_value(18, 12.0);
            assert_eq!(values(&window)[18], 12.0);
            assert_eq!(defaults(&window)[18], 30.0);
            // Kept as the preset's own change, across another preset.
            window.invoke_support_preset_picked(1);
            window.invoke_support_preset_picked(0);
            assert_eq!(values(&window)[18], 12.0);
            assert_eq!(choices(&window)[1], 2);

            window.invoke_support_preset_revert();
            assert_eq!(choices(&window)[4], 0);
            assert_eq!(values(&window)[18], 30.0);
            assert_eq!(window.get_support_preset_card_index(), 0);
            assert_eq!(
                window.get_support_based_on().as_str(),
                "Miniatures, as it ships"
            );
            assert_eq!(values(&window)[1], 1.1);
            assert_eq!(tips(&window), [0.18, 0.24, 0.3, 0.4]);
        });
    }

    /// The Manual page (#564): the panel shows the sizes the hand tools
    /// place, the person's own; changing one leaves every preset of
    /// Generate as it was, and they go back to the ones that ship.
    #[test]
    fn the_manual_page_edits_the_hand_sizes_and_no_preset() {
        on_fresh_slint_thread(|| {
            use slint::Model;
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            let values =
                |w: &MainWindow| -> Vec<f32> { w.get_support_shape_values().iter().collect() };
            let page = |w: &MainWindow, page: i32| {
                w.set_support_page(page);
                w.invoke_support_page_changed();
            };
            window.invoke_support_preset_picked(0);
            let auto = values(&window);

            page(&window, 1);
            assert_eq!(window.get_support_shape_scope().as_str(), "Hand supports");
            assert_eq!(window.get_support_shape_size_name().as_str(), "S");
            assert_eq!(window.get_support_shape_sizes().row_count(), 4);
            assert!(!window.get_support_hand_changed());
            // The large chip: the size Add places, as key 4 picks it.
            window.invoke_support_shape_size_picked(3);
            assert_eq!(window.get_support_tip_size(), 4);
            assert_eq!(window.get_support_shape_size_name().as_str(), "L");
            assert_eq!(values(&window)[0], 0.4);
            window.invoke_support_shape_value(1, 2.0);
            assert_eq!(values(&window)[1], 2.0);
            assert_eq!(window.get_support_shape_defaults().iter().nth(1), Some(1.1));
            assert!(window.get_support_hand_changed());
            window.invoke_support_shape_size_picked(1);
            assert_eq!(values(&window)[1], 1.1, "the small one keeps its trunk");

            // Generate's preset is as it was.
            page(&window, 0);
            assert_eq!(window.get_support_preset_card_index(), 0);
            assert_eq!(
                window.get_support_shape_scope().as_str(),
                "Preset Miniatures"
            );
            assert_eq!(values(&window), auto);
            window.invoke_support_shape_size_picked(3);
            assert_eq!(values(&window)[1], 1.1, "the preset's large size too");

            page(&window, 1);
            window.invoke_support_hand_reset();
            assert!(!window.get_support_hand_changed());
            window.invoke_support_shape_size_picked(3);
            assert_eq!(values(&window)[1], 1.1);
        });
    }

    #[test]
    fn support_options_reach_the_tab_clamped_and_presets_apply() {
        let (density, clamped, preset_index, names) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            window.invoke_support_option_changed(10, 2.0);
            let density = window.get_support_raft_thickness();
            window.invoke_support_option_changed(10, 999.0);
            let clamped = window.get_support_raft_thickness();
            window.invoke_support_preset_picked(1);
            let names: Vec<String> = window
                .get_support_preset_names()
                .iter()
                .map(|n| n.to_string())
                .collect();
            (density, clamped, window.get_support_preset_index(), names)
        });
        assert_eq!(density, 2.0);
        assert_eq!(clamped, 3.0, "the raft is 3 mm thick at most");
        assert_eq!(preset_index, 1);
        // Only the zone presets ship (#490).
        assert_eq!(
            names,
            [
                "Miniatures 20~65 mm",
                "Figures 65~150 mm",
                "Statues 150 mm+"
            ]
        );
    }

    #[test]
    fn a_support_press_starts_a_cancelable_run() {
        let (before, held, warned, after, cancelable) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let (window, _pending_load, controller) = new_window(&app);
            let _drivers = app.install_window_drivers(&window, &controller);
            load_cube(&controller);
            let before = window.get_support_gen_in_progress();
            // The cube rests on the plate, in the raft: the press waits for
            // the raft warning's answer (#131).
            window.invoke_generate_supports_requested();
            let held = window.get_support_gen_in_progress();
            let warned = !window.get_support_raft_clash_message().is_empty();
            window.invoke_support_raft_ignore_requested();
            let after = window.get_support_gen_in_progress();
            let cancelable = window.get_support_gen_cancelable();
            window.invoke_support_gen_cancel_requested();
            (before, held, warned, after, cancelable)
        });
        assert_eq!(
            (before, held, warned, after, cancelable),
            (false, false, true, true, true)
        );
    }

    #[test]
    fn the_copy_keystroke_copies_the_selection_of_its_own_window() {
        let copied = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let empty = add_window(&app);
            let loaded = add_window(&app);
            load_selected_cube(&app, loaded);
            app.wire_clipboard(&window_of(&app, empty), empty);
            app.wire_clipboard(&window_of(&app, loaded), loaded);

            window_of(&app, empty).invoke_copy_pressed();
            let from_empty = app.clipboard.borrow().is_some();
            window_of(&app, loaded).invoke_copy_pressed();
            (from_empty, app.clipboard.borrow().is_some())
        });
        assert_eq!(copied, (false, true));
    }

    /// Once the scene stands still, its footprints are drawn in the
    /// background and kept for the next Arrange (#560), and so are the
    /// supports a model with none yet will get (#555).
    #[test]
    fn a_still_scene_has_its_footprints_drawn_ahead() {
        let kept = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            load_selected_cube(&app, id);
            let mesh = controller_of(&app, id)
                .document()
                .with_scene(|scene| {
                    let leaf = scene.leaf_id_at_index(0)?;
                    scene.graph().leaf_mesh_arc(leaf).cloned()
                })
                .flatten()
                .expect("the cube's mesh");
            let started = std::time::Instant::now();
            while bread_arrange::kept_parts_of(&mesh) == 0
                && started.elapsed() < std::time::Duration::from_secs(10)
            {
                settle();
                thread::sleep(std::time::Duration::from_millis(50));
            }
            (
                bread_arrange::kept_parts_of(&mesh),
                crate::support_forecast::is_kept_for(&mesh),
            )
        });
        assert_eq!(kept, (1, true));
    }

    /// Nothing is drawn ahead while a repair is running or about to start
    /// on what came in: it would take every core from it (#803). Once the
    /// repair is done, the drawing comes.
    #[test]
    fn footprints_wait_for_a_repair() {
        let (during, after) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            load_selected_cube(&app, id);
            // The cube slices as it came: the check on import lets go at
            // once. A broken model would keep the flag up until its repair.
            let started = std::time::Instant::now();
            while window.get_repair_on_import_pending()
                && started.elapsed() < std::time::Duration::from_secs(2)
            {
                settle();
            }
            window.set_repair_on_import_pending(true);
            let mesh = controller_of(&app, id)
                .document()
                .with_scene(|scene| {
                    let leaf = scene.leaf_id_at_index(0)?;
                    scene.graph().leaf_mesh_arc(leaf).cloned()
                })
                .flatten()
                .expect("the cube's mesh");
            let wait = |until: std::time::Duration| {
                let started = std::time::Instant::now();
                while bread_arrange::kept_parts_of(&mesh) == 0 && started.elapsed() < until {
                    settle();
                    thread::sleep(std::time::Duration::from_millis(50));
                }
                bread_arrange::kept_parts_of(&mesh)
            };
            let during = wait(std::time::Duration::from_secs(2));
            window.set_repair_on_import_pending(false);
            (during, wait(std::time::Duration::from_secs(10)))
        });
        assert_eq!((during, after), (0, 1));
    }

    #[test]
    fn the_menu_copy_copies_the_selection_of_its_own_window() {
        let copied = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let empty = add_window(&app);
            let loaded = add_window(&app);
            load_selected_cube(&app, loaded);
            app.wire_clipboard(&window_of(&app, empty), empty);
            app.wire_clipboard(&window_of(&app, loaded), loaded);

            window_of(&app, empty).invoke_context_copy_pressed();
            let from_empty = app.clipboard.borrow().is_some();
            window_of(&app, loaded).invoke_context_copy_pressed();
            (from_empty, app.clipboard.borrow().is_some())
        });
        assert_eq!(copied, (false, true));
    }

    /// Returns the number of objects in a window with 1 cube after a paste
    /// through `press`.
    fn objects_after_paste(press: fn(&MainWindow)) -> usize {
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            load_selected_cube(&app, id);
            let controller = controller_of(&app, id);
            controller.set_viewport_for_test(800.0, 600.0);
            controller.frame_camera_for_test();
            *app.clipboard.borrow_mut() = Some(cube_clipboard());
            let window = window_of(&app, id);
            app.wire_clipboard(&window, id);
            press(&window);
            controller.reachable_leaf_count_for_test()
        })
    }

    #[test]
    fn the_paste_keystroke_pastes_into_its_window() {
        assert_eq!(
            objects_after_paste(|window| window.invoke_paste_pressed()),
            2
        );
    }

    #[test]
    fn the_menu_paste_pastes_into_its_window() {
        assert_eq!(
            objects_after_paste(|window| window.invoke_context_paste_pressed(400.0, 300.0)),
            2
        );
    }

    /// Returns each call of the window's `show-context-menu` after a right
    /// press at `down` and a release at `up`, in the Transform section with a
    /// filled clipboard and nothing under the cursor.
    fn menus_after_right_button(
        down: (f32, f32),
        up: (f32, f32),
    ) -> Vec<(f32, f32, bool, bool, bool)> {
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            controller.set_section(WorkspaceSection::Transform);
            *app.clipboard.borrow_mut() = Some(cube_clipboard());
            let shown = Rc::new(RefCell::new(Vec::new()));
            window.on_show_context_menu({
                let shown = shown.clone();
                move |x, y, copy, paste, delete| {
                    shown.borrow_mut().push((x, y, copy, paste, delete));
                }
            });
            app.wire_context_menu(&window, &controller, id);

            window.invoke_viewport_right_pointer_down(down.0, down.1);
            window.invoke_viewport_right_pointer_up(up.0, up.1);
            shown.take()
        })
    }

    #[test]
    fn a_right_click_shows_the_menu_at_the_press_position() {
        assert_eq!(
            menus_after_right_button((100.0, 80.0), (101.0, 81.0)),
            [(100.0, 80.0, false, true, false)]
        );
    }

    #[test]
    fn a_right_drag_shows_no_menu() {
        assert!(menus_after_right_button((100.0, 80.0), (300.0, 240.0)).is_empty());
    }

    #[test]
    fn a_close_request_releases_only_its_window() {
        let open = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let closed = add_window(&app);
            let _kept = add_window(&app);
            let window = window_of(&app, closed);
            app.wire_window_events(&window, closed);

            window.window().dispatch_event(WindowEvent::CloseRequested);
            app.main_windows
                .borrow()
                .keys()
                .copied()
                .collect::<Vec<u64>>()
        });
        assert_eq!(open, [1]);
    }

    #[test]
    fn a_hovered_file_shows_the_drop_overlay() {
        let hovering = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            app.on_file_drag(&window, id, FileDrag::Hovered);
            window.get_drop_hovering()
        });
        assert!(hovering);
    }

    #[test]
    fn a_cancelled_hover_hides_the_drop_overlay() {
        let hovering = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            app.on_file_drag(&window, id, FileDrag::Hovered);
            app.on_file_drag(&window, id, FileDrag::HoverCancelled);
            window.get_drop_hovering()
        });
        assert!(!hovering);
    }

    #[test]
    fn a_dropped_file_hides_the_overlay_and_opens_in_its_window() {
        let (hovering, queued) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            app.on_file_drag(&window, id, FileDrag::Hovered);
            app.on_file_drag(
                &window,
                id,
                FileDrag::Dropped(PathBuf::from("/models/cube.stl")),
            );
            // What the drop's timer runs once the OS has handed over every
            // file of the drop.
            app.open_dropped(id);
            // The window has no GPU device yet, so the path waits on its
            // pending load.
            let queued = controller_of(&app, id).pending_load().take();
            (window.get_drop_hovering(), queued)
        });
        assert!(!hovering);
        assert_eq!(queued, Some(PathBuf::from("/models/cube.stl")));
    }

    fn leaf_count(controller: &ViewportController) -> usize {
        controller
            .document()
            .with_scene(|spatial| spatial.graph().reachable_leaf_count())
            .unwrap_or(0)
    }

    /// #384: two model files dropped on a window with a scene join it
    /// together, as one import and one undo step; nothing asks to replace
    /// the scene.
    #[test]
    fn models_dropped_on_a_scene_join_it_as_one_import() {
        let (waited, asked, joined, undone) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let a = crate::tests_model_import::write_box(dir.path(), "a.stl", [10.0, 10.0, 10.0]);
            let b = crate::tests_model_import::write_two_object_threemf(dir.path(), "b.3mf");
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            app.on_file_drag(&window, id, FileDrag::Hovered);
            app.on_file_drag(&window, id, FileDrag::Dropped(a));
            app.on_file_drag(&window, id, FileDrag::Dropped(b));
            // The OS hands the files over one by one: nothing starts until
            // the drop's last file is in.
            let waited = !controller.loader().is_busy();
            app.open_dropped(id);
            let asked = window.get_message_open();
            crate::tests_model_import::finish_loads(&controller);
            let joined = leaf_count(&controller);
            controller.on_undo_requested();
            (waited, asked, joined, leaf_count(&controller))
        });
        assert!(waited, "the drop's files open together");
        assert!(!asked, "a model never asks to replace the scene");
        assert_eq!(joined, 4, "the cube, the STL and the 3MF's 2 objects");
        assert_eq!(undone, 1, "one Undo takes the whole drop away");
    }

    /// #384: the menu's Import model hands every picked file over at once:
    /// they join the scene as one import.
    #[test]
    fn models_picked_together_join_the_scene_as_one_import() {
        let (joined, undone) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let a = crate::tests_model_import::write_box(dir.path(), "a.stl", [10.0, 10.0, 10.0]);
            let b = crate::tests_model_import::write_box(dir.path(), "b.stl", [8.0, 12.0, 6.0]);
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            app.open_paths_in_window(id, vec![a, b]);
            crate::tests_model_import::finish_loads(&controller);
            let joined = leaf_count(&controller);
            controller.on_undo_requested();
            (joined, leaf_count(&controller))
        });
        assert_eq!(joined, 3);
        assert_eq!(undone, 1);
    }

    /// #384: a project opened on a window with a scene asks to replace it,
    /// and the scene stays until the answer.
    #[test]
    fn a_project_opened_on_a_scene_asks_to_replace_it() {
        let (asked, heading, kept, busy) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            app.open_path_in_window(id, PathBuf::from("/projects/plate.bread"));
            (
                window.get_message_open(),
                window.get_message().source_name.to_string(),
                leaf_count(&controller),
                controller.loader().is_busy(),
            )
        });
        assert!(asked, "the replace prompt is up");
        assert_eq!(heading, "plate.bread", "it asks about the project");
        assert_eq!(kept, 1, "the scene stays until the answer");
        assert!(!busy, "nothing loads before the answer");
    }

    /// #384: a project opened with models opens none of them: a project
    /// replaces the scene, so it opens alone.
    #[test]
    fn a_project_opened_with_models_opens_alone() {
        let (heading, kept, busy) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            app.open_paths_in_window(
                id,
                vec![
                    PathBuf::from("/projects/plate.bread"),
                    PathBuf::from("/models/goblin.stl"),
                ],
            );
            (
                window.get_message().heading.to_string(),
                leaf_count(&controller),
                controller.loader().is_busy(),
            )
        });
        assert_eq!(heading, "A project opens alone");
        assert_eq!(kept, 1);
        assert!(!busy);
    }

    fn bundled(code: &str) -> LanguagePreference {
        LanguagePreference::Bundled(BundledLanguage::from_code(code).expect("bundled language"))
    }

    /// Returns the default heading of an error message in a new window, in the
    /// language in force.
    fn error_heading() -> String {
        MainWindow::new()
            .expect("the headless platform creates components")
            .get_message_default_heading()
            .to_string()
    }

    /// Returns the heading of an error dialog created after the first window of
    /// an app whose stored language is `code`.
    fn heading_after_first_window(code: &'static str) -> String {
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot {
                language: bundled(code),
                ..PreferencesSnapshot::for_tests()
            });
            let id = add_window(&app);
            app.on_first_window(&window_of(&app, id));
            error_heading()
        })
    }

    /// A catalog where the listed printer has the plate `plate` and the
    /// manufacturer `name`, as a saved profile leaves it.
    fn saved_catalog(name: &str, plate: [f64; 3]) -> Rc<ProfileCatalog> {
        Rc::new(ProfileCatalog::from_entries(
            vec![printer_entry(listed_printer(), name, plate)],
            Vec::new(),
        ))
    }

    /// Loads 2 cubes into `controller` and deletes 1, so the window has a
    /// scene and an undo step.
    fn load_edited_scene(controller: &ViewportController) {
        controller.install_graph_for_test(meshes_as_roots([unit_cube_mesh(), unit_cube_mesh()]));
        let leaf = controller
            .document()
            .with_scene(|scene| scene.leaf_id_at_index(0))
            .flatten()
            .expect("the cube is a leaf");
        controller
            .document()
            .set_selection(Selection::One(LeafId(leaf)));
        assert!(
            controller
                .document()
                .delete_selected_leaf()
                .expect("the delete applies")
        );
    }

    /// What window `id` shows of the default plate and its scene.
    #[derive(Debug, PartialEq)]
    struct PlateView {
        build_volume: BuildVolume,
        printer_name: Option<String>,
        warning_mask: u32,
        objects: usize,
        can_undo: bool,
    }

    fn plate_view(app: &AppState, id: u64) -> PlateView {
        let controller = controller_of(app, id);
        PlateView {
            build_volume: controller.build_volume(),
            printer_name: controller.plate_printer_name_for_test(),
            warning_mask: controller.envelope_warning_mask_for_test(),
            objects: controller.reachable_leaf_count_for_test(),
            can_undo: controller.document().can_undo(),
        }
    }

    #[test]
    fn saving_the_default_printer_profile_redraws_the_plate_in_every_window() {
        let (before, after) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot {
                default_printer: Some(listed_printer()),
                ..PreferencesSnapshot::for_tests()
            });
            let ids = [add_window(&app), add_window(&app)];
            for id in ids {
                load_edited_scene(&controller_of(&app, id));
            }
            let before = ids.map(|id| plate_view(&app, id));
            // The profile is saved with a plate smaller than the 1 mm cube,
            // and the library rebuild says so on the bus.
            *app.catalog.borrow_mut() = saved_catalog("Beta", [0.5, 0.5, 0.5]);
            app.prefs.update(|_| PreferencesChange::Profiles);
            (before, ids.map(|id| plate_view(&app, id)))
        });
        for (before, after) in before.iter().zip(&after) {
            assert_eq!(before.build_volume, BuildVolume::new(120.0, 68.0, 150.0));
            assert_eq!(before.printer_name.as_deref(), Some("Alpha"));
            assert_eq!(after.build_volume, BuildVolume::new(0.5, 0.5, 0.5));
            assert_eq!(after.printer_name.as_deref(), Some("Beta"));
            // The cube now crosses the side walls too.
            assert_ne!(after.warning_mask, before.warning_mask);
            assert_eq!(
                after.warning_mask & before.warning_mask,
                before.warning_mask
            );
            // The scene and its undo step stay.
            assert_eq!((after.objects, after.can_undo), (1, true));
            assert_eq!((before.objects, before.can_undo), (1, true));
        }
    }

    #[test]
    fn saving_another_printer_profile_keeps_the_plate() {
        let (before, after) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot {
                default_printer: Some(listed_printer()),
                ..PreferencesSnapshot::for_tests()
            });
            let id = add_window(&app);
            load_edited_scene(&controller_of(&app, id));
            let before = plate_view(&app, id);
            let mut entries = app.catalog.borrow().printers().to_vec();
            entries.push(printer_entry(
                PrinterId::new("another-printer").expect("valid printer id"),
                "Gamma",
                [10.0, 10.0, 10.0],
            ));
            *app.catalog.borrow_mut() = Rc::new(ProfileCatalog::from_entries(entries, Vec::new()));
            app.prefs.update(|_| PreferencesChange::Profiles);
            (before, plate_view(&app, id))
        });
        assert_eq!(after, before);
    }

    /// Leaves under `root` the autosave of a run that ended without closing
    /// its scene, as a crash does.
    fn crashed_run(root: &std::path::Path) {
        use crate::autosave_store::{MANIFEST_FORMAT, Manifest, unix_seconds};

        let crashed = AutosaveStore::new(root.to_path_buf());
        let slot = crashed.next_slot(1).expect("a slot");
        std::fs::write(slot.path(), b"snapshot").expect("the snapshot is written");
        slot.publish(&Manifest {
            format: MANIFEST_FORMAT,
            snapshot: slot.name().to_owned(),
            source: PathBuf::from("C:/models/hueco.bread"),
            project: true,
            saved_at: unix_seconds(std::time::SystemTime::now()),
        })
        .expect("the manifest is written");
    }

    #[test]
    fn the_start_dialog_waits_for_the_recovery_answer() {
        let (before, asking, after) = on_fresh_slint_thread(|| {
            let root = tempfile::tempdir().expect("a temporary folder");
            crashed_run(root.path());
            let mut app = test_app(PreferencesSnapshot::for_tests());
            Rc::get_mut(&mut app).expect("the only handle").autosave =
                Some(Rc::new(AutosaveStore::new(root.path().to_path_buf())));
            let id = add_window(&app);
            let heard = Rc::new(RefCell::new(Vec::new()));
            let sink = heard.clone();
            app.offer_recovery(Some(id), move |recovery| sink.borrow_mut().push(recovery));
            let before = heard.borrow().clone();
            let asking = window_of(&app, id).get_message_open();
            controller_of(&app, id)
                .dialogs()
                .answer(crate::MessageAnswer::Discard, false);
            let after = heard.borrow().clone();
            (before, asking, after)
        });
        assert!(before.is_empty(), "nothing goes on before the answer");
        assert!(asking, "the recovery question shows first");
        assert_eq!(after, [Recovery::Answered(RecoveryChoice::Discard)]);
    }

    #[test]
    fn with_nothing_to_recover_the_start_dialog_goes_on_at_once() {
        let heard = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let heard = Rc::new(RefCell::new(Vec::new()));
            let sink = heard.clone();
            app.offer_recovery(Some(id), move |recovery| sink.borrow_mut().push(recovery));
            heard.borrow().clone()
        });
        assert_eq!(heard, [Recovery::NothingAsked]);
    }

    #[test]
    fn the_start_dialog_opens_only_over_an_empty_window() {
        let (empty, with_scene) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let empty = add_window(&app);
            app.show_start_dialog(empty);
            let loaded = add_window(&app);
            load_cube(&controller_of(&app, loaded));
            app.show_start_dialog(loaded);
            (
                window_of(&app, empty).get_start_open(),
                window_of(&app, loaded).get_start_open(),
            )
        });
        assert!(empty, "an empty window shows the dialog");
        assert!(!with_scene, "a file that got there first wins");
    }

    /// Adds a window to `app` whose start dialog comes back when the person
    /// empties its scene, as `spawn_main_window` wires it (#397).
    fn add_window_with_start_again(app: &Rc<AppState>) -> u64 {
        let id = add_window(app);
        app.wire_start_dialog_again(&controller_of(app, id), id);
        id
    }

    /// Runs the window's change handlers, as the event loop does before a
    /// frame.
    fn settle() {
        slint::platform::update_timers_and_animations();
    }

    /// Loads 2 cubes into window `id` and selects the 1st.
    fn load_two_selected_cubes(app: &AppState, id: u64) {
        let controller = controller_of(app, id);
        controller.install_graph_for_test(meshes_as_roots([unit_cube_mesh(), unit_cube_mesh()]));
        let leaf = controller
            .document()
            .with_scene(|scene| scene.leaf_id_at_index(0))
            .flatten()
            .expect("the 1st cube is a leaf");
        controller
            .document()
            .set_selection(Selection::One(LeafId(leaf)));
        controller.set_section(WorkspaceSection::Transform);
    }

    #[test]
    fn deleting_the_last_object_brings_the_start_dialog_back_and_undo_hides_it() {
        let (one_left, emptied, undone, objects_back) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window_with_start_again(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_two_selected_cubes(&app, id);
            settle();
            controller.on_delete_requested();
            settle();
            let one_left = window.get_start_open();
            load_selected_cube(&app, id);
            settle();
            controller.on_delete_requested();
            settle();
            let emptied = window.get_start_open();
            controller.on_undo_requested();
            settle();
            (
                one_left,
                emptied,
                window.get_start_open(),
                controller.holds_objects(),
            )
        });
        assert!(!one_left, "an object still on the plate keeps it away");
        assert!(emptied, "the last object deleted brings it back");
        assert!(!undone, "the undo hides it");
        assert!(objects_back, "the undo brings the object back");
    }

    /// Preferences is a card over the window that asked (#670): opening it
    /// over another window closes the first, and it goes with the last
    /// window (#617).
    #[test]
    fn preferences_opens_over_one_window_at_a_time() {
        let (first, moved, gone) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let a = add_window(&app);
            let b = add_window(&app);
            let (wa, wb) = (window_of(&app, a), window_of(&app, b));
            let open = |w: &MainWindow| w.global::<crate::Prefs>().get_open();
            app.show_preferences(&wa, Weak::new());
            let first = (open(&wa), open(&wb));
            app.show_preferences(&wb, Weak::new());
            let moved = (open(&wa), open(&wb));
            drop(app.remove_window(a));
            drop(app.remove_window(b));
            (first, moved, app.preferences_window.borrow().is_none())
        });
        assert_eq!(first, (true, false));
        assert_eq!(moved, (false, true));
        assert!(gone, "the card went with the last window");
    }

    /// File > Clear Scene leaves the window empty, with no start dialog;
    /// File > Close brings the start dialog back.
    #[test]
    fn clear_scene_empties_the_window_and_close_offers_the_start_dialog() {
        let (cleared, start_after_clear, closed, start_after_close) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window_with_start_again(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_selected_cube(&app, id);
            settle();
            app.request_scene_clear(id);
            settle();
            let cleared = !controller.document().is_loaded();
            let start_after_clear = window.get_start_open();
            load_selected_cube(&app, id);
            settle();
            app.request_scene_close(id, false);
            settle();
            (
                cleared,
                start_after_clear,
                !controller.document().is_loaded(),
                window.get_start_open(),
            )
        });
        assert!(cleared, "Clear Scene takes the scene away");
        assert!(!start_after_clear, "and leaves the window empty");
        assert!(closed, "Close takes the scene away");
        assert!(start_after_close, "and offers the start dialog");
    }

    #[test]
    fn undo_with_the_keyboard_reaches_the_scene_under_the_start_dialog() {
        let (emptied, undone, objects_back) = on_fresh_slint_thread(|| {
            use slint::platform::{Key, WindowEvent};
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window_with_start_again(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            {
                let controller = controller.clone();
                window.on_undo_requested(move || controller.on_undo_requested());
            }
            window.show().expect("the headless platform shows it");
            load_selected_cube(&app, id);
            // A frame goes by between the load and the delete.
            settle();
            controller.on_delete_requested();
            settle();
            let emptied = window.get_start_open();
            for event in [
                WindowEvent::KeyPressed {
                    text: Key::Control.into(),
                },
                WindowEvent::KeyPressed { text: "z".into() },
                WindowEvent::KeyReleased { text: "z".into() },
                WindowEvent::KeyReleased {
                    text: Key::Control.into(),
                },
            ] {
                window.window().dispatch_event(event);
            }
            settle();
            (emptied, window.get_start_open(), controller.holds_objects())
        });
        assert!(emptied, "the last object deleted brings it back");
        assert!(objects_back, "Ctrl+Z over the dialog undoes the delete");
        assert!(!undone, "and hides the dialog");
    }

    #[test]
    fn closing_the_scene_brings_the_start_dialog_back() {
        let (clean, asking, dirty) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window_with_start_again(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            settle();
            app.request_scene_close(id, false);
            settle();
            let clean = window.get_start_open();
            window.set_start_open(false);
            // A dirty scene asks first; the dialog waits for the answer.
            load_two_selected_cubes(&app, id);
            settle();
            controller.on_delete_requested();
            app.request_scene_close(id, false);
            settle();
            let asking = window.get_start_open();
            controller
                .dialogs()
                .answer(crate::MessageAnswer::Discard, false);
            settle();
            (clean, asking, window.get_start_open())
        });
        assert!(clean, "a closed scene brings it back");
        assert!(!asking, "never over the question to keep the changes");
        assert!(dirty, "once the changes are discarded, it shows");
    }

    #[test]
    fn the_start_dialog_turned_off_stays_away_when_the_scene_empties() {
        let (deleted, closed) = on_fresh_slint_thread(|| {
            let mut snap = PreferencesSnapshot::for_tests();
            snap.show_start_dialog = false;
            let app = test_app(snap);
            let id = add_window_with_start_again(&app);
            let window = window_of(&app, id);
            load_selected_cube(&app, id);
            settle();
            controller_of(&app, id).on_delete_requested();
            settle();
            let deleted = window.get_start_open();
            app.request_scene_close(id, false);
            settle();
            (deleted, window.get_start_open())
        });
        assert!(!deleted, "Don't show at startup holds for a delete");
        assert!(!closed, "and for a closed scene");
    }

    /// Turns 1 kind of job (or a message) on or off in a window.
    type SetBusy = fn(&MainWindow, bool);

    #[test]
    fn the_start_dialog_never_covers_a_job_or_a_message() {
        let shown = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window_with_start_again(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            let mut shown = Vec::new();
            let busy: [(&str, SetBusy); 6] = [
                ("nothing", |_, _| {}),
                ("slice", |w, on| w.set_slicing_in_progress(on)),
                ("hollow", |w, on| w.set_hollow_running(on)),
                ("supports", |w, on| w.set_support_gen_in_progress(on)),
                ("repair", |w, on| w.set_repairing_in_progress(on)),
                ("message", |w, on| w.set_message_open(on)),
            ];
            for (what, set) in busy {
                set(&window, true);
                load_selected_cube(&app, id);
                settle();
                controller.on_delete_requested();
                settle();
                shown.push((what, window.get_start_open()));
                set(&window, false);
                window.set_start_open(false);
            }
            shown
        });
        assert_eq!(shown[0], ("nothing", true), "with nothing running it shows");
        for (what, open) in &shown[1..] {
            assert!(!open, "the dialog covered a running {what}");
        }
    }

    #[test]
    fn the_saver_carries_the_recent_files_and_the_start_dialog() {
        let mut settings = AppSettings::default();
        let mut snap = PreferencesSnapshot::for_tests();
        snap.show_start_dialog = false;
        snap.recent_files = vec![crate::recent_files::RecentFile {
            path: PathBuf::from("/models/hueco.bread"),
            opened: 7,
        }];
        apply_snapshot_to_settings(&mut settings, &snap);
        assert!(!settings.show_start_dialog());
        assert_eq!(settings.recent_files(), snap.recent_files);
    }

    #[test]
    fn the_first_window_puts_the_stored_language_in_force() {
        let spanish = heading_after_first_window("es");
        let german = heading_after_first_window("de");
        assert_ne!(spanish, "An error occurred");
        assert_ne!(german, "An error occurred");
        assert_ne!(spanish, german);
    }

    #[test]
    fn a_language_change_after_the_first_window_is_put_in_force() {
        let (stored, changed) = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot {
                language: bundled("es"),
                ..PreferencesSnapshot::for_tests()
            });
            let id = add_window(&app);
            app.on_first_window(&window_of(&app, id));
            let stored = error_heading();
            app.prefs.update(|snap| {
                snap.language = bundled("de");
                PreferencesChange::Language
            });
            (stored, error_heading())
        });
        assert_ne!(changed, stored);
        assert_eq!(changed, heading_after_first_window("de"));
    }

    /// The paths of a launch's command line, as `launch_files` takes them.
    fn command_line(paths: &[&std::path::Path]) -> Vec<PathBuf> {
        crate::launch_files::paths_of(paths.iter().map(|p| p.as_os_str().to_owned()))
    }

    /// #418: the files a later launch hands over join the scene of the
    /// running window as one import: one undo step takes them all away. A
    /// file that is missing is reported once, and the others are added.
    #[test]
    fn files_handed_over_join_the_scene_as_one_undo_step() {
        let (joined, heading, undone) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let a = crate::tests_model_import::write_box(
                dir.path(),
                "Pirate Male ñandú.stl",
                [10.0, 10.0, 10.0],
            );
            let b = crate::tests_model_import::write_box(
                dir.path(),
                "Pirate Female 海賊.stl",
                [8.0, 12.0, 6.0],
            );
            let missing = dir.path().join("Pirate Child.stl");
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            app.receive_handoff(command_line(&[&a, &missing, &b]));
            crate::tests_model_import::finish_loads(&controller);
            let joined = leaf_count(&controller);
            let window = window_of(&app, id);
            let heading = window
                .get_message_open()
                .then(|| window.get_message().heading.to_string());
            controller.on_undo_requested();
            (joined, heading, leaf_count(&controller))
        });
        assert_eq!(joined, 3, "the cube and both models that exist");
        assert_eq!(heading.as_deref(), Some("Failed to open 3D model"));
        assert_eq!(undone, 1, "one Undo takes the whole handover away");
    }

    /// #418: handed-over files go to the window focused last.
    #[test]
    fn files_handed_over_go_to_the_window_focused_last() {
        let (first, second) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let a = crate::tests_model_import::write_box(dir.path(), "a.stl", [10.0, 10.0, 10.0]);
            let app = test_app(PreferencesSnapshot::for_tests());
            let first = add_window(&app);
            let second = add_window(&app);
            for id in [first, second] {
                load_cube(&controller_of(&app, id));
            }
            app.note_focus(first);
            app.receive_handoff(vec![a]);
            for id in [first, second] {
                crate::tests_model_import::finish_loads(&controller_of(&app, id));
            }
            (
                leaf_count(&controller_of(&app, first)),
                leaf_count(&controller_of(&app, second)),
            )
        });
        assert_eq!((first, second), (2, 1));
    }

    /// #418: files handed over while the window imports others wait for that
    /// import to end, then join as a step of their own; nothing is dropped.
    #[test]
    fn files_handed_over_to_a_busy_window_wait_their_turn() {
        let (waited, joined, undone) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let a = crate::tests_model_import::write_box(dir.path(), "a.stl", [10.0, 10.0, 10.0]);
            let b = crate::tests_model_import::write_box(dir.path(), "b.stl", [8.0, 12.0, 6.0]);
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            app.receive_handoff(vec![a]);
            app.receive_handoff(vec![b]);
            let waited = app.handoffs.borrow().len();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !app.handoffs.borrow().is_empty() || controller.loader().is_busy() {
                assert!(std::time::Instant::now() < deadline, "the handovers end");
                crate::tests_model_import::finish_loads(&controller);
                thread::sleep(std::time::Duration::from_millis(20));
                crate::test_support::slint_thread::render_frames();
            }
            let joined = leaf_count(&controller);
            controller.on_undo_requested();
            (waited, joined, leaf_count(&controller))
        });
        assert_eq!(waited, 1, "the 2nd handover waits for the 1st import");
        assert_eq!(joined, 3);
        assert_eq!(undone, 2, "each handover is its own undo step");
    }

    /// The models and the support meshes of `controller`'s scene.
    fn models_and_supports(controller: &ViewportController) -> (usize, usize) {
        controller
            .document()
            .with_scene(|spatial| {
                let graph = spatial.graph();
                let supports = (0..)
                    .map_while(|i| spatial.leaf_id_at_index(i))
                    .filter(|&id| {
                        graph
                            .leaf_mesh_arc(id)
                            .is_some_and(|m| sc_geom::supports::is_any_support_mesh(m))
                    })
                    .count();
                (crate::raft_clash::model_bottoms(spatial).len(), supports)
            })
            .unwrap_or((0, 0))
    }

    /// Runs the event loop until `done` holds, 60 s at most.
    fn pump_until(mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "it ends within 60 s");
            thread::sleep(std::time::Duration::from_millis(20));
            crate::test_support::slint_thread::render_frames();
        }
    }

    /// `--add`: projects handed over join the scene with their supports, a
    /// file named twice twice, clear of each other and of what stood there,
    /// as one undo step.
    #[test]
    fn projects_handed_over_with_add_join_the_scene_with_their_supports() {
        let (before, joined, undone) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let mini = dir.path().join("mini.bread");
            crate::tests_mesh_loader::write_bread_with_supports(&mini, [20.0, 20.0, 8.0]);
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            let before = models_and_supports(&controller);
            let add = std::path::Path::new(crate::launch_files::ADD_OPTION);
            app.receive_handoff(command_line(&[add, &mini, &mini]));
            pump_until(|| models_and_supports(&controller) != before);
            let joined = models_and_supports(&controller);
            let selected = controller.document().selection_node_ids();
            let (closest, gap) = closest_and_gap(&controller, &selected);
            assert!(closest >= gap - 1e-3, "{closest} < {gap}");
            assert!(controller.document().is_dirty());
            controller.on_undo_requested();
            (before, joined, models_and_supports(&controller))
        });
        assert_eq!(before, (1, 0));
        assert_eq!(joined, (3, 2), "2 copies, each with its supports");
        assert_eq!(undone, before, "one undo step takes them away");
    }

    /// `--add` on a window without a scene opens one, which is no project:
    /// Save never writes over the file added.
    #[test]
    fn projects_added_to_an_empty_window_open_a_scene_that_is_no_project() {
        let (joined, project) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let mini = dir.path().join("mini.bread");
            crate::tests_mesh_loader::write_bread_with_supports(&mini, [20.0, 20.0, 8.0]);
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            crate::project_add::add_files(controller.clone(), vec![mini.clone(), mini]);
            pump_until(|| models_and_supports(&controller).0 > 0);
            (
                models_and_supports(&controller),
                controller.document().is_project(),
            )
        });
        assert_eq!(joined, (2, 2));
        assert!(!project);
    }

    /// A project dropped on a window that shows another joins it with its
    /// supports, without a question, as one undo step; Save then asks where
    /// instead of writing both over the file that was open. One dropped
    /// while the window still reads another file waits for it.
    #[test]
    fn a_project_dropped_on_another_joins_it_and_save_asks_where() {
        use crate::scene_save::{SaveDispatch, decide_save_dispatch};
        let (first, asked, waited, joined, save, undone) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let mini = dir.path().join("mini.bread");
            crate::tests_mesh_loader::write_bread_with_supports(&mini, [20.0, 20.0, 8.0]);
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            load_cube(&controller);
            let document = controller.document();
            document.restore_identity(
                dir.path().join("open.bread"),
                crate::scene_document::DocumentOrigin::Project,
            );
            assert!(crate::scene_save::saves_in_place(&document));
            let first = models_and_supports(&controller);
            let reading = controller.loader().begin_load().expect("nothing loads");
            app.on_file_drag(&window, id, FileDrag::Dropped(mini));
            app.open_dropped(id);
            let waited = app.dropped.borrow().get(&id).map_or(0, Vec::len);
            drop(reading);
            pump_until(|| models_and_supports(&controller) != first);
            let asked = window.get_message_open();
            let joined = models_and_supports(&controller);
            let save = decide_save_dispatch(&document);
            controller.on_undo_requested();
            (
                first,
                asked,
                waited,
                joined,
                save,
                models_and_supports(&controller),
            )
        });
        assert_eq!(first, (1, 0));
        assert_eq!(waited, 1, "it waits for the file being read");
        assert!(!asked, "nothing asks to replace the scene");
        assert_eq!(joined, (2, 1), "with its supports");
        assert_eq!(save, SaveDispatch::NeedsSaveAs);
        assert_eq!(undone, first, "one undo step takes it away");
    }

    /// Projects dropped together on an empty window share one scene.
    #[test]
    fn projects_dropped_together_share_a_scene() {
        let joined = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            for name in ["a.bread", "b.bread"] {
                let mini = dir.path().join(name);
                crate::tests_mesh_loader::write_bread_with_supports(&mini, [20.0, 20.0, 8.0]);
                app.on_file_drag(&window, id, FileDrag::Dropped(mini));
            }
            app.open_dropped(id);
            pump_until(|| models_and_supports(&controller).0 > 0);
            models_and_supports(&controller)
        });
        assert_eq!(joined, (2, 2));
    }

    /// The smallest distance from above between any two of `leaves` of
    /// `controller`'s scene, and the arrange gap they must keep.
    fn closest_and_gap(controller: &ViewportController, leaves: &[sc_scene::NodeId]) -> (f32, f32) {
        use crate::tests_model_import::{footprint, gap_between};
        let document = controller.document();
        let boxes: Vec<[f32; 4]> = leaves.iter().map(|&l| footprint(&document, l)).collect();
        let mut closest = f32::MAX;
        for (i, a) in boxes.iter().enumerate() {
            for b in &boxes[i + 1..] {
                closest = closest.min(gap_between(*a, *b));
            }
        }
        (
            closest,
            crate::arrange_run::ArrangeOptions::default().gap_mm,
        )
    }

    /// #420: `breadslicer a.stl b.stl c.stl` into a new window lists the
    /// three models by file name and leaves them apart with the arrange
    /// gap, as the scene's opening: nothing to undo, nothing unsaved.
    #[test]
    fn models_launched_into_a_new_window_are_named_and_spread() {
        let Some((device, queue)) = crate::test_support::gpu_devices::shared_test_device() else {
            eprintln!("skipping: no wgpu adapter available in this environment");
            return;
        };
        let (names, (closest, gap), undo, dirty) = on_fresh_slint_thread(move || {
            let dir = tempfile::tempdir().expect("tempdir");
            let box_of = |name: &str| {
                crate::tests_model_import::write_box(dir.path(), name, [20.0, 15.0, 10.0])
            };
            let paths = [
                box_of("Aarakocra Archer.stl"),
                box_of("b.stl"),
                box_of("c.stl"),
            ];
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            controller
                .loader()
                .set_gpu(device, crate::mesh_render::DeviceToken::next(), queue);
            app.open_paths_in_window(id, command_line(&paths.each_ref().map(|p| p.as_path())));
            crate::tests_model_import::finish_loads(&controller);
            let document = controller.document();
            let names: Vec<String> = crate::tests_model_import::rows(&document)
                .into_iter()
                .map(|r| r.0)
                .collect();
            let leaves = crate::tests_model_import::leaves(&document);
            (
                names,
                closest_and_gap(&controller, &leaves),
                document.can_undo(),
                document.is_dirty(),
            )
        });
        assert_eq!(names, ["Aarakocra Archer", "b", "c"]);
        assert!(
            closest >= gap,
            "{closest} mm apart, less than the {gap} mm gap"
        );
        assert!(!undo, "the opening is not an undo step");
        assert!(!dirty);
    }

    /// #420: files handed to the open window are named after their files and
    /// spread with the arrange gap, clear of what stood on the plate, which
    /// keeps its exact place; one Undo restores the scene as it was.
    #[test]
    fn models_handed_over_are_spread_without_moving_the_plate() {
        let (names, (closest, gap), kept, restored) = on_fresh_slint_thread(|| {
            let dir = tempfile::tempdir().expect("tempdir");
            let box_of = |name: &str| {
                crate::tests_model_import::write_box(dir.path(), name, [20.0, 15.0, 10.0])
            };
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            let document = controller.document();
            load_cube(&controller);
            app.receive_handoff(command_line(&[&box_of("first.stl")]));
            crate::tests_model_import::finish_loads(&controller);
            let before = crate::tests_model_import::rows(&document);
            assert_eq!(before.len(), 2);

            let later = [box_of("x.stl"), box_of("y.stl"), box_of("z.stl")];
            app.receive_handoff(command_line(&later.each_ref().map(|p| p.as_path())));
            crate::tests_model_import::finish_loads(&controller);

            let after = crate::tests_model_import::rows(&document);
            let names: Vec<String> = after.iter().map(|r| r.0.clone()).collect();
            let leaves = crate::tests_model_import::leaves(&document);
            let spread = closest_and_gap(&controller, &leaves);
            let kept = after[..2] == before[..];
            controller.on_undo_requested();
            let restored = crate::tests_model_import::rows(&document) == before;
            (names, spread, kept, restored)
        });
        assert_eq!(names[1..], ["first", "x", "y", "z"]);
        assert!(
            closest >= gap,
            "{closest} mm apart, less than the {gap} mm gap"
        );
        assert!(kept, "what stood on the plate keeps its exact place");
        assert!(restored, "one Undo restores the scene");
    }

    /// A window with every viewport callback wired, showing supported cubes
    /// that are selected: what G and R from an aligned view are tried on
    /// (#424).
    struct SupportedCubes {
        _app: Rc<AppState>,
        window: MainWindow,
        controller: Rc<ViewportController>,
        run: Rc<SupportRun>,
        leaves: Vec<sc_scene::NodeId>,
    }

    /// Where the tests hold the cursor: well inside the viewport.
    const VIEW_MIDDLE: (f32, f32) = (640.0, 400.0);

    /// One of the 6 aligned views, and the ways to reach it.
    #[derive(Clone, Copy, Debug)]
    struct AlignedView {
        name: &'static str,
        /// The digit, and whether it goes with Ctrl; none for Back and Left,
        /// on the view wheel only since Ctrl+1 and Ctrl+3 open tabs (#583).
        shortcut: Option<(&'static str, bool)>,
        /// Its place on the view wheel, from the wheel's middle.
        wheel: (f32, f32),
        /// The world axis it looks along.
        depth: usize,
    }

    const ALIGNED_VIEWS: [AlignedView; 6] = [
        AlignedView {
            name: "Top",
            shortcut: Some(("7", false)),
            wheel: (0.0, -112.0),
            depth: 2,
        },
        AlignedView {
            name: "Bottom",
            shortcut: Some(("7", true)),
            wheel: (0.0, 112.0),
            depth: 2,
        },
        AlignedView {
            name: "Front",
            shortcut: Some(("1", false)),
            wheel: (-100.0, -77.0),
            depth: 1,
        },
        AlignedView {
            name: "Back",
            shortcut: None,
            wheel: (100.0, -77.0),
            depth: 1,
        },
        AlignedView {
            name: "Right",
            shortcut: Some(("3", false)),
            wheel: (120.0, 0.0),
            depth: 0,
        },
        AlignedView {
            name: "Left",
            shortcut: None,
            wheel: (-120.0, 0.0),
            depth: 0,
        },
    ];

    /// How a test reaches a view.
    #[derive(Clone, Copy, Debug)]
    enum ViewEntry {
        Shortcut,
        /// Holding the view key and swiping.
        WheelSwipe,
        /// Tapping the view key and clicking.
        WheelClick,
    }

    const VIEW_ENTRIES: [ViewEntry; 3] = [
        ViewEntry::Shortcut,
        ViewEntry::WheelSwipe,
        ViewEntry::WheelClick,
    ];

    /// The ways to reach `view`: by its shortcut only when it has one.
    fn entries_of(view: AlignedView) -> impl Iterator<Item = ViewEntry> {
        VIEW_ENTRIES
            .into_iter()
            .filter(move |entry| view.shortcut.is_some() || !matches!(entry, ViewEntry::Shortcut))
    }

    impl SupportedCubes {
        fn new(cubes: &[[f64; 3]], orthographic: bool) -> Self {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            crate::wiring::wire_viewport_input(&window, controller.clone(), app.prefs.clone());
            window
                .window()
                .set_size(slint::LogicalSize::new(1280.0, 800.0));
            window.show().expect("the headless platform shows it");
            crate::test_support::slint_thread::render_frames();

            let mut graph = sc_scene::Scene::new();
            let mut leaves = Vec::new();
            for &at in cubes {
                let leaf = graph
                    .add_leaf(
                        None,
                        Transform3D::Affine(
                            sc_mesh_core::transform::AffineTransform3D::from_translation(at),
                        ),
                        sc_scene::LeafPayload::Mesh(Arc::new(unit_cube_mesh())),
                    )
                    .expect("an inline-mesh leaf");
                graph.add_root(leaf).expect("a fresh root");
                leaves.push(leaf);
            }
            let document = controller.document();
            document.install_graph(graph.clone(), PathBuf::from("cubes.stl"));
            let run = app.main_windows.borrow()[&id]._drivers._support_run.clone();
            run.make_supports_for_test(&graph);
            controller.set_section(WorkspaceSection::Transform);
            controller.set_viewport_for_test(800.0, 600.0);
            controller.frame_camera_for_test();
            let shown = Self {
                _app: app,
                window,
                controller,
                run,
                leaves,
            };
            // The report of the supports stands over the viewport.
            let enter: slint::SharedString = slint::platform::Key::Return.into();
            shown.key(&enter);
            assert!(!shown.window.get_message_open(), "the report closed");
            // A click gives the viewport the keyboard. It may also change the
            // selection, so that comes after it.
            shown.click(VIEW_MIDDLE);
            shown.select_all();
            if orthographic {
                shown.key("5");
                assert!(shown.window.get_orthographic_view());
            }
            shown
        }

        fn select_all(&self) {
            self.controller
                .document()
                .set_selection(Selection::of(self.leaves.iter().map(|&l| LeafId(l))));
        }

        fn event(&self, event: WindowEvent) {
            self.window.window().dispatch_event(event);
            crate::test_support::slint_thread::render_frames();
        }

        fn cursor_to(&self, (x, y): (f32, f32)) {
            self.event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, y),
            });
        }

        fn click(&self, at: (f32, f32)) {
            self.cursor_to(at);
            let position = slint::LogicalPosition::new(at.0, at.1);
            let button = slint::platform::PointerEventButton::Left;
            self.event(WindowEvent::PointerPressed { position, button });
            self.event(WindowEvent::PointerReleased { position, button });
        }

        fn key_down(&self, text: &str) {
            self.event(WindowEvent::KeyPressed { text: text.into() });
        }

        fn key_up(&self, text: &str) {
            self.event(WindowEvent::KeyReleased { text: text.into() });
        }

        fn key(&self, text: &str) {
            self.key_down(text);
            self.key_up(text);
        }

        /// Goes to `view` the way `entry` says, starting from a free view so
        /// that the entry is what puts the camera there.
        fn enter(&self, view: AlignedView, entry: ViewEntry) {
            let mut camera = self.controller.camera_for_test().expect("a camera");
            camera.yaw = -0.7;
            camera.pitch = 0.6;
            self.controller.set_camera_for_test(camera);
            self.cursor_to(VIEW_MIDDLE);
            let aim = (VIEW_MIDDLE.0 + view.wheel.0, VIEW_MIDDLE.1 + view.wheel.1);
            match entry {
                ViewEntry::Shortcut => {
                    let ctrl: slint::SharedString = slint::platform::Key::Control.into();
                    let (digit, with_ctrl) = view.shortcut.expect("a view with a shortcut");
                    if with_ctrl {
                        self.key_down(&ctrl);
                    }
                    self.key(digit);
                    if with_ctrl {
                        self.key_up(&ctrl);
                    }
                }
                ViewEntry::WheelSwipe => {
                    self.key_down("º");
                    self.cursor_to(aim);
                    self.key_up("º");
                }
                ViewEntry::WheelClick => {
                    self.key("º");
                    self.click(aim);
                }
            }
            let camera = self.controller.camera_for_test().expect("a camera");
            assert!(
                camera.pitch.abs() < 1e-6 || camera.pitch.abs() > 1.5,
                "{view:?} by {entry:?}: the camera went there"
            );
            self.select_all();
        }

        /// The world transform of every cube.
        fn worlds(&self) -> Vec<Transform3D> {
            let document = self.controller.document();
            self.leaves
                .iter()
                .map(|&leaf| {
                    document
                        .with_scene(|s| s.leaf(leaf).map(|q| q.world_transform()))
                        .flatten()
                        .expect("the cube")
                })
                .collect()
        }

        /// The world position of every cube.
        fn places(&self) -> Vec<[f64; 3]> {
            self.worlds()
                .into_iter()
                .map(|world| match world {
                    Transform3D::Affine(a) => *a.translation(),
                    Transform3D::Identity => [0.0; 3],
                })
                .collect()
        }

        /// The rotation values of every cube, as the inspector shows them.
        fn rotations(&self) -> Vec<[f64; 3]> {
            self.worlds()
                .into_iter()
                .map(|w| crate::viewport::numeric_transform::cheap_readout(w).rotation_deg)
                .collect()
        }

        /// The key of a gesture, the cursor `drag` pixels away, Enter.
        fn gesture(&self, key: &str, drag: (f32, f32)) {
            self.cursor_to(VIEW_MIDDLE);
            self.key(key);
            assert!(self.window.get_modal_transform_active(), "{key} took");
            self.cursor_to((VIEW_MIDDLE.0 + drag.0, VIEW_MIDDLE.1 + drag.1));
            let enter: slint::SharedString = slint::platform::Key::Return.into();
            self.key(&enter);
            assert!(!self.window.get_modal_transform_active(), "Enter confirmed");
        }

        fn undo(&self) {
            assert!(self.controller.document().undo().expect("undo"));
            self.select_all();
        }

        /// Asserts that every set stayed through a move of `moved` in the
        /// plate plane: the same tips, gone as far, at the same height.
        fn assert_sets_followed(&self, tips: &[Vec<(String, [f64; 3])>], moved: [f64; 3]) {
            assert!(
                self.controller.document().supports_wanted().is_none(),
                "nothing to make again"
            );
            let now = self.run.tips_for_test();
            assert_eq!(now.len(), tips.len(), "the same sets");
            for (set, old) in now.iter().zip(tips) {
                assert_eq!(set.len(), old.len(), "the same tips");
                for ((id, at), (old_id, was)) in set.iter().zip(old) {
                    assert_eq!(id, old_id, "the same tips");
                    assert!((at[0] - was[0] - moved[0]).abs() < 1e-6, "{at:?} {was:?}");
                    assert!((at[1] - was[1] - moved[1]).abs() < 1e-6, "{at:?} {was:?}");
                    assert_eq!(at[2].to_bits(), was[2].to_bits(), "{at:?} {was:?}");
                }
            }
        }

        /// Where `point` is on screen.
        fn on_screen(&self, point: [f64; 3]) -> (f32, f32) {
            let camera = self.controller.camera_for_test().expect("a camera");
            let (w, h) = self.controller.viewport_for_test().expect("a viewport");
            crate::picking::project_world_to_screen(
                &camera,
                crate::mesh_render::default_fov_y(),
                w,
                h,
                glam::Vec3::from_array(point.map(|c| c as f32)),
            )
            .expect("in front of the camera")
        }
    }

    /// The drags tried from each view, in pixels: both ways along each screen
    /// axis, a slant both ways, and a long one like the one reported.
    const DRAGS: [(f32, f32); 7] = [
        (0.0, -150.0),
        (0.0, 150.0),
        (150.0, 0.0),
        (-150.0, 0.0),
        (37.0, -91.0),
        (-37.0, 91.0),
        (5.0, -290.0),
    ];

    /// Asserts that G from the view on show changes nothing along its depth
    /// axis, bit for bit, while the cubes do move. From above or below the
    /// sets must follow as well, and the cube must stay under the cursor.
    fn assert_g_keeps_depth(shown: &SupportedCubes, view: AlignedView, how: &str) {
        let depth = view.depth;
        for drag in DRAGS {
            let tips = shown.run.tips_for_test();
            let before = shown.places();
            let screen_before = shown.on_screen(before[0]);
            shown.gesture("g", drag);
            let after = shown.places();
            for (b, a) in before.iter().zip(&after) {
                assert_eq!(
                    a[depth].to_bits(),
                    b[depth].to_bits(),
                    "{how}, drag {drag:?}: {b:?} went to {a:?}"
                );
                // G without an axis slides on the plate (#620): never in Z.
                assert_eq!(
                    a[2].to_bits(),
                    b[2].to_bits(),
                    "{how}, drag {drag:?}: {b:?} went up or down to {a:?}"
                );
                // Seen from a side, only the way across the screen moves it.
                if depth == 2 || drag.0 != 0.0 {
                    let moved: f64 = (0..3).map(|k| (a[k] - b[k]).powi(2)).sum();
                    assert!(moved > 1e-6, "{how}, drag {drag:?}: it moved");
                }
            }
            if depth == 2 {
                let moved = [0, 1, 2].map(|k| after[0][k] - before[0][k]);
                shown.assert_sets_followed(&tips, moved);
                let screen_after = shown.on_screen(after[0]);
                let went = (
                    screen_after.0 - screen_before.0,
                    screen_after.1 - screen_before.1,
                );
                // A fifth of a pixel: the Top preset stands a thousandth off
                // vertical, so in perspective a long drag ends a hair nearer.
                assert!(
                    (went.0 - drag.0).abs() < 0.2 && (went.1 - drag.1).abs() < 0.2,
                    "{how}: a drag of {drag:?} took the cube {went:?} on screen"
                );
            }
            // A drag up the screen from a side moves nothing, and leaves no
            // step to undo.
            if after != before {
                shown.undo();
            }
            assert_eq!(shown.places(), before, "{how}: one Undo takes it back");
        }
    }

    /// #424: `G` with no axis from each aligned view, reached by the shortcut
    /// and by the view wheel, in both projections: the depth axis stays bit
    /// for bit, and from above or below the supports follow without being
    /// made again (#119, #153). All through the window, from the key presses.
    #[test]
    fn g_from_an_aligned_view_never_touches_the_depth_axis() {
        on_fresh_slint_thread(|| {
            for orthographic in [false, true] {
                for view in ALIGNED_VIEWS {
                    for entry in entries_of(view) {
                        let shown = SupportedCubes::new(&[[20.0, 20.0, 8.3]], orthographic);
                        shown.enter(view, entry);
                        let how = format!("{view:?} by {entry:?}, ortho {orthographic}");
                        assert_g_keeps_depth(&shown, view, &how);
                    }
                }
            }
        });
    }

    /// #424: several objects selected move as one keeps its depth, too.
    #[test]
    fn g_with_several_selected_from_an_aligned_view_keeps_the_depth_axis() {
        on_fresh_slint_thread(|| {
            for view in ALIGNED_VIEWS {
                let shown = SupportedCubes::new(&[[20.0, 20.0, 8.3], [50.0, 20.7, 8.3]], false);
                // Back and Left have no shortcut since #583: the wheel.
                let entry = entries_of(view).next().expect("a way to the view");
                shown.enter(view, entry);
                assert_g_keeps_depth(&shown, view, view.name);
            }
        });
    }

    /// #424, #351: `R` with no axis from each aligned view turns about the
    /// world axis at the camera alone: only that rotation value changes, the
    /// other two stay bit for bit, through a second turn as well.
    #[test]
    fn r_from_an_aligned_view_turns_about_the_axis_at_the_camera_alone() {
        on_fresh_slint_thread(|| {
            for orthographic in [false, true] {
                for view in ALIGNED_VIEWS {
                    for entry in entries_of(view) {
                        let how = format!("{view:?} by {entry:?}, ortho {orthographic}");
                        let shown = SupportedCubes::new(&[[20.0, 20.0, 8.3]], orthographic);
                        shown.enter(view, entry);
                        let start = shown.rotations();
                        for drag in [(60.0, 40.0), (-30.0, 50.0)] {
                            let before = shown.rotations();
                            shown.gesture("r", drag);
                            let after = shown.rotations();
                            assert!(
                                (after[0][view.depth] - before[0][view.depth]).abs() > 0.1,
                                "{how}: it turned: {after:?}"
                            );
                            for k in (0..3).filter(|&k| k != view.depth) {
                                assert_eq!(
                                    after[0][k].to_bits(),
                                    before[0][k].to_bits(),
                                    "{how}, drag {drag:?}: {before:?} went to {after:?}"
                                );
                            }
                        }
                        shown.undo();
                        shown.undo();
                        assert_eq!(shown.rotations(), start, "{how}");
                    }
                }
            }
        });
    }

    /// #424, #620: from a free view G slides on the plate (never in Z) and R
    /// turns about the line of sight.
    #[test]
    fn g_and_r_from_a_free_view_follow_the_camera_plane() {
        on_fresh_slint_thread(|| {
            let shown = SupportedCubes::new(&[[20.0, 20.0, 8.3]], false);
            let mut camera = shown.controller.camera_for_test().expect("a camera");
            camera.yaw = -0.7;
            camera.pitch = 0.6;
            shown.controller.set_camera_for_test(camera);
            let before = shown.places();
            shown.gesture("g", (0.0, -150.0));
            let after = shown.places();
            for k in 0..2 {
                assert!((after[0][k] - before[0][k]).abs() > 0.01, "{after:?}");
            }
            assert_eq!(after[0][2].to_bits(), before[0][2].to_bits(), "{after:?}");
            shown.undo();
            shown.gesture("r", (60.0, 40.0));
            let turned = shown.rotations();
            assert!(turned[0].iter().all(|v| v.abs() > 0.01), "{turned:?}");
        });
    }

    /// Arrange all in the whole window (every driver installed), on a real
    /// project: how long each press takes, as the card tells it, and how
    /// long the window is held (#560).
    #[test]
    fn the_supports_tab_is_pictured_when_asked() {
        // With `BREADSLICER_UI_SHOTS` naming a folder, the Supports tab of a
        // whole window (#564), its drivers in, as a person sees it.
        let Some(dir) = std::env::var_os("BREADSLICER_UI_SHOTS").map(PathBuf::from) else {
            return;
        };
        std::fs::create_dir_all(&dir).expect("the folder is made");
        for language in ["en", "es"] {
            let dir = dir.clone();
            on_fresh_slint_thread(move || {
                let app = test_app(PreferencesSnapshot::for_tests());
                let id = add_window(&app);
                let window = window_of(&app, id);
                slint::select_bundled_translation(language).expect("bundled language");
                window.show().expect("the window shows");
                window
                    .window()
                    .set_size(slint::LogicalSize::new(1600.0, 1000.0));
                window.set_has_scene(true);
                window.set_workspace_section(WorkspaceSection::Supports);
                window.invoke_support_preset_picked(0);
                let shot = |name: &str| {
                    crate::test_support::slint_thread::render_frames();
                    let picture = window.window().take_snapshot().expect("a snapshot");
                    image::RgbaImage::from_raw(
                        picture.width(),
                        picture.height(),
                        picture.as_bytes().to_vec(),
                    )
                    .expect("RGBA")
                    .save(dir.join(format!("{language}-shape-{name}.png")))
                    .expect("written");
                };
                shot("preset");
                window.invoke_support_shape_pointed(3);
                window.invoke_support_shape_value(1, 1.4);
                shot("custom-foot");
                window.invoke_support_preset_picked(2);
                window.invoke_support_shape_size_picked(4);
                shot("statues-xl");
                window.invoke_support_preset_picked(0);
                window.set_support_page(1);
                window.set_support_tip_size(2);
                window.invoke_support_page_changed();
                window.set_support_tool(1);
                window.invoke_support_shape_value(1, 1.6);
                shot("manual");
                // The same support as a plan, with a break point (#567).
                window.invoke_support_shape_pointed(2);
                window.invoke_support_shape_value(5, 0.3);
                window.invoke_support_shape_flat_picked(true);
                shot("plan");
                window.invoke_support_shape_flat_picked(false);
                window.invoke_support_shape_value(5, 0.0);
                window.invoke_support_shape_pointed(0);
                window.invoke_support_share_export();
                shot("share");
                window.invoke_support_share_cancelled();
            });
        }
    }

    /// The scene panel (#578) lists each plate with the objects on it; a
    /// model sent to another plate moves under it, and the panel closed
    /// takes no room.
    #[test]
    fn the_scene_panel_lists_each_plate_with_its_objects() {
        let rows = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            window.show().expect("the window shows");
            window
                .window()
                .set_size(slint::LogicalSize::new(1600.0, 1000.0));
            load_selected_cube(&app, id);
            let controller = controller_of(&app, id);
            let read = |window: &MainWindow| -> Vec<(bool, i32, bool)> {
                use slint::Model;
                window
                    .get_scene_rows()
                    .iter()
                    .map(|row| (row.plate, row.index, row.active))
                    .collect()
            };
            let mut seen = vec![read(&window)];
            controller.add_plate();
            seen.push(read(&window));
            controller.send_selection_to_plate(1);
            seen.push(read(&window));
            {
                use slint::Model;
                assert_eq!(window.get_object_row_of().row_data(0), Some(2));
            }
            crate::test_support::slint_thread::render_frames();
            let view = |window: &MainWindow| {
                i_slint_backend_testing::ElementHandle::find_by_element_id(window, "MainWindow::mv")
                    .next()
                    .expect("the view")
                    .size()
                    .width
            };
            let open = view(&window);
            window.set_show_object_list(false);
            crate::test_support::slint_thread::render_frames();
            let closed = view(&window);
            assert!(closed >= open + 150.0, "closed {closed}, open {open}");
            seen
        });
        assert_eq!(
            rows,
            vec![
                vec![(true, 0, true), (false, 0, false)],
                vec![(true, 0, true), (false, 0, false), (true, 1, false)],
                vec![(true, 0, false), (true, 1, true), (false, 0, false)],
            ]
        );
    }

    /// A check box flips on the first click: also once the 3D view took
    /// the keyboard. Its keyboard scope lies over its click area and kept
    /// the press of a click for itself while it had no focus.
    #[test]
    fn a_check_box_flips_on_the_first_click() {
        use slint::platform::PointerEventButton;
        let flips = on_fresh_slint_thread(|| {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            controller_of(&app, id).install_graph_for_test(meshes_as_roots([unit_cube_mesh()]));
            window.set_workspace_section(WorkspaceSection::Transform);
            window
                .window()
                .set_size(slint::LogicalSize::new(1600.0, 1000.0));
            crate::test_support::slint_thread::render_frames();
            let click = |x: f32, y: f32| {
                let position = slint::LogicalPosition::new(x, y);
                for event in [
                    WindowEvent::PointerMoved { position },
                    WindowEvent::PointerPressed {
                        position,
                        button: PointerEventButton::Left,
                    },
                    WindowEvent::PointerReleased {
                        position,
                        button: PointerEventButton::Left,
                    },
                ] {
                    window.window().dispatch_event(event);
                }
                crate::test_support::slint_thread::render_frames();
            };
            // The box's square, where it stands now.
            let the_box = || {
                let shadow = i_slint_backend_testing::ElementHandle::find_by_accessible_label(
                    &window,
                    "Shadow only",
                )
                .find(|e| e.size().height > 0.0)
                .expect("the box is drawn");
                let (p, size) = (shadow.absolute_position(), shadow.size());
                (p.x + 7.0, p.y + size.height / 2.0)
            };
            let mut flips = vec![window.get_arrange_shadow_only()];
            let (x, y) = the_box();
            click(x, y);
            flips.push(window.get_arrange_shadow_only());
            let (x, y) = the_box();
            click(x, y);
            flips.push(window.get_arrange_shadow_only());
            // The 3D view takes the keyboard.
            click(600.0, 500.0);
            let (x, y) = the_box();
            click(x, y);
            flips.push(window.get_arrange_shadow_only());
            flips
        });
        assert_eq!(flips, [false, true, false, true]);
    }

    /// #744: the forecast raft of a model leaned back, over poses a hundredth
    /// of a degree apart: `BREADSLICER_FORECAST_MODEL` names the model,
    /// `BREADSLICER_FORECAST_FROM`, `_TO`, `_STEP` the lean (degrees about X,
    /// 36.9, 37.1, 0.01 by default). Prints, per pose, the raft's area (the
    /// supports' faces looking down near the plate), the supports' box and
    /// their tips.
    #[test]
    #[ignore = "a measurement on a real model"]
    fn forecast_raft_over_poses() {
        use sc_mesh_core::transform::AffineTransform3D;
        let Some(path) = std::env::var_os("BREADSLICER_FORECAST_MODEL") else {
            return;
        };
        let path = PathBuf::from(path);
        let num = |key: &str, or: f64| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(or)
        };
        let (from, to, step) = (
            num("BREADSLICER_FORECAST_FROM", 36.9),
            num("BREADSLICER_FORECAST_TO", 37.1),
            num("BREADSLICER_FORECAST_STEP", 0.01),
        );
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let controller = controller_of(&app, id);
            controller.set_build_volume(BuildVolume::new(223.642, 126.976, 230.0));
            let loaded = sc_project_formats::load_scene(&path, None, |_| {}).expect("it opens");
            let scene = match loaded.content {
                sc_project_formats::LoadedContent::Mesh(scene) => scene,
                sc_project_formats::LoadedContent::Project(p) => p.scene,
            };
            let leaf = scene
                .reachable_leaves(
                    sc_scene::CsgPolicy::Descend,
                    sc_scene::ReferencePolicy::Skip,
                )
                .unwrap()[0];
            let mesh = scene.leaf_mesh_arc(leaf).unwrap().clone();
            let supports = {
                let windows = app.main_windows.borrow();
                windows[&id]._drivers._support_run.clone()
            };
            // `BREADSLICER_FORECAST_GRID=0` turns the pillars' grid off.
            if std::env::var("BREADSLICER_FORECAST_GRID").is_ok_and(|v| v == "0") {
                window_of(&app, id).invoke_support_option_changed(12, 0.0);
            }
            let ctx = supports.forecast_ctx();
            let mut lean = from;
            while lean <= to + 1e-9 {
                let turn = AffineTransform3D::from_rotation_x(lean.to_radians());
                let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
                for v in &mesh.vertices {
                    let p = turn.apply_to_vertex(*v).coords();
                    for k in 0..3 {
                        lo[k] = lo[k].min(f64::from(p[k]));
                        hi[k] = hi[k].max(f64::from(p[k]));
                    }
                }
                let world = AffineTransform3D::from_translation([
                    -(lo[0] + hi[0]) / 2.0,
                    -(lo[1] + hi[1]) / 2.0,
                    5.0 - lo[2],
                ])
                .compose(&turn);
                let mut bodies = [bread_arrange::Body {
                    parts: vec![bread_arrange::Part {
                        mesh: mesh.clone(),
                        world,
                    }],
                    fixed: false,
                }];
                crate::support_forecast::with_forecasts(
                    &mut bodies,
                    &[true],
                    &ctx,
                    &std::sync::atomic::AtomicBool::new(false),
                )
                .expect("a forecast");
                let Some(part) = bodies[0].parts.get(1) else {
                    println!("{lean:.3}	no supports");
                    lean += step;
                    continue;
                };
                let (mut area, mut blo, mut bhi) = (0.0f64, [f64::MAX; 2], [f64::MIN; 2]);
                for f in &part.mesh.faces {
                    let [a, b, c] = f.vertices.map(|v| {
                        let p = part
                            .world
                            .apply_to_vertex(part.mesh.vertices[usize::from(v)])
                            .coords();
                        [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]
                    });
                    for p in [a, b, c] {
                        blo = [blo[0].min(p[0]), blo[1].min(p[1])];
                        bhi = [bhi[0].max(p[0]), bhi[1].max(p[1])];
                    }
                    let nz = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
                    if nz < 0.0 && a[2] < 0.05 && b[2] < 0.05 && c[2] < 0.05 {
                        area -= nz / 2.0;
                    }
                }
                println!(
                    "{lean:.3}	raft {area:.1} mm2	box {:.1} x {:.1}",
                    bhi[0] - blo[0],
                    bhi[1] - blo[1]
                );
                lean += step;
            }
        });
    }

    /// One raft for all (#556) as Damian ran it: a model alone, the box on,
    /// Fill bed, Generate. `BREADSLICER_ONE_RAFT_MODEL` names the model,
    /// `BREADSLICER_ONE_RAFT_DUMP` a file the scene is written to, triangle
    /// by triangle (a byte for the kind: 0 model, 1 supports, 2 the raft; then
    /// the leaf's index as a u16).
    #[test]
    #[ignore = "a measurement on a real model"]
    fn one_raft_for_all_on_a_filled_plate() {
        use std::io::Write;
        use std::time::{Duration, Instant};
        let Some(path) = std::env::var_os("BREADSLICER_ONE_RAFT_MODEL") else {
            return;
        };
        let path = PathBuf::from(path);
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            let volume = BuildVolume::new(223.642, 126.976, 230.0);
            controller.set_build_volume(volume);
            let loaded = sc_project_formats::load_scene(&path, None, |_| {}).expect("it opens");
            let scene = match loaded.content {
                sc_project_formats::LoadedContent::Mesh(scene) => scene,
                sc_project_formats::LoadedContent::Project(p) => p.scene,
            };
            let document = controller.document();
            document.install_graph(scene, path.clone());
            // In the middle of the plate, lifted 5 mm as Generate lifts it.
            let model = document
                .with_scene(|s| s.leaf_id_at_index(0))
                .flatten()
                .expect("a model");
            // Turned as Damian had it: `BREADSLICER_ONE_RAFT_TURN` = x,z degrees.
            if let Ok(turn) = std::env::var("BREADSLICER_ONE_RAFT_TURN") {
                let d: Vec<f64> = turn.split(',').filter_map(|v| v.parse().ok()).collect();
                let before = document
                    .with_scene(|s| s.leaf(model).map(|q| q.local_transform()))
                    .flatten()
                    .unwrap();
                let r = sc_mesh_core::transform::AffineTransform3D::from_rotation_z(
                    d.get(1).copied().unwrap_or(0.0).to_radians(),
                )
                .compose(
                    &sc_mesh_core::transform::AffineTransform3D::from_rotation_x(
                        d.first().copied().unwrap_or(0.0).to_radians(),
                    ),
                );
                let after = Transform3D::Affine(r.compose(&match before {
                    Transform3D::Affine(a) => a,
                    Transform3D::Identity => sc_mesh_core::transform::AffineTransform3D::identity(),
                }));
                document
                    .apply_edit(sc_scene_edit::SceneEdit::SetLocalTransform {
                        node_id: model,
                        before,
                        after,
                    })
                    .unwrap();
            }
            let (lo, hi) = document
                .with_scene(|s| {
                    let q = s.leaf(model)?;
                    let b = q.transformed_aabb(q.world_transform())?;
                    Some((b.min().coords(), b.max().coords()))
                })
                .flatten()
                .expect("its box");
            let before = document
                .with_scene(|s| s.leaf(model).map(|q| q.local_transform()))
                .flatten()
                .unwrap();
            let lift = sc_mesh_core::transform::AffineTransform3D::from_translation([
                -(f64::from(lo[0]) + f64::from(hi[0])) / 2.0,
                -(f64::from(lo[1]) + f64::from(hi[1])) / 2.0,
                5.0 - f64::from(lo[2]),
            ]);
            let after = Transform3D::Affine(lift.compose(&match before {
                Transform3D::Affine(a) => a,
                Transform3D::Identity => sc_mesh_core::transform::AffineTransform3D::identity(),
            }));
            let edit = sc_scene_edit::SceneEdit::SetLocalTransform {
                node_id: model,
                before,
                after,
            };
            document.apply_edit(edit.clone()).unwrap();
            document.push_edit(edit);
            document.set_selection(Selection::One(LeafId(model)));
            let (arrange, supports) = {
                let windows = app.main_windows.borrow();
                let drivers = &windows[&id]._drivers;
                (drivers._arrange_run.clone(), drivers._support_run.clone())
            };
            // `BREADSLICER_ONE_RAFT_BOX=0` leaves one raft for all off.
            let one_raft = std::env::var("BREADSLICER_ONE_RAFT_BOX").map_or(true, |v| v != "0");
            if one_raft {
                window.invoke_support_option_changed(14, 1.0);
                assert!(window.get_arrange_one_raft());
            }
            // `BREADSLICER_ONE_RAFT_RAFT=solid|lines|off`: each model's raft.
            if let Ok(raft) = std::env::var("BREADSLICER_ONE_RAFT_RAFT") {
                let code = match raft.as_str() {
                    "solid" => 0.0,
                    "off" => 2.0,
                    _ => 1.0,
                };
                window.invoke_support_option_changed(9, code);
            }

            let t = Instant::now();
            window.invoke_arrange_fill_requested();
            while !arrange.fill_done_for_test() {
                thread::sleep(Duration::from_millis(16));
            }
            window.invoke_arrange_finished();
            println!(
                "fill bed: {:.2} s, {}",
                t.elapsed().as_secs_f64(),
                window.get_arrange_last_run()
            );

            // `BREADSLICER_ONE_RAFT_ARRANGE=1`: Arrange all too, before
            // Generate, the models still without supports.
            if std::env::var_os("BREADSLICER_ONE_RAFT_ARRANGE").is_some() {
                let t = Instant::now();
                arrange.arrange_all_for_test();
                while !arrange.across_done_for_test() {
                    thread::sleep(Duration::from_millis(16));
                }
                window.invoke_arrange_finished();
                println!(
                    "arrange all: {:.2} s, {}",
                    t.elapsed().as_secs_f64(),
                    window.get_arrange_last_run()
                );
            }
            // Where the models stand before Generate: it moves none (#556).
            let poses = |document: &SceneDocument| {
                document
                    .with_scene(|s| {
                        (0..)
                            .map_while(|i| s.leaf_id_at_index(i))
                            .filter_map(|leaf| {
                                let q = s.leaf(leaf)?;
                                (!sc_geom::supports::is_any_support_mesh(q.mesh()))
                                    .then(|| (leaf, q.world_transform()))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            };
            let before = poses(&document);
            let t = Instant::now();
            supports.generate_now(supports.forecast_ctx().request.settings);
            println!(
                "generated: {:.2} s, {}, arranging {}",
                t.elapsed().as_secs_f64(),
                window.get_supports_last_run(),
                window.get_arranging()
            );
            if window.get_arranging() {
                while !arrange.across_done_for_test() {
                    crate::test_support::slint_thread::render_frames();
                    thread::sleep(Duration::from_millis(16));
                }
                window.invoke_arrange_finished();
                println!("arranged again: {}", window.get_arrange_last_run());
            }
            let after = poses(&document);
            let moved = before
                .iter()
                .filter(|(leaf, at)| {
                    after
                        .iter()
                        .find(|(l, _)| l == leaf)
                        .is_none_or(|(_, now)| {
                            let affine = |t: &Transform3D| match t {
                                Transform3D::Affine(a) => *a,
                                Transform3D::Identity => {
                                    sc_mesh_core::transform::AffineTransform3D::identity()
                                }
                            };
                            let (a, b) = (affine(at), affine(now));
                            (0..2).any(|k| (a.translation()[k] - b.translation()[k]).abs() > 1e-3)
                        })
                })
                .count();
            println!("models Generate moved in X/Y: {moved}");
            let t = Instant::now();
            supports.settle_plate_rafts();
            println!("raft settled in {:.2} s", t.elapsed().as_secs_f64());
            let kind = |mesh: &sc_mesh_core::IndexedMesh| -> u8 {
                if sc_geom::supports::is_plate_raft(mesh) {
                    2
                } else if sc_geom::supports::is_any_support_mesh(mesh) {
                    1
                } else {
                    0
                }
            };
            let counts = document
                .with_scene(|s| {
                    let mut c = [0usize; 3];
                    for leaf in (0..).map_while(|i| s.leaf_id_at_index(i)) {
                        if let Some(q) = s.leaf(leaf) {
                            c[usize::from(kind(q.mesh()))] += 1;
                        }
                    }
                    c
                })
                .unwrap();
            println!(
                "scene: {} models, {} support sets, {} rafts; undo {}",
                counts[0],
                counts[1],
                counts[2],
                document.undo_len()
            );
            if let Some(out) = std::env::var_os("BREADSLICER_ONE_RAFT_DUMP") {
                let mut f = std::io::BufWriter::new(std::fs::File::create(out).unwrap());
                document.with_scene(|s| {
                    for (index, leaf) in (0..).map_while(|i| s.leaf_id_at_index(i)).enumerate() {
                        let Some(q) = s.leaf(leaf) else { continue };
                        let world = q.world_transform();
                        let mesh = q.mesh();
                        let k = kind(mesh);
                        let vs = mesh.vertices();
                        for face in mesh.faces() {
                            f.write_all(&[k]).unwrap();
                            f.write_all(&(index as u16).to_le_bytes()).unwrap();
                            for i in 0..3 {
                                let v = world.apply_to_vertex(vs[usize::from(face.vertices[i])]);
                                for c in v.coords() {
                                    f.write_all(&c.to_le_bytes()).unwrap();
                                }
                            }
                        }
                    }
                });
            }
        });
    }

    /// What a click on each tab costs the window on a real project: the
    /// click itself and the longest pass of the event loop after it.
    #[test]
    #[ignore = "a measurement on a real project"]
    fn switching_tabs_in_the_whole_window() {
        use std::time::{Duration, Instant};
        let Some(path) = std::env::var_os("BREADSLICER_TABS_BREAD") else {
            return;
        };
        let path = PathBuf::from(path);
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            window.show().unwrap();
            let controller = controller_of(&app, id);
            controller.set_build_volume(BuildVolume::new(223.642, 126.976, 230.0));
            let loaded = sc_project_formats::load_scene(&path, None, |_| {}).expect("it opens");
            let sc_project_formats::LoadedContent::Project(mut project) = loaded.content else {
                panic!("a .bread is a project")
            };
            let restored =
                crate::support_persist::restore_supports(&mut project.scene, project.supports);
            let document = controller.document();
            document.install_graph(project.scene, path.clone());
            crate::support_persist::install_sets(&document, restored.sets);
            controller.set_section(WorkspaceSection::Transform);
            let pump = |secs: f64| {
                let (start, mut longest, mut busy) = (Instant::now(), 0.0f64, 0.0f64);
                while start.elapsed().as_secs_f64() < secs {
                    let t = Instant::now();
                    crate::test_support::slint_thread::render_frames();
                    let pass = t.elapsed().as_secs_f64();
                    longest = longest.max(pass);
                    busy += pass;
                    thread::sleep(Duration::from_millis(8));
                }
                (longest, busy)
            };
            pump(4.0);
            println!(
                "leaves {}, sets {}, has scene {}",
                document
                    .with_scene(|s| (0..).map_while(|i| s.leaf_id_at_index(i)).count())
                    .unwrap_or(0),
                document.support_sessions().borrow().len(),
                window.get_has_scene()
            );
            let tabs = [
                WorkspaceSection::Hollow,
                WorkspaceSection::Supports,
                WorkspaceSection::Slice,
                WorkspaceSection::Supports,
                WorkspaceSection::Transform,
                WorkspaceSection::Slice,
                WorkspaceSection::Transform,
            ];
            for round in 0..2 {
                for tab in tabs {
                    let t = Instant::now();
                    controller.set_section(tab);
                    let click = t.elapsed().as_secs_f64();
                    assert_eq!(window.get_workspace_section(), tab);
                    let t = Instant::now();
                    crate::test_support::slint_thread::render_frames();
                    let first = t.elapsed().as_secs_f64();
                    let (longest, busy) = pump(1.5);
                    println!(
                        "round {round} -> {tab:?}: click {:.1} ms, first frame {:.1} ms,                          then longest {:.1} ms, busy {:.0} ms",
                        click * 1e3,
                        first * 1e3,
                        longest * 1e3,
                        busy * 1e3
                    );
                }
            }
        });
    }

    #[test]
    #[ignore = "a measurement on a real project"]
    fn arrange_all_in_the_whole_window() {
        use std::time::{Duration, Instant};
        let Some(path) = std::env::var_os("BREADSLICER_ARRANGE_BREAD") else {
            return;
        };
        let gaps: Vec<f32> = std::env::var("BREADSLICER_ARRANGE_GAPS")
            .ok()
            .map(|v| v.split(',').filter_map(|g| g.parse().ok()).collect())
            .unwrap_or_else(|| vec![1.0, 3.0, 1.0]);
        let wait: f64 = std::env::var("BREADSLICER_ARRANGE_WAIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3.0);
        let memory_mb = || {
            std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!("(Get-Process -Id {}).WorkingSet64", std::process::id()),
                ])
                .output()
                .ok()
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<f64>()
                        .ok()
                })
                .map_or(0.0, |b| b / 1e6)
        };
        let path = PathBuf::from(path);
        on_fresh_slint_thread(move || {
            let app = test_app(PreferencesSnapshot::for_tests());
            let id = add_window(&app);
            let window = window_of(&app, id);
            let controller = controller_of(&app, id);
            controller.set_build_volume(BuildVolume::new(223.642, 126.976, 230.0));
            let loaded = sc_project_formats::load_scene(&path, None, |_| {}).expect("it opens");
            let sc_project_formats::LoadedContent::Project(mut project) = loaded.content else {
                panic!("a .bread is a project")
            };
            let restored =
                crate::support_persist::restore_supports(&mut project.scene, project.supports);
            let document = controller.document();
            document.install_graph(project.scene, path.clone());
            crate::support_persist::install_sets(&document, restored.sets);
            controller.set_section(WorkspaceSection::Transform);
            let arrange = app.main_windows.borrow()[&id]._drivers._arrange_run.clone();
            // The window's own work, frames drawn, as the event loop runs it:
            // the time it was busy and its longest pass.
            let pump = |secs: f64| {
                let (start, mut busy, mut longest) = (Instant::now(), 0.0f64, 0.0f64);
                while start.elapsed().as_secs_f64() < secs {
                    let t = Instant::now();
                    crate::test_support::slint_thread::render_frames();
                    let pass = t.elapsed().as_secs_f64();
                    busy += pass;
                    longest = longest.max(pass);
                    thread::sleep(Duration::from_millis(16));
                }
                (busy, longest)
            };
            println!("opened: memory {:.0} MB", memory_mb());
            let parts =
                || crate::support_persist::memory_report(&document.support_sessions().borrow());
            println!("opened: {}", parts());
            // A model dragged across the plate, as the gizmo drags it: what
            // each step costs the window (#561).
            let drag = |label: &str| {
                if std::env::var_os("BREADSLICER_ARRANGE_DRAG").is_none() {
                    return;
                }
                let Some(model) = document.support_sessions().borrow().last().map(|d| d.model)
                else {
                    return;
                };
                let start = document
                    .with_scene(|s| s.leaf(model).map(|q| q.local_transform()))
                    .flatten()
                    .unwrap();
                let (mut apply, mut frame, mut worst) = (0.0f64, 0.0f64, 0.0f64);
                let steps = 20;
                let mut at = start;
                for k in 1..=steps {
                    let after = Transform3D::Affine(
                        sc_mesh_core::transform::AffineTransform3D::from_translation([
                            0.5 * f64::from(k),
                            0.0,
                            0.0,
                        ])
                        .compose(&match start {
                            Transform3D::Affine(a) => a,
                            Transform3D::Identity => {
                                sc_mesh_core::transform::AffineTransform3D::identity()
                            }
                        }),
                    );
                    let t = Instant::now();
                    let _ = document.apply_edit(sc_scene_edit::SceneEdit::SetLocalTransform {
                        node_id: model,
                        before: at,
                        after,
                    });
                    let a = t.elapsed().as_secs_f64();
                    at = after;
                    let t = Instant::now();
                    crate::test_support::slint_thread::render_frames();
                    let f = t.elapsed().as_secs_f64();
                    apply += a;
                    frame += f;
                    worst = worst.max(a + f);
                }
                let _ = document.apply_edit(sc_scene_edit::SceneEdit::SetLocalTransform {
                    node_id: model,
                    before: at,
                    after: start,
                });
                println!(
                    "drag {label}: apply {:.1} ms, frame {:.1} ms a step, worst {:.1} ms",
                    apply * 1000.0 / f64::from(steps),
                    frame * 1000.0 / f64::from(steps),
                    worst * 1000.0
                );
            };
            drag("opened");
            // Supports made again for every model, with Miniatures (#561).
            if std::env::var_os("BREADSLICER_ARRANGE_GENERATE").is_some() {
                let run = app.main_windows.borrow()[&id]._drivers._support_run.clone();
                let started = Instant::now();
                run.generate_now(sc_geom::supports::SupportSettings {
                    preset: Some(sc_geom::supports::zone_presets::miniatures()),
                    ..Default::default()
                });
                println!(
                    "generated: {:.2} s, {}, memory {:.0} MB",
                    started.elapsed().as_secs_f64(),
                    window.get_supports_last_run(),
                    memory_mb(),
                );
                println!("generated: {}", parts());
                drag("generated");
            }
            for (run, gap) in gaps.iter().enumerate() {
                let (busy, longest) = if run == 0 { (0.0, 0.0) } else { pump(wait) };
                window.invoke_arrange_option_changed(0, *gap);
                println!(
                    "before run {run} (gap {gap}): window busy {busy:.2} s, longest pass {longest:.2} s, {} drawings, footprints {:.0} MB, memory {:.0} MB",
                    document.support_sessions().borrow().len(),
                    bread_arrange::kept_bytes() as f64 / 1e6,
                    memory_mb()
                );
                let started = Instant::now();
                arrange.arrange_all_for_test();
                let mut longest = 0.0f64;
                while !arrange.across_done_for_test() {
                    let t = Instant::now();
                    crate::test_support::slint_thread::render_frames();
                    longest = longest.max(t.elapsed().as_secs_f64());
                    thread::sleep(Duration::from_millis(16));
                }
                let worker = started.elapsed();
                let t = Instant::now();
                window.invoke_arrange_finished();
                let finishing = t.elapsed();
                let t = Instant::now();
                crate::test_support::slint_thread::render_frames();
                let frame = t.elapsed();
                println!(
                    "run {run}: worker {:.2} s (longest pass meanwhile {longest:.2} s), finish {:.2} s, next frame {:.2} s, card: {}",
                    worker.as_secs_f64(),
                    finishing.as_secs_f64(),
                    frame.as_secs_f64(),
                    window.get_arrange_last_run()
                );
                println!("run {run}: {}", parts());
                drag(&format!("after run {run}"));
            }
            let (busy, longest) = pump(wait);
            println!(
                "after: window busy {busy:.2} s, longest pass {longest:.2} s, memory {:.0} MB, undo {}",
                memory_mb(),
                document.undo_len()
            );
            for line in crate::breadcrumbs::recent() {
                if line.contains("arrange") || line.contains("held") {
                    println!("  {line}");
                }
            }
        });
    }
}
