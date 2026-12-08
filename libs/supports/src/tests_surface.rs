/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The surface read on boxes and tilted plates.

use bread_geometry::Tree;

use crate::surface::*;

/// A closed box, its faces wound outward, added to `p` and `t`.
pub(crate) fn boxy(p: &mut Vec<[f32; 3]>, t: &mut Vec<[u32; 3]>, lo: [f32; 3], hi: [f32; 3]) {
    let b = p.len() as u32;
    for i in 0..8u32 {
        p.push([
            if i & 1 == 0 { lo[0] } else { hi[0] },
            if i & 2 == 0 { lo[1] } else { hi[1] },
            if i & 4 == 0 { lo[2] } else { hi[2] },
        ]);
    }
    let quads = [
        [0, 2, 3, 1], // bottom
        [4, 5, 7, 6], // top
        [0, 1, 5, 4], // -y
        [2, 6, 7, 3], // +y
        [0, 4, 6, 2], // -x
        [1, 3, 7, 5], // +x
    ];
    for q in quads {
        t.push([b + q[0], b + q[1], b + q[2]]);
        t.push([b + q[0], b + q[2], b + q[3]]);
    }
}

fn ask() -> SurfaceAsk {
    SurfaceAsk {
        overhang_deg: 45.0,
        overhang_min_area_mm2: 1.0,
        stabilization: true,
        stabilization_min_area_mm2: 4.0,
        resting_mm: 0.1,
    }
}

fn read_all(p: &[[f32; 3]], t: &[[u32; 3]]) -> Surface {
    read(p, t, &Tree::new(p, t), &ask())
}

#[test]
fn a_floating_box_wants_its_underside_alone() {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    boxy(&mut p, &mut t, [0.0, 0.0, 5.0], [10.0, 10.0, 15.0]);
    let s = read_all(&p, &t);
    assert_eq!(s.zone[0], Zone::Overhang);
    assert_eq!(s.zone[1], Zone::Overhang);
    assert!(s.zone[2..].iter().all(|z| *z == Zone::None));
    assert_eq!(s.regions.len(), 1, "the 2 halves are one region");
    assert!((s.regions[0].area_mm2 - 100.0).abs() < 1e-9);
    assert_eq!(s.regions[0].lowest[2], 5.0);
}

#[test]
fn a_face_resting_on_the_model_wants_nothing() {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    boxy(&mut p, &mut t, [0.0, 0.0, 5.0], [10.0, 10.0, 15.0]);
    // A box over it, 0.05 mm above its top: its underside rests on it.
    boxy(&mut p, &mut t, [0.0, 0.0, 15.05], [10.0, 10.0, 20.0]);
    let s = read_all(&p, &t);
    assert_eq!(s.zone[12], Zone::None);
    assert_eq!(s.zone[13], Zone::None);
    assert_eq!(s.zone[0], Zone::Overhang, "the lower box still floats");
    // 2 mm over it, it does not.
    let (mut p, mut t) = (Vec::new(), Vec::new());
    boxy(&mut p, &mut t, [0.0, 0.0, 5.0], [10.0, 10.0, 15.0]);
    boxy(&mut p, &mut t, [0.0, 0.0, 17.0], [10.0, 10.0, 20.0]);
    assert_eq!(read_all(&p, &t).zone[12], Zone::Overhang);
}

#[test]
fn each_face_takes_the_rule_of_its_lean() {
    // A ramp: a quad facing down, leaning `lean` from a wall.
    let ramp = |lean: f64| {
        let a = lean.to_radians();
        // The face spans x and the direction (0, cos, sin) up its slope; its
        // normal points down and out.
        let up = [0.0, a.sin() as f32, a.cos() as f32];
        let k = 10.0f32;
        let p = vec![
            [0.0, 0.0, 10.0],
            [k, 0.0, 10.0],
            [k, up[1] * k, 10.0 + up[2] * k],
            [0.0, up[1] * k, 10.0 + up[2] * k],
        ];
        let t = vec![[0, 2, 1], [0, 3, 2]];
        let s = read_all(&p, &t);
        let lean_read = lean_deg(s.normals[0]);
        assert!(
            (lean_read - lean).abs() < 1e-3,
            "{lean} read as {lean_read}"
        );
        s.zone[0]
    };
    assert_eq!(ramp(60.0), Zone::Overhang);
    assert_eq!(ramp(30.0), Zone::Stabilization);
    assert_eq!(ramp(10.0), Zone::None);
}

#[test]
fn a_region_under_its_least_area_is_left_out() {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    boxy(&mut p, &mut t, [0.0, 0.0, 5.0], [0.8, 0.8, 6.0]);
    let s = read_all(&p, &t);
    assert!(s.regions.is_empty(), "0.64 mm² is under 1 mm²");
    assert!(s.zone.iter().all(|z| *z == Zone::None));
}

/// A binary STL, welded, lifted `lift` mm off the plate.
pub(crate) fn read_stl(path: &str, lift: f32) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let bytes = std::fs::read(path).expect("the STL");
    let count = u32::from_le_bytes(bytes[80..84].try_into().unwrap()) as usize;
    let mut corners = Vec::with_capacity(count * 3);
    for i in 0..count {
        let at = 84 + i * 50 + 12;
        for k in 0..3 {
            let f = |j: usize| {
                let o = at + k * 12 + j * 4;
                f32::from_le_bytes(bytes[o..o + 4].try_into().unwrap())
            };
            corners.push([f(0), f(1), f(2)]);
        }
    }
    let triangles: Vec<[u32; 3]> = (0..count as u32)
        .map(|i| [3 * i, 3 * i + 1, 3 * i + 2])
        .collect();
    let (mut p, t) = bread_geometry::weld(&corners, &triangles, 1e-5);
    let low = p.iter().map(|v| v[2]).fold(f32::MAX, f32::min);
    for v in &mut p {
        v[2] += lift - low;
    }
    (p, t)
}

/// `SC_SURFACE_STL=<binary STL> cargo test … -- --ignored --nocapture`.
#[test]
#[ignore]
fn surface_of_a_real_model() {
    let path = std::env::var("SC_SURFACE_STL").expect("SC_SURFACE_STL");
    let scale: f32 = std::env::var("SC_SURFACE_SCALE").map_or(1.0, |s| s.parse().unwrap());
    let (mut p, t) = read_stl(&path, 0.0);
    for v in &mut p {
        *v = v.map(|c| c * scale);
        v[2] += 5.0;
    }
    let start = std::time::Instant::now();
    let tree = Tree::new(&p, &t);
    let built = start.elapsed();
    let s = read(&p, &t, &tree, &ask());
    let read_in = start.elapsed() - built;
    let count = |z| s.regions.iter().filter(|r| r.zone == z).count();
    let area = |z| -> f64 {
        s.regions
            .iter()
            .filter(|r| r.zone == z)
            .map(|r| r.area_mm2)
            .sum()
    };
    println!(
        "{} faces; tree {built:?}, read {read_in:?}; overhang {} regions {:.1} mm², stabilization {} regions {:.1} mm²",
        t.len(),
        count(Zone::Overhang),
        area(Zone::Overhang),
        count(Zone::Stabilization),
        area(Zone::Stabilization),
    );
}
