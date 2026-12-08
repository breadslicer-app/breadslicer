/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The raft under the supports that stand on the plate.
//!
//! - Solid: one slab round every base, each base's disk grown by the margin;
//!   bases close enough share a slab, the rest stand on their own.
//! - Lines: a pad under each base, and beams joining the bases along the
//!   shortest tree through them, so every base is held to the others while
//!   the raft covers as little of the plate as it can.

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::overlay::FloatOverlay;

use crate::model::{End, Raft, RaftKind, SupportSet};
use crate::shapes::{Builder, SIDES};

/// Where a support stands on the raft: its centre and its base's radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Root {
    pub at: [f64; 2],
    pub radius: f64,
}

/// The bases of `sets`' supports that stand on the plate.
pub fn roots<'a>(sets: impl IntoIterator<Item = &'a SupportSet>) -> Vec<Root> {
    sets.into_iter()
        .flat_map(|set| &set.supports)
        .filter(|s| s.end == End::Plate)
        .map(|s| {
            let p = *s.path.last().expect("a support has a path");
            Root {
                at: [p[0], p[1]],
                radius: s.profile.base_mm / 2.0,
            }
        })
        .collect()
}

/// A circle as a polygon, counter-clockwise, with more sides than a shaft so
/// a flat raft edge does not show its facets.
fn circle(at: [f64; 2], radius: f64) -> Vec<[f64; 2]> {
    let sides = SIDES * 2;
    (0..sides)
        .map(|i| {
            let a = i as f64 / sides as f64 * std::f64::consts::TAU;
            [at[0] + radius * a.cos(), at[1] + radius * a.sin()]
        })
        .collect()
}

/// The raft's solids for `roots`.
pub fn raft(raft: &Raft, roots: &[Root]) -> Builder {
    let mut out = Builder::default();
    if roots.is_empty() {
        return out;
    }
    let top = raft.top_mm();
    match raft.kind {
        RaftKind::Off => {}
        RaftKind::Solid => {
            let disks: Vec<Vec<[f64; 2]>> = roots
                .iter()
                .map(|r| circle(r.at, r.radius + raft.margin_mm))
                .collect();
            let shapes =
                FloatOverlay::with_subj(&disks).overlay(OverlayRule::Subject, FillRule::NonZero);
            for shape in shapes {
                let Some((outline, holes)) = shape.split_first() else {
                    continue;
                };
                out.slab(outline, holes, 0.0, top);
            }
        }
        RaftKind::Lines => {
            for r in roots {
                out.slab(&circle(r.at, r.radius), &[], 0.0, top);
            }
            for (a, b) in shortest_tree(roots) {
                let (p, q) = (roots[a].at, roots[b].at);
                let d = [q[0] - p[0], q[1] - p[1]];
                let len = (d[0] * d[0] + d[1] * d[1]).sqrt();
                if len <= 0.0 {
                    continue;
                }
                let half = raft.line_width_mm / 2.0;
                let n = [-d[1] / len * half, d[0] / len * half];
                let beam = [
                    [p[0] - n[0], p[1] - n[1]],
                    [q[0] - n[0], q[1] - n[1]],
                    [q[0] + n[0], q[1] + n[1]],
                    [p[0] + n[0], p[1] + n[1]],
                ];
                out.slab(&beam, &[], 0.0, top);
            }
        }
    }
    out
}

/// The edges of the shortest tree through `roots` (Prim's, O(n²): rafts hold
/// hundreds of bases, not millions).
pub fn shortest_tree(roots: &[Root]) -> Vec<(usize, usize)> {
    let n = roots.len();
    if n < 2 {
        return Vec::new();
    }
    let d2 = |a: usize, b: usize| {
        let (p, q) = (roots[a].at, roots[b].at);
        (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)
    };
    let mut joined = vec![false; n];
    let mut best: Vec<(f64, usize)> = (0..n).map(|i| (d2(0, i), 0)).collect();
    joined[0] = true;
    let mut edges = Vec::with_capacity(n - 1);
    for _ in 1..n {
        let next = (0..n)
            .filter(|&i| !joined[i])
            .min_by(|&a, &b| best[a].0.total_cmp(&best[b].0).then(a.cmp(&b)))
            .expect("one is left");
        joined[next] = true;
        edges.push((best[next].1, next));
        for i in 0..n {
            if !joined[i] {
                let d = d2(next, i);
                if d < best[i].0 {
                    best[i] = (d, next);
                }
            }
        }
    }
    edges
}
