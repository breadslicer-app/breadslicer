//! Closed shapes for the tests and the benchmarks, and a binary STL reader
//! for the benchmarks on real models.

use std::collections::HashMap;

use crate::mesh::{IndexedMesh, Vec3};

/// A sphere of `radius` round the origin: the twenty triangles of an
/// icosahedron, each cut into four `subdivisions` times, every corner
/// pushed out onto the sphere. Faces outward.
pub fn icosphere(radius: f32, subdivisions: u32) -> IndexedMesh {
    let g = (1.0 + 5.0f32.sqrt()) / 2.0;
    // The icosahedron's corners: three golden rectangles across each other.
    let mut corners: Vec<Vec3> = [
        [-1.0, g, 0.0],
        [1.0, g, 0.0],
        [-1.0, -g, 0.0],
        [1.0, -g, 0.0],
        [0.0, -1.0, g],
        [0.0, 1.0, g],
        [0.0, -1.0, -g],
        [0.0, 1.0, -g],
        [g, 0.0, -1.0],
        [g, 0.0, 1.0],
        [-g, 0.0, -1.0],
        [-g, 0.0, 1.0],
    ]
    .into_iter()
    .map(|[x, y, z]| Vec3::new(x, y, z))
    .collect();
    let mut faces: Vec<[u32; 3]> = vec![
        [0, 11, 5],
        [0, 5, 1],
        [0, 1, 7],
        [0, 7, 10],
        [0, 10, 11],
        [1, 5, 9],
        [5, 11, 4],
        [11, 10, 2],
        [10, 7, 6],
        [7, 1, 8],
        [3, 9, 4],
        [3, 4, 2],
        [3, 2, 6],
        [3, 6, 8],
        [3, 8, 9],
        [4, 9, 5],
        [2, 4, 11],
        [6, 2, 10],
        [8, 6, 7],
        [9, 8, 1],
    ];
    for _ in 0..subdivisions {
        // Each edge's middle, made once and shared by the two faces on it.
        let mut middles: HashMap<(u32, u32), u32> = HashMap::new();
        let mut middle = |a: u32, b: u32, corners: &mut Vec<Vec3>| {
            let key = (a.min(b), a.max(b));
            *middles.entry(key).or_insert_with(|| {
                let (pa, pb) = (corners[a as usize], corners[b as usize]);
                corners.push(pa.add(pb).scale(0.5));
                corners.len() as u32 - 1
            })
        };
        let mut finer = Vec::with_capacity(faces.len() * 4);
        for [a, b, c] in faces {
            let ab = middle(a, b, &mut corners);
            let bc = middle(b, c, &mut corners);
            let ca = middle(c, a, &mut corners);
            finer.extend([[a, ab, ca], [b, bc, ab], [c, ca, bc], [ab, bc, ca]]);
        }
        faces = finer;
    }
    for p in &mut corners {
        *p = p.scale(radius / p.length());
    }
    IndexedMesh::new(corners, faces)
}

/// The cube `[min, max]` on every axis, its faces outward, or inward when
/// `flip`.
pub fn cube(min: f32, max: f32, flip: bool) -> IndexedMesh {
    tessellated_box([min; 3], [max; 3], 1).flipped_if(flip)
}

/// The box from `min` to `max`, each face cut into `n` by `n` squares (two
/// triangles each), so a cut crosses many triangles. Faces outward.
pub fn tessellated_box(min: [f32; 3], max: [f32; 3], n: u32) -> IndexedMesh {
    let n = n.max(1);
    let mut corners: Vec<Vec3> = Vec::new();
    let mut numbers: HashMap<[u32; 3], u32> = HashMap::new();
    // A corner of the box's grid by its steps along each axis, made once.
    let mut corner = |s: [u32; 3], corners: &mut Vec<Vec3>| {
        *numbers.entry(s).or_insert_with(|| {
            let at = |k: usize| min[k] + (max[k] - min[k]) * s[k] as f32 / n as f32;
            corners.push(Vec3::new(at(0), at(1), at(2)));
            corners.len() as u32 - 1
        })
    };
    let mut faces = Vec::new();
    // Each side: the axis it is square to, and whether it is the far one.
    for axis in 0..3 {
        for far in [false, true] {
            let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
            for i in 0..n {
                for j in 0..n {
                    let at = |du: u32, dv: u32| {
                        let mut s = [0; 3];
                        s[axis] = if far { n } else { 0 };
                        s[u] = i + du;
                        s[v] = j + dv;
                        s
                    };
                    let quad =
                        [at(0, 0), at(1, 0), at(1, 1), at(0, 1)].map(|s| corner(s, &mut corners));
                    // (u, v, axis) turn the right way: counter-clockwise in
                    // (u, v) faces along +axis, the far side's outward.
                    let [a, b, c, d] = if far {
                        quad
                    } else {
                        [quad[0], quad[3], quad[2], quad[1]]
                    };
                    faces.push([a, b, c]);
                    faces.push([a, c, d]);
                }
            }
        }
    }
    IndexedMesh::new(corners, faces)
}

impl IndexedMesh {
    fn flipped_if(mut self, flip: bool) -> Self {
        if flip {
            for t in &mut self.triangles {
                t.swap(1, 2);
            }
        }
        self
    }
}

/// The meshes as one, in order, their corners kept apart.
pub fn merged(parts: &[IndexedMesh]) -> IndexedMesh {
    parts
        .iter()
        .fold(IndexedMesh::default(), |all, part| all.joined(part))
}

/// A binary STL's triangles over shared corners (corners repeated bit for bit
/// become one), or `None` when the bytes are not a whole binary STL.
pub fn read_binary_stl(bytes: &[u8]) -> Option<IndexedMesh> {
    let count = u32::from_le_bytes(bytes.get(80..84)?.try_into().ok()?) as usize;
    let body = bytes.get(84..84 + count.checked_mul(50)?)?;
    let mut numbers: HashMap<[u32; 3], u32> = HashMap::with_capacity(count / 2);
    let mut corners = Vec::with_capacity(count / 2);
    let mut faces = Vec::with_capacity(count);
    for record in body.as_chunks::<50>().0 {
        // Skip the normal (12 bytes); three corners of three floats follow.
        let mut face = [0u32; 3];
        for (k, slot) in face.iter_mut().enumerate() {
            let at = 12 + 12 * k;
            let bits: [u32; 3] = std::array::from_fn(|c| {
                u32::from_le_bytes(record[at + 4 * c..at + 4 * c + 4].try_into().unwrap())
            });
            *slot = *numbers.entry(bits).or_insert_with(|| {
                corners.push(Vec3::new(
                    f32::from_bits(bits[0]),
                    f32::from_bits(bits[1]),
                    f32::from_bits(bits[2]),
                ));
                corners.len() as u32 - 1
            });
        }
        faces.push(face);
    }
    Some(IndexedMesh::new(corners, faces))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::is_edge_manifold;

    #[test]
    fn the_shapes_are_closed_and_hold_what_they_should() {
        let sphere = icosphere(5.0, 3);
        assert!(is_edge_manifold(&sphere));
        let ball = 4.0 / 3.0 * std::f64::consts::PI * 125.0;
        assert!((sphere.signed_volume() - ball).abs() < 0.03 * ball);
        for p in &sphere.positions {
            assert!((p.length() - 5.0).abs() < 1e-4);
        }
        let out = cube(-1.0, 2.0, false);
        assert!(is_edge_manifold(&out));
        assert!((out.signed_volume() - 27.0).abs() < 1e-9);
        assert!((cube(-1.0, 2.0, true).signed_volume() + 27.0).abs() < 1e-9);
        let fine = tessellated_box([0.0, 0.0, 0.0], [2.0, 3.0, 4.0], 5);
        assert!(is_edge_manifold(&fine));
        assert_eq!(fine.triangle_count(), 6 * 25 * 2);
        assert!((fine.signed_volume() - 24.0).abs() < 1e-9);
    }

    #[test]
    fn a_binary_stl_reads_back_welded() {
        let shape = cube(0.0, 1.0, false);
        let mut bytes = vec![0u8; 80];
        bytes.extend((shape.triangle_count() as u32).to_le_bytes());
        for face in 0..shape.triangle_count() as u32 {
            bytes.extend([0u8; 12]);
            for p in shape.tri_positions(face) {
                for v in p.to_array() {
                    bytes.extend(v.to_le_bytes());
                }
            }
            bytes.extend([0u8; 2]);
        }
        let read = read_binary_stl(&bytes).unwrap();
        assert_eq!(read.vertex_count(), 8);
        assert!(is_edge_manifold(&read));
        assert!(read_binary_stl(&bytes[..bytes.len() - 1]).is_none());
    }
}
