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
//!   scraper slides under it. In the middle of each straight edge a cut
//!   3 mm wide takes the rim away and chamfers the slab's edge, so a scraper
//!   goes in there.
//! - Mixed: the solid raft's edge, rim and cuts, its slab kept only as a
//!   band one line past the cuts' chamfer, and inside it the lines raft's
//!   pads and beams, as high as the slab.
//!
//! On either raft a support stands on a cone, not on its base disk: the pad
//! or the slab is its base.

use crate::model::{End, Raft, RaftKind, SupportSet};
use crate::shapes::{Builder, SIDES, Station};

/// How far past its shaft a support's cone on the raft reaches: the cone
/// rises at 45°, so it is as high as it is wide.
pub const RAFT_CONE_MM: f64 = 0.4;
/// How far past its cone a lines raft's pad reaches.
const PAD_PAST_CONE_MM: f64 = 0.05;
/// The longest arc step of the solid raft's rounded corners, in radians.
const CORNER_STEP: f64 = std::f64::consts::PI / 12.0;
/// How wide the cut in the middle of each straight edge of the solid raft
/// is: a gap in the rim where a scraper goes in.
const CUT_WIDTH_MM: f64 = 3.0;
/// How far in from the slab's edge the cut's chamfer starts on the plate, in
/// slab heights.
const CUT_FOOT: f64 = 0.5;
/// How much further in the chamfer reaches at the slab's top, in slab
/// heights: it rises at about 34°.
const CUT_RISE: f64 = 1.5;
/// How far a cut keeps from the ends of its edge.
const CUT_END_GAP_MM: f64 = 0.5;
/// How far a cut keeps from a support's pad.
const CUT_CLEARANCE_MM: f64 = 0.1;
/// The step a cut moves along its edge, looking for room off the pads.
const CUT_STEP_MM: f64 = 0.25;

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
        RaftKind::Lines => lines(&mut out, roots, raft.line_width_mm, top),
        RaftKind::Solid | RaftKind::Mixed => {
            let points: Vec<[f64; 2]> = roots.iter().map(|r| r.at).collect();
            let hull = hull(&points);
            let reach = roots.iter().map(|r| r.radius).fold(0.0, f64::max) + raft.margin_mm;
            let stations = solid_stations(&hull, reach, top, roots);
            if raft.kind == RaftKind::Solid {
                out.sweep(&stations, &[]);
            } else {
                // The slab kept as a band past the cuts' chamfer by one
                // line, the rest of it open and crossed by lines.
                let band = (CUT_FOOT + CUT_RISE) * top + raft.line_width_mm;
                out.sweep(&stations, &inner_outline(&hull, reach - band));
                lines(&mut out, roots, raft.line_width_mm, top);
            }
        }
    }
    out
}

/// A lines raft over `roots`, `height` high: a pad under each base and a
/// beam `width` wide along each edge of the triangulation through them.
fn lines(out: &mut Builder, roots: &[Root], width: f64, height: f64) {
    for r in roots {
        out.slab(&circle(r.at, r.radius), &[], 0.0, height);
    }
    let points: Vec<[f64; 2]> = roots.iter().map(|r| r.at).collect();
    for (a, b) in triangulation_edges(&points) {
        if let Some(beam) = beam(points[a], points[b], width) {
            out.slab(&beam, &[], 0.0, height);
        }
    }
}

/// The convex `hull` grown by `offset` with round corners, or shrunk by
/// it when it is negative, counter-clockwise; empty for a hull of fewer than
/// 3 points or one that shrinks to under 1 mm².
fn inner_outline(hull: &[[f64; 2]], offset: f64) -> Vec<[f64; 2]> {
    if hull.len() < 3 {
        return Vec::new();
    }
    let outline = if offset > 1e-6 {
        (0..hull.len())
            .flat_map(|i| {
                rounded_hull_corner(hull, i)
                    .into_iter()
                    .map(move |a| [hull[i][0] + offset * a.cos(), hull[i][1] + offset * a.sin()])
            })
            .collect()
    } else {
        // Each edge moved in by the shrink, the polygon cut by it.
        let d = -offset.min(0.0);
        let n = hull.len();
        let mut out: Vec<[f64; 2]> = hull.to_vec();
        for i in 0..n {
            let (p, q) = (hull[i], hull[(i + 1) % n]);
            let e = [q[0] - p[0], q[1] - p[1]];
            let len = e[0].hypot(e[1]);
            // How far `a` is in from the edge's line moved in by `d`: inward
            // is left of a counter-clockwise edge.
            let inside = |a: [f64; 2]| (e[0] * (a[1] - p[1]) - e[1] * (a[0] - p[0])) / len - d;
            let mut next = Vec::new();
            for k in 0..out.len() {
                let (a, b) = (out[k], out[(k + 1) % out.len()]);
                let (sa, sb) = (inside(a), inside(b));
                if sa >= 0.0 {
                    next.push(a);
                }
                if (sa >= 0.0) != (sb >= 0.0) {
                    let t = sa / (sa - sb);
                    next.push([a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])]);
                }
            }
            out = next;
            if out.len() < 3 {
                return Vec::new();
            }
        }
        out
    };
    let area = (0..outline.len())
        .map(|k| {
            let (a, b) = (outline[k], outline[(k + 1) % outline.len()]);
            a[0] * b[1] - a[1] * b[0]
        })
        .sum::<f64>()
        / 2.0;
    if area < 1.0 { Vec::new() } else { outline }
}

/// The solid raft round `hull` grown by `reach`, slab `top` high, as the
/// stations of one sweep. Each station's section, out from the slab's edge
/// along its normal: up the outer face at 45° to twice the slab's height,
/// back in by the slab's height, down the inner face at 45° to the slab's
/// top. In the middle of each straight edge, where it misses every pad, a
/// cut takes the rim away for `CUT_WIDTH_MM` and chamfers the slab's edge
/// down and out.
fn solid_stations(hull: &[[f64; 2]], reach: f64, top: f64, roots: &[Root]) -> Vec<Station> {
    let rim = |p: [f64; 2], n: [f64; 2]| Station {
        profile: [
            (0.0, 0.0),
            (2.0 * top, 2.0 * top),
            (top, 2.0 * top),
            (0.0, top),
        ]
        .map(|(o, z)| [p[0] + o * n[0], p[1] + o * n[1], z])
        .to_vec(),
        wall_to_next: false,
    };
    let (foot, inner) = (CUT_FOOT * top, (CUT_FOOT + CUT_RISE) * top);
    let chamfer = |p: [f64; 2], n: [f64; 2]| Station {
        profile: [(-foot, 0.0), (-inner, top)]
            .map(|(o, z)| [p[0] + o * n[0], p[1] + o * n[1], z])
            .to_vec(),
        wall_to_next: false,
    };
    let n = hull.len();
    let corner = |i: usize| -> Vec<([f64; 2], [f64; 2])> {
        rounded_hull_corner(hull, i)
            .into_iter()
            .map(|a| {
                let d = [a.cos(), a.sin()];
                ([hull[i][0] + reach * d[0], hull[i][1] + reach * d[1]], d)
            })
            .collect()
    };
    let mut out = Vec::new();
    for i in 0..n {
        for (p, d) in corner(i) {
            out.push(rim(p, d));
        }
        if n < 2 {
            continue;
        }
        // The straight edge to the next corner: from the last point of this
        // corner's arc, along the hull's edge, out along its normal.
        let (from, normal) = *corner(i).last().expect("an arc has points");
        let q = hull[(i + 1) % n];
        let along = [q[0] - hull[i][0], q[1] - hull[i][1]];
        let length = along[0].hypot(along[1]);
        let Some(at) = cut_at(from, along, normal, length, inner, roots) else {
            continue;
        };
        let t = [along[0] / length, along[1] / length];
        let spot = |x: f64| [from[0] + x * t[0], from[1] + x * t[1]];
        let (start, end) = (spot(at - CUT_WIDTH_MM / 2.0), spot(at + CUT_WIDTH_MM / 2.0));
        out.push(Station {
            wall_to_next: true,
            ..rim(start, normal)
        });
        out.push(chamfer(start, normal));
        out.push(Station {
            wall_to_next: true,
            ..chamfer(end, normal)
        });
        out.push(rim(end, normal));
    }
    out
}

/// Where along a straight edge of the solid raft its cut goes: the middle,
/// or the nearest spot to it whose cut, `inner` deep into the slab, misses
/// every pad; `None` when the edge has no such spot. The edge runs `length`
/// from `from` along `along`, the slab outward of it along `normal`.
fn cut_at(
    from: [f64; 2],
    along: [f64; 2],
    normal: [f64; 2],
    length: f64,
    inner: f64,
    roots: &[Root],
) -> Option<f64> {
    let half = CUT_WIDTH_MM / 2.0;
    let (low, high) = (CUT_END_GAP_MM + half, length - CUT_END_GAP_MM - half);
    if low > high {
        return None;
    }
    let t = [along[0] / length, along[1] / length];
    let clear = |at: f64| {
        roots.iter().all(|r| {
            let d = [r.at[0] - from[0], r.at[1] - from[1]];
            let x = d[0] * t[0] + d[1] * t[1];
            // Into the slab: against the normal.
            let y = -(d[0] * normal[0] + d[1] * normal[1]);
            let dx = (at - half - x).max(x - at - half).max(0.0);
            let dy = (-y).max(y - inner).max(0.0);
            dx.hypot(dy) >= r.radius + CUT_CLEARANCE_MM
        })
    };
    let middle = length / 2.0;
    let steps = ((high - low) / CUT_STEP_MM).ceil() as usize;
    (0..=steps)
        .flat_map(|k| {
            let off = k as f64 * CUT_STEP_MM;
            [middle + off, middle - off]
        })
        .find(|&at| at >= low - 1e-9 && at <= high + 1e-9 && clear(at))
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

/// The angles of the arc round corner `i` of `hull`, from the normal of the
/// edge into it to the normal of the edge out of it, counter-clockwise. A
/// lone point gives a whole circle. The steps depend on the hull alone, so
/// rings of one hull at several reaches match point for point.
fn rounded_hull_corner(hull: &[[f64; 2]], i: usize) -> Vec<f64> {
    use std::f64::consts::TAU;
    let n = hull.len();
    if n == 1 {
        let steps = (TAU / CORNER_STEP).ceil() as usize;
        return (0..steps).map(|k| k as f64 / steps as f64 * TAU).collect();
    }
    // The outward normal's angle of the edge from corner j to j + 1.
    let normal = |j: usize| {
        let (p, q) = (hull[j], hull[(j + 1) % n]);
        (q[1] - p[1]).atan2(q[0] - p[0]) - std::f64::consts::FRAC_PI_2
    };
    let from = normal((i + n - 1) % n);
    let mut span = normal(i) - from;
    while span <= 0.0 {
        span += TAU;
    }
    if n == 2 && span > TAU - 1e-9 {
        span = std::f64::consts::PI;
    }
    let steps = ((span / CORNER_STEP).ceil() as usize).max(1);
    (0..=steps)
        .map(|k| from + span * k as f64 / steps as f64)
        .collect()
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
    for (p, &q) in all.iter().enumerate().take(m) {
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
