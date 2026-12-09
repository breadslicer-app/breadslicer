/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Heights of the anchors: where a support coming straight up under each
//! start first meets the model.
//!
//! One pass over the triangles answers every start at once: each start asks
//! for the lowest surface over its plan point within one layer height
//! centred on the bottom of its layer, so only triangles reaching into that
//! window are tried against it.

use rayon::prelude::*;

use crate::slicer::Mesh;

/// Triangles handed to one task at a time; also how often cancelling is
/// looked at.
const TRIANGLES_PER_TASK: usize = 16_384;

/// A question: the plan point, and the layer whose bottom the window is
/// centred on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Probe {
    pub(crate) plan: [f64; 2],
    pub(crate) layer: i64,
}

/// The lowest surface height met within each probe's window, or `None`.
/// Returns `None` overall when `stopped` turns true on the way.
pub(crate) fn surface_heights(
    mesh: Mesh<'_>,
    probes: &[Probe],
    h: f64,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<Option<f64>>> {
    if probes.is_empty() {
        return Some(Vec::new());
    }
    let first = probes.iter().map(|p| p.layer).min()?;
    let last = probes.iter().map(|p| p.layer).max()?;
    let count = (last - first + 1) as usize;
    // Probes by layer, each list sorted by x.
    let mut by_layer: Vec<Vec<(f64, f64, u32)>> = vec![Vec::new(); count];
    for (n, p) in probes.iter().enumerate() {
        by_layer[(p.layer - first) as usize].push((p.plan[0], p.plan[1], n as u32));
    }
    for list in &mut by_layer {
        list.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.cmp(&b.2)));
    }
    let asked: Vec<usize> = (0..count).filter(|&k| !by_layer[k].is_empty()).collect();

    let hits: Option<Vec<Vec<(u32, f64)>>> = mesh
        .triangles
        .par_chunks(TRIANGLES_PER_TASK)
        .enumerate()
        .map(|(chunk, tris)| {
            if stopped() {
                return None;
            }
            let mut out = Vec::new();
            for n in 0..tris.len() {
                let Some(v) = mesh.corners(chunk * TRIANGLES_PER_TASK + n) else {
                    continue;
                };
                let zlo = v[0][2].min(v[1][2]).min(v[2][2]);
                let zhi = v[0][2].max(v[1][2]).max(v[2][2]);
                // Layers whose window can reach the triangle, a layer wider
                // each way; the exact window is checked on the hit.
                let k0 = (zlo / h - 0.5).floor() as i64 - 1 - first;
                let k1 = (zhi / h + 0.5).ceil() as i64 + 1 - first;
                if k1 < 0 || k0 >= count as i64 {
                    continue;
                }
                let from = asked.partition_point(|&k| (k as i64) < k0);
                let to = asked.partition_point(|&k| (k as i64) <= k1);
                if from >= to {
                    continue;
                }
                let xlo = v[0][0].min(v[1][0]).min(v[2][0]);
                let xhi = v[0][0].max(v[1][0]).max(v[2][0]);
                let ylo = v[0][1].min(v[1][1]).min(v[2][1]);
                let yhi = v[0][1].max(v[1][1]).max(v[2][1]);
                for &k in &asked[from..to] {
                    let bottom = (first + k as i64) as f64 * h;
                    let (low, high) = (bottom - h / 2.0, bottom + h / 2.0);
                    if zhi < low || zlo > high {
                        continue;
                    }
                    let list = &by_layer[k];
                    let start = list.partition_point(|p| p.0 < xlo);
                    for &(x, y, id) in &list[start..] {
                        if x > xhi {
                            break;
                        }
                        if y < ylo || y > yhi {
                            continue;
                        }
                        if let Some(z) = height_over(v, x, y)
                            && z >= low
                            && z <= high
                        {
                            out.push((id, z));
                        }
                    }
                }
            }
            Some(out)
        })
        .collect();
    let mut best: Vec<Option<f64>> = vec![None; probes.len()];
    for list in hits? {
        for (id, z) in list {
            let b = &mut best[id as usize];
            if b.is_none_or(|old| z < old) {
                *b = Some(z);
            }
        }
    }
    Some(best)
}

/// Height of the triangle over plan point `(x, y)`, when the point lies on
/// it (edges included) and the triangle is not seen edge-on from below.
fn height_over(v: [[f64; 3]; 3], x: f64, y: f64) -> Option<f64> {
    let [a, b, c] = v;
    let det = (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1]);
    if det == 0.0 || !det.is_finite() {
        return None;
    }
    let wb = ((x - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (y - a[1])) / det;
    let wc = ((b[0] - a[0]) * (y - a[1]) - (x - a[0]) * (b[1] - a[1])) / det;
    let wa = 1.0 - wb - wc;
    let slack = -1e-12;
    (wa >= slack && wb >= slack && wc >= slack).then(|| wa * a[2] + wb * b[2] + wc * c[2])
}
