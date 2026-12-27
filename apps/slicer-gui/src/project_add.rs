/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Projects that join a scene (`--add`, or dropped on a window that shows
//! models): every model of each `.bread`, with
//! its supports and its hollow, added to the scene a window shows, as a copy
//! pasted from another window lands (#113): on free room of the plate, clear
//! of what stands there, the copies selected, all in one undo step. A file
//! named twice is added twice.
//!
//! Each project is read on a worker as an open reads it (its supports and
//! hollows drawn again from their data), into a scene of its own; each of
//! its models is then copied out of it, its plugs too, as objects of their
//! own (as a copy of a plug pastes it). A window without a scene opens an empty
//! one first, which stands for the first file but is no project: Save asks
//! where, and never writes over a file that was added. Nor over the project
//! the window had open: Save asks where once others joined it. Models (STL, OBJ,
//! 3MF) of the same launch join afterwards, as Import model adds them.

use sc_scene::NodeId;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::mesh_loader::{
    MAX_MESH_FILE_SIZE_BYTES, OpenedScene, check_file_size, guard_worker, is_project, opened_scene,
};
use crate::scene_document::SceneDocument;
use crate::selection::{LeafId, Selection};
use crate::viewport::ViewportController;

/// One project to add: where it is and how many copies of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Wanted {
    pub(crate) path: PathBuf,
    pub(crate) copies: usize,
}

/// The projects among `paths`, each once, in the order first named, with
/// how many times it is named; and the other files, in order.
pub(crate) fn wanted(paths: Vec<PathBuf>) -> (Vec<Wanted>, Vec<PathBuf>) {
    let mut projects: Vec<Wanted> = Vec::new();
    let mut others = Vec::new();
    for path in paths {
        if !is_project(&path) {
            others.push(path);
            continue;
        }
        match projects.iter_mut().find(|w| same_file(&w.path, &path)) {
            Some(known) => known.copies += 1,
            None => projects.push(Wanted { path, copies: 1 }),
        }
    }
    (projects, others)
}

/// Whether `a` and `b` name the same file, letter case aside on Windows.
fn same_file(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
    } else {
        a == b
    }
}

/// Adds `paths` to the scene of `controller`'s window: the projects with
/// their supports, read off this thread, then the other files as Import
/// model adds them. Without a project among them, an Import model.
pub(crate) fn add_files(controller: Rc<ViewportController>, paths: Vec<PathBuf>) {
    let (projects, mut others) = wanted(paths);
    if projects.is_empty() {
        controller.open_models(others);
        return;
    }
    crate::breadcrumbs::started("add projects");
    crate::breadcrumbs::note(&format!(
        "add: {} project(s), {} cop(ies), {} other file(s)",
        projects.len(),
        projects.iter().map(|w| w.copies).sum::<usize>(),
        others.len()
    ));
    let volume = controller.build_volume().volume();
    let (send, read) = std::sync::mpsc::channel();
    let reading = projects.clone();
    let spawned = std::thread::Builder::new()
        .name("add-projects".to_owned())
        .spawn(move || {
            let opened: Vec<anyhow::Result<OpenedScene>> = reading
                .iter()
                .map(|wanted| {
                    guard_worker(|| {
                        check_file_size(&wanted.path)?;
                        let loaded = sc_project_formats::load_scene(
                            &wanted.path,
                            Some(MAX_MESH_FILE_SIZE_BYTES),
                            |_| {},
                        )?;
                        opened_scene(loaded, &wanted.path, volume)
                    })
                })
                .collect();
            let _ = send.send(opened);
        });
    if let Err(err) = spawned {
        crate::breadcrumbs::finished("add projects", &format!("no worker: {err}"));
        return;
    }
    // Polled as other reads off this thread are; the timer goes once the
    // projects land.
    let timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
    let holder = timer.clone();
    let ticking = slint::Timer::default();
    ticking.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(30),
        move || {
            let opened = match read.try_recv() {
                Ok(opened) => opened,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                // The worker panicked past its guard.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    crate::breadcrumbs::finished("add projects", "lost");
                    Vec::new()
                }
            };
            if let Some(done) = holder.borrow_mut().take() {
                done.stop();
                slint::Timer::single_shot(std::time::Duration::ZERO, move || drop(done));
            }
            if opened.len() == projects.len() {
                let failures = place(&controller, projects.iter().cloned().zip(opened).collect());
                controller.report_import_failures(&failures);
            }
            if !others.is_empty() {
                controller.open_models(std::mem::take(&mut others));
            }
        },
    );
    *timer.borrow_mut() = Some(ticking);
}

/// Adds the models of each read project to the window's scene, its copies
/// each time; an empty scene first when the window shows none. The files
/// that could not be read, and why.
fn place(
    controller: &ViewportController,
    read: Vec<(Wanted, anyhow::Result<OpenedScene>)>,
) -> Vec<(PathBuf, String)> {
    let mut failures = Vec::new();
    let mut boards = Vec::new();
    for (wanted, opened) in read {
        match opened {
            Ok(opened) => {
                let models = copied_models(opened, &wanted.path);
                boards.push((wanted, models));
            }
            Err(err) => failures.push((wanted.path, format!("{err:#}"))),
        }
    }
    if boards.iter().all(|(_, models)| models.is_empty()) {
        crate::breadcrumbs::finished("add projects", "nothing to add");
        return failures;
    }
    let document = controller.document();
    if !document.is_loaded()
        && let Some((first, _)) = boards.first()
    {
        controller.open_empty_scene(first.path.clone());
    }
    let volume = controller.build_volume();
    let plates = crate::arrange_run::every_plate(&volume);
    let active = document.plates().active() as usize;
    let Some(plate) = plates.get(active).or_else(|| plates.first()) else {
        return failures;
    };
    let target = [
        (plate.min[0] + plate.max[0]) / 2.0,
        (plate.min[1] + plate.max[1]) / 2.0,
    ];
    // As the person left them, as an opened project's: no question about
    // supports that came in the file.
    for (_, models) in &boards {
        for board in models {
            let scene = board.fragment().scene();
            let meshes: Vec<_> = scene
                .mesh_resources_iter()
                .filter_map(|(rid, _)| scene.mesh_resource_arc(rid).cloned())
                .collect();
            document.settle_meshes(&meshes);
        }
    }
    let before = document.undo_len();
    let mut added: Vec<NodeId> = Vec::new();
    'boards: for (wanted, models) in &boards {
        for _ in 0..wanted.copies {
            for board in models {
                match crate::clipboard::paste(&document, board, target, &volume) {
                    Ok(Some(copy)) => added.push(copy),
                    Ok(None) => {}
                    Err(error) => {
                        controller.show_edit_rejected(error);
                        break 'boards;
                    }
                }
            }
        }
    }
    let steps = document.undo_len().saturating_sub(before);
    if steps > 1 {
        document.join_last_steps(steps);
    }
    if !added.is_empty() {
        document.note_projects_joined();
    }
    document.set_selection(Selection::of(added.iter().copied().map(LeafId)));
    controller.mark_dirty();
    crate::breadcrumbs::finished("add projects", &format!("{} model(s)", added.len()));
    failures
}

/// A clipboard for each model of the project `opened`, read from `path`,
/// with its supports and hollow, as a copy takes them; its plugs as models
/// of their own.
fn copied_models(opened: OpenedScene, path: &Path) -> Vec<crate::clipboard::Clipboard> {
    let (spatial, payload, supports, hollows) = opened.into_parts();
    for why in &supports.failures {
        crate::breadcrumbs::note(&format!("add: supports not restored: {why}"));
    }
    for why in &hollows.failures {
        crate::breadcrumbs::note(&format!("add: hollow not restored: {why}"));
    }
    let project = SceneDocument::new();
    project.install_spatial(spatial, path.to_path_buf(), payload);
    crate::support_persist::install_sets(&project, supports.sets);
    crate::hollow_persist::install_hollows(&project, hollows.hollows);
    let models: Vec<NodeId> = project
        .with_scene(|spatial| {
            crate::raft_clash::model_bottoms(spatial)
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        })
        .unwrap_or_default();
    models
        .into_iter()
        .filter_map(|model| {
            project.set_selection(Selection::One(LeafId(model)));
            crate::clipboard::clipboard_from_document_selection(&project)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_named_again_is_another_copy_and_models_keep_their_order() {
        let p = PathBuf::from;
        let (projects, others) = wanted(vec![
            p("/m/a.bread"),
            p("/m/x.stl"),
            p("/m/b.bread"),
            p("/m/A.BREAD"),
            p("/m/a.bread"),
            p("/m/y.obj"),
        ]);
        let a_copies = if cfg!(windows) { 3 } else { 2 };
        assert_eq!(projects[0].path, p("/m/a.bread"));
        assert_eq!(projects[0].copies, a_copies);
        let b = projects.iter().find(|w| w.path == p("/m/b.bread")).unwrap();
        assert_eq!(b.copies, 1);
        assert_eq!(projects.len(), if cfg!(windows) { 2 } else { 3 });
        assert_eq!(others, vec![p("/m/x.stl"), p("/m/y.obj")]);
    }
}
