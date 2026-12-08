/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! The surface where a field on the grid's cell centres crosses zero.
//!
//! The centres are the corners of a second lattice of cubes, each cut into
//! six tetrahedra round its diagonal from `(0,0,0)` to `(1,1,1)`, the same
//! way in every cube, so neighbouring cubes meet face to face. In each
//! tetrahedron the field is taken as linear, and its zero set is one
//! triangle or one quad whose corners lie on the tetrahedron's edges. A
//! corner is named by its edge alone (the lattice point at its lower end and
//! which of the seven edge directions it runs), so the two tetrahedra on an
//! edge share the corner exactly and the surface is closed by construction.
//!
//! Which way a triangle faces comes from the tetrahedron's corner order: the
//! six are listed so that their corners turn positively, and each case's
//! triangle is written in an order that, for such a tetrahedron, faces the
//! positive corners. No geometry is consulted for it.
//!
//! The field must be away from zero at every centre (no value in
//! `(−MIN, MIN)` for some small `MIN`): then no corner falls on a lattice
//! point and no two corners of a triangle meet.
//!
//! A corner is first placed where the straight line between its edge's two
//! values crosses zero. A caller that knows the field exactly between the
//! centres can move it to the true zero on its edge ([`Exact`]); it stays
//! on the edge, a little away from both ends, so the surface keeps its
//! shape and its closure.

use rayon::prelude::*;

use crate::grid::VoxelGrid;
use crate::mesh::{IndexedMesh, Vec3};

/// The offset of each of a cube's corners, by bits: x 1, y 2, z 4.
const fn corner(bits: usize) -> [usize; 3] {
    [bits & 1, (bits >> 1) & 1, (bits >> 2) & 1]
}

/// The six tetrahedra of a cube, as corner bits, each turning positively:
/// `(0, a, a+b, 7)` for the axes in an even order, the middle two swapped
/// for an odd one.
const TETS: [[usize; 4]; 6] = [
    // x, y, z (even)
    [0, 1, 3, 7],
    // x, z, y (odd)
    [0, 5, 1, 7],
    // y, x, z (odd)
    [0, 3, 2, 7],
    // y, z, x (even)
    [0, 2, 6, 7],
    // z, x, y (even)
    [0, 4, 5, 7],
    // z, y, x (odd)
    [0, 6, 4, 7],
];

/// For a tetrahedron's corner `k`, the other three in an order that makes
/// `(k, a, b, c)` an even arrangement of `(0, 1, 2, 3)`.
const OTHERS: [[usize; 3]; 4] = [[1, 2, 3], [0, 3, 2], [0, 1, 3], [0, 2, 1]];

/// Whether the arrangement `p` of `(0, 1, 2, 3)` is even.
fn even(p: [usize; 4]) -> bool {
    let mut inversions = 0;
    for i in 0..4 {
        for j in i + 1..4 {
            if p[i] > p[j] {
                inversions += 1;
            }
        }
    }
    inversions % 2 == 0
}

/// The field's true zero on the edge from cell `lo` to cell `hi` (centres
/// `a` and `b`, values `fa` ≤ 0 < `fb` there): where along it, from 0 at `a`
/// to 1 at `b`, or `None` to keep the straight line's crossing.
pub(crate) type Exact<'a> =
    dyn Fn(usize, usize, [f64; 3], [f64; 3], f64, f64) -> Option<f64> + Sync + 'a;

/// How close to an edge's end a corner may be moved, as a share of the
/// edge: keeps corners of neighbouring edges apart.
const END_CLEARANCE: f64 = 1e-3;

/// The zero surface of `field` (one value per cell of `grid`, none in
/// `(−MIN, MIN)`), facing the side where the field is positive.
pub(crate) fn zero_surface(
    grid: &VoxelGrid,
    field: &[f32],
    exact: Option<&Exact<'_>>,
) -> IndexedMesh {
    let [nx, ny, nz] = grid.dims;
    if nx < 2 || ny < 2 || nz < 2 {
        return IndexedMesh::default();
    }
    let step = [1, nx, nx * ny];
    // The lattice point at a cube's corner `bits`, from the cube's own.
    let at = |base: usize, bits: usize| {
        let c = corner(bits);
        base + c[0] * step[0] + c[1] * step[1] + c[2] * step[2]
    };
    // An edge from corner bits `a` to `b` (b above a on every axis it
    // differs) of the cube at `base`: its name.
    let edge = |base: usize, a: usize, b: usize| -> u64 {
        let (lo, hi) = if a & b == a { (a, b) } else { (b, a) };
        (at(base, lo) as u64) * 7 + (hi - lo - 1) as u64
    };
    // A corner by its edge's name, the straight line's crossing or, when
    // `refine`, the exact one.
    let locate = |name: u64, refine: bool| -> [f64; 3] {
        let lo = (name / 7) as usize;
        let dir = (name % 7) as usize + 1;
        let d = corner(dir);
        let hi = lo + d[0] * step[0] + d[1] * step[1] + d[2] * step[2];
        let (fa, fb) = (f64::from(field[lo]), f64::from(field[hi]));
        // The end at or below zero first.
        let (from, to, f_from, f_to, flip) = if fa <= 0.0 {
            (lo, hi, fa, fb, false)
        } else {
            (hi, lo, fb, fa, true)
        };
        let (x, y, z) = grid.coords(lo);
        let c = grid.center(x, y, z);
        let cell = f64::from(grid.cell_mm);
        let a = [f64::from(c.x), f64::from(c.y), f64::from(c.z)];
        let b = [
            a[0] + cell * d[0] as f64,
            a[1] + cell * d[1] as f64,
            a[2] + cell * d[2] as f64,
        ];
        let (pa, pb) = if flip { (b, a) } else { (a, b) };
        let mut t = f_from / (f_from - f_to);
        if refine
            && let Some(found) = exact.and_then(|e| e(from, to, pa, pb, f_from, f_to))
            && found.is_finite()
        {
            t = found.clamp(END_CLEARANCE, 1.0 - END_CLEARANCE);
        }
        [
            pa[0] + t * (pb[0] - pa[0]),
            pa[1] + t * (pb[1] - pa[1]),
            pa[2] + t * (pb[2] - pa[2]),
        ]
    };
    let place = |name: u64| locate(name, false);
    let dist2 = |a: [f64; 3], b: [f64; 3]| {
        (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
    };
    // Where along each row of centres the field is positive, first to last:
    // a cube can only be crossed where one of its four rows has a positive
    // value at or next to it.
    let spans: Vec<(usize, usize)> = field
        .par_chunks(nx)
        .map(|row| {
            let first = row.iter().position(|v| *v > 0.0);
            let last = row.iter().rposition(|v| *v > 0.0);
            match (first, last) {
                (Some(a), Some(b)) => (a, b),
                _ => (usize::MAX, 0),
            }
        })
        .collect();
    let slabs: Vec<Vec<[u64; 3]>> = (0..nz - 1)
        .into_par_iter()
        .map(|z| {
            let mut out = Vec::new();
            for y in 0..ny - 1 {
                let rows = [(y, z), (y + 1, z), (y, z + 1), (y + 1, z + 1)];
                let (from, to) = rows.iter().fold((usize::MAX, 0), |(a, b), &(ry, rz)| {
                    let (c, d) = spans[ry + ny * rz];
                    (a.min(c), b.max(d))
                });
                if from > to {
                    continue;
                }
                for x in from.saturating_sub(1)..to.min(nx - 2) + 1 {
                    let base = grid.index(x, y, z);
                    let values: [f32; 8] = std::array::from_fn(|b| field[at(base, b)]);
                    let positive = values.iter().filter(|v| **v > 0.0).count();
                    if positive == 0 || positive == 8 {
                        continue;
                    }
                    for tet in TETS {
                        let up: [bool; 4] = tet.map(|b| values[b] > 0.0);
                        let count = up.iter().filter(|u| **u).count();
                        let name = |i: usize, j: usize| edge(base, tet[i], tet[j]);
                        match count {
                            1 => {
                                let k = up.iter().position(|u| *u).unwrap_or(0);
                                let [a, b, c] = OTHERS[k];
                                out.push([name(k, a), name(k, c), name(k, b)]);
                            }
                            3 => {
                                let k = up.iter().position(|u| !*u).unwrap_or(0);
                                let [a, b, c] = OTHERS[k];
                                out.push([name(k, a), name(k, b), name(k, c)]);
                            }
                            2 => {
                                let mut pos = [0usize; 2];
                                let mut neg = [0usize; 2];
                                let (mut np, mut nn) = (0, 0);
                                for (i, &u) in up.iter().enumerate() {
                                    if u {
                                        pos[np] = i;
                                        np += 1;
                                    } else {
                                        neg[nn] = i;
                                        nn += 1;
                                    }
                                }
                                let (p, q) = (pos[0], pos[1]);
                                let (r, s) = if even([p, q, neg[0], neg[1]]) {
                                    (neg[0], neg[1])
                                } else {
                                    (neg[1], neg[0])
                                };
                                // The quad pr, qr, qs, ps faces p and q; it is
                                // cut along its shorter diagonal.
                                let quad = [name(p, r), name(q, r), name(q, s), name(p, s)];
                                let at = quad.map(place);
                                if dist2(at[0], at[2]) <= dist2(at[1], at[3]) {
                                    out.push([quad[0], quad[1], quad[2]]);
                                    out.push([quad[0], quad[2], quad[3]]);
                                } else {
                                    out.push([quad[0], quad[1], quad[3]]);
                                    out.push([quad[1], quad[2], quad[3]]);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            out
        })
        .collect();
    let faces: Vec<[u64; 3]> = slabs.into_iter().flatten().collect();
    let mut names: Vec<u64> = Vec::with_capacity(faces.len() * 3);
    for f in &faces {
        names.extend_from_slice(f);
    }
    names.par_sort_unstable();
    names.dedup();
    let positions: Vec<Vec3> = names
        .par_iter()
        .map(|&name| {
            let p = locate(name, true);
            Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)
        })
        .collect();
    let number = |name: u64| names.binary_search(&name).unwrap_or(0) as u32;
    let triangles = faces.par_iter().map(|f| f.map(number)).collect();
    IndexedMesh::new(positions, triangles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::Aabb;
    use crate::topology::is_edge_manifold;

    #[test]
    fn the_tetrahedra_turn_positively_and_fill_the_cube() {
        let mut volume = 0.0;
        for tet in TETS {
            let [a, b, c, d] = tet.map(|bits| corner(bits).map(|v| v as f64));
            let e = |p: [f64; 3]| [p[0] - a[0], p[1] - a[1], p[2] - a[2]];
            let (u, v, w) = (e(b), e(c), e(d));
            let det = u[0] * (v[1] * w[2] - v[2] * w[1]) - u[1] * (v[0] * w[2] - v[2] * w[0])
                + u[2] * (v[0] * w[1] - v[1] * w[0]);
            assert!(det > 0.0, "{tet:?}");
            volume += det / 6.0;
        }
        assert!((volume - 1.0).abs() < 1e-12);
        for (k, others) in OTHERS.iter().enumerate() {
            assert!(even([k, others[0], others[1], others[2]]));
        }
    }

    /// A ball's distance field gives a closed sphere facing out of the
    /// positive side (into the ball, here): negative volume as the cavity
    /// would read, close to the ball's.
    #[test]
    fn a_ball_gives_a_closed_sphere_facing_its_inside() {
        let bbox = Aabb {
            min: Vec3::new(-6.0, -6.0, -6.0),
            max: Vec3::new(6.0, 6.0, 6.0),
        };
        let grid = VoxelGrid::around(&bbox, 0.5);
        let field: Vec<f32> = (0..grid.len())
            .map(|i| {
                let (x, y, z) = grid.coords(i);
                let v = 4.0 - grid.center(x, y, z).length();
                if v.abs() < 1e-4 { -1e-4 } else { v }
            })
            .collect();
        let mesh = zero_surface(&grid, &field, None);
        assert!(is_edge_manifold(&mesh));
        let ball = 4.0 / 3.0 * std::f64::consts::PI * 64.0;
        let volume = -mesh.signed_volume();
        assert!((volume - ball).abs() < 0.02 * ball, "{volume} {ball}");
        for p in &mesh.positions {
            assert!((p.length() - 4.0).abs() < 0.02, "{p:?}");
        }
    }
}
