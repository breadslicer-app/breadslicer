/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The model every stage works on: a lumpy figure about 40 mm tall, one
//! closed surface. Its lobes hang, so there are islands and overhangs to
//! support; its fine waves give the facets something to say at every count.

use std::f64::consts::{PI, TAU};

use sc_mesh_core::{IndexedMesh, IndexedTriangle, Vertex};

/// Height above the plate of the figure's centre, mm: its lowest point ends
/// up about 5 mm up, where the supports of a resin print lift it.
const CENTRE_Z: f64 = 27.0;

/// The figure's radius in the direction `polar` (from the top) and `around`.
fn radius(polar: f64, around: f64) -> f64 {
    // Every wave dies at the poles, where the directions around meet.
    let s = polar.sin();
    let lobes = 0.28 * s.powi(3) * (3.0 * around).cos() * (4.0 * polar).sin();
    let folds = 0.10 * s.powi(2) * (5.0 * around + 6.0 * polar).sin();
    let skin = 0.012 * s.powi(2) * (31.0 * around).sin() * (29.0 * polar).cos();
    18.0 * (1.0 + lobes + folds + skin)
}

/// The figure with about `triangles` triangles, facing outward.
pub(crate) fn figure(triangles: usize) -> IndexedMesh {
    // `rings` bands from pole to pole and twice as many slices: 2 triangles a
    // cell, 1 at the poles, `4 rings (rings - 1)` in all.
    let rings = (((1.0 + (1.0 + triangles as f64).sqrt()) / 2.0).round() as u32).max(8);
    let slices = rings * 2;
    let point = |polar: f64, around: f64| {
        let r = radius(polar, around);
        Vertex::new([
            (r * polar.sin() * around.cos()) as f32,
            (r * polar.sin() * around.sin()) as f32,
            (CENTRE_Z + r * polar.cos()) as f32,
        ])
    };
    let mut vertices = vec![point(0.0, 0.0)];
    for ring in 1..rings {
        let polar = PI * f64::from(ring) / f64::from(rings);
        vertices.extend(
            (0..slices).map(|slice| point(polar, TAU * f64::from(slice) / f64::from(slices))),
        );
    }
    vertices.push(point(PI, 0.0));
    let last = vertices.len() as u32 - 1;
    let at = |ring: u32, slice: u32| 1 + (ring - 1) * slices + slice % slices;
    let mut faces = Vec::new();
    let mut face = |a, b, c| faces.push(IndexedTriangle::from_raw_indices([a, b, c]));
    for slice in 0..slices {
        face(0, at(1, slice), at(1, slice + 1));
        for ring in 1..rings - 1 {
            let (a, b) = (at(ring, slice), at(ring, slice + 1));
            let (c, d) = (at(ring + 1, slice), at(ring + 1, slice + 1));
            face(a, c, d);
            face(a, d, b);
        }
        face(at(rings - 1, slice), last, at(rings - 1, slice + 1));
    }
    IndexedMesh::new(None, vertices, faces)
}

/// The figure as a bad file brings it: a patch wound the wrong way, faces
/// missing here and there, and some faces twice.
pub(crate) fn damaged(mesh: &IndexedMesh) -> IndexedMesh {
    let count = mesh.faces().len();
    let mut faces = Vec::with_capacity(count + count / 900);
    for (i, face) in mesh.faces().iter().enumerate() {
        let [a, b, c] = face.vertices.map(|v| v.get());
        if i % 997 == 0 {
            continue;
        }
        let turned = (count / 3..count / 3 + count / 20).contains(&i);
        let kept = if turned { [a, c, b] } else { [a, b, c] };
        faces.push(IndexedTriangle::from_raw_indices(kept));
        if i % 911 == 0 {
            faces.push(IndexedTriangle::from_raw_indices(kept));
        }
    }
    IndexedMesh::new(None, mesh.vertices().to_vec(), faces)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_figure_is_closed_outward_and_near_the_count_asked() {
        for asked in [2_000, 20_000] {
            let mesh = figure(asked);
            assert!(mesh.is_sliceable(), "{asked}");
            assert!(bread_cut::volume(&mesh) > 0.0, "{asked}: faces outward");
            let got = mesh.faces().len();
            assert!(got.abs_diff(asked) < asked / 20, "{asked}: {got}");
        }
    }

    #[test]
    fn the_damaged_figure_needs_a_repair() {
        assert!(!damaged(&figure(2_000)).is_sliceable());
    }
}
