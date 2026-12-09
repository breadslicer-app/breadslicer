/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The raft under the supports that stand on the plate.
//!
//! - Lines: a round pad under each base, the raft's height, and a beam from
//!   each base to its neighbours: the edges of the triangulation through the
//!   bases (each triangle's circle holds no other base), so every base is
//!   held from two or more sides and the beams never cross.
//! - Solid: one slab over the bases' hull, grown by the margin, with a rim
//!   round its edge: the rim rises the raft's height above the slab and both
//!   its faces lean out at 45°, so the raft's edge overhangs the plate and a
//!   scraper slides under it.
//!
//! On either raft a support stands on a cone, not on its base disk: the pad
//! or the slab is its base.

use crate::model::{End, Raft, RaftKind, SupportSet};
use crate::shapes::{Builder, SIDES};

/// How far past its shaft a support's cone on the raft reaches: the cone
/// rises at 45°, so it is as high as it is wide.
pub const RAFT_CONE_MM: f64 = 0.4;
/// How far past its cone a lines raft's pad reaches.
const PAD_PAST_CONE_MM: f64 = 0.05;
/// The longest arc step of the solid raft's rounded corners, in radians.
const CORNER_STEP: f64 = std::f64::consts::PI / 12.0;

/// Where a support stands on the raft: its centre and its pad's radius.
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
                radius: s.profile.shaft_mm / 2.0 + RAFT_CONE_MM + PAD_PAST_CONE_MM,
            }
        })
        .collect()
}

/// A circle as a polygon, counter-clockwise.
fn circle(at: [f64; 2], radius: f64) -> Vec<[f64; 2]> {
    (0..SIDES)
        .map(|i| {
            let a = i as f64 / SIDES as f64 * std::f64::consts::TAU;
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
        RaftKind::Lines => {
            for r in roots {
                out.slab(&circle(r.at, r.radius), &[], 0.0, top);
            }
            let points: Vec<[f64; 2]> = roots.iter().map(|r| r.at).collect();
            for (a, b) in triangulation_edges(&points) {
                if let Some(beam) = beam(points[a], points[b], raft.line_width_mm) {
                    out.slab(&beam, &[], 0.0, top);
                }
            }
        }
        RaftKind::Solid => {
            let points: Vec<[f64; 2]> = roots.iter().map(|r| r.at).collect();
            let hull = hull(&points);
            let reach = roots.iter().map(|r| r.radius).fold(0.0, f64::max) + raft.margin_mm;
            // Bottom at the hull, out by the rim's lean to the top, back in
            // by the rim's width, down the rim's inner face to the slab.
            let ring = |grow: f64, z: f64| (rounded_hull(&hull, reach + grow), z);
            out.stack(&[
                ring(0.0, 0.0),
                ring(2.0 * top, 2.0 * top),
                ring(top, 2.0 * top),
                ring(0.0, top),
            ]);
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

/// The convex hull of `points`, counter-clockwise, without points on its
/// edges (Andrew's monotone chain). One point gives one, points in a line
/// give the two ends.
pub fn hull(points: &[[f64; 2]]) -> Vec<[f64; 2]> {
    let mut p: Vec<[f64; 2]> = points.to_vec();
    p.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    p.dedup();
    if p.len() < 3 {
        return p;
    }
    let cross = |o: [f64; 2], a: [f64; 2], b: [f64; 2]| {
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let mut lower: Vec<[f64; 2]> = Vec::new();
    for &q in &p {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], q) <= 0.0 {
            lower.pop();
        }
        lower.push(q);
    }
    let mut upper: Vec<[f64; 2]> = Vec::new();
    for &q in p.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], q) <= 0.0 {
            upper.pop();
        }
        upper.push(q);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// The hull grown by `reach` with round corners, counter-clockwise: an arc
/// round each corner between the normals of its two edges. The corners'
/// arcs keep the same steps whatever `reach` is, so rings of one hull at
/// several reaches match point for point.
fn rounded_hull(hull: &[[f64; 2]], reach: f64) -> Vec<[f64; 2]> {
    use std::f64::consts::TAU;
    let n = hull.len();
    if n == 1 {
        let steps = (TAU / CORNER_STEP).ceil() as usize;
        return (0..steps)
            .map(|i| {
                let a = i as f64 / steps as f64 * TAU;
                [hull[0][0] + reach * a.cos(), hull[0][1] + reach * a.sin()]
            })
            .collect();
    }
    // The outward normal's angle of the edge from corner i to i + 1.
    let normal = |i: usize| {
        let (p, q) = (hull[i], hull[(i + 1) % n]);
        (q[1] - p[1]).atan2(q[0] - p[0]) - std::f64::consts::FRAC_PI_2
    };
    let mut out = Vec::new();
    for i in 0..n {
        let from = normal((i + n - 1) % n);
        let mut span = normal(i) - from;
        while span <= 0.0 {
            span += TAU;
        }
        if n == 2 && span > TAU - 1e-9 {
            span = std::f64::consts::PI;
        }
        let steps = ((span / CORNER_STEP).ceil() as usize).max(1);
        for k in 0..=steps {
            let a = from + span * k as f64 / steps as f64;
            out.push([hull[i][0] + reach * a.cos(), hull[i][1] + reach * a.sin()]);
        }
    }
    out
}

/// The edges of the Delaunay triangulation of `points` (Bowyer–Watson),
/// each once, lower index first. Fewer than 3 points: the segment between
/// 2; points all in a line: the chain along it.
pub fn triangulation_edges(points: &[[f64; 2]]) -> Vec<(usize, usize)> {
    let n = points.len();
    if n < 2 {
        return Vec::new();
    }
    // Points on one spot stand as one.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        points[a][0]
            .total_cmp(&points[b][0])
            .then(points[a][1].total_cmp(&points[b][1]))
    });
    order.dedup_by(|a, b| points[*a] == points[*b]);
    if order.len() < 2 {
        return Vec::new();
    }
    let in_line = {
        let (p, q) = (points[order[0]], points[*order.last().expect("2 or more")]);
        order.iter().all(|&i| {
            let r = points[i];
            ((q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])).abs() < 1e-9
        })
    };
    if in_line {
        let mut edges: Vec<(usize, usize)> = order
            .windows(2)
            .map(|w| (w[0].min(w[1]), w[0].max(w[1])))
            .collect();
        edges.sort_unstable();
        return edges;
    }

    // A triangle round every point, far enough that its corners never sit
    // on a real triangle's circle.
    let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
    for &i in &order {
        for k in 0..2 {
            lo[k] = lo[k].min(points[i][k]);
            hi[k] = hi[k].max(points[i][k]);
        }
    }
    let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1.0);
    let mid = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
    let mut all: Vec<[f64; 2]> = order.iter().map(|&i| points[i]).collect();
    let m = all.len();
    all.push([mid[0] - 40.0 * span, mid[1] - 30.0 * span]);
    all.push([mid[0] + 40.0 * span, mid[1] - 30.0 * span]);
    all.push([mid[0], mid[1] + 40.0 * span]);

    // Each triangle counter-clockwise, with its circle's centre and radius².
    let circle_of = |t: [usize; 3]| {
        let (a, b, c) = (all[t[0]], all[t[1]], all[t[2]]);
        let d = 2.0 * (a[0] * (b[1] - c[1]) + b[0] * (c[1] - a[1]) + c[0] * (a[1] - b[1]));
        let sq = |p: [f64; 2]| p[0] * p[0] + p[1] * p[1];
        let x = (sq(a) * (b[1] - c[1]) + sq(b) * (c[1] - a[1]) + sq(c) * (a[1] - b[1])) / d;
        let y = (sq(a) * (c[0] - b[0]) + sq(b) * (a[0] - c[0]) + sq(c) * (b[0] - a[0])) / d;
        ([x, y], (a[0] - x).powi(2) + (a[1] - y).powi(2))
    };
    let mut triangles: Vec<([usize; 3], [f64; 2], f64)> = Vec::new();
    let first = [m, m + 1, m + 2];
    let (c, r2) = circle_of(first);
    triangles.push((first, c, r2));
    for p in 0..m {
        let q = all[p];
        let (bad, good): (Vec<_>, Vec<_>) = triangles.into_iter().partition(|(_, c, r2)| {
            (q[0] - c[0]).powi(2) + (q[1] - c[1]).powi(2) < r2 * (1.0 + 1e-12)
        });
        triangles = good;
        // The hole's edges: those of the bad triangles that only one holds.
        let mut edges: Vec<(usize, usize)> = Vec::new();
        for (t, ..) in &bad {
            for k in 0..3 {
                let e = (t[k], t[(k + 1) % 3]);
                if let Some(at) = edges.iter().position(|&f| f == (e.1, e.0)) {
                    edges.swap_remove(at);
                } else {
                    edges.push(e);
                }
            }
        }
        for (a, b) in edges {
            let t = [a, b, p];
            let (c, r2) = circle_of(t);
            triangles.push((t, c, r2));
        }
    }
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (t, ..) in &triangles {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            if a < m && b < m {
                let (a, b) = (order[a], order[b]);
                out.push((a.min(b), a.max(b)));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}
