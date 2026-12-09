/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Closed solids, appended to one list of vertices and faces. Each solid
//! stands alone, its faces wound outward; solids that overlap stay apart, and
//! the slicer takes their union.

use sc_mesh_core::{IndexedTriangle, Vertex};

use crate::vec3::{P3, add, frame, scale, unit};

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
        if rings.is_empty() || rings.iter().any(|&(t, r)| !(r > 0.0 && t.is_finite())) {
            return;
        }
        let mut all: Vec<(f64, f64)> = Vec::new();
        let ball = |(t, r): (f64, f64), sign: f64| {
            (1..HALF_BALL_RINGS)
                .map(move |k| {
                    let phi = k as f64 / HALF_BALL_RINGS as f64 * std::f64::consts::FRAC_PI_2;
                    (t + sign * r * phi.sin(), r * phi.cos())
                })
                .collect::<Vec<_>>()
        };
        if start == Cap::Round {
            all.extend(ball(rings[0], -1.0).into_iter().rev());
        }
        all.extend_from_slice(rings);
        if end == Cap::Round {
            all.extend(ball(*rings.last().expect("not empty"), 1.0));
        }
        let (u, v) = frame(axis);
        let at = |t: f64| add(origin, scale(axis, t));
        let first = self.vertices.len() as u32;
        for &(t, r) in &all {
            for i in 0..SIDES {
                let theta = i as f64 / SIDES as f64 * std::f64::consts::TAU;
                let radial = add(scale(u, theta.cos()), scale(v, theta.sin()));
                self.vertex(add(at(t), scale(radial, r)));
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
        let pole_t = |(t, r): (f64, f64), cap: Cap, sign: f64| match cap {
            Cap::Flat => t,
            Cap::Round => t + sign * r,
        };
        let low = self.vertex(at(pole_t(rings[0], start, -1.0)));
        let high = self.vertex(at(pole_t(*rings.last().expect("not empty"), end, 1.0)));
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

    /// A solid through `rings` in turn, each a convex polygon
    /// (counter-clockwise) at its height, all with as many points, point `i`
    /// of one joined to point `i` of the next; the first ring is closed
    /// facing down and the last facing up. Nothing is added for fewer than 2
    /// rings or rings that do not match.
    pub fn stack(&mut self, rings: &[(Vec<[f64; 2]>, f64)]) {
        let Some(count) = rings.first().map(|(r, _)| r.len()) else {
            return;
        };
        if rings.len() < 2 || count < 3 || rings.iter().any(|(r, _)| r.len() != count) {
            return;
        }
        let first = self.vertices.len() as u32;
        for (ring, z) in rings {
            for p in ring {
                self.vertex([p[0], p[1], *z]);
            }
        }
        let at = |j: usize, i: usize| first + (j * count + i % count) as u32;
        for j in 0..rings.len() - 1 {
            for i in 0..count {
                let (a, b) = (at(j, i), at(j, i + 1));
                let (c, d) = (at(j + 1, i + 1), at(j + 1, i));
                self.face(a, b, c);
                self.face(a, c, d);
            }
        }
        let centre = |ring: &[[f64; 2]]| {
            let n = ring.len() as f64;
            let (x, y) = ring
                .iter()
                .fold((0.0, 0.0), |(x, y), p| (x + p[0], y + p[1]));
            [x / n, y / n]
        };
        let (low_ring, low_z) = &rings[0];
        let c = centre(low_ring);
        let low = self.vertex([c[0], c[1], *low_z]);
        let last = rings.len() - 1;
        let (high_ring, high_z) = &rings[last];
        let c = centre(high_ring);
        let high = self.vertex([c[0], c[1], *high_z]);
        for i in 0..count {
            self.face(low, at(0, i + 1), at(0, i));
            self.face(high, at(last, i), at(last, i + 1));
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
