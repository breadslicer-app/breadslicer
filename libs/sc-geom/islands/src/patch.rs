//! A region of one layer, placed in plan: its pixels as runs per row, and
//! the points a support placer wants from it (spread over it, or along its
//! edge).

use serde::{Deserialize, Serialize};

/// A region of a layer. Row `first_row + i` holds the runs `rows[i]`, each
/// `[from, to)` in columns; pixel `(c, r)` covers
/// `corner + [c, r] * pixel` to one pixel past it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Patch {
    pub corner: [f64; 2],
    pub pixel: f64,
    pub first_row: i32,
    pub rows: Vec<Vec<[i32; 2]>>,
}

impl Patch {
    /// A region from runs with their rows, in any row order.
    pub fn from_runs(
        corner: [f64; 2],
        pixel: f64,
        runs: impl IntoIterator<Item = (i32, [i32; 2])>,
    ) -> Self {
        let mut all: Vec<(i32, [i32; 2])> = runs.into_iter().filter(|(_, r)| r[0] < r[1]).collect();
        if all.is_empty() {
            return Self {
                corner,
                pixel,
                ..Self::default()
            };
        }
        all.sort_unstable();
        let first_row = all[0].0;
        let last_row = all[all.len() - 1].0;
        let mut rows = vec![Vec::new(); (last_row - first_row + 1) as usize];
        for (y, r) in all {
            let row: &mut Vec<[i32; 2]> = &mut rows[(y - first_row) as usize];
            match row.last_mut() {
                Some(last) if r[0] <= last[1] => last[1] = last[1].max(r[1]),
                _ => row.push(r),
            }
        }
        Self {
            corner,
            pixel,
            first_row,
            rows,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(Vec::is_empty)
    }

    pub fn start_mm2(&self) -> f64 {
        let pixels: i64 = self
            .rows
            .iter()
            .flatten()
            .map(|r| i64::from(r[1] - r[0]))
            .sum();
        pixels as f64 * self.pixel * self.pixel
    }

    /// Points `spacing` apart (at least 0.9 of it) on the lines `inset`,
    /// `inset + spacing`, … in from the edge, so a contact of radius `inset`
    /// lands whole on the region. A region too narrow for the first line
    /// gives its innermost point.
    pub fn inner_points(&self, spacing: f64, inset: f64) -> Vec<[f64; 2]> {
        let Some(grid) = Grid::of(self) else {
            return Vec::new();
        };
        if spacing.is_nan() || spacing <= 0.0 {
            return Vec::new();
        }
        let depth = grid.depth();
        let deepest = depth.iter().copied().fold(0.0_f64, f64::max);
        let to_px = 1.0 / self.pixel;
        // A line is the pixels from its depth to a pixel and a half past it,
        // so no point lies less than `inset` from the edge.
        let band = 1.5;
        let mut picked = Spaced::new(spacing * 0.9);
        let mut line = 0u32;
        loop {
            let at = (inset + f64::from(line) * spacing) * to_px;
            if at > deepest {
                break;
            }
            let on: Vec<usize> = (0..depth.len())
                .filter(|&i| grid.inside[i] && depth[i] >= at && depth[i] < at + band)
                .collect();
            for i in grid.around(on) {
                picked.offer(self.centre_of(&grid, i));
            }
            line += 1;
        }
        if picked.points.is_empty() {
            let inner = (0..depth.len())
                .filter(|&i| grid.inside[i])
                .max_by(|&a, &b| depth[a].total_cmp(&depth[b]).then(b.cmp(&a)));
            if let Some(i) = inner {
                picked.points.push(self.centre_of(&grid, i));
            }
        }
        picked.points
    }

    /// Points along the region's edge, about `spacing` apart (at least 0.9
    /// of it): centres of pixels with a side open to the outside.
    pub fn edge_points(&self, spacing: f64) -> Vec<[f64; 2]> {
        let Some(grid) = Grid::of(self) else {
            return Vec::new();
        };
        if spacing.is_nan() || spacing <= 0.0 {
            return Vec::new();
        }
        let edge: Vec<usize> = (0..grid.inside.len())
            .filter(|&i| grid.on_edge(i))
            .collect();
        let mut picked = Spaced::new(spacing * 0.9);
        for i in grid.around(edge) {
            picked.offer(self.centre_of(&grid, i));
        }
        picked.points
    }

    fn centre_of(&self, grid: &Grid, i: usize) -> [f64; 2] {
        let (c, r) = (i % grid.w, i / grid.w);
        [
            self.corner[0] + (f64::from(grid.x0) + c as f64 + 0.5) * self.pixel,
            self.corner[1] + (f64::from(self.first_row) + r as f64 + 0.5) * self.pixel,
        ]
    }
}

/// The region as a dense mask over its box.
struct Grid {
    x0: i32,
    w: usize,
    h: usize,
    inside: Vec<bool>,
}

impl Grid {
    fn of(patch: &Patch) -> Option<Self> {
        let x0 = patch.rows.iter().flatten().map(|r| r[0]).min()?;
        let x1 = patch.rows.iter().flatten().map(|r| r[1]).max()?;
        let (w, h) = ((x1 - x0) as usize, patch.rows.len());
        let mut inside = vec![false; w * h];
        for (y, row) in patch.rows.iter().enumerate() {
            for r in row {
                inside[y * w + (r[0] - x0) as usize..y * w + (r[1] - x0) as usize].fill(true);
            }
        }
        Some(Self { x0, w, h, inside })
    }

    fn on_edge(&self, i: usize) -> bool {
        if !self.inside[i] {
            return false;
        }
        let (c, r) = (i % self.w, i / self.w);
        c == 0
            || r == 0
            || c + 1 == self.w
            || r + 1 == self.h
            || !self.inside[i - 1]
            || !self.inside[i + 1]
            || !self.inside[i - self.w]
            || !self.inside[i + self.w]
    }

    /// Each inside pixel's distance (in pixels) from its centre to the
    /// nearest outside pixel's centre, less half a pixel: how far in from
    /// the edge it lies. Exact, by squared distances row then column.
    fn depth(&self) -> Vec<f64> {
        let (w, h) = (self.w, self.h);
        // Outside pixels ring the box, so the box is padded by one.
        let (pw, ph) = (w + 2, h + 2);
        let far = ((pw * pw + ph * ph) as f64) * 4.0;
        let mut d = vec![0.0f64; pw * ph];
        for r in 0..h {
            for c in 0..w {
                if self.inside[r * w + c] {
                    d[(r + 1) * pw + c + 1] = far;
                }
            }
        }
        let mut line = vec![0.0f64; pw.max(ph)];
        let mut out = vec![0.0f64; pw.max(ph)];
        for r in 0..ph {
            line[..pw].copy_from_slice(&d[r * pw..(r + 1) * pw]);
            lower_envelope(&line[..pw], &mut out[..pw]);
            d[r * pw..(r + 1) * pw].copy_from_slice(&out[..pw]);
        }
        for c in 0..pw {
            for r in 0..ph {
                line[r] = d[r * pw + c];
            }
            lower_envelope(&line[..ph], &mut out[..ph]);
            for r in 0..ph {
                d[r * pw + c] = out[r];
            }
        }
        let mut depth = vec![0.0; w * h];
        for r in 0..h {
            for c in 0..w {
                depth[r * w + c] = (d[(r + 1) * pw + c + 1].sqrt() - 0.5).max(0.5);
            }
        }
        depth
    }

    /// `pixels` in turn around the region's middle, so spacing picks walk
    /// its lines instead of jumping across them.
    fn around(&self, mut pixels: Vec<usize>) -> Vec<usize> {
        if pixels.is_empty() {
            return pixels;
        }
        let n = pixels.len() as f64;
        let (sx, sy) = pixels.iter().fold((0.0, 0.0), |(x, y), &i| {
            (x + (i % self.w) as f64, y + (i / self.w) as f64)
        });
        let (mx, my) = (sx / n, sy / n);
        let angle = |i: usize| ((i / self.w) as f64 - my).atan2((i % self.w) as f64 - mx);
        pixels.sort_by(|&a, &b| angle(a).total_cmp(&angle(b)).then(a.cmp(&b)));
        pixels
    }
}

/// The squared distance transform of one line: `out[i]` is the least
/// `f[j] + (i - j)²` (Felzenszwalb and Huttenlocher's lower envelope).
fn lower_envelope(f: &[f64], out: &mut [f64]) {
    let n = f.len();
    let mut v = vec![0usize; n];
    let mut z = vec![0.0f64; n + 1];
    let mut k = 0usize;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    let meet = |q: usize, p: usize| {
        ((f[q] + (q * q) as f64) - (f[p] + (p * p) as f64)) / (2.0 * (q - p) as f64)
    };
    for q in 1..n {
        let mut s = meet(q, v[k]);
        // `f` is finite everywhere, so this stops at k = 0 at the latest.
        while s <= z[k] {
            k -= 1;
            s = meet(q, v[k]);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f64::INFINITY;
    }
    let mut k = 0usize;
    for (q, slot) in out.iter_mut().enumerate() {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let p = v[k];
        let d = q as f64 - p as f64;
        *slot = f[p] + d * d;
    }
}

/// Points kept at least `gap` apart, checked through a grid of `gap` cells.
struct Spaced {
    gap: f64,
    points: Vec<[f64; 2]>,
    cells: std::collections::HashMap<(i64, i64), Vec<usize>>,
}

impl Spaced {
    fn new(gap: f64) -> Self {
        Self {
            gap,
            points: Vec::new(),
            cells: std::collections::HashMap::new(),
        }
    }

    fn offer(&mut self, p: [f64; 2]) {
        let key = |v: f64| (v / self.gap).floor() as i64;
        let (cx, cy) = (key(p[0]), key(p[1]));
        let g2 = self.gap * self.gap;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(list) = self.cells.get(&(cx + dx, cy + dy))
                    && list.iter().any(|&j| {
                        let q = self.points[j];
                        (q[0] - p[0]).powi(2) + (q[1] - p[1]).powi(2) < g2
                    })
                {
                    return;
                }
            }
        }
        self.cells
            .entry((cx, cy))
            .or_default()
            .push(self.points.len());
        self.points.push(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(side: i32) -> Patch {
        Patch::from_runs([0.0, 0.0], 0.1, (0..side).map(|y| (y, [0, side])))
    }

    #[test]
    fn runs_join_and_the_area_counts_each_pixel_once() {
        let p = Patch::from_runs(
            [1.0, 2.0],
            0.5,
            [(3, [0, 2]), (1, [4, 5]), (3, [2, 3]), (3, [5, 6])],
        );
        assert_eq!(p.first_row, 1);
        assert_eq!(p.rows, vec![vec![[4, 5]], vec![], vec![[0, 3], [5, 6]]]);
        assert!((p.start_mm2() - 5.0 * 0.25).abs() < 1e-12);
    }

    #[test]
    fn depth_is_the_distance_in_from_the_edge() {
        let grid = Grid::of(&square(9)).unwrap();
        let depth = grid.depth();
        // Corner pixel: half a pixel in; centre: 4.5 pixels from each side.
        assert!((depth[0] - 0.5).abs() < 1e-9);
        assert!((depth[4 * 9 + 4] - 4.5).abs() < 1e-9, "{}", depth[40]);
        assert!((depth[4 * 9 + 1] - 1.5).abs() < 1e-9);
    }

    #[test]
    fn inner_points_keep_their_spacing_and_stay_inset() {
        let p = square(40); // 4 mm
        let points = p.inner_points(1.0, 0.3);
        assert!(points.len() >= 8, "{points:?}");
        for (i, a) in points.iter().enumerate() {
            assert!(
                a[0] >= 0.3 && a[0] <= 3.7 && a[1] >= 0.3 && a[1] <= 3.7,
                "{a:?}"
            );
            for b in &points[i + 1..] {
                assert!((a[0] - b[0]).hypot(a[1] - b[1]) >= 0.9 - 1e-9);
            }
        }
    }

    #[test]
    fn a_region_too_narrow_gives_its_middle() {
        let p = square(3);
        let points = p.inner_points(1.0, 0.5);
        assert_eq!(points.len(), 1);
        assert!((points[0][0] - 0.15).abs() < 1e-9 && (points[0][1] - 0.15).abs() < 1e-9);
    }

    #[test]
    fn edge_points_lie_on_the_edge() {
        let p = square(40);
        let points = p.edge_points(1.0);
        assert!(points.len() >= 12 && points.len() <= 18, "{}", points.len());
        for a in &points {
            let edge = a[0] < 0.1 || a[1] < 0.1 || a[0] > 3.9 || a[1] > 3.9;
            assert!(edge, "{a:?}");
        }
    }
}
