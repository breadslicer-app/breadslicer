use super::*;
use crate::control::CancelToken;
use crate::drains::{DEFAULT_PLUG_CLEARANCE_MM, DrainDepth, Opening, drain_line, strut_cutter};
use crate::grid::{
    CELL_COST_BYTES, DEFAULT_CELL_MM, DEFAULT_GRID_BUDGET_BYTES, GridLimit, VoxelGrid,
};
use crate::plan::{KeepSolid, StrutStyle};
use crate::shapes::{sphere, tessellated_box};
use crate::shells::surfaces_cross;
use crate::solid::LassoRegion;
use crate::topology::{corner_pieces, is_edge_manifold};

fn sphere_session(voxel: f32) -> HollowModel {
    let request = GridAsk {
        cell_mm: voxel,
        ..GridAsk::default()
    };
    HollowModel::prepare(sphere(20.0, 3), &request, None, Control::none())
        .expect("a ball voxelizes")
}

#[test]
fn a_long_model_keeps_the_requested_cell() {
    // 265 mm, the research's whale at twice its size: a bound on the cells
    // per side once turned it into 1.38 mm cells (#263).
    let long = tessellated_box([0.0, 0.0, 0.0], [265.0, 30.0, 20.0], 1);
    let session = HollowModel::prepare(long, &GridAsk::default(), None, Control::none()).unwrap();
    let grid = session.grid();
    assert_eq!(grid.limit, None);
    assert!(
        (grid.cell_mm - DEFAULT_CELL_MM).abs() < 1e-3,
        "{}",
        grid.cell_mm
    );
    assert!(
        (grid.cell_mm * f32::from(grid.cells_on_longest_side) - 265.0).abs() < 1e-2,
        "{grid:?}"
    );
}

#[test]
fn a_cube_that_keeps_the_default_cell_fits_the_default_memory() {
    // The largest cube the default budget holds at the default cell, as
    // DEFAULT_GRID_BUDGET_BYTES states it.
    let cube = crate::mesh::Aabb {
        min: Vec3::new(0.0, 0.0, 0.0),
        max: Vec3::new(230.0, 230.0, 230.0),
    };
    // The cell built is the side over the nearest whole count of cells.
    let cells = (230.0 / DEFAULT_CELL_MM).round();
    let grid = VoxelGrid::around(&cube, 230.0 / cells);
    assert!(grid.len() * CELL_COST_BYTES <= DEFAULT_GRID_BUDGET_BYTES);
    let session = HollowModel::prepare(
        tessellated_box([0.0; 3], [230.0; 3], 1),
        &GridAsk::default(),
        Some(1),
        Control::none(),
    );
    // Not built (a cell limit of one refuses it before allocating), but
    // chosen without coarsening: the refusal names the default grid.
    assert_eq!(
        session.unwrap_err(),
        HollowFailure::GridTooLarge {
            cells: grid.len(),
            limit_cells: 1
        }
    );
}

#[test]
fn a_grid_over_the_memory_limit_gets_the_finest_voxel_that_fits() {
    // 40 mm at 0.1 mm wants 400 cells per side, 65 M cells; the budget
    // holds 1 M cells, under 100 per side with the margin.
    let limit_bytes = 1_000_000 * CELL_COST_BYTES;
    let request = GridAsk {
        cell_mm: 0.1,
        max_bytes: limit_bytes,
        ..GridAsk::default()
    };
    let sphere = sphere(20.0, 3);
    let bbox = sphere.bbox();
    let session = HollowModel::prepare(sphere, &request, None, Control::none()).unwrap();
    let grid = session.grid();
    assert_eq!(
        grid.limit,
        Some(GridLimit::OverMemory {
            wanted: 400,
            budget_bytes: limit_bytes
        })
    );
    assert!(grid.estimated_bytes <= limit_bytes);
    let extent = bbox.max.sub(bbox.min);
    let extent = extent.x.max(extent.y).max(extent.z);
    let cells = grid.cells_on_longest_side;
    let finer = VoxelGrid::around(&bbox, extent / f32::from(cells + 1));
    assert!(finer.len() * CELL_COST_BYTES > limit_bytes);
    // Two cells of margin on each side and one for the rounding: 95 a side.
    assert!((94..=96).contains(&cells), "{cells}");
    assert!((grid.cell_mm - extent / f32::from(cells)).abs() < 1e-4);
    // It still hollows.
    let preview = session
        .show(&CavityPlan::default(), Control::none())
        .unwrap();
    assert!(!preview.wall.triangles.is_empty());
}

/// A 40 mm cube, hollowed with the default 2 mm wall.
fn cube_session() -> HollowModel {
    let block = tessellated_box([-20.0; 3], [20.0; 3], 8);
    HollowModel::prepare(block, &GridAsk::default(), None, Control::none()).unwrap()
}

#[test]
fn a_drain_that_misses_the_cavity_does_not_drill_through() {
    // Up from the bottom inside the side wall: the axis never meets the
    // cavity, and the far side is the top face, 40 mm away (#264).
    let session = cube_session();
    let settings = CavityPlan::default();
    let drain = DrainSpec::new([19.0, 19.0, -20.0], [0.0, 0.0, 1.0], 0.5);
    let applied = session.carve(&settings, &[drain], Control::none()).unwrap();
    let report = applied.drains[0];
    assert!(!report.opens, "{report:?}");
    let without = session.carve(&settings, &[], Control::none()).unwrap();
    assert_eq!(applied.mesh, without.mesh, "the model is left whole");
    assert_eq!(corner_pieces(&applied.mesh).1, 2);
}

#[test]
fn a_drain_that_misses_does_not_stop_the_others() {
    let session = cube_session();
    let settings = CavityPlan::default();
    let miss = DrainSpec::new([19.0, 19.0, -20.0], [0.0, 0.0, 1.0], 0.5);
    let opens = DrainSpec::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.5);
    let applied = session
        .carve(&settings, &[miss, opens], Control::none())
        .unwrap();
    assert!(!applied.drains[0].opens);
    assert!(applied.drains[1].opens);
    assert!(is_edge_manifold(&applied.mesh));
    assert_eq!(
        corner_pieces(&applied.mesh).1,
        1,
        "drained through the bottom"
    );
}

#[test]
fn a_drain_through_an_arm_into_the_body_is_not_cut() {
    // A 3 mm arm (too thin to hollow) 2 mm off the side of the cube: from
    // the arm's far face the axis crosses the arm and the gap before the
    // body's cavity, and would drill through the arm.
    let arm = tessellated_box([22.0, -5.0, -5.0], [25.0, 5.0, 5.0], 2);
    let body = tessellated_box([-20.0; 3], [20.0; 3], 8);
    let session = HollowModel::prepare(
        crate::shapes::merged(&[arm, body]),
        &GridAsk::default(),
        None,
        Control::none(),
    )
    .unwrap();
    let settings = CavityPlan::default();
    let drain = DrainSpec::new([25.0, 0.5, 0.5], [-1.0, 0.0, 0.0], 1.0);
    let applied = session.carve(&settings, &[drain], Control::none()).unwrap();
    assert!(!applied.drains[0].opens, "{:?}", applied.drains);
    let without = session.carve(&settings, &[], Control::none()).unwrap();
    assert_eq!(applied.mesh, without.mesh);
}

#[test]
fn an_axis_between_two_triangles_stops_at_the_cavity() {
    // Along -X from (20, 0, 0) the axis slips between the icosphere's
    // triangles without a hit; the depth still stops past the 2 mm wall
    // instead of running to the far side of the cavity.
    let session = sphere_session(0.65);
    let drain = DrainSpec::new([20.0, 0.0, 0.0], [-1.0, 0.0, 0.0], 1.5);
    let applied = session
        .carve(&CavityPlan::default(), &[drain], Control::none())
        .unwrap();
    let report = applied.drains[0];
    assert!(report.opens, "{report:?}");
    assert!((2.0..=3.0).contains(&report.depth_mm), "{report:?}");
    assert!(is_edge_manifold(&applied.mesh));
    assert_eq!(corner_pieces(&applied.mesh).1, 1);
}

#[test]
fn drains_are_measured_on_the_hollow_before_any_cut() {
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    let first = DrainSpec::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.5);
    let second = DrainSpec::new([20.0, 0.0, 0.0], [-1.0, 0.0, 0.0], 1.5);
    let both = session
        .carve(&settings, &[first, second], Control::none())
        .unwrap();
    let alone = session
        .carve(&settings, &[second], Control::none())
        .unwrap();
    assert_eq!(both.drains[1], alone.drains[0]);
    assert!(both.drains.iter().all(|d| d.opens));
}

/// The wall at each vertex of `cavity`: its distance to the session's source.
fn walls(session: &HollowModel, cavity: &IndexedMesh) -> Vec<f32> {
    let tree = session.volume().source_surface();
    let mut walls: Vec<f32> = cavity
        .positions
        .iter()
        .map(|&p| tree.nearest(p, 1e6).unwrap())
        .collect();
    walls.sort_by(f32::total_cmp);
    walls
}

fn quantile(sorted: &[f32], q: f32) -> f32 {
    sorted[((sorted.len() - 1) as f32 * q).round() as usize]
}

/// The preview's wall is the one asked for: the median within 0.01 mm, the
/// thinnest within the interpolation between voxel centres (#265). The
/// chamfer field gave a median of 2.29 mm here, and as little as 1.93 mm
/// at a 0.3 mm voxel. The result's cavity is the preview's (#29).
#[test]
fn the_wall_is_the_requested_one() {
    let request = GridAsk {
        cell_mm: 0.65,
        ..GridAsk::default()
    };
    let session = HollowModel::prepare(sphere(20.0, 5), &request, None, Control::none()).unwrap();
    for wall in [1.5, 2.0, 3.0] {
        let settings = CavityPlan {
            wall_mm: wall,
            ..CavityPlan::default()
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        let previewed = walls(&session, &preview.wall);
        let (min, median) = (previewed[0], quantile(&previewed, 0.5));
        assert!(
            (median - wall).abs() <= 0.01,
            "wall {wall}: median {median}"
        );
        assert!(min >= wall - 0.1, "wall {wall}: min {min}");
        let applied = session.carve(&settings, &[], Control::none()).unwrap();
        let applied_min = walls(&session, &applied.cavity)[0];
        assert!(
            applied_min >= wall - 0.1,
            "wall {wall}: applied min {applied_min}"
        );
    }
}

/// Two blocks joined by a bar whose cavity is a channel a voxel or two wide:
/// the result keeps it open, one cavity, not sealed pockets no drain reaches.
#[test]
fn a_narrow_channel_leaves_one_cavity() {
    let dumbbell = crate::shapes::merged(&[
        tessellated_box([-25.0, -10.0, -10.0], [-5.0, 10.0, 10.0], 6),
        tessellated_box([-5.5, -2.6, -2.6], [5.5, 2.6, 2.6], 6),
        tessellated_box([5.0, -10.0, -10.0], [25.0, 10.0, 10.0], 6),
    ]);
    let session =
        HollowModel::prepare(dumbbell, &GridAsk::default(), None, Control::none()).unwrap();
    let settings = CavityPlan::default();
    let preview = session.show(&settings, Control::none()).unwrap();
    assert_eq!(corner_pieces(&preview.wall).1, 1);
    let applied = session.carve(&settings, &[], Control::none()).unwrap();
    assert!(is_edge_manifold(&applied.mesh));
    assert_eq!(corner_pieces(&applied.cavity).1, 1);
}

/// A preview or an apply does not depend on the walls asked for before it
/// on the same session.
#[test]
fn an_earlier_wall_does_not_change_a_later_one() {
    let thin = CavityPlan::default();
    let thick = CavityPlan {
        wall_mm: 4.0,
        ..CavityPlan::default()
    };
    let fresh = sphere_session(0.65);
    let preview = fresh.show(&thin, Control::none()).unwrap();
    let applied = fresh.carve(&thin, &[], Control::none()).unwrap();

    let used = sphere_session(0.65);
    used.show(&thick, Control::none()).unwrap();
    assert_eq!(
        used.show(&thin, Control::none()).unwrap().wall,
        preview.wall
    );
    assert_eq!(
        used.carve(&thin, &[], Control::none()).unwrap().mesh,
        applied.mesh
    );
}

/// A preview cancelled while measuring the wall leaves the session as it
/// was: the next one measures again and gets the same cavity.
#[test]
fn a_cancelled_wall_measure_keeps_nothing() {
    let token = CancelToken::new();
    token.cancel();
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    let err = session
        .show(&settings, Control::new(Some(&token), None))
        .unwrap_err();
    assert_eq!(err, HollowFailure::Cancelled);
    assert!(session.measured_wall().is_none());
    assert!(session.cached_cavity().is_none());
    let preview = session.show(&settings, Control::none()).unwrap();
    let fresh = sphere_session(0.65)
        .show(&settings, Control::none())
        .unwrap();
    assert_eq!(preview.wall, fresh.wall);
}

/// A triangle by the bits of its corners, from its smallest corner on, so
/// the same triangle in two meshes gives the same key.
fn triangle_key(mesh: &IndexedMesh, tri: [u32; 3]) -> [u32; 9] {
    let corners = tri.map(|i| mesh.positions[i as usize].to_array().map(f32::to_bits));
    let first = (0..3).min_by_key(|&k| corners[k]).unwrap();
    std::array::from_fn(|i| corners[(first + i / 3) % 3][i % 3])
}

/// Every triangle of `part` is in `whole`, corner for corner.
fn contains_every_triangle(whole: &IndexedMesh, part: &IndexedMesh) -> bool {
    let all: std::collections::HashSet<[u32; 9]> = whole
        .triangles
        .iter()
        .map(|&t| triangle_key(whole, t))
        .collect();
    part.triangles
        .iter()
        .all(|&t| all.contains(&triangle_key(part, t)))
}

/// A 40 x 30 x 30 mm block with a 3 mm fin 20 mm tall on top, as one
/// closed shell (#264's test piece): a T in x-z, 30 mm deep in y. With a
/// 1 mm wall the fin holds a channel a voxel or two wide.
fn finned_block() -> IndexedMesh {
    let outline: [(f32, f32); 8] = [
        (0.0, 0.0),
        (40.0, 0.0),
        (40.0, 30.0),
        (21.5, 30.0),
        (21.5, 50.0),
        (18.5, 50.0),
        (18.5, 30.0),
        (0.0, 30.0),
    ];
    let n = outline.len() as u32;
    let mut positions = Vec::new();
    for y in [0.0, 30.0] {
        positions.extend(outline.iter().map(|&(x, z)| Vec3::new(x, y, z)));
    }
    // The outline split at its own corners: no corner lies on another
    // triangle's edge.
    let cap: [[u32; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 3],
        [6, 3, 4],
        [6, 4, 5],
        [0, 3, 6],
        [0, 6, 7],
    ];
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for [a, b, c] in cap {
        triangles.push([a, c, b]);
        triangles.push([a + n, b + n, c + n]);
    }
    for i in 0..n {
        let j = (i + 1) % n;
        triangles.push([i, j, j + n]);
        triangles.push([i, j + n, i + n]);
    }
    let mut mesh = IndexedMesh::new(positions, triangles);
    if mesh.signed_volume() < 0.0 {
        for tri in &mut mesh.triangles {
            tri.swap(1, 2);
        }
    }
    assert!(is_edge_manifold(&mesh));
    mesh
}

/// The hollow's cavity is the one the preview shows, vertex for vertex (#29,
/// Damian's rule: the preview is the reference, 0.000 mm): for any model and
/// settings, the result carries the preview's cavity triangles exactly, is
/// closed, and its wall is nowhere thinner than asked (within the
/// interpolation between voxel centres).
#[test]
fn the_result_is_the_preview() {
    let dumbbell = crate::shapes::merged(&[
        tessellated_box([-25.0, -10.0, -10.0], [-5.0, 10.0, 10.0], 6),
        tessellated_box([-5.5, -2.6, -2.6], [5.5, 2.6, 2.6], 6),
        tessellated_box([5.0, -10.0, -10.0], [25.0, 10.0, 10.0], 6),
    ]);
    let mut turned = tessellated_box([-20.0; 3], [20.0; 3], 16);
    let (a, b) = (30f32.to_radians(), 20f32.to_radians());
    for p in &mut turned.positions {
        let (x, y, z) = (
            p.x * a.cos() - p.y * a.sin(),
            p.x * a.sin() + p.y * a.cos(),
            p.z,
        );
        *p = Vec3::new(x, y * b.cos() - z * b.sin(), y * b.sin() + z * b.cos());
    }
    // The dumbbell is three overlapping boxes: its inner faces count as
    // surface for the wall, and the measure below would read them too.
    let models = [
        ("sphere", sphere(20.0, 5), true),
        ("turned cube", turned, true),
        ("finned block", finned_block(), true),
        ("dumbbell", dumbbell, false),
    ];
    let lattice = Fill::Struts {
        style: StrutStyle::Lattice,
        spacing_mm: 6.0,
        radius_mm: 0.6,
    };
    for (name, model, one_shell) in models {
        // A finer voxel on the cube, whose faces do not follow the grid.
        let voxels: &[f32] = if name == "turned cube" {
            &[0.65, 0.4]
        } else {
            &[0.65]
        };
        for &voxel in voxels {
            let request = GridAsk {
                cell_mm: voxel,
                ..GridAsk::default()
            };
            let session =
                HollowModel::prepare(model.clone(), &request, None, Control::none()).unwrap();
            for (wall, fill, solid) in [
                (2.0, Fill::Empty, false),
                (1.0, Fill::Empty, false),
                (3.0, Fill::Empty, true),
                (2.0, lattice, false),
            ] {
                let settings = CavityPlan {
                    fill,
                    wall_mm: wall,
                    keep_solid: if solid {
                        vec![KeepSolid::Ball {
                            center: [0.0, 0.0, 0.0],
                            radius_mm: 6.0,
                        }]
                    } else {
                        Vec::new()
                    },
                    // The narrowest channel kept (#454) holds the preview
                    // to the result too.
                    min_channel_mm: if solid { 0.0 } else { 2.0 },
                };
                let case = format!("{name}, voxel {voxel}, wall {wall}, {fill:?}, solid {solid}");
                let preview = session.show(&settings, Control::none()).unwrap();
                let applied = session.carve(&settings, &[], Control::none()).unwrap();
                let shown = match &preview.struts {
                    Some(infill) => preview.wall.joined(infill),
                    None => preview.wall.clone(),
                };
                assert_eq!(applied.cavity, shown, "{case}");
                if wall == 2.0 && fill == Fill::Empty {
                    // A fresh session, as when the hollow runs without its
                    // preview (another job, a file opened): the same mesh.
                    let fresh =
                        HollowModel::prepare(model.clone(), &request, None, Control::none())
                            .unwrap()
                            .carve(&settings, &[], Control::none())
                            .unwrap();
                    assert_eq!(fresh.mesh, applied.mesh, "{case}");
                }
                assert!(contains_every_triangle(&applied.mesh, &shown), "{case}");
                assert_eq!(
                    applied.mesh.triangle_count(),
                    session.source().triangle_count() + shown.triangle_count(),
                    "{case}: the source and the cavity, nothing else"
                );
                assert!(is_edge_manifold(&applied.mesh), "{case}");
                assert_eq!(applied.counts.cavity_cells, preview.counts.cavity_cells);
                if one_shell && !preview.wall.triangles.is_empty() {
                    let thinnest = walls(&session, &preview.wall)[0];
                    assert!(thinnest >= wall - 0.1, "{case}: wall {thinnest}");
                }
            }
        }
    }
}

/// With drains the result is the preview's cavity with the drains cut: every
/// cavity triangle away from the drains is in it unchanged.
#[test]
fn drains_cut_the_previewed_cavity() {
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    let preview = session.show(&settings, Control::none()).unwrap();
    let drain = DrainSpec::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.5);
    let applied = session.carve(&settings, &[drain], Control::none()).unwrap();
    assert!(applied.drains[0].opens);
    assert_eq!(applied.cavity, preview.wall);
    let far: Vec<[u32; 3]> = preview
        .wall
        .triangles
        .iter()
        .copied()
        .filter(|t| {
            t.iter().all(|&i| {
                let p = preview.wall.positions[i as usize];
                p.x.hypot(p.y) > 4.0 || p.z > -10.0
            })
        })
        .collect();
    assert!(far.len() > preview.wall.triangle_count() / 2);
    let far = IndexedMesh::new(preview.wall.positions.clone(), far);
    assert!(contains_every_triangle(&applied.mesh, &far));
}

/// An apply right after its preview takes the preview's cavity instead of
/// building it again, and still reports every stage and still cancels.
#[test]
fn an_apply_after_its_preview_reuses_the_cavity() {
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    session.show(&settings, Control::none()).unwrap();
    let (_, cached) = session.cached_cavity().unwrap();
    let token = CancelToken::new();
    token.cancel();
    let err = session
        .carve(&settings, &[], Control::new(Some(&token), None))
        .unwrap_err();
    assert_eq!(err, HollowFailure::Cancelled);
    session.carve(&settings, &[], Control::none()).unwrap();
    assert!(Arc::ptr_eq(&session.cached_cavity().unwrap().1, &cached));
    // Other settings build their own, which then takes the place.
    let thick = CavityPlan {
        wall_mm: 3.0,
        ..CavityPlan::default()
    };
    session.carve(&thick, &[], Control::none()).unwrap();
    let (built_for, other) = session.cached_cavity().unwrap();
    assert_eq!(built_for, thick);
    assert!(!Arc::ptr_eq(&other, &cached));
}

/// The fin of #264: wherever the preview shows the channel in the fin, a
/// drain into it is drilled, up to its tip. Before #29 the result's cavity
/// stopped lower than the preview's, and the drain was refused as not
/// reaching the cavity.
#[test]
fn a_drain_where_the_preview_shows_cavity_is_drilled() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    let settings = CavityPlan {
        wall_mm: 1.0,
        ..CavityPlan::default()
    };
    let preview = session.show(&settings, Control::none()).unwrap();
    // The highest point of the channel the preview shows in the fin.
    let top = preview
        .wall
        .positions
        .iter()
        .copied()
        .filter(|p| p.z > 32.0)
        .max_by(|a, b| a.z.total_cmp(&b.z))
        .expect("the preview shows a channel in the fin");
    // Just under the tip: before #29 the hollow's channel stopped 0.3 mm
    // lower than the preview's (48.65 against 48.96 mm), and a drain here
    // was refused.
    let z = top.z - 0.15;
    assert!(z > 40.0, "the channel reaches up the fin: {top:?}");
    // From the fin's side, straight in, where the preview shows the channel.
    let center = [21.5, top.y.clamp(5.0, 25.0), z];
    let direction = Vec3::new(-1.0, 0.0, 0.0);
    let cavity_tree = Surface::new(&preview.wall);
    assert!(
        !cavity_tree
            .distances(Vec3::new(center[0] + 0.3, center[1], z), direction)
            .is_empty(),
        "the axis meets the previewed channel"
    );
    let drain = DrainSpec::new(center, direction.to_array(), 0.5);
    let applied = session.carve(&settings, &[drain], Control::none()).unwrap();
    assert!(applied.drains[0].opens, "{:?}", applied.drains[0]);
    assert!(is_edge_manifold(&applied.mesh));
    assert_eq!(corner_pieces(&applied.mesh).1, 1, "the channel drains out");
}

/// Drains on every side of the finned block, apart so their cuts never
/// overlap: on the fin (both faces, up to just under its tip, and the tip)
/// and on the body.
fn drains_around_the_fin() -> Vec<DrainSpec> {
    let mut drains = Vec::new();
    for y in [5.0, 15.0, 25.0] {
        for z in [33.0, 37.0, 41.0, 45.0, 48.8] {
            drains.push(DrainSpec::new([21.5, y, z], [-1.0, 0.0, 0.0], 0.5));
            drains.push(DrainSpec::new([18.5, y + 2.0, z], [1.0, 0.0, 0.0], 0.5));
        }
        // Off the diagonals of the block's two-triangle faces.
        for z in [7.0, 13.0, 22.0] {
            drains.push(DrainSpec::new([0.0, y, z], [1.0, 0.0, 0.0], 1.5));
            drains.push(DrainSpec::new([40.0, y, z], [-1.0, 0.0, 0.0], 1.5));
        }
        for x in [10.0, 30.0] {
            drains.push(DrainSpec::new([x, y, 0.0], [0.0, 0.0, 1.0], 1.5));
            drains.push(DrainSpec::new([x, y, 30.0], [0.0, 0.0, -1.0], 1.5));
        }
    }
    for y in [10.0, 20.0] {
        drains.push(DrainSpec::new([20.0, y, 50.0], [0.0, 0.0, -1.0], 0.5));
    }
    drains
}

/// The check a hover asks (#302) is the one apply makes before cutting:
/// on the fin of #264 and on the body, with a channel in the fin (1 mm
/// wall) and without (2 mm), hollow and with infill, every drain the query
/// says reaches the cavity is cut, and every one it says misses is left
/// out. Both kinds occur.
#[test]
fn a_drain_report_is_what_apply_does() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    let drains = drains_around_the_fin();
    let lattice = Fill::Struts {
        style: StrutStyle::Lattice,
        spacing_mm: 6.0,
        radius_mm: 0.6,
    };
    let (mut opens, mut misses) = (0, 0);
    for (wall, fill) in [(1.0, Fill::Empty), (2.0, Fill::Empty), (2.0, lattice)] {
        let settings = CavityPlan {
            fill,
            wall_mm: wall,
            ..CavityPlan::default()
        };
        session.show(&settings, Control::none()).unwrap();
        let asked: Vec<DrainCheck> = drains
            .iter()
            .map(|hole| {
                session
                    .check_drain(&settings, hole)
                    .expect("the cavity is here")
            })
            .collect();
        let applied = session.carve(&settings, &drains, Control::none()).unwrap();
        assert_eq!(asked, applied.drains, "wall {wall}, {fill:?}");
        assert!(is_edge_manifold(&applied.mesh));
        // Into the fin's side: a channel behind it with the 1 mm wall; with
        // 2 the fin is solid, and the axis comes out its other side.
        let side = drains
            .iter()
            .position(|d| d.center == [21.5, 15.0, 41.0])
            .unwrap();
        assert_eq!(asked[side].opens, wall < 1.5, "wall {wall}");
        opens += asked.iter().filter(|r| r.opens).count();
        misses += asked.iter().filter(|r| !r.opens).count();
    }
    assert!(opens > 0 && misses > 0, "{opens} open, {misses} miss");
}

/// Infill beams cross one another and run into the wall, where they used to
/// break the cut of every drain that opens (#321). With Lattice and Pillars,
/// thin and thick beams, a drain opens exactly where it does without infill
/// (the beams do not stand for the cavity), every one that opens is cut
/// clear through the wall, and the result stays closed.
#[test]
fn drains_open_through_infill() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    // The fin's tip drains have a cutter corner on the diagonal of its top
    // (#330).
    let mut drains: Vec<DrainSpec> = drains_around_the_fin();
    // Short of the 2 mm wall: beams run up to 1.2 mm into it, and must not
    // pass for the cavity.
    for x in [10.0, 30.0] {
        let mut short = DrainSpec::new([x, 15.0, 0.0], [0.0, 0.0, 1.0], 1.5);
        short.depth = DrainDepth::Set(1.6);
        drains.push(short);
    }
    let mut opens = 0;
    for (pattern, radius_mm) in [
        (StrutStyle::Lattice, 0.6),
        (StrutStyle::Lattice, 1.5),
        (StrutStyle::Columns, 0.6),
        (StrutStyle::Columns, 1.5),
    ] {
        let hollow = CavityPlan::default();
        session.show(&hollow, Control::none()).unwrap();
        let without: Vec<DrainCheck> = drains
            .iter()
            .map(|hole| session.check_drain(&hollow, hole).unwrap())
            .collect();
        let settings = CavityPlan {
            fill: Fill::Struts {
                style: pattern,
                spacing_mm: 6.0,
                radius_mm,
            },
            ..hollow
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        let asked: Vec<DrainCheck> = drains
            .iter()
            .map(|hole| session.check_drain(&settings, hole).unwrap())
            .collect();
        let case = format!("{pattern:?} {radius_mm}");
        assert_eq!(without, asked, "{case}");
        let applied = session.carve(&settings, &drains, Control::none()).unwrap();
        assert_eq!(asked, applied.drains, "{case}");
        assert!(is_edge_manifold(&applied.mesh), "{case}");
        assert!(corner_pieces(&applied.mesh).1 > 2, "{case}: beams are kept");

        // Along each axis that opens, nothing is left from just outside the
        // model to the cavity: the hole goes clear through.
        let wall_tree = Surface::new(&preview.wall);
        let out_tree = Surface::new(&applied.mesh);
        for (hole, report) in drains.iter().zip(&asked) {
            if !report.opens {
                continue;
            }
            let (center, axis) = drain_line(hole).unwrap();
            let origin = center.sub(axis.scale(0.5));
            let to_wall = wall_tree.distances(origin, axis)[0];
            let first_left = out_tree
                .distances(origin, axis)
                .first()
                .copied()
                .unwrap_or(f32::INFINITY);
            assert!(
                first_left > to_wall + 0.05,
                "{case}: {hole:?} is plugged at {first_left} (wall at {to_wall})"
            );
            opens += 1;
        }
        assert!(
            asked
                .iter()
                .zip(&drains)
                .any(|(r, d)| r.opens && d.depth == DrainDepth::Auto && d.center[2] == 0.0),
            "{case}: a drain opens from below"
        );
        assert!(
            asked
                .iter()
                .zip(&drains)
                .filter(|(_, d)| d.depth != DrainDepth::Auto)
                .all(|(r, _)| !r.opens),
            "{case}: a drain short of the wall stays out"
        );
    }
    assert!(opens > 40, "{opens}");
}

/// The other refusals of #264 read the same: an axis inside the side wall,
/// through an arm into the body, and a manual depth short of the cavity.
#[test]
fn a_drain_report_matches_apply_on_every_refusal() {
    let arm = tessellated_box([22.0, -5.0, -5.0], [25.0, 5.0, 5.0], 2);
    let body = tessellated_box([-20.0; 3], [20.0; 3], 8);
    let session = HollowModel::prepare(
        crate::shapes::merged(&[arm, body]),
        &GridAsk::default(),
        None,
        Control::none(),
    )
    .unwrap();
    let settings = CavityPlan::default();
    let mut shallow = DrainSpec::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.5);
    shallow.depth = DrainDepth::Set(0.5);
    let mut deep = shallow;
    deep.depth = DrainDepth::Set(4.0);
    let drains = [
        DrainSpec::new([19.0, 19.0, -20.0], [0.0, 0.0, 1.0], 0.5),
        DrainSpec::new([25.0, 0.5, 0.5], [-1.0, 0.0, 0.0], 1.0),
        DrainSpec::new([0.0, 20.0, 0.0], [0.0, -1.0, 0.0], 1.5),
        shallow,
    ];
    session.show(&settings, Control::none()).unwrap();
    let asked: Vec<DrainCheck> = drains
        .iter()
        .map(|hole| session.check_drain(&settings, hole).unwrap())
        .collect();
    let reaches: Vec<bool> = asked.iter().map(|r| r.opens).collect();
    assert_eq!(reaches, [false, false, true, false]);
    let applied = session.carve(&settings, &drains, Control::none()).unwrap();
    assert_eq!(asked, applied.drains);
    // The same spot deep enough opens: the depth is part of the geometry.
    assert!(session.check_drain(&settings, &deep).unwrap().opens);
}

/// With no cavity for these settings the query has no answer, and never
/// builds one: a hover must not stand for a preview.
#[test]
fn a_drain_report_needs_the_cavity_built() {
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    let drain = DrainSpec::new([0.0, 0.0, -20.0], [0.0, 0.0, 1.0], 1.5);
    assert_eq!(session.check_drain(&settings, &drain), None);
    assert!(!session.warm_drain_checks(&settings));
    assert!(session.cached_cavity().is_none(), "nothing was built");
    session.show(&settings, Control::none()).unwrap();
    assert!(session.warm_drain_checks(&settings));
    assert!(session.check_drain(&settings, &drain).unwrap().opens);
    // Another wall is another cavity, not built yet.
    let thick = CavityPlan {
        wall_mm: 3.0,
        ..CavityPlan::default()
    };
    assert_eq!(session.check_drain(&thick, &drain), None);
}

/// Every axis-parallel ray through `hole` (its axis, and six at half its
/// radius) that the preview's cavity wall meets within the drain's depth
/// goes clear through `out` up to that wall: nothing covers the hole.
/// Returns how many rays were checked.
fn assert_drain_open(
    hole: &DrainSpec,
    report: &DrainCheck,
    cavity: (&IndexedMesh, &Surface),
    out: (&IndexedMesh, &Surface),
    case: &str,
) -> usize {
    let (center, axis) = drain_line(hole).unwrap();
    let helper = if axis.z.abs() < 0.95 {
        Vec3::new(0.0, 0.0, 1.0)
    } else {
        Vec3::new(0.0, 1.0, 0.0)
    };
    let u = helper.cross(axis).normalized().unwrap();
    let v = axis.cross(u);
    let mut checked = 0;
    for k in 0..7 {
        let offset = if k == 0 {
            Vec3::ZERO
        } else {
            let a = std::f32::consts::TAU * k as f32 / 6.0 + 0.3;
            u.scale(a.cos())
                .add(v.scale(a.sin()))
                .scale(hole.radius_mm * 0.5)
        };
        let origin = center.add(offset).sub(axis.scale(0.5));
        let Some(&to_wall) = cavity.1.distances(origin, axis).first() else {
            continue;
        };
        // From half a millimetre out, as the depth is from the surface.
        if to_wall - 0.5 > report.depth_mm {
            continue;
        }
        let first = out
            .1
            .distances(origin, axis)
            .first()
            .copied()
            .unwrap_or(f32::INFINITY);
        assert!(
            first > to_wall + 0.02,
            "{case}: {hole:?} ray {k} is blocked at {first} (wall at {to_wall}), {report:?}"
        );
        checked += 1;
    }
    checked
}

/// No triangle has two corners at the same point: the slicer refuses a
/// zero-length edge.
fn no_zero_length_edges(mesh: &IndexedMesh) -> bool {
    mesh.triangles.iter().all(|t| {
        let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
        a != b && b != c && c != a
    })
}

/// #330: on the fin's top, a corner of each drain's cutter lies exactly on
/// the diagonal of the face. The first cut left a zero-area triangle there
/// and the second a fold over its hole; each now opens clear through, alone
/// or together, and the mesh stays closed.
#[test]
fn a_cutter_corner_on_a_face_diagonal_still_opens() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    let a = DrainSpec::new([20.0, 10.0, 50.0], [0.0, 0.0, -1.0], 0.5);
    let b = DrainSpec::new([20.0, 20.0, 50.0], [0.0, 0.0, -1.0], 0.5);
    for wall in [1.0, 2.0] {
        let settings = CavityPlan {
            wall_mm: wall,
            ..CavityPlan::default()
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        let cavity_tree = Surface::new(&preview.wall);
        for drains in [vec![a], vec![b], vec![a, b], vec![b, a]] {
            let case = format!("wall {wall}, {} drains", drains.len());
            let applied = session.carve(&settings, &drains, Control::none()).unwrap();
            assert!(is_edge_manifold(&applied.mesh), "{case}");
            assert!(no_zero_length_edges(&applied.mesh), "{case}");
            let out_tree = Surface::new(&applied.mesh);
            for (hole, report) in drains.iter().zip(&applied.drains) {
                assert!(report.opens, "{case}");
                let rays = assert_drain_open(
                    hole,
                    report,
                    (&preview.wall, &cavity_tree),
                    (&applied.mesh, &out_tree),
                    &case,
                );
                assert!(rays > 0, "{case}");
            }
        }
    }
}

/// #330, swept: drains whose cutter has a corner exactly on a diagonal of
/// the finned block's faces, or whose axis runs through one, or that sit a
/// hair off one, several cut in one apply, with assorted radii. Every one
/// that opens is open along every ray through it that meets the cavity, the
/// mesh stays closed without zero-length edges, and the drain report (#302)
/// is what apply did.
#[test]
fn drains_on_face_diagonals_open() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    // The diagonals of the faces, as (one end, other end, outward normal,
    // largest radius that fits around the middle of the diagonal).
    let p = Vec3::new;
    let diagonals: Vec<(Vec3, Vec3, Vec3, f32)> = vec![
        (p(0.0, 0.0, 0.0), p(40.0, 30.0, 0.0), p(0.0, 0.0, -1.0), 2.0),
        (
            p(40.0, 0.0, 0.0),
            p(40.0, 30.0, 30.0),
            p(1.0, 0.0, 0.0),
            2.0,
        ),
        (p(0.0, 0.0, 30.0), p(0.0, 30.0, 0.0), p(-1.0, 0.0, 0.0), 2.0),
        (
            p(40.0, 0.0, 30.0),
            p(21.5, 30.0, 30.0),
            p(0.0, 0.0, 1.0),
            2.0,
        ),
        (
            p(18.5, 0.0, 30.0),
            p(0.0, 30.0, 30.0),
            p(0.0, 0.0, 1.0),
            2.0,
        ),
        (
            p(21.5, 0.0, 30.0),
            p(21.5, 30.0, 50.0),
            p(1.0, 0.0, 0.0),
            1.0,
        ),
        (
            p(18.5, 0.0, 50.0),
            p(18.5, 30.0, 30.0),
            p(-1.0, 0.0, 0.0),
            1.0,
        ),
        (
            p(21.5, 0.0, 50.0),
            p(18.5, 30.0, 50.0),
            p(0.0, 0.0, 1.0),
            0.6,
        ),
        (p(0.0, 0.0, 0.0), p(40.0, 0.0, 30.0), p(0.0, -1.0, 0.0), 2.0),
        (p(0.0, 0.0, 0.0), p(18.5, 0.0, 30.0), p(0.0, -1.0, 0.0), 2.0),
        (
            p(0.0, 30.0, 0.0),
            p(21.5, 30.0, 30.0),
            p(0.0, 1.0, 0.0),
            2.0,
        ),
        (
            p(18.5, 30.0, 30.0),
            p(21.5, 30.0, 50.0),
            p(0.0, 1.0, 0.0),
            0.6,
        ),
    ];
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 24) as f32
    };
    let (mut opened, mut rays) = (0, 0);
    for wall in [1.0, 2.0] {
        let settings = CavityPlan {
            wall_mm: wall,
            ..CavityPlan::default()
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        let cavity_tree = Surface::new(&preview.wall);
        for round in 0..8 {
            // One drain on each of a few diagonals, cut in one apply.
            let mut drains = Vec::new();
            for (d, &(a, b, normal, max_radius)) in diagonals.iter().enumerate() {
                if (d + round) % 3 != 0 {
                    continue;
                }
                let on = a.add(b.sub(a).scale(0.3 + 0.4 * random()));
                let radius = 0.4 + (max_radius - 0.4) * random();
                let axis = normal.scale(-1.0);
                let center = match round % 4 {
                    // A corner of the cutter on the diagonal, placed as the
                    // cutter places its corners.
                    0 | 1 => {
                        let (u, v) = axis.frame();
                        let segments =
                            drain_sides(&DrainSpec::new(on.to_array(), axis.to_array(), radius));
                        let corner = (random() * segments as f32) as usize % segments;
                        let theta = std::f32::consts::TAU * corner as f32 / segments as f32;
                        on.sub(
                            u.scale(theta.cos() * radius)
                                .add(v.scale(theta.sin() * radius)),
                        )
                    }
                    // The axis through the diagonal.
                    2 => on,
                    // A hair off it.
                    _ => {
                        let along = b.sub(a).normalized().unwrap();
                        on.add(normal.cross(along).scale((random() - 0.5) * 2e-4))
                    }
                };
                drains.push(DrainSpec::new(center.to_array(), axis.to_array(), radius));
            }
            let case = format!("wall {wall}, round {round}");
            let asked: Vec<DrainCheck> = drains
                .iter()
                .map(|hole| session.check_drain(&settings, hole).unwrap())
                .collect();
            let applied = session.carve(&settings, &drains, Control::none()).unwrap();
            assert_eq!(asked, applied.drains, "{case}");
            assert!(is_edge_manifold(&applied.mesh), "{case}");
            assert!(no_zero_length_edges(&applied.mesh), "{case}");
            let out_tree = Surface::new(&applied.mesh);
            for (hole, report) in drains.iter().zip(&applied.drains) {
                if !report.opens {
                    continue;
                }
                opened += 1;
                rays += assert_drain_open(
                    hole,
                    report,
                    (&preview.wall, &cavity_tree),
                    (&applied.mesh, &out_tree),
                    &case,
                );
            }
        }
    }
    assert!(opened >= 40 && rays >= 200, "{opened} drains, {rays} rays");
}

/// Where rays along `axis` from `start` plus each of `offsets` first meet
/// `cavity`, the deepest of them.
fn deepest_entrance(
    cavity: (&IndexedMesh, &Surface),
    start: Vec3,
    axis: Vec3,
    offsets: &[Vec3],
) -> f32 {
    offsets
        .iter()
        .filter_map(|&offset| {
            let hits = cavity.1.distances(start.add(offset), axis);
            hits.first().copied()
        })
        .fold(0.0, f32::max)
}

/// #315: on a flat wall an automatic drain goes the wall plus 0.2 mm, on
/// every face of the cube, centred or not, for thin and thick walls, and the
/// hole is open clear through.
#[test]
fn an_auto_drain_goes_just_through_a_flat_wall() {
    let session = cube_session();
    let mut drains = Vec::new();
    for k in 0..3 {
        for sign in [-1.0f32, 1.0] {
            for (a, b) in [(0.0, 0.0), (3.3, -5.1)] {
                let mut center = [a, b, a - b];
                center[k] = 20.0 * sign;
                let mut direction = [0.0; 3];
                direction[k] = -sign;
                drains.push(DrainSpec::new(center, direction, 1.5));
            }
        }
    }
    for wall in [1.0, 2.0, 3.0] {
        let settings = CavityPlan {
            wall_mm: wall,
            ..CavityPlan::default()
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        let cavity_tree = Surface::new(&preview.wall);
        let applied = session.carve(&settings, &drains, Control::none()).unwrap();
        assert!(is_edge_manifold(&applied.mesh));
        let out_tree = Surface::new(&applied.mesh);
        for (hole, report) in drains.iter().zip(&applied.drains) {
            let case = format!("wall {wall}, {hole:?}, {report:?}");
            assert!(report.opens && report.depth_was_auto, "{case}");
            let (center, axis) = drain_line(hole).unwrap();
            let to_wall =
                deepest_entrance((&preview.wall, &cavity_tree), center, axis, &[Vec3::ZERO]);
            let past = report.depth_mm - to_wall;
            assert!(
                (0.199..=0.211).contains(&past),
                "{case}: {past} past the wall"
            );
            assert!(
                (report.depth_mm - (wall + 0.2)).abs() <= 0.1,
                "{case}: the wall is the one asked"
            );
            assert!(
                assert_drain_open(
                    hole,
                    report,
                    (&preview.wall, &cavity_tree),
                    (&applied.mesh, &out_tree),
                    &case,
                ) == 7,
                "{case}"
            );
        }
    }
}

/// #315's report: the side drain of the finned block, whose axis runs
/// along a box face of the cavity's surface tree, used to slip past the near wall to
/// the far one and get 39 mm. It goes the 2 mm wall and 0.2 mm, with and
/// without infill.
#[test]
fn an_axis_along_a_box_face_meets_the_near_wall() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    let hole = DrainSpec::new([40.0, 25.0, 7.0], [-1.0, 0.0, 0.0], 1.5);
    for fill in [
        Fill::Empty,
        Fill::Struts {
            style: StrutStyle::Columns,
            spacing_mm: 6.0,
            radius_mm: 0.6,
        },
    ] {
        let settings = CavityPlan {
            fill,
            ..CavityPlan::default()
        };
        session.show(&settings, Control::none()).unwrap();
        let report = session.check_drain(&settings, &hole).unwrap();
        assert!(report.opens, "{report:?}");
        assert!((2.1..=2.3).contains(&report.depth_mm), "{report:?}");
    }
}

/// #315 on a curve: on the sphere, straight in and at a slant, every ray
/// across the hole (48 just inside its prism, 24 halfway out) meets the
/// cavity wall before the drain ends, and the drain ends about 0.2 mm past
/// the deepest of them (the engine measures at the prism's corners, a
/// little further out): the least depth that opens the whole hole.
#[test]
fn an_auto_drain_opens_its_whole_hole_on_a_curve() {
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    let preview = session.show(&settings, Control::none()).unwrap();
    let cavity_tree = Surface::new(&preview.wall);
    let cavity = (&preview.wall, &cavity_tree);
    let mut drains = Vec::new();
    for (i, (theta, phi)) in [(0.3f32, 0.2f32), (1.2, 2.0), (2.2, 4.1), (1.6, 5.3)]
        .into_iter()
        .enumerate()
    {
        let normal = Vec3::new(
            theta.sin() * phi.cos(),
            theta.sin() * phi.sin(),
            theta.cos(),
        );
        // On the facets, just inside the 20 mm sphere.
        let center = normal.scale(19.9);
        let tilt = if i % 2 == 0 { 0.0 } else { 0.5 };
        let side = (normal.cross(Vec3::new(0.3, 0.9, 0.1)))
            .normalized()
            .unwrap();
        let axis = normal
            .scale(-1.0)
            .add(side.scale(tilt))
            .normalized()
            .unwrap();
        for radius in [0.8, 2.5] {
            drains.push(DrainSpec::new(center.to_array(), axis.to_array(), radius));
        }
    }
    let applied = session.carve(&settings, &drains, Control::none()).unwrap();
    assert!(is_edge_manifold(&applied.mesh));
    let out_tree = Surface::new(&applied.mesh);
    let mut spread = 0.0f32;
    for (hole, report) in drains.iter().zip(&applied.drains) {
        let case = format!("{hole:?}, {report:?}");
        assert!(report.opens, "{case}");
        let (center, axis) = drain_line(hole).unwrap();
        let helper = if axis.z.abs() < 0.95 {
            Vec3::new(0.0, 0.0, 1.0)
        } else {
            Vec3::new(0.0, 1.0, 0.0)
        };
        let u = helper.cross(axis).normalized().unwrap();
        let v = axis.cross(u).normalized().unwrap();
        // Inside the prism however a retry turned it: within the circle its
        // sides touch, just inside, and a ring halfway out.
        let inscribed = hole.radius_mm * (std::f32::consts::PI / report.sides as f32).cos();
        let mut offsets = Vec::new();
        for (count, radius) in [(48, inscribed * 0.995), (24, hole.radius_mm * 0.5)] {
            for i in 0..count {
                let a = std::f32::consts::TAU * i as f32 / count as f32;
                offsets.push(u.scale(a.cos()).add(v.scale(a.sin())).scale(radius));
            }
        }
        let start = center.sub(axis.scale(0.5));
        let deepest = deepest_entrance(cavity, start, axis, &offsets) - 0.5;
        let past = report.depth_mm - deepest;
        assert!(
            (0.17..=0.24).contains(&past),
            "{case}: {past} past the deepest ray"
        );
        spread = spread.max(deepest - deepest_entrance(cavity, start, axis, &[Vec3::ZERO]) + 0.5);
        // Open along every one of them.
        for offset in offsets {
            let origin = start.add(offset);
            let Some(&to_wall) = cavity.1.distances(origin, axis).first() else {
                continue;
            };
            let first = out_tree
                .distances(origin, axis)
                .first()
                .copied()
                .unwrap_or(f32::INFINITY);
            assert!(
                first > to_wall + 0.02,
                "{case}: blocked at {first}, wall at {to_wall}"
            );
        }
    }
    // The slant and the curve do make the rim deeper than the axis.
    assert!(spread > 0.3, "{spread}");
}

/// #315 keeps #264: an automatic drain never reaches the cavity's far side.
/// Into the 1 mm channel in the fin, from either face, it stops in the
/// channel, and the channel's far wall is untouched.
#[test]
fn an_auto_drain_stops_short_of_the_far_side() {
    let session =
        HollowModel::prepare(finned_block(), &GridAsk::default(), None, Control::none()).unwrap();
    let settings = CavityPlan {
        wall_mm: 1.0,
        ..CavityPlan::default()
    };
    let preview = session.show(&settings, Control::none()).unwrap();
    let cavity_tree = Surface::new(&preview.wall);
    let mut drains = Vec::new();
    for y in [5.0, 15.0, 25.0] {
        for z in [33.0, 39.0, 45.0] {
            drains.push(DrainSpec::new([21.5, y, z], [-1.0, 0.0, 0.0], 0.5));
            drains.push(DrainSpec::new([18.5, y + 2.0, z], [1.0, 0.0, 0.0], 0.5));
        }
    }
    let applied = session.carve(&settings, &drains, Control::none()).unwrap();
    let out_tree = Surface::new(&applied.mesh);
    for (hole, report) in drains.iter().zip(&applied.drains) {
        let case = format!("{hole:?}, {report:?}");
        assert!(report.opens, "{case}");
        let (center, axis) = drain_line(hole).unwrap();
        let origin = center.sub(axis.scale(0.5));
        let walls = cavity_tree.distances(origin, axis);
        let (near, far) = (walls[0] - 0.5, walls[walls.len() - 1] - 0.5);
        assert!(far - near < 2.0, "{case}: across the channel {walls:?}");
        assert!(report.depth_mm <= far - 0.09, "{case}: far side at {far}");
        let first = out_tree.distances(origin, axis)[0] - 0.5;
        assert!((first - far).abs() < 0.01, "{case}: {first} against {far}");
    }
}

/// Where the cavity is thinner than the overshoot, the drain still ends
/// inside it, short of the far side.
#[test]
fn an_auto_drain_ends_inside_a_thin_cavity() {
    for (enter, leave) in [(2.0, 2.15), (2.0, 2.4), (1.0, 1.02)] {
        let opening = Opening {
            wall_in_mm: enter,
            cavity_out_mm: leave,
            whole_open_mm: enter,
            far_mm: leave,
        };
        let depth = opening.auto_depth_mm();
        assert!(depth > enter && depth < leave, "{opening:?}: {depth}");
    }
    let wide = Opening {
        wall_in_mm: 2.0,
        cavity_out_mm: 30.0,
        whole_open_mm: 2.6,
        far_mm: 30.0,
    };
    assert_eq!(wide.auto_depth_mm(), 2.8);
}

/// The infill's members (edge-connected shells: a pillar, a strut), each a
/// mesh of its own, with its box.
fn members_of(infill: &IndexedMesh) -> Vec<(IndexedMesh, crate::mesh::Aabb)> {
    let (labels, count) = crate::topology::edge_pieces(infill);
    let mut faces: Vec<Vec<[u32; 3]>> = vec![Vec::new(); count];
    for (tri, &label) in infill.triangles.iter().zip(&labels) {
        faces[label as usize].push(*tri);
    }
    faces
        .into_iter()
        .filter(|f| !f.is_empty())
        .map(|f| {
            let mut member = IndexedMesh::new(infill.positions.clone(), f);
            member.drop_unused_corners();
            let bbox = member.bbox();
            (member, bbox)
        })
        .collect()
}

/// Whether `member` reaches into the channel `hole` clears (#339).
fn in_channel(member: &IndexedMesh, hole: &DrainSpec, report: &DrainCheck) -> bool {
    let channel = strut_cutter(hole, report);
    member
        .triangles
        .iter()
        .any(|t| channel.reaches(t.map(|i| member.positions[i as usize])))
}

/// A 40 mm cube with pillars (6 mm cells, 0.6 mm beams) or a lattice.
fn infill_settings(pattern: StrutStyle) -> CavityPlan {
    CavityPlan {
        fill: Fill::Struts {
            style: pattern,
            spacing_mm: 6.0,
            radius_mm: 0.6,
        },
        ..CavityPlan::default()
    }
}

/// #339, Damian's rule: a drain removes every member of the infill its
/// channel reaches into, whole. Checks one set of `drains` on the cube with
/// `settings`: every member the channels reach is gone, every other one is
/// there triangle for triangle, none is left without a hold (each reaches
/// into the wall or crosses one that does), the result is the preview with
/// the drains, closed, made of the model and one shell per member left (no
/// stub, no island), and undo and a re-run give the same meshes. Returns
/// how many members went.
fn assert_drains_remove_whole_members(settings: &CavityPlan, drains: &[DrainSpec]) -> usize {
    let session = cube_session();
    let plain = session.carve(settings, &[], Control::none()).unwrap();
    let preview = session.show(settings, Control::none()).unwrap();
    let members = members_of(&preview.struts.clone().unwrap());
    let reports: Vec<DrainCheck> = drains
        .iter()
        .map(|hole| session.check_drain(settings, hole).unwrap())
        .collect();
    assert!(reports.iter().all(|r| r.opens), "{reports:?}");
    let reached: Vec<bool> = members
        .iter()
        .map(|(member, _)| {
            drains
                .iter()
                .zip(&reports)
                .any(|(hole, report)| in_channel(member, hole, report))
        })
        .collect();
    let gone = reached.iter().filter(|&&r| r).count();

    let applied = session.carve(settings, drains, Control::none()).unwrap();
    assert_eq!(applied.drains, reports);
    assert!(is_edge_manifold(&applied.mesh));
    let shown = session
        .show_with_drains(settings, drains, Control::none())
        .unwrap()
        .struts
        .unwrap();
    assert!(
        contains_every_triangle(&applied.mesh, &shown),
        "the preview is the result"
    );
    let left = members_of(&shown);
    assert_eq!(
        left.len(),
        members.len() - gone,
        "only the members reached go"
    );
    for ((member, bbox), reached) in members.iter().zip(&reached) {
        assert_eq!(
            contains_every_triangle(&shown, member),
            !reached,
            "{bbox:?}: reached {reached}"
        );
    }
    // Nothing of a member reached is left: no member left reaches a channel.
    for (member, bbox) in &left {
        for (hole, report) in drains.iter().zip(&reports) {
            assert!(!in_channel(member, hole, report), "{bbox:?} in {hole:?}");
        }
    }
    // No island: every member left holds on to the wall, or crosses one
    // that does.
    let (_, cavity) = session.cached_cavity().unwrap();
    let (_, wall_tree) = cavity.drain_target();
    let mut holds: Vec<bool> = left
        .iter()
        .map(|(member, _)| member.positions.iter().any(|&p| !wall_tree.contains(p)))
        .collect();
    loop {
        let mut changed = false;
        for i in 0..left.len() {
            if !holds[i]
                && (0..left.len()).any(|j| holds[j] && surfaces_cross(&left[i].0, &left[j].0))
            {
                holds[i] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    assert!(holds.iter().all(|&h| h), "a member left floats");
    // The shells: the model (drained into one) and each member left, whole.
    assert_eq!(corner_pieces(&applied.mesh).1, 1 + left.len());
    // Undo gives the infill back; the same drains give the same mesh.
    assert_eq!(
        session.carve(settings, &[], Control::none()).unwrap().mesh,
        plain.mesh
    );
    let again = cube_session()
        .carve(settings, drains, Control::none())
        .unwrap();
    assert_eq!(again.mesh, applied.mesh);
    gone
}

/// The pillar nearest the middle of the cube, and the one nearest its +x
/// face in the same row, by their axes (x, y).
fn pillars_to_drain() -> ([f32; 2], [f32; 2]) {
    let session = cube_session();
    let infill = session
        .show(&infill_settings(StrutStyle::Columns), Control::none())
        .unwrap()
        .struts
        .unwrap();
    let axes: Vec<[f32; 2]> = members_of(&infill)
        .iter()
        .map(|(_, b)| [0.5 * (b.min.x + b.max.x), 0.5 * (b.min.y + b.max.y)])
        .collect();
    let middle = *axes
        .iter()
        .min_by(|a, b| a[0].hypot(a[1]).total_cmp(&b[0].hypot(b[1])))
        .unwrap();
    let side = *axes
        .iter()
        .filter(|a| (a[1] - middle[1]).abs() < 1e-3)
        .max_by(|a, b| a[0].total_cmp(&b[0]))
        .unwrap();
    (middle, side)
}

/// #339: a drain on the bottom face right under a pillar, one on the top
/// right over it, and one from the side onto the pillar nearest that face:
/// in each the pillar goes whole (cut at the channel, the rest hung from
/// the ceiling or stood without a top, an island or an overhang), every
/// other pillar stays, and nothing is left floating.
#[test]
fn a_drain_on_a_pillar_removes_it_whole() {
    let settings = infill_settings(StrutStyle::Columns);
    let (middle, side) = pillars_to_drain();
    let mut from_side = DrainSpec::new([20.0, side[1], 0.0], [-1.0, 0.0, 0.0], 1.5);
    // Into the pillar's axis.
    from_side.depth = DrainDepth::Set(20.0 - side[0]);
    for (name, hole) in [
        (
            "bottom",
            DrainSpec::new([middle[0], middle[1], -20.0], [0.0, 0.0, 1.0], 1.5),
        ),
        (
            "top",
            DrainSpec::new([middle[0], middle[1], 20.0], [0.0, 0.0, -1.0], 1.5),
        ),
        ("side", from_side),
    ] {
        let gone = assert_drains_remove_whole_members(&settings, &[hole]);
        assert_eq!(gone, 1, "{name}: the pillar there, and only it");
    }
}

/// #339: two deep drains through the side cross a whole row of pillars:
/// every pillar of the row goes whole, no piece of one is left between or
/// beside the channels, and the rest stays.
#[test]
fn deep_drains_through_a_row_of_pillars_remove_them_whole() {
    let settings = infill_settings(StrutStyle::Columns);
    let (middle, _) = pillars_to_drain();
    let mut drains = Vec::new();
    for z in [-8.0, 6.0] {
        let mut hole = DrainSpec::new([20.0, middle[1], z], [-1.0, 0.0, 0.0], 1.0);
        hole.depth = DrainDepth::Set(36.0);
        drains.push(hole);
    }
    let gone = assert_drains_remove_whole_members(&settings, &drains);
    assert!(gone >= 5, "the row: {gone}");
}

/// #339 for a lattice: drains on the bottom, the top and a side, and one
/// deep across the cube: every strut a channel reaches goes whole, the rest
/// stay, and none is left without a hold.
#[test]
fn drains_remove_whole_struts_of_a_lattice() {
    let settings = infill_settings(StrutStyle::Lattice);
    let mut deep = DrainSpec::new([20.0, 4.0, -3.0], [-1.0, 0.0, 0.0], 1.2);
    deep.depth = DrainDepth::Set(36.0);
    for (name, drains) in [
        (
            "bottom",
            vec![DrainSpec::new([1.7, -2.3, -20.0], [0.0, 0.0, 1.0], 1.5)],
        ),
        (
            "top",
            vec![DrainSpec::new([1.7, -2.3, 20.0], [0.0, 0.0, -1.0], 1.5)],
        ),
        (
            "side",
            vec![DrainSpec::new([20.0, -2.3, 0.9], [-1.0, 0.0, 0.0], 1.5)],
        ),
        ("deep", vec![deep]),
    ] {
        let gone = assert_drains_remove_whole_members(&settings, &drains);
        assert!(gone >= 1, "{name}: a strut reached");
    }
}

/// A drain whose axis runs along a wall of the cavity (up from below, under
/// the cavity's edge and corner): the axis grazes that wall, which can
/// count one wall too many. The depth still goes from the floor, and a
/// drain reported open is cut: the mesh is not the one without it.
#[test]
fn a_drain_along_a_cavity_wall_is_cut_as_reported() {
    // Centred, as the timing report poses it: there the cavity's lowest
    // vertex is on its side wall, and the axis up from under it grazed that
    // wall, read one wall too many, took itself for inside the cavity and
    // got -0.1 mm, reported open and not cut.
    let mut block = finned_block();
    for p in &mut block.positions {
        *p = Vec3::new(p.x - 20.0, p.y - 15.0, p.z - 25.0);
    }
    // On 0.6 mm cells, where the cavity's lowest vertex lands on its side.
    let ask = GridAsk {
        cell_mm: 0.6,
        ..GridAsk::default()
    };
    let session = HollowModel::prepare(block, &ask, None, Control::none()).unwrap();
    let settings = CavityPlan::default();
    let preview = session.show(&settings, Control::none()).unwrap();
    let floor = *preview
        .wall
        .positions
        .iter()
        .min_by(|a, b| a.z.total_cmp(&b.z))
        .unwrap();
    let plain = session.carve(&settings, &[], Control::none()).unwrap();
    for at in [
        [floor.x, floor.y],
        [floor.x, 0.0],
        [0.0, floor.y],
        [-floor.x, 0.0],
    ] {
        let hole = DrainSpec::new([at[0], at[1], -25.0], [0.0, 0.0, 1.0], 1.5);
        let report = session.check_drain(&settings, &hole).unwrap();
        assert!(
            report.opens && (2.1..=2.6).contains(&report.depth_mm),
            "{at:?}: {report:?}"
        );
        let applied = session.carve(&settings, &[hole], Control::none()).unwrap();
        assert_eq!(applied.drains[0], report);
        assert!(is_edge_manifold(&applied.mesh));
        assert_ne!(applied.mesh, plain.mesh, "{at:?}: reported open, so cut");
        assert_eq!(corner_pieces(&applied.mesh).1, 1, "{at:?}: drained");
    }
}

/// The area of a regular polygon of `segments` sides around `radius`.
fn polygon_area(radius: f64, segments: usize) -> f64 {
    0.5 * segments as f64 * radius * radius * (std::f64::consts::TAU / segments as f64).sin()
}

/// A drain down into the top of the 40 mm cube (its 2 mm wall from z 20 to
/// 18), off the grid's lines.
fn top_drain(radius: f32) -> DrainSpec {
    DrainSpec::new([1.3, -2.1, 20.0], [0.0, 0.0, -1.0], radius)
}

/// #316: a set depth is drilled as set; one short of the cavity is left
/// out, as Hollow leaves out any drain that misses (the mesh is the one
/// without it); one that would run on into the far side stops short of it
/// and says so. The report is what apply cuts.
#[test]
fn a_set_depth_is_drilled_as_set_and_never_through_the_far_side() {
    let session = cube_session();
    let settings = CavityPlan::default();
    let plain = session.carve(&settings, &[], Control::none()).unwrap();
    let preview = session.show(&settings, Control::none()).unwrap();
    let cavity_tree = Surface::new(&preview.wall);

    let mut set = top_drain(1.5);
    set.depth = DrainDepth::Set(3.5);
    let report = session.check_drain(&settings, &set).unwrap();
    assert!(report.opens && !report.depth_was_auto && !report.stopped_before_far_side);
    assert_eq!(report.depth_mm, 3.5);
    let applied = session.carve(&settings, &[set], Control::none()).unwrap();
    assert_eq!(applied.drains[0], report, "the preview is the result");
    assert!(is_edge_manifold(&applied.mesh));
    assert_eq!(corner_pieces(&applied.mesh).1, 1, "drained");

    let mut short = top_drain(1.5);
    short.depth = DrainDepth::Set(1.2);
    let report = session.check_drain(&settings, &short).unwrap();
    assert!(!report.opens, "{report:?}");
    let applied = session.carve(&settings, &[short], Control::none()).unwrap();
    assert_eq!(applied.drains[0], report);
    assert_eq!(applied.mesh, plain.mesh, "left out, as shown");

    let mut deep = top_drain(1.5);
    deep.depth = DrainDepth::Set(60.0);
    let report = session.check_drain(&settings, &deep).unwrap();
    assert!(report.opens && report.stopped_before_far_side, "{report:?}");
    let (center, axis) = drain_line(&deep).unwrap();
    let origin = center.sub(axis.scale(0.5));
    let walls = cavity_tree.distances(origin, axis);
    let far = walls[walls.len() - 1] - 0.5;
    assert!(
        report.depth_mm <= far - 0.09 && report.depth_mm > far - 0.2,
        "{report:?}: far side at {far}"
    );
    let applied = session.carve(&settings, &[deep], Control::none()).unwrap();
    assert_eq!(applied.drains[0], report);
    assert!(is_edge_manifold(&applied.mesh));
    // The far wall is whole: along the axis, the first surface past the
    // opening is the cavity's far side, then the model's bottom face.
    let out_tree = Surface::new(&applied.mesh);
    let hits = out_tree.distances(origin, axis);
    assert!((hits[0] - 0.5 - far).abs() < 0.01, "{hits:?}");
    assert_eq!(hits.len(), 2, "{hits:?}: the floor and the bottom face");
}

/// #317: a cone drain is a frustum cut from the surface radius to the end
/// radius: through the flat 2 mm wall the cube loses the frustum's volume,
/// and its side is where the cone puts it. Narrowing and widening, closed,
/// drained, and cut as reported.
#[test]
fn a_cone_drain_cuts_the_frustum() {
    let session = cube_session();
    let settings = CavityPlan::default();
    let plain = session.carve(&settings, &[], Control::none()).unwrap();
    let plain_volume = plain.counts.result_volume_mm3.unwrap();
    let preview = session.show(&settings, Control::none()).unwrap();
    let cavity_tree = Surface::new(&preview.wall);
    for (outer, inner) in [(2.5f32, 1.0f32), (1.0, 2.0)] {
        let mut cone = top_drain(outer);
        cone.end_radius_mm = Some(inner);
        cone.depth = DrainDepth::Set(2.5);
        let report = session.check_drain(&settings, &cone).unwrap();
        let case = format!("{outer} to {inner}: {report:?}");
        assert!(report.opens, "{case}");
        let applied = session.carve(&settings, &[cone], Control::none()).unwrap();
        assert_eq!(applied.drains[0], report, "{case}");
        assert!(is_edge_manifold(&applied.mesh), "{case}");
        assert_eq!(corner_pieces(&applied.mesh).1, 1, "{case}: drained");
        let (center, axis) = drain_line(&cone).unwrap();
        let wall = cavity_tree.distances(center.sub(axis), axis)[0] - 1.0;
        let at = |t: f32| f64::from(outer + (inner - outer) * t / 2.5);
        let segments = report.sides;
        let (a0, a1) = (
            polygon_area(at(0.0), segments),
            polygon_area(at(wall), segments),
        );
        let expected = f64::from(wall) / 3.0 * (a0 + a1 + (a0 * a1).sqrt());
        let removed = plain_volume - applied.counts.result_volume_mm3.unwrap();
        assert!(
            (removed - expected).abs() < 0.02 * expected,
            "{case}: removed {removed}, frustum {expected}"
        );
        // A ray down inside the opening, 0.2 mm in from its rim: it meets
        // the cone's side where the radius narrows to it, or goes through.
        let r = outer - 0.2;
        let out_tree = Surface::new(&applied.mesh);
        let ray = center.add(Vec3::new(r, 0.0, 0.0)).sub(axis);
        let first = out_tree.distances(ray, axis)[0] - 1.0;
        if inner < outer {
            let t_side = (outer - r) / (outer - inner) * 2.5;
            assert!(
                (first - t_side).abs() < 0.08,
                "{case}: side at {first}, cone at {t_side}"
            );
        } else {
            assert!(
                first > wall - 0.01,
                "{case}: open to the cavity, hit at {first}"
            );
        }
    }
}

/// #317 with #315: an automatic cone drain goes through the wall and 0.2 mm
/// past it, measured at its end's width, and opens the whole hole.
#[test]
fn an_auto_cone_drain_goes_just_through_the_wall() {
    let session = cube_session();
    let settings = CavityPlan::default();
    session.show(&settings, Control::none()).unwrap();
    for inner in [0.8f32, 2.4] {
        let mut cone = top_drain(1.5);
        cone.end_radius_mm = Some(inner);
        let report = session.check_drain(&settings, &cone).unwrap();
        assert!(report.opens && report.depth_was_auto, "{report:?}");
        assert!(
            (2.15..=2.3).contains(&report.depth_mm),
            "{inner}: {report:?}"
        );
        let applied = session.carve(&settings, &[cone], Control::none()).unwrap();
        assert_eq!(applied.drains[0], report);
        assert_eq!(corner_pieces(&applied.mesh).1, 1);
    }
}

/// #318: a plug is the core the drain takes out of the wall, narrower by
/// the clearance: on the cube's flat top, a disc 2 mm thick from the
/// model's face down to the cavity's, its radius the hole's less 0.05 mm,
/// closed, one piece. A cone's plug follows the cone. The hollow is the
/// same with or without plugs, and a drain left out makes none.
#[test]
fn a_plug_is_the_drained_core_less_the_clearance() {
    let session = cube_session();
    let settings = CavityPlan::default();
    let mut plain = top_drain(1.5);
    plain.depth = DrainDepth::Set(2.5);
    let mut plugged = plain;
    plugged.plug_clearance_mm = Some(DEFAULT_PLUG_CLEARANCE_MM);
    let mut cone = DrainSpec::new([-9.7, 8.2, 20.0], [0.0, 0.0, -1.0], 2.0);
    cone.end_radius_mm = Some(1.0);
    cone.depth = DrainDepth::Set(2.5);
    let mut cone_plugged = cone;
    cone_plugged.plug_clearance_mm = Some(0.1);
    let mut missing = DrainSpec::new([5.1, 9.3, 20.0], [0.0, 0.0, -1.0], 1.0);
    missing.depth = DrainDepth::Set(1.0);
    missing.plug_clearance_mm = Some(0.1);

    let without = session
        .carve(&settings, &[plain, cone], Control::none())
        .unwrap();
    assert!(without.plugs.is_empty());
    let applied = session
        .carve(
            &settings,
            &[plugged, cone_plugged, missing],
            Control::none(),
        )
        .unwrap();
    assert_eq!(applied.mesh, without.mesh, "plugs do not change the hollow");
    assert_eq!(
        applied.plugs.iter().map(|p| p.drain).collect::<Vec<_>>(),
        [0, 1],
        "no plug for a drain left out"
    );
    for (plug, hole) in applied.plugs.iter().zip([plugged, cone_plugged]) {
        let mesh = plug.mesh.as_ref().expect("a plug");
        let case = format!("{hole:?}");
        assert!(is_edge_manifold(mesh), "{case}");
        assert_eq!(corner_pieces(mesh).1, 1, "{case}");
        let bbox = mesh.bbox();
        assert!((bbox.max.z - 20.0).abs() < 1e-3, "{case}: {bbox:?}");
        assert!((bbox.min.z - 18.0).abs() < 0.05, "{case}: {bbox:?}");
        // Its radius 0.05 mm under the hole's, all along.
        let report = applied.drains[plug.drain];
        let radius_at = |z: f32| {
            let t = 20.0 - z;
            let inner = hole.end_radius_mm.unwrap_or(hole.radius_mm);
            hole.radius_mm + (inner - hole.radius_mm) * t / report.depth_mm - 0.05
        };
        for p in &mesh.positions {
            let off = (p.x - hole.center[0]).hypot(p.y - hole.center[1]);
            assert!(off <= radius_at(p.z) + 1e-3, "{case}: {p:?} at {off}");
        }
        let widest = mesh
            .positions
            .iter()
            .filter(|p| p.z > 19.99)
            .map(|p| (p.x - hole.center[0]).hypot(p.y - hole.center[1]))
            .fold(0.0, f32::max);
        assert!((widest - radius_at(20.0)).abs() < 1e-3, "{case}: {widest}");
        let thick = bbox.max.z - bbox.min.z;
        let at = |t: f32| f64::from(radius_at(20.0 - t));
        let (a0, a1) = (
            polygon_area(at(0.0), report.sides),
            polygon_area(at(thick), report.sides),
        );
        let expected = f64::from(thick) / 3.0 * (a0 + a1 + (a0 * a1).sqrt());
        let volume = mesh.signed_volume();
        assert!(
            (volume - expected).abs() < 0.01 * expected,
            "{case}: {volume} against {expected}"
        );
    }
}

/// #318 on a curve: on the sphere the plug's outer end follows the model's
/// surface and its inner end the cavity's: it is closed, one piece, inside
/// the model and outside the cavity, and it fits in the hole the drain cut
/// (its surface does not cross the drained mesh).
#[test]
fn a_plug_on_a_curve_follows_both_surfaces() {
    let session = sphere_session(0.65);
    let settings = CavityPlan::default();
    let normal = Vec3::new(0.4, -0.3, 0.86).normalized().unwrap();
    let mut hole = DrainSpec::new(
        normal.scale(19.9).to_array(),
        normal.scale(-1.0).to_array(),
        2.5,
    );
    hole.plug_clearance_mm = Some(0.1);
    let applied = session.carve(&settings, &[hole], Control::none()).unwrap();
    let plug = applied.plugs[0].mesh.as_ref().expect("a plug");
    assert!(is_edge_manifold(plug));
    assert_eq!(corner_pieces(plug).1, 1);
    assert!(plug.signed_volume() > 0.0);
    // Its middle, inside the model and outside the cavity.
    let bbox = plug.bbox();
    let middle = Vec3::new(
        0.5 * (bbox.min.x + bbox.max.x),
        0.5 * (bbox.min.y + bbox.max.y),
        0.5 * (bbox.min.z + bbox.max.z),
    );
    let source = session.source();
    assert!(Surface::new(source).contains(middle));
    let cavity = &applied.cavity;
    assert!(!Surface::new(cavity).contains(middle));
    // Its ends: the outer one on the sphere's surface (radius 20, facets a
    // little inside), the inner one on the cavity's (about 18).
    let reach = plug
        .positions
        .iter()
        .map(|p| p.length())
        .fold((f32::MAX, 0.0f32), |(lo, hi), r| (lo.min(r), hi.max(r)));
    assert!((19.5..=20.01).contains(&reach.1), "{reach:?}");
    assert!((17.3..=18.6).contains(&reach.0), "{reach:?}");
    assert!(!surfaces_cross(plug, &applied.mesh), "it fits in the hole");
}

/// #339 with #317: a cone drain removes every infill member its channel
/// reaches, whole, narrowing or widening, through pillars and a lattice,
/// and the preview is the result.
#[test]
fn a_cone_drain_removes_whole_infill_members() {
    let (middle, _) = pillars_to_drain();
    for (outer, inner) in [(2.5f32, 1.0f32), (1.0, 2.5)] {
        let mut bottom = DrainSpec::new([middle[0], middle[1], -20.0], [0.0, 0.0, 1.0], outer);
        bottom.end_radius_mm = Some(inner);
        let gone =
            assert_drains_remove_whole_members(&infill_settings(StrutStyle::Columns), &[bottom]);
        assert!(gone >= 1, "{outer} to {inner}: the pillar there");
        let mut side = DrainSpec::new([20.0, -2.3, 0.9], [-1.0, 0.0, 0.0], outer);
        side.end_radius_mm = Some(inner);
        side.depth = DrainDepth::Set(9.0);
        let gone =
            assert_drains_remove_whole_members(&infill_settings(StrutStyle::Lattice), &[side]);
        assert!(gone >= 1, "{outer} to {inner}: a strut reached");
    }
}

/// A drawn region seen from above (the camera looking down -z), whose side
/// runs slanted across the grid: `x = 6 + 0.1·y` on the plate's plane.
fn slanted_region(perspective: bool) -> LassoRegion {
    let polygon = if perspective {
        // In the tangent plane of an eye 60 mm above z = 0.
        vec![[0.05, -0.5], [1.0, -0.5], [1.0, 0.5], [0.15, 0.5]]
    } else {
        vec![[3.0, -30.0], [30.0, -30.0], [30.0, 30.0], [9.0, 30.0]]
    };
    LassoRegion {
        perspective,
        origin: [0.0, 0.0, 60.0],
        u: [1.0, 0.0, 0.0],
        v: [0.0, -1.0, 0.0],
        w: [0.0, 0.0, -1.0],
        polygon,
        depth: None,
    }
}

/// #179: the cavity stops on the drawn region's surface, to within 0.05 mm,
/// not on the voxels inside it; the hollow is that cavity.
#[test]
fn a_drawn_region_stays_solid_up_to_its_surface() {
    let session = cube_session();
    let plain = session
        .show(&CavityPlan::default(), Control::none())
        .unwrap();
    for perspective in [false, true] {
        let region = slanted_region(perspective);
        let prepared = region.prepared().expect("a region");
        let settings = CavityPlan {
            keep_solid: vec![KeepSolid::Drawn(region)],
            ..CavityPlan::default()
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        assert!(preview.counts.cavity_cells < plain.counts.cavity_cells);
        // No point of the cavity inside the region, and some on its surface.
        let depths: Vec<f32> = preview
            .wall
            .positions
            .iter()
            .map(|&p| prepared.signed_distance_mm(p))
            .collect();
        let deepest = depths.iter().copied().fold(f32::MIN, f32::max);
        assert!(
            deepest <= 0.05,
            "perspective {perspective}: {deepest} mm in"
        );
        let on_surface = depths.iter().filter(|d| d.abs() <= 0.05).count();
        assert!(
            on_surface > 50,
            "perspective {perspective}: {on_surface} on it"
        );
        // Away from the region the wall is untouched: the cavity still
        // reaches the far side, 2 mm from x = -20.
        let far = preview
            .wall
            .positions
            .iter()
            .map(|p| p.x)
            .fold(f32::MAX, f32::min);
        assert!((far + 18.0).abs() < 0.1, "{far}");
        let applied = session.carve(&settings, &[], Control::none()).unwrap();
        assert!(is_edge_manifold(&applied.mesh));
        assert!(contains_every_triangle(&applied.mesh, &preview.wall));
    }
}

/// #179: a region across the middle of a long block leaves a cavity on
/// each side; neither is filled back.
#[test]
fn a_drawn_band_leaves_a_cavity_on_each_side() {
    let block = tessellated_box([-30.0, -10.0, -10.0], [30.0, 10.0, 10.0], 8);
    let session = HollowModel::prepare(block, &GridAsk::default(), None, Control::none()).unwrap();
    let band = LassoRegion {
        perspective: false,
        origin: [0.0, 0.0, 60.0],
        u: [1.0, 0.0, 0.0],
        v: [0.0, 1.0, 0.0],
        w: [0.0, 0.0, -1.0],
        polygon: vec![[-3.0, -20.0], [3.0, -20.0], [3.0, 20.0], [-3.0, 20.0]],
        depth: None,
    };
    let settings = CavityPlan {
        keep_solid: vec![KeepSolid::Drawn(band)],
        ..CavityPlan::default()
    };
    let preview = session.show(&settings, Control::none()).unwrap();
    let (_, shells) = corner_pieces(&preview.wall);
    assert_eq!(shells, 2);
    let applied = session.carve(&settings, &[], Control::none()).unwrap();
    assert!(is_edge_manifold(&applied.mesh));
}

/// A closed source with a needle, a triangle whose corners lie on a line,
/// hollows: the clean-up that drops it would leave a hole of 3 edges (the
/// Tortle Monk's, found with #179), so the source goes in as it is.
#[test]
fn a_closed_source_with_a_needle_hollows() {
    let mut block = tessellated_box([-20.0; 3], [20.0; 3], 6);
    let [a, b, c] = block.triangles[0];
    let (pa, pb) = (block.positions[a as usize], block.positions[b as usize]);
    block.positions.push(pa.add(pb).scale(0.5));
    let m = (block.positions.len() - 1) as u32;
    block.triangles[0] = [a, m, c];
    block.triangles.push([m, b, c]);
    block.triangles.push([a, b, m]);
    assert!(is_edge_manifold(&block));
    let session = HollowModel::prepare(block, &GridAsk::default(), None, Control::none()).unwrap();
    let applied = session
        .carve(&CavityPlan::default(), &[], Control::none())
        .expect("it hollows");
    assert!(is_edge_manifold(&applied.mesh));
}

/// Two boxes that overlap in the middle (#453): hollowed as their union,
/// one 40 × 20 × 20 box, with one cavity as large as that box's.
#[test]
fn overlapping_parts_hollow_as_one_solid() {
    let settings = CavityPlan::default();
    let hollow = |mesh: IndexedMesh| {
        let session =
            HollowModel::prepare(mesh, &GridAsk::default(), None, Control::none()).unwrap();
        let applied = session.carve(&settings, &[], Control::none()).unwrap();
        (session.parts_were_joined(), applied)
    };
    let (joined, whole) = hollow(tessellated_box(
        [-20.0, -10.0, -10.0],
        [20.0, 10.0, 10.0],
        6,
    ));
    assert!(!joined);
    let (joined, pair) = hollow(crate::shapes::merged(&[
        tessellated_box([-20.0, -10.0, -10.0], [5.0, 10.0, 10.0], 6),
        tessellated_box([-5.0, -10.0, -10.0], [20.0, 10.0, 10.0], 6),
    ]));
    assert!(joined);
    assert!(is_edge_manifold(&pair.mesh));
    assert_eq!(corner_pieces(&pair.cavity).1, 1);
    let (a, b) = (
        whole.counts.cavity_volume_mm3,
        pair.counts.cavity_volume_mm3,
    );
    assert!(
        (a - b).abs() < 1e-3 * a,
        "cavity {b} mm³, as one box {a} mm³"
    );
    // The result is the union, hollow: no buried face is left in it.
    assert!((pair.mesh.signed_volume() - whole.mesh.signed_volume()).abs() < 1e-3 * a);
}

/// Parts that do not overlap, and a model with its own sealed cavity, go
/// in as they are: the same result as before (#453).
#[test]
fn parts_apart_are_hollowed_as_they_are() {
    let apart = crate::shapes::merged(&[
        tessellated_box([-30.0, -10.0, -10.0], [-5.0, 10.0, 10.0], 6),
        tessellated_box([5.0, -10.0, -10.0], [30.0, 10.0, 10.0], 6),
    ]);
    assert!(joined_parts(&apart).is_none());
    let hollow_already = crate::shapes::merged(&[
        crate::shapes::cube(-20.0, 20.0),
        crate::shapes::inside_out(crate::shapes::cube(-15.0, 15.0)),
    ]);
    assert!(joined_parts(&hollow_already).is_none());
    assert!(joined_parts(&sphere(20.0, 3)).is_none());
}

/// An overlapping model that is already hollow keeps its cavity: the
/// inward part is taken out of the union.
#[test]
fn a_hollow_with_overlapping_parts_keeps_its_cavity() {
    let mesh = crate::shapes::merged(&[
        tessellated_box([-20.0, -10.0, -10.0], [5.0, 10.0, 10.0], 6),
        tessellated_box([-5.0, -10.0, -10.0], [20.0, 10.0, 10.0], 6),
        crate::shapes::inside_out(crate::shapes::cube(-4.0, 4.0)),
    ]);
    let joined = joined_parts(&mesh).expect("the boxes overlap");
    let want = 40.0 * 20.0 * 20.0 - 8.0f64.powi(3);
    assert!(
        (joined.signed_volume() - want).abs() < 1e-3 * want,
        "{}",
        joined.signed_volume()
    );
}

/// #454: the dumbbell's bar leaves a channel 1.2 mm across inside a 2 mm
/// wall. With a minimum width of 2 mm it stays solid: the two blocks keep
/// one cavity each (the larger kept, as for any pocket), the bar none; at 1
/// mm, or 0, the channel stays open. The preview is the result.
#[test]
fn a_channel_narrower_than_the_minimum_width_stays_solid() {
    let dumbbell = crate::shapes::merged(&[
        tessellated_box([-25.0, -10.0, -10.0], [-5.0, 10.0, 10.0], 6),
        tessellated_box([-5.5, -2.6, -2.6], [5.5, 2.6, 2.6], 6),
        tessellated_box([5.0, -10.0, -10.0], [25.0, 12.0, 12.0], 6),
    ]);
    // A 1 mm opening keeps a 1.2 mm channel only where a cell centre lies
    // within 0.1 mm of its axis: on 0.6 mm cells they do.
    let ask = GridAsk {
        cell_mm: 0.6,
        ..GridAsk::default()
    };
    let session = HollowModel::prepare(dumbbell, &ask, None, Control::none()).unwrap();
    let reach_x = |cavity: &IndexedMesh| {
        cavity
            .positions
            .iter()
            .map(|p| p.x)
            .fold(f32::INFINITY, f32::min)
    };
    let mut cavities = Vec::new();
    for width in [0.0, 1.0, 2.0] {
        let settings = CavityPlan {
            min_channel_mm: width,
            ..CavityPlan::default()
        };
        let preview = session.show(&settings, Control::none()).unwrap();
        let applied = session.carve(&settings, &[], Control::none()).unwrap();
        assert_eq!(
            preview.wall, applied.cavity,
            "width {width}: the preview is the result"
        );
        assert!(is_edge_manifold(&applied.mesh));
        assert_eq!(corner_pieces(&applied.cavity).1, 1);
        cavities.push((reach_x(&applied.cavity), applied.counts.cavity_volume_mm3));
    }
    // Open, the cavity runs through the bar into the left block.
    assert!(
        cavities[0].0 < -20.0 && cavities[1].0 < -20.0,
        "{cavities:?}"
    );
    // Closed, only the larger block's cavity is left, past the bar.
    assert!(cavities[2].0 > 5.0, "{cavities:?}");
}

/// #454: a minimum width leaves a wide cavity's walls where they were: the
/// ball reaches them. Only the corners, where it does not, keep a little.
#[test]
fn a_minimum_width_keeps_a_wide_cavity_s_walls() {
    let session = cube_session();
    let plain = session
        .carve(&CavityPlan::default(), &[], Control::none())
        .unwrap();
    let narrowest = session
        .carve(
            &CavityPlan {
                min_channel_mm: 2.0,
                ..CavityPlan::default()
            },
            &[],
            Control::none(),
        )
        .unwrap();
    let (a, b) = (
        plain.counts.cavity_volume_mm3,
        narrowest.counts.cavity_volume_mm3,
    );
    assert!(b <= a && b > a * 0.995, "{b} against {a}");
    // Mid-face, the cavity's wall is where it was.
    let face = |cavity: &IndexedMesh| {
        cavity
            .positions
            .iter()
            .filter(|p| p.y.abs() < 5.0 && p.z.abs() < 5.0)
            .map(|p| p.x)
            .fold(f32::NEG_INFINITY, f32::max)
    };
    assert!((face(&plain.cavity) - face(&narrowest.cavity)).abs() < 1e-4);
}
