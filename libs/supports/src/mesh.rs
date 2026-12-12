/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What a set of supports looks like, as closed solids the slicer takes as
//! they are.
//!
//! - The tip turns from a ball of its diameter, centred on the contact (sunk
//!   by the penetration), through its neck and its cone to the shaft at the
//!   tip's base.
//! - Tip, shaft and foot tip are one tube along the support's path (#935):
//!   each bend is rounded like a bent pipe, inside the rods it replaces; a
//!   bend too tight for its spans keeps a ball, so it has no notch.
//! - On the plate, the support stands on its base disk and the cone that
//!   joins the disk to the shaft; on a raft, on a 45° cone alone (the pad or
//!   the slab is its base). On the model, it ends in its foot tip, a
//!   tip upside down. Hung, its last span ends on the axis of the support it
//!   hangs from, inside it.
//! - A brace is a rod between 2 points on 2 paths, its ends inside both.

use rayon::prelude::*;
use sc_mesh_core::IndexedMesh;

use crate::model::{End, Support, SupportSet};
use crate::raft;
use crate::shapes::{Builder, Cap, Ring};
use crate::vec3::{P3, add, cross, distance, dot, frame, scale, sub, unit};

const UP: P3 = [0.0, 0.0, 1.0];

impl SupportSet {
    /// The supports, their braces and their raft, as one mesh.
    pub fn mesh(&self) -> IndexedMesh {
        let mut all = self.supports_mesh();
        all.append(raft::raft(&self.raft, &raft::roots([self])));
        IndexedMesh::new(None, all.vertices, all.faces)
    }

    /// The supports and their braces, without the raft (for the one raft
    /// for all, drawn from every set of a plate).
    pub fn supports_mesh(&self) -> Builder {
        let by_id: std::collections::HashMap<u32, &Support> =
            self.supports.iter().map(|s| (s.id, s)).collect();
        let pieces: Vec<Builder> = self
            .supports
            .par_iter()
            .map(|s| support(s, self.raft.top_mm()))
            .chain(self.braces.par_iter().map(|b| {
                let mut out = Builder::default();
                if let Some(a) = by_id.get(&b.a)
                    && let Some(q) = b
                        .b_point
                        .or_else(|| by_id.get(&b.b).map(|s| s.point_at(b.b_at)))
                {
                    out.rod(a.point_at(b.a_at), q, b.diameter_mm / 2.0);
                }
                out
            }))
            .collect();
        let total_v: usize = pieces.iter().map(|p| p.vertices.len()).sum();
        let total_f: usize = pieces.iter().map(|p| p.faces.len()).sum();
        let mut all = Builder {
            vertices: Vec::with_capacity(total_v),
            faces: Vec::with_capacity(total_f),
        };
        for piece in pieces {
            all.append(piece);
        }
        all
    }
}

/// One support's solids; the raft's top is at `top`.
pub fn support(s: &Support, top: f64) -> Builder {
    let mut out = Builder::default();
    let p = &s.profile;
    let shaft = p.shaft_mm / 2.0;
    // The support's spine, from its tip's ball down to its lower end: one
    // tube along it, its radius changing along each span from one knot to
    // the next.
    let mut spine: Vec<Knot> = Vec::with_capacity(s.path.len() + 4);
    let mut start = Cap::Flat;
    if let Some(contact) = s.contact {
        let tip_base = s.path[0];
        let axis = unit(sub(tip_base, contact.at))
            .or_else(|| unit(contact.normal))
            .unwrap_or(UP);
        let length = distance(contact.at, tip_base);
        let radius = p.tip.diameter_mm / 2.0;
        // The ball's centre, sunk into the model.
        let origin = sub(contact.at, scale(axis, p.penetration_mm));
        let end = length + p.penetration_mm;
        spine.push(Knot::new(origin, radius));
        let neck_end = p.penetration_mm + p.neck_mm;
        let mut reached = 0.0;
        if p.neck_mm > 0.0 && neck_end < end {
            spine.push(Knot::new(add(origin, scale(axis, neck_end)), radius));
            reached = neck_end;
        }
        if end > reached {
            spine.push(Knot::new(add(origin, scale(axis, end)), shaft));
        }
        start = Cap::Round;
    } else {
        spine.push(Knot::new(s.path[0], shaft));
    }
    let mut path = s.path.clone();
    let mut finish = Cap::Flat;
    let mut foot = None;
    // On the model, the shaft stops where the foot tip starts.
    if let End::Model { .. } = s.end
        && path.len() >= 2
    {
        let tip = p.foot_tip();
        let at = *path.last().expect("not empty");
        let above = path[path.len() - 2];
        let up = unit(sub(above, at)).unwrap_or(UP);
        let length = tip.length_mm.min(distance(above, at));
        let last = path.len() - 1;
        path[last] = add(at, scale(up, length));
        foot = Some(Knot::new(
            sub(at, scale(up, p.penetration_mm)),
            tip.diameter_mm / 2.0,
        ));
        finish = Cap::Round;
    }
    for &q in &path[1..] {
        spine.push(Knot::new(q, shaft));
    }
    spine.extend(foot);
    spine.dedup_by(|b, a| distance(a.at, b.at) < 1e-6);
    bent_tube(&mut out, &spine, start, finish);
    if s.end == End::Plate && top > 0.0 {
        // On a raft, the pad or the slab is the base: a cone at 45° joins
        // it to the shaft.
        let at = *path.last().expect("not empty");
        out.lathe(
            [at[0], at[1], top],
            UP,
            &[
                (0.0, shaft + raft::RAFT_CONE_MM),
                (raft::RAFT_CONE_MM, shaft),
            ],
            Cap::Flat,
            Cap::Flat,
        );
    } else if s.end == End::Plate {
        let at = *path.last().expect("not empty");
        let floor = [at[0], at[1], top];
        out.lathe(
            floor,
            UP,
            &[
                (0.0, p.base_mm / 2.0),
                (p.base_thickness_mm, p.base_mm / 2.0),
            ],
            Cap::Flat,
            Cap::Flat,
        );
        if p.join_cone_mm > 0.0 {
            out.lathe(
                add(floor, scale(UP, p.base_thickness_mm)),
                UP,
                &[(0.0, shaft + p.join_cone_mm), (p.join_cone_mm, shaft)],
                Cap::Flat,
                Cap::Flat,
            );
        }
    }
    out
}

/// A point of a support's spine and the tube's radius there.
#[derive(Clone, Copy, Debug)]
struct Knot {
    at: P3,
    radius: f64,
}

impl Knot {
    fn new(at: P3, radius: f64) -> Self {
        Self { at, radius }
    }
}

/// Under this turn a bend is one ring, tilted half way.
const STRAIGHT_DEG: f64 = 2.0;
/// Over this turn a bend is never rounded: it keeps a ball.
const SHARPEST_ROUNDED_DEG: f64 = 150.0;
/// The most a rounded bend turns from one ring to the next.
const BEND_STEP_DEG: f64 = 15.0;
/// A rounded bend's radius, in the tube's radius: just over 1, so the bend
/// stays within the rods it replaces (at exactly 1 the inside of the bend
/// pinches to a point) and its rings never cross.
const BEND_RADIUS: f64 = 1.01;

/// One tube along `spine`, each bend rounded like a bent pipe. A bend whose
/// arc does not fit its spans (or that turns back too sharply) is left as
/// two tube ends with a ball round the knot, as rods and balls drew it.
fn bent_tube(out: &mut Builder, spine: &[Knot], start: Cap, end: Cap) {
    if spine.len() < 2 {
        return;
    }
    let dirs: Vec<P3> = spine
        .windows(2)
        .map(|w| unit(sub(w[1].at, w[0].at)).unwrap_or(UP))
        .collect();
    let lens: Vec<f64> = spine
        .windows(2)
        .map(|w| distance(w[0].at, w[1].at))
        .collect();
    // The radius at `t` along span `k`.
    let radius_on = |k: usize, t: f64| {
        let f = if lens[k] > 0.0 {
            (t / lens[k]).clamp(0.0, 1.0)
        } else {
            0.0
        };
        spine[k].radius + (spine[k + 1].radius - spine[k].radius) * f
    };
    let mut rings: Vec<Ring> = Vec::with_capacity(spine.len() * 4);
    let mut cap_start = start;
    let (u0, _) = frame(dirs[0]);
    rings.push(Ring {
        centre: spine[0].at,
        along: dirs[0],
        u: u0,
        radius: spine[0].radius,
    });
    // How much of the span in hand the last bend took from its start.
    let mut taken = 0.0;
    for k in 1..spine.len() - 1 {
        let (d_in, d_out) = (dirs[k - 1], dirs[k]);
        let turn = dot(d_in, d_out).clamp(-1.0, 1.0).acos();
        let knot = spine[k];
        if turn < STRAIGHT_DEG.to_radians() {
            let along = unit(add(d_in, d_out)).unwrap_or(d_out);
            let radius = knot.radius / (turn / 2.0).cos();
            push_ring(&mut rings, knot.at, along, radius);
            taken = 0.0;
            continue;
        }
        let bend = knot.radius * BEND_RADIUS;
        let reach = bend * (turn / 2.0).tan();
        let fits = turn <= SHARPEST_ROUNDED_DEG.to_radians()
            && taken + reach < lens[k - 1]
            && reach < lens[k];
        if !fits {
            // The tube ends here, a ball fills the bend, and a new tube
            // starts.
            push_ring(&mut rings, knot.at, d_in, knot.radius);
            out.tube(&rings, cap_start, Cap::Flat);
            out.ball(knot.at, knot.radius);
            let last = *rings.last().expect("not empty");
            rings.clear();
            rings.push(Ring {
                centre: knot.at,
                along: d_out,
                u: turned(last.u, d_in, d_out),
                radius: knot.radius,
            });
            cap_start = Cap::Flat;
            taken = 0.0;
            continue;
        }
        // The arc's centre, inside the bend, and its axis.
        let inward = unit(sub(d_out, d_in)).unwrap_or(UP);
        let centre = add(knot.at, scale(inward, bend / (turn / 2.0).cos()));
        let axis = unit(cross(d_in, d_out)).unwrap_or(UP);
        let from = sub(sub(knot.at, scale(d_in, reach)), centre);
        let (r_in, r_out) = (radius_on(k - 1, lens[k - 1] - reach), radius_on(k, reach));
        // Bends at 45° are common: a little slack keeps rounding from
        // adding a ring to some of them and not to others.
        let steps = (turn / BEND_STEP_DEG.to_radians() - 1e-6).ceil().max(1.0) as usize;
        for i in 0..=steps {
            let f = i as f64 / steps as f64;
            let phi = turn * f;
            let at = add(centre, rotate(from, axis, phi));
            let along = rotate(d_in, axis, phi);
            push_ring(&mut rings, at, along, r_in + (r_out - r_in) * f);
        }
        taken = reach;
    }
    let last = *spine.last().expect("at least 2");
    push_ring(&mut rings, last.at, dirs[dirs.len() - 1], last.radius);
    out.tube(&rings, cap_start, end);
}

/// Adds a ring after the last one, its `u` carried over without a twist.
fn push_ring(rings: &mut Vec<Ring>, centre: P3, along: P3, radius: f64) {
    let last = *rings.last().expect("a tube starts with a ring");
    rings.push(Ring {
        centre,
        along,
        u: turned(last.u, last.along, along),
        radius,
    });
}

/// `u` (at right angles to `from`) turned the shortest way that takes `from`
/// onto `to`, so it stays at right angles to `to`.
fn turned(u: P3, from: P3, to: P3) -> P3 {
    let c = dot(from, to).clamp(-1.0, 1.0);
    let moved = match unit(cross(from, to)) {
        Some(axis) if c < 1.0 - 1e-12 => rotate(u, axis, c.acos()),
        _ => u,
    };
    // Rounding: put it back at right angles to `to`.
    unit(sub(moved, scale(to, dot(moved, to)))).unwrap_or_else(|| frame(to).0)
}

/// `p` turned by `angle` round the unit `axis` (Rodrigues).
fn rotate(p: P3, axis: P3, angle: f64) -> P3 {
    let (s, c) = angle.sin_cos();
    add(
        add(scale(p, c), scale(cross(axis, p), s)),
        scale(axis, dot(axis, p) * (1.0 - c)),
    )
}
