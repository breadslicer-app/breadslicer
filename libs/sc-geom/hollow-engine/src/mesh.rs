//! The hollow's geometry types, in millimetres and `f32`: a point or
//! direction ([`Vec3`]), a box ([`Aabb`]) and a mesh of triangles over shared
//! corners ([`IndexedMesh`]). Welding and connectivity come from
//! `bread-geometry`.

use std::ops::{Add, Mul, Neg, Sub};

/// A point or a direction, in millimetres.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

// The drain cut and its tests chain `a.add(b)` and `a.sub(b)` by name.
#[allow(clippy::should_implement_trait)]
impl Vec3 {
    pub const ZERO: Self = Self::new(0.0, 0.0, 0.0);

    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    pub fn to_array(self) -> [f32; 3] {
        [self.x, self.y, self.z]
    }

    fn from_array([x, y, z]: [f32; 3]) -> Self {
        Self { x, y, z }
    }

    fn each(self, other: Self, f: impl Fn(f32, f32) -> f32) -> Self {
        Self::new(f(self.x, other.x), f(self.y, other.y), f(self.z, other.z))
    }

    #[inline]
    pub fn add(self, other: Self) -> Self {
        self.each(other, |a, b| a + b)
    }

    #[inline]
    pub fn sub(self, other: Self) -> Self {
        self.each(other, |a, b| a - b)
    }

    #[inline]
    pub fn scale(self, by: f32) -> Self {
        Self::new(self.x * by, self.y * by, self.z * by)
    }

    #[inline]
    pub fn dot(self, other: Self) -> f32 {
        self.x * other.x + self.y * other.y + self.z * other.z
    }

    #[inline]
    pub fn cross(self, other: Self) -> Self {
        Self::new(
            self.y * other.z - self.z * other.y,
            self.z * other.x - self.x * other.z,
            self.x * other.y - self.y * other.x,
        )
    }

    #[inline]
    pub fn length(self) -> f32 {
        self.dot(self).sqrt()
    }

    /// The smaller of each coordinate.
    #[inline]
    pub fn min(self, other: Self) -> Self {
        self.each(other, f32::min)
    }

    /// The larger of each coordinate.
    #[inline]
    pub fn max(self, other: Self) -> Self {
        self.each(other, f32::max)
    }

    /// Whether no coordinate is infinite or not a number.
    pub fn finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }

    /// The same direction at length 1, or `None` for one too short to tell.
    pub fn normalized(self) -> Option<Self> {
        let length = self.length();
        (length > 1e-6).then(|| self.scale(1.0 / length))
    }

    /// Two unit directions square to this unit axis and to each other, the
    /// same every time for the same axis: the frame round beams and drains
    /// are drawn in. The first lies across the world axis this one is least
    /// along.
    pub fn frame(self) -> (Self, Self) {
        let [ax, ay, az] = [self.x.abs(), self.y.abs(), self.z.abs()];
        let least = if ax <= ay && ax <= az {
            Self::new(1.0, 0.0, 0.0)
        } else if ay <= az {
            Self::new(0.0, 1.0, 0.0)
        } else {
            Self::new(0.0, 0.0, 1.0)
        };
        let u = self
            .cross(least)
            .normalized()
            .unwrap_or(Self::new(1.0, 0.0, 0.0));
        let v = self
            .cross(u)
            .normalized()
            .unwrap_or(Self::new(0.0, 1.0, 0.0));
        (u, v)
    }
}

impl Add for Vec3 {
    type Output = Self;
    fn add(self, other: Self) -> Self {
        Vec3::add(self, other)
    }
}

impl Sub for Vec3 {
    type Output = Self;
    fn sub(self, other: Self) -> Self {
        Vec3::sub(self, other)
    }
}

impl Mul<f32> for Vec3 {
    type Output = Self;
    fn mul(self, by: f32) -> Self {
        self.scale(by)
    }
}

impl Neg for Vec3 {
    type Output = Self;
    fn neg(self) -> Self {
        Self::new(-self.x, -self.y, -self.z)
    }
}

/// A box along the axes; [`Aabb::empty`] holds no point until one grows it.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Aabb {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb {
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

    /// Grows the box to hold `other`.
    pub fn union(&mut self, other: &Aabb) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    /// Corner to corner, 0 while it holds nothing.
    pub fn diag(&self) -> f32 {
        if self.min.x > self.max.x {
            0.0
        } else {
            self.max.sub(self.min).length()
        }
    }

    pub fn center(&self) -> Vec3 {
        self.min.add(self.max).scale(0.5)
    }
}

/// Triangles over shared corners: each of `triangles` names three of
/// `positions`.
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

    /// The box around its corners.
    pub fn bbox(&self) -> Aabb {
        let mut bbox = Aabb::empty();
        for &p in &self.positions {
            bbox.expand(p);
        }
        bbox
    }

    /// The three corners of triangle `face`.
    pub fn tri_positions(&self, face: u32) -> [Vec3; 3] {
        self.triangles[face as usize].map(|i| self.positions[i as usize])
    }

    /// The corners as plain arrays, the way `bread-geometry` takes them.
    pub fn corner_arrays(&self) -> Vec<[f32; 3]> {
        self.positions.iter().map(|p| p.to_array()).collect()
    }

    /// The volume inside, worked in `f64`: positive when the triangles face
    /// outward, negative when inward. By the divergence theorem, the sum
    /// over triangles of the cone each makes with the origin.
    pub fn signed_volume(&self) -> f64 {
        let wide = |p: Vec3| [f64::from(p.x), f64::from(p.y), f64::from(p.z)];
        let six_times: f64 = self
            .triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| wide(self.positions[i as usize]));
                // a · (b × c)
                a[0] * (b[1] * c[2] - b[2] * c[1])
                    + a[1] * (b[2] * c[0] - b[0] * c[2])
                    + a[2] * (b[0] * c[1] - b[1] * c[0])
            })
            .sum();
        six_times / 6.0
    }

    /// Leaves out the corners no triangle uses, keeping the order of the
    /// rest.
    pub fn drop_unused_corners(&mut self) {
        let (kept, triangles) = bread_geometry::without_unused(
            self.corner_arrays(),
            std::mem::take(&mut self.triangles),
        );
        self.positions = kept.into_iter().map(Vec3::from_array).collect();
        self.triangles = triangles;
    }

    /// This mesh with its corners closer than `fraction` of its size (its
    /// box's diagonal, `fraction` kept between 1e-7 and 1e-3) joined, and
    /// without the triangles that leaves with no area.
    pub fn welded(&self, fraction: f32) -> IndexedMesh {
        let within = fraction.clamp(1e-7, 1e-3) * self.bbox().diag().max(1e-6);
        let (positions, triangles) =
            bread_geometry::weld(&self.corner_arrays(), &self.triangles, within);
        IndexedMesh::new(
            positions.into_iter().map(Vec3::from_array).collect(),
            triangles,
        )
    }

    /// This mesh and `other` as one, `other`'s triangles after these.
    pub fn joined(&self, other: &IndexedMesh) -> IndexedMesh {
        let offset = self.positions.len() as u32;
        let mut positions = Vec::with_capacity(self.positions.len() + other.positions.len());
        positions.extend_from_slice(&self.positions);
        positions.extend_from_slice(&other.positions);
        let mut triangles = Vec::with_capacity(self.triangles.len() + other.triangles.len());
        triangles.extend_from_slice(&self.triangles);
        triangles.extend(other.triangles.iter().map(|t| t.map(|i| i + offset)));
        IndexedMesh::new(positions, triangles)
    }
}
