/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Closed solids, appended to one list of vertices and faces. Each solid
//! stands alone, its faces wound outward; solids that overlap stay apart, and
//! the slicer takes their union.

use sc_mesh_core::{IndexedTriangle, Vertex};

use crate::vec3::{P3, add, cross, dot, frame, scale, unit};

/// Sides of every round piece (#503: 12 keeps a support's section within 4 %
/// of its circle's).
pub const SIDES: usize = 12;
/// Rings of a half ball, pole included.
const HALF_BALL_RINGS: usize = 3;

/// How the end of a turned solid is closed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cap {
    /// A flat disk.
    Flat,
    /// A half ball of the end ring's radius, centred on the end ring.
    Round,
}

/// One ring of a [`Builder::tube`]: a circle of `radius` round `centre`, at
/// right angles to `along` (a unit vector), starting at `u` (a unit vector at
/// right angles to `along`) and turning counter-clockwise round `along`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ring {
    pub centre: P3,
    pub along: P3,
    pub u: P3,
    pub radius: f64,
}

/// The cosine and sine of each of the [`SIDES`] corners of a ring.
fn ring_angles() -> &'static [(f64, f64); SIDES] {
    static ANGLES: std::sync::OnceLock<[(f64, f64); SIDES]> = std::sync::OnceLock::new();
    ANGLES.get_or_init(|| {
        std::array::from_fn(|i| {
            let theta = i as f64 / SIDES as f64 * std::f64::consts::TAU;
            (theta.cos(), theta.sin())
        })
    })
}

/// One cross-section of a swept solid: its points from the bottom corner
/// round to the top corner, and whether it joins the next one by a flat wall
/// rather than by bands.
#[derive(Clone, Debug, PartialEq)]
pub struct Station {
    pub profile: Vec<P3>,
    pub wall_to_next: bool,
}

/// Solids, as one list of vertices and faces.
#[derive(Debug, Default)]
pub struct Builder {
    pub vertices: Vec<Vertex>,
    pub faces: Vec<IndexedTriangle>,
}

impl Builder {
    fn vertex(&mut self, p: P3) -> u32 {
        self.vertices
            .push(Vertex::new([p[0] as f32, p[1] as f32, p[2] as f32]));
        (self.vertices.len() - 1) as u32
    }

    fn face(&mut self, a: u32, b: u32, c: u32) {
        self.faces
            .push(IndexedTriangle::from_raw_indices([a, b, c]));
    }

    /// Appends `other`'s solids.
    pub fn append(&mut self, other: Builder) {
        let base = self.vertices.len() as u32;
        self.vertices.extend(other.vertices);
        self.faces.extend(other.faces.into_iter().map(|f| {
            let [a, b, c] = f.vertices.map(|v| u32::from(v) + base);
            IndexedTriangle::from_raw_indices([a, b, c])
        }));
    }

    /// A solid turned round `axis` (a unit vector) from `origin`: each ring
    /// `(t, r)` is a circle of radius `r` at `t` along the axis, `t` rising.
    /// Nothing is added for fewer than 1 ring or a radius that is not
    /// positive.
    pub fn lathe(&mut self, origin: P3, axis: P3, rings: &[(f64, f64)], start: Cap, end: Cap) {
        let (u, _) = frame(axis);
        let rings: Vec<Ring> = rings
            .iter()
            .map(|&(t, radius)| Ring {
                centre: add(origin, scale(axis, t)),
                along: axis,
                u,
                radius,
            })
            .collect();
        self.tube(&rings, start, end);
    }

    /// A solid swept through `rings`, each joined to the next by a band; the
    /// ends closed as `start` and `end` say. Rings run the way their `along`
    /// points, and neighbours have to keep apart (no ring crossing the next
    /// one), or the solid crosses itself. Nothing is added for no ring, or a
    /// radius that is not positive.
    pub fn tube(&mut self, rings: &[Ring], start: Cap, end: Cap) {
        if rings.is_empty()
            || rings
                .iter()
                .any(|r| !(r.radius > 0.0 && r.centre.iter().all(|c| c.is_finite())))
        {
            return;
        }
        let half_ball = |ring: Ring, sign: f64| {
            (1..HALF_BALL_RINGS).map(move |k| {
                let phi = k as f64 / HALF_BALL_RINGS as f64 * std::f64::consts::FRAC_PI_2;
                Ring {
                    centre: add(
                        ring.centre,
                        scale(ring.along, sign * ring.radius * phi.sin()),
                    ),
                    radius: ring.radius * phi.cos(),
                    ..ring
                }
            })
        };
        let first_ring = rings[0];
        let last_ring = *rings.last().expect("not empty");
        let mut all: Vec<Ring> = Vec::with_capacity(rings.len() + 2 * HALF_BALL_RINGS);
        if start == Cap::Round {
            all.extend(
                half_ball(first_ring, -1.0)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev(),
            );
        }
        all.extend_from_slice(rings);
        if end == Cap::Round {
            all.extend(half_ball(last_ring, 1.0));
        }
        let first = self.vertices.len() as u32;
        self.vertices.reserve(all.len() * SIDES + 2);
        self.faces.reserve(all.len() * 2 * SIDES);
        for ring in &all {
            let v = cross(ring.along, ring.u);
            for &(c, s) in ring_angles() {
                let radial = add(scale(ring.u, c), scale(v, s));
                self.vertex(add(ring.centre, scale(radial, ring.radius)));
            }
        }
        let ring = |j: usize, i: usize| first + (j * SIDES + i % SIDES) as u32;
        for j in 0..all.len() - 1 {
            for i in 0..SIDES {
                let (a, b) = (ring(j, i), ring(j, i + 1));
                let (c, d) = (ring(j + 1, i + 1), ring(j + 1, i));
                self.face(a, b, c);
                self.face(a, c, d);
            }
        }
        // The poles: a flat end's centre, or a ball's tip.
        let pole = |r: Ring, cap: Cap, sign: f64| match cap {
            Cap::Flat => r.centre,
            Cap::Round => add(r.centre, scale(r.along, sign * r.radius)),
        };
        let low = self.vertex(pole(first_ring, start, -1.0));
        let high = self.vertex(pole(last_ring, end, 1.0));
        let last = all.len() - 1;
        for i in 0..SIDES {
            self.face(low, ring(0, i + 1), ring(0, i));
            self.face(high, ring(last, i), ring(last, i + 1));
        }
    }

    /// A round rod from `a` to `b`, flat at both ends.
    pub fn rod(&mut self, a: P3, b: P3, radius: f64) {
        let d = crate::vec3::sub(b, a);
        let Some(axis) = unit(d) else {
            return;
        };
        let len = crate::vec3::length(d);
        self.lathe(
            a,
            axis,
            &[(0.0, radius), (len, radius)],
            Cap::Flat,
            Cap::Flat,
        );
    }

    /// A ball.
    pub fn ball(&mut self, centre: P3, radius: f64) {
        self.lathe(
            centre,
            [0.0, 0.0, 1.0],
            &[(0.0, radius)],
            Cap::Round,
            Cap::Round,
        );
    }

    /// A solid swept round a closed loop of `stations`, counter-clockwise
    /// seen from above. Each profile runs from its bottom corner out, up and
    /// back in to its top corner; the bottom cap is the flat polygon through
    /// every first point, facing down, and the top cap the flat polygon
    /// through every last point, facing up. Neighbours are joined point to
    /// point by bands, or, when a station says so, by the flat wall between
    /// its profile and the next one (both in one upright plane). Nothing is
    /// added for fewer than 3 stations, a profile under 2 points, or banded
    /// neighbours of different lengths. Both caps lie level, and a `hole`
    /// (counter-clockwise, inside the top and bottom) goes through them with
    /// an upright wall.
    pub fn sweep(&mut self, stations: &[Station], hole: &[[f64; 2]]) {
        let n = stations.len();
        let fits = n >= 3
            && stations.iter().all(|s| s.profile.len() >= 2)
            && (0..n).all(|c| {
                stations[c].wall_to_next
                    || stations[c].profile.len() == stations[(c + 1) % n].profile.len()
            });
        if !fits {
            return;
        }
        let at: Vec<Vec<u32>> = stations
            .iter()
            .map(|s| s.profile.iter().map(|&p| self.vertex(p)).collect())
            .collect();
        let point = |c: usize, k: usize| stations[c].profile[k];
        for c in 0..n {
            let (this, next) = (&at[c], &at[(c + 1) % n]);
            if stations[c].wall_to_next {
                // Up the next profile and down this one: the band's way round.
                let d = (c + 1) % n;
                let wall: Vec<(u32, P3)> = (0..next.len())
                    .map(|k| (next[k], point(d, k)))
                    .chain((0..this.len()).rev().map(|k| (this[k], point(c, k))))
                    .collect();
                self.flat(&wall);
            } else {
                for k in 0..this.len() - 1 {
                    self.face(this[k], next[k], next[k + 1]);
                    self.face(this[k], next[k + 1], this[k + 1]);
                }
            }
        }
        let bottom: Vec<(u32, P3)> = (0..n).map(|c| (at[c][0], point(c, 0))).collect();
        let top: Vec<(u32, P3)> = (0..n)
            .map(|c| {
                let k = at[c].len() - 1;
                (at[c][k], point(c, k))
            })
            .collect();
        // The hole, upright from the bottom's height to the top's, its wall
        // facing into it.
        let (low_z, high_z) = (bottom[0].1[2], top[0].1[2]);
        let low: Vec<(u32, P3)> = hole
            .iter()
            .map(|q| {
                let p = [q[0], q[1], low_z];
                (self.vertex(p), p)
            })
            .collect();
        let high: Vec<(u32, P3)> = hole
            .iter()
            .map(|q| {
                let p = [q[0], q[1], high_z];
                (self.vertex(p), p)
            })
            .collect();
        for i in 0..low.len() {
            let j = (i + 1) % low.len();
            self.face(low[j].0, low[i].0, high[i].0);
            self.face(low[j].0, high[i].0, high[j].0);
        }
        self.cap(&bottom, &low, false);
        self.cap(&top, &high, true);
    }

    /// The flat level polygon through `outer` (counter-clockwise seen from
    /// above) less `hole`, facing up or down.
    fn cap(&mut self, outer: &[(u32, P3)], hole: &[(u32, P3)], up: bool) {
        let ring: Vec<(u32, P3)> = outer.iter().chain(hole).copied().collect();
        let flat: Vec<f64> = ring.iter().flat_map(|&(_, p)| [p[0], p[1]]).collect();
        let holes: Vec<usize> = if hole.is_empty() {
            Vec::new()
        } else {
            vec![outer.len()]
        };
        let Ok(triangles) = earcutr::earcut(&flat, &holes, 2) else {
            return;
        };
        let (corners, _) = triangles.as_chunks::<3>();
        for t in corners {
            let [a, b, c] = *t;
            let xy = |i: usize| [flat[2 * i], flat[2 * i + 1]];
            let (pa, pb, pc) = (xy(a), xy(b), xy(c));
            let turn = (pb[0] - pa[0]) * (pc[1] - pa[1]) - (pb[1] - pa[1]) * (pc[0] - pa[0]);
            let (a, b, c) = (ring[a].0, ring[b].0, ring[c].0);
            if (turn >= 0.0) == up {
                self.face(a, b, c);
            } else {
                self.face(a, c, b);
            }
        }
    }

    /// The flat polygon through the vertices `ring`, faces wound the way the
    /// ring turns (counter-clockwise seen from the side they face).
    fn flat(&mut self, ring: &[(u32, P3)]) {
        let points: Vec<P3> = ring.iter().map(|&(_, p)| p).collect();
        let ring: Vec<u32> = ring.iter().map(|&(i, _)| i).collect();
        // Newell's normal: the side the ring turns counter-clockwise round.
        let mut normal = [0.0; 3];
        for (k, p) in points.iter().enumerate() {
            let q = points[(k + 1) % points.len()];
            normal[0] += (p[1] - q[1]) * (p[2] + q[2]);
            normal[1] += (p[2] - q[2]) * (p[0] + q[0]);
            normal[2] += (p[0] - q[0]) * (p[1] + q[1]);
        }
        let Some(w) = unit(normal) else {
            return;
        };
        let (u, v) = frame(w);
        let flat: Vec<f64> = points
            .iter()
            .flat_map(|&p| [dot(p, u), dot(p, v)])
            .collect();
        let Ok(triangles) = earcutr::earcut(&flat, &[], 2) else {
            return;
        };
        let (corners, _) = triangles.as_chunks::<3>();
        for t in corners {
            let [a, b, c] = *t;
            let xy = |i: usize| [flat[2 * i], flat[2 * i + 1]];
            let (pa, pb, pc) = (xy(a), xy(b), xy(c));
            let turn = (pb[0] - pa[0]) * (pc[1] - pa[1]) - (pb[1] - pa[1]) * (pc[0] - pa[0]);
            if turn >= 0.0 {
                self.face(ring[a], ring[b], ring[c]);
            } else {
                self.face(ring[a], ring[c], ring[b]);
            }
        }
    }

    /// A slab between heights `z0` and `z1` over the polygon `outline`
    /// (counter-clockwise) less its `holes` (clockwise).
    pub fn slab(&mut self, outline: &[[f64; 2]], holes: &[Vec<[f64; 2]>], z0: f64, z1: f64) {
        if outline.len() < 3 || z1 <= z0 {
            return;
        }
        let mut flat: Vec<f64> = Vec::new();
        let mut starts = Vec::new();
        let rings: Vec<&[[f64; 2]]> = std::iter::once(outline)
            .chain(holes.iter().map(Vec::as_slice))
            .collect();
        for (k, ring) in rings.iter().enumerate() {
            if k > 0 {
                starts.push(flat.len() / 2);
            }
            for p in ring.iter() {
                flat.extend_from_slice(p);
            }
        }
        let Ok(triangles) = earcutr::earcut(&flat, &starts, 2) else {
            return;
        };
        let count = flat.len() / 2;
        let base = self.vertices.len() as u32;
        for z in [z0, z1] {
            for i in 0..count {
                self.vertex([flat[2 * i], flat[2 * i + 1], z]);
            }
        }
        let n = count as u32;
        let (corners, _) = triangles.as_chunks::<3>();
        for t in corners {
            let [a, b, c] = t.map(|i| i as u32);
            // earcut winds as the outline does: counter-clockwise up.
            self.face(base + n + a, base + n + b, base + n + c);
            self.face(base + a, base + c, base + b);
        }
        let mut at = 0u32;
        for ring in &rings {
            let len = ring.len() as u32;
            for i in 0..len {
                let (p, q) = (base + at + i, base + at + (i + 1) % len);
                self.face(p, q, q + n);
                self.face(p, q + n, p + n);
            }
            at += len;
        }
    }
}
