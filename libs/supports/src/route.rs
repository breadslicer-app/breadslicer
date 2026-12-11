/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The way down from each tip.
//!
//! Tips are taken from the highest down, in a fixed order, so the same
//! model always gets the same supports. For each:
//! 1. Its tip: the ball on the contact, the cone as near straight down as
//!    leaves its surface well (within [`TIP_OFF_NORMAL_DEG`] of the normal):
//!    a layer peels straight up, and a tip along the pull stretches where a
//!    leaning one bends. Its tip's base is a tip's length off. A cone that runs
//!    into the model tries the normal (leaning at most [`MAX_TIP_TILT_DEG`]
//!    from straight down), straight down, then round it.
//! 2. Hang it from a support already placed: a link from the tip's base down
//!    to a point of that support's path that prints on its own (it leans
//!    from vertical no more than the preset's overhang angle, the rule that
//!    decides which faces need tips), that bends no more than half the
//!    resin's strength under the tip's sideways share of the peel
//!    ([`hang_reach`]), and that leaves the tip no softer sideways than a
//!    trunk of its own straight to the plate would ([`link_holds`]). The
//!    shortest such link clear of the model and of the other supports wins
//!    (it may cross the ones hung from the same support: they all meet it
//!    there). There is no limit to how many hang from one.
//! 3. Or stand it on a node of the model's grid, the nearest free one
//!    within [`GRID_SEARCH_CELLS`] cells: a pillar, which later tips hang
//!    from. A link that holds wins over a new pillar: as stiff as the
//!    pillar's own trunk would be, it takes a fraction of its resin and
//!    adds no base to the raft, nor area to the first layers' peel.
//! 4. Or a trunk of its own, straight down or with one bend at 45°, the
//!    bend no farther out than the link's strength allows.
//! 5. Or, last, stand it on the model below, within the search distance,
//!    on its foot tip; never a stub shorter than [`MIN_STICK_FOOT_TIPS`]
//!    foot tips.
//! 6. What none of those fits is left out, and says why.
//!
//! Nothing here sends a long diagonal to the plate: a link goes at most to
//! the nearest support or node it reaches.

use bread_geometry::{Edges, Tree};

use crate::model::{Contact, End, Profile, ProfileTip, Support, SupportSet};
use crate::place::Candidate;
use crate::rules::Rules;
use crate::vec3::{P3, add, distance, dot, length, scale, sub, unit};

/// A tip's cone leans at most this far from straight down (degrees).
pub const MAX_TIP_TILT_DEG: f64 = 60.0;
/// A tip's cone stays within this of its surface's normal, when it can
/// (degrees): it leaves the surface no flatter than that.
pub const TIP_OFF_NORMAL_DEG: f64 = 45.0;
/// How clear of the model a span stays, past its own radius (mm).
pub const MODEL_GAP_MM: f64 = 0.2;
/// How clear of another support a span stays, past both radii (mm).
pub const SUPPORT_GAP_MM: f64 = 0.1;
/// How near a neighbouring model must stand to be kept clear of (mm): no
/// link nor bend takes a support farther sideways than [`LINK_LONGEST_MM`].
pub const NEIGHBOUR_REACH_MM: f64 = LINK_LONGEST_MM;
/// A grid node is looked for within this many cells of a tip's base: 1.5 covers
/// the ring of nodes round the nearest one.
pub const GRID_SEARCH_CELLS: f64 = 1.5;
/// The safety a link is held to: it bends to half the resin's strength.
const LINK_SAFETY: f64 = 2.0;
/// The longest a link may get, whatever its load (mm). A link is never
/// softer than the tip's own trunk to the plate, so it is never longer than
/// the tip is high ([`hang_reach`]); this only bounds where neighbours are
/// looked for. The tallest model of the Miniatures range is 65 mm, and a
/// link from that high, at the steepest lean any shipped preset allows
/// (45° from vertical), reaches 46 mm sideways: 50 covers it.
pub const LINK_LONGEST_MM: f64 = 50.0;

/// The slack the closed-form search allows a constraint met exactly (mm).
const ON_BOUNDARY_MM: f64 = 1e-7;
/// A span hangs on a support's shaft at least this high above its base.
pub const HANG_ABOVE_BASE_MM: f64 = 1.0;
/// How far from the contact a tip's cone is first checked against the
/// model (mm): the texture of a sculpt is about this deep.
pub const TIP_TEXTURE_MM: f64 = 1.0;
/// A support standing on the model is at least this many foot tips long.
pub const MIN_STICK_FOOT_TIPS: f64 = 1.5;

/// Why a tip was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// Its cone runs into the model whichever way it points.
    TipBlocked,
    /// It is too close to the plate for a support.
    TooLow,
    /// No way down is clear.
    NoWay,
}

/// A tip left out.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Unplaced {
    pub contact: Contact,
    pub why: Why,
}

/// A span placed, for the collision checks of the spans after it.
#[derive(Debug, Clone, Copy)]
struct Span {
    a: P3,
    b: P3,
    radius: f64,
    support: u32,
}

/// Another model standing near the one being supported (#725): its tree in
/// its own frame, turned by `turn` about Z and moved by `offset` into the
/// world, and its box in the world.
#[derive(Debug, Clone)]
pub struct Obstacle {
    pub tree: std::sync::Arc<Tree>,
    pub turn: f64,
    pub offset: P3,
    pub lo: P3,
    pub hi: P3,
}

impl Obstacle {
    /// Whether the model is within `reach` of the world point `p`.
    pub fn near(&self, p: P3, reach: f64) -> bool {
        if (0..3).any(|k| p[k] < self.lo[k] - reach || p[k] > self.hi[k] + reach) {
            return false;
        }
        let (s, c) = self.turn.sin_cos();
        let (x, y) = (p[0] - self.offset[0], p[1] - self.offset[1]);
        let q = [c * x + s * y, -s * x + c * y, p[2] - self.offset[2]];
        self.tree.any_within(q, reach)
    }

    /// Whether the model is within `reach` of the world segment `a..b`.
    pub fn segment_near(&self, a: P3, b: P3, reach: f64) -> bool {
        if (0..3)
            .any(|k| a[k].max(b[k]) + reach < self.lo[k] || a[k].min(b[k]) - reach > self.hi[k])
        {
            return false;
        }
        let (s, c) = self.turn.sin_cos();
        let to_local = |p: P3| {
            let (x, y) = (p[0] - self.offset[0], p[1] - self.offset[1]);
            [c * x + s * y, -s * x + c * y, p[2] - self.offset[2]]
        };
        self.tree.segment_within(to_local(a), to_local(b), reach)
    }
}

/// How far a support keeps from a neighbouring model, past its radius (mm).
pub const NEIGHBOUR_CLEARANCE_MM: f64 = 0.2;

/// How a tip is routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// As a run routes it.
    #[default]
    Auto,
    /// Hung from a support, or not at all (a forced attach).
    Hang,
    /// On a way of its own: never hung from another.
    Own,
}

/// Cell width of the 2D spatial grid indexing placed support spans (mm).
const SPAN_CELL_MM: f64 = 4.0;

#[inline]
fn span_cell(v: f64) -> i32 {
    (v / SPAN_CELL_MM).floor() as i32
}

/// Routes tips one at a time against what is placed already: a run's, or a
/// hand edit's.
#[derive(Debug)]
pub struct Router<'a> {
    tree: &'a Tree,
    rules: &'a Rules,
    top: f64,
    spans: Vec<Span>,
    /// 2D spatial grid of indices into `spans` for fast clearance checks.
    span_grid: std::collections::HashMap<(i32, i32), Vec<usize>>,
    /// The grid's origin and spacing, and the nodes in use.
    grid: Option<([f64; 2], f64)>,
    used_nodes: std::collections::HashSet<(i64, i64)>,
    /// Spans may touch other supports: an edit by hand, where a support put
    /// among others merges with them (the slicer takes the union).
    lenient: bool,
    /// The models standing near, kept clear of.
    obstacles: Vec<Obstacle>,
    /// The support each placed one stands on, down its chain of links.
    roots: std::collections::HashMap<u32, u32>,
    /// Parent support id for each hung support.
    parent: std::collections::HashMap<u32, u32>,
    /// Direct children hung from each support id.
    children: std::collections::HashMap<u32, Vec<u32>>,
    /// Placed `End::Plate` pillars `(id, foot_xy)` for bracing-neighbour checks.
    plate_pillars: Vec<(u32, [f64; 2])>,
    /// The heights of the tips each standing support holds, its own and
    /// those hung from it down any chain.
    tips_on: std::collections::HashMap<u32, Vec<f64>>,
}

impl<'a> Router<'a> {
    /// A router over the model in `tree` (its footprint on the plate
    /// `[x0, y0, x1, y1]` sets the grid), with `set` placed already.
    pub fn new(tree: &'a Tree, rules: &'a Rules, footprint: [f64; 4], set: &SupportSet) -> Self {
        let grid = rules.grid_mm.filter(|g| *g > 0.0).map(|g| {
            (
                [
                    (footprint[0] + footprint[2]) / 2.0,
                    (footprint[1] + footprint[3]) / 2.0,
                ],
                g,
            )
        });
        let mut router = Router {
            tree,
            rules,
            top: set.raft.top_mm(),
            spans: Vec::new(),
            span_grid: Default::default(),
            grid,
            used_nodes: Default::default(),
            lenient: false,
            obstacles: Vec::new(),
            roots: Default::default(),
            parent: Default::default(),
            children: Default::default(),
            plate_pillars: Vec::new(),
            tips_on: Default::default(),
        };
        for s in &set.supports {
            router.record(s);
            // A pillar's foot takes its node.
            if let (Some((origin, g)), End::Plate) = (router.grid, s.end) {
                let foot = *s.path.last().expect("a path");
                let (i, j) = (
                    ((foot[0] - origin[0]) / g).round() as i64,
                    ((foot[1] - origin[1]) / g).round() as i64,
                );
                let (x, y) = (origin[0] + i as f64 * g, origin[1] + j as f64 * g);
                if (foot[0] - x).hypot(foot[1] - y) < 1e-6 {
                    router.used_nodes.insert((i, j));
                }
            }
        }
        router
    }

    /// The router keeping clear of `obstacles` too.
    pub fn with_obstacles(mut self, obstacles: Vec<Obstacle>) -> Self {
        self.obstacles = obstacles;
        self
    }

    /// The router for an edit by hand: spans keep clear of the model only.
    pub fn by_hand(mut self) -> Self {
        self.lenient = true;
        self
    }

    /// Routes `contact` with `profile`, as `mode` says, against `set` (the
    /// supports placed). The support is not added: [`Self::record`] it once
    /// it is.
    pub fn place(
        &mut self,
        set: &SupportSet,
        contact: &Contact,
        profile: &Profile,
        mode: Mode,
    ) -> Result<Support, Why> {
        let spacing = zone_spacing(self.rules, contact, profile);
        route_one(self, set, contact, profile, mode, spacing)
    }

    /// Whether a rod from `a` to `b` of `radius` stays clear of the model,
    /// and of every support but `except`.
    pub fn is_clear(&self, a: P3, b: P3, radius: f64, except: &[u32]) -> bool {
        self.clear(a, b, radius, 0.0, except)
    }

    /// Whether a rod from `a` to `b` of `radius` stays clear of the model,
    /// skipping its first `skip` mm (a tip's end, which touches it).
    fn clear_of_model(&self, a: P3, b: P3, radius: f64, skip: f64) -> bool {
        clear_of_model_and_obstacles(self.tree, &self.obstacles, a, b, radius, skip)
    }

    /// Whether a rod stays clear of every support but `except`.
    fn clear_of_supports(&self, a: P3, b: P3, radius: f64, except: &[u32]) -> bool {
        if self.lenient || self.spans.is_empty() {
            return true;
        }
        let pad = radius + SUPPORT_GAP_MM;
        let x0 = span_cell(a[0].min(b[0]) - pad);
        let x1 = span_cell(a[0].max(b[0]) + pad);
        let y0 = span_cell(a[1].min(b[1]) - pad);
        let y1 = span_cell(a[1].max(b[1]) + pad);
        let z_lo = a[2].min(b[2]) - pad;
        let z_hi = a[2].max(b[2]) + pad;
        for cx in x0..=x1 {
            for cy in y0..=y1 {
                let Some(bucket) = self.span_grid.get(&(cx, cy)) else {
                    continue;
                };
                for &idx in bucket {
                    let s = &self.spans[idx];
                    if s.a[2].max(s.b[2]) + s.radius < z_lo || s.a[2].min(s.b[2]) - s.radius > z_hi
                    {
                        continue;
                    }
                    if except.contains(&s.support) {
                        continue;
                    }
                    if segment_distance(a, b, s.a, s.b) < radius + s.radius + SUPPORT_GAP_MM {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn clear(&self, a: P3, b: P3, radius: f64, skip: f64, except: &[u32]) -> bool {
        self.clear_of_supports(a, b, radius, except) && self.clear_of_model(a, b, radius, skip)
    }

    /// The tip's axis (from the contact out), its tip's base, and whether that
    /// base clears the model by a whole shaft's radius; `None` when its cone
    /// runs into the model either way. Prefers an axis whose `tip_base` also
    /// clears the full shaft radius so downstream routing does not fail at
    /// `t = 0`.
    fn tip(&self, c: &Contact, p: &Profile) -> Option<(P3, P3, bool)> {
        let down = [0.0, 0.0, -1.0];
        let normal = unit(c.normal);
        // A layer peels straight up: a tip along the pull only stretches,
        // one leaning from it bends. So straight down, leaning toward the
        // surface's normal only as far as it must to leave the surface
        // (within TIP_OFF_NORMAL_DEG of it).
        let pulled = normal.map(|n| lean_toward(down, n, TIP_OFF_NORMAL_DEG));
        let leaning = normal.map(|n| lean_toward(n, down, MAX_TIP_TILT_DEG));
        // Then the normal (leaning at most so far), straight down, then 6
        // ways round down at 30° and 6 more at 50° (within MAX_TIP_TILT_DEG).
        let ring = |deg: f64| {
            let (s, c_deg) = (deg.to_radians().sin(), deg.to_radians().cos());
            (0..6).map(move |k| {
                let a = k as f64 / 6.0 * std::f64::consts::TAU;
                [s * a.cos(), s * a.sin(), -c_deg]
            })
        };
        let shaft_reach = p.shaft_mm / 2.0 + MODEL_GAP_MM;
        let mut fallback: Option<(P3, P3, bool)> = None;
        let mut tried: [P3; 3] = [[0.0; 3]; 3];
        let mut tried_len = 0usize;
        for axis in pulled
            .into_iter()
            .chain(leaning)
            .chain([down])
            .chain(ring(30.0))
            .chain(ring(50.0))
        {
            // Skip duplicate initial axes (e.g. pulled == down on flat faces).
            if tried_len < 3 {
                if tried[..tried_len]
                    .iter()
                    .any(|prev| dot(*prev, axis) > 1.0 - 1e-9)
                {
                    continue;
                }
                tried[tried_len] = axis;
                tried_len += 1;
            }
            let tip_base = add(c.at, scale(axis, p.tip.length_mm));
            if !self.tree.inside(tip_base) && self.tip_clear(c.at, axis, normal.unwrap_or(down), p)
            {
                if !self.tree.any_within(tip_base, shaft_reach) {
                    return Some((axis, tip_base, true));
                }
                fallback.get_or_insert((axis, tip_base, false));
            }
        }
        fallback
    }

    /// Whether a shaft of `radius` starting at `tip_base` runs into the model
    /// (`tree_clear` says whether it clears the model's own tree) or a
    /// neighbour there: then no span of that radius from it can be clear.
    fn tip_base_shaft_blocked(&self, tip_base: P3, radius: f64, tree_clear: bool) -> bool {
        !tree_clear
            || self
                .obstacles
                .iter()
                .any(|o| o.near(tip_base, radius + NEIGHBOUR_CLEARANCE_MM))
    }

    /// Whether a tip's cone along `axis` from `at` stays off the model. It
    /// leaves its own surface at the rate its angle to it allows, so near
    /// the contact it may be as close as that; it is always at least its
    /// radius off, and never closer than a shaft would be past that.
    fn tip_clear(&self, at: P3, axis: P3, normal: P3, p: &Profile) -> bool {
        let radius = p.tip.diameter_mm / 2.0;
        let rise = dot(axis, normal).max(0.0);
        let len = p.tip.length_mm;
        let step = radius.max(0.1);
        // The first stretch sits in the surface's own texture, which the tip
        // fuses into anyway: it is not a collision.
        let mut t = TIP_TEXTURE_MM.max(3.0 * p.tip.diameter_mm).min(len);
        while t <= len {
            let point = add(at, scale(axis, t));
            let allowed = (0.9 * t * rise).min(radius + MODEL_GAP_MM).max(radius);
            if self.tree.any_within(point, allowed) {
                return false;
            }
            t += step;
        }
        true
    }

    /// Whether `host` (standing on the plate) already has another standing
    /// pillar within `reach_mm` to brace against. A lone pillar cannot be
    /// braced, so it must be evaluated at its full unbraced height.
    fn has_bracing_neighbour(&self, host: &Support, reach_mm: f64) -> bool {
        let Some(foot) = host.path.last() else {
            return false;
        };
        let r2 = reach_mm * reach_mm;
        self.plate_pillars.iter().any(|&(id, xy)| {
            if id == host.id {
                return false;
            }
            let dx = xy[0] - foot[0];
            let dy = xy[1] - foot[1];
            dx * dx + dy * dy <= r2
        })
    }

    /// Takes `support` as placed: later spans keep clear of it.
    pub fn record(&mut self, support: &Support) {
        let root = match support.end {
            End::Hung { from } => {
                self.parent.insert(support.id, from);
                self.children.entry(from).or_default().push(support.id);
                self.roots.get(&from).copied().unwrap_or(from)
            }
            End::Plate => {
                if let Some(foot) = support.path.last() {
                    self.plate_pillars.push((support.id, [foot[0], foot[1]]));
                }
                support.id
            }
            _ => support.id,
        };
        self.roots.insert(support.id, root);
        if let Some(c) = support.contact {
            self.tips_on.entry(root).or_default().push(c.at[2]);
        }
        let radius = support.profile.shaft_mm / 2.0;
        for w in support.path.windows(2) {
            let idx = self.spans.len();
            self.spans.push(Span {
                a: w[0],
                b: w[1],
                radius,
                support: support.id,
            });
            let x0 = span_cell(w[0][0].min(w[1][0]) - radius);
            let x1 = span_cell(w[0][0].max(w[1][0]) + radius);
            let y0 = span_cell(w[0][1].min(w[1][1]) - radius);
            let y1 = span_cell(w[0][1].max(w[1][1]) + radius);
            for cx in x0..=x1 {
                for cy in y0..=y1 {
                    self.span_grid.entry((cx, cy)).or_default().push(idx);
                }
            }
        }
    }
}

/// Whether a rod from `a` to `b` of `radius` stays clear of `tree` and
/// `obstacles`, skipping its first `skip` mm.
pub(crate) fn clear_of_model_and_obstacles(
    tree: &Tree,
    obstacles: &[Obstacle],
    a: P3,
    b: P3,
    radius: f64,
    skip: f64,
) -> bool {
    let len = distance(a, b);
    let start = if skip > 0.0 && len > 0.0 {
        let f = (skip / len).min(1.0);
        add(a, scale(sub(b, a), f))
    } else {
        a
    };
    let reach = radius + MODEL_GAP_MM;
    if tree.segment_within(start, b, reach) {
        return false;
    }
    let wide = radius + NEIGHBOUR_CLEARANCE_MM;
    !obstacles.iter().any(|o| o.segment_near(start, b, wide))
}

/// `n` turned toward `toward` (both unit) until it is at most `max_deg`
/// from it.
fn lean_toward(n: P3, toward: P3, max_deg: f64) -> P3 {
    let cos = dot(n, toward).clamp(-1.0, 1.0);
    let angle = cos.acos();
    let max = max_deg.to_radians();
    if angle <= max {
        return n;
    }
    // Rotate in the plane of n and toward.
    let side = sub(n, scale(toward, cos));
    let Some(side) = unit(side) else {
        return toward;
    };
    add(scale(toward, max.cos()), scale(side, max.sin()))
}

/// The least distance between segments `p0 p1` and `q0 q1`.
pub fn segment_distance(p0: P3, p1: P3, q0: P3, q1: P3) -> f64 {
    let d1 = sub(p1, p0);
    let d2 = sub(q1, q0);
    let r = sub(p0, q0);
    let (a, e, f) = (dot(d1, d1), dot(d2, d2), dot(d2, r));
    let (s, t) = if a <= 1e-12 && e <= 1e-12 {
        (0.0, 0.0)
    } else if a <= 1e-12 {
        (0.0, (f / e).clamp(0.0, 1.0))
    } else {
        let c = dot(d1, r);
        if e <= 1e-12 {
            ((-c / a).clamp(0.0, 1.0), 0.0)
        } else {
            let b = dot(d1, d2);
            let denom = a * e - b * b;
            let mut s = if denom > 1e-12 {
                ((b * f - c * e) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut t = (b * s + f) / e;
            if t < 0.0 {
                t = 0.0;
                s = (-c / a).clamp(0.0, 1.0);
            } else if t > 1.0 {
                t = 1.0;
                s = ((b - c) / a).clamp(0.0, 1.0);
            }
            (s, t)
        }
    };
    length(sub(add(p0, scale(d1, s)), add(q0, scale(d2, t))))
}

/// A tip too near the plate for a shaft of its whole length: its cone
/// shortened to end just over its base, and straight down onto it. Too low
/// even for a cone of [`SHORTEST_TIP_MM`] is [`Why::TooLow`].
fn low_support(
    r: &Router<'_>,
    contact: &Contact,
    profile: &Profile,
    axis: P3,
    floor: f64,
) -> Result<Support, Why> {
    let drop = -axis[2];
    if drop <= 1e-6 {
        return Err(Why::TooLow);
    }
    let length = ((contact.at[2] - floor - LOW_SOCKET_MM) / drop).min(profile.tip.length_mm);
    if length < SHORTEST_TIP_MM {
        return Err(Why::TooLow);
    }
    let tip_base = add(contact.at, scale(axis, length));
    let foot = [tip_base[0], tip_base[1], r.top];
    if !r.clear(tip_base, foot, profile.shaft_mm / 2.0, 0.0, &[]) {
        return Err(Why::NoWay);
    }
    let mut profile = *profile;
    profile.tip.length_mm = length;
    Ok(Support {
        id: 0,
        contact: Some(*contact),
        path: vec![tip_base, foot],
        end: End::Plate,
        profile,
    })
}

/// A support standing on the model below its tip's base, and how far it drops:
/// room for its foot's cone and a shaft as long again.
fn stand_on_model(
    r: &Router<'_>,
    contact: &Contact,
    profile: &Profile,
    tip_base: P3,
    radius: f64,
    reach: f64,
    shaft_blocked: bool,
) -> Option<(f64, Support)> {
    let hit = r
        .tree
        .first_hit(tip_base, [0.0, 0.0, -1.0], 0.0, reach, Edges::Closed)
        .filter(|h| h.front)?;
    let ground = [tip_base[0], tip_base[1], tip_base[2] - hit.t];
    let foot = profile.foot_tip();
    if hit.t < MIN_STICK_FOOT_TIPS * foot.length_mm {
        return None;
    }
    let up_from = [ground[0], ground[1], ground[2] + foot.length_mm];
    // Short model-to-model bars shrink to a mini support (`mini_if_short`),
    // so check clearance with the mini rod's radius when it qualifies.
    let total_len = distance(contact.at, tip_base) + hit.t;
    let check_radius = if total_len <= mini_longest_mm(profile) {
        (profile.tip.diameter_mm / MINI_TIP_OF_ROD / 2.0).min(radius)
    } else {
        radius
    };
    // A rod as wide as the shaft cannot clear from a base the shaft already
    // runs into; only the thinner mini rod might.
    if shaft_blocked && check_radius >= radius {
        return None;
    }
    if !r.clear(tip_base, up_from, check_radius, 0.0, &[]) {
        return None;
    }
    Some((
        hit.t,
        mini_if_short(Support {
            id: 0,
            contact: Some(*contact),
            path: vec![tip_base, ground],
            end: End::Model {
                normal: [0.0, 0.0, 1.0],
            },
            profile: *profile,
        }),
    ))
}

/// A mini support's rod is this much wider than its tips: the session takes
/// no tip as wide as its shaft.
const MINI_TIP_OF_ROD: f64 = 0.9;

/// The longest a mini support may be (mm): it is a stick, nothing more,
/// and past this a stick that thin is no support (Damian).
pub const MINI_LONGEST_MM: f64 = 5.0;

/// How long a support from the model to the model may be and still be a
/// mini support: no longer than its two tips and twice its shaft's width
/// (a shaft of its own would be a stub shorter than it is wide between two
/// cones), and never past [`MINI_LONGEST_MM`].
fn mini_longest_mm(p: &Profile) -> f64 {
    (p.tip.length_mm + p.foot_tip().length_mm + 2.0 * p.shaft_mm).min(MINI_LONGEST_MM)
}

/// The length of a support from its contact down its path.
fn reach_of(s: &Support, contact: &Contact) -> f64 {
    distance(contact.at, s.path[0]) + s.path.windows(2).map(|w| distance(w[0], w[1])).sum::<f64>()
}

/// A support from the model to the model short enough to be a mini support
/// ([`mini_longest_mm`]).
fn is_short_bar(s: &Support) -> bool {
    let Some(contact) = s.contact else {
        return false;
    };
    if !matches!(s.end, End::Model { .. }) {
        return false;
    }
    reach_of(s, &contact) <= mini_longest_mm(&s.profile)
}

/// Whether `s` is a mini support: a stick from the model to the model, no
/// wider than [`mini_if_short`] or a plug makes it and no longer than
/// [`MINI_LONGEST_MM`]. Nothing hangs from a mini support, nothing joins
/// it: it is one stick.
pub fn is_mini(s: &Support) -> bool {
    let Some(contact) = s.contact else {
        return false;
    };
    matches!(s.end, End::Model { .. })
        && s.profile.shaft_mm <= s.profile.tip.diameter_mm / MINI_TIP_OF_ROD + 1e-9
        && reach_of(s, &contact) <= MINI_LONGEST_MM + 1e-6
}

/// `s` as a mini support when it is a short bar ([`is_short_bar`]): a thin
/// rod from the model to the model, its two ends as wide as its tip, with
/// no cone or wide shaft between them. Its path stays as it was: a thinner
/// rod clears whatever the wider one did.
pub(crate) fn mini_if_short(mut s: Support) -> Support {
    if !is_short_bar(&s) {
        return s;
    }
    let tip = s.profile.tip.diameter_mm;
    s.profile.shaft_mm = tip / MINI_TIP_OF_ROD;
    s.profile.neck_mm = 0.0;
    let mut foot = s.profile.foot_tip();
    foot.diameter_mm = tip;
    s.profile.foot_tip = Some(foot);
    s
}

/// A stick in a crevice: the model close under a contact that looks down,
/// too close for a tip and a foot of their whole lengths. Straight down
/// from the contact to the model below, its two cones shortened to share
/// the gap, a short shaft between them; `None` when even cones of
/// [`SHORTEST_TIP_MM`] do not fit, or the shaft runs into the model.
fn crevice_stick(r: &Router<'_>, contact: &Contact, profile: &Profile) -> Option<Support> {
    if contact.normal[2] > -0.3 {
        return None;
    }
    let from = [contact.at[0], contact.at[1], contact.at[2] - 1e-3];
    let reach = r.rules.search_ground_mm.max(0.0);
    let hit = r
        .tree
        .first_hit(from, [0.0, 0.0, -1.0], 0.0, reach, Edges::Closed)
        .filter(|h| h.front)?;
    let gap = hit.t + 1e-3;
    if gap <= profile.tip.diameter_mm {
        return crevice_plug(r, contact, profile, gap);
    }
    // Each cone takes up to 40 % of the gap: a fifth is left for the shaft.
    let cone = (0.4 * gap)
        .min(profile.tip.length_mm)
        .min(profile.foot_tip().length_mm);
    if cone < SHORTEST_TIP_MM {
        // Too short a gap for cones: a plug, clear of the model between
        // its ends (#926).
        return crevice_plug(r, contact, profile, gap);
    }
    let tip_base = [contact.at[0], contact.at[1], contact.at[2] - cone];
    let ground = [contact.at[0], contact.at[1], contact.at[2] - gap];
    let shaft_end = [ground[0], ground[1], ground[2] + cone];
    // A face buried in another part of the model (parts that overlap) has
    // solid under it, not a crevice: the checks below only see the surface
    // near the shaft, so ask whether the gap is air.
    let middle = [contact.at[0], contact.at[1], contact.at[2] - gap / 2.0];
    if r.tree.inside(tip_base) || r.tree.inside(middle) || r.tree.inside(shaft_end) {
        return None;
    }
    // As thick as clears the model: near its ends the shaft is as far from
    // the surface as its cone is long, by how steeply the surface faces
    // down; never thinner than its tip.
    let radius = (profile.shaft_mm / 2.0).min(0.8 * cone * -contact.normal[2]);
    if radius < profile.tip.diameter_mm / 2.0 {
        return crevice_plug(r, contact, profile, gap);
    }
    let clear = !r.tree.segment_within(tip_base, shaft_end, radius);
    if !clear || !r.clear_of_supports(tip_base, shaft_end, radius, &[]) {
        return crevice_plug(r, contact, profile, gap);
    }
    let mut profile = *profile;
    profile.shaft_mm = 2.0 * radius;
    profile.tip.length_mm = cone;
    let mut foot = profile.foot_tip();
    foot.length_mm = cone;
    profile.foot_tip = Some(foot);
    Some(mini_if_short(Support {
        id: 0,
        contact: Some(*contact),
        path: vec![tip_base, ground],
        end: End::Model {
            normal: [0.0, 0.0, 1.0],
        },
        profile,
    }))
}

/// A plug across a gap too short for a stick's cones, under a contact
/// (#926): a straight stick of the tip's diameter that fills it. In a gap
/// no wider than the tip, whatever it grazes beside it lies closer than a
/// tip could keep off and cures onto it anyway; in a wider one its middle
/// keeps off the model. The gap must be air, as for any stick.
fn crevice_plug(r: &Router<'_>, contact: &Contact, profile: &Profile, gap: f64) -> Option<Support> {
    // A plug is a mini support: one stick, never past its longest.
    if gap > MINI_LONGEST_MM {
        return None;
    }
    let middle = [contact.at[0], contact.at[1], contact.at[2] - gap / 2.0];
    if r.tree.inside(middle) {
        return None;
    }
    let ground = [contact.at[0], contact.at[1], contact.at[2] - gap];
    let cone = PLUG_CONE_SHARE * gap;
    let tip_base = [contact.at[0], contact.at[1], contact.at[2] - cone];
    let radius = profile.tip.diameter_mm / 2.0;
    if !r.clear_of_supports(tip_base, ground, radius, &[]) {
        return None;
    }
    // Wider than the tip, the gap is room enough to keep the plug's middle
    // off the model beside it: nothing within its radius there, short of
    // the faces above and below.
    if gap > profile.tip.diameter_mm && r.tree.any_within(middle, radius.min(PLUG_SIDE_SHARE * gap))
    {
        return None;
    }
    let mut profile = *profile;
    profile.shaft_mm = profile.tip.diameter_mm;
    profile.tip.length_mm = cone;
    profile.neck_mm = 0.0;
    profile.foot_tip = Some(ProfileTip {
        diameter_mm: profile.tip.diameter_mm,
        length_mm: cone,
    });
    Some(Support {
        id: 0,
        contact: Some(*contact),
        path: vec![tip_base, ground],
        end: End::Model {
            normal: [0.0, 0.0, 1.0],
        },
        profile,
    })
}

/// The share of a plug's gap each of its ends takes.
const PLUG_CONE_SHARE: f64 = 0.3;
/// How far round a plug's middle, as a share of its gap, the model must be
/// clear: short of the faces above and below, half the gap off.
const PLUG_SIDE_SHARE: f64 = 0.45;

/// How far below a tip a stick onto the model may reach, as a last resort
/// (mm).
const FARTHEST_GROUND_MM: f64 = 1000.0;

/// The shortest a tip's cone may get for a support near the plate (mm).
pub const SHORTEST_TIP_MM: f64 = 0.5;
/// How far over its base's cone a low support's tip's base stands (mm).
const LOW_SOCKET_MM: f64 = 0.05;

/// Whether a rod from `a` to `b` of `radius` stays clear of the model in
/// `tree`.
pub fn clear_of_model(tree: &Tree, a: P3, b: P3, radius: f64) -> bool {
    !tree.segment_within(a, b, radius + MODEL_GAP_MM)
}

/// Every candidate routed: the supports of one model, and what was left
/// out. `stop` is asked between tips.
pub fn route(
    tree: &Tree,
    candidates: &[Candidate],
    rules: &Rules,
    footprint: [f64; 4],
    stop: &dyn Fn() -> bool,
) -> (SupportSet, Vec<Unplaced>) {
    let mut set = SupportSet {
        raft: rules.raft,
        ..SupportSet::default()
    };
    let mut router = Router::new(tree, rules, footprint, &set);
    let mut unplaced = Vec::new();
    let mut retry = Vec::new();
    // Highest first: the pillars rise for the tips above, and the tips
    // below hang from them.
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by(|&a, &b| {
        let (p, q) = (candidates[a].contact.at, candidates[b].contact.at);
        q[2].total_cmp(&p[2])
            .then(p[0].total_cmp(&q[0]))
            .then(p[1].total_cmp(&q[1]))
    });
    for i in order {
        if stop() {
            break;
        }
        let c = &candidates[i];
        let profile = rules.profiles[c.profile];
        match route_one(
            &mut router,
            &set,
            &c.contact,
            &profile,
            Mode::Auto,
            c.spacing_mm,
        ) {
            Ok(support) => {
                let id = set.add(support);
                let placed = set.get(id).expect("just added").clone();
                router.record(&placed);
            }
            Err(why) if matches!(c.contact.origin, crate::model::Origin::Island(_)) => {
                retry.push((i, why));
            }
            Err(why) => unplaced.push(Unplaced {
                contact: c.contact,
                why,
            }),
        }
    }
    // An island's first tip left out gets the chances a tip asked for by
    // hand gets: routed past the other supports (where they meet they cure
    // as one), and on points round its own.
    router.lenient = true;
    for (i, why) in retry {
        if stop() {
            unplaced.push(Unplaced {
                contact: candidates[i].contact,
                why,
            });
            continue;
        }
        let c = &candidates[i];
        let profile = rules.profiles[c.profile];
        let placed = std::iter::once(c.contact)
            .chain(nudged(tree, &c.contact))
            .find_map(|contact| {
                route_one(
                    &mut router,
                    &set,
                    &contact,
                    &profile,
                    Mode::Auto,
                    c.spacing_mm,
                )
                .ok()
            });
        match placed {
            Some(support) => {
                let id = set.add(support);
                let placed = set.get(id).expect("just added").clone();
                router.record(&placed);
            }
            None => unplaced.push(Unplaced {
                contact: c.contact,
                why,
            }),
        }
    }
    (set, unplaced)
}

/// How far round a left-out island tip other points are tried.
const NUDGE_MM: f64 = 0.3;

/// The shares of its length a tip's cone is tried at when the whole one
/// runs into the model.
const SHORTER_TIPS: [f64; 2] = [0.6, 0.35];
/// A tip's cone is never shorter than this many of its diameters.
const SHORTEST_TIP_DIAMETERS: f64 = 2.0;

/// The surface just over points round `contact`, in rings out to
/// [`NUDGE_MM`]: where an island starts, the underside the ray up meets.
fn nudged(tree: &Tree, contact: &Contact) -> Vec<Contact> {
    let mut out = Vec::new();
    for ring in 1..=2 {
        let radius = NUDGE_MM * f64::from(ring) / 2.0;
        let n = 6 * ring;
        for k in 0..n {
            let a = f64::from(k) / f64::from(n) * std::f64::consts::TAU;
            let from = [
                contact.at[0] + radius * a.cos(),
                contact.at[1] + radius * a.sin(),
                contact.at[2] - 0.1,
            ];
            if let Some(hit) = tree
                .first_hit(from, [0.0, 0.0, 1.0], 0.0, 0.6, Edges::Closed)
                .filter(|h| h.front)
            {
                out.push(Contact {
                    at: [from[0], from[1], from[2] + hit.t],
                    ..*contact
                });
            }
        }
    }
    out
}

fn route_one(
    r: &mut Router<'_>,
    set: &SupportSet,
    contact: &Contact,
    profile: &Profile,
    mode: Mode,
    spacing_mm: f64,
) -> Result<Support, Why> {
    let mut crevice_tried = false;
    if let Some((axis, tip_base, shaft_clear)) = r.tip(contact, profile) {
        match route_with_tip(
            r,
            set,
            contact,
            profile,
            mode,
            spacing_mm,
            (axis, tip_base, shaft_clear),
            &mut crevice_tried,
        ) {
            Ok(support) => return Ok(support),
            Err(why) => {
                // If `tip_base` itself sat inside the shaft clearance of a wall,
                // try crevice and shorter cones before giving up.
                if shaft_clear {
                    return Err(why);
                }
            }
        }
    }
    // Its cone (or tip_base) runs into the model: in a crevice, a short stick
    // straight down may still fit (unless the routing above tried it already,
    // against the same supports).
    if !crevice_tried
        && !r.rules.plate_only
        && let Some(stick) = crevice_stick(r, contact, profile)
    {
        return Ok(stick);
    }
    // Or a shorter cone fits where the whole one runs into the model (#926):
    // a small island beside the body leaves no room for the preset's length.
    for share in SHORTER_TIPS {
        let mut short = *profile;
        short.tip.length_mm =
            (profile.tip.length_mm * share).max(SHORTEST_TIP_DIAMETERS * profile.tip.diameter_mm);
        if short.tip.length_mm < profile.tip.length_mm
            && let Some(tip) = r.tip(contact, &short)
            && let Ok(support) =
                route_with_tip(r, set, contact, &short, mode, spacing_mm, tip, &mut false)
        {
            return Ok(support);
        }
    }
    Err(Why::TipBlocked)
}

#[allow(clippy::too_many_arguments)]
fn route_with_tip(
    r: &mut Router<'_>,
    set: &SupportSet,
    contact: &Contact,
    profile: &Profile,
    mode: Mode,
    spacing_mm: f64,
    (axis, tip_base, tree_clear): (P3, P3, bool),
    crevice_tried: &mut bool,
) -> Result<Support, Why> {
    let radius = profile.shaft_mm / 2.0;
    let floor = r.top + profile.base_thickness_mm + profile.join_cone_mm;
    if tip_base[2] <= floor + HANG_ABOVE_BASE_MM {
        return low_support(r, contact, profile, axis, floor);
    }
    // The tip's base already within a shaft's clearance of the model or a
    // neighbour: no link, pillar or trunk of the shaft's width can leave it
    // (every one starts there). Only what stands on the model with a thinner
    // rod, or a stick from the contact, may still fit: the same that steps 5
    // to 7 below would find.
    if r.tip_base_shaft_blocked(tip_base, radius, tree_clear) {
        if mode == Mode::Hang || r.rules.plate_only {
            return Err(Why::NoWay);
        }
        let near_ground = r.rules.search_ground_mm.max(0.0);
        for reach in [near_ground, FARTHEST_GROUND_MM] {
            if let Some((_, stick)) =
                stand_on_model(r, contact, profile, tip_base, radius, reach, true)
            {
                return Ok(stick);
            }
        }
        *crevice_tried = true;
        return crevice_stick(r, contact, profile).ok_or(Why::NoWay);
    }
    let made = |path: Vec<P3>, end: End| Support {
        id: 0,
        contact: Some(*contact),
        path,
        end,
        profile: *profile,
    };
    // 2. Hang from a support: the nearest point of any support's path a
    // link reaches that prints on its own, is strong enough and leaves the
    // tip no softer than its own trunk would, clear of the model and of
    // every support but that one and the ones hung from it (they all meet
    // it there).
    let own_height = tip_base[2] - floor;
    let reach = hang_reach(profile, spacing_mm, own_height);
    let own = compliance(own_height, profile.shaft_mm);
    let lean = r.rules.overhang_deg.to_radians().tan();
    let mut best: Option<(f64, u32, P3)> = None;
    let hosts: &[Support] = if mode == Mode::Own {
        &[]
    } else {
        &set.supports
    };
    // The hosts in reach, nearest first (sideways): a link is at least as
    // long as its host is far, so once one is found the farther are passed.
    let mut near: Vec<(f64, &Support)> = hosts
        .iter()
        .filter(|host| !is_mini(host))
        .filter_map(|host| {
            let (lo, hi) = host
                .path
                .iter()
                .fold(([f64::MAX; 3], [f64::MIN; 3]), |(lo, hi), q| {
                    (
                        [lo[0].min(q[0]), lo[1].min(q[1]), lo[2].min(q[2])],
                        [hi[0].max(q[0]), hi[1].max(q[1]), hi[2].max(q[2])],
                    )
                });
            let gap_x = (lo[0] - tip_base[0]).max(tip_base[0] - hi[0]).max(0.0);
            let gap_y = (lo[1] - tip_base[1]).max(tip_base[1] - hi[1]).max(0.0);
            let gap = gap_x.hypot(gap_y);
            // In reach, and within the lean of the host's lowest point.
            let ok = gap <= reach.sideways_mm.min(reach.length_mm)
                && gap <= lean * (tip_base[2] - lo[2]).max(0.0) + ON_BOUNDARY_MM;
            ok.then_some((gap, host))
        })
        .collect();
    near.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.id.cmp(&y.1.id)));
    for (gap, host) in near {
        if best.is_some_and(|(d, ..)| d <= gap) {
            break;
        }
        let floor_of_host = match host.end {
            End::Plate => {
                let foot = host.path.last().expect("a path")[2];
                foot + host.profile.base_thickness_mm
                    + host.profile.join_cone_mm
                    + HANG_ABOVE_BASE_MM
            }
            _ => f64::MIN,
        };
        let mut except = vec![host.id];
        if let Some(kids) = r.children.get(&host.id) {
            except.extend_from_slice(kids);
        }
        // Include the host's ancestor chain so joining near the lower end of
        // a branch does not collide with the pillar it hangs from.
        let mut anc = host.id;
        for _ in 0..64 {
            let Some(&p) = r.parent.get(&anc) else { break };
            except.push(p);
            anc = p;
        }
        let segments: Vec<(P3, P3)> = if host.path.len() == 1 {
            vec![(host.path[0], host.path[0])]
        } else {
            host.path.windows(2).map(|w| (w[0], w[1])).collect()
        };
        let tip_load_n = (spacing_mm * spacing_mm * crate::forces::PEEL_N_PER_MM2).max(0.02);
        let bracing = r.rules.bracing.as_ref();
        let braced_run_for = |s: &Support| -> f64 {
            match (s.end, bracing) {
                (End::Plate, Some(b)) if r.has_bracing_neighbour(s, b.reach_mm) => {
                    crate::forces::sway_run_mm(s.profile.shaft_mm, tip_load_n, b.layer_mm)
                }
                _ => f64::INFINITY,
            }
        };
        // Where the host is held: what its path runs on below each segment,
        // and how soft that is.
        let held = held_at(set, host, &braced_run_for);
        // Only tips peeling on the same layer band pull on the column with
        // this one: lower tips (present during retries and print_scan) are
        // already cured into the model, and higher tips print later.
        let root = r.roots.get(&host.id).copied().unwrap_or(host.id);
        let band_lo = contact.at[2] - r.rules.layer_mm;
        let band_hi = contact.at[2] + r.rules.layer_mm;
        let sharing = 1 + r.tips_on.get(&root).map_or(0, |zs| {
            zs.iter().filter(|&&z| z >= band_lo && z <= band_hi).count()
        });
        let host_braced_run = braced_run_for(host);
        let mut below: f64 = host.path_length() - held.0;
        // When the best point is blocked, the others are tried a quarter of
        // the host's width apart: a join moves no farther than that from
        // where it would best be.
        let step = (host.profile.shaft_mm / 4.0).max(0.01);
        for (a, b) in segments {
            below -= distance(a, b);
            let ask = HangAsk {
                tip_base,
                lean,
                reach,
                floor: floor_of_host,
                own,
                link_mm: profile.shaft_mm,
                host: HostAt {
                    end: b,
                    beyond_mm: below.max(0.0),
                    shaft_mm: host.profile.shaft_mm,
                    inherited: held.1,
                    sharing: sharing as f64,
                    braced_run_mm: host_braced_run,
                },
            };
            let at = |t: f64| add(a, scale(sub(b, a), t));
            if let Some(t) = ask.best_on(a, b) {
                let span = distance(tip_base, at(t));
                if best.is_some_and(|(d, ..)| d <= span) {
                    continue;
                }
                if r.clear(tip_base, at(t), radius, 0.0, &except) {
                    best = Some((span, host.id, at(t)));
                    continue;
                }
            } else if !ask.reaches(a, b) {
                // No point of the segment is in reach and printable: the
                // stiffness alone did not turn it down.
                continue;
            }
            let len = distance(a, b);
            let n = (len / step).ceil() as usize;
            let mut tries: Vec<(f64, f64)> = (0..=n)
                .map(|i| if n == 0 { 0.0 } else { i as f64 / n as f64 })
                .filter(|&u| ask.holds(at(u)))
                .map(|u| (distance(tip_base, at(u)), u))
                .collect();
            tries.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.total_cmp(&y.1)));
            for (span, u) in tries {
                if best.is_some_and(|(d, ..)| d <= span) {
                    break;
                }
                if r.clear(tip_base, at(u), radius, 0.0, &except) {
                    best = Some((span, host.id, at(u)));
                    break;
                }
            }
        }
    }
    let hang = best.map(|(_, host, join)| {
        let path = if distance(tip_base, join) > 1e-9 {
            vec![tip_base, join]
        } else {
            vec![tip_base]
        };
        made(path, End::Hung { from: host })
    });
    if mode == Mode::Hang {
        return hang.ok_or(Why::NoWay);
    }
    // A link that holds wins: as stiff as a trunk of the tip's own, for a
    // fraction of the resin and no base on the raft.
    if let Some(support) = hang {
        return Ok(support);
    }
    // 3. A pillar on the nearest free node of the grid.
    if let Some((origin, g)) = r.grid {
        let (ci, cj) = (
            ((tip_base[0] - origin[0]) / g).round() as i64,
            ((tip_base[1] - origin[1]) / g).round() as i64,
        );
        let mut nodes: Vec<(f64, i64, i64)> = Vec::new();
        let search = GRID_SEARCH_CELLS * g;
        let span = (search / g).ceil() as i64;
        for i in ci - span..=ci + span {
            for j in cj - span..=cj + span {
                if r.used_nodes.contains(&(i, j)) {
                    continue;
                }
                let (x, y) = (origin[0] + i as f64 * g, origin[1] + j as f64 * g);
                let d_h = ((tip_base[0] - x).powi(2) + (tip_base[1] - y).powi(2)).sqrt();
                if d_h <= search && d_h <= reach.sideways_mm {
                    nodes.push((d_h, i, j));
                }
            }
        }
        nodes.sort_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
        for (d_h, i, j) in nodes {
            let (x, y) = (origin[0] + i as f64 * g, origin[1] + j as f64 * g);
            let z = tip_base[2] - d_h;
            if z < floor + HANG_ABOVE_BASE_MM {
                continue;
            }
            let bend = [x, y, z];
            let foot = [x, y, r.top];
            if r.clear(tip_base, bend, radius, 0.0, &[]) && r.clear(bend, foot, radius, 0.0, &[]) {
                r.used_nodes.insert((i, j));
                let path = if d_h > 1e-9 {
                    vec![tip_base, bend, foot]
                } else {
                    vec![tip_base, foot]
                };
                return Ok(made(path, End::Plate));
            }
        }
    }
    // 4. A trunk of its own, straight down.
    let straight = [tip_base[0], tip_base[1], r.top];
    if r.clear(tip_base, straight, radius, 0.0, &[]) {
        return Ok(made(vec![tip_base, straight], End::Plate));
    }
    // 5. With one bend at 45°, or standing on the model below: whichever
    // goes the shorter way. A trunk leaning far out round the model to
    // reach the plate carries the peel on a long lever; a short stick onto
    // the model below holds it straight. The bend goes out a shaft's width
    // at a time (a bend moved by less finds the same way past the model),
    // no farther than the lever the shaft's strength allows: the tip's
    // sideways reach, the same as a link's.
    // 5. Try standing on the model below first (a single vertical raycast), so
    // the bent-trunk search only probes out to `gap`: any bend farther out than
    // a clear drop onto the model would be discarded anyway, and on hollow
    // ceilings this avoids hundreds of futile bent-trunk probes.
    let on_model = if r.rules.plate_only {
        None
    } else {
        stand_on_model(
            r,
            contact,
            profile,
            tip_base,
            radius,
            r.rules.search_ground_mm.max(0.0),
            false,
        )
    };
    let max_bend = on_model
        .as_ref()
        .map_or(reach.sideways_mm, |(gap, _)| reach.sideways_mm.min(*gap));
    let mut bent = None;
    let out_step = profile.shaft_mm.max(0.1);
    let mut k = out_step;
    'out: while k <= max_bend {
        let d = k;
        k += out_step;

        for dir in 0..16 {
            let a = dir as f64 / 16.0 * std::f64::consts::TAU;
            let bend = [
                tip_base[0] + d * a.cos(),
                tip_base[1] + d * a.sin(),
                tip_base[2] - d,
            ];
            if bend[2] < floor + HANG_ABOVE_BASE_MM {
                continue;
            }
            let foot = [bend[0], bend[1], r.top];
            if r.clear(tip_base, bend, radius, 0.0, &[]) && r.clear(bend, foot, radius, 0.0, &[]) {
                bent = Some((d, made(vec![tip_base, bend, foot], End::Plate)));
                break 'out;
            }
        }
    }
    match (bent, on_model) {
        (Some((d, trunk)), Some((gap, stick))) => {
            return Ok(if d <= gap { trunk } else { stick });
        }
        (Some((_, trunk)), None) => return Ok(trunk),
        (None, Some((_, stick))) => return Ok(stick),
        (None, None) => {}
    }
    // 6. The model farther below than the preset searches, when nothing
    // else holds the tip: a long stick onto it beats an island left
    // unsupported (and the tips round it hang from it).
    if !r.rules.plate_only
        && let Some((_, stick)) = stand_on_model(
            r,
            contact,
            profile,
            tip_base,
            radius,
            FARTHEST_GROUND_MM,
            false,
        )
    {
        return Ok(stick);
    }
    // 7. In a crevice, the model close below: a short stick straight down
    // from the contact, its cones shortened to fit.
    if !r.rules.plate_only {
        *crevice_tried = true;
        if let Some(stick) = crevice_stick(r, contact, profile) {
            return Ok(stick);
        }
    }
    Err(Why::NoWay)
}

/// How far a link from a tip to the support it hangs from may reach: what
/// its strength allows sideways, and what its stiffness allows in length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HangReach {
    pub sideways_mm: f64,
    pub length_mm: f64,
}

/// The reach of a link of `profile`'s shaft carrying a tip whose zone puts
/// tips `spacing_mm` apart, its tip's base `own_height_mm` over the top of the
/// base a trunk of its own would stand on.
///
/// Strength: the tip carries the peel of the square its spacing leaves it
/// ([`crate::forces::PEEL_N_PER_MM2`], plus its sideways share
/// [`crate::forces::SIDEWAYS`]); the link bends under it as a cantilever
/// from its join, and across its sideways reach stays within half the
/// resin's strength (section modulus π d³ / 32). For a Miniatures overhang
/// tip (1.8 mm apart, about 0.05 N) on a 1.1 mm shaft that is about 20 mm.
///
/// Stiffness: the link is never softer sideways than the tip's own trunk
/// would be ([`link_holds`]); both are cantilevers of the same shaft, and
/// the support hung from only adds to the link's give, so the link is never
/// longer than the trunk: the tip's height.
pub fn hang_reach(profile: &Profile, spacing_mm: f64, own_height_mm: f64) -> HangReach {
    use crate::forces::{PEEL_N_PER_MM2, SIDEWAYS, STRENGTH_MPA};
    let d = profile.shaft_mm.max(1e-3);
    let length = own_height_mm.clamp(0.0, LINK_LONGEST_MM);
    let force = spacing_mm * spacing_mm * PEEL_N_PER_MM2 * (1.0 + SIDEWAYS);
    if force.is_nan() || force <= 0.0 {
        return HangReach {
            sideways_mm: LINK_LONGEST_MM,
            length_mm: length,
        };
    }
    let modulus = std::f64::consts::PI * d.powi(3) / 32.0;
    let sideways = STRENGTH_MPA / LINK_SAFETY * modulus / force;
    HangReach {
        sideways_mm: sideways.min(LINK_LONGEST_MM),
        length_mm: length,
    }
}

/// How far a column `length_mm` long and `d_mm` wide, fixed at its foot and
/// free at its top, moves sideways per newton at its top (mm/N): L³ / 3 E I
/// for green resin.
///
/// A tip is a free top while its own first layer prints: the tips round it
/// that would tie it to the rest of the model print later (an island starts
/// on its own), and so do the tips of the support it hangs from, which are
/// higher (tips are routed from the highest down). So both ways down are
/// cantilevers then, and that is when the tip's island peels on it alone.
pub fn compliance(length_mm: f64, d_mm: f64) -> f64 {
    let l = length_mm.max(0.0);
    let inertia = std::f64::consts::PI * d_mm.max(1e-3).powi(4) / 64.0;
    l.powi(3) / (3.0 * bread_structure::Material::GREEN_RESIN.e_mpa * inertia)
}

/// Whether a link `link_mm` long of a shaft `d_mm` wide, hung where the
/// support below it gives `host` mm/N, leaves the tip no softer sideways
/// than its own trunk, which gives `own` mm/N. In series the two give add
/// up; cubes add up to less than the cube of the sum, so a link hung from
/// high on a support beats a trunk of the whole height, and a long
/// diagonal hung low does not. `host` counts the pull of every tip already
/// on that support with this one's (see `HostAt`): a pillar many tips hang
/// from sways under all of them, so the next tip near it hangs lower on it,
/// or stands on a pillar of its own.
pub fn link_holds(link_mm: f64, d_mm: f64, host: f64, own: f64) -> bool {
    compliance(link_mm, d_mm) + host <= own * (1.0 + 1e-9)
}

/// How much of a support's path, at its lower end, is held rather than a
/// free column (mm): its base and the cone on it, for one standing on the
/// plate.
fn hold_of(s: &Support) -> f64 {
    match s.end {
        End::Plate => s.profile.base_thickness_mm + s.profile.join_cone_mm,
        _ => 0.0,
    }
}

/// Where `host` is held: the length of its path at the lower end that is
/// not a free column, and the give of what it hangs from at its join (mm/N;
/// none for the plate or the model).
fn held_at(
    set: &SupportSet,
    host: &Support,
    braced_run_for: &dyn Fn(&Support) -> f64,
) -> (f64, f64) {
    (hold_of(host), inherited_give(set, host, braced_run_for))
}

/// The give at the join of a support hung from another (mm/N): that one's
/// column below the join, and what it hangs from in turn.
fn inherited_give(set: &SupportSet, s: &Support, braced_run_for: &dyn Fn(&Support) -> f64) -> f64 {
    let mut give = 0.0;
    let mut at = s;
    // A chain of links ends on a support that stands; 64 is far past any.
    for _ in 0..64 {
        let End::Hung { from } = at.end else { break };
        let Some(next) = set.get(from) else { break };
        let join = *at.path.last().expect("a path");
        let (along, _) = next.nearest_along(join);
        let col = (next.path_length() - along - hold_of(next)).min(braced_run_for(next));
        give += compliance(col, next.profile.shaft_mm);
        at = next;
    }
    give
}

/// The support hung from, at a segment of its path: what of its path runs
/// below the segment's lower end, what its own hold gives, and how many
/// tips pull on it.
#[derive(Debug, Clone, Copy)]
struct HostAt {
    end: P3,
    beyond_mm: f64,
    shaft_mm: f64,
    inherited: f64,
    /// The tips on the host's tree that pull on it while this one's first
    /// layer peels, this one with them.
    sharing: f64,
    /// Maximum unbraced column run for a braced plate pillar (`INFINITY` when
    /// unbraced).
    braced_run_mm: f64,
}

impl HostAt {
    /// How far the host moves sideways at `p` on the segment, per newton of
    /// this tip's pull, with the pull of the others on it.
    fn give(&self, p: P3) -> f64 {
        let col = (distance(p, self.end) + self.beyond_mm).min(self.braced_run_mm);
        self.sharing * (self.inherited + compliance(col, self.shaft_mm))
    }
}

/// The spacing of the zone a tip of `profile` placed for `contact` stands
/// in: what share of the peel it carries. A tip by hand takes the
/// overhang's.
pub fn zone_spacing(rules: &Rules, contact: &Contact, profile: &Profile) -> f64 {
    use crate::model::Origin;
    let by_profile = |i: usize| rules.profiles.get(i) == Some(profile);
    let overhang = rules.overhang.map(|z| z.spacing_mm);
    let found = match contact.origin {
        Origin::Overhang => overhang,
        Origin::Stabilization => rules.stabilization.map(|z| z.spacing_mm),
        Origin::Island(_) => rules
            .island_bands
            .iter()
            .find(|b| by_profile(b.profile))
            .map(|b| b.spacing_mm),
        Origin::IslandReinforcement => rules
            .reinforcement
            .iter()
            .find(|b| by_profile(b.profile))
            .map(|b| b.spacing_mm),
        Origin::Hand => None,
    };
    found
        .or(overhang)
        .or_else(|| rules.island_bands.first().map(|b| b.spacing_mm))
        .unwrap_or(2.0)
}

/// What a link to a host's path must meet.
struct HangAsk {
    tip_base: P3,
    /// The tangent of the steepest lean from vertical it may take.
    lean: f64,
    reach: HangReach,
    /// The lowest a join may be on the host.
    floor: f64,
    /// The give of the tip's own trunk (mm/N), which a link may not pass.
    own: f64,
    /// The link's width.
    link_mm: f64,
    /// The host at the segment looked at.
    host: HostAt,
}

impl HangAsk {
    /// Whether a link from the tip's base to `p` prints on its own and is
    /// within reach.
    fn fits(&self, p: P3) -> bool {
        let e = ON_BOUNDARY_MM;
        let drop = self.tip_base[2] - p[2];
        let side = (self.tip_base[0] - p[0]).hypot(self.tip_base[1] - p[1]);
        drop >= -e
            && side <= self.lean * drop.max(0.0) + e
            && side <= self.reach.sideways_mm + e
            && distance(self.tip_base, p) <= self.reach.length_mm + e
            && p[2] >= self.floor - e
    }

    /// Whether a link from the tip's base to `p` qualifies: it fits, and leaves
    /// the tip no softer than its own trunk.
    fn holds(&self, p: P3) -> bool {
        self.fits(p)
            && link_holds(
                distance(self.tip_base, p),
                self.link_mm,
                self.host.give(p),
                self.own,
            )
    }

    /// Whether any point of the segment `a b` fits.
    fn reaches(&self, a: P3, b: P3) -> bool {
        let v = sub(b, a);
        self.candidates(a, b)
            .into_iter()
            .any(|t| self.fits(add(a, scale(v, t))))
    }

    /// Where on the segment `a b` the qualifying point nearest the tip's base
    /// lies, as a fraction from `a`.
    ///
    /// Every constraint of [`Self::fits`] is a polynomial of at most second
    /// degree along the segment, so the points that fit make intervals
    /// whose ends are roots of those polynomials (or the segment's ends);
    /// the distance is convex along it, so the nearest fitting point is the
    /// nearest point overall when that one fits, or one of those ends. The
    /// stiffness is checked there; where it fails, the caller walks the
    /// segment.
    fn best_on(&self, a: P3, b: P3) -> Option<f64> {
        let v = sub(b, a);
        self.candidates(a, b)
            .into_iter()
            .filter(|&t| self.holds(add(a, scale(v, t))))
            .map(|t| (distance(self.tip_base, add(a, scale(v, t))), t))
            .min_by(|x, y| x.0.total_cmp(&y.0).then(x.1.total_cmp(&y.1)))
            .map(|(_, t)| t)
    }

    /// The fractions along `a b` where a constraint of [`Self::fits`] is met
    /// exactly, with the segment's ends and its point nearest the tip's base.
    fn candidates(&self, a: P3, b: P3) -> Vec<f64> {
        let v = sub(b, a);
        let u = sub(self.tip_base, a);
        let vv = dot(v, v);
        let mut ts: Vec<f64> = vec![0.0, 1.0];
        if vv > 1e-18 {
            ts.push((dot(u, v) / vv).clamp(0.0, 1.0));
            // The horizontal distance squared: ah t² + bh t + ch.
            let ah = v[0] * v[0] + v[1] * v[1];
            let bh = -2.0 * (u[0] * v[0] + u[1] * v[1]);
            let ch = u[0] * u[0] + u[1] * u[1];
            // The lean: h² = k² drop², the drop being u_z - t v_z.
            let k2 = self.lean * self.lean;
            roots(
                ah - k2 * v[2] * v[2],
                bh + 2.0 * k2 * u[2] * v[2],
                ch - k2 * u[2] * u[2],
                &mut ts,
            );
            // No drop left, and the floor.
            roots(0.0, -v[2], u[2], &mut ts);
            roots(0.0, v[2], a[2] - self.floor, &mut ts);
            // The sideways reach, and the length.
            let s = self.reach.sideways_mm;
            roots(ah, bh, ch - s * s, &mut ts);
            let l = self.reach.length_mm;
            roots(vv, -2.0 * dot(u, v), dot(u, u) - l * l, &mut ts);
        }
        ts.retain(|t| (0.0..=1.0).contains(t));
        ts
    }
}

/// Pushes the real roots of `a t² + b t + c` onto `out`.
fn roots(a: f64, b: f64, c: f64, out: &mut Vec<f64>) {
    if a.abs() < 1e-15 {
        if b.abs() > 1e-15 {
            out.push(-c / b);
        }
        return;
    }
    let disc = b * b - 4.0 * a * c;
    if disc < 0.0 {
        return;
    }
    let r = disc.sqrt();
    out.push((-b - r) / (2.0 * a));
    out.push((-b + r) / (2.0 * a));
}
