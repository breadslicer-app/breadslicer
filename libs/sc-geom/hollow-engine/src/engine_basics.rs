//! What a session promises before anything else: the grid it builds and
//! why it differs from the one asked for, what it refuses, that the hollow
//! is the preview's cavity, solid areas, a drain in and a drain left out,
//! the infills, stopping, and the stages it reports.

use std::sync::Mutex;

use super::*;
use crate::control::CancelToken;
use crate::shapes::{icosphere, tessellated_box};
use crate::topology::{corner_pieces, is_edge_manifold};

fn asking(voxel_size_mm: f32) -> GridRequest {
    GridRequest {
        voxel_size_mm,
        ..GridRequest::default()
    }
}

/// The longest side of a ball's box.
fn longest(mesh: &IndexedMesh) -> f32 {
    let size = mesh.bbox().max.sub(mesh.bbox().min);
    size.x.max(size.y).max(size.z)
}

#[test]
fn the_grid_built_is_told_and_why_it_is_not_the_one_asked() {
    let ball = icosphere(15.0, 3);
    let side = longest(&ball);
    let fits = Session::build(ball.clone(), &asking(0.3), None, Control::none()).unwrap();
    let wanted = (side / 0.3).round() as u16;
    assert_eq!(fits.grid().resolution, wanted);
    assert_eq!(fits.grid().bound, None);
    assert!((fits.grid().voxel_mm * wanted as f32 - side).abs() < 1e-3);

    let capped = GridRequest {
        max_resolution: 100,
        ..asking(0.05)
    };
    let coarse = Session::build(ball.clone(), &capped, None, Control::none()).unwrap();
    assert_eq!(
        coarse.grid().bound,
        Some(ResolutionBound::Coarsened {
            wanted: (side / 0.05).round() as u32,
            max: 100
        })
    );
    assert!((coarse.grid().voxel_mm * 100.0 - side).abs() < 1e-3);

    let rough = Session::build(ball, &asking(5.0), None, Control::none()).unwrap();
    assert_eq!(
        rough.grid().bound,
        Some(ResolutionBound::Refined {
            wanted: (side / 5.0).round() as u32,
            min: 24
        })
    );
    assert_eq!(rough.grid().resolution, 24);
}

#[test]
fn a_fine_voxel_within_the_cap_is_kept() {
    let request = GridRequest {
        max_resolution: 200,
        ..asking(0.1)
    };
    let session = Session::build(icosphere(8.0, 3), &request, None, Control::none()).unwrap();
    assert_eq!(session.grid().bound, None);
    assert!((session.grid().voxel_mm - 0.1).abs() < 2e-3);
}

#[test]
fn too_many_cells_are_refused_before_the_grid_is_made() {
    let refused = Session::build(icosphere(15.0, 2), &asking(0.5), Some(500), Control::none());
    match refused {
        Err(HollowError::GridTooLarge { cells, limit_cells }) => {
            assert_eq!(limit_cells, 500);
            assert!(cells > 500);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_hollow_carries_the_cavity_the_preview_shows() {
    let session = Session::build(icosphere(20.0, 3), &asking(0.65), None, Control::none()).unwrap();
    let settings = HollowSettings::default();
    let preview = session.preview(&settings, Control::none()).unwrap();
    assert!(preview.cavity.signed_volume() < 0.0, "the wall faces in");
    let hollow = session.apply(&settings, &[], Control::none()).unwrap();
    assert!(is_edge_manifold(&hollow.mesh));
    assert_eq!(hollow.cavity, preview.cavity);
    assert_eq!(hollow.stats.removed_voxels, preview.stats.removed_voxels);
    let cavity = hollow.stats.cavity_volume_mm3;
    let saved = hollow.stats.removed_volume_mm3.unwrap();
    assert!((saved - cavity).abs() <= 1e-6 * cavity);
    // About a ball 2 mm smaller.
    let ideal = 4.0 / 3.0 * std::f64::consts::PI * 18f64.powi(3);
    assert!(
        (cavity / ideal - 1.0).abs() < 0.08,
        "{cavity} against {ideal}"
    );
}

#[test]
fn a_solid_area_keeps_its_material() {
    let session = Session::build(icosphere(20.0, 3), &asking(0.65), None, Control::none()).unwrap();
    let plain = session
        .apply(&HollowSettings::default(), &[], Control::none())
        .unwrap();
    let settings = HollowSettings {
        solid_areas: vec![SolidArea::Box {
            min: [-4.0, -4.0, -4.0],
            max: [4.0, 4.0, 4.0],
        }],
        ..HollowSettings::default()
    };
    let kept = session.apply(&settings, &[], Control::none()).unwrap();
    assert!(is_edge_manifold(&kept.mesh));
    assert!(kept.stats.removed_voxels < plain.stats.removed_voxels);
    assert!(kept.stats.output_volume_mm3 > plain.stats.output_volume_mm3);
    let preview = session.preview(&settings, Control::none()).unwrap();
    assert!(!preview.blocked_voxel_indices.is_empty());
}

#[test]
fn a_drain_from_below_opens_the_cavity_to_the_outside() {
    let session = Session::build(icosphere(20.0, 3), &asking(0.65), None, Control::none()).unwrap();
    let settings = HollowSettings::default();
    let drain = DrainHole::new([0.3, -0.2, -20.0], [0.0, 0.0, 1.0], 1.2);
    let hollow = session.apply(&settings, &[drain], Control::none()).unwrap();
    let report = hollow.drains[0];
    assert!(report.reaches_cavity && report.auto_depth, "{report:?}");
    // Through the 2 mm wall and a little past it (the facets sit inside the
    // ball, so a hair more).
    assert!((2.0..=3.0).contains(&report.depth_mm), "{report:?}");
    assert!(is_edge_manifold(&hollow.mesh));
    assert_eq!(corner_pieces(&hollow.mesh).1, 1);
    let sealed = session.apply(&settings, &[], Control::none()).unwrap();
    assert_eq!(corner_pieces(&sealed.mesh).1, 2);
    assert!(hollow.stats.output_volume_mm3 < sealed.stats.output_volume_mm3);
}

#[test]
fn a_drain_set_too_shallow_is_left_uncut() {
    let session = Session::build(icosphere(20.0, 3), &asking(0.65), None, Control::none()).unwrap();
    let settings = HollowSettings::default();
    let mut drain = DrainHole::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.2);
    drain.depth = DrainDepth::Mm(0.4);
    let hollow = session.apply(&settings, &[drain], Control::none()).unwrap();
    assert!(!hollow.drains[0].reaches_cavity);
    let sealed = session.apply(&settings, &[], Control::none()).unwrap();
    assert_eq!(hollow.mesh, sealed.mesh, "a dimple drains nothing");
}

#[test]
fn both_infills_come_out_closed() {
    let block = tessellated_box([0.0; 3], [28.0, 32.0, 18.0], 4);
    let session = Session::build(block, &GridRequest::default(), None, Control::none()).unwrap();
    for pattern in [InfillMode::Pillar, InfillMode::Lattice] {
        let settings = HollowSettings {
            fill: HollowFill::Infill {
                pattern,
                cell_mm: 6.0,
                beam_radius_mm: 0.6,
            },
            ..HollowSettings::default()
        };
        let hollow = session.apply(&settings, &[], Control::none()).unwrap();
        assert!(is_edge_manifold(&hollow.mesh), "{pattern:?}");
        assert!(
            corner_pieces(&hollow.mesh).1 > 2,
            "{pattern:?}: the beams stand apart"
        );
    }
}

#[test]
fn a_stop_asked_for_stops_building_and_hollowing() {
    let stop = CancelToken::new();
    stop.cancel();
    let built = Session::build(
        icosphere(10.0, 2),
        &GridRequest::default(),
        None,
        Control::new(Some(&stop), None),
    );
    assert_eq!(built.unwrap_err(), HollowError::Cancelled);
    let session = Session::build(icosphere(10.0, 2), &asking(1.0), None, Control::none()).unwrap();
    let hollow = session.apply(
        &HollowSettings::default(),
        &[],
        Control::new(Some(&stop), None),
    );
    assert_eq!(hollow.unwrap_err(), HollowError::Cancelled);
}

#[test]
fn every_stage_is_told_in_its_order() {
    let told = Mutex::new(Vec::new());
    let tell = |stage: Stage| told.lock().unwrap().push(stage);
    let session = Session::build(
        icosphere(12.0, 2),
        &GridRequest::default(),
        None,
        Control::new(None, Some(&tell)),
    )
    .unwrap();
    let drain = DrainHole::new([0.0, 0.0, -12.0], [0.0, 0.0, 1.0], 1.0);
    session
        .apply(
            &HollowSettings::default(),
            &[drain],
            Control::new(None, Some(&tell)),
        )
        .unwrap();
    use Stage::*;
    assert_eq!(
        told.into_inner().unwrap(),
        [
            Crossings, Inside, Depth, Wall, Keep, Contour, Join, Drains, Check
        ]
    );
}

#[test]
fn a_model_with_no_triangles_is_refused() {
    let built = Session::build(
        IndexedMesh::default(),
        &GridRequest::default(),
        None,
        Control::none(),
    );
    assert_eq!(built.unwrap_err(), HollowError::EmptyMesh);
}
