/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! Struts across the cavity, holding its ceiling and walls (infill).
//!
//! Every strut lies on a straight line of a regular family: upright lines on
//! a square plan grid for [`StrutStyle::Columns`]; for
//! [`StrutStyle::Lattice`], the lines through the points of a lattice along
//! its three edge directions, each climbing at [`LATTICE_CLIMB_DEG`] and
//! turned 120° from the others in plan, so lines of different directions
//! meet at the lattice's points and the struts make one network.
//!
//! Each line is read against the cavity's field (the one its surface was cut
//! from); every stretch of it inside the cavity becomes one strut, a prism of a few sides with flat ends, its
//! own closed shell facing out. A strut is lengthened past the cavity wall
//! at each end into the wall, as far as it can stay [`skin margin`] clear
//! of the outer surface and outside every area kept solid: that end anchors
//! it. A strut with no anchored end must cross one that holds (a lattice
//! point), or it is left out. Nothing is joined or cut: struts overlap one
//! another and the wall, and the slicer fills their union.
//!
//! [`skin margin`]: skin_margin

use rayon::prelude::*;

use crate::control::{Cancelled, Control};
use crate::grid::VoxelGrid;
use crate::hole::Cutter;
use crate::mesh::{Aabb, IndexedMesh, Vec3};
use crate::plan::{KeepArea, StrutStyle};
use crate::shells::{Shells, append, surfaces_cross};
use crate::surface::Surface;

/// How steeply a lattice strut climbs, in degrees from level.
///
/// A strut is printed with nothing under it: each layer of it rests on the
/// one below, shifted sideways by the layer height over the tangent of its
/// climb. At 50° and a 0.05 mm layer that shift is 0.042 mm, under a tenth of
/// the thinnest strut's 0.4 mm width, so every layer stands on the one below
/// and none needs support; level struts would sag between layers. Steeper
/// struts brace the walls less sideways: 50° still gives each strut a
/// horizontal reach of 0.64 of its length.
pub const LATTICE_CLIMB_DEG: f32 = 50.0;

/// The thinnest strut, as a radius in mm: 0.4 mm across, eight pixels of a
/// 0.05 mm screen, survives an alcohol wash and a brush without snapping.
const LEAST_RADIUS_MM: f32 = 0.2;
/// The thickest strut, as a share of the spacing: the gap between two
/// struts is then at least half the spacing (twice a strut's width), wide
/// enough for resin to run out and for washing, and struts never close a
/// pocket between them.
const MOST_RADIUS_OF_SPACING: f32 = 0.25;
/// The spacing range the app offers, in mm; anything outside is brought in.
const SPACING_RANGE_MM: (f32, f32) = (1.0, 30.0);
/// At most this many lines of each direction: a finer spacing over a large
/// cavity is widened until it fits, so the struts stay within the time a
/// preview has (each line is a ray cast and a few nearest-point queries).
const MOST_LINES_PER_DIRECTION: usize = 4000;
/// How far inside its circle a strut's polygon may lie at the middle of a
/// side, in mm: struts are inside the model, so a fifth of a 0.1 mm layer
/// is plenty.
const STRUT_SAGITTA_MM: f32 = 0.02;
/// The fewest and most sides of a strut.
const STRUT_SIDES: (usize, usize) = (6, 12);
/// The shortest stretch of a line inside the cavity made a strut, as a share
/// of its radius: shorter ones only graze a corner of the cavity.
const SHORTEST_RUN_OF_RADIUS: f32 = 2.0;
/// Distinct line positions in the plan, as shares of the spacing: odd
/// fractions, so lines never run along the cavity's vertices, which lie on
/// the grid's edges.
const PHASE: [f32; 3] = [0.381_966, 0.276_393, 0.153_884];

/// How far a strut keeps from the model's outer surface, in mm: half the
/// wall. A strut reaches into the wall to anchor but stops half a wall
/// short of the skin, so it never shows through as a mark or thins the
/// wall to a crack; the struts' radius is capped so their sides keep to it
/// too.
pub(crate) fn skin_margin(wall_mm: f32) -> f32 {
    0.5 * wall_mm
}

/// One strut: a straight prism between two points.
#[derive(Clone, Copy, Debug)]
struct Member {
    from: Vec3,
    to: Vec3,
    anchored: bool,
}

/// What builds the struts of a cavity.
pub(crate) struct Builder<'a> {
    pub(crate) style: StrutStyle,
    pub(crate) spacing_mm: f32,
    pub(crate) radius_mm: f32,
    pub(crate) wall_mm: f32,
    /// The cavity's surface.
    pub(crate) cavity: &'a IndexedMesh,
    /// The cavity's field on `grid`, positive inside it: what its surface
    /// was cut from.
    pub(crate) field: &'a [f32],
    pub(crate) grid: VoxelGrid,
    /// The model's surface.
    pub(crate) source_tree: &'a Surface,
    pub(crate) areas: &'a [KeepArea],
}

impl std::fmt::Debug for Builder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builder")
            .field("style", &self.style)
            .field("spacing_mm", &self.spacing_mm)
            .field("radius_mm", &self.radius_mm)
            .finish()
    }
}

impl Builder<'_> {
    /// The struts, as one mesh of separate shells.
    pub(crate) fn build(&self, ctl: Control<'_>) -> Result<IndexedMesh, Cancelled> {
        let bbox = self.cavity.bbox();
        if self.cavity.triangles.is_empty() || !bbox.min.is_finite() || !bbox.max.is_finite() {
            return Ok(IndexedMesh::default());
        }
        let margin = skin_margin(self.wall_mm);
        let spacing = if self.spacing_mm.is_finite() {
            self.spacing_mm
                .clamp(SPACING_RANGE_MM.0, SPACING_RANGE_MM.1)
        } else {
            SPACING_RANGE_MM.1
        };
        let most_radius = (self.wall_mm - margin).min(MOST_RADIUS_OF_SPACING * spacing);
        if most_radius.is_nan() || most_radius < LEAST_RADIUS_MM {
            return Ok(IndexedMesh::default());
        }
        let radius = if self.radius_mm.is_finite() {
            self.radius_mm.clamp(LEAST_RADIUS_MM, most_radius)
        } else {
            LEAST_RADIUS_MM
        };
        let directions = match self.style {
            StrutStyle::Columns => vec![Vec3::new(0.0, 0.0, 1.0)],
            StrutStyle::Lattice => {
                let climb = LATTICE_CLIMB_DEG.to_radians();
                (0..3)
                    .map(|k| {
                        let turn =
                            std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / 3.0;
                        Vec3::new(
                            climb.cos() * turn.cos(),
                            climb.cos() * turn.sin(),
                            climb.sin(),
                        )
                    })
                    .collect()
            }
        };
        let mut spacing = spacing;
        let mut lines = Self::lines(&bbox, &directions, spacing);
        let most = MOST_LINES_PER_DIRECTION * directions.len();
        if lines.len() > most {
            spacing *= (lines.len() as f32 / most as f32).sqrt() * 1.01;
            lines = Self::lines(&bbox, &directions, spacing);
        }
        ctl.check()?;
        let sides = strut_sides(radius);
        let members: Vec<Member> = lines
            .par_chunks(64)
            .map(|chunk| {
                if ctl.is_cancelled() {
                    return Vec::new();
                }
                chunk
                    .iter()
                    .flat_map(|&line| self.members_on(&bbox, line, (radius, sides, margin)))
                    .collect::<Vec<_>>()
            })
            .flatten()
            .collect();
        ctl.check()?;
        let shells: Vec<IndexedMesh> = members
            .par_iter()
            .map(|m| prism(m.from, m.to, radius, sides))
            .collect();
        let anchored: Vec<bool> = members.iter().map(|m| m.anchored).collect();
        let held = holding(&shells, anchored);
        let mut out = IndexedMesh::default();
        for (shell, held) in shells.iter().zip(held) {
            if held {
                append(&mut out, shell);
            }
        }
        Ok(out)
    }

    /// The lines of each direction over the cavity's box, as a point on each
    /// and its direction, in a fixed order.
    fn lines(bbox: &Aabb, directions: &[Vec3], spacing: f32) -> Vec<(Vec3, Vec3)> {
        let corners: Vec<Vec3> = (0..8)
            .map(|k| {
                Vec3::new(
                    if k & 1 == 0 { bbox.min.x } else { bbox.max.x },
                    if k & 2 == 0 { bbox.min.y } else { bbox.max.y },
                    if k & 4 == 0 { bbox.min.z } else { bbox.max.z },
                )
            })
            .collect();
        let origin = bbox
            .min
            .add(Vec3::new(PHASE[0], PHASE[1], PHASE[2]).scale(spacing));
        let mut out = Vec::new();
        if directions.len() == 1 {
            // Upright: a square plan grid.
            let range = |lo: f32, hi: f32, from: f32| {
                let a = ((lo - from) / spacing).floor() as i64;
                let b = ((hi - from) / spacing).ceil() as i64;
                a..=b
            };
            for j in range(bbox.min.y, bbox.max.y, origin.y) {
                for i in range(bbox.min.x, bbox.max.x, origin.x) {
                    let at = Vec3::new(
                        origin.x + i as f32 * spacing,
                        origin.y + j as f32 * spacing,
                        bbox.min.z,
                    );
                    out.push((at, directions[0]));
                }
            }
            return out;
        }
        // A lattice spanned by the three directions, `spacing` apart along
        // each: a line of direction k through every lattice point, indexed
        // by the point's other two coordinates.
        let basis: Vec<Vec3> = directions.iter().map(|d| d.scale(spacing)).collect();
        let Some(inverse) = invert(basis[0], basis[1], basis[2]) else {
            return out;
        };
        let coords = |p: Vec3| {
            let q = p.sub(origin);
            [inverse[0].dot(q), inverse[1].dot(q), inverse[2].dot(q)]
        };
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for &c in &corners {
            let k = coords(c);
            for a in 0..3 {
                lo[a] = lo[a].min(k[a]);
                hi[a] = hi[a].max(k[a]);
            }
        }
        for (k, &dir) in directions.iter().enumerate() {
            let (a, b) = ((k + 1) % 3, (k + 2) % 3);
            for j in (lo[b].floor() as i64)..=(hi[b].ceil() as i64) {
                for i in (lo[a].floor() as i64)..=(hi[a].ceil() as i64) {
                    let at = origin
                        .add(basis[a].scale(i as f32))
                        .add(basis[b].scale(j as f32));
                    out.push((at, dir));
                }
            }
        }
        out
    }

    /// The cavity's field at `p`, between the cell centres round it taken
    /// linearly along each axis; negative off the grid.
    fn field_at(&self, p: Vec3) -> f32 {
        let g = &self.grid;
        let u = p.sub(g.origin).scale(1.0 / g.cell_mm);
        let (x, y, z) = (u.x - 0.5, u.y - 0.5, u.z - 0.5);
        let (i, j, k) = (x.floor(), y.floor(), z.floor());
        if !(i >= 0.0 && j >= 0.0 && k >= 0.0) {
            return -1.0;
        }
        let (i, j, k) = (i as usize, j as usize, k as usize);
        if i + 1 >= g.dims[0] || j + 1 >= g.dims[1] || k + 1 >= g.dims[2] {
            return -1.0;
        }
        let (fx, fy, fz) = (x - i as f32, y - j as f32, z - k as f32);
        let at = |a: usize, b: usize, c: usize| self.field[g.index(i + a, j + b, k + c)];
        let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let row = |b: usize, c: usize| lerp(at(0, b, c), at(1, b, c), fx);
        lerp(
            lerp(row(0, 0), row(1, 0), fy),
            lerp(row(0, 1), row(1, 1), fy),
            fz,
        )
    }

    /// The stretches of the line `start + t·dir`, `t` from 0 to `length`,
    /// inside the cavity, read from its field every half cell, each end
    /// found to a thousandth of a cell.
    fn runs(&self, start: Vec3, dir: Vec3, length: f32) -> Vec<(f32, f32)> {
        let step = 0.5 * self.grid.cell_mm;
        let n = (length / step).ceil().max(1.0) as usize;
        let at = |t: f32| self.field_at(start.add(dir.scale(t)));
        // Where the field crosses zero between `a` (value `va`) and `b`.
        let crossing = |mut a: f32, mut b: f32, va: f32| {
            for _ in 0..10 {
                let m = 0.5 * (a + b);
                if (at(m) > 0.0) == (va > 0.0) {
                    a = m;
                } else {
                    b = m;
                }
            }
            0.5 * (a + b)
        };
        let mut out = Vec::new();
        let mut open: Option<f32> = None;
        let mut prev = (0.0f32, at(0.0));
        for s in 1..=n {
            let t = length * s as f32 / n as f32;
            let v = at(t);
            if (v > 0.0) != (prev.1 > 0.0) {
                let c = crossing(prev.0, t, prev.1);
                match open.take() {
                    Some(from) => out.push((from, c)),
                    None => open = Some(c),
                }
            }
            prev = (t, v);
        }
        out
    }

    /// The struts on the line through `at` along `dir` (one long).
    fn members_on(
        &self,
        bbox: &Aabb,
        (at, dir): (Vec3, Vec3),
        (radius, sides, margin): (f32, usize, f32),
    ) -> Vec<Member> {
        // The line from before it enters the cavity's box to past it.
        let reach = 0.5 * bbox.diagonal() + self.grid.cell_mm;
        let centre = bbox.center();
        let t_mid = centre.sub(at).dot(dir);
        let start = at.add(dir.scale(t_mid - reach));
        let mut out = Vec::new();
        for (t0, t1) in self.runs(start, dir, 2.0 * reach) {
            if t1 - t0 < SHORTEST_RUN_OF_RADIUS * radius {
                continue;
            }
            let (a, b) = (start.add(dir.scale(t0)), start.add(dir.scale(t1)));
            if !self.clear_of_areas(a, b, radius) {
                continue;
            }
            let back = self.anchor(a, dir.scale(-1.0), radius, sides, margin);
            let on = self.anchor(b, dir, radius, sides, margin);
            out.push(Member {
                from: a.sub(dir.scale(back)),
                to: b.add(dir.scale(on)),
                anchored: back > 0.0 || on > 0.0,
            });
        }
        out
    }

    /// Whether a strut of `radius` from `a` to `b` keeps out of every area
    /// kept solid.
    fn clear_of_areas(&self, a: Vec3, b: Vec3, radius: f32) -> bool {
        if self.areas.is_empty() {
            return true;
        }
        let length = b.sub(a).length();
        let steps = (length / radius.max(0.1)).ceil().max(1.0) as usize;
        (0..=steps).all(|s| {
            let p = a.add(b.sub(a).scale(s as f32 / steps as f32));
            self.areas.iter().all(|area| area.depth_mm(p) <= -radius)
        })
    }

    /// How far past `end` (on the cavity wall) along `out` the strut can go
    /// into the wall: up to a wall's length, its axis and its end's rim
    /// `margin` clear of the outer surface and out of every area. 0 when
    /// not at all.
    fn anchor(&self, end: Vec3, out: Vec3, radius: f32, sides: usize, margin: f32) -> f32 {
        /// Points tried along the way; a wall's length over 8 leaves no gap
        /// a skin could slip through unseen (each is a quarter of the
        /// margin, half a wall).
        const STEPS: usize = 8;
        let longest = self.wall_mm;
        let clear = |p: Vec3, by: f32| {
            self.source_tree.nearest(p, margin).is_none()
                && self.areas.iter().all(|area| area.depth_mm(p) <= -by)
        };
        let mut reach = 0;
        for s in 1..=STEPS {
            if !clear(
                end.add(out.scale(longest * s as f32 / STEPS as f32)),
                radius,
            ) {
                break;
            }
            reach = s;
        }
        let (u, v) = out.frame();
        for s in (1..=reach).rev() {
            let t = longest * s as f32 / STEPS as f32;
            let tip = end.add(out.scale(t));
            let rim = (0..sides).all(|k| {
                let a = std::f32::consts::TAU * k as f32 / sides as f32;
                clear(
                    tip.add(u.scale(radius * a.cos()).add(v.scale(radius * a.sin()))),
                    0.0,
                )
            });
            if rim {
                return t;
            }
        }
        0.0
    }
}

/// The rows of the inverse of the matrix whose columns are `a`, `b`, `c`.
fn invert(a: Vec3, b: Vec3, c: Vec3) -> Option<[Vec3; 3]> {
    let det = a.dot(b.cross(c));
    (det.abs() > 1e-9).then(|| [b.cross(c), c.cross(a), a.cross(b)].map(|r| r.scale(1.0 / det)))
}

/// The sides of a strut of `radius`: as many as keep its flats within
/// [`STRUT_SAGITTA_MM`] of its circle, within [`STRUT_SIDES`].
fn strut_sides(radius: f32) -> usize {
    let n = std::f32::consts::PI / (1.0 - (STRUT_SAGITTA_MM / radius).min(1.0)).acos();
    (n.ceil() as usize).clamp(STRUT_SIDES.0, STRUT_SIDES.1)
}

/// A closed prism of `sides` sides round the segment `from`–`to`, facing out.
fn prism(from: Vec3, to: Vec3, radius: f32, sides: usize) -> IndexedMesh {
    let axis = to.sub(from);
    let (u, v) = axis.frame();
    let ring = |centre: Vec3| -> Vec<Vec3> {
        (0..sides)
            .map(|k| {
                let a = std::f32::consts::TAU * k as f32 / sides as f32;
                centre.add(u.scale(radius * a.cos()).add(v.scale(radius * a.sin())))
            })
            .collect()
    };
    let mut positions = ring(from);
    positions.extend(ring(to));
    let n = sides as u32;
    let mut triangles = Vec::with_capacity(4 * sides);
    for k in 0..n {
        let j = (k + 1) % n;
        triangles.push([k, j, n + j]);
        triangles.push([k, n + j, n + k]);
    }
    for k in 1..n - 1 {
        triangles.push([0, k + 1, k]);
        triangles.push([n, n + k, n + k + 1]);
    }
    IndexedMesh::new(positions, triangles)
}

/// Which of `shells` hold: those `anchored`, and those crossing one that
/// holds, over and over.
fn holding(shells: &[IndexedMesh], anchored: Vec<bool>) -> Vec<bool> {
    let mut held = anchored;
    if held.iter().all(|h| *h) {
        return held;
    }
    let boxes: Vec<_> = shells.iter().map(IndexedMesh::bbox).collect();
    let meet = |a: usize, b: usize| {
        let (p, q) = (&boxes[a], &boxes[b]);
        p.min.x <= q.max.x
            && q.min.x <= p.max.x
            && p.min.y <= q.max.y
            && q.min.y <= p.max.y
            && p.min.z <= q.max.z
            && q.min.z <= p.max.z
    };
    loop {
        let mut changed = false;
        for i in 0..shells.len() {
            if held[i] {
                continue;
            }
            if (0..shells.len())
                .any(|j| held[j] && meet(i, j) && surfaces_cross(&shells[i], &shells[j]))
            {
                held[i] = true;
                changed = true;
            }
        }
        if !changed {
            return held;
        }
    }
}

/// The struts `members` left once drains cut (#339): every strut any of
/// `cutters` reaches goes whole, then every strut left without a hold (into
/// the cavity's `wall`, or across one that holds); the rest stay exactly as
/// they were.
pub(crate) fn remove_reached_struts(
    members: &IndexedMesh,
    cutters: &[(usize, Cutter)],
    (wall, wall_tree): (&IndexedMesh, &Surface),
) -> IndexedMesh {
    if cutters.is_empty() || members.triangles.is_empty() {
        return members.clone();
    }
    let shells = Shells::new(members);
    let refs: Vec<&Cutter> = cutters.iter().map(|(_, c)| c).collect();
    let reached = shells.reached_by(&refs);
    let pieces: Vec<IndexedMesh> = (0..shells.len()).map(|s| shells.piece(s)).collect();
    let wall_box = wall.bbox();
    let anchored: Vec<bool> = pieces
        .par_iter()
        .zip(&reached)
        .map(|(piece, &gone)| {
            !gone
                && piece.positions.iter().any(|&p| {
                    p.x < wall_box.min.x
                        || p.y < wall_box.min.y
                        || p.z < wall_box.min.z
                        || p.x > wall_box.max.x
                        || p.y > wall_box.max.y
                        || p.z > wall_box.max.z
                        || !wall_tree.contains(p)
                })
        })
        .collect();
    // A strut gone holds nothing: it is out of the running.
    let kept: Vec<usize> = (0..pieces.len()).filter(|&s| !reached[s]).collect();
    let kept_pieces: Vec<IndexedMesh> = kept.iter().map(|&s| pieces[s].clone()).collect();
    let held = holding(&kept_pieces, kept.iter().map(|&s| anchored[s]).collect());
    let mut drop = reached;
    for (k, &s) in kept.iter().enumerate() {
        drop[s] = !held[k];
    }
    shells.without(&drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::is_edge_manifold;

    #[test]
    fn a_strut_is_a_closed_prism_facing_out() {
        let p = prism(Vec3::ZERO, Vec3::new(1.0, 2.0, 3.0), 0.5, 8);
        assert!(is_edge_manifold(&p));
        let r: f64 = 0.5;
        let n = 8.0;
        let area = 0.5 * n * r * r * (std::f64::consts::TAU / n).sin();
        let expected = area * 14f64.sqrt();
        assert!(
            (p.signed_volume() - expected).abs() < 1e-4,
            "{}",
            p.signed_volume()
        );
    }

    #[test]
    fn a_thin_strut_has_fewer_sides() {
        assert!(strut_sides(LEAST_RADIUS_MM) < strut_sides(1.0));
        assert_eq!(strut_sides(5.0), STRUT_SIDES.1);
    }
}
