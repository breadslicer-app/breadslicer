/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Background load of a scene file. `start_load_with_ticket` runs on the UI
//! thread: it checks the file size, takes the window's GPU device, starts the
//! progress panel and spawns the worker. The worker turns the file into a
//! ready-to-install `PreparedScene` and deposits it into the `LoadTicket`; a
//! panic in the worker becomes an error deposit.
//!
//! The worker touches no Slint callback and no Rc-owned state, and relies on
//! `LoadTicket`'s RAII Drop to release the UI gate even if it panics before it
//! reaches `deposit`.

use std::any::Any;
use std::fmt;
use std::path::{Path, PathBuf};

use sc_mesh_formats::DEFAULT_MAX_MESH_FILE_SIZE_BYTES;
use sc_mesh_formats::messages::LoadMeshWarning;
use sc_mesh_spatial::SceneSpatial;
use sc_print_glue::place_on_plate;
use sc_print_profiles::ProfileLibraries;
use sc_project_formats::{
    LoadSceneError, LoadedContent, LoadedScene, PersistedSlices, ProfileRefWarning, ProjectContent,
    ProjectPayload, ReadProjectWarning, SUPPORTED_SCENE_FILE_EXTENSIONS,
    is_supported_scene_file_extension, load_scene,
};
use sc_scene::Scene;
use slint::wgpu_30::wgpu;

use crate::build_volume::BuildVolume;
use crate::graphics_status::GraphicsUnavailable;
use crate::hollow_persist::{RestoredHollows, restore_hollows};
use crate::i18n::ctr;
use crate::load_progress::{LoadPhase, LoadProgressSink};
use crate::mesh_health::scene_mesh_verdicts;
use crate::mesh_render::{DeviceLoss, GpuScene};
use crate::project_profiles::profile_ref_warnings;
use crate::reloaded_slices::revalidate_persisted_slices;
use crate::scene_loader::{LoadTicket, PreparedScene, SceneLoader};
use crate::support_persist::{RestoredSupports, restore_supports};

pub(crate) const MAX_MESH_FILE_SIZE_BYTES: u64 = DEFAULT_MAX_MESH_FILE_SIZE_BYTES;
pub(crate) const MAX_MESH_FILE_SIZE_MIB: u64 = MAX_MESH_FILE_SIZE_BYTES / (1024 * 1024);

/// A scene file over the size ceiling, refused before it is read. Its text is
/// in the language in force each time it is formatted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileTooLarge {
    /// The size of the file, in whole MiB.
    pub(crate) size_mib: u64,
}

impl fmt::Display for FileTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&ctr!(
            "ErrorDialog",
            "File is {} MiB, which exceeds the {} MiB limit.",
            self.size_mib,
            MAX_MESH_FILE_SIZE_MIB
        ))
    }
}

impl std::error::Error for FileTooLarge {}

pub(crate) const SUPPORTED_MESH_EXTENSIONS: &[&str] = SUPPORTED_SCENE_FILE_EXTENSIONS;

/// Returns whether `path`'s extension is in [`SUPPORTED_MESH_EXTENSIONS`],
/// matching case-insensitively.
#[inline]
pub(crate) fn is_supported_mesh_extension(path: &Path) -> bool {
    is_supported_scene_file_extension(path)
}

/// Returns whether `path` names a project (`.bread`, or a Lychee scene, #698):
/// a whole scene, which opens in place of the window's, where a model joins it
/// (#384).
pub(crate) fn is_project(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bread"))
        || sc_project_formats::is_lys(path)
}

/// Checks the file at `path` against the size ceiling. Returns a
/// [`FileTooLarge`] error if the file is over the limit; `Ok(())` otherwise. A
/// `metadata()` failure falls through as `Ok(())`: the worker will hit the same
/// problem when it opens the file and surface a more specific error from the
/// parser.
pub(crate) fn check_file_size(path: &Path) -> anyhow::Result<()> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(());
    };
    if meta.len() <= MAX_MESH_FILE_SIZE_BYTES {
        return Ok(());
    }
    Err(FileTooLarge {
        size_mib: meta.len() / (1024 * 1024),
    }
    .into())
}

/// What to do with a path the user asked to open, given whether the window has
/// a graphics device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LoadDispatch {
    /// A device is available: hand the path to the loader now.
    Start,
    /// No device yet, but one may still arrive. The path is parked, and it
    /// opens by itself once the viewport starts.
    Queue,
    /// No device, and none is coming: parking the path would swallow the
    /// request for the rest of the session, so the user is told why.
    Report(GraphicsUnavailable),
}

/// Routes a picked path against the graphics state, as reported by
/// [`crate::scene_loader::SceneLoader::graphics_unavailable`].
///
/// Every way of opening a file goes through this, so a window that has not
/// painted yet behaves the same whether the path came from the menu, from argv,
/// or from a drop.
pub(crate) fn decide_load_dispatch(unavailable: Option<GraphicsUnavailable>) -> LoadDispatch {
    match unavailable {
        None => LoadDispatch::Start,
        Some(reason) if reason.may_still_arrive() => LoadDispatch::Queue,
        Some(reason) => LoadDispatch::Report(reason),
    }
}

/// The extension of `path`, lowercased, for the events: never its name.
pub(crate) fn extension_of(path: &Path) -> String {
    path.extension().and_then(|ext| ext.to_str()).map_or_else(
        || "(no extension)".to_owned(),
        |ext| format!(".{}", ext.to_ascii_lowercase()),
    )
}

/// Starts the load of a picked path on the background worker, after it checks
/// the file size and takes the window's GPU device. Each bailout deposits an
/// error against the ticket, so the UI sees a single load completion event.
///
/// The worker drops a file without readable project data onto the plate of
/// `build_volume`, so a later change of the window's volume does not move a
/// load in flight.
pub(crate) fn start_load_with_ticket(
    ticket: LoadTicket,
    path: PathBuf,
    loader: &SceneLoader,
    build_volume: BuildVolume,
) {
    crate::breadcrumbs::started("load");
    crate::breadcrumbs::note(&format!("load: a {} file", extension_of(&path)));
    if let Err(err) = check_file_size(&path) {
        ticket.deposit(path, Err(err));
        return;
    }
    let Some((device, device_token, _queue)) = loader.gpu_snapshot() else {
        // RenderingSetup hasn't fired (or a teardown cleared the slot between
        // ticket acquisition and now). `begin_load` does not gate on this; bail
        // with the loader's own account of why there is no device, so the
        // dialog says something the user can act on.
        let reason = loader
            .graphics_unavailable()
            .unwrap_or(GraphicsUnavailable::AwaitingSetup);
        ticket.deposit(path, Err(anyhow::Error::new(reason)));
        return;
    };
    let sink = loader.progress_sink();
    // Rearms the progress cell, shows the panel, and starts the UI poll; placed
    // after the bailouts above so error deposits never flash the panel.
    loader.begin_progress_ui();
    spawn_load(
        ticket,
        path,
        device,
        device_token,
        loader.device_loss(),
        build_volume.volume(),
        sink,
    );
}

/// Reads the file at `path`, reporting parse-phase progress through `sink`.
pub(crate) fn parse_source(
    path: &Path,
    sink: &LoadProgressSink,
) -> Result<LoadedScene, LoadSceneError> {
    load_scene(path, Some(MAX_MESH_FILE_SIZE_BYTES), |p| {
        sink.set(LoadPhase::Parse, p.done_bytes, p.total_bytes)
    })
}

/// Prepares the file at `path` on a worker thread and deposits the outcome via
/// `ticket`. A panic in the worker is deposited as an error, like any other
/// load failure.
pub(crate) fn spawn_load(
    ticket: LoadTicket,
    path: PathBuf,
    device: wgpu::Device,
    device_token: crate::mesh_render::DeviceToken,
    device_loss: DeviceLoss,
    build_volume: sc_print_primitives::BuildVolume,
    sink: LoadProgressSink,
) {
    std::thread::spawn(move || {
        let result = guard_worker(|| {
            prepare_scene(
                &path,
                &sink,
                build_volume,
                &device,
                device_token,
                &device_loss,
            )
        });
        ticket.deposit(path, result);
    });
}

/// Builds the scene that a window installs from the file at `path`. A file
/// without readable project data is dropped onto the plate of `build_volume`,
/// and the scene is uploaded to `device`. Each phase reports its progress
/// through `sink`.
fn prepare_scene(
    path: &Path,
    sink: &LoadProgressSink,
    build_volume: sc_print_primitives::BuildVolume,
    device: &wgpu::Device,
    device_token: crate::mesh_render::DeviceToken,
    device_loss: &DeviceLoss,
) -> anyhow::Result<PreparedScene> {
    let opened = opened_scene(parse_source(path, sink)?, path, build_volume)?;
    finish_scene(opened, path, sink, device, device_token, device_loss)
}

/// The scene a window opens on, as read from its file and before it is
/// checked, primed and uploaded: what models opened with it join (#391).
pub(crate) struct OpenedScene {
    pub(crate) scene: Scene,
    project_payload: Option<ProjectPayload>,
    warnings: Vec<LoadMeshWarning>,
    project_warnings: Vec<ReadProjectWarning>,
    profile_warnings: Vec<ProfileRefWarning>,
    persisted_slices: Option<PersistedSlices>,
    restored_supports: RestoredSupports,
    restored_hollows: RestoredHollows,
}

/// Turns what was read from a file into the scene a window opens on. A file
/// without readable project data is dropped onto the plate of
/// `build_volume`, its lone model named after `path` when the file names
/// none; a project keeps its placement and its supports and hollows are
/// restored.
pub(crate) fn opened_scene(
    loaded: LoadedScene,
    path: &Path,
    build_volume: sc_print_primitives::BuildVolume,
) -> anyhow::Result<OpenedScene> {
    let LoadedScene {
        content,
        mesh_warnings,
        mut project_warnings,
    } = loaded;
    let mut restored_supports = RestoredSupports::default();
    let mut restored_hollows = RestoredHollows::default();
    let (scene, project_payload, profile_warnings, persisted_slices) = match content {
        LoadedContent::Mesh(mut scene) => {
            // Drop the scene onto the build plate before the GPU upload and
            // cache priming run on it, so both observe the placed world
            // coordinates.
            place_on_plate(&mut scene, &build_volume)?;
            // Its models are named after the file, as an import names them.
            crate::model_import::name_models_after_file(&mut scene, path);
            (scene, None, Vec::new(), None)
        }
        LoadedContent::Project(ProjectContent {
            mut scene,
            mut payload,
            persisted_slices,
            supports,
            hollows,
            foreign,
        }) => {
            // A scene from another slicer (#698): its profiles by name, and
            // each model onto its plate.
            if let Some(foreign) = foreign {
                let catalog = crate::profile_catalog::ProfileCatalog::from_libraries(
                    &ProfileLibraries::platform_default(),
                );
                if let Some(note) =
                    settle_foreign(&mut scene, &mut payload, &foreign, &catalog, build_volume)
                {
                    project_warnings.push(note);
                }
                // Its hollowing and supports, made again by our engines
                // (#699, #700) once each model stands where it prints.
                if foreign.has_work() {
                    let request = sc_geom::supports::SupportRequest {
                        settings: crate::support_run::load_saved_options(),
                        ..Default::default()
                    };
                    let built = crate::foreign_build::build_foreign(&mut scene, &foreign, &request);
                    restored_supports = built.supports;
                    restored_hollows = built.hollows;
                    project_warnings.extend(built.note);
                }
            }
            // Supports kept as data (a `.bread`) are redrawn into their empty
            // leaves before the scene is checked, primed and uploaded.
            if !supports.is_empty() {
                restored_supports = restore_supports(&mut scene, supports);
            }
            // The models hollowed in the Hollow tab, by the mesh their leaf
            // shows (#161).
            if !hollows.is_empty() {
                restored_hollows = restore_hollows(&scene, hollows);
            }
            // A project's placement is part of its saved content, so it reopens
            // as saved. Classify its profile references against the installed
            // libraries here on the worker: the checks probe the filesystem.
            let profile_warnings =
                profile_ref_warnings(&payload, &ProfileLibraries::platform_default());
            (scene, Some(payload), profile_warnings, persisted_slices)
        }
    };
    Ok(OpenedScene {
        scene,
        project_payload,
        warnings: mesh_warnings,
        project_warnings,
        profile_warnings,
        persisted_slices,
        restored_supports,
        restored_hollows,
    })
}

impl OpenedScene {
    /// The scene, with its spatial index; the project data it carried; and
    /// its supports and hollows as they came back: what a project added to
    /// another scene brings (`--add`).
    pub(crate) fn into_parts(
        self,
    ) -> (
        SceneSpatial,
        Option<ProjectPayload>,
        RestoredSupports,
        RestoredHollows,
    ) {
        (
            SceneSpatial::from_graph(self.scene),
            self.project_payload,
            self.restored_supports,
            self.restored_hollows,
        )
    }
}

#[cfg(test)]
impl OpenedScene {
    /// What the scene's supports and hollows came back as, and its notes.
    pub(crate) fn built_for_tests(
        &self,
    ) -> (&RestoredSupports, &RestoredHollows, &[ReadProjectWarning]) {
        (
            &self.restored_supports,
            &self.restored_hollows,
            &self.project_warnings,
        )
    }
}

/// A name as the catalogues compare it: lower case, its words one space apart.
fn plain(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Settles what a scene from another slicer (#698) leaves to the app: the
/// printer and resin it names, picked from `catalog` when one matches by
/// name, and each model moved onto its plate, laid out as the printer's
/// plates are. A note when a profile it names matches none of ours.
pub(crate) fn settle_foreign(
    scene: &mut Scene,
    payload: &mut ProjectPayload,
    foreign: &sc_project_formats::ForeignScene,
    catalog: &crate::profile_catalog::ProfileCatalog,
    build_volume: sc_print_primitives::BuildVolume,
) -> Option<ReadProjectWarning> {
    let printer = foreign.printer.as_ref().and_then(|name| {
        let wanted = plain(name);
        catalog.printers().iter().find(|p| {
            plain(&format!("{} {}", p.manufacturer, p.name)) == wanted || plain(&p.name) == wanted
        })
    });
    let resin = foreign.resin.as_ref().and_then(|(brand, name)| {
        let (brand, name) = (plain(brand), plain(name));
        catalog
            .materials()
            .iter()
            .find(|m| plain(&m.brand) == brand && plain(&m.name) == name)
    });
    payload.printer = printer.map(|p| p.id.clone());
    payload.resin = resin.map(|m| m.id.clone());
    let volume = printer.map_or(build_volume, |p| p.build_volume);
    for (row, root) in scene.roots().to_vec().into_iter().enumerate() {
        let plate = foreign.plates.get(row).copied().unwrap_or(0);
        if plate == 0 {
            continue;
        }
        let at = crate::plates::offset(&BuildVolume::from(volume), plate);
        let shift = sc_mesh_core::transform::Transform3D::Affine(
            sc_mesh_core::transform::AffineTransform3D::from_translation([
                f64::from(at.x),
                f64::from(at.y),
                0.0,
            ]),
        );
        if let Some(node) = scene.node(root) {
            let moved = shift.compose(&node.local_transform);
            let _ = scene.set_local_transform(root, moved);
        }
    }
    let printer_missing = foreign.printer.clone().filter(|_| printer.is_none());
    let resin_missing = foreign
        .resin
        .as_ref()
        .filter(|_| resin.is_none())
        // A resin with no name of its own is no resin to look for.
        .filter(|(brand, name)| plain(name) != "default" || plain(brand) != "default")
        .map(|(brand, name)| format!("{brand} {name}").trim().to_owned());
    (printer_missing.is_some() || resin_missing.is_some()).then_some(
        ReadProjectWarning::ProfileNotFound {
            printer: printer_missing,
            resin: resin_missing,
        },
    )
}

/// Checks, primes and uploads the scene `opened`, read from `path`, for the
/// window to install. Each phase reports its progress through `sink`.
pub(crate) fn finish_scene(
    opened: OpenedScene,
    path: &Path,
    sink: &LoadProgressSink,
    device: &wgpu::Device,
    device_token: crate::mesh_render::DeviceToken,
    device_loss: &DeviceLoss,
) -> anyhow::Result<PreparedScene> {
    let OpenedScene {
        scene,
        project_payload,
        warnings,
        project_warnings,
        profile_warnings,
        persisted_slices,
        restored_supports,
        restored_hollows,
    } = opened;
    // Revalidate the persisted slices against the reopened scene on the
    // worker: resolving the profiles and recomputing the geometry fingerprint
    // both stay off the event loop. Stale or unresolvable slices drop here,
    // and the scene opens slice-less.
    let reloaded_slices = project_payload
        .as_ref()
        .zip(persisted_slices)
        .and_then(|(payload, slices)| revalidate_persisted_slices(payload, &scene, slices));
    // Validate every mesh (faces + manifold) on the worker so the UI thread
    // receives a ready health verdict; the initial workspace section is derived
    // from it. Placement changes only transforms, so the verdict is the same
    // whether or not the scene was placed above.
    let mesh_verdicts = scene_mesh_verdicts(&scene);
    // Eager priming: build the per-mesh spatial caches on this worker thread,
    // so the UI thread receives a fully-primed `SceneSpatial` and the first
    // picker click / gizmo attachment doesn't pay the build cost synchronously.
    let spatial = SceneSpatial::primed_graph_with_progress(scene, |p| {
        sink.set(LoadPhase::Priming, p.primed_triangles, p.total_triangles)
    });
    let gpu_scene =
        GpuScene::build_with_progress(device, device_token, spatial.graph(), device_loss, |p| {
            sink.set(
                LoadPhase::GpuUpload,
                p.processed_triangles,
                p.total_triangles,
            )
        })?;
    Ok(PreparedScene {
        spatial,
        gpu_scene,
        warnings,
        project_payload,
        project_warnings,
        profile_warnings,
        reloaded_slices,
        source_path: path.to_path_buf(),
        mesh_verdicts,
        restored_supports,
        restored_hollows,
        joined: Default::default(),
    })
}

/// A panic of the load worker, with its message. Its text is in the language in
/// force each time it is formatted.
#[derive(Debug)]
pub(crate) struct LoaderPanicked {
    message: String,
}

impl fmt::Display for LoaderPanicked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&ctr!(
            "ErrorDialog",
            "The mesh loader panicked: {}",
            self.message
        ))
    }
}

impl std::error::Error for LoaderPanicked {}

/// Runs `body`, turning a panic into an error that carries the panic message.
pub(crate) fn guard_worker<T>(body: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
        Ok(result) => result,
        Err(payload) => Err(anyhow::Error::new(LoaderPanicked {
            message: panic_message(&payload),
        })),
    }
}

pub(crate) fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(e) =
        payload.downcast_ref::<Box<dyn std::error::Error + Send + Sync + 'static>>()
    {
        e.to_string()
    } else if let Some(e) = payload.downcast_ref::<Box<dyn std::error::Error + Send + 'static>>() {
        e.to_string()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod is_supported_mesh_extension_tests {
    use super::*;

    #[test]
    fn supported_lowercase_extensions_are_accepted() {
        for ext in SUPPORTED_MESH_EXTENSIONS {
            let path = PathBuf::from(format!("/tmp/model.{ext}"));
            assert!(
                is_supported_mesh_extension(&path),
                "{ext} should be supported"
            );
        }
    }

    #[test]
    fn supported_uppercase_extensions_are_accepted() {
        // Windows file systems are case-insensitive; `.STL` files are common in
        // the wild.
        let path = PathBuf::from("/tmp/model.STL");
        assert!(is_supported_mesh_extension(&path));
        let path = PathBuf::from("/tmp/model.Obj");
        assert!(is_supported_mesh_extension(&path));
    }

    #[test]
    fn unsupported_extensions_are_rejected() {
        for ext in ["png", "txt", "ply", "amf"] {
            let path = PathBuf::from(format!("/tmp/model.{ext}"));
            assert!(
                !is_supported_mesh_extension(&path),
                "{ext} should be rejected"
            );
        }
    }

    #[test]
    fn missing_extension_is_rejected() {
        assert!(!is_supported_mesh_extension(Path::new("/tmp/no-extension")));
    }

    #[test]
    fn directory_path_with_trailing_slash_is_rejected() {
        // `Path::extension` returns `None` for paths whose final component has
        // no dot: guards against accidentally treating a dropped directory as a
        // loadable file.
        assert!(!is_supported_mesh_extension(Path::new("/tmp/")));
    }
}

#[cfg(test)]
mod settle_foreign_tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
    use sc_print_primitives::MaterialId;
    use sc_project_formats::ForeignScene;
    use sc_scene::LeafPayload;

    use super::*;
    use crate::profile_catalog::{MaterialCatalogEntry, ProfileCatalog, ProfileSource};
    use crate::test_support::catalog_entries::named_printer_entry;

    fn catalog() -> ProfileCatalog {
        let mut halot = named_printer_entry("creality-halot-one", "Halot One");
        halot.manufacturer = "Creality".into();
        halot.build_volume = sc_print_primitives::BuildVolume::new(127.0, 80.0, 160.0).unwrap();
        let resin = MaterialCatalogEntry {
            id: MaterialId::new("creality-standard-rigid-plus").unwrap(),
            brand: "Creality".into(),
            name: "Standard  Rigid Plus".into(),
            family: String::new(),
            calibrated_printers: BTreeSet::new(),
            source: ProfileSource::Bundled,
        };
        ProfileCatalog::from_entries(vec![halot], vec![resin])
    }

    /// Two models at the origin of their plates, the second on plate 1.
    fn two_models() -> Scene {
        let mut scene = Scene::new();
        for _ in 0..2 {
            let mesh = Arc::new(sc_mesh_core::IndexedMesh::new(None, Vec::new(), Vec::new()));
            let leaf = scene
                .add_leaf(
                    None,
                    Transform3D::Affine(AffineTransform3D::identity()),
                    LeafPayload::Mesh(mesh),
                )
                .unwrap();
            scene.add_root(leaf).unwrap();
        }
        scene
    }

    fn translation(scene: &Scene, row: usize) -> [f64; 3] {
        let root = scene.roots()[row];
        match scene.node(root).unwrap().local_transform {
            Transform3D::Affine(a) => *a.translation(),
            Transform3D::Identity => [0.0; 3],
        }
    }

    #[test]
    fn a_scene_takes_our_printer_and_resin_by_name_and_its_models_their_plates() {
        let mut scene = two_models();
        let mut payload = ProjectPayload::default();
        let foreign = ForeignScene {
            printer: Some("creality  HALOT one".into()),
            resin: Some(("Creality".into(), "Standard Rigid Plus".into())),
            plates: vec![0, 1],
            models: Vec::new(),
        };
        let other = sc_print_primitives::BuildVolume::new(300.0, 200.0, 300.0).unwrap();
        let note = settle_foreign(&mut scene, &mut payload, &foreign, &catalog(), other);
        assert_eq!(note, None);
        assert_eq!(payload.printer.unwrap().as_str(), "creality-halot-one");
        assert_eq!(
            payload.resin.unwrap().as_str(),
            "creality-standard-rigid-plus"
        );
        assert_eq!(translation(&scene, 0), [0.0; 3]);
        // Plate 1 stands where the Halot One's plates are laid out, not the
        // current printer's.
        let at = crate::plates::offset(
            &BuildVolume::from(sc_print_primitives::BuildVolume::new(127.0, 80.0, 160.0).unwrap()),
            1,
        );
        assert_eq!(
            translation(&scene, 1),
            [f64::from(at.x), f64::from(at.y), 0.0]
        );
    }

    #[test]
    fn names_that_match_nothing_leave_the_current_ones_and_say_so() {
        let mut scene = two_models();
        let mut payload = ProjectPayload::default();
        let foreign = ForeignScene {
            printer: Some("Someone Else".into()),
            resin: Some(("Default".into(), "Default".into())),
            plates: vec![0, 0],
            models: Vec::new(),
        };
        let volume = sc_print_primitives::BuildVolume::new(100.0, 60.0, 80.0).unwrap();
        let note = settle_foreign(&mut scene, &mut payload, &foreign, &catalog(), volume);
        // A resin Lychee calls "Default" is no resin to look for.
        assert_eq!(
            note,
            Some(ReadProjectWarning::ProfileNotFound {
                printer: Some("Someone Else".into()),
                resin: None,
            })
        );
        assert_eq!(payload.printer, None);
        assert_eq!(payload.resin, None);
    }
}

/// Opens every Lychee scene listed (one path per line) in `LYS_CORPUS` the
/// way a window opens a file (#698), and says what came out: models, plates,
/// the printer and resin it took, the notes.
#[cfg(test)]
mod lys_corpus_tests {
    use super::*;

    #[test]
    #[ignore]
    fn the_scenes_of_a_corpus_open_in_the_app() {
        let list = std::env::var("LYS_CORPUS").expect("LYS_CORPUS: a file listing .lys paths");
        let volume = sc_print_primitives::BuildVolume::new(128.0, 81.0, 160.0).unwrap();
        let mut took_printer = 0;
        let mut total = 0;
        let mut all_asked = 0;
        let mut all_landed = 0;
        for path in std::fs::read_to_string(list)
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
        {
            let path = Path::new(path);
            total += 1;
            let loaded = load_scene(path, Some(DEFAULT_MAX_MESH_FILE_SIZE_BYTES), |_| {})
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let foreign = match &loaded.content {
                LoadedContent::Project(p) => p.foreign.clone().unwrap_or_default(),
                LoadedContent::Mesh(_) => Default::default(),
            };
            let models = foreign.models.len();
            let started = std::time::Instant::now();
            let opened = opened_scene(loaded, path, volume)
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let took = started.elapsed().as_secs_f64();
            let payload = opened.project_payload.as_ref().expect("a project");
            took_printer += usize::from(payload.printer.is_some());
            // Each contact of the file, in the world, against the tips of
            // its model's set: how many a tip touches within 0.01 mm.
            let mut asked = 0;
            let mut landed = 0;
            for (row, model) in foreign.models.iter().enumerate() {
                let leaf = opened.scene.roots()[row];
                let world = opened.scene.node(leaf).unwrap().local_transform;
                let tips: Vec<[f64; 3]> = opened
                    .restored_supports
                    .sets
                    .iter()
                    .filter(|s| s.model == leaf)
                    .flat_map(|s| {
                        s.session
                            .pieces()
                            .into_iter()
                            .flat_map(|p| p.contacts)
                            .map(|c| c.surface)
                    })
                    .collect();
                for c in &model.contacts {
                    asked += 1;
                    let at = world
                        .apply_to_vertex(sc_mesh_core::Vertex::new(c.point.map(|v| v as f32)))
                        .coords()
                        .map(f64::from);
                    if tips
                        .iter()
                        .any(|t| (0..3).map(|k| (t[k] - at[k]).powi(2)).sum::<f64>().sqrt() <= 0.01)
                    {
                        landed += 1;
                    }
                }
            }
            all_asked += asked;
            all_landed += landed;
            println!(
                "{took:>7.2} s  {models} models, {} sets, {asked} contacts, {landed} land within 0.01 mm, {} hollows, notes {:?}, failures {:?}  {}",
                opened.restored_supports.sets.len(),
                opened.restored_hollows.hollows.len(),
                opened.project_warnings,
                opened.restored_supports.failures,
                path.display()
            );
        }
        println!(
            "{total} scenes, {took_printer} took one of our printers, {all_landed} of {all_asked} contacts land within 0.01 mm"
        );
    }
}
