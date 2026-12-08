/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What of a posed model's surface wants supports, and which rule it takes.
//!
//! Each face is read by how far it leans from a wall: 0° is a wall, 90° a
//! flat ceiling. A face leaning past the overhang angle is an overhang; a
//! down-facing face leaning less, but at least [`STABILIZE_FROM_DEG`], is
//! stabilization; a face closer to a wall, or facing up, wants nothing.
//! Each face takes the rule of its own angle, never its neighbours'.
//!
//! A face with the model right under it (within the resting height, 2
//! layers) wants nothing either: it stands on the model the moment it is
//! printed (#235). So does a face between 2 parts that touch.
//!
//! A fine mesh is read as a surface, not facet by facet: a face's lean is
//! the lean of the surface within [`SURFACE_MM`] of it (its neighbours'
//! normals, weighed by their area), so the texture of a sculpt (scales,
//! cloth, chain mail) does not break an overhang into specks, nor speckle a
//! face that looks up (#498). A coarse mesh, whose faces are wider than
//! that, reads as its faces.
//!
//! Faces of one zone joined by their edges make a region, and a region
//! smaller than its rule's least area is left out.

use bread_geometry::{Edges, Tree};
use rayon::prelude::*;

/// Down-facing faces closer to a wall than this want nothing (degrees from
/// a wall).
pub const STABILIZE_FROM_DEG: f64 = 15.0;

/// How far round a face the surface is read (mm).
pub const SURFACE_MM: f64 = 0.4;

/// What a face wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    None,
    Overhang,
    Stabilization,
}

/// The rules the surface is read by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceAsk {
    /// Faces leaning more than this from a wall are overhangs (degrees).
    pub overhang_deg: f64,
    pub overhang_min_area_mm2: f64,
    /// Whether stabilization is read at all.
    pub stabilization: bool,
    pub stabilization_min_area_mm2: f64,
    /// How close the model below may be for a face to rest on it (mm).
    pub resting_mm: f64,
}

/// One region: faces of one zone joined by their edges.
#[derive(Debug, Clone, PartialEq)]
pub struct Region {
    pub zone: Zone,
    pub faces: Vec<u32>,
    pub area_mm2: f64,
    /// Its lowest corner.
    pub lowest: [f64; 3],
}

/// The surface, read.
#[derive(Debug, Clone, Default)]
pub struct Surface {
    /// Per face.
    pub zone: Vec<Zone>,
    /// Per face: its region, if its zone wants anything.
    pub region: Vec<Option<u32>>,
    pub regions: Vec<Region>,
    /// Per face: the outward unit normal of the surface there (see
    /// [`SURFACE_MM`]), and its area.
    pub normals: Vec<[f64; 3]>,
    pub areas: Vec<f64>,
}

/// How far a face with outward normal `n` leans from a wall, when it faces
/// down (degrees; 0 for an up-facing face).
pub fn lean_deg(n: [f64; 3]) -> f64 {
    if n[2] >= 0.0 {
        0.0
    } else {
        (-n[2]).min(1.0).asin().to_degrees()
    }
}

fn corner(positions: &[[f32; 3]], i: u32) -> [f64; 3] {
    positions[i as usize].map(f64::from)
}

/// Reads `positions` and `triangles`, posed on the plate, with `tree` built
/// over them.
pub fn read(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    tree: &Tree,
    ask: &SurfaceAsk,
) -> Surface {
    let (normals, areas): (Vec<[f64; 3]>, Vec<f64>) = triangles
        .par_iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| corner(positions, i));
            let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let n = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            if len > 0.0 && len.is_finite() {
                ([n[0] / len, n[1] / len, n[2] / len], len / 2.0)
            } else {
                ([0.0, 0.0, 0.0], 0.0)
            }
        })
        .unzip();
    let surface = surface_normals(positions, triangles, &normals, &areas);
    let zone: Vec<Zone> = triangles
        .par_iter()
        .enumerate()
        .map(|(f, t)| {
            let lean = lean_deg(surface[f]);
            let wants = if lean > ask.overhang_deg {
                Zone::Overhang
            } else if ask.stabilization && lean >= STABILIZE_FROM_DEG {
                Zone::Stabilization
            } else {
                return Zone::None;
            };
            if areas[f] == 0.0 || rests(positions, *t, tree, ask.resting_mm) {
                Zone::None
            } else {
                wants
            }
        })
        .collect();
    let (region, regions) = regions_of(positions, triangles, &zone, &areas, ask);
    let zone = zone
        .iter()
        .zip(&region)
        .map(|(z, r)| if r.is_some() { *z } else { Zone::None })
        .collect();
    Surface {
        zone,
        region,
        regions,
        normals: surface,
        areas,
    }
}

/// Each face's surface normal: the area-weighed normal of the faces whose
/// centres lie within [`SURFACE_MM`] of its own (itself included), found on
/// a grid of cells that wide.
fn surface_normals(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    normals: &[[f64; 3]],
    areas: &[f64],
) -> Vec<[f64; 3]> {
    use std::collections::HashMap;
    let centres: Vec<[f64; 3]> = triangles
        .par_iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| corner(positions, i));
            [0, 1, 2].map(|k| (a[k] + b[k] + c[k]) / 3.0)
        })
        .collect();
    let cell = |p: [f64; 3]| p.map(|v| (v / SURFACE_MM).floor() as i64);
    let mut grid: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
    for (f, c) in centres.iter().enumerate() {
        if areas[f] > 0.0 {
            grid.entry(cell(*c)).or_default().push(f as u32);
        }
    }
    let r2 = SURFACE_MM * SURFACE_MM;
    (0..triangles.len())
        .into_par_iter()
        .map(|f| {
            if areas[f] == 0.0 {
                return normals[f];
            }
            let c = centres[f];
            let home = cell(c);
            let mut sum = [0.0f64; 3];
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        let Some(near) = grid.get(&[home[0] + dx, home[1] + dy, home[2] + dz])
                        else {
                            continue;
                        };
                        for &g in near {
                            let o = centres[g as usize];
                            let d2 = (o[0] - c[0]).powi(2)
                                + (o[1] - c[1]).powi(2)
                                + (o[2] - c[2]).powi(2);
                            if d2 <= r2 {
                                let (n, a) = (normals[g as usize], areas[g as usize]);
                                sum = [sum[0] + n[0] * a, sum[1] + n[1] * a, sum[2] + n[2] * a];
                            }
                        }
                    }
                }
            }
            let len = (sum[0] * sum[0] + sum[1] * sum[1] + sum[2] * sum[2]).sqrt();
            if len > 0.0 {
                sum.map(|v| v / len)
            } else {
                normals[f]
            }
        })
        .collect()
}

/// Whether the face `t` has the model right under it: a ray straight down
/// from its centre meets the up-facing side of the model within `reach`.
fn rests(positions: &[[f32; 3]], t: [u32; 3], tree: &Tree, reach: f64) -> bool {
    if reach <= 0.0 {
        return false;
    }
    let [a, b, c] = t.map(|i| corner(positions, i));
    let centre = [
        (a[0] + b[0] + c[0]) / 3.0,
        (a[1] + b[1] + c[1]) / 3.0,
        (a[2] + b[2] + c[2]) / 3.0,
    ];
    // Start a hair under the face, so the face itself is not met; only an
    // up-facing side of the model holds it.
    const PAST_ITSELF: f64 = 1e-4;
    tree.hits(centre, [0.0, 0.0, -1.0], PAST_ITSELF, reach, Edges::Closed)
        .iter()
        .any(|hit| hit.front)
}

/// Joins faces of one zone across their edges; regions under their rule's
/// least area are left out.
fn regions_of(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    zone: &[Zone],
    areas: &[f64],
    ask: &SurfaceAsk,
) -> (Vec<Option<u32>>, Vec<Region>) {
    let n = triangles.len();
    let mut parent: Vec<u32> = (0..n as u32).collect();
    fn root(parent: &mut [u32], mut i: u32) -> u32 {
        while parent[i as usize] != i {
            let up = parent[parent[i as usize] as usize];
            parent[i as usize] = up;
            i = up;
        }
        i
    }
    // Edges by their corners, sorted, so faces sharing one meet.
    let mut edges: Vec<(u32, u32, u32)> = triangles
        .iter()
        .enumerate()
        .filter(|(f, _)| zone[*f] != Zone::None)
        .flat_map(|(f, t)| {
            [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])].map(|(a, b)| (a.min(b), a.max(b), f as u32))
        })
        .collect();
    edges.par_sort_unstable();
    for run in edges.chunk_by(|x, y| (x.0, x.1) == (y.0, y.1)) {
        for pair in run.windows(2) {
            let (f, g) = (pair[0].2, pair[1].2);
            if zone[f as usize] == zone[g as usize] {
                let (rf, rg) = (root(&mut parent, f), root(&mut parent, g));
                if rf != rg {
                    parent[rf.max(rg) as usize] = rf.min(rg);
                }
            }
        }
    }
    let mut by_root: std::collections::BTreeMap<u32, Vec<u32>> = Default::default();
    for f in 0..n as u32 {
        if zone[f as usize] != Zone::None {
            by_root.entry(root(&mut parent, f)).or_default().push(f);
        }
    }
    let mut region = vec![None; n];
    let mut regions = Vec::new();
    for faces in by_root.into_values() {
        let z = zone[faces[0] as usize];
        let area: f64 = faces.iter().map(|&f| areas[f as usize]).sum();
        let least = match z {
            Zone::Overhang => ask.overhang_min_area_mm2,
            _ => ask.stabilization_min_area_mm2,
        };
        if area < least {
            continue;
        }
        let lowest = faces
            .iter()
            .flat_map(|&f| triangles[f as usize])
            .map(|i| corner(positions, i))
            .min_by(|a, b| a[2].total_cmp(&b[2]))
            .expect("a region has faces");
        let id = regions.len() as u32;
        for &f in &faces {
            region[f as usize] = Some(id);
        }
        regions.push(Region {
            zone: z,
            faces,
            area_mm2: area,
            lowest,
        });
    }
    (region, regions)
}

/// The `z` of a unit face normal at the overhang limit `overhang_deg` (from
/// vertical): a face whose normal's `z` is below it is an overhang. A face
/// leans `asin(-z)` from a wall (see [`lean_deg`]), so the limit is
/// `-sin(overhang_deg)`.
pub fn down_facing_normal_z(overhang_deg: f64) -> f64 {
    -overhang_deg.to_radians().sin()
}

/// The overhang regions of an indexed mesh for `overhang_deg` (from
/// vertical), read as a run reads them but with no least area and no
/// resting on the model below: what the overhang map shows.
pub fn down_facing_regions(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    overhang_deg: f64,
) -> Vec<Region> {
    let tree = Tree::new(positions, triangles);
    let ask = SurfaceAsk {
        overhang_deg,
        overhang_min_area_mm2: 0.0,
        stabilization: false,
        stabilization_min_area_mm2: f64::INFINITY,
        resting_mm: 0.0,
    };
    read(positions, triangles, &tree, &ask)
        .regions
        .into_iter()
        .filter(|r| r.zone == Zone::Overhang)
        .collect()
}
