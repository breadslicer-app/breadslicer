//! The separate closed pieces of a mesh, such as the beams of an infill,
//! which cross one another and run into the cavity wall: which of them a
//! drain reaches, which touch, and the mesh without some of them.

use bread_geometry::{Edges, ray_crossing};

use crate::hole::Cutter;
use crate::mesh::{IndexedMesh, Vec3};
use crate::topology::edge_pieces;

type P3 = [f64; 3];

fn wide(v: Vec3) -> P3 {
    [v.x as f64, v.y as f64, v.z as f64]
}

/// A box along the axes, as its lowest and highest corner.
type Box3 = (P3, P3);

fn box_of(points: impl IntoIterator<Item = P3>) -> Box3 {
    let mut b = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in points {
        for ((lo, hi), v) in b.0.iter_mut().zip(b.1.iter_mut()).zip(p) {
            *lo = lo.min(v);
            *hi = hi.max(v);
        }
    }
    b
}

fn boxes_meet(a: &Box3, b: &Box3) -> bool {
    (0..3).all(|k| a.0[k] <= b.1[k] && b.0[k] <= a.1[k])
}

/// A mesh split into the pieces its edges hold together.
#[derive(Debug)]
pub struct Shells<'a> {
    mesh: &'a IndexedMesh,
    /// Each piece's triangles, in the mesh's order.
    triangles: Vec<Vec<u32>>,
    boxes: Vec<Box3>,
}

impl<'a> Shells<'a> {
    pub fn new(mesh: &'a IndexedMesh) -> Self {
        let (labels, count) = edge_pieces(mesh);
        let mut triangles = vec![Vec::new(); count];
        for (t, &label) in labels.iter().enumerate() {
            triangles[label as usize].push(t as u32);
        }
        let boxes = triangles
            .iter()
            .map(|ts| {
                box_of(
                    ts.iter()
                        .flat_map(|&t| mesh.triangles[t as usize])
                        .map(|v| wide(mesh.positions[v as usize])),
                )
            })
            .collect();
        Self {
            mesh,
            triangles,
            boxes,
        }
    }

    pub fn len(&self) -> usize {
        self.triangles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.triangles.is_empty()
    }

    /// Whether pieces `a` and `b` have boxes that meet.
    pub fn boxes_meet(&self, a: usize, b: usize) -> bool {
        boxes_meet(&self.boxes[a], &self.boxes[b])
    }

    /// Piece `s` on its own.
    pub fn piece(&self, s: usize) -> IndexedMesh {
        let mut number = vec![u32::MAX; self.mesh.positions.len()];
        let mut positions = Vec::new();
        let triangles = self.triangles[s]
            .iter()
            .map(|&t| {
                self.mesh.triangles[t as usize].map(|v| {
                    if number[v as usize] == u32::MAX {
                        number[v as usize] = positions.len() as u32;
                        positions.push(self.mesh.positions[v as usize]);
                    }
                    number[v as usize]
                })
            })
            .collect();
        IndexedMesh::new(positions, triangles)
    }

    /// Which pieces any of `cutters` reaches into: a corner of the piece in
    /// a cutter, or their surfaces crossing.
    pub fn reached_by(&self, cutters: &[&Cutter]) -> Vec<bool> {
        let shapes: Vec<(IndexedMesh, Box3)> = cutters
            .iter()
            .map(|c| {
                let mesh = c.to_mesh();
                let b = box_of(mesh.positions.iter().map(|&p| wide(p)));
                (mesh, b)
            })
            .collect();
        (0..self.len())
            .map(|s| {
                shapes.iter().zip(cutters).any(|((shape, b), cutter)| {
                    if !boxes_meet(b, &self.boxes[s]) {
                        return false;
                    }
                    let piece = self.piece(s);
                    piece.positions.iter().any(|&p| cutter.contains(p))
                        || surfaces_cross(&piece, shape)
                })
            })
            .collect()
    }

    /// The mesh without the pieces `drop` marks, the others as they were.
    pub fn without(&self, drop: &[bool]) -> IndexedMesh {
        let mut kept = vec![false; self.mesh.triangles.len()];
        for (s, ts) in self.triangles.iter().enumerate() {
            if !drop[s] {
                for &t in ts {
                    kept[t as usize] = true;
                }
            }
        }
        let triangles = self
            .mesh
            .triangles
            .iter()
            .zip(&kept)
            .filter(|(_, k)| **k)
            .map(|(t, _)| *t)
            .collect();
        let mut out = IndexedMesh::new(self.mesh.positions.clone(), triangles);
        out.drop_unused_corners();
        out
    }
}

/// `extra`'s triangles added to `mesh`, on corners of their own.
pub(crate) fn append(mesh: &mut IndexedMesh, extra: &IndexedMesh) {
    let offset = mesh.positions.len() as u32;
    mesh.positions.extend_from_slice(&extra.positions);
    mesh.triangles
        .extend(extra.triangles.iter().map(|t| t.map(|v| v + offset)));
}

/// Whether the surfaces of `a` and `b` cross: a side of a triangle of one
/// passes through a triangle of the other. For two closed solids neither
/// inside the other, whether they overlap. Every pair of triangles whose
/// boxes meet is tried: meant for small pieces.
pub(crate) fn surfaces_cross(a: &IndexedMesh, b: &IndexedMesh) -> bool {
    let corners = |m: &IndexedMesh| -> Vec<([P3; 3], Box3)> {
        m.triangles
            .iter()
            .map(|t| {
                let p = t.map(|v| wide(m.positions[v as usize]));
                (p, box_of(p))
            })
            .collect()
    };
    let (ta, tb) = (corners(a), corners(b));
    let sides_through = |sides: &[([P3; 3], Box3)], faces: &[([P3; 3], Box3)]| {
        sides.iter().any(|(s, sb)| {
            faces.iter().any(|(f, fb)| {
                boxes_meet(sb, fb)
                    && (0..3).any(|i| {
                        let (p, q) = (s[i], s[(i + 1) % 3]);
                        let d = [q[0] - p[0], q[1] - p[1], q[2] - p[2]];
                        ray_crossing(p, d, *f, Edges::Closed)
                            .is_some_and(|(t, _)| (0.0..=1.0).contains(&t))
                    })
            })
        })
    };
    sides_through(&ta, &tb) || sides_through(&tb, &ta)
}
