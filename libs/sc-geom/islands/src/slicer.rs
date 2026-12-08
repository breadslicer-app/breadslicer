/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Cutting the mesh into printer layers, one plan image of cells each.
//!
//! Layer `k` is read at height `(k + 0.5)·h`, as the printer file is cut. A
//! vertex counts as above a reading height when its `z` is at or over it,
//! below otherwise; a triangle crosses that height when it has corners on
//! both sides. A crossed edge is always cut from its lower to its upper end,
//! so two triangles sharing the edge get bit-identical cut points and a
//! closed mesh gives closed outlines.
//!
//! Each outline segment is directed so that the solid lies on its left for
//! a mesh wound outward. A cell is solid when the winding number at its
//! centre is not zero: overlapping shells read as their union, a cavity
//! wound against its outer shell reads as air, and a mesh wound inward reads
//! as the same solid.

use crate::runs::{Runs, RunsBuilder};

/// Positions and triangles of the scanned mesh, with what makes a triangle
/// usable.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mesh<'a> {
    pub(crate) positions: &'a [[f32; 3]],
    pub(crate) triangles: &'a [[u32; 3]],
}

impl Mesh<'_> {
    /// The three corners of triangle `t`, or `None` when an index is out of
    /// range or a coordinate is not finite.
    pub(crate) fn corners(&self, t: usize) -> Option<[[f64; 3]; 3]> {
        let tri = self.triangles.get(t)?;
        let mut out = [[0.0; 3]; 3];
        for (o, &v) in out.iter_mut().zip(tri) {
            let p = self.positions.get(v as usize)?;
            if !p.iter().all(|c| c.is_finite()) {
                return None;
            }
            *o = p.map(f64::from);
        }
        Some(out)
    }
}

/// The height layer `k` is read at.
pub(crate) fn reading_height(k: i64, h: f64) -> f64 {
    (k as f64 + 0.5) * h
}

/// The centre of row or column `j` of a grid of step `c`.
pub(crate) fn centre(j: i64, c: f64) -> f64 {
    (j as f64 + 0.5) * c
}

/// Smallest `j` whose centre, on a grid of step `c` with half-step centres,
/// lies strictly over `v`.
pub(crate) fn first_centre_over(v: f64, c: f64) -> i64 {
    let mut j = (v / c - 0.5).floor() as i64;
    while centre(j, c) > v {
        j -= 1;
    }
    while centre(j, c) <= v {
        j += 1;
    }
    j
}

/// Smallest `j` whose centre lies at or over `v`.
pub(crate) fn first_centre_at_or_over(v: f64, c: f64) -> i64 {
    let mut j = (v / c - 0.5).ceil() as i64;
    while centre(j - 1, c) >= v {
        j -= 1;
    }
    while centre(j, c) < v {
        j += 1;
    }
    j
}

/// Largest `j` whose centre lies at or under `v`.
pub(crate) fn last_centre_at_or_under(v: f64, c: f64) -> i64 {
    first_centre_over(v, c) - 1
}

/// The layers each triangle crosses, and the triangles crossing each layer.
#[derive(Debug)]
pub(crate) struct LayerIndex {
    /// Number of the first layer any triangle crosses.
    pub(crate) first: i64,
    /// Number of layers from `first` to the last crossed one.
    pub(crate) count: usize,
    offsets: Vec<usize>,
    triangles: Vec<u32>,
}

impl LayerIndex {
    /// The triangles crossing layer `first + local`, in index order.
    pub(crate) fn triangles_of(&self, local: usize) -> &[u32] {
        &self.triangles[self.offsets[local]..self.offsets[local + 1]]
    }
}

/// Largest number of layers scanned. Settings asking for more (a layer
/// height far below any printer's on a large model) are not scanned: four
/// million layers is over 200 m of print at the thinnest layer resin
/// printers use.
const MOST_LAYERS: i64 = 4_000_000;

/// Largest `|coordinate| / step` accepted, so row and column numbers stay
/// well inside `i32`.
const MOST_STEPS: f64 = 1.0e9;

/// Largest number of (triangle, layer) pairs indexed: about 2 GB of
/// indices, far past any mesh a printer can hold.
const MOST_PAIRS: usize = 500_000_000;

/// Indexes which triangles cross which layer, or `None` when nothing
/// crosses any reading height or the settings would need an unreasonable
/// grid.
pub(crate) fn index_layers(mesh: Mesh<'_>, h: f64, c: f64) -> Option<LayerIndex> {
    use rayon::prelude::*;
    let ranges: Vec<[i32; 2]> = (0..mesh.triangles.len())
        .into_par_iter()
        .map(|t| crossed_layers(mesh, t, h, c).unwrap_or([1, 0]))
        .collect();
    let mut lo = i64::MAX;
    let mut hi = i64::MIN;
    for r in &ranges {
        if r[0] <= r[1] {
            lo = lo.min(i64::from(r[0]));
            hi = hi.max(i64::from(r[1]));
        }
    }
    if lo > hi || hi - lo + 1 > MOST_LAYERS {
        return None;
    }
    let count = (hi - lo + 1) as usize;
    // How many triangles start and stop crossing at each layer; the running
    // sum is how many cross it.
    let mut steps = vec![0i64; count + 1];
    for r in &ranges {
        if r[0] <= r[1] {
            steps[(i64::from(r[0]) - lo) as usize] += 1;
            steps[(i64::from(r[1]) - lo) as usize + 1] -= 1;
        }
    }
    let mut offsets = vec![0usize; count + 1];
    let mut running = 0i64;
    let mut total = 0usize;
    for k in 0..count {
        running += steps[k];
        offsets[k] = total;
        total = total.checked_add(running.max(0) as usize)?;
        if total > MOST_PAIRS {
            return None;
        }
    }
    offsets[count] = total;
    let mut cursor = offsets.clone();
    let mut triangles = vec![0u32; total];
    for (t, r) in ranges.iter().enumerate() {
        if r[0] > r[1] {
            continue;
        }
        for k in r[0]..=r[1] {
            let slot = &mut cursor[(i64::from(k) - lo) as usize];
            triangles[*slot] = t as u32;
            *slot += 1;
        }
    }
    Some(LayerIndex {
        first: lo,
        count,
        offsets,
        triangles,
    })
}

/// First and last layer whose reading height triangle `t` crosses.
fn crossed_layers(mesh: Mesh<'_>, t: usize, h: f64, c: f64) -> Option<[i32; 2]> {
    let corners = mesh.corners(t)?;
    let mut zlo = f64::INFINITY;
    let mut zhi = f64::NEG_INFINITY;
    for p in &corners {
        if p[0].abs() / c > MOST_STEPS || p[1].abs() / c > MOST_STEPS || p[2].abs() / h > MOST_STEPS
        {
            return None;
        }
        zlo = zlo.min(p[2]);
        zhi = zhi.max(p[2]);
    }
    // Reading heights strictly over the lowest corner and at or under the
    // highest one.
    let k0 = first_centre_over(zlo, h);
    let k1 = last_centre_at_or_under(zhi, h);
    (k0 <= k1).then_some([k0 as i32, k1 as i32])
}

/// The cells of layer `k`: the plan cross-section at its reading height,
/// sampled at cell centres.
pub(crate) fn slice_layer(mesh: Mesh<'_>, crossing: &[u32], k: i64, h: f64, c: f64) -> Runs {
    let z = reading_height(k, h);
    let mut segments: Vec<[f64; 4]> = Vec::with_capacity(crossing.len());
    for &t in crossing {
        if let Some(s) = cut_triangle(mesh, t as usize, z) {
            segments.push(s);
        }
    }
    rasterize(&segments, c)
}

/// The directed segment where triangle `t` crosses height `z`, as
/// `[x0, y0, x1, y1]`, solid on its left for an outward winding.
fn cut_triangle(mesh: Mesh<'_>, t: usize, z: f64) -> Option<[f64; 4]> {
    let v = mesh.corners(t)?;
    let up = [v[0][2] >= z, v[1][2] >= z, v[2][2] >= z];
    let ups = up.iter().filter(|u| **u).count();
    if ups == 0 || ups == 3 {
        return None;
    }
    // The corner alone on its side, and the two others in winding order.
    let lone = if ups == 1 {
        up.iter().position(|u| *u)?
    } else {
        up.iter().position(|u| !*u)?
    };
    let next = (lone + 1) % 3;
    let prev = (lone + 2) % 3;
    let p = cut_edge(v[lone], v[next], up[lone], z);
    let q = cut_edge(v[prev], v[lone], up[prev], z);
    // With the lone corner above, the cut runs from its outgoing edge to its
    // incoming one with the solid on the left; below, the other way.
    Some(if up[lone] {
        [p[0], p[1], q[0], q[1]]
    } else {
        [q[0], q[1], p[0], p[1]]
    })
}

/// Where edge `a`–`b` crosses height `z`, always computed from its lower end
/// so that both triangles sharing it agree to the bit.
fn cut_edge(a: [f64; 3], b: [f64; 3], a_up: bool, z: f64) -> [f64; 2] {
    let (lo, hi) = if a_up { (b, a) } else { (a, b) };
    let t = (z - lo[2]) / (hi[2] - lo[2]);
    [lo[0] + t * (hi[0] - lo[0]), lo[1] + t * (hi[1] - lo[1])]
}

/// Cells whose centre has a non-zero winding number about the segments.
///
/// A segment crosses row `j` when one end lies under the row's centre line
/// and the other at or over it; a cell is solid when its centre lies at or
/// right of a crossing that makes the winding non-zero and left of the one
/// that brings it back to zero. A row whose winding never comes back to zero
/// (an open mesh) drops its last, unclosed run.
fn rasterize(segments: &[[f64; 4]], c: f64) -> Runs {
    let mut rows: Vec<[i64; 2]> = Vec::with_capacity(segments.len());
    let mut lo = i64::MAX;
    let mut hi = i64::MIN;
    for s in segments {
        let (y0, y1) = (s[1].min(s[3]), s[1].max(s[3]));
        let r = [first_centre_over(y0, c), last_centre_at_or_under(y1, c)];
        if r[0] <= r[1] {
            lo = lo.min(r[0]);
            hi = hi.max(r[1]);
        }
        rows.push(r);
    }
    let mut out = RunsBuilder::new();
    if lo > hi {
        return out.finish();
    }
    let height = (hi - lo + 1) as usize;
    let mut offsets = vec![0usize; height + 1];
    for r in &rows {
        if r[0] <= r[1] {
            for j in r[0]..=r[1] {
                offsets[(j - lo) as usize + 1] += 1;
            }
        }
    }
    for j in 0..height {
        offsets[j + 1] += offsets[j];
    }
    let mut cursor = offsets.clone();
    let mut crossings = vec![(0.0f64, 0i32); offsets[height]];
    for (s, r) in segments.iter().zip(&rows) {
        if r[0] > r[1] {
            continue;
        }
        let rising = s[3] > s[1];
        let (a, b) = if rising {
            ([s[0], s[1]], [s[2], s[3]])
        } else {
            ([s[2], s[3]], [s[0], s[1]])
        };
        let slope = (b[0] - a[0]) / (b[1] - a[1]);
        let sign = if rising { 1 } else { -1 };
        for j in r[0]..=r[1] {
            let y = centre(j, c);
            let x = a[0] + (y - a[1]) * slope;
            let slot = &mut cursor[(j - lo) as usize];
            crossings[*slot] = (x, sign);
            *slot += 1;
        }
    }
    for row in 0..height {
        let list = &mut crossings[offsets[row]..offsets[row + 1]];
        list.sort_unstable_by(|p, q| p.0.total_cmp(&q.0).then(p.1.cmp(&q.1)));
        let j = (lo + row as i64) as i32;
        let mut winding = 0i32;
        let mut open = 0.0;
        let mut i = 0;
        while i < list.len() {
            let x = list[i].0;
            let before = winding;
            while i < list.len() && list[i].0 == x {
                winding += list[i].1;
                i += 1;
            }
            if before == 0 && winding != 0 {
                open = x;
            } else if before != 0 && winding == 0 {
                let a = first_centre_at_or_over(open, c);
                let b = first_centre_at_or_over(x, c);
                out.push(j, [a as i32, b as i32]);
            }
        }
    }
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_lookups_agree_with_their_centres() {
        let c = 0.1;
        for v in [-0.35, -0.05, 0.0, 0.05, 0.051, 0.149, 0.15, 2.0, 3.95] {
            let j = first_centre_over(v, c);
            assert!(centre(j, c) > v && centre(j - 1, c) <= v, "{v}");
            let i = first_centre_at_or_over(v, c);
            assert!(centre(i, c) >= v && centre(i - 1, c) < v, "{v}");
        }
    }

    #[test]
    fn a_square_outline_fills_its_cells_either_way_round() {
        let square = [
            [0.0, 0.0, 1.0, 0.0],
            [1.0, 0.0, 1.0, 1.0],
            [1.0, 1.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 0.0],
        ];
        let reversed: Vec<[f64; 4]> = square.iter().map(|s| [s[2], s[3], s[0], s[1]]).collect();
        let a = rasterize(&square, 0.1);
        let b = rasterize(&reversed, 0.1);
        assert_eq!(a.cell_count(), 100);
        assert_eq!(a, b);
    }
}
