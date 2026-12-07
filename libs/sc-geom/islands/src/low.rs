//! The surface's lowest points: vertices below every vertex within a few
//! edges of them, where the surface around them looks down (the model is
//! above them, not below).
//!
//! Around such a vertex the surface opens upward like a cone or a cup. It is
//! a cone, a tip hanging over nothing, when the faces around the vertex look
//! down on the whole: their outward normals, each weighted by the angle it
//! takes at the vertex, add up to a downward direction. Which way is outward
//! comes from the whole model's signed volume, so a model that faces inward
//! reads the same.

use rayon::prelude::*;

/// A lowest point of the surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LowPoint {
    pub vertex: u32,
    pub position: [f32; 3],
    /// The face around it that looks down the most.
    pub face: u32,
}

pub fn low_points(positions: &[[f32; 3]], triangles: &[[u32; 3]], rings: usize) -> Vec<LowPoint> {
    let n = positions.len();
    let p = |i: u32| positions[i as usize].map(f64::from);

    // Neighbours of each vertex, packed.
    let mut edges: Vec<(u32, u32)> = triangles
        .par_iter()
        .flat_map_iter(|t| {
            (0..3).flat_map(move |k| [(t[k], t[(k + 1) % 3]), (t[(k + 1) % 3], t[k])])
        })
        .collect();
    edges.par_sort_unstable();
    edges.dedup();
    let mut first = vec![0u32; n + 1];
    for &(a, _) in &edges {
        first[a as usize + 1] += 1;
    }
    for v in 0..n {
        first[v + 1] += first[v];
    }
    let near: Vec<u32> = edges.into_iter().map(|e| e.1).collect();
    let neighbours = |v: u32| &near[first[v as usize] as usize..first[v as usize + 1] as usize];

    // Which way is out: the sign of the volume the faces enclose.
    let volume: f64 = triangles
        .par_iter()
        .map(|t| {
            let [a, b, c] = t.map(p);
            a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                + a[2] * (b[0] * c[1] - b[1] * c[0])
        })
        .sum();
    let outward = if volume < 0.0 { -1.0 } else { 1.0 };

    // Each face's unit normal (outward), and every vertex's faces.
    let normals: Vec<[f64; 3]> = triangles
        .par_iter()
        .map(|t| {
            let [a, b, c] = t.map(p);
            let (u, w) = (sub(b, a), sub(c, a));
            let m = cross(u, w);
            let l = dot(m, m).sqrt();
            if l > 0.0 {
                m.map(|x| outward * x / l)
            } else {
                [0.0; 3]
            }
        })
        .collect();
    let mut faces_first = vec![0u32; n + 1];
    for t in triangles {
        for &v in t {
            faces_first[v as usize + 1] += 1;
        }
    }
    for v in 0..n {
        faces_first[v + 1] += faces_first[v];
    }
    let mut fill = faces_first.clone();
    let mut faces = vec![0u32; faces_first[n] as usize];
    for (f, t) in triangles.iter().enumerate() {
        for &v in t {
            faces[fill[v as usize] as usize] = f as u32;
            fill[v as usize] += 1;
        }
    }

    (0..n as u32)
        .into_par_iter()
        .filter_map(|v| {
            let z = positions[v as usize][2];
            let ring = neighbours(v);
            if ring.is_empty() || ring.iter().any(|&w| positions[w as usize][2] <= z) {
                return None;
            }
            // Farther rings, breadth first.
            let mut seen: Vec<u32> = vec![v];
            seen.extend_from_slice(ring);
            let mut edge: Vec<u32> = ring.to_vec();
            for _ in 1..rings {
                let mut next = Vec::new();
                for &u in &edge {
                    for &w in neighbours(u) {
                        if !seen.contains(&w) {
                            if positions[w as usize][2] <= z {
                                return None;
                            }
                            seen.push(w);
                            next.push(w);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                edge = next;
            }
            let around =
                &faces[faces_first[v as usize] as usize..faces_first[v as usize + 1] as usize];
            let mut look = 0.0;
            let mut lowest = (f64::INFINITY, u32::MAX);
            for &f in around {
                let t = triangles[f as usize];
                let k = t.iter().position(|&c| c == v)?;
                let (a, b) = (p(t[(k + 1) % 3]), p(t[(k + 2) % 3]));
                let at = p(v);
                let (u, w) = (sub(a, at), sub(b, at));
                let lengths = (dot(u, u) * dot(w, w)).sqrt();
                if lengths <= 0.0 {
                    continue;
                }
                let angle = (dot(u, w) / lengths).clamp(-1.0, 1.0).acos();
                let nz = normals[f as usize][2];
                look += angle * nz;
                if nz < lowest.0 {
                    lowest = (nz, f);
                }
            }
            (look < 0.0).then(|| LowPoint {
                vertex: v,
                position: positions[v as usize],
                face: lowest.1,
            })
        })
        .collect()
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{boxes, flipped};

    /// A cone hanging tip down, as a closed fan.
    fn hanging_cone(sides: usize) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let mut positions = vec![[0.0, 0.0, 0.0], [0.0, 0.0, 3.0]];
        for k in 0..sides {
            let a = k as f32 / sides as f32 * std::f32::consts::TAU;
            positions.push([2.0 * a.cos(), 2.0 * a.sin(), 3.0]);
        }
        let mut triangles = Vec::new();
        for k in 0..sides as u32 {
            let (a, b) = (2 + k, 2 + (k + 1) % sides as u32);
            triangles.push([0, b, a]);
            triangles.push([1, a, b]);
        }
        (positions, triangles)
    }

    #[test]
    fn a_hanging_tip_is_a_low_point_whichever_way_the_model_faces() {
        let cone = hanging_cone(12);
        let found = low_points(&cone.0, &cone.1, 2);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].vertex, 0);
        let (positions, triangles) = flipped(cone);
        assert_eq!(low_points(&positions, &triangles, 2).len(), 1);
    }

    /// A block with a cone-shaped pit in its top.
    fn pitted_block(sides: usize) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let s = sides as u32;
        let mut positions = vec![[0.0, 0.0, 0.0], [0.0, 0.0, -1.0]];
        for z in [3.0, -1.0] {
            for k in 0..sides {
                let a = k as f32 / sides as f32 * std::f32::consts::TAU;
                positions.push([2.0 * a.cos(), 2.0 * a.sin(), z]);
            }
        }
        let (rim, bottom) = (|k: u32| 2 + k % s, |k: u32| 2 + s + k % s);
        let mut triangles = Vec::new();
        for k in 0..s {
            triangles.push([0, rim(k), rim(k + 1)]);
            triangles.push([rim(k + 1), rim(k), bottom(k)]);
            triangles.push([rim(k + 1), bottom(k), bottom(k + 1)]);
            triangles.push([1, bottom(k + 1), bottom(k)]);
        }
        (positions, triangles)
    }

    #[test]
    fn a_box_and_the_bottom_of_a_pit_are_not() {
        let (positions, triangles) = boxes(&[([0.0, 0.0, 0.0], [2.0, 2.0, 2.0])]);
        assert!(low_points(&positions, &triangles, 2).is_empty());
        let (positions, triangles) = pitted_block(12);
        assert!(low_points(&positions, &triangles, 2).is_empty());
        let (positions, triangles) = flipped(pitted_block(12));
        assert!(low_points(&positions, &triangles, 2).is_empty());
    }
}
