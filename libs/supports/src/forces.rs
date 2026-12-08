/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Braces and shafts by the forces they carry.
//!
//! 1. The preset's pattern first: between each support standing on the
//!    plate and its nearest neighbours, braces zigzag at 45° from the
//!    pattern's start up the height both shafts share.
//! 2. The frame of supports and braces is solved for the peel of the
//!    model's largest layers: each pulls the model (a rigid body, holding
//!    the tips printed by then) up by the film's pull over that layer's
//!    area, and a little sideways, every way.
//! 3. A brace of the pattern that carries almost nothing (under
//!    [`IDLE_SHARE`] of what the busiest brace carries) is resin thrown
//!    away: it goes, unless going leaves a support working past its
//!    strength.
//! 4. A support working past its strength is widened, a step at a time:
//!    its shaft up to [`MOST_WIDENED`] times, its tip (the mark it leaves)
//!    up to [`MOST_TIP_WIDENED`].
//!
//! Tips are left out of the shafts' columns when buckling is checked: a tip
//! is a short cone the model holds, not part of the shaft's column (a run
//! as stiff as its narrowest section would be the tip's, and every long
//! branch would buckle under nothing).

use bread_structure::{Frame, Load, Loads, Material, Target, buckling_runs, member_check, solve};

use std::collections::HashMap;

use crate::model::{Brace, End, SupportSet};
use crate::vec3::{P3, distance};

/// The film's pull on a peeling layer (N/mm²): 15 kPa, an FEP film.
pub const PEEL_N_PER_MM2: f64 = 0.015;
/// The share of the peel that pulls sideways.
pub const SIDEWAYS: f64 = 0.05;
/// What a support's resin bears (MPa) before it breaks.
pub const STRENGTH_MPA: f64 = 16.0;
/// The stress concentration where a tip meets the model.
const TIP_KT: f64 = 2.0;
/// A brace carrying less than this share of the busiest brace's force goes.
pub const IDLE_SHARE: f64 = 0.05;
/// Under this force (N) a brace's share of the busiest says nothing.
pub const MEANINGFUL_N: f64 = 0.01;
/// A support is widened at most this many times.
pub const MOST_WIDENED: f64 = 1.6;
/// A widened tip stays at most this share of its shaft.
pub const TIP_OF_SHAFT: f64 = 0.9;
/// A tip is widened at most this many times: about a size up (0.24 to
/// 0.30). Its mark on the model is the preset's choice; the frame is not
/// calibrated against prints yet (#246), and errs on the safe side.
pub const MOST_TIP_WIDENED: f64 = 1.25;
/// How many of the largest layers are checked.
pub const LAYERS: usize = 3;

/// The pattern of braces a preset asks for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bracing {
    pub diameter_mm: f64,
    /// Above the plate, where braces start.
    pub start_mm: f64,
    /// How many neighbours each support is braced to.
    pub neighbours: usize,
    /// How far a neighbour may be.
    pub reach_mm: f64,
}

/// A horizontal section of the model: its height, area and middle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    pub z: f64,
    pub area_mm2: f64,
    pub middle: [f64; 2],
}

/// The model's sections every `step` mm, from the oriented faces of a
/// closed mesh: each face crossing a height adds its piece of the
/// section's outline, and the outline's area follows (Green's theorem).
pub fn sections(positions: &[[f32; 3]], triangles: &[[u32; 3]], step: f64) -> Vec<Section> {
    let (lo, hi) = positions.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
        (lo.min(f64::from(p[2])), hi.max(f64::from(p[2])))
    });
    if hi <= lo || step <= 0.0 || hi.is_nan() || lo.is_nan() {
        return Vec::new();
    }
    let count = ((hi - lo) / step).floor() as usize + 1;
    let mut area = vec![0.0f64; count];
    let mut mx = vec![0.0f64; count];
    let mut my = vec![0.0f64; count];
    for t in triangles {
        let c = t.map(|i| positions[i as usize].map(f64::from));
        let zmin = c.iter().map(|p| p[2]).fold(f64::MAX, f64::min);
        let zmax = c.iter().map(|p| p[2]).fold(f64::MIN, f64::max);
        let first = ((zmin - lo) / step).ceil().max(0.0) as usize;
        let last = (((zmax - lo) / step).floor() as usize).min(count - 1);
        for k in first..=last.min(count - 1) {
            if first > last {
                break;
            }
            let z = lo + k as f64 * step;
            if let Some((a, b)) = crossing(c, z) {
                // a → b runs with the solid on its left, seen from above.
                let cross = a[0] * b[1] - b[0] * a[1];
                area[k] += cross / 2.0;
                mx[k] += (a[0] + b[0]) * cross / 6.0;
                my[k] += (a[1] + b[1]) * cross / 6.0;
            }
        }
    }
    (0..count)
        .filter(|&k| area[k] > 0.0)
        .map(|k| Section {
            z: lo + k as f64 * step,
            area_mm2: area[k],
            middle: [mx[k] / area[k], my[k] / area[k]],
        })
        .collect()
}

/// Where the face `c` crosses height `z`, as a segment running with the
/// solid on its left (seen from above), for a face wound outward.
fn crossing(c: [[f64; 3]; 3], z: f64) -> Option<([f64; 2], [f64; 2])> {
    let mut pts = Vec::with_capacity(2);
    for i in 0..3 {
        let (p, q) = (c[i], c[(i + 1) % 3]);
        let (dp, dq) = (p[2] - z, q[2] - z);
        if (dp < 0.0) != (dq < 0.0) {
            let t = dp / (dp - dq);
            pts.push([p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t]);
        }
    }
    if pts.len() != 2 {
        return None;
    }
    // The face's normal, flattened, points out of the solid: the segment
    // runs a quarter turn to its left of that.
    let u = [c[1][0] - c[0][0], c[1][1] - c[0][1], c[1][2] - c[0][2]];
    let v = [c[2][0] - c[0][0], c[2][1] - c[0][1], c[2][2] - c[0][2]];
    let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2]];
    let d = [pts[1][0] - pts[0][0], pts[1][1] - pts[0][1]];
    // Solid on the left means the outward normal is on the right of d,
    // `(d.y, -d.x)`.
    if n[0] * d[1] - n[1] * d[0] > 0.0 {
        Some((pts[0], pts[1]))
    } else {
        Some((pts[1], pts[0]))
    }
}

/// A support standing on the plate, as the pattern braces it: its id, its
/// foot, the height its vertical shaft rises to, and its path's length.
type Standing = (u32, P3, f64, f64);

fn standing_of(set: &SupportSet) -> Vec<Standing> {
    set.supports
        .iter()
        .filter(|s| s.end == End::Plate && s.path.len() >= 2)
        .map(|s| {
            let foot = *s.path.last().expect("a path");
            let top = s.path[s.path.len() - 2][2];
            (s.id, foot, top, s.path_length())
        })
        .collect()
}

/// Adds the pattern's braces to `set`, the ones `clear` takes (clear of the
/// model).
pub fn pattern(set: &mut SupportSet, bracing: &Bracing, clear: &dyn Fn(P3, P3, f64) -> bool) {
    let standing = standing_of(set);
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (i, a) in standing.iter().enumerate() {
        let mut near: Vec<(f64, usize)> = standing
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(j, b)| (flat(a.1, b.1), j))
            .filter(|(d, _)| *d <= bracing.reach_mm)
            .collect();
        near.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
        for (_, j) in near.into_iter().take(bracing.neighbours) {
            let pair = (i.min(j), i.max(j));
            if !pairs.contains(&pair) {
                pairs.push(pair);
            }
        }
    }
    for (i, j) in pairs {
        lay(set, standing[i], standing[j], bracing, clear);
    }
}

/// Lays the zigzag between `a` and `b`: from the pattern's floor up, each
/// brace climbing at 45° from one shaft to the other, as high as the lower
/// shaft rises.
fn lay(
    set: &mut SupportSet,
    a: Standing,
    b: Standing,
    bracing: &Bracing,
    clear: &dyn Fn(P3, P3, f64) -> bool,
) -> usize {
    let floor = set.raft.top_mm() + bracing.start_mm;
    let d = flat(a.1, b.1);
    let ceiling = a.2.min(b.2);
    let mut z = floor;
    let mut from_a = true;
    let mut laid = 0;
    while z + d <= ceiling && d > 0.0 {
        // Along each path from its top: its vertical shaft runs from its
        // last bend down to its foot.
        let at = |s: &Standing, z: f64| s.3 - (z - s.1[2]);
        let (lo, hi) = if from_a { (a, b) } else { (b, a) };
        let brace = Brace {
            id: 0,
            a: lo.0,
            a_at: at(&lo, z),
            b: hi.0,
            b_at: at(&hi, z + d),
            diameter_mm: bracing.diameter_mm,
            b_point: None,
        };
        let ends = ([lo.1[0], lo.1[1], z], [hi.1[0], hi.1[1], z + d]);
        if clear(ends.0, ends.1, bracing.diameter_mm / 2.0) {
            set.add_brace(brace);
            laid += 1;
        }
        z += d;
        from_a = !from_a;
    }
    laid
}

/// Braces the members of a group into one structure (#475): the pattern
/// pairs each support with its nearest, which are its own model's, so the
/// members are tied here, each to the nearest other member by the nearest
/// pair of their supports that takes braces, members joined as a minimum
/// spanning tree. `member` tells a support's member.
pub fn tie_members(
    set: &mut SupportSet,
    bracing: &Bracing,
    member: &dyn Fn(u32) -> usize,
    clear: &dyn Fn(P3, P3, f64) -> bool,
) {
    let standing = standing_of(set);
    let floor = set.raft.top_mm() + bracing.start_mm;
    let mut members: Vec<usize> = standing.iter().map(|s| member(s.0)).collect();
    members.sort_unstable();
    members.dedup();
    if members.len() < 2 {
        return;
    }
    // The pairs that could take a brace, nearest first: within reach, and
    // both shafts rising past the floor by their distance.
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (i, a) in standing.iter().enumerate() {
        for (j, b) in standing.iter().enumerate().skip(i + 1) {
            if member(a.0) == member(b.0) {
                continue;
            }
            let d = flat(a.1, b.1);
            if d > 0.0 && d <= bracing.reach_mm && floor + d <= a.2.min(b.2) {
                pairs.push((d, i, j));
            }
        }
    }
    pairs.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
    // Kruskal over the members.
    let mut root: Vec<usize> = (0..=*members.last().expect("members")).collect();
    fn find(root: &mut [usize], mut k: usize) -> usize {
        while root[k] != k {
            root[k] = root[root[k]];
            k = root[k];
        }
        k
    }
    for (_, i, j) in pairs {
        let (ra, rb) = (
            find(&mut root, member(standing[i].0)),
            find(&mut root, member(standing[j].0)),
        );
        if ra == rb {
            continue;
        }
        let (a, b) = (standing[i].0, standing[j].0);
        let braced = set
            .braces
            .iter()
            .any(|x| (x.a, x.b) == (a, b) || (x.a, x.b) == (b, a));
        if braced || lay(set, standing[i], standing[j], bracing, clear) > 0 {
            root[ra] = rb;
        }
    }
}

fn flat(a: P3, b: P3) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// What each part of the frame is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Owner {
    /// A support's shaft, or its tip (`true`).
    Support(u32, bool),
    Brace(usize),
}

/// The frame of `set`: every support's path with a node wherever something
/// joins it, its tip from the contact (held by the model, a rigid body, once
/// printed at `layer`), and the braces. Without `tips`, the same frame
/// without the tips' beams: a column's runs, which end at the socket (a
/// tip is a short cone, held by the model, not part of the shaft's column).
fn frame_of(set: &SupportSet, layer: f64, tips: bool) -> (Frame, Vec<Owner>, usize) {
    let mut frame = Frame::new();
    let mut owners = Vec::new();
    let body = frame.body([0.0, 0.0, layer], false);
    // Where each support is joined, along its path.
    let mut joins: HashMap<u32, Vec<f64>> = HashMap::new();
    for s in &set.supports {
        if let End::Hung { from } = s.end
            && let Some(host) = set.get(from)
        {
            let (at, _) = host.nearest_along(*s.path.last().expect("a path"));
            joins.entry(from).or_default().push(at);
        }
    }
    for b in &set.braces {
        joins.entry(b.a).or_default().push(b.a_at);
        joins.entry(b.b).or_default().push(b.b_at);
    }
    for s in &set.supports {
        let d = s.profile.shaft_mm;
        let mut along: Vec<f64> = Vec::new();
        let mut walked = 0.0;
        along.push(0.0);
        for w in s.path.windows(2) {
            walked += distance(w[0], w[1]);
            along.push(walked);
        }
        along.extend(joins.get(&s.id).into_iter().flatten().copied());
        along.sort_by(f64::total_cmp);
        along.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        let nodes: Vec<usize> = along.iter().map(|&t| frame.node(s.point_at(t))).collect();
        for w in nodes.windows(2) {
            if frame.member(w[0], w[1], d, d, 1.0).is_some() {
                owners.push(Owner::Support(s.id, false));
            }
        }
        if let Some(c) = s.contact {
            let tip = frame.node(c.at);
            if c.at[2] <= layer {
                frame.attach(tip, body);
            }
            if tips
                && frame
                    .member(tip, nodes[0], s.profile.tip.diameter_mm, d, TIP_KT)
                    .is_some()
            {
                owners.push(Owner::Support(s.id, true));
            }
        }
        let last = *nodes.last().expect("a node");
        match s.end {
            End::Plate => frame.fix(last),
            End::Model { .. } => frame.attach(last, body),
            End::Hung { .. } => {}
        }
    }
    for (i, b) in set.braces.iter().enumerate() {
        let (Some(a), Some(c)) = (set.get(b.a), set.get(b.b)) else {
            continue;
        };
        let (na, nb) = (
            frame.node(a.point_at(b.a_at)),
            frame.node(c.point_at(b.b_at)),
        );
        if frame
            .member(na, nb, b.diameter_mm, b.diameter_mm, 1.0)
            .is_some()
        {
            owners.push(Owner::Brace(i));
        }
    }
    (frame, owners, body)
}

/// What the frame of `set` carries over the largest layers of `sections`:
/// per support, the most its shaft and its tip work (stress over strength,
/// or squeeze over what buckles it); per brace, the largest force it
/// carries (N).
#[derive(Debug, Clone, Default)]
pub struct Carried {
    pub shafts: HashMap<u32, f64>,
    pub tips: HashMap<u32, f64>,
    pub braces: Vec<f64>,
}

impl Carried {
    /// How many supports work past their strength, shaft or tip.
    pub fn overworked(&self) -> usize {
        let mut over: Vec<u32> = self
            .shafts
            .iter()
            .chain(&self.tips)
            .filter(|(_, w)| **w > 1.0)
            .map(|(id, _)| *id)
            .collect();
        over.sort_unstable();
        over.dedup();
        over.len()
    }

    /// The most any support works.
    pub fn worst(&self) -> f64 {
        self.shafts
            .values()
            .chain(self.tips.values())
            .copied()
            .fold(0.0, f64::max)
    }
}

pub fn carried(set: &SupportSet, sections: &[Section]) -> Carried {
    let mut largest: Vec<&Section> = sections.iter().collect();
    largest.sort_by(|a, b| b.area_mm2.total_cmp(&a.area_mm2));
    let mut out = Carried {
        braces: vec![0.0; set.braces.len()],
        ..Carried::default()
    };
    let material = Material::GREEN_RESIN;
    for section in largest.into_iter().take(LAYERS) {
        let (frame, owners, body) = frame_of(set, section.z, true);
        let up = PEEL_N_PER_MM2 * section.area_mm2;
        let side = SIDEWAYS * up;
        let at = [section.middle[0], section.middle[1], section.z];
        let cases: Vec<Loads> = [
            [0.0, 0.0],
            [side, 0.0],
            [-side, 0.0],
            [0.0, side],
            [0.0, -side],
        ]
        .iter()
        .map(|s| {
            vec![Load {
                target: Target::Body(body),
                at,
                force: [s[0], s[1], up],
            }]
        })
        .collect();
        let Ok(solved) = solve(&frame, &material, &cases) else {
            continue;
        };
        // The columns: the shafts' runs, the tips left out; each tip its own
        // short column, pinned at both ends.
        let (columns, column_owners, _) = frame_of(set, section.z, false);
        let runs = buckling_runs(&columns, &material);
        let mut critical = vec![0.0; owners.len()];
        let mut k = 0;
        for (m, owner) in owners.iter().enumerate() {
            if let Owner::Support(_, true) = owner {
                let beam = frame.members()[m];
                let (a, b) = (frame.nodes()[beam.a], frame.nodes()[beam.b]);
                let d = beam.d_a.min(beam.d_b);
                let i = std::f64::consts::PI * d.powi(4) / 64.0;
                let l = distance(a, b).max(1e-6);
                critical[m] = std::f64::consts::PI.powi(2) * material.e_mpa * i / (l * l);
            } else {
                debug_assert_eq!(column_owners.get(k), Some(owner));
                critical[m] = runs.get(k).copied().unwrap_or(0.0);
                k += 1;
            }
        }
        for case in &solved.forces {
            for (m, forces) in case.iter().enumerate() {
                let Some(forces) = forces else { continue };
                match owners[m] {
                    Owner::Support(id, tip) => {
                        let check = member_check(&frame, m, forces, critical[m]);
                        let work = (check.stress_mpa / STRENGTH_MPA).max(check.buckling);
                        let held = if tip { &mut out.tips } else { &mut out.shafts }
                            .entry(id)
                            .or_insert(0.0);
                        *held = held.max(work);
                    }
                    Owner::Brace(i) => {
                        let n = forces.axial_n().abs();
                        out.braces[i] = out.braces[i].max(n);
                    }
                }
            }
        }
    }
    out
}

/// The pattern, then pruning what carries nothing and widening what works
/// past its strength (see the module).
pub fn brace(
    set: &mut SupportSet,
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    bracing: &Bracing,
    member: Option<&dyn Fn(u32) -> usize>,
    clear: &dyn Fn(P3, P3, f64) -> bool,
) {
    let sections = sections(positions, triangles, 1.0);
    pattern(set, bracing, clear);
    // A group's members tied into one, before the shares are read, and
    // kept whatever they carry: the members stand as one structure.
    let tied = set.braces.len();
    if let Some(member) = member {
        tie_members(set, bracing, member, clear);
    }
    let ties: Vec<u32> = set.braces[tied..].iter().map(|b| b.id).collect();
    if set.supports.is_empty() {
        return;
    }
    let before = carried(set, &sections);
    let busiest = before.braces.iter().cloned().fold(0.0, f64::max);
    // When even the busiest brace carries next to nothing (a model this
    // light), the shares say nothing: the preset's pattern stays.
    if busiest > MEANINGFUL_N {
        let keep: Vec<bool> = before
            .braces
            .iter()
            .zip(&set.braces)
            .map(|(&n, b)| n >= IDLE_SHARE * busiest || ties.contains(&b.id))
            .collect();
        let mut pruned = set.clone();
        let mut k = 0;
        pruned.braces.retain(|_| {
            k += 1;
            keep[k - 1]
        });
        let after = carried(&pruned, &sections);
        if after.overworked() <= before.overworked() {
            *set = pruned;
        }
    }
    // Widen what works past its strength: a shaft or a tip, by the cube
    // root of its work (what bends it goes as the cube of its width), at
    // most MOST_WIDENED times (a tip MOST_TIP_WIDENED, and never past
    // TIP_OF_SHAFT of its shaft).
    let mut grown: HashMap<(u32, bool), f64> = HashMap::new();
    for _ in 0..3 {
        let now = carried(set, &sections);
        let mut changed = false;
        for (works, tip) in [(&now.shafts, false), (&now.tips, true)] {
            for (&id, &work) in works {
                if work <= 1.0 {
                    continue;
                }
                let f = grown.entry((id, tip)).or_insert(1.0);
                let Some(s) = set.supports.iter_mut().find(|s| s.id == id) else {
                    continue;
                };
                let most = if tip { MOST_TIP_WIDENED } else { MOST_WIDENED };
                let mut grow = work.cbrt().min(most / *f);
                if tip {
                    let most = TIP_OF_SHAFT * s.profile.shaft_mm / s.profile.tip.diameter_mm;
                    grow = grow.min(most);
                }
                if grow <= 1.0 + 1e-9 {
                    continue;
                }
                *f *= grow;
                if tip {
                    s.profile.tip.diameter_mm *= grow;
                } else {
                    s.profile.shaft_mm *= grow;
                }
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}
