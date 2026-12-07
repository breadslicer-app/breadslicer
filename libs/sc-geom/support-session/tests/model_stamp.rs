/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A support document remembers its model as the supports were made on it
//! (#801): a file another program changed before it came back opens with
//! its supports anyway. A move on the plate takes them along; a mesh made
//! otherwise (a repair) or a model lifted, tilted or scaled is told, so the
//! window brings them in step.

use std::sync::Arc;

use bread_support_session::{
    ModelStamp, RestoreError, RestoredSet, SUPPORT_DOCUMENT_VERSION, SupportRequest,
    SupportSession, start_supports,
};
use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_core::{IndexedMesh, IndexedTriangle, MeshMetadata, Vertex};
use sc_scene::{LeafPayload, NodeId, Scene};

/// A closed 10 mm cube, outward-wound, with corner 6 at `top`.
fn cube_with(top: [f32; 3]) -> IndexedMesh {
    let v = |x: f32, y: f32, z: f32| Vertex::new([x * 10.0, y * 10.0, z * 10.0]);
    let vertices = vec![
        v(0.0, 0.0, 0.0),
        v(1.0, 0.0, 0.0),
        v(1.0, 1.0, 0.0),
        v(0.0, 1.0, 0.0),
        v(0.0, 0.0, 1.0),
        v(1.0, 0.0, 1.0),
        Vertex::new(top),
        v(0.0, 1.0, 1.0),
    ];
    let f = |a, b, c| IndexedTriangle::from_raw_indices([a, b, c]);
    let faces = vec![
        f(0, 2, 1),
        f(0, 3, 2),
        f(4, 5, 6),
        f(4, 6, 7),
        f(0, 1, 5),
        f(0, 5, 4),
        f(1, 2, 6),
        f(1, 6, 5),
        f(2, 3, 7),
        f(2, 7, 6),
        f(3, 0, 4),
        f(3, 4, 7),
    ];
    IndexedMesh::new(Some(MeshMetadata::default()), vertices, faces)
}

fn cube() -> IndexedMesh {
    cube_with([10.0, 10.0, 10.0])
}

/// Where the model stood when its supports were made.
fn made_at() -> Transform3D {
    Transform3D::Affine(AffineTransform3D::from_translation([0.0, 0.0, 8.0]))
}

/// The supports of a cube standing at [`made_at`], and their document with
/// the model's stamp.
fn made() -> (SupportSession, Vec<u8>) {
    let mut scene = Scene::new();
    let leaf = scene
        .add_leaf(None, made_at(), LeafPayload::Mesh(Arc::new(cube())))
        .unwrap();
    scene.add_root(leaf).unwrap();
    let session = start_supports(&scene, SupportRequest::default())
        .unwrap()
        .join()
        .unwrap()
        .sets
        .remove(0)
        .session;
    let stamp = ModelStamp::of(&cube(), &made_at());
    let document = session.to_document_stamped(Some(&stamp)).unwrap();
    (session, document)
}

/// The file as it comes back: an empty support leaf, placed by
/// `support_at`, and the model leaf, `mesh` standing at `model_at`.
fn reopened(
    mesh: IndexedMesh,
    model_at: Transform3D,
    support_at: Transform3D,
) -> (Scene, NodeId, NodeId) {
    let mut scene = Scene::new();
    let support = scene
        .add_leaf(
            None,
            support_at,
            LeafPayload::Mesh(Arc::new(IndexedMesh::new(None, Vec::new(), Vec::new()))),
        )
        .unwrap();
    scene.add_root(support).unwrap();
    let model = scene
        .add_leaf(None, model_at, LeafPayload::Mesh(Arc::new(mesh)))
        .unwrap();
    scene.add_root(model).unwrap();
    (scene, support, model)
}

fn restore(scene: &mut Scene, support: NodeId, model: NodeId, document: &[u8]) -> RestoredSet {
    let mut sets = SupportSession::restore_sets_into(
        scene,
        support,
        Some(model),
        SUPPORT_DOCUMENT_VERSION,
        document,
    )
    .expect("the supports come back");
    assert_eq!(sets.len(), 1);
    sets.remove(0)
}

fn sorted_tips(session: &SupportSession) -> Vec<[f64; 3]> {
    let mut tips: Vec<[f64; 3]> = session.tips().into_iter().map(|(_, p)| p).collect();
    tips.sort_by(|a, b| a.partial_cmp(b).unwrap());
    tips
}

fn near(a: &[[f64; 3]], b: &[[f64; 3]]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(p, q)| (0..3).all(|k| (p[k] - q[k]).abs() <= 1e-6))
}

#[test]
fn the_same_model_opens_its_supports_as_they_were() {
    let (session, document) = made();
    let (mut scene, support, model) = reopened(cube(), made_at(), Transform3D::Identity);
    let set = restore(&mut scene, support, model, &document);
    assert_eq!(set.changed, None);
    assert_eq!(set.session.state(), session.state());
}

/// Another program moved the model on the plate, and the support leaf with
/// it (bread-format#203): the supports go along, as in a move here.
#[test]
fn a_model_moved_on_the_plate_takes_its_supports_along() {
    let (session, document) = made();
    let angle = 30f64.to_radians();
    let shift = [20.0, 5.0];
    let motion = AffineTransform3D::from_translation([shift[0], shift[1], 0.0])
        .compose(&AffineTransform3D::from_rotation_z(angle));
    let now = Transform3D::Affine(motion).compose(&made_at());
    let (mut scene, support, model) = reopened(cube(), now, Transform3D::Affine(motion));
    let set = restore(&mut scene, support, model, &document);
    assert_eq!(
        set.changed, None,
        "a move on the plate is followed, not told"
    );
    let (s, c) = angle.sin_cos();
    let mut moved: Vec<[f64; 3]> = session
        .tips()
        .into_iter()
        .map(|(_, p)| {
            [
                c * p[0] - s * p[1] + shift[0],
                s * p[0] + c * p[1] + shift[1],
                p[2],
            ]
        })
        .collect();
    moved.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert!(near(&sorted_tips(&set.session), &moved));
}

/// Another program repaired the model: its mesh is another one, so the
/// supports come back as they stood and say so.
#[test]
fn a_model_whose_mesh_changed_is_told() {
    let (session, document) = made();
    let (mut scene, support, model) = reopened(
        cube_with([10.0, 10.0, 10.01]),
        made_at(),
        Transform3D::Identity,
    );
    let set = restore(&mut scene, support, model, &document);
    let changed = set.changed.expect("the mesh changed");
    assert!(changed.mesh);
    assert_eq!(changed.world, None);
    assert!(near(&sorted_tips(&set.session), &sorted_tips(&session)));
}

/// Another program tilted the model: the supports cannot follow, so they
/// come back as they stood, with where the model stood then.
#[test]
fn a_tilted_model_is_told_with_where_it_stood() {
    let (_, document) = made();
    let tilt = Transform3D::Affine(AffineTransform3D::from_rotation_x(20f64.to_radians()));
    let (mut scene, support, model) =
        reopened(cube(), tilt.compose(&made_at()), Transform3D::Identity);
    let set = restore(&mut scene, support, model, &document);
    let changed = set.changed.expect("the model was tilted");
    assert!(!changed.mesh);
    assert_eq!(changed.world, Some(made_at()));
}

/// A document without a stamp, as written before #801, still has to find
/// its model as it was.
#[test]
fn a_document_without_a_stamp_still_wants_its_model_as_it_was() {
    let (session, _) = made();
    let document = session.to_document().unwrap();
    let moved = Transform3D::Affine(AffineTransform3D::from_translation([20.0, 0.0, 8.0]));
    let (mut scene, support, model) = reopened(cube(), moved, Transform3D::Identity);
    assert!(matches!(
        SupportSession::restore_sets_into(
            &mut scene,
            support,
            Some(model),
            SUPPORT_DOCUMENT_VERSION,
            &document
        ),
        Err(RestoreError::ModelsChanged)
    ));
}
