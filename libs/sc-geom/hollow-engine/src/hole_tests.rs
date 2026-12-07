use super::*;
use crate::shapes::{icosphere, merged, tessellated_box};
use crate::topology::{corner_pieces, is_edge_manifold};

/// The area of a regular polygon of `sides` round a circle of `radius`.
fn polygon_area(radius: f64, sides: usize) -> f64 {
    0.5 * sides as f64 * radius * radius * (std::f64::consts::TAU / sides as f64).sin()
}

fn slab() -> IndexedMesh {
    tessellated_box([-10.0, -10.0, 0.0], [10.0, 10.0, 6.0], 7)
}

fn down(at: [f32; 2], from: f32, length: f32, radius: f32, sides: usize) -> Cutter {
    Cutter::prism(
        Vec3::new(at[0], at[1], from),
        Vec3::new(0.0, 0.0, -1.0),
        radius,
        radius,
        length,
        sides,
        0.1,
    )
}

#[test]
fn a_hole_right_through_takes_out_its_prism() {
    let block = slab();
    let cutter = down([0.3, -0.2], 8.0, 12.0, 2.0, 16);
    let out = subtract_checked(&block, &cutter).unwrap();
    assert!(is_edge_manifold(&out));
    let want = 2400.0 - polygon_area(2.0, 16) * 6.0;
    assert!(
        (out.signed_volume() - want).abs() < 1e-3,
        "{}",
        out.signed_volume()
    );
    assert_eq!(corner_pieces(&out).1, 1);
}

#[test]
fn a_blind_hole_keeps_its_floor() {
    let block = slab();
    let cutter = down([1.7, 2.1], 8.0, 5.5, 1.5, 12);
    let out = subtract(&block, &cutter).unwrap();
    assert!(is_edge_manifold(&out));
    let want = 2400.0 - polygon_area(1.5, 12) * 3.5;
    assert!(
        (out.signed_volume() - want).abs() < 1e-3,
        "{}",
        out.signed_volume()
    );
}

#[test]
fn what_the_hole_takes_and_what_is_left_make_the_whole() {
    for (block, cutter) in [
        (slab(), down([0.3, -0.2], 8.0, 12.0, 2.0, 16)),
        (slab(), down([-4.0, 3.0], 8.0, 4.0, 3.0, 20)),
        (
            icosphere(8.0, 4),
            Cutter::frustum(
                Vec3::new(-12.0, 1.0, 2.0),
                Vec3::new(1.0, 0.2, -0.1),
                [2.0, 1.5],
                0.6,
                14.0,
                18,
                0.0,
            ),
        ),
    ] {
        let left = subtract(&block, &cutter).unwrap();
        let taken = intersect(&block, &cutter).unwrap();
        assert!(is_edge_manifold(&left) && is_edge_manifold(&taken));
        assert!(taken.signed_volume() > 0.0);
        let sum = left.signed_volume() + taken.signed_volume();
        assert!((sum - block.signed_volume()).abs() < 1e-3, "{sum}");
    }
}

#[test]
fn a_drain_through_a_hollow_ball_joins_inside_and_out() {
    let mut inner = icosphere(6.0, 3);
    for t in &mut inner.triangles {
        t.swap(1, 2);
    }
    let shell = merged(&[icosphere(8.0, 3), inner]);
    assert_eq!(corner_pieces(&shell).1, 2);
    let cutter = Cutter::prism(
        Vec3::new(0.2, 0.1, 10.0),
        Vec3::new(0.0, 0.0, -1.0),
        1.0,
        1.0,
        5.0,
        16,
        0.0,
    );
    let out = subtract(&shell, &cutter).unwrap();
    assert!(is_edge_manifold(&out));
    assert_eq!(corner_pieces(&out).1, 1);
    assert!(out.signed_volume() < shell.signed_volume());
}

#[test]
fn a_cutter_far_away_changes_nothing() {
    let block = slab();
    let out = subtract(&block, &down([40.0, 40.0], 8.0, 12.0, 2.0, 16)).unwrap();
    assert_eq!(out.triangle_count(), block.triangle_count());
    assert!((out.signed_volume() - 2400.0).abs() < 1e-9);
    assert!(
        intersect(&block, &down([40.0, 40.0], 8.0, 12.0, 2.0, 16))
            .unwrap()
            .triangles
            .is_empty()
    );
}

#[test]
fn a_cutter_lined_up_with_the_mesh_still_cuts_clean() {
    // Corners of the cutter on the box's grid lines, sides along them.
    let block = tessellated_box([0.0, 0.0, 0.0], [8.0, 8.0, 8.0], 8);
    let cutter = Cutter::prism(
        Vec3::new(4.0, 4.0, 9.0),
        Vec3::new(0.0, 0.0, -1.0),
        2.0f32.sqrt(),
        2.0f32.sqrt(),
        4.0,
        4,
        std::f64::consts::FRAC_PI_4,
    );
    let out = subtract(&block, &cutter).unwrap();
    assert!(is_edge_manifold(&out));
    assert!((out.signed_volume() - (512.0 - 4.0 * 3.0)).abs() < 0.05);
}

#[test]
fn a_cutter_wholly_inside_leaves_a_sealed_void() {
    let block = slab();
    let out = subtract(&block, &down([0.0, 0.0], 4.0, 2.0, 1.0, 10)).unwrap();
    assert!(is_edge_manifold(&out));
    assert_eq!(corner_pieces(&out).1, 2);
    let want = 2400.0 - polygon_area(1.0, 10) * 2.0;
    assert!((out.signed_volume() - want).abs() < 1e-3);
}

#[test]
fn an_open_mesh_is_refused() {
    let mut block = slab();
    block.triangles.pop();
    assert!(matches!(
        subtract_checked(&block, &down([0.0, 0.0], 8.0, 12.0, 2.0, 16)),
        Err(CutError::NotClosed(_))
    ));
}

#[test]
fn the_cutter_is_closed_and_faces_out() {
    let cutter = Cutter::frustum(
        Vec3::new(1.0, 2.0, 3.0),
        Vec3::new(0.3, -0.4, 1.0),
        [2.0, 2.0],
        0.5,
        10.0,
        24,
        0.3,
    );
    let mesh = cutter.to_mesh();
    assert!(is_edge_manifold(&mesh));
    // A frustum: h/3 · (A0 + A1 + sqrt(A0·A1)).
    let (a0, a1) = (polygon_area(2.0, 24), polygon_area(1.0, 24));
    let want = 10.0 / 3.0 * (a0 + a1 + (a0 * a1).sqrt());
    assert!(
        (mesh.signed_volume() - want).abs() < 1e-3,
        "{}",
        mesh.signed_volume()
    );
}
