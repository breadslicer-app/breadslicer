//! What the hollow asks of a mesh's surface: where a ray crosses it, how
//! far a point lies from it and whether a point is inside it. Answered by
//! the tree of [`bread_geometry`], which keeps its own copy of the
//! triangles, so a question needs no mesh beside it.

use bread_geometry::{Edges, Tree};

use crate::mesh::{IndexedMesh, Vec3};

/// A mesh's surface, ready for questions.
#[derive(Debug, Clone)]
pub struct Surface {
    tree: Tree,
}

fn wide(v: Vec3) -> [f64; 3] {
    [v.x as f64, v.y as f64, v.z as f64]
}

impl Surface {
    pub fn new(mesh: &IndexedMesh) -> Self {
        let positions: Vec<[f32; 3]> = mesh.positions.iter().map(|p| p.to_array()).collect();
        Self {
            tree: Tree::new(&positions, &mesh.triangles),
        }
    }

    /// How many triangles the ray from `origin` along `dir` meets, edges and
    /// corners included (a ray through a shared edge meets both triangles).
    pub fn crossings(&self, origin: Vec3, dir: Vec3) -> usize {
        self.tree.crossings(wide(origin), wide(dir), Edges::Closed)
    }

    /// How far along `dir` (in its lengths) the ray meets each triangle,
    /// nearest first, with no gaps: a ray through an edge or a corner meets
    /// every triangle there (the same distance can come more than once)
    /// instead of slipping between them.
    pub fn distances(&self, origin: Vec3, dir: Vec3) -> Vec<f32> {
        self.tree
            .hits(wide(origin), wide(dir), 0.0, f64::INFINITY, Edges::Closed)
            .iter()
            .map(|h| h.t as f32)
            .collect()
    }

    /// The distance from `p` to the surface, when it is under `max`.
    pub fn nearest(&self, p: Vec3, max: f32) -> Option<f32> {
        self.tree
            .nearest(wide(p), max as f64)
            .map(|n| n.distance as f32)
    }

    /// Whether `p` lies inside the closed surface.
    pub fn contains(&self, p: Vec3) -> bool {
        self.tree.inside(wide(p))
    }
}
