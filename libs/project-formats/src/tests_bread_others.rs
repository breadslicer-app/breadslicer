/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! What other programs keep in a `.bread` file goes back as it was (#801,
//! spec v3 section 7.4): nudl's program data, volume and paint, and a chunk
//! this build does not know.

use std::io::Cursor;
use std::sync::Arc;

use bread_format as bf;
use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_fixtures::{cuboid_with_z_tunnel, unit_cube_mesh};
use sc_scene::Scene;
use sc_scene::node::LeafPayload;

use crate::bread::{read_bread_project, write_bread_project_with_progress};
use crate::error::WriteBreadProjectError;
use crate::payload::{EmbedProfiles, ProjectPayload};
use crate::read::LoadedProject;

/// A cube and a tunnelled cuboid, as two leaf roots: nodes 0 and 1.
fn two_leaves() -> Scene {
    let mut scene = Scene::new();
    for (mesh, x) in [(unit_cube_mesh(), 0.0), (cuboid_with_z_tunnel(), 5.0)] {
        let leaf = scene
            .add_leaf(
                None,
                Transform3D::Affine(AffineTransform3D::from_translation([x, 1.0, 2.0])),
                LeafPayload::Mesh(Arc::new(mesh)),
            )
            .expect("leaf");
        scene.add_root(leaf).expect("root");
    }
    scene
}

fn save(project: &LoadedProject) -> Result<Vec<u8>, WriteBreadProjectError> {
    let mut bytes = Vec::new();
    write_bread_project_with_progress(
        &project.scene,
        project.payload.as_ref().expect("a project"),
        EmbedProfiles::No,
        &project.supports,
        &project.hollows,
        None,
        &mut bytes,
        |_| {},
    )?;
    Ok(bytes)
}

fn open(bytes: &[u8]) -> LoadedProject {
    read_bread_project(Cursor::new(bytes)).expect("the file opens")
}

fn unknown_chunk() -> bf::Chunk {
    bf::Chunk {
        tag: bf::ChunkTag(*b"XNDL"),
        version: 3,
        payload: b"bytes nobody here reads".to_vec(),
    }
}

/// A file Breadslicer saved, with what nudl adds to it: settings for the
/// whole file and for the cube (node 0), paint on the cube, a modifier
/// volume on the cuboid (node 1), and a chunk this build does not know.
fn with_nudl() -> Vec<u8> {
    let mut bytes = Vec::new();
    write_bread_project_with_progress(
        &two_leaves(),
        &ProjectPayload::default(),
        EmbedProfiles::No,
        &[],
        &[],
        None,
        &mut bytes,
        |_| {},
    )
    .expect("the scene saves");
    let mut file = bf::read_file(bytes.as_slice()).expect("it reads");
    let program = |node, document: &[u8]| bf::ProgramEntry {
        program: "nudl".into(),
        node,
        version: 2,
        document: document.to_vec(),
    };
    file.program_data = vec![
        program(None, b"infill = 15"),
        program(Some(0), b"walls = 3"),
    ];
    file.surface.push(bf::SurfaceEntry {
        program: Some("nudl".into()),
        leaf: 0,
        kind: bf::PAINT_SUPPORTS_BOTH_WAYS,
        version: 9,
        document: b"nudl's own mask".to_vec(),
    });
    let corner = file.scene.meshes[0].clone();
    file.scene.meshes.push(corner);
    file.volumes.push(bf::VolumeEntry {
        model: 1,
        kind: bf::VOLUME_MODIFIER,
        mesh: file.scene.meshes.len() - 1,
        name: Some("denser".into()),
        transform: None,
        program: "nudl".into(),
        version: 1,
        document: b"infill = 40".to_vec(),
    });
    file.other_chunks.push(unknown_chunk());
    bf::write_file(&file, Vec::new()).expect("it writes")
}

/// The volume entries of `file`, each with its mesh.
fn volumes(file: &bf::BreadFile) -> Vec<(bf::VolumeEntry, bf::Mesh)> {
    file.volumes
        .iter()
        .map(|v| (v.clone(), file.scene.meshes[v.mesh].clone()))
        .collect()
}

fn nudl_paint(file: &bf::BreadFile) -> Vec<bf::SurfaceEntry> {
    file.surface
        .iter()
        .filter(|e| e.program.as_deref() == Some("nudl"))
        .cloned()
        .collect()
}

#[test]
fn a_save_without_changes_gives_back_every_byte_of_other_programs() {
    let before = with_nudl();
    let project = open(&before);
    assert_eq!(
        project.payload.as_ref().expect("a project").others.len(),
        5,
        "two program entries, a volume, paint and a chunk ride with the scene"
    );
    let after = save(&project).expect("the save keeps nudl's data");
    let (before, after) = (
        bf::read_file(before.as_slice()).unwrap(),
        bf::read_file(after.as_slice()).unwrap(),
    );
    assert_eq!(after.program_data, before.program_data);
    assert_eq!(nudl_paint(&after), nudl_paint(&before));
    assert_eq!(volumes(&after), volumes(&before));
    assert_eq!(after.other_chunks, vec![unknown_chunk()]);
    bf::check_edit(&before, &after, bf::Editor::Program(bf::BREADSLICER))
        .expect("Breadslicer changed only what it may");
}

#[test]
fn a_node_removed_takes_only_the_entries_about_it() {
    let before = with_nudl();
    let mut project = open(&before);
    let cube = project.scene.roots()[0];
    project.scene.remove_leaf(cube).expect("the cube goes");
    let after = save(&project).expect("the save keeps the rest of nudl's data");
    let after = bf::read_file(after.as_slice()).unwrap();
    assert_eq!(after.scene.nodes.len(), 1);
    assert_eq!(
        after.program_data,
        vec![bf::ProgramEntry {
            program: "nudl".into(),
            node: None,
            version: 2,
            document: b"infill = 15".to_vec(),
        }],
        "the file's settings stay, the cube's went with it"
    );
    assert!(
        nudl_paint(&after).is_empty(),
        "the cube's paint went with it"
    );
    let before = bf::read_file(before.as_slice()).unwrap();
    let [(volume, mesh)] = volumes(&after)
        .try_into()
        .expect("the cuboid's volume stays");
    let [(was, was_mesh)] = volumes(&before).try_into().unwrap();
    assert_eq!(volume.model, 0, "it names the cuboid where it is now");
    assert_eq!(
        bf::VolumeEntry {
            model: was.model,
            mesh: was.mesh,
            ..volume
        },
        was
    );
    assert_eq!(mesh, was_mesh);
    assert!(
        after.other_chunks.is_empty(),
        "a chunk nobody here reads may name the cube: it goes"
    );
}

#[test]
fn a_save_that_would_change_another_programs_data_is_refused() {
    let mut project = open(&with_nudl());
    let others = &mut project.payload.as_mut().unwrap().others;
    others.program_data[1].1.document = b"walls = 4".to_vec();
    assert!(matches!(
        save(&project),
        Err(WriteBreadProjectError::OtherProgramsData(_))
    ));
}

#[test]
fn breadslicers_paint_names_breadslicer() {
    let mut scene = two_leaves();
    let cube = scene.roots()[0];
    let faces = scene.leaf_mesh_arc(cube).unwrap().faces().len();
    let mesh = scene.leaf_mesh_arc(cube).unwrap().clone();
    let tags = sc_scene::SurfaceTags::from_runs(mesh, vec![(faces as u32, 255)]).unwrap();
    scene
        .set_surface_tags(cube, sc_scene::PaintKind::Detail, Some(tags))
        .unwrap();
    let mut bytes = Vec::new();
    write_bread_project_with_progress(
        &scene,
        &ProjectPayload::default(),
        EmbedProfiles::No,
        &[],
        &[],
        None,
        &mut bytes,
        |_| {},
    )
    .unwrap();
    let file = bf::read_file(bytes.as_slice()).unwrap();
    assert_eq!(file.surface.len(), 1);
    assert_eq!(file.surface[0].program.as_deref(), Some(bf::BREADSLICER));
    // And it opens as Breadslicer's paint again.
    let project = open(&bytes);
    assert!(project.payload.unwrap().others.is_empty());
    assert!(project.scene.surface_tags_iter().next().is_some());
}
