/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The scan at the printer's pixels: islands no tip holds get one.

use std::sync::Arc;

use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_fixtures::unit_cube_mesh;
use sc_scene::Scene;
use sc_scene::node::{LeafPayload, NodeId};
use sc_sl1cer::profile::{
    AaLevel, BuildVolume, LayerSchedule, Mirror, PackingMode, PixelResolution, SliceProfile,
};

use crate::print_scan::{PrintScan, hold_islands};
use crate::scene_run::{ModelSet, SetDrawing, SupportRequest, empty_session};

/// A 6 x 6 x 1 mm slab whose underside floats 4 mm over the plate, at
/// `(x, y)`.
fn floating_slab(scene: &mut Scene, x: f64) -> NodeId {
    let place = AffineTransform3D::from_translation([x, 0.0, 4.5])
        .compose(&AffineTransform3D::from_non_uniform_scale([6.0, 6.0, 1.0]));
    let leaf = scene
        .add_leaf(
            None,
            Transform3D::Affine(place),
            LeafPayload::Mesh(Arc::new(unit_cube_mesh())),
        )
        .expect("leaf");
    scene.add_root(leaf).expect("root");
    leaf
}

/// A 40 mm square screen of 0.05 mm pixels, layers of 0.05 mm to 8 mm.
fn scan() -> PrintScan {
    PrintScan {
        key: "test".to_owned(),
        profile: Arc::new(|_: &Scene| {
            Some(SliceProfile::new(
                BuildVolume::new(40.0, 40.0, 20.0).ok()?,
                PixelResolution::new(800, 800).ok()?,
                LayerSchedule::uniform(0.05, 0.05, 160).ok()?,
                Mirror::default(),
                AaLevel::Off,
                PackingMode::None,
            ))
        }),
        plate_origin: Arc::new(|_| [0.0, 0.0]),
    }
}

fn bare_set(scene: &Scene, model: NodeId) -> ModelSet {
    let session = empty_session(scene, model, &SupportRequest::default())
        .expect("scene")
        .expect("a model");
    ModelSet {
        model,
        session,
        drawing: SetDrawing::Nothing,
        kept: None,
    }
}

#[test]
fn a_floating_slab_with_no_tip_gets_tips_until_nothing_is_left() {
    let mut scene = Scene::new();
    let model = floating_slab(&mut scene, 0.0);
    let mut sets = vec![bare_set(&scene, model)];
    let (report, changed) =
        hold_islands(&scene, &mut sets, &scan(), &|| false).expect("not stopped");
    assert_eq!(report.models, 1);
    assert!(
        report.islands >= 1,
        "the slab starts on nothing: {report:?}"
    );
    assert!(report.tips_added >= 1, "{report:?}");
    assert_eq!(report.left, 0, "{report:?}");
    assert_eq!(changed, vec![true]);
    assert!(!sets[0].session.tips().is_empty());

    // Swept again, the tips it got hold it.
    let (again, changed) =
        hold_islands(&scene, &mut sets, &scan(), &|| false).expect("not stopped");
    assert_eq!(again.islands, 0, "{again:?}");
    assert_eq!(changed, vec![false]);
}

#[test]
fn a_model_on_another_plate_is_swept_where_its_plate_is_cut() {
    let mut scene = Scene::new();
    // 100 mm to the right: off a 40 mm screen unless moved to its plate.
    let model = floating_slab(&mut scene, 100.0);
    let mut moved = scan();
    moved.plate_origin = Arc::new(|[x, _]| if x > 50.0 { [100.0, 0.0] } else { [0.0, 0.0] });
    let mut sets = vec![bare_set(&scene, model)];
    let (report, _) = hold_islands(&scene, &mut sets, &moved, &|| false).expect("not stopped");
    assert!(report.tips_added >= 1, "{report:?}");
    assert_eq!(report.left, 0, "{report:?}");
}

#[test]
fn a_stop_asked_for_stops_the_scan() {
    let mut scene = Scene::new();
    let model = floating_slab(&mut scene, 0.0);
    let mut sets = vec![bare_set(&scene, model)];
    assert!(hold_islands(&scene, &mut sets, &scan(), &|| true).is_none());
}
