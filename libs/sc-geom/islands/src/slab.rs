//! Each layer of a posed model as pixels.
//!
//! Layer `l` is read at its middle height. A pixel is set where, walking
//! along its row from far outside, the surfaces crossed leave more entries
//! than exits: a surface is entered when its outward side faces back
//! along the walk. Parts that overlap read as one, a closed cavity reads as
//! air, and the model may face either way. A row whose entries and exits do
//! not balance (an open mesh) falls back to every other crossing.

use rayon::prelude::*;

use crate::sheet::Sheet;

/// Where the pixels lie: column 0's left edge, row 0's bottom edge (rows
/// go towards `+y`), the pixel's side, and how many there are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Raster {
    pub left: f64,
    pub bottom: f64,
    pub pixel: f64,
    pub columns: i32,
    pub rows: i32,
}

impl Raster {
    /// The centre of pixel `(column, row)`, mm.
    pub fn centre(&self, column: f64, row: f64) -> (f64, f64) {
        (
            self.left + (column + 0.5) * self.pixel,
            self.bottom + (row + 0.5) * self.pixel,
        )
    }
}

/// Where the layers lie: the first one's floor and their thickness.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layering {
    pub floor: f64,
    pub thickness: f64,
    pub count: usize,
}

impl Layering {
    /// The height layer `l` is read at.
    pub fn middle(&self, l: usize) -> f64 {
        self.floor + (l as f64 + 0.5) * self.thickness
    }
}

/// Every layer's pixels, bottom first.
pub fn layers(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    raster: Raster,
    layering: Layering,
) -> Vec<Sheet> {
    let crossing = by_layer(positions, triangles, layering);
    (0..layering.count)
        .into_par_iter()
        .map(|l| {
            let at = layering.middle(l);
            let faces =
                &crossing.faces[crossing.starts[l] as usize..crossing.starts[l + 1] as usize];
            fill(positions, triangles, faces, at, raster)
        })
        .collect()
}

/// The triangles each layer's middle crosses, as packed lists.
struct ByLayer {
    starts: Vec<u32>,
    faces: Vec<u32>,
}

/// The layers whose middle a triangle spanning `low..=high` crosses: a
/// corner at or above the middle counts as above it.
fn layer_range(low: f64, high: f64, layering: Layering) -> std::ops::Range<usize> {
    let to_index = |z: f64| (z - layering.floor) / layering.thickness - 0.5;
    // Layers with low < middle <= high.
    let first = (to_index(low).floor() + 1.0).max(0.0) as usize;
    let last = (to_index(high).floor() + 1.0).max(0.0) as usize;
    first.min(layering.count)..last.min(layering.count)
}

fn by_layer(positions: &[[f32; 3]], triangles: &[[u32; 3]], layering: Layering) -> ByLayer {
    let ranges: Vec<std::ops::Range<usize>> = triangles
        .par_iter()
        .map(|t| {
            let z = t.map(|i| f64::from(positions[i as usize][2]));
            let mut range =
                layer_range(z[0].min(z[1]).min(z[2]), z[0].max(z[1]).max(z[2]), layering);
            // Rounding at the edges of the range: keep only what really
            // has corners on both sides.
            while range.start < range.end && !splits(z, layering.middle(range.start)) {
                range.start += 1;
            }
            while range.start < range.end && !splits(z, layering.middle(range.end - 1)) {
                range.end -= 1;
            }
            range
        })
        .collect();
    let mut starts = vec![0u32; layering.count + 1];
    for r in &ranges {
        for l in r.clone() {
            starts[l + 1] += 1;
        }
    }
    for l in 0..layering.count {
        starts[l + 1] += starts[l];
    }
    let mut next = starts.clone();
    let mut faces = vec![0u32; starts[layering.count] as usize];
    for (t, r) in ranges.iter().enumerate() {
        for l in r.clone() {
            faces[next[l] as usize] = t as u32;
            next[l] += 1;
        }
    }
    ByLayer { starts, faces }
}

fn splits(z: [f64; 3], at: f64) -> bool {
    let above = z.iter().filter(|&&c| c >= at).count();
    above == 1 || above == 2
}

/// One crossing of a row: where, and whether walking along `+x` enters.
#[derive(Clone, Copy)]
struct Crossing {
    x: f64,
    enters: bool,
}

fn fill(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    faces: &[u32],
    at: f64,
    raster: Raster,
) -> Sheet {
    let mut rows: Vec<Vec<Crossing>> = vec![Vec::new(); raster.rows.max(0) as usize];
    for &f in faces {
        let corners = triangles[f as usize];
        let p = corners.map(|i| positions[i as usize].map(f64::from));
        let u = [p[1][0] - p[0][0], p[1][1] - p[0][1], p[1][2] - p[0][2]];
        let v = [p[2][0] - p[0][0], p[2][1] - p[0][1], p[2][2] - p[0][2]];
        // The outward side's x: the x of the face's normal.
        let outward_x = u[1] * v[2] - u[2] * v[1];
        if outward_x == 0.0 {
            continue;
        }
        let Some([a, b]) = cut(corners, &p, at) else {
            continue;
        };
        // Rows whose centre line the segment crosses, its lower end in.
        let (lo, hi) = if a[1] <= b[1] { (a, b) } else { (b, a) };
        let to_row = |y: f64| (y - raster.bottom) / raster.pixel - 0.5;
        let first = to_row(lo[1]).ceil().max(0.0) as i64;
        let mut row = first;
        while row < i64::from(raster.rows) && (row as f64) < to_row(hi[1]) {
            let t = (row as f64 - to_row(lo[1])) / (to_row(hi[1]) - to_row(lo[1]));
            rows[row as usize].push(Crossing {
                x: lo[0] + t * (hi[0] - lo[0]),
                enters: outward_x < 0.0,
            });
            row += 1;
        }
    }
    let to_column = |x: f64| (((x - raster.left) / raster.pixel) - 0.5).ceil() as i64;
    let clamp = |c: i64| c.clamp(0, i64::from(raster.columns)) as i32;
    Sheet::from_rows(
        raster.columns,
        rows.into_iter().map(|mut crossings| {
            let mut out = Vec::new();
            if crossings.is_empty() {
                return out;
            }
            crossings.sort_unstable_by(|a, b| a.x.total_cmp(&b.x));
            let balance: i64 = crossings
                .iter()
                .map(|c| if c.enters { 1 } else { -1 })
                .sum();
            let mut depth = 0i64;
            let mut from = 0.0;
            for (k, c) in crossings.iter().enumerate() {
                let was = if balance == 0 { depth != 0 } else { k % 2 == 1 };
                depth += if c.enters { 1 } else { -1 };
                let now = if balance == 0 { depth != 0 } else { k % 2 == 0 };
                if !was && now {
                    from = c.x;
                } else if was && !now {
                    let (s, e) = (clamp(to_column(from)), clamp(to_column(c.x)));
                    if s < e {
                        out.push([s, e]);
                    }
                }
            }
            out
        }),
    )
}

/// The segment where height `at` cuts the triangle `corners` (`p` their
/// positions), in plan. The point on each edge is worked out from the
/// edge's lower-numbered corner, so two triangles sharing an edge agree on
/// it to the bit.
fn cut(corners: [u32; 3], p: &[[f64; 3]; 3], at: f64) -> Option<[[f64; 2]; 2]> {
    let mut ends = [[0.0; 2]; 2];
    let mut n = 0;
    for k in 0..3 {
        let (i, j) = (k, (k + 1) % 3);
        if (p[i][2] >= at) == (p[j][2] >= at) {
            continue;
        }
        let (a, b) = if corners[i] < corners[j] {
            (p[i], p[j])
        } else {
            (p[j], p[i])
        };
        let t = (at - a[2]) / (b[2] - a[2]);
        if n < 2 {
            ends[n] = [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])];
        }
        n += 1;
    }
    (n == 2).then_some(ends)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{boxes, flipped};

    fn raster() -> Raster {
        Raster {
            left: 0.0,
            bottom: 0.0,
            pixel: 0.5,
            columns: 12,
            rows: 4,
        }
    }

    fn layering(count: usize) -> Layering {
        Layering {
            floor: 0.0,
            thickness: 0.25,
            count,
        }
    }

    #[test]
    fn a_box_sets_its_pixels_on_every_layer_it_spans() {
        let (positions, triangles) = boxes(&[([0.0, 0.0, 0.0], [4.0, 2.0, 1.0])]);
        let sheets = layers(&positions, &triangles, raster(), layering(5));
        for (l, s) in sheets.iter().enumerate().take(4) {
            for y in 0..4 {
                assert_eq!(s.row(y), &[[0, 8]], "layer {l} row {y}");
            }
        }
        assert!(sheets[4].is_empty());
    }

    #[test]
    fn overlapping_parts_read_as_one_and_a_cavity_as_air() {
        let (positions, triangles) = boxes(&[
            ([0.0, 0.0, 0.0], [3.0, 2.0, 1.0]),
            ([2.0, 0.0, 0.0], [6.0, 2.0, 1.0]),
        ]);
        let s = &layers(&positions, &triangles, raster(), layering(1))[0];
        assert_eq!(s.row(1), &[[0, 12]]);

        // A box with a box-shaped hollow inside, turned inward.
        let (mut positions, mut triangles) = boxes(&[([0.0, 0.0, 0.0], [6.0, 2.0, 1.0])]);
        let (inner, inner_faces) = flipped(boxes(&[([2.0, 0.5, 0.2], [4.0, 1.5, 0.8])]));
        let base = positions.len() as u32;
        positions.extend(inner);
        triangles.extend(inner_faces.iter().map(|t| t.map(|i| i + base)));
        let sheets = layers(&positions, &triangles, raster(), layering(2));
        // Layer 1 is read at 0.375 mm, through the hollow; layer 0 under it.
        assert_eq!(sheets[1].row(1), &[[0, 4], [8, 12]]);
        assert_eq!(sheets[1].row(0), &[[0, 12]]);
        assert_eq!(sheets[0].row(1), &[[0, 12]]);
    }

    #[test]
    fn a_model_facing_inward_still_reads_solid() {
        let (positions, triangles) = flipped(boxes(&[([0.0, 0.0, 0.0], [4.0, 2.0, 1.0])]));
        let s = &layers(&positions, &triangles, raster(), layering(1))[0];
        assert_eq!(s.row(2), &[[0, 8]]);
    }
}
