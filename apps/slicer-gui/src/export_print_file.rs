/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Per-window driver for the Slice panel's "Export for printer" action.
//!
//! The machine program is built from the printer, resin and per-print height
//! the held contours were cut under, because the contours cannot be re-derived.
//! Those profiles live on disk and may have been edited since, so the schedule
//! is re-derived and compared against the held one before a file whose header
//! declares a layer count is written.
//!
//! Preparation and that comparison run on the UI thread; the per-layer
//! rasterisation runs on a worker while the export-progress panel is up.

use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use futures_channel::oneshot;
use sc_print_glue::{
    ExportJob, SlicingParams, UnexportableSlice, UnprojectablePrint, fallback_report_lines,
    schedule_for_selection,
};
use sc_print_profiles::{EffectiveMaterial, PrinterProfile, ResolveError, SceneOverrides};
use sc_scene::Scene;
use sc_sl1cer::VERSION;
use sc_sla_formats::{PrintPreviews, PrinterFileFormat, WriterError};

use crate::MainWindow;
use crate::error_dialog::{DialogManager, ErrorTexts};
use crate::export_progress::ExportPhase;
use crate::export_progress_panel::ExportProgressPanel;
use crate::i18n::ctr;
use crate::mesh_loader::panic_message;
use crate::preferences_bus::{PreferencesBus, PreferencesChange};
use crate::scene_document::SceneDocument;
use crate::slice_panel::SlicePanelBridge;
use crate::slice_projection::{SliceFailure, load_selected_profiles};
use crate::slice_result::{
    LayerValues, ReSliceDecision, SliceParams, SliceResult, decide_re_slice, layers_changed,
};
use crate::viewport::ViewportController;

/// Why an export produced no file. Its text is in the language in force each
/// time it is formatted.
#[derive(Debug)]
pub(crate) enum ExportFailure {
    /// The current scene has not been sliced.
    NoSlice,
    /// The held slice no longer describes what the scene and the profiles on
    /// disk would now produce.
    Stale,
    /// The profiles the slice ran under could not be loaded, or no longer
    /// schedule the scene. Boxed: it is the largest failure, and every export
    /// result would otherwise carry its size.
    Prepare(Box<SliceFailure>),
    /// The full print configuration does not resolve. Slicing needs the layer
    /// height alone; a printer file also needs the exposures, the waits and the
    /// motion.
    Resolve(ResolveError),
    /// The print program cannot be built for this plate.
    Program(UnprojectablePrint),
    /// The writer refused, or the file could not be written.
    Write(WriterError),
    /// The writing worker panicked. Carries the panic message.
    Panicked(String),
}

impl fmt::Display for ExportFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::NoSlice => ctr!(
                "ErrorDialog",
                "Nothing has been sliced yet, so there is nothing to write."
            ),
            Self::Stale => ctr!(
                "ErrorDialog",
                "The held slice is out of date and no longer describes this plate. Slice it again before exporting."
            ),
            Self::Prepare(err) => return err.fmt(f),
            Self::Resolve(err) => ctr!(
                "ErrorDialog",
                "Could not resolve the print configuration: {}",
                err
            ),
            Self::Program(err) => ctr!(
                "ErrorDialog",
                "Cannot describe this print to the machine: {}",
                err
            ),
            Self::Write(err) => ctr!("ErrorDialog", "Could not write the printer file: {}", err),
            Self::Panicked(msg) => ctr!("ErrorDialog", "The writer panicked: {}", msg),
        };
        f.write_str(&text)
    }
}

impl From<UnexportableSlice> for ExportFailure {
    fn from(err: UnexportableSlice) -> Self {
        match err {
            UnexportableSlice::Configuration(err) => Self::Resolve(err),
            // Slicing again under the profiles on disk cures both.
            UnexportableSlice::LayerHeightMismatch { .. }
            | UnexportableSlice::FirstLayerOffZStep { .. } => Self::Stale,
            UnexportableSlice::Program(err) => Self::Program(err),
        }
    }
}

/// Report whether the export action can run: a writable format is selected and
/// the held slice still matches the inputs the panel shows.
///
/// `current` is absent while no printer or resin is chosen. The comparison is
/// the one a Slice press makes, so anything that would re-slice also blocks the
/// export: the contours on hand would otherwise be written under a program
/// describing a different print. `layers_changed` covers a profile edited in
/// place (#280): whether the profiles now resolve other values than the held
/// layers were cut with (#296). The export itself checks again on disk.
pub(crate) fn export_button_enabled(
    held: Option<&SliceParams>,
    current: Option<&SliceParams>,
    geometry_changed: bool,
    layers_changed: bool,
    format_selected: bool,
) -> bool {
    format_selected
        && current.is_some_and(|current| {
            decide_re_slice(held, current, geometry_changed, layers_changed)
                == ReSliceDecision::Unchanged
        })
}

/// What the held slice will print as: the print time, resin and weight the
/// printer file will report, from the same program (BS-68 Slice tab).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PrintEstimate {
    pub time_sec: f64,
    pub volume_ml: f64,
    pub mass_g: f64,
    /// What that volume weighs liquid, out of the bottle (#101): `None`
    /// when the resin gives no liquid density.
    pub liquid_g: Option<f64>,
    /// Whether the printer's time is calibrated at all, and how far the
    /// real prints it was fitted from came from it (#45).
    pub time_calibrated: bool,
    pub time_error_sec: Option<f64>,
}

/// The estimate of the held slice, or why there is none (no slice, a stale
/// one, a print configuration that does not resolve).
/// `scene` is what the slice cut: the plate it was cut for, of several
/// (#547).
pub(crate) fn estimate_held_slice(
    document: &SceneDocument,
    scene: Option<Scene>,
) -> Result<PrintEstimate, String> {
    let job = mixing(
        document,
        prepare_export_of(document, scene).map_err(|err| err.to_string())?,
        document.print_format(),
    );
    let program = job.program();
    let calibration = job.config().printer.time_calibration;
    let volume_ml = program.volume_mm3.value() / 1000.0;
    let liquid_g = document
        .held_slice()
        .and_then(|held| load_selected_profiles(&held.params.printer, &held.params.resin).ok())
        .and_then(|(_, material)| material.physical().liquid_density_g_per_cm3)
        .map(|density| density.value() * volume_ml);
    Ok(PrintEstimate {
        time_sec: program.print_time_sec.value(),
        volume_ml,
        mass_g: program.mass_g.value(),
        liquid_g,
        time_calibrated: calibration != sc_print_profiles::PrinterTimeCalibration::default(),
        time_error_sec: calibration.print_time_error_sec.map(|e| e.value()),
    })
}

/// What each layer of the held slice is, as the printer file will carry it
/// (#94): its lit area and perimeter, its time and its lift speed.
#[derive(Debug, Clone)]
pub(crate) struct HeldLayers {
    pub measures: std::sync::Arc<[sc_sla_formats::layer_images::LitMeasure]>,
    pub times_sec: Vec<f64>,
    pub lift_mm_min: Vec<Option<f64>>,
}

/// The layers of the held slice of `scene`, or why there are none, as
/// [`estimate_held_slice`] says.
pub(crate) fn held_slice_layers(
    document: &SceneDocument,
    scene: Option<Scene>,
) -> Result<HeldLayers, String> {
    let held = document
        .held_slice()
        .ok_or_else(|| ExportFailure::NoSlice.to_string())?;
    let job = prepare_export_of(document, scene).map_err(|err| err.to_string())?;
    let program = job.program();
    Ok(HeldLayers {
        measures: held.contours.lit_measures(&program.raster),
        times_sec: sc_print_glue::layer_times_sec(program),
        lift_mm_min: sc_print_glue::layer_lift_speeds_mm_min(program),
    })
}

/// `6 h 12 m`, `14 m`, `45 s`.
pub(crate) fn format_duration(sec: f64) -> String {
    let total = sec.max(0.0).round() as u64;
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h} h {m} m")
    } else if m > 0 {
        format!("{m} m")
    } else {
        format!("{s} s")
    }
}

/// Build the export from the held slice and the profiles it was cut under,
/// reading those profiles from the installed libraries.
#[cfg(test)]
fn prepare_export(document: &SceneDocument) -> Result<ExportJob, ExportFailure> {
    let scene = document.with_scene(|spatial| spatial.graph().clone());
    prepare_export_of(document, scene)
}

/// [`prepare_export`] of `scene`, what the held slice cut: the plate it was
/// cut for, of several (#547).
fn prepare_export_of(
    document: &SceneDocument,
    scene: Option<Scene>,
) -> Result<ExportJob, ExportFailure> {
    let held = document.held_slice().ok_or(ExportFailure::NoSlice)?;
    if document.held_slice_changed() {
        return Err(ExportFailure::Stale);
    }
    let scene = scene.ok_or(ExportFailure::NoSlice)?;
    let (printer, material) = load_selected_profiles(&held.params.printer, &held.params.resin)
        .map_err(|err| ExportFailure::Prepare(Box::new(err)))?;
    export_job(held, &scene, &printer, &material)
}

/// `job` opening with the strokes that mix the resin (#692) when they are
/// asked for and `format` writes them; as it is otherwise. The layers the
/// slice view shows stay the slice's own.
fn mixing(
    document: &SceneDocument,
    job: ExportJob,
    format: Option<PrinterFileFormat>,
) -> ExportJob {
    if document.mix_resin() && format.is_some_and(PrinterFileFormat::mixes_resin) {
        job.with_resin_mix(sc_print_glue::ResinMix::proposed())
    } else {
        job
    }
}

/// [`prepare_export_of`] for a file of `format` to write: opening with the
/// strokes that mix the resin when asked for and `format` writes them (#692),
/// and with the surfaces that face up smoothed when Preferences asks for Z
/// anti-aliasing (#814), the models cut on the writer's thread. An estimate
/// reads [`prepare_export_of`].
fn prepare_write_of(
    document: &SceneDocument,
    scene: Option<Scene>,
    format: PrinterFileFormat,
) -> Result<ExportJob, ExportFailure> {
    let cut = scene.clone();
    let job = mixing(document, prepare_export_of(document, scene)?, Some(format));
    if !document.z_aa() {
        return Ok(job);
    }
    let (Some(scene), Some(held)) = (cut, document.held_slice()) else {
        return Ok(job);
    };
    let (printer, material) = load_selected_profiles(&held.params.printer, &held.params.resin)
        .map_err(|err| ExportFailure::Prepare(Box::new(err)))?;
    let sessions = document.support_sessions();
    let owners = document
        .with_scene(|spatial| crate::support_persist::support_owners(spatial, &sessions))
        .unwrap_or_default();
    // Every support leaf stays whole: generated, imported, the one raft.
    let supports = sc_sl1cer::sliceable_leaves(&scene)
        .unwrap_or_default()
        .into_iter()
        .filter(|&leaf| {
            scene
                .mesh_at_leaf(leaf)
                .is_ok_and(sc_geom::supports::is_any_support_mesh)
        })
        .collect();
    let params = SlicingParams {
        layer_height_request: None,
        first_layer_height: held.params.first_layer_height,
        aa_level: held.params.aa_level,
        adaptive: held.params.adaptive_layers,
    };
    Ok(job.with_z_source(sc_print_glue::ZSource {
        scene,
        printer,
        material,
        params,
        owners,
        supports,
    }))
}

/// Check that `scene` and the profiles the held slice was cut under still give
/// its schedule and the values its layers were cut with, then prepare its
/// export under those profiles.
fn export_job(
    held: SliceResult,
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
) -> Result<ExportJob, ExportFailure> {
    let params = SlicingParams {
        layer_height_request: None,
        first_layer_height: held.params.first_layer_height,
        aa_level: held.params.aa_level,
        adaptive: held.params.adaptive_layers,
    };
    let schedule = schedule_for_selection(scene, printer, material, &params)
        .map_err(|err| ExportFailure::Prepare(Box::new(SliceFailure::from(err))))?;
    if &schedule != held.contours.schedule() {
        return Err(ExportFailure::Stale);
    }
    // A resin edited in place keeps its id; its scale compensation reaches
    // the layers without moving the schedule.
    let current = LayerValues::resolve(printer, material, held.params.first_layer_height);
    if layers_changed(held.layers, current) {
        return Err(ExportFailure::Stale);
    }
    sc_print_glue::export::prepare_export(
        held.contours,
        printer,
        material,
        &SceneOverrides::default(),
        held.params.aa_level,
        VERSION,
    )
    .map_err(ExportFailure::from)
}

/// Wires the panel's export action. The callback holds the panel bridge, which
/// is where the selected printer file is known.
pub(crate) fn wire_export_print_file(
    ui: &MainWindow,
    ctrl: Rc<ViewportController>,
    panel: Rc<SlicePanelBridge>,
) {
    ui.on_slice_export_requested(move || {
        let Some(format) = panel.selected_print_format() else {
            return;
        };
        let document = ctrl.document();
        let dialogs = ctrl.dialogs();
        let export_progress = ctrl.export_progress();
        let bus = panel.bus();
        // Named by the template of Preferences (#730).
        let default_stem = template_name(&panel, &document, false);
        let previews_from = ctrl.clone();
        // The plate the held slice was cut for (#547).
        let scene = document
            .slice_params()
            .and_then(|params| ctrl.scene_of_plate(params.plate))
            .map(|(scene, _)| scene);
        if let Err(err) = slint::spawn_local(async move {
            run_export_flow(
                document,
                scene,
                dialogs,
                export_progress,
                &bus,
                format,
                default_stem,
                move |format| previews_from.print_file_previews(format),
            )
            .await;
        }) {
            eprintln!("Failed to spawn printer-file export task: {err}");
        }
    });
}

/// Runs 1 export: prepare and check, ask for the target, draw what the machine
/// will show for the file, then write on a worker thread. Every refusal and
/// failure surfaces its own dialog.
///
/// `previews_for` runs once the target is settled, so a cancelled export draws
/// nothing. The dialog starts where the last printer file went, and a file
/// written there is remembered (#729).
#[allow(clippy::too_many_arguments)]
async fn run_export_flow(
    document: Rc<SceneDocument>,
    scene: Option<Scene>,
    dialogs: Rc<DialogManager>,
    export_progress: Rc<ExportProgressPanel>,
    bus: &PreferencesBus,
    format: PrinterFileFormat,
    default_stem: Option<String>,
    previews_for: impl FnOnce(PrinterFileFormat) -> Option<PrintPreviews>,
) {
    // Before the dialog: asking for a filename and refusing afterwards is the
    // ordering to avoid.
    let job = match prepare_write_of(&document, scene, format) {
        Ok(job) => job,
        Err(err) => {
            show_export_failure(&dialogs, None, err);
            return;
        }
    };
    // Also before the dialog: cancelling it is the last point at which the user
    // can act on what the warning says.
    for line in fallback_report_lines(job.config()) {
        eprintln!("{line}");
    }
    let mut dialog = dialogs.file_dialog();
    if let Some(dir) = export_dialog_dir(bus) {
        dialog = dialog.set_directory(dir);
    }
    let Some(target) = pick_printer_file_target(dialog, default_stem, format).await else {
        return;
    };
    let written = write_and_log(
        &dialogs,
        &export_progress,
        job,
        target.clone(),
        format,
        previews_for,
    )
    .await;
    if written && let Some(dir) = target.parent() {
        remember_export_dir(bus, dir);
    }
}

/// The folder the printer-file dialogs start in (#729): the one the last
/// printer file was written to, while it is there; `None` leaves it to the
/// system.
pub(crate) fn export_dialog_dir(bus: &PreferencesBus) -> Option<PathBuf> {
    bus.snapshot().last_export_dir.filter(|dir| dir.is_dir())
}

/// Remembers `dir` as the folder printer files go to (#729), apart from the
/// one models come from.
pub(crate) fn remember_export_dir(bus: &PreferencesBus, dir: &Path) {
    if dir.as_os_str().is_empty() || bus.snapshot().last_export_dir.as_deref() == Some(dir) {
        return;
    }
    let dir = dir.to_path_buf();
    bus.update(move |snap| {
        snap.last_export_dir = Some(dir);
        PreferencesChange::LastExportDir
    });
}

/// Writes `job` to `target` with what the machine shows for it, notes it in
/// the print log (#45), and shows what went wrong. Whether it was written.
async fn write_and_log(
    dialogs: &Rc<DialogManager>,
    export_progress: &Rc<ExportProgressPanel>,
    job: ExportJob,
    target: PathBuf,
    format: PrinterFileFormat,
    previews_for: impl FnOnce(PrinterFileFormat) -> Option<PrintPreviews>,
) -> bool {
    let previews = previews_for(format);
    // What the print log keeps of it (#45), once written.
    let printed = {
        let program = job.program();
        let printer = &job.config().printer;
        let estimate_sec = program.print_time_sec.value();
        crate::print_log::PrintRecord {
            printer: printer.identity.id.as_str().to_owned(),
            file: target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            at: crate::print_log::now_text(),
            layers: program.layers.len() as u32,
            schedule_sec: crate::print_log::schedule_of(
                &printer.time_calibration,
                estimate_sec,
                program.layers.len(),
            ),
            estimate_sec,
        }
    };
    let outcome = write_job(export_progress, job, target.clone(), format, previews).await;
    if matches!(outcome, Ok(Ok(())))
        && let Some(path) = crate::print_log::log_path()
        && let Err(err) = crate::print_log::record_to(&path, printed)
    {
        eprintln!("The print log was not written: {err}");
    }
    let ended = match &outcome {
        Ok(Ok(())) => "ok".to_owned(),
        Ok(Err(err)) => format!("failed: {err}"),
        Err(_canceled) => "stopped: the app is closing".to_owned(),
    };
    crate::breadcrumbs::finished("export", &ended);
    match outcome {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            show_export_failure(dialogs, Some(&target), err);
            false
        }
        // The sender dropped without sending (event loop gone at shutdown):
        // there is nothing left to report to.
        Err(_canceled) => false,
    }
}

/// Writes the held slice's printer file for sending it to a printer (#630):
/// as Export writes it, to a folder of the app's own instead of one asked
/// for, as `name` (the file's name on the printer). The file, once written.
pub(crate) async fn write_for_sending(
    ctrl: Rc<ViewportController>,
    format: PrinterFileFormat,
    name: &str,
) -> Option<PathBuf> {
    let document = ctrl.document();
    let dialogs = ctrl.dialogs();
    let scene = document
        .slice_params()
        .and_then(|params| ctrl.scene_of_plate(params.plate))
        .map(|(scene, _)| scene);
    let job = match prepare_write_of(&document, scene, format) {
        Ok(job) => job,
        Err(err) => {
            show_export_failure(&dialogs, None, err);
            return None;
        }
    };
    let folder = std::env::temp_dir().join("breadslicer-send");
    if let Err(err) = std::fs::create_dir_all(&folder) {
        show_export_failure(
            &dialogs,
            Some(&folder),
            ExportFailure::Write(WriterError::Io(err)),
        );
        return None;
    }
    let target = folder.join(name);
    let previews_from = ctrl.clone();
    let written = write_and_log(
        &dialogs,
        &ctrl.export_progress(),
        job,
        target.clone(),
        format,
        move |format| previews_from.print_file_previews(format),
    )
    .await;
    written.then_some(target)
}

/// Writes `job` to `target` on a worker thread, the panel showing it, and
/// waits for it on the UI thread. `Err` when the app closed on the way.
async fn write_job(
    export_progress: &Rc<ExportProgressPanel>,
    job: ExportJob,
    target: PathBuf,
    format: PrinterFileFormat,
    previews: Option<PrintPreviews>,
) -> Result<Result<(), ExportFailure>, oneshot::Canceled> {
    export_progress.begin();
    crate::breadcrumbs::started("export");
    let sink = export_progress.sink();
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // The writer reports no progress of its own, so the panel names the
            // phase and nothing finer.
            sink.set(ExportPhase::Write, 0, 1);
            let written = job
                .write(&target, format, previews.as_ref())
                .map_err(ExportFailure::Write);
            sink.set(ExportPhase::Write, 1, 1);
            written
        }))
        .unwrap_or_else(|payload| Err(ExportFailure::Panicked(panic_message(&payload))));
        // Deliver on the UI thread so the awaiting task wakes there.
        let _ = slint::invoke_from_event_loop(move || {
            let _ = tx.send(result);
        });
    });
    let outcome = rx.await;
    export_progress.end();
    outcome
}

/// Wires Export every plate (#549): each plate with models on it sliced in
/// turn and written to one folder, a file per plate named after it.
pub(crate) fn wire_export_every_plate(
    ui: &MainWindow,
    ctrl: Rc<ViewportController>,
    panel: Rc<SlicePanelBridge>,
    slice: Rc<crate::slice_run::SliceRun>,
) {
    ui.on_slice_export_every_plate_requested(move || {
        let Some(format) = panel.selected_print_format() else {
            return;
        };
        let (ctrl, slice, panel) = (ctrl.clone(), slice.clone(), panel.clone());
        if let Err(err) = slint::spawn_local(async move {
            run_export_every_plate(ctrl, slice, &panel, format).await;
        }) {
            eprintln!("Failed to spawn the every-plate export: {err}");
        }
    });
}

/// A plate's name as a file name may have it: what Windows refuses in one
/// becomes a dash.
fn file_stem_of(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() {
        "plate".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// The file of a plate in `folder`: `named`, what the template gives it
/// (#730), or the plate's `name` when it gives nothing.
fn plate_file(
    folder: &Path,
    named: Option<&str>,
    name: &str,
    format: PrinterFileFormat,
) -> PathBuf {
    let stem = named.map_or_else(|| file_stem_of(name), str::to_owned);
    folder.join(format!("{stem}.{}", format.extension()))
}

/// What the template of Preferences names the held slice's printer file
/// (#730): with `every_plate`, each plate's carries its name. `None` when
/// it gives nothing.
fn template_name(
    panel: &SlicePanelBridge,
    document: &SceneDocument,
    every_plate: bool,
) -> Option<String> {
    let parts = crate::file_name_template::NameParts::of_held_slice(
        document,
        &panel.catalog(),
        every_plate,
    );
    let name =
        crate::file_name_template::file_name(&panel.bus().snapshot().export_name_template, &parts);
    (!name.is_empty()).then_some(name)
}

/// Asks for a folder, then slices each plate with models on it in turn and
/// writes its file there. Stops at the first plate that cannot be sliced or
/// written, saying which.
async fn run_export_every_plate(
    ctrl: Rc<ViewportController>,
    slice: Rc<crate::slice_run::SliceRun>,
    panel: &SlicePanelBridge,
    format: PrinterFileFormat,
) {
    let bus = &panel.bus();
    let document = ctrl.document();
    let dialogs = ctrl.dialogs();
    let plates = ctrl.plates_in_use();
    if plates.is_empty() {
        return;
    }
    let mut dialog = dialogs
        .file_dialog()
        .set_title(ctr!("FileDialog", "Folder for the plates' printer files").to_string());
    if let Some(dir) = export_dialog_dir(bus) {
        dialog = dialog.set_directory(dir);
    }
    let Some(folder) = dialog.pick_folder().await.map(|h| h.path().to_path_buf()) else {
        return;
    };
    let back_to = document.plates().active();
    let mut written = Vec::new();
    for plate in plates {
        let name = document
            .plate_names()
            .get(plate as usize)
            .cloned()
            .unwrap_or_default();
        document.set_active_plate(plate);
        let (tx, rx) = oneshot::channel();
        slice.slice_then(move |outcome| {
            let _ = tx.send(outcome);
        });
        if rx.await.unwrap_or(crate::slice_run::PlateSliced::Failed)
            == crate::slice_run::PlateSliced::Failed
        {
            // The slice said why, or was cancelled.
            break;
        }
        let scene = ctrl.scene_of_plate(plate).map(|(scene, _)| scene);
        let job = match prepare_write_of(&document, scene, format) {
            Ok(job) => job,
            Err(err) => {
                show_export_failure(&dialogs, None, err);
                break;
            }
        };
        let named = template_name(panel, &document, true);
        let target = plate_file(&folder, named.as_deref(), &name, format);
        let previews = ctrl.print_file_previews(format);
        match write_job(
            &ctrl.export_progress(),
            job,
            target.clone(),
            format,
            previews,
        )
        .await
        {
            Ok(Ok(())) => written.push(target),
            Ok(Err(err)) => {
                show_export_failure(&dialogs, Some(&target), err);
                break;
            }
            Err(_closing) => return,
        }
    }
    document.set_active_plate(back_to);
    crate::breadcrumbs::note(&format!("export: every plate, {} file(s)", written.len()));
    if written.is_empty() {
        return;
    }
    remember_export_dir(bus, &folder);
    let listed: Vec<String> = written
        .iter()
        .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    let count = written.len();
    let shown = folder.display().to_string();
    dialogs.show_info(move || crate::error_dialog::InfoTexts {
        heading: ctr!("ExportDialog", "Plates exported"),
        message: ctr!(
            "ExportDialog",
            "Wrote {n} printer file to {}.",
            "Wrote {n} printer files to {}.",
            count,
            shown
        ),
        details: listed.join("\n").into(),
    });
}

fn show_export_failure(dialogs: &Rc<DialogManager>, target: Option<&Path>, err: ExportFailure) {
    let target = target.map(Path::to_path_buf);
    dialogs.show_error(move || export_failure_texts(target.as_deref(), &err));
}

/// The texts of the dialog that reports an export with no file written.
fn export_failure_texts(target: Option<&Path>, failure: &ExportFailure) -> ErrorTexts {
    ErrorTexts {
        heading: ctr!("ErrorDialog", "Cannot export for the printer"),
        context: target.map(|path| ctr!("ErrorDialog", "File: {}", path.display())),
        message: failure.to_string().into(),
        details: Default::default(),
    }
}

/// Asks for the file to write, seeded with the format's own extension.
async fn pick_printer_file_target(
    dialog: rfd::AsyncFileDialog,
    default_stem: Option<String>,
    format: PrinterFileFormat,
) -> Option<PathBuf> {
    let extension = format.extension();
    let mut dialog = dialog.add_filter(
        ctr!("FileDialog", "Printer files").to_string(),
        &[extension],
    );
    if let Some(stem) = default_stem {
        dialog = dialog.set_file_name(format!("{stem}.{extension}"));
    }
    dialog.save_file().await.map(|h| h.path().to_path_buf())
}

#[cfg(test)]
mod plate_file_tests {
    use super::*;

    #[test]
    fn a_plates_file_carries_the_projects_name_and_its_own() {
        let format = PrinterFileFormat::Goo(sc_sla_formats::GooVersion::V3_0);
        let path = plate_file(Path::new("out"), Some("minis - Plate 2"), "Plate 2", format);
        assert_eq!(
            path,
            Path::new("out").join(format!("minis - Plate 2.{}", format.extension()))
        );
        let bare = plate_file(Path::new("out"), None, "Esqueletos: grandes?", format);
        assert_eq!(
            bare.file_name().unwrap().to_string_lossy(),
            format!("Esqueletos- grandes-.{}", format.extension())
        );
        assert_eq!(file_stem_of("  ..  "), "plate");
    }
}

/// #729: the folder printer files go to is kept apart from the one models
/// come from, and the dialogs start there while it is on the disk.
#[cfg(test)]
mod export_dir_tests {
    use super::*;
    use crate::preferences_bus::PreferencesSnapshot;

    #[test]
    fn the_export_folder_is_remembered_apart_from_the_import_one() {
        let usb = tempfile::TempDir::new().unwrap();
        let models = PathBuf::from("/models");
        let bus = PreferencesBus::new(PreferencesSnapshot {
            last_open_dir: Some(models.clone()),
            ..PreferencesSnapshot::for_tests()
        });
        assert_eq!(export_dialog_dir(&bus), None, "nothing written yet");

        remember_export_dir(&bus, usb.path());
        assert_eq!(bus.snapshot().last_export_dir.as_deref(), Some(usb.path()));
        assert_eq!(bus.snapshot().last_open_dir, Some(models), "untouched");
        assert_eq!(export_dialog_dir(&bus).as_deref(), Some(usb.path()));

        // A stick taken out: the system picks.
        let gone = usb.path().to_path_buf();
        drop(usb);
        assert_eq!(export_dialog_dir(&bus), None);
        assert_eq!(
            bus.snapshot().last_export_dir,
            Some(gone),
            "kept for when it is back"
        );
    }
}

#[cfg(test)]
mod format_duration_tests {
    use super::format_duration;

    #[test]
    fn durations_read_in_the_largest_units() {
        assert_eq!(format_duration(22_320.0), "6 h 12 m");
        assert_eq!(format_duration(840.0), "14 m");
        assert_eq!(format_duration(45.4), "45 s");
        assert_eq!(format_duration(-3.0), "0 s");
    }
}

#[cfg(test)]
mod export_button_enabled_tests {
    use sc_print_primitives::{AaLevel, MaterialId, PrinterId};

    use super::*;
    use crate::scene_document::SceneRevision;

    fn params() -> SliceParams {
        SliceParams {
            printer: PrinterId::new("elegoo-mars-5").expect("valid id"),
            resin: MaterialId::new("generic-standard").expect("valid id"),
            first_layer_height: None,
            adaptive_layers: None,
            aa_level: AaLevel::Off,
            geometry: SceneRevision::from_top_edit_id(Some(3)),
            plate: 0,
            plate_key: None,
        }
    }

    #[test]
    fn a_held_slice_matching_the_selection_can_be_exported() {
        assert!(export_button_enabled(
            Some(&params()),
            Some(&params()),
            false,
            false,
            true,
        ));
    }

    #[test]
    fn a_printer_declaring_no_writable_format_blocks_the_export() {
        assert!(!export_button_enabled(
            Some(&params()),
            Some(&params()),
            false,
            false,
            false,
        ));
    }

    #[test]
    fn an_unsliced_scene_has_nothing_to_export() {
        assert!(!export_button_enabled(
            None,
            Some(&params()),
            false,
            false,
            true
        ));
    }

    #[test]
    fn without_a_printer_and_a_resin_there_is_nothing_to_compare_against() {
        assert!(!export_button_enabled(
            Some(&params()),
            None,
            false,
            false,
            true
        ));
    }

    #[test]
    fn a_resin_picked_since_the_slice_blocks_the_export() {
        let current = SliceParams {
            resin: MaterialId::new("generic-abs-like").expect("valid id"),
            ..params()
        };
        assert!(!export_button_enabled(
            Some(&params()),
            Some(&current),
            false,
            false,
            true,
        ));
    }

    #[test]
    fn a_scene_edited_since_the_slice_blocks_the_export() {
        assert!(!export_button_enabled(
            Some(&params()),
            Some(&params()),
            true,
            false,
            true,
        ));
    }

    #[test]
    fn a_profile_resolving_other_layer_values_blocks_the_export() {
        // A resin whose scale compensation was edited and saved since the
        // slice keeps its id: only the resolved values tell (#296).
        assert!(!export_button_enabled(
            Some(&params()),
            Some(&params()),
            false,
            true,
            true,
        ));
    }
}

#[cfg(test)]
mod export_job_tests {
    use sc_print_glue::PlateContours;
    use sc_print_primitives::{AaLevel, AdaptiveLayers, MaterialId, PositiveFiniteMm, PrinterId};
    use sc_print_profiles::MaterialProfile;
    use sc_sl1cer::contour::{ContourLayer, ContourStack};
    use sc_sl1cer::profile::LayerSchedule;

    use super::*;
    use crate::scene_document::SceneRevision;
    use crate::test_support::scenes::cube_scene;

    const PRINTER_TOML: &str = r#"
[identity]
id = "elegoo-mars-5"
manufacturer = "ELEGOO"
family = "Mars"
name = "Mars 5"
profile_version = "1.0.0"

[hardware]
build_volume = { x_mm = 143.43, y_mm = 89.6, z_mm = 150.0 }
pixel_resolution = { x = 4098, y = 2560 }
pixel_size_microns = { x = 35.0, y = 35.0 }
mirror = { x = true, y = false }

[capabilities]
output_formats = [{ format = "goo", version = "v3.0" }]
supports_grayscale = true
two_stage_lift = false
transition_layers = 5
has_camera = false

[constraints]
z_step_mm = 0.01
light_intensity_mw_per_cm2 = 5.0
"#;

    const MATERIAL_TOML: &str = r#"
[identity]
id = "testcorp-blu"
brand = "Siraya Tech"
family = "standard"
name = "Blu"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }

[per_printer."elegoo-mars-5"]
normal_exposure_sec = 2.5
bottom_exposure_sec = 30.0
bottom_layer_count = 8
lift_distance_mm = 5.0
lift_speed_mm_min = 120.0
retract_speed_mm_min = 150.0
"#;

    /// The same resin with its calibration for this printer removed, which is
    /// what every shipped resin looks like on a machine it was never measured
    /// on.
    const UNCALIBRATED_MATERIAL_TOML: &str = r#"
[identity]
id = "testcorp-blu"
brand = "Siraya Tech"
family = "standard"
name = "Blu"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }
"#;

    fn profiles(material_toml: &str) -> (PrinterProfile, EffectiveMaterial) {
        let printer: PrinterProfile = toml::from_str(PRINTER_TOML).expect("printer profile");
        let material: MaterialProfile = toml::from_str(material_toml).expect("material profile");
        (printer, EffectiveMaterial::from(material))
    }

    /// Returns the schedule this scene and these profiles derive, which is what
    /// a slice of them would have run under.
    fn derived_schedule(
        scene: &Scene,
        printer: &PrinterProfile,
        material: &EffectiveMaterial,
    ) -> LayerSchedule {
        let params = SlicingParams {
            layer_height_request: None,
            first_layer_height: None,
            aa_level: AaLevel::Off,
            adaptive: None,
        };
        schedule_for_selection(scene, printer, material, &params).expect("the cube schedules")
    }

    /// The values these profiles cut a slice's layers with.
    fn layer_values(printer: &PrinterProfile, material: &EffectiveMaterial) -> LayerValues {
        LayerValues::resolve(printer, material, None).expect("the layer height resolves")
    }

    /// The same resin as `MATERIAL_TOML`, with `from` replaced by `to`: a
    /// resin edited in place, under the same id.
    fn edited(from: &str, to: &str) -> String {
        assert!(MATERIAL_TOML.contains(from), "{from}");
        MATERIAL_TOML.replace(from, to)
    }

    fn held_slice(schedule: LayerSchedule, layers: Option<LayerValues>) -> SliceResult {
        let stack: Vec<ContourLayer> = (0..schedule.total_layers())
            .map(|_| ContourLayer::new(0.05, vec![]))
            .collect();
        SliceResult {
            contours: PlateContours::new(ContourStack::new_unchecked(stack), schedule)
                .expect("1 layer for each scheduled layer"),
            token: String::new(),
            params: SliceParams {
                printer: PrinterId::new("elegoo-mars-5").expect("valid id"),
                resin: MaterialId::new("testcorp-blu").expect("valid id"),
                first_layer_height: None,
                adaptive_layers: None,
                aa_level: AaLevel::Off,
                geometry: SceneRevision::from_top_edit_id(None),
                plate: 0,
                plate_key: None,
            },
            layers,
        }
    }

    #[test]
    fn a_held_slice_its_profiles_still_give_prepares_a_job() {
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = cube_scene();
        let held = held_slice(
            derived_schedule(&scene, &printer, &material),
            Some(layer_values(&printer, &material)),
        );

        let job = export_job(held, &scene, &printer, &material).expect("the export prepares");

        assert_eq!(job.config().printer.identity.name.as_str(), "Mars 5");
    }

    #[test]
    fn a_resin_whose_scale_compensation_was_edited_since_the_slice_is_refused() {
        // 1 % in X and Y moves no layer boundary, so the schedule alone
        // cannot tell (#280).
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = cube_scene();
        let held = held_slice(
            derived_schedule(&scene, &printer, &material),
            Some(layer_values(&printer, &material)),
        );
        let (printer, edited) = profiles(&edited(
            "scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }",
            "scale_compensation_pct = { x = 1.0, y = 1.0, z = 0.0 }",
        ));

        let err = export_job(held, &scene, &printer, &edited)
            .expect_err("layers cut at the old scale cannot be written");

        assert!(matches!(err, ExportFailure::Stale), "{err}");
    }

    #[test]
    fn a_resin_edit_that_does_not_reach_the_layers_keeps_the_slice_exportable() {
        // Exposures are read at export time; the layers stay as they were cut.
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = cube_scene();
        let held = held_slice(
            derived_schedule(&scene, &printer, &material),
            Some(layer_values(&printer, &material)),
        );
        let (printer, edited) = profiles(&edited(
            "normal_exposure_sec = 2.5",
            "normal_exposure_sec = 3.1",
        ));

        export_job(held, &scene, &printer, &edited).expect("the export prepares");
    }

    #[test]
    fn a_slice_whose_layer_values_are_unknown_is_refused() {
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = cube_scene();
        let held = held_slice(derived_schedule(&scene, &printer, &material), None);

        let err = export_job(held, &scene, &printer, &material)
            .expect_err("a slice that cannot be shown current is not written");

        assert!(matches!(err, ExportFailure::Stale), "{err}");
    }

    #[test]
    fn layer_values_match_the_schedule_a_slice_runs_on() {
        // A thicker first layer off the 0.01 mm z step snaps onto it, as
        // `slice_plate` snaps it.
        let (printer, material) = profiles(MATERIAL_TOML);
        let first = PositiveFiniteMm::new(0.123).expect("valid length");
        let params = SlicingParams {
            layer_height_request: None,
            first_layer_height: Some(first),
            aa_level: AaLevel::Off,
            adaptive: None,
        };
        let schedule = schedule_for_selection(&cube_scene(), &printer, &material, &params)
            .expect("the cube schedules");
        let LayerSchedule::Uniform(uniform) = schedule else {
            panic!("no adaptive layers were asked for")
        };

        let values =
            LayerValues::resolve(&printer, &material, Some(first)).expect("the values resolve");

        assert_eq!(values.layer_height, uniform.layer_height());
        assert_eq!(values.first_layer_height, uniform.first_layer_height());
        assert_ne!(values.first_layer_height, first);
    }

    #[test]
    fn a_layer_height_or_scale_edit_changes_the_layer_values() {
        let (printer, material) = profiles(MATERIAL_TOML);
        let before = layer_values(&printer, &material);
        let (_, thicker) = profiles(&edited(
            "target_layer_height_mm = 0.05",
            "target_layer_height_mm = 0.1",
        ));
        let (_, scaled) = profiles(&edited(
            "scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }",
            "scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.5 }",
        ));
        let (_, exposed) = profiles(&edited(
            "bottom_exposure_sec = 30.0",
            "bottom_exposure_sec = 25.0",
        ));

        assert_ne!(layer_values(&printer, &thicker), before);
        assert_ne!(layer_values(&printer, &scaled), before);
        assert_eq!(layer_values(&printer, &exposed), before);
    }

    #[test]
    fn a_slice_whose_schedule_no_longer_matches_is_refused() {
        // A layer height the profiles no longer produce stands in for a profile
        // edited between the slice and the export.
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = cube_scene();
        let stale = LayerSchedule::uniform(0.1, 0.1, 5).expect("a positive, non-empty schedule");

        let err = export_job(held_slice(stale, None), &scene, &printer, &material)
            .expect_err("a mismatched schedule cannot be written");

        assert!(matches!(err, ExportFailure::Stale), "{err}");
    }

    #[test]
    fn a_resin_without_print_calibration_cannot_be_written() {
        // The same pairing slices geometry: a printer file also needs the
        // exposures, which this resin carries for no printer.
        let (printer, material) = profiles(UNCALIBRATED_MATERIAL_TOML);
        let scene = cube_scene();
        let held = held_slice(
            derived_schedule(&scene, &printer, &material),
            Some(layer_values(&printer, &material)),
        );

        let err = export_job(held, &scene, &printer, &material)
            .expect_err("an unresolvable configuration cannot be written");

        assert!(matches!(err, ExportFailure::Resolve(_)), "{err}");
    }

    /// A 4 mm cube standing on the plate: upright walls and a flat top.
    fn standing_cube() -> Scene {
        use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
        use sc_scene::node::LeafPayload;

        let place = AffineTransform3D::from_translation([0.0, 0.0, 2.0])
            .compose(&AffineTransform3D::from_uniform_scale(4.0));
        let mut scene = Scene::new();
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Affine(place),
                LeafPayload::Mesh(std::sync::Arc::new(sc_mesh_fixtures::unit_cube_mesh())),
            )
            .expect("inline-mesh leaf");
        scene.add_root(leaf).expect("fresh leaf becomes a root");
        scene
    }

    fn adaptive() -> AdaptiveLayers {
        AdaptiveLayers::new(
            PositiveFiniteMm::new(0.03).expect("a length"),
            PositiveFiniteMm::new(0.1).expect("a length"),
        )
    }

    /// The scene sliced as the Slice tab slices it, held with the inputs it
    /// ran with.
    fn sliced(
        scene: &Scene,
        printer: &PrinterProfile,
        material: &EffectiveMaterial,
        adaptive_layers: Option<AdaptiveLayers>,
    ) -> SliceResult {
        let params = SlicingParams {
            layer_height_request: None,
            first_layer_height: None,
            aa_level: AaLevel::Off,
            adaptive: adaptive_layers,
        };
        let run = sc_print_glue::slice_plate(
            scene,
            printer,
            material,
            &params,
            &sc_print_glue::SupportOwners::new(),
            &sc_sl1cer::CancelToken::new(),
            |_| {},
        )
        .expect("the cube slices");
        let sc_print_glue::SliceRun::Completed(plate) = run else {
            panic!("an uncancelled run completes");
        };
        let mut held = held_slice(
            LayerSchedule::uniform(0.05, 0.05, 1).expect("a schedule"),
            Some(layer_values(printer, material)),
        );
        held.contours = plate.merge().expect("one run merges");
        held.params.adaptive_layers = adaptive_layers;
        held
    }

    #[test]
    fn an_adaptive_slice_exports_and_estimates_on_the_schedule_it_was_cut_on() {
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = standing_cube();
        let held = sliced(&scene, &printer, &material, Some(adaptive()));
        let schedule = held.contours.schedule().clone();
        assert!(!schedule.is_uniform());
        let tops: Vec<f64> = schedule.iter_slab_tops().collect();

        let job = export_job(held, &scene, &printer, &material).expect("the export prepares");

        let program = job.program();
        let written: Vec<f64> = program
            .layers
            .iter()
            .map(|layer| layer.slab_top_mm.value())
            .collect();
        assert_eq!(written, tops);
        assert!(program.varies_layer_height());
        // What the panel shows: the time adds up from the layers, and the resin
        // is the 4 mm cube, each layer at its own height.
        let times: f64 = sc_print_glue::layer_times_sec(program).iter().sum();
        assert!((times - program.print_time_sec.value()).abs() < 1e-6);
        assert!(
            (program.volume_mm3.value() - 64.0).abs() < 1.5,
            "{}",
            program.volume_mm3.value()
        );
    }

    #[test]
    fn a_uniform_slice_is_stale_once_adaptive_layers_are_asked_for() {
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = standing_cube();
        let mut held = sliced(&scene, &printer, &material, None);
        held.params.adaptive_layers = Some(adaptive());

        let err = export_job(held, &scene, &printer, &material).expect_err("cut uniform");

        assert!(matches!(err, ExportFailure::Stale), "{err}");
    }

    #[test]
    fn an_adaptive_slice_is_stale_once_adaptive_layers_are_off() {
        let (printer, material) = profiles(MATERIAL_TOML);
        let scene = standing_cube();
        let mut held = sliced(&scene, &printer, &material, Some(adaptive()));
        held.params.adaptive_layers = None;

        let err = export_job(held, &scene, &printer, &material).expect_err("cut adaptive");

        assert!(matches!(err, ExportFailure::Stale), "{err}");
    }
}

#[cfg(test)]
mod export_failure_tests {
    use sc_print_glue::SlabTopOutOfRange;
    use sc_print_primitives::PositiveFiniteMm;

    use super::*;

    fn mm(value: f64) -> PositiveFiniteMm {
        PositiveFiniteMm::new(value).expect("test lengths are positive finite")
    }

    #[test]
    fn a_layer_grid_the_configuration_refuses_reads_as_a_stale_slice() {
        let mismatch = UnexportableSlice::LayerHeightMismatch {
            sliced: mm(0.1),
            resolved: mm(0.05),
        };
        let off_step = UnexportableSlice::FirstLayerOffZStep {
            first_layer: mm(0.057),
            nearest: mm(0.06),
        };

        assert!(matches!(
            ExportFailure::from(mismatch),
            ExportFailure::Stale
        ));
        assert!(matches!(
            ExportFailure::from(off_step),
            ExportFailure::Stale
        ));
    }

    #[test]
    fn a_program_failure_keeps_its_cause() {
        let cause = UnprojectablePrint::SlabTop(SlabTopOutOfRange {
            layer_index: 1,
            z_mm: f64::INFINITY,
        });

        let failure = ExportFailure::from(UnexportableSlice::Program(cause.clone()));

        assert!(
            matches!(&failure, ExportFailure::Program(err) if *err == cause),
            "{failure}"
        );
    }
}

#[cfg(test)]
mod export_failure_text_tests {
    use sc_print_glue::SlabTopOutOfRange;
    use sc_print_profiles::ResolvedField;

    use super::*;

    #[test]
    fn a_missing_or_stale_slice_says_what_to_do() {
        assert_eq!(
            ExportFailure::NoSlice.to_string(),
            "Nothing has been sliced yet, so there is nothing to write."
        );
        assert_eq!(
            ExportFailure::Stale.to_string(),
            "The held slice is out of date and no longer describes this plate. Slice it again \
             before exporting."
        );
    }

    #[test]
    fn a_failed_preparation_shows_the_slice_failure() {
        assert_eq!(
            ExportFailure::Prepare(Box::new(SliceFailure::EmptySceneGeometry)).to_string(),
            "The scene has no geometry to slice."
        );
    }

    #[test]
    fn failures_after_the_slice_name_the_step_that_failed() {
        assert_eq!(
            ExportFailure::Resolve(ResolveError::MissingRequiredField {
                field: ResolvedField::LayerHeightMm,
            })
            .to_string(),
            "Could not resolve the print configuration: required field 'layer_height_mm' has \
             no value after all resolution layers"
        );
        assert_eq!(
            ExportFailure::Program(UnprojectablePrint::SlabTop(SlabTopOutOfRange {
                layer_index: 1,
                z_mm: f64::INFINITY,
            }))
            .to_string(),
            "Cannot describe this print to the machine: layer 1 sits at z = inf mm, which is \
             not a positive finite height"
        );
        assert_eq!(
            ExportFailure::Write(WriterError::OutputPathInvalid {
                reason: "no file name".to_string(),
            })
            .to_string(),
            "Could not write the printer file: output path is invalid: no file name"
        );
        assert_eq!(
            ExportFailure::Panicked("boom".to_string()).to_string(),
            "The writer panicked: boom"
        );
    }
}

#[cfg(test)]
mod dialog_text_tests {
    use super::*;

    #[test]
    fn a_failure_before_the_file_dialog_names_no_file() {
        let texts = export_failure_texts(None, &ExportFailure::NoSlice);
        assert_eq!(texts.heading, "Cannot export for the printer");
        assert_eq!(texts.context, None);
        assert_eq!(
            texts.message,
            "Nothing has been sliced yet, so there is nothing to write."
        );
        assert_eq!(texts.details, "");
    }

    #[test]
    fn a_failure_after_the_file_dialog_names_the_file() {
        let failure = ExportFailure::Panicked("boom".to_string());
        let texts = export_failure_texts(Some(Path::new("/tmp/plate.ctb")), &failure);
        assert_eq!(texts.heading, "Cannot export for the printer");
        assert_eq!(texts.context.as_deref(), Some("File: /tmp/plate.ctb"));
        assert_eq!(texts.message, "The writer panicked: boom");
        assert_eq!(texts.details, "");
    }
}

#[cfg(test)]
mod prepare_export_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
    use sc_mesh_fixtures::unit_cube_mesh;
    use sc_print_glue::PlateContours;
    use sc_print_primitives::{AaLevel, MaterialId, PrinterId};
    use sc_scene::LeafPayload;
    use sc_sl1cer::contour::{ContourLayer, ContourStack};
    use sc_sl1cer::profile::LayerSchedule;

    use super::*;
    use crate::scene_document::SceneEdit;

    fn cube_document() -> Rc<SceneDocument> {
        let mut scene = Scene::new();
        let root = scene.add_group(None, Transform3D::Identity);
        scene.add_root(root).expect("group root");
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(unit_cube_mesh())),
            )
            .expect("inline-mesh leaf");
        scene.add_child(root, leaf).expect("attach leaf");

        let document = SceneDocument::new();
        document.install_graph(scene, PathBuf::from("/tmp/export_print_file_fixture.stl"));
        document
    }

    fn hold_a_slice(document: &SceneDocument) {
        document.set_slice_result(SliceResult {
            contours: PlateContours::new(
                ContourStack::new_unchecked(vec![ContourLayer::new(0.05, vec![])]),
                LayerSchedule::uniform(0.05, 0.05, 1).expect("a one-layer schedule"),
            )
            .expect("1 layer for a 1-layer schedule"),
            token: String::new(),
            params: SliceParams {
                printer: PrinterId::new("elegoo-mars-5").expect("valid id"),
                resin: MaterialId::new("testcorp-blu").expect("valid id"),
                first_layer_height: None,
                adaptive_layers: None,
                aa_level: AaLevel::Off,
                geometry: document.scene_revision(),
                plate: 0,
                plate_key: None,
            },
            layers: None,
        });
    }

    #[test]
    fn an_unsliced_document_has_nothing_to_export() {
        let document = cube_document();

        let err = prepare_export(&document).expect_err("nothing is held");

        assert!(matches!(err, ExportFailure::NoSlice), "{err}");
    }

    #[test]
    fn a_scene_edited_since_the_slice_is_refused_before_any_profile_is_read() {
        let document = cube_document();
        hold_a_slice(&document);
        let node_id = document
            .with_scene(|spatial| spatial.leaf_id_at_index(0))
            .flatten()
            .expect("the fixture has one leaf");
        let edit = SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: Transform3D::Affine(AffineTransform3D::from_translation([1.0, 0.0, 0.0])),
        };
        document.apply_edit(edit.clone()).expect("the edit applies");
        document.push_edit(edit);

        let err = prepare_export(&document).expect_err("the plate moved under the slice");

        assert!(matches!(err, ExportFailure::Stale), "{err}");
    }
}
