/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! Points, boxes and indexed triangle meshes, in millimetres.

use std::ops::{Add, Mul, Neg, Sub};

/// A point or a direction.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

impl Vec3 {
    pub const ZERO: Vec3 = Vec3::new(0.0, 0.0, 0.0);

    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    pub fn to_array(self) -> [f32; 3] {
        [self.x, self.y, self.z]
    }

    // Called as methods all through the engine and its callers, which
    // would each need the operator trait in scope.
    #[allow(clippy::should_implement_trait)]
    pub fn add(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x + o.x, self.y + o.y, self.z + o.z)
    }

    // Called as methods all through the engine and its callers, which
    // would each need the operator trait in scope.
    #[allow(clippy::should_implement_trait)]
    pub fn sub(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }

    pub fn scale(self, s: f32) -> Vec3 {
        Vec3::new(self.x * s, self.y * s, self.z * s)
    }

    pub fn dot(self, o: Vec3) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }

    pub fn cross(self, o: Vec3) -> Vec3 {
        Vec3::new(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }

    pub fn length(self) -> f32 {
        self.dot(self).sqrt()
    }

    /// The smaller of each coordinate.
    pub fn min(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x.min(o.x), self.y.min(o.y), self.z.min(o.z))
    }

    /// The larger of each coordinate.
    pub fn max(self, o: Vec3) -> Vec3 {
        Vec3::new(self.x.max(o.x), self.y.max(o.y), self.z.max(o.z))
    }

    /// Whether every coordinate is a number.
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }

    /// The same direction, one long; `None` for a vector too short to have
    /// a direction or one that is not finite.
    pub fn normalized(self) -> Option<Vec3> {
        let len = self.length();
        (len.is_finite() && len > 1e-12).then(|| self.scale(1.0 / len))
    }

    /// Two unit vectors square to `self` and to each other, `(u, v, self)`
    /// turning the right way (`u × v` along `self`).
    ///
    /// `u` is the direction of `REFERENCE × self`, so the pair is the same for
    /// the same vector every time and turns smoothly as `self` turns, except
    /// where `self` lies along `REFERENCE` (two directions no drain or strut
    /// ever points in on purpose: they are not along any axis or diagonal of
    /// the plate). Right there a second, equally odd reference takes over.
    pub fn frame(self) -> (Vec3, Vec3) {
        /// A direction off every axis and diagonal: (1, −2, 3) / √14.
        const REFERENCE: Vec3 = Vec3::new(0.267_261_24, -0.534_522_5, 0.801_783_7);
        /// The stand-in when `self` lies along `REFERENCE`: (−3, 1, 2) / √14.
        const SECOND: Vec3 = Vec3::new(-0.801_783_7, 0.267_261_24, 0.534_522_5);
        let n = self.normalized().unwrap_or(Vec3::new(0.0, 0.0, 1.0));
        let across = REFERENCE.cross(n);
        let across = if across.length() > 1e-4 {
            across
        } else {
            SECOND.cross(n)
        };
        let u = across.normalized().unwrap_or(Vec3::new(1.0, 0.0, 0.0));
        let v = n.cross(u);
        (u, v)
    }
}

impl Add for Vec3 {
    type Output = Vec3;
    fn add(self, o: Vec3) -> Vec3 {
        Vec3::add(self, o)
    }
}

impl Sub for Vec3 {
    type Output = Vec3;
    fn sub(self, o: Vec3) -> Vec3 {
        Vec3::sub(self, o)
    }
}

impl Mul<f32> for Vec3 {
    type Output = Vec3;
    fn mul(self, s: f32) -> Vec3 {
        self.scale(s)
    }
}

impl Neg for Vec3 {
    type Output = Vec3;
    fn neg(self) -> Vec3 {
        self.scale(-1.0)
    }
}

/// A box along the axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb {
    /// The box round nothing: any point grows it to that point.
    pub fn empty() -> Self {
        Self {
            min: Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY),
            max: Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY),
        }
    }

    /// Grows the box to hold `p`.
    pub fn expand(&mut self, p: Vec3) {
        self.min = self.min.min(p);
        self.max = self.max.max(p);
    }

    pub fn union(&self, other: &Aabb) -> Aabb {
        Aabb {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// The length of the box's diagonal; 0 for an empty box.
    pub fn diagonal(&self) -> f32 {
        let d = self.max.sub(self.min);
        if d.x < 0.0 || d.y < 0.0 || d.z < 0.0 {
            0.0
        } else {
            d.length()
        }
    }

    pub fn center(&self) -> Vec3 {
        self.min.add(self.max).scale(0.5)
    }
}

/// Triangles over shared corners; each triangle's corners turn
/// counter-clockwise seen from the side it faces.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexedMesh {
    pub positions: Vec<Vec3>,
    pub triangles: Vec<[u32; 3]>,
}

impl IndexedMesh {
    pub fn new(positions: Vec<Vec3>, triangles: Vec<[u32; 3]>) -> Self {
        Self {
            positions,
            triangles,
        }
    }

    pub fn vertex_count(&self) -> usize {
        self.positions.len()
    }

    pub fn triangle_count(&self) -> usize {
        self.triangles.len()
    }

    /// The box round every corner.
    pub fn bbox(&self) -> Aabb {
        let mut b = Aabb::empty();
        for &p in &self.positions {
            b.expand(p);
        }
        b
    }

    /// The corners of triangle `face`.
    pub fn corners_of(&self, face: u32) -> [Vec3; 3] {
        self.triangles[face as usize].map(|v| self.positions[v as usize])
    }

    /// The volume the triangles enclose, by the divergence theorem in double
    /// precision: positive for a closed mesh facing out, negative for one
    /// facing in.
    pub fn signed_volume(&self) -> f64 {
        let wide = |v: Vec3| [f64::from(v.x), f64::from(v.y), f64::from(v.z)];
        self.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|v| wide(self.positions[v as usize]));
                (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                    + a[2] * (b[0] * c[1] - b[1] * c[0]))
                    / 6.0
            })
            .sum()
    }

    /// Removes corners no triangle uses, numbering the rest again in their
    /// order.
    pub fn drop_unused_corners(&mut self) {
        let mut number = vec![u32::MAX; self.positions.len()];
        for t in &self.triangles {
            for &v in t {
                number[v as usize] = 0;
            }
        }
        let mut kept = Vec::new();
        for (i, n) in number.iter_mut().enumerate() {
            if *n == 0 {
                *n = kept.len() as u32;
                kept.push(self.positions[i]);
            }
        }
        for t in &mut self.triangles {
            *t = t.map(|v| number[v as usize]);
        }
        self.positions = kept;
    }

    /// `self` followed by `other`, on corners of their own: `other`'s corners
    /// after `self`'s, its triangles numbered past them.
    pub fn joined(&self, other: &IndexedMesh) -> IndexedMesh {
        let offset = self.positions.len() as u32;
        let mut positions = Vec::with_capacity(self.positions.len() + other.positions.len());
        positions.extend_from_slice(&self.positions);
        positions.extend_from_slice(&other.positions);
        let mut triangles = Vec::with_capacity(self.triangles.len() + other.triangles.len());
        triangles.extend_from_slice(&self.triangles);
        triangles.extend(other.triangles.iter().map(|t| t.map(|v| v + offset)));
        IndexedMesh {
            positions,
            triangles,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_square_turns_the_right_way_and_repeats() {
        for n in [
            Vec3::new(0.0, 0.0, -1.0),
            Vec3::new(0.0, 0.0, 1.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.3, -0.2, 0.9),
            Vec3::new(0.267_261_24, -0.534_522_5, 0.801_783_7),
            Vec3::new(-0.267_261_24, 0.534_522_5, -0.801_783_7),
        ] {
            let n = n.normalized().unwrap();
            let (u, v) = n.frame();
            assert!((u.length() - 1.0).abs() < 1e-5 && (v.length() - 1.0).abs() < 1e-5);
            assert!(u.dot(v).abs() < 1e-5 && u.dot(n).abs() < 1e-5 && v.dot(n).abs() < 1e-5);
            assert!(u.cross(v).dot(n) > 0.999);
            assert_eq!(n.frame(), (u, v));
        }
        // Close directions give close frames.
        let (a, _) = Vec3::new(0.0, 0.0, -1.0).frame();
        let (b, _) = Vec3::new(1e-4, 0.0, -1.0).normalized().unwrap().frame();
        assert!(a.sub(b).length() < 1e-3);
    }

    #[test]
    fn joined_appends_and_volume_reads_the_facing() {
        let tet = IndexedMesh::new(
            vec![
                Vec3::ZERO,
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
            ],
            vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
        );
        assert!((tet.signed_volume() - 1.0 / 6.0).abs() < 1e-12);
        let two = tet.joined(&tet);
        assert_eq!(two.vertex_count(), 8);
        assert_eq!(two.triangles[4], [4, 6, 5]);
        let mut sparse = IndexedMesh::new(
            vec![Vec3::ZERO, Vec3::new(9.0, 9.0, 9.0)]
                .into_iter()
                .chain(tet.positions.iter().copied())
                .collect(),
            tet.triangles.iter().map(|t| t.map(|v| v + 2)).collect(),
        );
        sparse.drop_unused_corners();
        assert_eq!(sparse, tet);
    }
}
