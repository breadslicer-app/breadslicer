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
//!   the raft covers as little of the plate as it can. Each beam opens into
//!   its pads in a curve (a rib, not a stick butted against a disk), and each
//!   pad's outer edge slopes out at 45° down to the plate, so the raft grips
//!   the plate wider than it stands and a scraper finds its edge.

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::overlay::FloatOverlay;
use i_overlay::mesh::float::outline::offset::OutlineOffset;
use i_overlay::mesh::float::style::{LineJoin, OutlineStyle};

use crate::model::{End, Raft, RaftKind, SupportSet};
use crate::shapes::{Builder, SIDES};

/// The radius of the curve a lines raft's beam opens in where it meets a pad.
pub const RIB_MM: f64 = 1.5;
/// The height of each step of a lines raft's sloped pad edge: a layer, so the
/// print follows the slope layer by layer.
const SLOPE_STEP_MM: f64 = 0.05;
/// The most steps a slope is drawn in.
const SLOPE_STEPS_MOST: usize = 16;
/// The longest arc step of a round offset, in radians.
const ARC_STEP: f64 = 0.3;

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
            let beams: Vec<Vec<[f64; 2]>> = shortest_tree(roots)
                .into_iter()
                .filter_map(|(a, b)| beam(roots[a].at, roots[b].at, raft.line_width_mm))
                .collect();
            // The ribbed outline is the raft's top; the pads' slope is drawn
            // under it in steps a layer high, each step's pads as wide as the
            // 45° edge is at the middle of the step.
            let mut parts: Vec<Vec<[f64; 2]>> =
                roots.iter().map(|r| circle(r.at, r.radius)).collect();
            parts.extend(beams);
            let top_outline = ribbed(&parts, RIB_MM);
            let steps = ((top / SLOPE_STEP_MM).ceil() as usize).clamp(1, SLOPE_STEPS_MOST);
            for k in 0..steps {
                let z0 = top * k as f64 / steps as f64;
                let z1 = top * (k + 1) as f64 / steps as f64;
                let flare = top - (z0 + z1) / 2.0;
                let mut step: Vec<Vec<[f64; 2]>> = top_outline
                    .iter()
                    .flat_map(|shape| shape.iter().cloned())
                    .collect();
                step.extend(roots.iter().map(|r| circle(r.at, r.radius + flare)));
                let shapes =
                    FloatOverlay::with_subj(&step).overlay(OverlayRule::Subject, FillRule::NonZero);
                for shape in shapes {
                    let Some((outline, holes)) = shape.split_first() else {
                        continue;
                    };
                    out.slab(outline, holes, z0, z1);
                }
            }
        }
    }
    out
}

/// A beam `width` wide from `p` to `q`, counter-clockwise; `None` when they
/// stand on one spot.
fn beam(p: [f64; 2], q: [f64; 2], width: f64) -> Option<Vec<[f64; 2]>> {
    let d = [q[0] - p[0], q[1] - p[1]];
    let len = (d[0] * d[0] + d[1] * d[1]).sqrt();
    if len <= 0.0 {
        return None;
    }
    let half = width / 2.0;
    let n = [-d[1] / len * half, d[0] / len * half];
    Some(vec![
        [p[0] - n[0], p[1] - n[1]],
        [q[0] - n[0], q[1] - n[1]],
        [q[0] + n[0], q[1] + n[1]],
        [p[0] + n[0], p[1] + n[1]],
    ])
}

/// The union of `parts` with every inner corner rounded to `rib`: grown by
/// `rib` and shrunk back, so where a beam meets a pad the two run into each
/// other along an arc, and the outer edges stay where they were.
fn ribbed(parts: &[Vec<[f64; 2]>], rib: f64) -> Vec<Vec<Vec<[f64; 2]>>> {
    let joined = FloatOverlay::with_subj(parts).overlay(OverlayRule::Subject, FillRule::NonZero);
    if rib <= 0.0 {
        return joined;
    }
    let grown = joined.outline(&OutlineStyle::new(rib).line_join(LineJoin::Round(ARC_STEP)));
    grown.outline(&OutlineStyle::new(-rib).line_join(LineJoin::Round(ARC_STEP)))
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
