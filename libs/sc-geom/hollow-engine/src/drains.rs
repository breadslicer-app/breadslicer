//! Drains: where one opens into the cavity, how deep it goes, the solids it
//! is cut with (the hole, its plug, the channel it clears through the
//! infill), and the infill members it takes away.

use crate::hole::Cutter;
use crate::mesh::{IndexedMesh, Vec3};
use crate::shells::{Shells, surfaces_cross};
use crate::surface::Surface;

/// How much narrower than its hole a plug is by default, across (#318):
/// 0.05 mm all round.
pub const DEFAULT_PLUG_CLEARANCE_MM: f32 = 0.1;
/// How far out of the surface a drain's cutter starts, so it opens clean.
pub const DRAIN_OUTSIDE_PROTRUSION_MM: f32 = 3.0;
/// How far past the cavity wall an automatic drain goes (#315).
pub const DRAIN_PAST_WALL_MM: f32 = 0.2;
/// How much wider than its drain the channel it clears through the infill
/// is, all round (#339).
pub const DRAIN_INFILL_CLEARANCE_MM: f32 = 0.5;
/// How far short of the cavity's far side a drain stops (#264).
const FAR_SIDE_GAP_MM: f32 = 0.1;
/// The deepest any drain goes.
const DEEPEST_MM: f32 = 120.0;
/// How far out of the surface the rays that measure a drain start.
pub(crate) const DRAIN_RAY_START_MM: f32 = 0.3;
/// Where across the hole its rim is measured, as a part of its radius: just
/// inside the prism's corners.
pub(crate) const DRAIN_RIM_SAMPLE: f32 = 0.99;
/// How much deeper than the axis, per millimetre of radius, a ray across the
/// hole may meet the cavity and still meet the same wall, sloping (up to
/// about 63°): deeper, it meets the cavity beside the hole, behind solid.
pub(crate) const DRAIN_RIM_SLOPE: f32 = 2.0;
/// Crossings along a ray closer than this are one surface: a ray through a
/// shared edge or corner meets every triangle there.
pub(crate) const DRAIN_SAME_SURFACE_MM: f32 = 0.05;

/// How deep a drain goes past the surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrainDepth {
    /// Just through the wall: until the whole hole opens into the cavity,
    /// and [`DRAIN_PAST_WALL_MM`] more, never into the far side (#315).
    Auto,
    /// This many millimetres (#316).
    Mm(f32),
}

/// A drain hole, in the session's frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrainHole {
    /// A point on the outer surface.
    pub center: [f32; 3],
    /// Into the model: the surface's normal, turned round.
    pub direction: [f32; 3],
    pub radius_mm: f32,
    /// The other radius of an oval hole.
    pub radius_y_mm: Option<f32>,
    pub depth: DrainDepth,
    /// How far out of the surface the cutter starts.
    pub outside_mm: f32,
    /// A cone (#317): the radius at the drain's end, the radii above being
    /// at the surface. An oval cone keeps its proportions.
    pub inner_radius_mm: Option<f32>,
    /// Make this drain's plug (#318), narrower than the hole by this much
    /// across.
    pub plug_clearance_mm: Option<f32>,
}

impl DrainHole {
    pub fn new(center: [f32; 3], direction: [f32; 3], radius_mm: f32) -> Self {
        Self {
            center,
            direction,
            radius_mm,
            radius_y_mm: None,
            depth: DrainDepth::Auto,
            outside_mm: DRAIN_OUTSIDE_PROTRUSION_MM,
            inner_radius_mm: None,
            plug_clearance_mm: None,
        }
    }
}

/// What one drain does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrainReport {
    /// How deep past the surface it is cut, or would be if it opened.
    pub depth_mm: f32,
    /// Whether the depth was measured rather than set.
    pub auto_depth: bool,
    /// Whether it opens into the cavity, and so is cut: one that does not
    /// would drain nothing, and could go right through the model.
    pub reaches_cavity: bool,
    /// A set depth that would have run into the cavity's far side, cut
    /// shorter to `depth_mm`.
    pub depth_capped: bool,
    /// Sides of the prism it is cut as.
    pub segments: usize,
}

/// One drain's plug (#318).
#[derive(Debug, Clone)]
pub struct DrainPlug {
    /// Which drain, by its place among the drains given.
    pub drain: usize,
    /// What the hole takes out of the wall, narrower by the clearance, as a
    /// closed mesh where the drain is: its outer end follows the model's
    /// surface, its inner end the cavity's. `None` when it does not close.
    pub mesh: Option<IndexedMesh>,
}

/// A drain's centre and its axis (straight down when it has none).
pub(crate) fn drain_axis(hole: &DrainHole) -> (Vec3, Vec3) {
    let [x, y, z] = hole.direction;
    let axis = Vec3::new(x, y, z)
        .normalized()
        .unwrap_or(Vec3::new(0.0, 0.0, -1.0));
    let [cx, cy, cz] = hole.center;
    (Vec3::new(cx, cy, cz), axis)
}

/// The radii at the surface, never quite nothing.
pub(crate) fn drain_radii(hole: &DrainHole) -> (f32, f32) {
    let rx = hole.radius_mm.max(0.02);
    (rx, hole.radius_y_mm.unwrap_or(hole.radius_mm).max(0.02))
}

/// The radius at the end over the radius at the surface: 1 for a cylinder.
pub(crate) fn drain_taper(hole: &DrainHole) -> f32 {
    match hole.inner_radius_mm {
        Some(inner) => inner.max(0.02) / hole.radius_mm.max(0.02),
        None => 1.0,
    }
}

/// How many sides the prism a drain is cut as has: about one every 0.7 mm
/// round its widest end.
pub(crate) fn drain_segments(hole: &DrainHole) -> usize {
    let (rx, ry) = drain_radii(hole);
    let widest = rx.max(ry) * drain_taper(hole).max(1.0);
    let sides = (std::f32::consts::TAU * widest / 0.7).ceil() as usize;
    sides.clamp(16, 80)
}

/// The radii `t` mm past the surface of a drain `depth` deep, grown by
/// `grow` all round.
fn radii_at(hole: &DrainHole, depth: f32, t: f32, grow: f32) -> [f32; 2] {
    let (rx, ry) = drain_radii(hole);
    let along = 1.0 + (drain_taper(hole) - 1.0) * t / depth.max(1e-3);
    [rx, ry].map(|r| (r * along + grow).max(0.01))
}

/// How far out of the surface the cutter starts: as asked, but closer for a
/// cone widening inward so fast that further out it would be under half as
/// wide as at the surface.
fn start_outside(hole: &DrainHole, depth: f32) -> f32 {
    let asked = hole.outside_mm.max(0.0);
    let widening = drain_taper(hole) - 1.0;
    if widening > 0.0 {
        asked.min(0.5 * depth.max(1e-3) / widening)
    } else {
        asked
    }
}

/// The frustum along the drain from `from` mm past the surface to `to`,
/// with the radii given at each end.
fn along(hole: &DrainHole, sides: usize, from: (f32, [f32; 2]), to: (f32, [f32; 2])) -> Cutter {
    let (centre, axis) = drain_axis(hole);
    Cutter::frustum(
        centre.add(axis.scale(from.0)),
        axis,
        from.1,
        to.1[0] / from.1[0],
        to.0 - from.0,
        sides,
        0.0,
    )
}

/// What the drain cuts out: from outside the surface to its end.
pub(crate) fn drain_cutter(hole: &DrainHole, report: &DrainReport) -> Cutter {
    narrowed_cutter(hole, report, 0.0)
}

/// The drain's plug (#318): its cutter, narrower by half of `clearance`
/// all round.
pub(crate) fn plug_cutter(hole: &DrainHole, report: &DrainReport, clearance: f32) -> Cutter {
    narrowed_cutter(hole, report, 0.5 * clearance.max(0.0))
}

fn narrowed_cutter(hole: &DrainHole, report: &DrainReport, by: f32) -> Cutter {
    let depth = report.depth_mm;
    let out = start_outside(hole, depth);
    along(
        hole,
        report.segments,
        (-out, radii_at(hole, depth, -out, -by)),
        (depth, radii_at(hole, depth, depth, -by)),
    )
}

/// The channel a drain clears through the infill (#339): its cutter wider
/// by [`DRAIN_INFILL_CLEARANCE_MM`] all round, and on past its end into the
/// cavity by the hole's width, so it opens into empty space. A cone that
/// narrows inward keeps its end's width past the end.
pub(crate) fn infill_cutter(hole: &DrainHole, report: &DrainReport) -> Cutter {
    let depth = report.depth_mm;
    let out = start_outside(hole, depth);
    let end = radii_at(hole, depth, depth, 0.0);
    let beyond = depth + 2.0 * end[0].max(end[1]);
    let grow = DRAIN_INFILL_CLEARANCE_MM;
    let far = radii_at(
        hole,
        depth,
        if drain_taper(hole) >= 1.0 {
            beyond
        } else {
            depth
        },
        grow,
    );
    along(
        hole,
        report.segments,
        (-out, radii_at(hole, depth, -out, grow)),
        (beyond, far),
    )
}

/// Where a drain opens into the cavity, in mm along its axis from its
/// centre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DrainOpening {
    /// Where the axis meets the cavity.
    pub(crate) cavity_mm: f32,
    /// Where the axis leaves the cavity again, at its far side.
    pub(crate) cavity_end_mm: f32,
    /// Where the last of the hole's cross-section meets the cavity: past
    /// it, the whole hole is open.
    pub(crate) open_mm: f32,
    /// Where the first of the hole's cross-section meets the far side.
    pub(crate) far_mm: f32,
}

impl DrainOpening {
    /// The least a drain that reaches the cavity goes past its wall: the
    /// asked margin, or half the cavity across when it is thinner.
    fn least(self) -> f32 {
        self.cavity_mm + DRAIN_PAST_WALL_MM.min(0.5 * (self.cavity_end_mm - self.cavity_mm))
    }

    /// The deepest a drain may go (#316): short of the far side, to the
    /// hundredth of a millimetre below.
    pub(crate) fn deepest_mm(self) -> f32 {
        let deepest = (self.far_mm - FAR_SIDE_GAP_MM).max(self.least());
        ((deepest * 100.0).floor() / 100.0).clamp(0.01, DEEPEST_MM)
    }

    /// How deep an automatic drain goes (#315): past where the whole hole
    /// opens by [`DRAIN_PAST_WALL_MM`], short of the far side, to the
    /// hundredth of a millimetre above.
    pub(crate) fn auto_depth_mm(self) -> f32 {
        let depth = (self.open_mm + DRAIN_PAST_WALL_MM)
            .min(self.far_mm - FAR_SIDE_GAP_MM)
            .max(self.least());
        ((depth * 100.0).ceil() / 100.0).clamp(0.01, DEEPEST_MM)
    }
}

/// What a drain does given where it opens (`None`: it does not), a drain
/// that misses being reported `wall_mm` deep.
pub(crate) fn report_of_opening(
    hole: &DrainHole,
    wall_mm: f32,
    opening: Option<DrainOpening>,
    segments: usize,
) -> DrainReport {
    let (depth_mm, auto_depth, depth_capped) = match (hole.depth, opening) {
        (DrainDepth::Mm(mm), opening) => {
            let mm = mm.clamp(0.01, DEEPEST_MM);
            match opening.map(DrainOpening::deepest_mm) {
                Some(deepest) if mm > deepest => (deepest, false, true),
                _ => (mm, false, false),
            }
        }
        (DrainDepth::Auto, Some(opening)) => (opening.auto_depth_mm(), true, false),
        (DrainDepth::Auto, None) => (
            (wall_mm + DRAIN_PAST_WALL_MM).clamp(0.01, DEEPEST_MM),
            true,
            false,
        ),
    };
    DrainReport {
        depth_mm,
        auto_depth,
        reaches_cavity: opening.is_some_and(|o| o.cavity_mm < depth_mm),
        depth_capped,
        segments,
    }
}

/// The crossings along a ray, those closer together than
/// [`DRAIN_SAME_SURFACE_MM`] counted once.
pub(crate) fn distinct(hits: Vec<f32>) -> Vec<f32> {
    let mut out: Vec<f32> = Vec::with_capacity(hits.len());
    for t in hits {
        if out
            .last()
            .is_none_or(|&last| t - last > DRAIN_SAME_SURFACE_MM)
        {
            out.push(t);
        }
    }
    out
}

/// What `hole` does on a model whose surface is `source` and whose cavity
/// wall is `cavity`: a drain opens if its axis stays inside the model until
/// it meets the cavity (an axis that leaves the model and comes back, past
/// an arm or a sealed pocket, would drill through what it crosses).
pub(crate) fn measure(
    hole: &DrainHole,
    wall_mm: f32,
    source: &Surface,
    cavity: &Surface,
) -> DrainReport {
    let sides = drain_segments(hole);
    let (centre, axis) = drain_axis(hole);
    let start = centre.sub(axis.scale(DRAIN_RAY_START_MM));
    // Where a ray started `offset` across the axis enters the cavity and
    // leaves it, counted from the start: every ray starts outside it.
    let span = |offset: Vec3| -> Option<(f32, f32)> {
        let walls = distinct(cavity.distances(start.add(offset), axis));
        let enter = *walls.first()?;
        Some((enter, walls.get(1).copied().unwrap_or(f32::INFINITY)))
    };
    let opening = span(Vec3::ZERO).and_then(|(enter, leave)| {
        let before = distinct(source.distances(start, axis))
            .into_iter()
            .filter(|&t| t < enter - DRAIN_SAME_SURFACE_MM)
            .count();
        (before <= 1).then(|| opening_across(hole, axis, sides, (enter, leave), span))
    });
    report_of_opening(hole, wall_mm, opening, sides)
}

/// The opening of a drain whose axis enters the cavity `enter` and leaves it
/// `leave` past the start, measured across the hole as well: on its rim (at
/// the prism's corners, just inside) and on a ring halfway out, all at the
/// width of its end. A ray across that meets the cavity much deeper than the
/// axis ([`DRAIN_RIM_SLOPE`]) meets it beside the hole and does not count.
pub(crate) fn opening_across(
    hole: &DrainHole,
    axis: Vec3,
    sides: usize,
    (enter, leave): (f32, f32),
    span: impl Fn(Vec3) -> Option<(f32, f32)>,
) -> DrainOpening {
    let (rx, ry) = drain_radii(hole);
    let taper = drain_taper(hole);
    let (rx, ry) = (rx * taper, ry * taper);
    let (u, v) = axis.frame();
    let at = |angle: f32, part: f32| {
        u.scale(angle.cos() * rx * part)
            .add(v.scale(angle.sin() * ry * part))
    };
    let step = std::f32::consts::TAU / sides as f32;
    let rim = (0..sides).map(|i| at(step * i as f32, DRAIN_RIM_SAMPLE));
    let ring = (0..sides / 2).map(|i| at(step * (2 * i) as f32 + 0.5 * step, 0.5));
    let beside = enter + DRAIN_RIM_SLOPE * rx.max(ry);
    let (mut open, mut far) = (enter, leave);
    for (e, l) in rim.chain(ring).filter_map(span) {
        if e <= beside && e < leave {
            open = open.max(e);
            far = far.min(l);
        }
    }
    let from = |t: f32| t - DRAIN_RAY_START_MM;
    DrainOpening {
        cavity_mm: from(enter),
        cavity_end_mm: from(leave),
        open_mm: from(open),
        far_mm: from(far),
    }
}

/// `infill` without every member (a pillar, a strut: one closed piece each)
/// a drain's channel reaches into (#339): the whole member goes, not only
/// the stretch in the channel, which would leave the rest hanging. A member
/// that held on only through members that went goes too: one with no corner
/// in the wall (outside the cavity surface `wall`) that crosses no member
/// that holds. The rest stays as it was.
pub(crate) fn clear_channels(
    infill: &IndexedMesh,
    channels: &[(usize, Cutter)],
    wall: (&IndexedMesh, &Surface),
) -> IndexedMesh {
    let members = Shells::new(infill);
    let cutters: Vec<&Cutter> = channels.iter().map(|(_, c)| c).collect();
    let mut gone = members.reached_by(&cutters);
    if !gone.contains(&true) {
        return infill.clone();
    }
    let in_wall = |p: Vec3| !wall.1.contains(p);
    // The members beside one that went, and nowhere in the wall.
    let first_gone: Vec<usize> = (0..members.len()).filter(|&s| gone[s]).collect();
    let mut loose: Vec<(usize, IndexedMesh)> = (0..members.len())
        .filter(|&s| !gone[s] && first_gone.iter().any(|&g| members.boxes_meet(s, g)))
        .map(|s| (s, members.piece(s)))
        .filter(|(_, piece)| !piece.positions.iter().any(|&p| in_wall(p)))
        .collect();
    // Those that cross a member that holds hold too; again until none does.
    loop {
        let doubtful: Vec<usize> = loose.iter().map(|(s, _)| *s).collect();
        let before = loose.len();
        loose.retain(|(s, piece)| {
            !(0..members.len()).any(|t| {
                t != *s
                    && !gone[t]
                    && !doubtful.contains(&t)
                    && members.boxes_meet(*s, t)
                    && surfaces_cross(piece, &members.piece(t))
            })
        });
        if loose.len() == before {
            break;
        }
    }
    for (s, _) in loose {
        gone[s] = true;
    }
    members.without(&gone)
}
