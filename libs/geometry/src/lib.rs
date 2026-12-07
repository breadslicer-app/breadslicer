//! Questions asked of a triangle mesh, answered through a tree of boxes:
//! where rays cross it, its point nearest a point, which of its triangles
//! lie near a point, and whether a point is inside it.
//!
//! Positions are stored as given (`f32`); every question is worked in
//! `f64`.

mod tree;
mod triangle;

pub use tree::{Hit, Near, Tree};
pub use triangle::{Edges, V, nearest_on_triangle, ray_crossing};

#[cfg(test)]
mod tests;
