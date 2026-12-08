/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! A project whose supports the earlier engine made (#909): they are made
//! again when it opens, with its options, and what was done by hand comes
//! along where it still fits.

use std::sync::Arc;

use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_core::{IndexedMesh, Vertex};
use sc_project_formats::SupportDocument;
use sc_scene::{LeafPayload, Scene};

use crate::support_persist::restore_supports;

/// A slab 10 x 10 x 2 mm, its underside 20 mm over the plate, and the empty
/// leaf a file shows its supports in.
fn slab_scene() -> (Scene, sc_scene::NodeId, sc_scene::NodeId) {
    let cube = sc_mesh_fixtures::unit_cube_mesh();
    let vertices: Vec<Vertex> = cube
        .vertices()
        .iter()
        .map(|v| {
            let p = v.coords();
            Vertex::new([p[0] * 10.0, p[1] * 10.0, p[2] * 2.0])
        })
        .collect();
    let slab = IndexedMesh::new(None, vertices, cube.faces().to_vec());
    let mut scene = Scene::new();
    let model = scene
        .add_leaf(
            None,
            Transform3D::Affine(AffineTransform3D::from_translation([40.0, 40.0, 21.0])),
            LeafPayload::Mesh(Arc::new(slab)),
        )
        .unwrap();
    scene.add_root(model).unwrap();
    let mut empty = IndexedMesh::new(None, Vec::new(), Vec::new());
    empty.meta = Some(sc_mesh_core::MeshMetadata {
        name: Some(sc_geom::supports::SUPPORT_MESH_NAME.to_owned()),
        role: Some(sc_mesh_core::MeshRole::Supports),
        ..Default::default()
    });
    let leaf = scene
        .add_leaf(
            None,
            Transform3D::Identity,
            LeafPayload::Mesh(Arc::new(empty)),
        )
        .unwrap();
    scene.add_root(leaf).unwrap();
    (scene, model, leaf)
}

/// A document as the earlier engine wrote it (version 3): its recipe, the
/// model it stood on and its hand log; its state is left to it.
fn earlier_document(hand_log: &str) -> Vec<u8> {
    format!(
        r#"{{"recipe":{{"layerHeightMm":0.05,"pixelPitchMm":[0.035,0.035],"options":{{}}}},
            "idPrefix":"s1","nextId":3,"handEdited":true,"handLog":{hand_log},
            "models":[{{"id":"m0","vertices":8,"triangles":12,"min":[35.0,35.0,20.0],"max":[45.0,45.0,22.0]}}],
            "state":{{"whatever":"the earlier engine kept"}}}}"#
    )
    .into_bytes()
}

#[test]
fn supports_of_the_earlier_engine_are_made_again_with_their_hand_edits() {
    let (mut scene, model, leaf) = slab_scene();
    // A support added by hand under the slab, and one edited part by part.
    let log = r#"{"placed":[{"id":"9","model":"m0","tip":[43.7,36.3,20.0],"normal":[0,0,-1]}],
                  "routed":[{"model":"m0","tip":[37.0,37.0,20.0]}]}"#;
    let restored = restore_supports(
        &mut scene,
        vec![SupportDocument {
            model: Some(model),
            leaf,
            generator: "earlier".to_owned(),
            version: 3,
            document: earlier_document(log),
        }],
    );
    assert!(restored.failures.is_empty(), "{:?}", restored.failures);
    assert_eq!(restored.remade, 1);
    // The part-by-part edit did not come along; the added support did.
    assert_eq!(restored.hand_edits_lost, 1);
    let set = &restored.sets[0];
    assert_eq!((set.leaf, set.model), (leaf, model));
    assert!(set.session.hand_edited());
    assert!(
        set.session
            .tips()
            .iter()
            .any(|t| (t.1[0] - 43.7).abs() < 1e-6 && (t.1[1] - 36.3).abs() < 1e-6),
        "the hand-added tip is back"
    );
    // Drawn in its leaf.
    let mesh = scene.leaf_mesh_arc(leaf).expect("a mesh leaf");
    assert!(!mesh.faces().is_empty());
    // It saves as this engine's.
    assert!(set.session.to_document().is_some());
}

#[test]
fn supports_of_the_earlier_engine_on_models_since_changed_are_left_out() {
    let (mut scene, model, leaf) = slab_scene();
    let mut bytes = String::from_utf8(earlier_document("{}")).unwrap();
    bytes = bytes.replace("[45.0,45.0,22.0]", "[46.0,45.0,22.0]");
    let restored = restore_supports(
        &mut scene,
        vec![SupportDocument {
            model: Some(model),
            leaf,
            generator: "earlier".to_owned(),
            version: 2,
            document: bytes.into_bytes(),
        }],
    );
    assert_eq!(restored.failures.len(), 1);
    assert!(restored.sets.is_empty());
    assert!(scene.node(leaf).is_none(), "its leaf is gone");
}
