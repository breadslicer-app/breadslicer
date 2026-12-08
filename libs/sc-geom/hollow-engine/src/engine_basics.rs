/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! The engine's behaviour on simple shapes: the grid it picks, what the
//! cavity keeps and leaves, what struts look like, progress and stopping,
//! and that the same request always gives the same bits.

use super::*;
use crate::control::CancelToken;
use crate::drains::DrainDepth;
use crate::grid::{GridLimit, LEAST_CELLS_PER_SIDE};
use crate::plan::{KeepSolid, StrutStyle};
use crate::shapes::{icosphere, merged, tessellated_box};
use crate::shells::surfaces_cross;
use crate::struts::LATTICE_CLIMB_DEG;
use crate::topology::{corner_pieces, edge_pieces, is_edge_manifold};

fn ball(cell: f32) -> HollowModel {
    let ask = GridAsk {
        cell_mm: cell,
        ..GridAsk::default()
    };
    HollowModel::prepare(icosphere(20.0, 3), &ask, None, Control::none()).unwrap()
}

fn block() -> HollowModel {
    HollowModel::prepare(
        tessellated_box([-20.0; 3], [20.0; 3], 6),
        &GridAsk::default(),
        None,
        Control::none(),
    )
    .unwrap()
}

fn struts(style: StrutStyle) -> CavityPlan {
    CavityPlan {
        fill: Fill::Struts {
            style,
            spacing_mm: 6.0,
            radius_mm: 0.6,
        },
        ..CavityPlan::default()
    }
}

#[test]
fn the_grid_is_the_cell_asked_or_says_why_not() {
    let sphere = icosphere(20.0, 3);
    let prepare = |ask: GridAsk, max: Option<usize>| {
        HollowModel::prepare(sphere.clone(), &ask, max, Control::none())
    };
    let fine = prepare(
        GridAsk {
            cell_mm: 0.5,
            ..GridAsk::default()
        },
        None,
    )
    .unwrap();
    let grid = fine.grid();
    assert_eq!(grid.limit, None);
    assert_eq!(grid.cells_on_longest_side, 80);
    assert!((grid.cell_mm * 80.0 - 40.0).abs() < 1e-3, "{grid:?}");

    let coarse = prepare(
        GridAsk {
            cell_mm: 10.0,
            ..GridAsk::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(
        coarse.grid().limit,
        Some(GridLimit::TooFewPerSide {
            wanted: 4,
            least: LEAST_CELLS_PER_SIDE
        })
    );
    assert_eq!(coarse.grid().cells_on_longest_side, LEAST_CELLS_PER_SIDE);

    let capped = prepare(
        GridAsk {
            cell_mm: 0.1,
            max_cells_per_side: 50,
            ..GridAsk::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(
        capped.grid().limit,
        Some(GridLimit::TooManyPerSide {
            wanted: 400,
            most: 50
        })
    );
    assert!((capped.grid().cell_mm - 0.8).abs() < 1e-4);

    // A limit on cells refuses the grid before anything is built.
    let refused = prepare(GridAsk::default(), Some(1000)).unwrap_err();
    assert!(
        matches!(refused, HollowFailure::GridTooLarge { cells, limit_cells: 1000 } if cells > 1000),
        "{refused:?}"
    );
}

#[test]
fn an_empty_mesh_has_nothing_to_hollow() {
    let err = HollowModel::prepare(
        IndexedMesh::default(),
        &GridAsk::default(),
        None,
        Control::none(),
    )
    .unwrap_err();
    assert_eq!(err, HollowFailure::NoTriangles);
    assert!(!err.to_string().is_empty());
}

#[test]
fn the_carve_carries_the_view_s_cavity() {
    let model = ball(0.6);
    for fill in [
        Fill::Empty,
        struts(StrutStyle::Lattice).fill,
        struts(StrutStyle::Columns).fill,
    ] {
        for wall in [1.5, 2.0, 3.0] {
            for keep in [false, true] {
                let plan = CavityPlan {
                    fill,
                    wall_mm: wall,
                    keep_solid: if keep {
                        vec![KeepSolid::Ball {
                            center: [0.0, 0.0, 5.0],
                            radius_mm: 4.0,
                        }]
                    } else {
                        Vec::new()
                    },
                    ..CavityPlan::default()
                };
                let case = format!("{fill:?}, wall {wall}, keep {keep}");
                let view = model.show(&plan, Control::none()).unwrap();
                let carved = model.carve(&plan, &[], Control::none()).unwrap();
                let shown = match &view.struts {
                    Some(struts) => view.wall.joined(struts),
                    None => view.wall.clone(),
                };
                assert_eq!(carved.cavity, shown, "{case}");
                assert_eq!(
                    carved.mesh.triangle_count(),
                    model.source().triangle_count() + shown.triangle_count(),
                    "{case}"
                );
                assert_eq!(carved.mesh, model.source().joined(&shown), "{case}");
                assert_eq!(carved.counts.cavity_cells, view.counts.cavity_cells);
                assert!(is_edge_manifold(&carved.mesh), "{case}");
                assert!(
                    view.wall.signed_volume() < 0.0,
                    "{case}: faces into the cavity"
                );
                if fill != Fill::Empty {
                    assert!(
                        view.struts
                            .as_ref()
                            .is_some_and(|s| !s.triangles.is_empty())
                    );
                }
            }
        }
    }
}

#[test]
fn a_ball_kept_solid_keeps_its_material() {
    let model = block();
    let (center, radius) = ([4.0f32, -3.0, 2.0], 7.0f32);
    let plan = CavityPlan {
        keep_solid: vec![KeepSolid::Ball {
            center,
            radius_mm: radius,
        }],
        ..CavityPlan::default()
    };
    let view = model.show(&plan, Control::none()).unwrap();
    let c = Vec3::new(center[0], center[1], center[2]);
    let mut on = 0;
    for p in &view.wall.positions {
        let inside = radius - p.sub(c).length();
        assert!(inside <= 0.05, "{p:?} is {inside} mm inside");
        if inside.abs() <= 0.05 {
            on += 1;
        }
    }
    assert!(on > 50, "{on} on the ball");
    let plain = model.show(&CavityPlan::default(), Control::none()).unwrap();
    assert!(view.counts.cavity_volume_mm3 < plain.counts.cavity_volume_mm3);
}

#[test]
fn a_drain_from_below_opens_the_cavity_and_a_short_one_is_left_out() {
    let model = block();
    let plan = CavityPlan::default();
    let plain = model.carve(&plan, &[], Control::none()).unwrap();
    let drain = DrainSpec::new([0.7, -1.3, -20.0], [0.0, 0.0, 1.0], 1.5);
    let carved = model.carve(&plan, &[drain], Control::none()).unwrap();
    assert!(carved.drains[0].opens);
    assert!(is_edge_manifold(&carved.mesh));
    assert_eq!(corner_pieces(&carved.mesh).1, 1);
    let mut short = drain;
    short.depth = DrainDepth::Set(1.0);
    let left = model.carve(&plan, &[short], Control::none()).unwrap();
    assert!(!left.drains[0].opens);
    assert_eq!(left.mesh, plain.mesh);
}

/// The struts each a closed shell facing out, inside the model, each held
/// by the wall or by one that is.
fn check_struts(model: &HollowModel, plan: &CavityPlan) -> Vec<IndexedMesh> {
    let view = model.show(plan, Control::none()).unwrap();
    let struts = view.struts.clone().unwrap();
    assert!(is_edge_manifold(&struts));
    let (labels, count) = edge_pieces(&struts);
    assert!(count > 3, "{count} struts");
    let wall_tree = Surface::new(&view.wall);
    let source_tree = model.volume().source_surface();
    let mut shells = vec![IndexedMesh::default(); count];
    for (tri, &l) in struts.triangles.iter().zip(&labels) {
        shells[l as usize].triangles.push(*tri);
    }
    for shell in &mut shells {
        shell.positions = struts.positions.clone();
        shell.drop_unused_corners();
        assert!(shell.signed_volume() > 0.0, "a strut faces out");
        for &p in &shell.positions {
            assert!(source_tree.contains(p), "{p:?} is outside the model");
            assert!(
                source_tree.nearest(p, 0.5 * plan.wall_mm - 1e-3).is_none(),
                "{p:?} is too near the skin"
            );
        }
    }
    let mut holds: Vec<bool> = shells
        .iter()
        .map(|s| s.positions.iter().any(|&p| !wall_tree.contains(p)))
        .collect();
    loop {
        let mut changed = false;
        for i in 0..shells.len() {
            if !holds[i]
                && (0..shells.len()).any(|j| holds[j] && surfaces_cross(&shells[i], &shells[j]))
            {
                holds[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    assert!(holds.iter().all(|h| *h), "a strut floats");
    let carved = model.carve(plan, &[], Control::none()).unwrap();
    assert!(is_edge_manifold(&carved.mesh));
    shells
}

/// Each strut's direction, from the middle of one end's ring to the other's
/// (a strut's corners are its two rings, in order).
fn strut_axes(struts: &[IndexedMesh]) -> Vec<Vec3> {
    struts
        .iter()
        .map(|s| {
            let half = s.positions.len() / 2;
            let middle = |ring: &[Vec3]| {
                ring.iter()
                    .fold(Vec3::ZERO, |a, &p| a.add(p))
                    .scale(1.0 / ring.len() as f32)
            };
            middle(&s.positions[half..]).sub(middle(&s.positions[..half]))
        })
        .collect()
}

#[test]
fn columns_stand_upright_and_a_lattice_climbs() {
    let model = block();
    let columns = check_struts(&model, &struts(StrutStyle::Columns));
    for d in strut_axes(&columns) {
        assert!(d.x.abs() < 1e-3 && d.y.abs() < 1e-3 && d.z > 0.0, "{d:?}");
    }
    let lattice = check_struts(&model, &struts(StrutStyle::Lattice));
    let least = LATTICE_CLIMB_DEG.to_radians().sin() - 1e-3;
    for d in strut_axes(&lattice) {
        assert!(d.z.abs() / d.length() >= least, "{d:?}");
    }
    // Every radius and spacing the app offers works.
    for (spacing_mm, radius_mm) in [(1.0, 0.1), (30.0, 5.0), (3.0, 2.5), (12.0, 0.1)] {
        for style in [StrutStyle::Lattice, StrutStyle::Columns] {
            let plan = CavityPlan {
                fill: Fill::Struts {
                    style,
                    spacing_mm,
                    radius_mm,
                },
                ..CavityPlan::default()
            };
            let carved = model.carve(&plan, &[], Control::none()).unwrap();
            assert!(is_edge_manifold(&carved.mesh), "{plan:?}");
        }
    }
}

#[test]
fn a_stop_stops_and_every_stage_is_told_once_in_order() {
    let token = CancelToken::new();
    token.cancel();
    let stopped = HollowModel::prepare(
        icosphere(20.0, 3),
        &GridAsk::default(),
        None,
        Control::new(Some(&token), None),
    );
    assert_eq!(stopped.unwrap_err(), HollowFailure::Cancelled);
    let seen = Mutex::new(Vec::new());
    let note = |stage: Stage| seen.lock().unwrap().push(stage);
    let take = || std::mem::take(&mut *seen.lock().unwrap());
    let model = HollowModel::prepare(
        icosphere(20.0, 3),
        &GridAsk::default(),
        None,
        Control::new(None, Some(&note)),
    )
    .unwrap();
    assert_eq!(
        take(),
        [Stage::Crossings, Stage::Inside, Stage::Depth, Stage::Wall]
    );
    let plan = CavityPlan::default();
    let ctl = Control::new(None, Some(&note));
    model.show(&plan, ctl).unwrap();
    assert_eq!(take(), [Stage::Wall, Stage::Keep, Stage::Contour]);
    let drain = DrainSpec::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.5);
    // From the cavity kept, the same stages.
    model.carve(&plan, &[drain], ctl).unwrap();
    assert_eq!(
        take(),
        [
            Stage::Wall,
            Stage::Keep,
            Stage::Contour,
            Stage::Join,
            Stage::Drains,
            Stage::Check
        ]
    );
    let lattice = struts(StrutStyle::Lattice);
    model.carve(&lattice, &[], ctl).unwrap();
    assert_eq!(
        take(),
        [
            Stage::Wall,
            Stage::Keep,
            Stage::Contour,
            Stage::Infill,
            Stage::Join,
            Stage::Check
        ]
    );
    assert_eq!(
        model
            .carve(&plan, &[], Control::new(Some(&token), None))
            .unwrap_err(),
        HollowFailure::Cancelled
    );
    // Stopped, nothing was kept of it: the lattice's cavity is still there.
    assert_eq!(model.cached_cavity().unwrap().0, lattice);
}

#[test]
fn separate_bodies_get_a_cavity_each() {
    let two = merged(&[
        tessellated_box([-30.0, -10.0, -10.0], [-5.0, 10.0, 10.0], 6),
        tessellated_box([5.0, -10.0, -10.0], [30.0, 10.0, 10.0], 6),
    ]);
    let model = HollowModel::prepare(two, &GridAsk::default(), None, Control::none()).unwrap();
    let carved = model
        .carve(&CavityPlan::default(), &[], Control::none())
        .unwrap();
    assert_eq!(corner_pieces(&carved.cavity).1, 2);
    assert!(is_edge_manifold(&carved.mesh));
}

#[test]
fn the_same_request_gives_the_same_bits_on_any_thread_count() {
    let plan = struts(StrutStyle::Lattice);
    let drain = DrainSpec::new([0.3, 0.2, -20.0], [0.0, 0.0, 1.0], 1.5);
    let run = || {
        let model = block();
        model.carve(&plan, &[drain], Control::none()).unwrap()
    };
    let one = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(run);
    let many = run();
    assert_eq!(one.mesh, many.mesh);
    assert_eq!(one.cavity, many.cavity);
    assert_eq!(one.drains, many.drains);
}

#[test]
fn a_plate_too_thin_for_the_wall_has_no_room() {
    let plate = tessellated_box([-20.0, -20.0, 0.0], [20.0, 20.0, 3.5], 4);
    let model =
        HollowModel::prepare(plate.clone(), &GridAsk::default(), None, Control::none()).unwrap();
    let plan = CavityPlan::default();
    let view = model.show(&plan, Control::none()).unwrap();
    assert_eq!(view.counts.cavity_cells, 0);
    assert!(view.wall.triangles.is_empty());
    let carved = model.carve(&plan, &[], Control::none()).unwrap();
    assert_eq!(carved.counts.cavity_cells, 0);
    assert_eq!(carved.mesh, plate);
}
