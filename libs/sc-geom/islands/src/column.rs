//! The model's surface along vertical lines: which triangles a line
//! through a plan point meets, and at what height.

use rayon::prelude::*;

/// The triangles sorted into square plan cells, for vertical lines.
pub(crate) struct Columns<'a> {
    positions: &'a [[f32; 3]],
    triangles: &'a [[u32; 3]],
    corner: [f64; 2],
    side: f64,
    across: [usize; 2],
    /// Cell `c` holds `members[starts[c]..starts[c + 1]]`.
    starts: Vec<u32>,
    members: Vec<u32>,
}

/// A vertical line meeting a triangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Meet {
    pub(crate) z: f64,
    pub(crate) face: u32,
    /// The face's unit normal's `z`.
    pub(crate) up: f64,
}

impl<'a> Columns<'a> {
    pub(crate) fn new(positions: &'a [[f32; 3]], triangles: &'a [[u32; 3]]) -> Self {
        let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        for p in positions {
            for k in 0..2 {
                lo[k] = lo[k].min(f64::from(p[k]));
                hi[k] = hi[k].max(f64::from(p[k]));
            }
        }
        let width = [(hi[0] - lo[0]).max(1e-3), (hi[1] - lo[1]).max(1e-3)];
        // Cells about the size of a few triangles each.
        let side = (width[0] * width[1] * 3.0 / triangles.len().max(1) as f64)
            .sqrt()
            .max(1e-3);
        let across = width.map(|w| ((w / side).ceil() as usize).clamp(1, 2048));
        let side = (width[0] / across[0] as f64).max(width[1] / across[1] as f64);
        let mut columns = Self {
            positions,
            triangles,
            corner: lo,
            side,
            across,
            starts: Vec::new(),
            members: Vec::new(),
        };
        let mut entries: Vec<(u32, u32)> = triangles
            .par_iter()
            .enumerate()
            .flat_map_iter(|(f, t)| {
                let p = t.map(|i| positions[i as usize]);
                let span = |k: usize| {
                    let a = f64::from(p[0][k].min(p[1][k]).min(p[2][k]));
                    let b = f64::from(p[0][k].max(p[1][k]).max(p[2][k]));
                    columns.cell(a, k)..=columns.cell(b, k)
                };
                let (xs, ys) = (span(0), span(1));
                let wide = columns.across[0];
                ys.flat_map(move |y| xs.clone().map(move |x| ((y * wide + x) as u32, f as u32)))
            })
            .collect();
        entries.par_sort_unstable();
        let cells = across[0] * across[1];
        let mut starts = vec![0u32; cells + 1];
        for &(c, _) in &entries {
            starts[c as usize + 1] += 1;
        }
        for c in 0..cells {
            starts[c + 1] += starts[c];
        }
        columns.starts = starts;
        columns.members = entries.into_iter().map(|e| e.1).collect();
        columns
    }

    fn cell(&self, v: f64, k: usize) -> usize {
        (((v - self.corner[k]) / self.side).floor().max(0.0) as usize).min(self.across[k] - 1)
    }

    /// Every triangle the vertical line through `(x, y)` meets, edges
    /// included.
    pub(crate) fn meets(&self, x: f64, y: f64) -> Vec<Meet> {
        let c = self.cell(y, 1) * self.across[0] + self.cell(x, 0);
        self.members[self.starts[c] as usize..self.starts[c + 1] as usize]
            .iter()
            .filter_map(|&f| {
                let p =
                    self.triangles[f as usize].map(|i| self.positions[i as usize].map(f64::from));
                over(x, y, &p).map(|(z, up)| Meet { z, face: f, up })
            })
            .collect()
    }

    /// `(x, y, z)` dropped onto the surface along its vertical line, within
    /// `reach`: onto the nearest surface that faces down, else the nearest
    /// one; left where it is when the line meets nothing in reach.
    pub(crate) fn land(&self, x: f64, y: f64, z: f64, reach: f64) -> f64 {
        self.meets(x, y)
            .into_iter()
            .filter(|m| (m.z - z).abs() <= reach)
            .min_by(|a, b| {
                (a.up >= 0.0)
                    .cmp(&(b.up >= 0.0))
                    .then((a.z - z).abs().total_cmp(&(b.z - z).abs()))
                    .then(a.face.cmp(&b.face))
            })
            .map_or(z, |m| m.z)
    }
}

/// The height of triangle `p` over `(x, y)` and its unit normal's `z`,
/// when the vertical line meets it and does not run along it.
fn over(x: f64, y: f64, p: &[[f64; 3]; 3]) -> Option<(f64, f64)> {
    let e1 = [p[1][0] - p[0][0], p[1][1] - p[0][1], p[1][2] - p[0][2]];
    let e2 = [p[2][0] - p[0][0], p[2][1] - p[0][1], p[2][2] - p[0][2]];
    let flat = e1[0] * e2[1] - e1[1] * e2[0];
    if flat.abs() <= 1e-14 {
        return None;
    }
    let (dx, dy) = (x - p[0][0], y - p[0][1]);
    let a = (dx * e2[1] - dy * e2[0]) / flat;
    let b = (e1[0] * dy - e1[1] * dx) / flat;
    const EDGE: f64 = 1e-9;
    if a < -EDGE || b < -EDGE || a + b > 1.0 + EDGE {
        return None;
    }
    let normal = [
        e1[1] * e2[2] - e1[2] * e2[1],
        e1[2] * e2[0] - e1[0] * e2[2],
        flat,
    ];
    let length = (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]).sqrt();
    Some((p[0][2] + a * e1[2] + b * e2[2], flat / length))
}
