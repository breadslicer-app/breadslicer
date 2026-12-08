/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The frame finds the tips the review's loads name (#800): the loads take
//! each tip where the review's cones start, which for a tip with a round
//! end is the ball's centre, not where the tip ends inside the model.

use std::sync::Arc;

use bread_structure::{BodyLoad, check_layer};
use sc_geom::supports::zone_presets::miniatures;
use sc_geom::supports::{SupportRequest, SupportSettings, start_supports};
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::primitives::Vertex;
use sc_mesh_core::transform::Transform3D;
use sc_mesh_fixtures::unit_cube_mesh;
use sc_scene::{LeafPayload, Scene};

use super::options;
use crate::review::contact_cones;

/// A 30 × 30 × 3 mm slab, its underside 25 mm up.
fn slab() -> IndexedMesh {
    let cube = unit_cube_mesh();
    let vertices = cube
        .vertices()
        .iter()
        .map(|v| {
            let p = v.as_array();
            Vertex::new([
                (p[0] + 0.5) * 30.0,
                (p[1] + 0.5) * 30.0,
                (p[2] + 0.5) * 3.0 + 25.0,
            ])
        })
        .collect();
    IndexedMesh::new(None, vertices, cube.faces().to_vec())
}

#[test]
fn the_frame_finds_every_tip_the_reviews_loads_name() {
    let mut scene = Scene::new();
    let leaf = scene
        .add_leaf(
            None,
            Transform3D::Identity,
            LeafPayload::Mesh(Arc::new(slab())),
        )
        .expect("leaf");
    scene.add_root(leaf).expect("root");
    let request = SupportRequest {
        settings: SupportSettings {
            preset: Some(miniatures()),
            ..SupportSettings::default()
        },
        ..SupportRequest::default()
    };
    let session = start_supports(&scene, request)
        .expect("the run starts")
        .join()
        .expect("supports")
        .sets
        .remove(0)
        .session;

    // Each tip where the review's loads put it: the start of its first cone.
    // The tips the layer reaches: those round the slab's flank stand over it.
    let contacts: Vec<_> = session
        .pieces()
        .into_iter()
        .flat_map(|piece| piece.contacts)
        .filter(|c| c.named_at()[2] <= 25.5)
        .collect();
    assert!(
        contacts.iter().any(|c| c.ball.is_some()),
        "the tips have round ends"
    );
    let tips: Vec<[f64; 3]> = contacts
        .iter()
        .map(|c| contact_cones(c, |p| p).next().expect("a cone").tip_mm)
        .collect();
    assert!(
        contacts.iter().zip(&tips).any(|(c, t)| (0..3)
            .map(|k| (c.tip[k] - t[k]).powi(2))
            .sum::<f64>()
            .sqrt()
            > 0.05),
        "the loads name a tip away from where it ends"
    );

    let graph = session.support_graph();
    let body = BodyLoad {
        force_n: 5.0,
        at: [15.0, 15.0, 25.0],
        held: false,
        tips,
        feet: Vec::new(),
    };
    let check = check_layer(std::slice::from_ref(&graph), 25.0, &[body], &options()).unwrap();
    assert_eq!(check.tips_missed, 0);
    assert_eq!(check.tips_found, contacts.len());
    assert_eq!(check.bodies_unheld, 0);
    assert!(check.worst > 0.0 && check.worst.is_finite());
}
