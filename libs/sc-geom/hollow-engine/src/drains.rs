/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! Drains: how one is asked for, how deep it goes and whether it opens into
//! the cavity, and the solids cut with it (the channel, the plug, the
//! struts it clears).
//!
//! A drain is measured from the point the person clicked, along its axis
//! into the model. Measuring rays start [`PROBE_START_MM`] outside that
//! point; every distance here is from the clicked point unless it says
//! otherwise. What a drain does is decided by one function,
//! [`check_of`], from one measurement, [`Opening`]: the hover, the hollow
//! and the drill of a hollow from a file all go through it, so they agree
//! to the bit.

use crate::hole::Cutter;
use crate::mesh::Vec3;

/// How far past the depth at which the whole hole has entered the cavity an
/// automatic drain goes (#315): just through the wall.
pub const PAST_WALL_MM: f32 = 0.2;
/// How much narrower across a plug is than its hole (#318): 0.05 mm a side,
/// Damian's default, a press fit that still goes in after curing.
pub const DEFAULT_PLUG_CLEARANCE_MM: f32 = 0.1;
/// Struts within this of a drain's channel go with it (#339).
pub const STRUT_CLEARANCE_MM: f32 = 0.5;
/// How far outside the clicked point, along the axis, a drain's cut starts,
/// in mm.
///
/// The cut must start outside the surface all round the hole, so the hole
/// opens cleanly and leaves no lip: on a sphere of 20 mm a 2.5 mm hole's rim
/// stands 0.16 mm proud of its centre, on a face sloping 30° across the
/// axis a 1.5 mm hole's rim 0.87 mm, and a click lands a hair off the true
/// surface. 1 mm covers those (the usual drains of 1–1.5 mm radius on
/// slopes up to 30–45°) while a cut that sticks out further would nick an
/// arm or a cloak hanging next to the spot.
pub const DEFAULT_OUTSIDE_MM: f32 = 1.0;

/// How far outside the clicked point the measuring rays start, in mm: well
/// above the float noise of a point clicked "on" a surface 100 mm from the
/// origin (about 10⁻⁵ mm), and a quarter of the thinnest wall that matters
/// (1 mm), so the ray never starts past the surface it should cross first.
pub(crate) const PROBE_START_MM: f32 = 0.25;
/// Hits closer than this along one ray are one surface, in mm: a ray through
/// an edge or a corner meets every triangle there at the same distance, give
/// or take float noise (10⁻⁵ mm); the thinnest wall or gap that changes a
/// drain is a fifth of a printer pixel's 0.05 mm or more.
pub(crate) const SAME_SURFACE_MM: f32 = 0.01;
/// How far short of the cavity's far side a drain stops when it would reach
/// it, in mm: inside the 0.09–0.2 mm the far wall must keep clear of the cut
/// (#316), the middle of it.
const FAR_STOP_MM: f32 = 0.15;
/// How far the polygon a hole is cut with may lie inside its circle at the
/// middle of a side (the sagitta), in mm: a tenth of a 0.05 mm printer
/// pixel, so the flats never show.
const HOLE_SAGITTA_MM: f32 = 0.005;
/// The fewest sides of a hole: a small hole stays round enough to be a
/// hole, and its plug turns in it.
const LEAST_HOLE_SIDES: usize = 12;
/// The most sides: a 5 mm hole needs 50 at [`HOLE_SAGITTA_MM`]; past 64 a
/// cut only gets slower, and the sagitta of a 10 mm hole at 64 sides,
/// 0.012 mm, is still under a pixel.
const MOST_HOLE_SIDES: usize = 64;
/// The narrowest a cone's cut gets at its outer end, as a share of its radius
/// at the surface: a cone that widens fast would come to a point (or past
/// it) on its way out.
const LEAST_OUTER_SCALE: f32 = 0.05;

/// How deep a drain goes.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DrainDepth {
    /// Just through the wall into the cavity (#315).
    Auto,
    /// This deep from the clicked point, in mm (#316).
    Set(f32),
}

/// A drain asked for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct DrainSpec {
    /// A point on the outer surface, where it was clicked.
    pub center: [f32; 3],
    /// Into the model; need not be one long.
    pub direction: [f32; 3],
    /// Its radius at the surface, in mm.
    pub radius_mm: f32,
    /// An elliptic hole's second radius; `None` round.
    pub radius_y_mm: Option<f32>,
    pub depth: DrainDepth,
    /// How far outward from `center` the cut starts, in mm.
    pub outside_mm: f32,
    /// A cone's radius at the drain's end (#317); `None` straight.
    pub end_radius_mm: Option<f32>,
    /// A plug this much narrower across (#318); `None` no plug.
    pub plug_clearance_mm: Option<f32>,
}

impl DrainSpec {
    /// A round, straight drain of automatic depth with no plug.
    pub fn new(center: [f32; 3], direction: [f32; 3], radius_mm: f32) -> Self {
        Self {
            center,
            direction,
            radius_mm,
            radius_y_mm: None,
            depth: DrainDepth::Auto,
            outside_mm: DEFAULT_OUTSIDE_MM,
            end_radius_mm: None,
            plug_clearance_mm: None,
        }
    }
}

/// What a drain does.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct DrainCheck {
    /// It reaches the cavity, and is cut; `false`: reported and left uncut.
    pub opens: bool,
    /// How deep it is cut (or would be), from the clicked point.
    pub depth_mm: f32,
    pub depth_was_auto: bool,
    /// A set depth was shortened so it never reaches the cavity's far wall.
    pub stopped_before_far_side: bool,
    /// The sides of the polygon the hole is cut with.
    pub sides: usize,
}

/// A drain's plug (#318).
#[derive(Clone, Debug)]
pub struct Plug {
    /// Which drain, by its index among those asked.
    pub drain: usize,
    /// `None` when it could not be made closed.
    pub mesh: Option<crate::mesh::IndexedMesh>,
}

/// The clicked point and the axis one long, or `None` for a direction with
/// no length or a point that is not one: such a drain never opens (there is
/// no axis to guess).
pub(crate) fn drain_line(spec: &DrainSpec) -> Option<(Vec3, Vec3)> {
    let c = spec.center;
    let center = Vec3::new(c[0], c[1], c[2]);
    let d = spec.direction;
    let axis = Vec3::new(d[0], d[1], d[2]).normalized()?;
    center.finite().then_some((center, axis))
}

/// Whether a drain's sizes make a hole at all.
fn sizes_hold(spec: &DrainSpec) -> bool {
    let positive = |v: f32| v.is_finite() && v > 0.0;
    positive(spec.radius_mm)
        && spec.radius_y_mm.is_none_or(positive)
        && spec.end_radius_mm.is_none_or(positive)
        && spec.outside_mm.is_finite()
        && spec.outside_mm >= 0.0
        && match spec.depth {
            DrainDepth::Auto => true,
            DrainDepth::Set(d) => positive(d),
        }
}

/// The sides of the polygon a drain is cut with: as many as keep its flats
/// within [`HOLE_SAGITTA_MM`] of its widest circle, from
/// [`LEAST_HOLE_SIDES`] to [`MOST_HOLE_SIDES`].
pub fn drain_sides(spec: &DrainSpec) -> usize {
    let widest = [Some(spec.radius_mm), spec.radius_y_mm, spec.end_radius_mm]
        .into_iter()
        .flatten()
        .filter(|r| r.is_finite() && *r > 0.0)
        .fold(0.0f32, f32::max);
    if widest <= HOLE_SAGITTA_MM {
        return LEAST_HOLE_SIDES;
    }
    // r·(1 − cos(π/n)) ≤ s  ⇔  n ≥ π / acos(1 − s/r).
    let n = std::f32::consts::PI / (1.0 - HOLE_SAGITTA_MM / widest).acos();
    (n.ceil() as usize).clamp(LEAST_HOLE_SIDES, MOST_HOLE_SIDES)
}

/// How wide a drain is at depth `t` (negative outside the clicked point), as
/// a share of its size at the surface, for a cut `depth` deep.
fn scale_at(spec: &DrainSpec, depth: f32, t: f32) -> f32 {
    match spec.end_radius_mm {
        Some(end) if depth > 0.0 => 1.0 + (end / spec.radius_mm - 1.0) * t / depth,
        _ => 1.0,
    }
}

/// Where a drain meets the cavity, along its axis and across its hole, in mm
/// from the clicked point.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Opening {
    /// Where the axis enters the cavity.
    pub(crate) wall_in_mm: f32,
    /// Where the axis leaves it again.
    pub(crate) cavity_out_mm: f32,
    /// The least depth at which the whole hole has entered the cavity
    /// (infinite when part of it never does).
    pub(crate) whole_open_mm: f32,
    /// The nearest the cavity's far side comes, across the whole hole.
    pub(crate) far_mm: f32,
}

impl Opening {
    /// The depth of an automatic drain: [`PAST_WALL_MM`] past where the whole
    /// hole is in the cavity, when that keeps [`FAR_STOP_MM`] short of the
    /// far side; otherwise somewhere strictly inside the cavity along the
    /// axis (the overshoot, or half way across, whichever is less).
    pub(crate) fn auto_depth_mm(&self) -> f32 {
        let through = self.whole_open_mm + PAST_WALL_MM;
        if through <= self.deepest_mm() {
            return through;
        }
        let across = self.cavity_out_mm.min(self.far_mm);
        (self.wall_in_mm + PAST_WALL_MM).min(0.5 * (self.wall_in_mm + across))
    }

    /// How deep any part of the cut may go: short of the far side.
    pub(crate) fn deepest_mm(&self) -> f32 {
        self.far_mm.min(self.cavity_out_mm) - FAR_STOP_MM
    }
}

/// The opening of `spec` (axis `axis`, `sides` sides), from where its axis
/// enters and leaves the cavity (`axis_span`) and `probe`, which measures
/// the same along a ray parallel to the axis at an offset across it (`None`
/// when that ray never meets the cavity). All distances `axis_span` and
/// `probe` give are from the start of the measuring rays, [`PROBE_START_MM`]
/// outside the clicked point.
///
/// The hole is measured at its polygon's corners, where it reaches furthest
/// out, at the width it has where it meets the wall: for a cone that width
/// depends on the depth, which depends on the width, so an automatic cone is
/// measured twice, the second time at the depth the first gave.
pub(crate) fn opening_across(
    spec: &DrainSpec,
    axis: Vec3,
    sides: usize,
    axis_span: (f32, f32),
    probe: impl Fn(Vec3) -> Option<(f32, f32)>,
) -> Opening {
    let wall_in = axis_span.0 - PROBE_START_MM;
    let cavity_out = axis_span.1 - PROBE_START_MM;
    let (u, v) = axis.frame();
    let rx = if spec.radius_mm.is_finite() {
        spec.radius_mm
    } else {
        0.0
    };
    let ry = spec.radius_y_mm.unwrap_or(rx);
    let measure = |scale: f32| -> (f32, f32) {
        let (mut whole, mut far) = (wall_in, cavity_out);
        for k in 0..sides.max(3) {
            let a = std::f64::consts::TAU * k as f64 / sides.max(3) as f64;
            let offset = u
                .scale(rx * scale * a.cos() as f32)
                .add(v.scale(ry * scale * a.sin() as f32));
            match probe(offset) {
                Some((enter, leave)) => {
                    whole = whole.max(enter - PROBE_START_MM);
                    far = far.min(leave - PROBE_START_MM);
                }
                None => whole = f32::INFINITY,
            }
        }
        (whole, far)
    };
    let cone = spec.end_radius_mm.is_some();
    let (mut whole, mut far) = match spec.depth {
        DrainDepth::Set(d) => measure(scale_at(spec, d, wall_in)),
        DrainDepth::Auto => measure(scale_at(spec, wall_in + PAST_WALL_MM, wall_in)),
    };
    if cone && spec.depth == DrainDepth::Auto && whole.is_finite() {
        let again = measure(scale_at(spec, whole + PAST_WALL_MM, whole));
        whole = again.0;
        far = again.1;
    }
    Opening {
        wall_in_mm: wall_in,
        cavity_out_mm: cavity_out,
        whole_open_mm: whole,
        far_mm: far,
    }
}

/// What `spec` does, given where it meets the cavity (`None`: its axis never
/// reaches one through the solid).
pub(crate) fn check_of(spec: &DrainSpec, opening: Option<Opening>, sides: usize) -> DrainCheck {
    let auto = spec.depth == DrainDepth::Auto;
    let shut = |depth: f32| DrainCheck {
        opens: false,
        depth_mm: depth,
        depth_was_auto: auto,
        stopped_before_far_side: false,
        sides,
    };
    let asked = match spec.depth {
        DrainDepth::Auto => 0.0,
        DrainDepth::Set(d) => d,
    };
    let Some(opening) = opening.filter(|_| sizes_hold(spec)) else {
        return shut(asked);
    };
    let (depth, stopped) = match spec.depth {
        DrainDepth::Auto => (opening.auto_depth_mm(), false),
        DrainDepth::Set(d) if d > opening.deepest_mm() => (opening.deepest_mm(), true),
        DrainDepth::Set(d) => (d, false),
    };
    if !(depth.is_finite() && depth > opening.wall_in_mm && opening.wall_in_mm >= 0.0) {
        return shut(asked);
    }
    DrainCheck {
        opens: true,
        depth_mm: depth,
        depth_was_auto: auto,
        stopped_before_far_side: stopped,
        sides,
    }
}

/// A frustum along the drain's axis from `from` to `to` (depths), its radii
/// the drain's at each depth plus `grow`.
fn frustum(spec: &DrainSpec, check: &DrainCheck, from: f32, to: f32, grow: f32) -> Cutter {
    let (center, axis) = drain_line(spec).unwrap_or((Vec3::ZERO, Vec3::new(0.0, 0.0, -1.0)));
    let depth = check.depth_mm;
    let ry = spec.radius_y_mm.unwrap_or(spec.radius_mm);
    let near = scale_at(spec, depth, from).max(LEAST_OUTER_SCALE);
    let far = scale_at(spec, depth, to).max(LEAST_OUTER_SCALE);
    let start = [spec.radius_mm * near + grow, ry * near + grow].map(|r| r.max(1e-3));
    let end = (spec.radius_mm * far + grow).max(1e-3);
    Cutter::frustum(
        center.add(axis.scale(from)),
        axis,
        start,
        end / start[0],
        to - from,
        check.sides,
        0.0,
    )
}

/// The solid a drain cuts out of the model.
pub(crate) fn channel_cutter(spec: &DrainSpec, check: &DrainCheck) -> Cutter {
    frustum(spec, check, -spec.outside_mm, check.depth_mm, 0.0)
}

/// The channel narrowed by `clearance / 2` all round at every depth: what
/// the plug is cut to.
pub(crate) fn plug_cutter(spec: &DrainSpec, check: &DrainCheck, clearance: f32) -> Cutter {
    let shrink = if clearance.is_finite() {
        0.5 * clearance
    } else {
        0.0
    };
    frustum(spec, check, -spec.outside_mm, check.depth_mm, -shrink)
}

/// The region whose struts a drain takes away (#339): the channel grown by
/// [`STRUT_CLEARANCE_MM`] all round and at its end.
pub(crate) fn strut_cutter(spec: &DrainSpec, check: &DrainCheck) -> Cutter {
    frustum(
        spec,
        check,
        -spec.outside_mm,
        check.depth_mm + STRUT_CLEARANCE_MM,
        STRUT_CLEARANCE_MM,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hole_has_more_sides_as_it_grows_within_the_bounds() {
        let sides = |r: f32| drain_sides(&DrainSpec::new([0.0; 3], [0.0, 0.0, 1.0], r));
        assert_eq!(sides(0.02), LEAST_HOLE_SIDES);
        assert!(sides(1.5) > sides(0.8) && sides(2.5) > sides(1.5));
        assert_eq!(sides(50.0), MOST_HOLE_SIDES);
        for r in [0.5f32, 1.0, 1.5, 2.5] {
            let n = sides(r) as f32;
            let sagitta = r * (1.0 - (std::f32::consts::PI / n).cos());
            assert!(n == MOST_HOLE_SIDES as f32 || sagitta <= HOLE_SAGITTA_MM + 1e-6);
        }
    }

    #[test]
    fn a_drain_with_no_direction_or_size_never_opens() {
        let opening = Some(Opening {
            wall_in_mm: 2.0,
            cavity_out_mm: 30.0,
            whole_open_mm: 2.0,
            far_mm: 30.0,
        });
        let mut spec = DrainSpec::new([0.0; 3], [0.0; 3], 1.0);
        assert!(drain_line(&spec).is_none());
        spec.direction = [f32::NAN, 0.0, 1.0];
        assert!(drain_line(&spec).is_none());
        let mut bad = DrainSpec::new([0.0; 3], [0.0, 0.0, 1.0], 0.0);
        assert!(!check_of(&bad, opening, 12).opens);
        bad.radius_mm = f32::NAN;
        assert!(!check_of(&bad, opening, 12).opens);
        let good = DrainSpec::new([0.0; 3], [0.0, 0.0, 1.0], 1.0);
        assert!(check_of(&good, opening, 12).opens);
    }
}
