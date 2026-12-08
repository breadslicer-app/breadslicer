//! How the triangles of an [`IndexedMesh`] hang together: the edge defects
//! the slicer refuses, and the pieces a mesh falls into. Worked out by
//! `bread-geometry`.

pub use bread_geometry::EdgeDefects;

use crate::mesh::IndexedMesh;

/// What keeps `mesh` from being closed and consistently facing.
pub fn edge_defects(mesh: &IndexedMesh) -> EdgeDefects {
    bread_geometry::edge_defects(&mesh.triangles)
}

/// Whether `mesh` is closed and consistently facing.
pub fn is_edge_manifold(mesh: &IndexedMesh) -> bool {
    edge_defects(mesh).is_clean()
}

/// The parts of `mesh` held together by shared edges, as a label per
/// triangle and how many parts; parts touching only at a corner stay apart.
pub fn edge_pieces(mesh: &IndexedMesh) -> (Vec<u32>, usize) {
    bread_geometry::edge_pieces(&mesh.triangles)
}

/// The parts of `mesh` held together by shared corners, as a label per
/// triangle and how many parts.
pub fn corner_pieces(mesh: &IndexedMesh) -> (Vec<u32>, usize) {
    bread_geometry::corner_pieces(mesh.positions.len(), &mesh.triangles)
}
