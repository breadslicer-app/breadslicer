/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Braces and shafts by the forces they carry.
//!
//! 1. The preset's pattern first: between each support standing on the
//!    plate and its nearest neighbours, braces rise from one shaft to the
//!    other, no flatter than the overhang angle allows (each prints on its
//!    own), from the pattern's start up the height both shafts share; as
//!    few as keep every run of either shaft short of buckling under its
//!    share of the largest layer's peel ([`longest_run_mm`]) and stiff
//!    enough sideways not to sway past a layer under that share's sideways
//!    pull ([`sway_run_mm`]), and clear of the model and of the other
//!    supports. A support's share is by the tips it carries, its own and
//!    those hung from it.
//! 2. The frame of supports and braces is solved for the peel of the
//!    model's largest layers: each pulls the model (a rigid body, holding
//!    the tips printed by then) up by the film's pull over that layer's
//!    area, and a little sideways, every way.
//! 3. A support working past its strength is widened, a step at a time:
//!    its shaft up to [`MOST_WIDENED`] times, its tip (the mark it leaves)
//!    up to [`MOST_TIP_WIDENED`].
//!
//! The braces stay whatever the frame says they carry: it holds the model
//! as one rigid body, so shafts it ties at their tops sway together and a
//! brace between them carries next to nothing. But a support whose tips
//! are not printed yet, or hold an island not yet joined to the rest, has a
//! free top, and only its braces keep it from swaying.
//!
//! Tips are left out of the shafts' columns when buckling is checked: a tip
//! is a short cone the model holds, not part of the shaft's column (a run
//! as stiff as its narrowest section would be the tip's, and every long
//! branch would buckle under nothing).

use bread_structure::{
    Frame, Load, Loads, Material, Reuse, Target, buckling_runs_of, member_check, solve_with,
};

use std::collections::HashMap;

use rayon::prelude::*;

use crate::model::{Brace, End, SupportSet};
use crate::route::{SUPPORT_GAP_MM, segment_distance};
use crate::vec3::{P3, distance};

/// The film's pull on a peeling layer (N/mm²): 15 kPa, an FEP film.
pub const PEEL_N_PER_MM2: f64 = 0.015;
/// The share of the peel that pulls sideways.
pub const SIDEWAYS: f64 = 0.05;
/// What a support's resin bears (MPa) before it breaks.
pub const STRENGTH_MPA: f64 = 16.0;
/// The stress concentration where a tip meets the model.
const TIP_KT: f64 = 2.0;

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
    /// The most a brace may lean from vertical (degrees): the preset's
    /// overhang angle, past which what is printed needs support itself.
    pub lean_deg: f64,
    /// The layer height (mm): how far a shaft may sway (see
    /// [`sway_run_mm`]).
    pub layer_mm: f64,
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
    let (area, mx, my) = triangles
        .par_chunks(16_384)
        .fold(
            || {
                (
                    vec![0.0f64; count],
                    vec![0.0f64; count],
                    vec![0.0f64; count],
                )
            },
            |(mut area, mut mx, mut my), chunk| {
                for t in chunk {
                    let c = t.map(|i| positions[i as usize].map(f64::from));
                    let zmin = c[0][2].min(c[1][2]).min(c[2][2]);
                    let zmax = c[0][2].max(c[1][2]).max(c[2][2]);
                    let first = ((zmin - lo) / step).ceil().max(0.0) as usize;
                    let last = (((zmax - lo) / step).floor() as usize).min(count - 1);
                    if first > last {
                        continue;
                    }
                    for k in first..=last {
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
                (area, mx, my)
            },
        )
        .reduce(
            || {
                (
                    vec![0.0f64; count],
                    vec![0.0f64; count],
                    vec![0.0f64; count],
                )
            },
            |(mut a1, mut x1, mut y1), (a2, x2, y2)| {
                for k in 0..count {
                    a1[k] += a2[k];
                    x1[k] += x2[k];
                    y1[k] += y2[k];
                }
                (a1, x1, y1)
            },
        );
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
    let mut pts = [[0.0f64; 2]; 2];
    let mut len = 0usize;
    for i in 0..3 {
        let (p, q) = (c[i], c[(i + 1) % 3]);
        let (dp, dq) = (p[2] - z, q[2] - z);
        if (dp < 0.0) != (dq < 0.0) {
            if len >= 2 {
                return None;
            }
            let t = dp / (dp - dq);
            pts[len] = [p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t];
            len += 1;
        }
    }
    if len != 2 {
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

/// A support standing on the plate, as the pattern braces it.
#[derive(Debug, Clone, Copy)]
struct Standing {
    id: u32,
    foot: P3,
    /// How high its vertical shaft rises: up to its last bend.
    top: f64,
    /// Its path's length.
    length: f64,
    shaft_mm: f64,
    /// The top of its base and the cone on it, over the plate.
    base_top: f64,
}

impl Standing {
    /// How far along its path, from its top, height `z` of its vertical
    /// shaft lies.
    fn along(&self, z: f64) -> f64 {
        self.length - (z - self.foot[2])
    }
}

fn standing_of(set: &SupportSet) -> Vec<Standing> {
    set.supports
        .iter()
        .filter(|s| s.end == End::Plate && s.path.len() >= 2)
        .map(|s| {
            let foot = *s.path.last().expect("a path");
            Standing {
                id: s.id,
                foot,
                top: s.path[s.path.len() - 2][2],
                length: s.path_length(),
                shaft_mm: s.profile.shaft_mm,
                base_top: foot[2] + s.profile.base_thickness_mm + s.profile.join_cone_mm,
            }
        })
        .collect()
}

/// The supports' paths, by the plate's cells, for the braces to keep clear
/// of.
struct Shafts {
    segments: Vec<(P3, P3, f64, u32)>,
    cells: HashMap<(i64, i64), Vec<usize>>,
    widest: f64,
}

/// The cell the shafts are filed by (mm): about the spacing of pillars, so
/// a brace looks in a few cells.
const SHAFT_CELL_MM: f64 = 4.0;

impl Shafts {
    fn of(set: &SupportSet) -> Self {
        let mut out = Shafts {
            segments: Vec::new(),
            cells: HashMap::new(),
            widest: 0.0,
        };
        for s in &set.supports {
            let r = s.profile.shaft_mm / 2.0;
            out.widest = out.widest.max(r);
            for w in s.path.windows(2) {
                let k = out.segments.len();
                out.segments.push((w[0], w[1], r, s.id));
                for cell in cells_round(w[0], w[1], 0.0) {
                    out.cells.entry(cell).or_default().push(k);
                }
            }
        }
        out
    }

    /// Whether a brace from `a` to `b` of `radius` keeps clear of every
    /// support but `except`'s.
    fn clear(&self, a: P3, b: P3, radius: f64, except: &[u32]) -> bool {
        let mut seen: Vec<usize> = Vec::new();
        for cell in cells_round(a, b, radius + self.widest + SUPPORT_GAP_MM) {
            for &k in self.cells.get(&cell).into_iter().flatten() {
                if seen.contains(&k) {
                    continue;
                }
                seen.push(k);
                let (p, q, r, id) = self.segments[k];
                if !except.contains(&id)
                    && segment_distance(a, b, p, q) < radius + r + SUPPORT_GAP_MM
                {
                    return false;
                }
            }
        }
        true
    }
}

/// The cells a segment from `a` to `b`, grown by `grow`, covers on the
/// plate.
fn cells_round(a: P3, b: P3, grow: f64) -> Vec<(i64, i64)> {
    let lo = |k: usize| ((a[k].min(b[k]) - grow) / SHAFT_CELL_MM).floor() as i64;
    let hi = |k: usize| ((a[k].max(b[k]) + grow) / SHAFT_CELL_MM).floor() as i64;
    let mut out = Vec::new();
    for i in lo(0)..=hi(0) {
        for j in lo(1)..=hi(1) {
            out.push((i, j));
        }
    }
    out
}

/// What laying braces between two shafts takes besides the shafts.
struct Laying<'a> {
    bracing: &'a Bracing,
    /// What each support standing on the plate carries of the largest
    /// layer's peel (N), by its id.
    loads: HashMap<u32, f64>,
    shafts: Shafts,
    clear: &'a dyn Fn(P3, P3, f64) -> bool,
}

impl Laying<'_> {
    /// The longest a run of `s` may be between braces.
    fn run(&self, s: &Standing) -> f64 {
        let load = self.loads.get(&s.id).copied().unwrap_or(0.0);
        longest_run_mm(s.shaft_mm, load).min(sway_run_mm(s.shaft_mm, load, self.bracing.layer_mm))
    }
}

/// What each support standing on the plate carries of `peel_n` (N): a share
/// by the tips it holds, its own and every one hung from it, down any chain
/// of links. A tip carries the peel of the surface round it, and the tips
/// are spread over the surface by their zones, so the count is the share.
fn shares(set: &SupportSet, peel_n: f64) -> HashMap<u32, f64> {
    let mut tips: HashMap<u32, usize> = HashMap::new();
    let mut total = 0usize;
    for s in &set.supports {
        if s.contact.is_none() {
            continue;
        }
        total += 1;
        let mut at = s;
        // A chain of links ends on a support that stands; 64 is far past any.
        for _ in 0..64 {
            match at.end {
                End::Hung { from } => match set.get(from) {
                    Some(host) => at = host,
                    None => break,
                },
                _ => break,
            }
        }
        *tips.entry(at.id).or_default() += 1;
    }
    let total = total.max(1) as f64;
    tips.into_iter()
        .map(|(id, n)| (id, peel_n * n as f64 / total))
        .collect()
}

/// The safety a braced shaft's runs are held to against buckling.
const RUN_SAFETY: f64 = 2.0;

/// The longest a run of a shaft `d` mm wide may be between braces before
/// it buckles (Euler, both ends pinned, green resin) under `load_n` with a
/// safety of [`RUN_SAFETY`]; unbounded with no load.
pub fn longest_run_mm(d: f64, load_n: f64) -> f64 {
    if load_n.is_nan() || load_n <= 0.0 {
        return f64::INFINITY;
    }
    let inertia = std::f64::consts::PI * d.powi(4) / 64.0;
    let e = Material::GREEN_RESIN.e_mpa;
    std::f64::consts::PI * (e * inertia / (RUN_SAFETY * load_n)).sqrt()
}

/// The longest a run of a shaft `d` mm wide may stand free, from its base
/// or its last brace, before the sideways share ([`SIDEWAYS`]) of `load_n`
/// sways its top more than a layer of `layer_mm`: a cantilever,
/// δ = F L³ / 3 E I, so L = (3 E I δ / F)^(1/3). Unbounded with no load.
///
/// Buckling alone lets a thin shaft stand tens of mm: under the tension of
/// the peel it never buckles. What fails is the sway: a free top swinging
/// more than a layer while the film pulls drags the layer being cured
/// sideways against the one under it, and the print steps or tears there.
/// For a Miniatures pillar (1.1 mm) carrying 0.06 N of peel, 0.003 N
/// sideways, that is about 16 mm at 0.05 mm layers: a pillar 40 mm tall is
/// tied three times.
pub fn sway_run_mm(d: f64, load_n: f64, layer_mm: f64) -> f64 {
    let side = SIDEWAYS * load_n;
    if side.is_nan() || side <= 0.0 || layer_mm.is_nan() || layer_mm <= 0.0 {
        return f64::INFINITY;
    }
    let inertia = std::f64::consts::PI * d.powi(4) / 64.0;
    let e = Material::GREEN_RESIN.e_mpa;
    (3.0 * e * inertia * layer_mm / side).cbrt()
}

/// Adds the pattern's braces to `set`: between each support standing on
/// the plate and its nearest neighbours, laid up each pair so the shafts'
/// runs stay short of buckling under their share of `peel_n`, the largest
/// layer's peel (N). `clear` takes what is clear of the model.
pub fn pattern(
    set: &mut SupportSet,
    bracing: &Bracing,
    peel_n: f64,
    clear: &dyn Fn(P3, P3, f64) -> bool,
) {
    let standing = standing_of(set);
    // The feet in cells as wide as the reach: a foot's neighbours stand in
    // its cell and the 8 round it.
    let cell = bracing.reach_mm.max(1e-6);
    let cell_of = |p: P3| ((p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64);
    let mut cells: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (j, b) in standing.iter().enumerate() {
        cells.entry(cell_of(b.foot)).or_default().push(j);
    }
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    let mut paired: std::collections::HashSet<(usize, usize)> = std::collections::HashSet::new();
    for (i, a) in standing.iter().enumerate() {
        let (cx, cy) = cell_of(a.foot);
        let mut near: Vec<(f64, usize)> = Vec::new();
        for dx in -1..=1 {
            for dy in -1..=1 {
                for &j in cells.get(&(cx + dx, cy + dy)).into_iter().flatten() {
                    if j == i {
                        continue;
                    }
                    let d = flat(a.foot, standing[j].foot);
                    if d <= bracing.reach_mm {
                        near.push((d, j));
                    }
                }
            }
        }
        near.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
        for (_, j) in near.into_iter().take(bracing.neighbours) {
            let pair = (i.min(j), i.max(j));
            if paired.insert(pair) {
                pairs.push(pair);
            }
        }
    }
    let laying = Laying {
        bracing,
        loads: shares(set, peel_n),
        shafts: Shafts::of(set),
        clear,
    };
    for (i, j) in pairs {
        lay(set, standing[i], standing[j], &laying);
    }
}

/// Lays braces between `a` and `b`, from the pattern's floor up to where the
/// shafts stop running side by side, as few as keep every run of both
/// shafts (from the base to the first brace, between braces, and from the
/// last up) within what [`Laying::run`] allows.
///
/// A zigzag (each brace starting where the one before ended, on the other
/// shaft) braces a shaft every second brace: each brace rises half a run,
/// as steep as the runs allow, for the fewest braces. When half a run is
/// flatter than a brace may lie (it would not print on its own), the
/// braces go in crossed pairs instead, which brace both shafts at both
/// ends of each pair: each pair rises a whole run, or the least a brace
/// may rise if a run is shorter than that. Without a load to size the runs
/// by, the pair is still tied: the shared height is one run.
fn lay(set: &mut SupportSet, a: Standing, b: Standing, laying: &Laying<'_>) -> usize {
    let bracing = laying.bracing;
    let d = flat(a.foot, b.foot);
    if d <= 0.0 {
        return 0;
    }
    // Never lower than the taller base and its cone.
    let floor = (set.raft.top_mm() + bracing.start_mm).max(a.base_top.max(b.base_top));
    let ceiling = a.top.min(b.top);
    // The least a brace rises over its span: no flatter than the overhang
    // angle from vertical, never flat.
    let lean = bracing.lean_deg.clamp(1.0, 89.0).to_radians().tan();
    let least = d / lean;
    let shared = ceiling - floor;
    if shared < least {
        return 0;
    }
    let run = laying.run(&a).min(laying.run(&b)).min(shared);
    let (rise, crossed) = if run / 2.0 >= least {
        (run / 2.0, false)
    } else {
        (run.max(least), true)
    };
    let r = bracing.diameter_mm / 2.0;
    let mut except: Vec<u32> = Vec::new();
    carried_tree(set, a.id, &mut except);
    carried_tree(set, b.id, &mut except);
    let mut from_a = true;
    let mut z = floor;
    let mut laid = 0;
    loop {
        // The last brace as high as the shafts let it be.
        z = z.min(ceiling - rise);
        // How far this step rises: a brace that runs into something is
        // tried again flatter, half its rise (a shorter
        // brace, the runs shorter still), down to the least a brace may
        // rise. The next step starts where the lowest of them ended.
        let mut stepped = rise;
        let ways: &[bool] = if crossed { &[true, false] } else { &[from_a] };
        for &up_from_a in ways {
            let (lo, hi) = if up_from_a { (a, b) } else { (b, a) };
            let mut h = rise;
            loop {
                let ends = ([lo.foot[0], lo.foot[1], z], [hi.foot[0], hi.foot[1], z + h]);
                if laying.shafts.clear(ends.0, ends.1, r, &except)
                    && (laying.clear)(ends.0, ends.1, r)
                {
                    set.add_brace(Brace {
                        id: 0,
                        a: lo.id,
                        a_at: lo.along(z),
                        b: hi.id,
                        b_at: hi.along(z + h),
                        diameter_mm: bracing.diameter_mm,
                        b_point: None,
                    });
                    laid += 1;
                    stepped = stepped.min(h);
                    break;
                }
                if h / 2.0 < least {
                    break;
                }
                h /= 2.0;
            }
        }
        if z + rise >= ceiling - 1e-9 {
            break;
        }
        z += stepped;
        from_a = !from_a;
    }
    laid
}

/// Braces the members of a group into one structure (#475): the pattern
/// pairs each support with its nearest, which are its own model's, so the
/// members are tied here, each to the nearest other member by the nearest
/// pair of their supports that takes braces, members joined as a minimum
/// spanning tree. `member` tells a support's member.
///
/// The pattern's reach does not bound a tie: the members have to be joined,
/// and a pillar of one model may stand farther from the other's than a
/// neighbour would, since tips hang from few pillars. The nearest pair is
/// the shortest tie there is, and it is bounded all the same: a brace has
/// to rise its span over the tangent of the overhang angle within the
/// height both shafts share, or it would not print.
pub fn tie_members(
    set: &mut SupportSet,
    bracing: &Bracing,
    peel_n: f64,
    member: &dyn Fn(u32) -> usize,
    clear: &dyn Fn(P3, P3, f64) -> bool,
) {
    let standing = standing_of(set);
    let floor = set.raft.top_mm() + bracing.start_mm;
    let mut members: Vec<usize> = standing.iter().map(|s| member(s.id)).collect();
    members.sort_unstable();
    members.dedup();
    if members.len() < 2 {
        return;
    }
    let lean = bracing.lean_deg.clamp(1.0, 89.0).to_radians().tan();
    // The pairs that could take a brace, nearest first: both shafts rising
    // past the floor by a brace's rise.
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (i, a) in standing.iter().enumerate() {
        for (j, b) in standing.iter().enumerate().skip(i + 1) {
            if member(a.id) == member(b.id) {
                continue;
            }
            let d = flat(a.foot, b.foot);
            let low = floor.max(a.base_top.max(b.base_top));
            if d > 0.0 && low + d / lean <= a.top.min(b.top) {
                pairs.push((d, i, j));
            }
        }
    }
    pairs.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
    let laying = Laying {
        bracing,
        loads: shares(set, peel_n),
        shafts: Shafts::of(set),
        clear,
    };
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
            find(&mut root, member(standing[i].id)),
            find(&mut root, member(standing[j].id)),
        );
        if ra == rb {
            continue;
        }
        let (a, b) = (standing[i].id, standing[j].id);
        let braced = set
            .braces
            .iter()
            .any(|x| (x.a, x.b) == (a, b) || (x.a, x.b) == (b, a));
        if braced || lay(set, standing[i], standing[j], &laying) > 0 {
            root[ra] = rb;
        }
    }
}

fn flat(a: P3, b: P3) -> f64 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Appends `root` and every support transitively hung from it into `out`.
fn carried_tree(set: &SupportSet, root: u32, out: &mut Vec<u32>) {
    let start = out.len();
    if !out.contains(&root) {
        out.push(root);
    }
    let mut i = start;
    while i < out.len() {
        let parent = out[i];
        i += 1;
        for s in &set.supports {
            if matches!(s.end, End::Hung { from } if from == parent) && !out.contains(&s.id) {
                out.push(s.id);
            }
        }
    }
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
/// printed at `layer`), and the braces.
fn frame_of(set: &SupportSet, layer: f64) -> (Frame, Vec<Owner>, usize) {
    let mut frame = Frame::new();
    let mut owners = Vec::new();
    let body = frame.body([0.0, 0.0, layer], false);
    let by_id: HashMap<u32, &crate::model::Support> =
        set.supports.iter().map(|s| (s.id, s)).collect();
    // Where each support is joined, along its path.
    let mut joins: HashMap<u32, Vec<f64>> = HashMap::new();
    for s in &set.supports {
        if let End::Hung { from } = s.end
            && let Some(host) = by_id.get(&from)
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
            if frame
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
        let (Some(a), Some(c)) = (by_id.get(&b.a), by_id.get(&b.b)) else {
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
    carried_with(set, sections, &mut vec![Reuse::default(); LAYERS])
}

/// [`carried`], each of the largest layers' frame solved with the ordering
/// kept in its place in `reuse`: widening the supports changes their sizes,
/// not the shape of the frame.
fn carried_with(set: &SupportSet, sections: &[Section], reuse: &mut [Reuse]) -> Carried {
    let mut largest: Vec<&Section> = sections.iter().collect();
    largest.sort_by(|a, b| b.area_mm2.total_cmp(&a.area_mm2));
    let top_sections: Vec<&Section> = largest.into_iter().take(LAYERS).collect();
    let material = Material::GREEN_RESIN;
    let per_layer: Vec<Carried> = top_sections
        .par_iter()
        .zip(reuse.par_iter_mut())
        .map(|(section, reuse)| {
            let mut local = Carried {
                braces: vec![0.0; set.braces.len()],
                ..Carried::default()
            };
            let (frame, owners, body) = frame_of(set, section.z);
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
            let Ok(solved) = solve_with(&frame, &material, &cases, reuse) else {
                return local;
            };
            // A column's runs end at its tip's base: a tip is a short cone,
            // held by the model, not part of the shaft's column.
            let shafts: Vec<bool> = owners
                .iter()
                .map(|owner| !matches!(owner, Owner::Support(_, true)))
                .collect();
            let runs = buckling_runs_of(&frame, &material, &shafts);
            let mut critical = vec![0.0; owners.len()];
            for (m, owner) in owners.iter().enumerate() {
                if let Owner::Support(_, true) = owner {
                    let beam = frame.members()[m];
                    let (a, b) = (frame.nodes()[beam.a], frame.nodes()[beam.b]);
                    let d = beam.d_a.min(beam.d_b);
                    let i = std::f64::consts::PI * d.powi(4) / 64.0;
                    let l = distance(a, b).max(1e-6);
                    critical[m] = std::f64::consts::PI.powi(2) * material.e_mpa * i / (l * l);
                } else {
                    critical[m] = runs[m];
                }
            }
            for case in &solved.forces {
                for (m, forces) in case.iter().enumerate() {
                    let Some(forces) = forces else { continue };
                    match owners[m] {
                        Owner::Support(id, tip) => {
                            let check = member_check(&frame, m, forces, critical[m]);
                            let work = (check.stress_mpa / STRENGTH_MPA).max(check.buckling);
                            let held = if tip {
                                &mut local.tips
                            } else {
                                &mut local.shafts
                            }
                            .entry(id)
                            .or_insert(0.0);
                            *held = held.max(work);
                        }
                        Owner::Brace(i) => {
                            let n = forces.axial_n().abs();
                            local.braces[i] = local.braces[i].max(n);
                        }
                    }
                }
            }
            local
        })
        .collect();
    let mut out = Carried {
        braces: vec![0.0; set.braces.len()],
        ..Carried::default()
    };
    for local in per_layer {
        for (id, w) in local.shafts {
            let e = out.shafts.entry(id).or_insert(0.0);
            *e = e.max(w);
        }
        for (id, w) in local.tips {
            let e = out.tips.entry(id).or_insert(0.0);
            *e = e.max(w);
        }
        for (o, l) in out.braces.iter_mut().zip(local.braces) {
            *o = o.max(l);
        }
    }
    out
}

/// The pattern, then widening what works past its strength (see the
/// module).
pub fn brace(
    set: &mut SupportSet,
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    bracing: &Bracing,
    member: Option<&dyn Fn(u32) -> usize>,
    clear: &dyn Fn(P3, P3, f64) -> bool,
) {
    let sections = sections(positions, triangles, 1.0);
    let largest = sections.iter().map(|s| s.area_mm2).fold(0.0, f64::max);
    let peel_n = PEEL_N_PER_MM2 * largest;
    pattern(set, bracing, peel_n, clear);
    // A group's members tied into one: the members stand as one structure.
    if let Some(member) = member {
        tie_members(set, bracing, peel_n, member, clear);
    }
    if set.supports.is_empty() {
        return;
    }
    // Widen what works past its strength: a shaft or a tip, by the cube
    // root of its work (what bends it goes as the cube of its width), at
    // most MOST_WIDENED times (a tip MOST_TIP_WIDENED, and never past
    // TIP_OF_SHAFT of its shaft).
    let mut grown: HashMap<(u32, bool), f64> = HashMap::new();
    let mut reuse = vec![Reuse::default(); LAYERS];
    for _ in 0..3 {
        let now = carried_with(set, &sections, &mut reuse);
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
                // A mini support stays a stick.
                if !tip && crate::route::is_mini(s) {
                    continue;
                }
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
