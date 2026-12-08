//! Geometry shared by Breadslicer's engines.
//!
//! - [`Tree`]: questions asked of a triangle mesh through a tree of boxes:
//!   where rays cross it, its point nearest a point, which of its triangles
//!   lie near a point, and whether a point is inside it. Positions are
//!   stored as given (`f32`); every question is worked in `f64`.
//! - [`edge_defects`], [`edge_pieces`], [`corner_pieces`], [`weld`]: how a
//!   mesh's triangles hang together, and joining corners on top of each
//!   other.
//! - [`squared_distances`]: each cell's exact squared distance to the
//!   nearest marked cell of a box of cells.

mod distances;
mod mesh;
mod tree;
mod triangle;

pub use distances::squared_distances;
pub use mesh::{EdgeDefects, corner_pieces, edge_defects, edge_pieces, weld, without_unused};
pub use tree::{Hit, Near, Tree};
pub use triangle::{Edges, V, nearest_on_triangle, ray_crossing};

#[cfg(test)]
mod tests;
