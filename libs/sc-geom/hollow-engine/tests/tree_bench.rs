//! The hollow's own ray tree against `bread-geometry`'s on a real model:
//! build time, inside tests and nearest distances, and that they agree.
//!
//! SC_BENCH_STL=C:/path/model.stl cargo test --profile quick-release
//!   -p bread-hollow-engine --test main tree_bench -- --ignored --nocapture

use std::time::Instant;

use bread_hollow_engine::bvh::{Bvh, point_inside_mesh_parity};
use bread_hollow_engine::mesh::Vec3;
use bread_hollow_engine::shapes::read_binary_stl;

#[test]
#[ignore = "needs SC_BENCH_STL"]
fn tree_bench() {
    let Ok(path) = std::env::var("SC_BENCH_STL") else {
        eprintln!("set SC_BENCH_STL");
        return;
    };
    let mesh = read_binary_stl(&std::fs::read(&path).unwrap()).expect("binary STL");
    let positions: Vec<[f32; 3]> = mesh.positions.iter().map(|v| v.to_array()).collect();
    let triangles = mesh.triangles.clone();
    eprintln!("{} triangles", triangles.len());
    let b = mesh.bbox();
    let (lo, hi) = (b.min.to_array(), b.max.to_array());
    let mut s = 1u64;
    let mut r = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 11) as f64 / (1u64 << 53) as f64
    };
    let points: Vec<[f64; 3]> = (0..100_000)
        .map(|_| std::array::from_fn(|k| f64::from(lo[k]) + r() * f64::from(hi[k] - lo[k])))
        .collect();
    for round in 0..2 {
        let t = Instant::now();
        let old = Bvh::build(&mesh);
        let old_build = t.elapsed();
        let t = Instant::now();
        let new = bread_geometry::Tree::new(&positions, &triangles);
        let new_build = t.elapsed();

        let t = Instant::now();
        let old_in: Vec<bool> = points
            .iter()
            .map(|p| {
                point_inside_mesh_parity(
                    &mesh,
                    &old,
                    Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32),
                    1e-4,
                )
            })
            .collect();
        let old_inside = t.elapsed();
        let t = Instant::now();
        let new_in: Vec<bool> = points.iter().map(|p| new.inside(*p)).collect();
        let new_inside = t.elapsed();
        let differ = old_in.iter().zip(&new_in).filter(|(a, b)| a != b).count();

        let t = Instant::now();
        let old_d: Vec<f32> = points
            .iter()
            .map(|p| {
                old.nearest_distance(&mesh, Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32), 1e9)
                    .unwrap_or(f32::NAN)
            })
            .collect();
        let old_near = t.elapsed();
        let t = Instant::now();
        let new_d: Vec<f64> = points
            .iter()
            .map(|p| {
                new.nearest(*p, f64::INFINITY)
                    .map_or(f64::NAN, |n| n.distance)
            })
            .collect();
        let new_near = t.elapsed();
        let worst = old_d
            .iter()
            .zip(&new_d)
            .map(|(a, b)| (f64::from(*a) - b).abs())
            .fold(0.0, f64::max);
        eprintln!(
            "round {round}: build old {old_build:?} new {new_build:?} | inside x100k old {old_inside:?} new {new_inside:?} (differ {differ}) | nearest x100k old {old_near:?} new {new_near:?} (worst gap {worst:.2e} mm) | memory new {} MB",
            new.heap_bytes() / 1_000_000
        );
    }
}
