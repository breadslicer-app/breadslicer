/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! Rays and distances against a mesh's surface, through a tree of boxes
//! (`bread-geometry`).

use bread_geometry::{Edges, Tree};

use crate::mesh::{IndexedMesh, Vec3};

fn wide(v: Vec3) -> [f64; 3] {
    [f64::from(v.x), f64::from(v.y), f64::from(v.z)]
}

/// A mesh's surface, ready for many questions.
#[derive(Clone, Debug)]
pub struct Surface {
    tree: Tree,
}

impl Surface {
    pub fn new(mesh: &IndexedMesh) -> Self {
        let positions: Vec<[f32; 3]> = mesh.positions.iter().map(|p| p.to_array()).collect();
        Self {
            tree: Tree::new(&positions, &mesh.triangles),
        }
    }

    /// How many triangles the ray from `origin` along `dir` meets, their
    /// edges and corners counted (a ray through an edge two triangles share
    /// meets both).
    pub fn crossings(&self, origin: Vec3, dir: Vec3) -> usize {
        self.tree.crossings(wide(origin), wide(dir), Edges::Closed)
    }

    /// Where the ray from `origin` along `dir` meets each triangle, in units
    /// of `dir`'s length, nearest first. A ray through an edge or a corner
    /// meets every triangle there, so the same distance can repeat and the
    /// ray never slips between two triangles.
    pub fn distances(&self, origin: Vec3, dir: Vec3) -> Vec<f32> {
        self.tree
            .hits(wide(origin), wide(dir), 0.0, f64::INFINITY, Edges::Closed)
            .into_iter()
            .map(|hit| hit.t as f32)
            .collect()
    }

    /// The distance from `p` to the surface, when it is below `max`.
    pub fn nearest(&self, p: Vec3, max: f32) -> Option<f32> {
        self.tree
            .nearest(wide(p), f64::from(max))
            .map(|near| near.distance as f32)
            .filter(|&d| d < max)
    }

    /// Whether `p` lies inside the closed surface.
    pub fn contains(&self, p: Vec3) -> bool {
        self.tree.inside(wide(p))
    }
}
