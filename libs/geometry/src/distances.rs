//! How far each cell of a box of cells is from the nearest marked cell.
//!
//! The squared distance splits by axis: the nearest mark to a cell along a
//! row, then the nearest of those along a column, then along the depth.
//! Each pass is the lower envelope of parabolas over one line (Felzenszwalb
//! and Huttenlocher, "Distance Transforms of Sampled Functions", 2012), so
//! the answer is exact, in time linear in the number of cells.

use rayon::prelude::*;

/// Lines of the depth pass handed to one task at a time.
const DEPTH_BLOCK: usize = 512;

/// Turns `field` (0 at the marked cells, infinite elsewhere, or any start
/// value to grow from) into each cell's squared distance to the nearest
/// marked cell, in cells, over a box of `dims = [nx, ny, nz]` cells stored
/// with x fastest, then y, then z. A box with no marked cell stays infinite.
pub fn squared_distances(dims: [usize; 3], field: &mut [f32]) {
    let [nx, ny, nz] = dims;
    assert_eq!(field.len(), nx * ny * nz, "the field fills the box");
    if field.is_empty() {
        return;
    }
    let plane = nx * ny;
    // Along x, every row on its own.
    field
        .par_chunks_mut(nx)
        .for_each_init(|| Line::new(nx), |line, row| line.settle(row));
    // Along y, each slab of one z on its own, column by column.
    if ny > 1 {
        field.par_chunks_mut(plane).for_each_init(
            || (Line::new(ny), vec![0.0f32; ny]),
            |(line, column), slab| {
                for x in 0..nx {
                    for (y, c) in column.iter_mut().enumerate() {
                        *c = slab[y * nx + x];
                    }
                    line.settle(column);
                    for (y, c) in column.iter().enumerate() {
                        slab[y * nx + x] = *c;
                    }
                }
            },
        );
    }
    // Along z, blocks of lines read side by side, then laid back slab by slab.
    if nz > 1 {
        let blocks: Vec<Vec<f32>> = (0..plane.div_ceil(DEPTH_BLOCK))
            .into_par_iter()
            .map_init(
                || (Line::new(nz), vec![0.0f32; nz]),
                |(line, column), b| {
                    let from = b * DEPTH_BLOCK;
                    let width = DEPTH_BLOCK.min(plane - from);
                    let mut out = vec![0.0f32; width * nz];
                    for i in 0..width {
                        for (z, c) in column.iter_mut().enumerate() {
                            *c = field[z * plane + from + i];
                        }
                        line.settle(column);
                        for (z, c) in column.iter().enumerate() {
                            out[z * width + i] = *c;
                        }
                    }
                    out
                },
            )
            .collect();
        field
            .par_chunks_mut(plane)
            .enumerate()
            .for_each(|(z, slab)| {
                for (b, block) in blocks.iter().enumerate() {
                    let from = b * DEPTH_BLOCK;
                    let width = block.len() / nz;
                    slab[from..from + width].copy_from_slice(&block[z * width..(z + 1) * width]);
                }
            });
    }
}

/// The work space of one line, kept between lines to spare allocations.
struct Line {
    /// Cells whose parabolas make the envelope, left to right.
    owners: Vec<usize>,
    /// Where each owner's stretch of the envelope begins (`owners.len() + 1`).
    starts: Vec<f64>,
    /// The line as it came in.
    input: Vec<f32>,
}

impl Line {
    fn new(n: usize) -> Self {
        Self {
            owners: Vec::with_capacity(n),
            starts: Vec::with_capacity(n + 1),
            input: Vec::with_capacity(n),
        }
    }

    /// `values[i]` becomes the least of `values[j] + (i - j)²` over every `j`
    /// with a finite value.
    fn settle(&mut self, values: &mut [f32]) {
        self.input.clear();
        self.input.extend_from_slice(values);
        self.owners.clear();
        self.starts.clear();
        let f = &self.input;
        // Where the parabola from `q` passes below the one from `p` (`q > p`).
        let crossing = |q: usize, p: usize| {
            let (qf, pf) = (q as f64, p as f64);
            ((f[q] as f64 + qf * qf) - (f[p] as f64 + pf * pf)) / (2.0 * (qf - pf))
        };
        for (q, value) in f.iter().enumerate() {
            if !value.is_finite() {
                continue;
            }
            // Drop the parabolas the new one is lower than all along their
            // stretch.
            let mut from = f64::NEG_INFINITY;
            while let Some(&p) = self.owners.last() {
                let s = crossing(q, p);
                if s <= self.starts[self.owners.len() - 1] {
                    self.owners.pop();
                    self.starts.pop();
                } else {
                    from = s;
                    break;
                }
            }
            if self.owners.is_empty() {
                from = f64::NEG_INFINITY;
            }
            self.owners.push(q);
            self.starts.push(from);
        }
        if self.owners.is_empty() {
            values.fill(f32::INFINITY);
            return;
        }
        let mut k = 0;
        for (i, out) in values.iter_mut().enumerate() {
            let x = i as f64;
            while k + 1 < self.owners.len() && self.starts[k + 1] < x {
                k += 1;
            }
            let p = self.owners[k];
            let d = i as f64 - p as f64;
            *out = (f[p] as f64 + d * d) as f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute(dims: [usize; 3], field: &[f32]) -> Vec<f32> {
        let [nx, ny, _] = dims;
        let at = |i: usize| [i % nx, (i / nx) % ny, i / (nx * ny)];
        (0..field.len())
            .map(|i| {
                let a = at(i);
                (0..field.len())
                    .filter(|&j| field[j].is_finite())
                    .map(|j| {
                        let b = at(j);
                        let d2: f64 = (0..3).map(|k| (a[k] as f64 - b[k] as f64).powi(2)).sum();
                        (d2 + field[j] as f64) as f32
                    })
                    .fold(f32::INFINITY, f32::min)
            })
            .collect()
    }

    #[test]
    fn every_cell_learns_its_nearest_mark() {
        let mut seed = 99u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for dims in [[9, 7, 5], [1, 1, 30], [33, 1, 1], [4, 600, 3], [17, 13, 11]] {
            let n = dims.iter().product();
            for marks in [1usize, 3, 40] {
                let mut field = vec![f32::INFINITY; n];
                for _ in 0..marks {
                    field[next() as usize % n] = 0.0;
                }
                let want = brute(dims, &field);
                squared_distances(dims, &mut field);
                assert_eq!(field, want, "{dims:?} {marks}");
            }
        }
    }

    #[test]
    fn start_values_grow_too() {
        let dims = [6, 5, 4];
        let mut field = vec![f32::INFINITY; 120];
        field[7] = 2.0;
        field[90] = 0.5;
        let want = brute(dims, &field);
        squared_distances(dims, &mut field);
        assert_eq!(field, want);
    }

    #[test]
    fn a_box_with_no_mark_stays_infinite() {
        let mut field = vec![f32::INFINITY; 60];
        squared_distances([5, 4, 3], &mut field);
        assert!(field.iter().all(|d| d.is_infinite()));
    }
}
