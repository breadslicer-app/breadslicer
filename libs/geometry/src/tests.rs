use crate::triangle::{dot, sub};
use crate::*;

type Mesh = (Vec<[f32; 3]>, Vec<[u32; 3]>);

/// A closed sphere of radius `r`, faces outward.
fn sphere(r: f32, rings: u32, sides: u32) -> Mesh {
    let mut p = vec![[0.0, 0.0, r]];
    for i in 1..rings {
        let a = std::f32::consts::PI * i as f32 / rings as f32;
        for j in 0..sides {
            let b = std::f32::consts::TAU * j as f32 / sides as f32;
            p.push([r * a.sin() * b.cos(), r * a.sin() * b.sin(), r * a.cos()]);
        }
    }
    p.push([0.0, 0.0, -r]);
    let last = p.len() as u32 - 1;
    let at = |i: u32, j: u32| 1 + (i - 1) * sides + j % sides;
    let mut t = Vec::new();
    for j in 0..sides {
        t.push([0, at(1, j), at(1, j + 1)]);
        t.push([last, at(rings - 1, j + 1), at(rings - 1, j)]);
    }
    for i in 1..rings - 1 {
        for j in 0..sides {
            t.push([at(i, j), at(i + 1, j), at(i + 1, j + 1)]);
            t.push([at(i, j), at(i + 1, j + 1), at(i, j + 1)]);
        }
    }
    (p, t)
}

/// A seeded random number in `0..1`.
fn rng(seed: &mut u64) -> f64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 11) as f64 / (1u64 << 53) as f64
}

fn soup(n: usize, seed: u64) -> Mesh {
    let mut s = seed;
    let mut p = Vec::new();
    let mut t = Vec::new();
    for i in 0..n {
        let c = [rng(&mut s) * 20.0, rng(&mut s) * 20.0, rng(&mut s) * 20.0];
        for _ in 0..3 {
            p.push([
                (c[0] + rng(&mut s) * 2.0 - 1.0) as f32,
                (c[1] + rng(&mut s) * 2.0 - 1.0) as f32,
                (c[2] + rng(&mut s) * 2.0 - 1.0) as f32,
            ]);
        }
        let b = 3 * i as u32;
        t.push([b, b + 1, b + 2]);
    }
    (p, t)
}

fn corners((p, t): &Mesh, f: usize) -> [V; 3] {
    t[f].map(|i| p[i as usize].map(f64::from))
}

#[test]
fn every_ray_finds_what_trying_every_triangle_finds() {
    for mesh in [sphere(5.0, 24, 40), soup(3000, 7)] {
        let tree = Tree::new(&mesh.0, &mesh.1);
        let mut s = 11u64;
        for _ in 0..200 {
            let o = [
                rng(&mut s) * 24.0 - 2.0,
                rng(&mut s) * 24.0 - 2.0,
                rng(&mut s) * 24.0 - 2.0,
            ];
            let d = [rng(&mut s) - 0.5, rng(&mut s) - 0.5, rng(&mut s) - 0.5];
            let mut want: Vec<(f64, u32)> = (0..mesh.1.len())
                .filter_map(|f| {
                    ray_crossing(o, d, corners(&mesh, f), Edges::Open)
                        .filter(|(t, _)| *t >= 0.0)
                        .map(|(t, _)| (t, f as u32))
                })
                .collect();
            want.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            let got: Vec<(f64, u32)> = tree
                .hits(o, d, 0.0, f64::INFINITY, Edges::Open)
                .iter()
                .map(|h| (h.t, h.face))
                .collect();
            assert_eq!(got, want);
            let first = tree.first_hit(o, d, 0.0, f64::INFINITY, Edges::Open);
            assert_eq!(first.map(|h| (h.t, h.face)), want.first().copied());
            assert_eq!(tree.crossings(o, d, Edges::Open), want.len());
        }
    }
}

#[test]
fn the_nearest_point_and_what_lies_within_match_every_triangle() {
    for mesh in [sphere(5.0, 24, 40), soup(3000, 3)] {
        let tree = Tree::new(&mesh.0, &mesh.1);
        let mut s = 5u64;
        for _ in 0..200 {
            let p = [
                rng(&mut s) * 24.0 - 2.0,
                rng(&mut s) * 24.0 - 2.0,
                rng(&mut s) * 24.0 - 2.0,
            ];
            let d = |f: usize| {
                let e = sub(nearest_on_triangle(p, corners(&mesh, f)), p);
                dot(e, e).sqrt()
            };
            let want = (0..mesh.1.len()).map(d).fold(f64::INFINITY, f64::min);
            let got = tree.nearest(p, f64::INFINITY).unwrap();
            assert!(
                (got.distance - want).abs() < 1e-12,
                "{} vs {want}",
                got.distance
            );
            assert!((d(got.face as usize) - got.distance).abs() < 1e-12);
            assert!(tree.nearest(p, want * 0.99).is_none());
            let radius = want + 1.5;
            let mut found = Vec::new();
            tree.within(p, radius, |f, _| found.push(f));
            found.sort_unstable();
            let all: Vec<u32> = (0..mesh.1.len())
                .filter(|&f| d(f) <= radius)
                .map(|f| f as u32)
                .collect();
            assert_eq!(found, all);
        }
    }
}

#[test]
fn points_inside_a_closed_mesh_read_inside() {
    let mesh = sphere(5.0, 24, 40);
    let tree = Tree::new(&mesh.0, &mesh.1);
    assert!(tree.inside([0.0, 0.0, 0.0]));
    assert!(tree.inside([3.0, 1.0, -2.0]));
    assert!(!tree.inside([6.0, 0.0, 0.0]));
    assert!(!tree.inside([0.0, 0.0, 5.5]));
    // Straight through a pole, where many triangles meet.
    assert!(tree.inside([0.0, 0.0, 4.5]));
}

#[test]
fn a_ray_meets_the_outside_of_a_sphere_on_its_front() {
    let mesh = sphere(5.0, 24, 40);
    let tree = Tree::new(&mesh.0, &mesh.1);
    let hits = tree.hits(
        [-10.0, 0.1, 0.2],
        [1.0, 0.0, 0.0],
        0.0,
        f64::INFINITY,
        Edges::Open,
    );
    assert_eq!(hits.len(), 2);
    assert!(hits[0].front && !hits[1].front);
}

#[test]
fn the_tree_is_the_same_every_time() {
    let mesh = soup(20_000, 9);
    let a = Tree::new(&mesh.0, &mesh.1);
    let b = Tree::new(&mesh.0, &mesh.1);
    let o = [10.0, 10.0, -5.0];
    let d = [0.01, 0.02, 1.0];
    assert_eq!(
        a.hits(o, d, 0.0, f64::INFINITY, Edges::Closed),
        b.hits(o, d, 0.0, f64::INFINITY, Edges::Closed)
    );
    assert_eq!(a.bounds(), b.bounds());
    assert_eq!(a.triangle_count(), 20_000);
}

#[test]
fn an_empty_or_broken_mesh_answers_nothing() {
    let tree = Tree::new(&[], &[]);
    assert!(tree.is_empty());
    assert!(tree.nearest([0.0; 3], 1.0).is_none());
    assert!(
        tree.first_hit([0.0; 3], [0.0, 0.0, 1.0], 0.0, 1.0, Edges::Open)
            .is_none()
    );
    let bad = Tree::new(
        &[[0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], [0.0, 1.0, 0.0]],
        &[[0, 1, 2], [0, 2, 9]],
    );
    assert!(bad.is_empty());
}
