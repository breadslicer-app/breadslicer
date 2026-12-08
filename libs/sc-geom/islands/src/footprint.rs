/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A set of plan cells in world millimetres, and the points a caller puts
//! supports on inside it or round its edge.

use std::collections::HashMap;

use crate::runs::Runs;

/// A set of plan cells of side `cell_mm`, in world millimetres.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Footprint {
    cells: Runs,
    cell_mm: f64,
}

/// Largest grid of cells a point query works on: about 1.6 GB of distances.
/// A footprint wider than that (over 600 × 600 mm at a 0.03 mm cell) is past
/// any resin printer's plate; it gets the single middle point.
const MOST_GRID_CELLS: usize = 400_000_000;

/// The step order a walk along a band tries its neighbours in: the four
/// sides first, so the walk keeps to the band, then the corners.
const STEPS: [(i64, i64); 8] = [
    (1, 0),
    (0, 1),
    (-1, 0),
    (0, -1),
    (1, 1),
    (-1, 1),
    (-1, -1),
    (1, -1),
];

/// Closest two returned points may be, as a share of the spacing asked.
const CLOSEST_SHARE: f64 = 0.9;

/// How far a walk goes between two interior points, as a share of the
/// spacing asked: one spacing, so a band of length `L` gives about
/// `L / spacing` points.
const INTERIOR_STRIDE: f64 = 1.0;

/// How far a walk round an edge goes between two boundary points, as a
/// share of the spacing asked.
///
/// Boundary points become supports round the flank of what hangs from an
/// island, each with its own trunk, and a band's trunk is commonly about as
/// wide as the band's spacing (a 1.1 mm trunk at 1.0 mm in the Miniatures
/// preset). Points exactly one spacing apart put those trunks side by side
/// with no room between them, and some cannot be routed at all. A fifth
/// more leaves a trunk's width of room while the count, about
/// `0.83 · perimeter / spacing`, stays well inside the expected range.
const BOUNDARY_STRIDE: f64 = 1.2;

impl Footprint {
    pub(crate) fn new(cells: Runs, cell_mm: f64) -> Self {
        Self { cells, cell_mm }
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Covered area: cells × cell².
    pub fn area_mm2(&self) -> f64 {
        self.cells.cell_count() as f64 * self.cell_mm * self.cell_mm
    }

    /// Cell centres on bands inside the footprint: the first `inset_mm` in
    /// from its edge, the next ones `spacing_mm` further in each, as long as
    /// the footprint is that deep; along each band, points about every
    /// `spacing_mm`, never two closer than 0.9 × `spacing_mm`. A footprint
    /// too narrow for the first band gives its single deepest cell.
    pub fn interior_points(&self, spacing_mm: f64, inset_mm: f64) -> Vec<[f64; 2]> {
        if self.is_empty() || !(spacing_mm.is_finite() && spacing_mm > 0.0) {
            return Vec::new();
        }
        let Some(grid) = Grid::of(&self.cells) else {
            return self.middle_cell();
        };
        let c = self.cell_mm;
        let inset = if inset_mm.is_finite() {
            inset_mm.max(0.0)
        } else {
            0.0
        };
        // Squared distance, in cells, from each cell centre to the nearest
        // centre outside.
        let mut field: Vec<f32> = grid
            .inside
            .iter()
            .map(|&i| if i { f32::INFINITY } else { 0.0 })
            .collect();
        bread_geometry::squared_distances([grid.width, grid.height, 1], &mut field);
        let depth = |n: usize| -> f64 {
            if grid.inside[n] {
                f64::from(field[n]).sqrt() * c - c / 2.0
            } else {
                -c / 2.0
            }
        };
        let mut deepest = (f64::NEG_INFINITY, 0usize);
        for n in 0..field.len() {
            if grid.inside[n] {
                let d = depth(n);
                if d > deepest.0 {
                    deepest = (d, n);
                }
            }
        }
        let slack = 1e-9 * c.max(1.0);
        if deepest.0 < inset - slack {
            return vec![grid.centre(deepest.1, c)];
        }
        // Bands step by at least one cell, so each cell lies on one band.
        let step = spacing_mm.max(c);
        let bands = ((deepest.0 - inset) / step + slack).floor() as usize + 1;
        let mut band_of = vec![u32::MAX; field.len()];
        let mut members: Vec<Vec<usize>> = vec![Vec::new(); bands];
        for (n, band_slot) in band_of.iter_mut().enumerate() {
            if !grid.inside[n] {
                continue;
            }
            let d = depth(n);
            let shallowest = grid.sides(n).map(&depth).fold(f64::INFINITY, f64::min);
            // The band whose depth lies in (shallowest neighbour, this cell].
            let reach = ((d - inset) / step + slack).floor();
            if reach < 0.0 {
                continue;
            }
            let band = reach as usize;
            let t = inset + band as f64 * step;
            if band < bands && shallowest < t - slack {
                *band_slot = band as u32;
                members[band].push(n);
            }
        }
        let mut picker = Picker::new(spacing_mm, INTERIOR_STRIDE);
        let mut seen = vec![false; field.len()];
        for (band, cells) in members.iter().enumerate() {
            for &start in cells {
                if seen[start] {
                    continue;
                }
                let path = grid.walk(start, &mut seen, |m| band_of[m] == band as u32);
                picker.take(path.iter().map(|&n| grid.centre(n, c)));
            }
        }
        if picker.points.is_empty() {
            return vec![grid.centre(deepest.1, c)];
        }
        picker.points
    }

    /// Centres of edge cells (cells with a side open to the outside, holes
    /// included), about every 1.2 × `spacing_mm` round each edge loop (see
    /// `BOUNDARY_STRIDE`), never two closer than 0.9 × `spacing_mm`.
    pub fn boundary_points(&self, spacing_mm: f64) -> Vec<[f64; 2]> {
        if self.is_empty() || !(spacing_mm.is_finite() && spacing_mm > 0.0) {
            return Vec::new();
        }
        let Some(grid) = Grid::of(&self.cells) else {
            return self.middle_cell();
        };
        let c = self.cell_mm;
        let edge: Vec<bool> = (0..grid.inside.len())
            .map(|n| grid.inside[n] && grid.sides(n).any(|m| !grid.inside[m]))
            .collect();
        let mut picker = Picker::new(spacing_mm, BOUNDARY_STRIDE);
        let mut seen = vec![false; edge.len()];
        for n in 0..edge.len() {
            if edge[n] && !seen[n] {
                let path = grid.walk(n, &mut seen, |m| edge[m]);
                picker.take(path.iter().map(|&m| grid.centre(m, c)));
            }
        }
        picker.points
    }

    /// The centre of the middle stored cell, for footprints too large to
    /// grid.
    fn middle_cell(&self) -> Vec<[f64; 2]> {
        let spans: Vec<(i32, [i32; 2])> = self.cells.iter().collect();
        let Some(&(j, s)) = spans.get(spans.len() / 2) else {
            return Vec::new();
        };
        let i = s[0] + (s[1] - s[0]) / 2;
        vec![[
            (f64::from(i) + 0.5) * self.cell_mm,
            (f64::from(j) + 0.5) * self.cell_mm,
        ]]
    }
}

/// A footprint drawn on a dense grid with one empty cell of margin all round.
struct Grid {
    width: usize,
    height: usize,
    col0: i64,
    row0: i64,
    inside: Vec<bool>,
}

impl Grid {
    fn of(cells: &Runs) -> Option<Self> {
        let [lo, hi] = cells.column_bounds()?;
        let width = (hi - lo) as usize + 2;
        let height = cells.row_count() + 2;
        let total = width.checked_mul(height)?;
        if total > MOST_GRID_CELLS {
            return None;
        }
        let col0 = i64::from(lo) - 1;
        let row0 = i64::from(cells.first_row()) - 1;
        let mut inside = vec![false; total];
        for (j, s) in cells.iter() {
            let r = (i64::from(j) - row0) as usize;
            for i in s[0]..s[1] {
                inside[r * width + (i64::from(i) - col0) as usize] = true;
            }
        }
        Some(Self {
            width,
            height,
            col0,
            row0,
            inside,
        })
    }

    fn centre(&self, n: usize, c: f64) -> [f64; 2] {
        let i = (n % self.width) as i64 + self.col0;
        let j = (n / self.width) as i64 + self.row0;
        [(i as f64 + 0.5) * c, (j as f64 + 0.5) * c]
    }

    fn step(&self, n: usize, (dx, dy): (i64, i64)) -> Option<usize> {
        let x = (n % self.width) as i64 + dx;
        let y = (n / self.width) as i64 + dy;
        (x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height)
            .then(|| y as usize * self.width + x as usize)
    }

    /// The four side neighbours that exist.
    fn sides(&self, n: usize) -> impl Iterator<Item = usize> + '_ {
        STEPS[..4].iter().filter_map(move |&s| self.step(n, s))
    }

    /// The cells reachable from `start` through side or corner steps among
    /// those `keep` accepts, in depth-first order: along a thin band that
    /// order follows the band round.
    fn walk(&self, start: usize, seen: &mut [bool], keep: impl Fn(usize) -> bool) -> Vec<usize> {
        let mut path = Vec::new();
        let mut stack = vec![start];
        while let Some(n) = stack.pop() {
            if seen[n] {
                continue;
            }
            seen[n] = true;
            path.push(n);
            for &s in STEPS.iter().rev() {
                if let Some(m) = self.step(n, s)
                    && !seen[m]
                    && keep(m)
                {
                    stack.push(m);
                }
            }
        }
        path
    }
}

/// Picks points along walks, about every `stride`, keeping every pair at
/// least [`CLOSEST_SHARE`] × `spacing` apart.
struct Picker {
    spacing: f64,
    /// Walk length between two picks.
    stride: f64,
    closest: f64,
    points: Vec<[f64; 2]>,
    buckets: HashMap<(i64, i64), Vec<usize>>,
}

impl Picker {
    fn new(spacing: f64, stride: f64) -> Self {
        Self {
            spacing,
            stride: stride * spacing,
            closest: CLOSEST_SHARE * spacing,
            points: Vec::new(),
            buckets: HashMap::new(),
        }
    }

    fn bucket(&self, p: [f64; 2]) -> (i64, i64) {
        (
            (p[0] / self.spacing).floor() as i64,
            (p[1] / self.spacing).floor() as i64,
        )
    }

    fn clear_of_others(&self, p: [f64; 2]) -> bool {
        let (bx, by) = self.bucket(p);
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(list) = self.buckets.get(&(bx + dx, by + dy)) {
                    for &k in list {
                        let q = self.points[k];
                        if (q[0] - p[0]).hypot(q[1] - p[1]) < self.closest {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    /// Walks `path`, taking a point once it has gone `stride` since the last
    /// one taken (the first one at once) and no point taken lies too close.
    fn take(&mut self, path: impl Iterator<Item = [f64; 2]>) {
        let mut travelled = f64::INFINITY;
        let mut last: Option<[f64; 2]> = None;
        for p in path {
            if let Some(l) = last {
                travelled += (p[0] - l[0]).hypot(p[1] - l[1]);
            }
            last = Some(p);
            if travelled >= self.stride && self.clear_of_others(p) {
                let b = self.bucket(p);
                self.buckets.entry(b).or_default().push(self.points.len());
                self.points.push(p);
                travelled = 0.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::RunsBuilder;

    fn square(cells: i32) -> Footprint {
        let mut b = RunsBuilder::new();
        for j in 0..cells {
            b.push(j, [0, cells]);
        }
        Footprint::new(b.finish(), 0.1)
    }

    fn apart(points: &[[f64; 2]], gap: f64) -> bool {
        points.iter().enumerate().all(|(i, p)| {
            points[i + 1..]
                .iter()
                .all(|q| (q[0] - p[0]).hypot(q[1] - p[1]) >= gap)
        })
    }

    #[test]
    fn a_square_gets_interior_points_on_bands_inside_it() {
        let f = square(40);
        let points = f.interior_points(1.0, 0.3);
        assert!(points.len() >= 8, "{}", points.len());
        for p in &points {
            assert!(
                (0.3..=3.7).contains(&p[0]) && (0.3..=3.7).contains(&p[1]),
                "{p:?}"
            );
        }
        assert!(apart(&points, 0.9));
    }

    #[test]
    fn a_narrow_footprint_gives_its_middle_cell() {
        let f = square(3);
        let points = f.interior_points(1.0, 0.5);
        assert_eq!(points.len(), 1);
        assert!((points[0][0] - 0.15).abs() < 1e-9 && (points[0][1] - 0.15).abs() < 1e-9);
    }

    #[test]
    fn a_square_gets_boundary_points_round_its_edge() {
        let f = square(40);
        let points = f.boundary_points(1.0);
        assert!((12..=18).contains(&points.len()), "{}", points.len());
        for p in &points {
            let edge = p[0].min(p[1]).min(4.0 - p[0]).min(4.0 - p[1]);
            assert!(edge <= 0.1, "{p:?}");
        }
        assert!(apart(&points, 0.9));
    }

    #[test]
    fn no_points_without_cells_or_spacing() {
        assert!(Footprint::default().interior_points(1.0, 0.3).is_empty());
        assert!(Footprint::default().boundary_points(1.0).is_empty());
        let f = square(10);
        assert!(f.interior_points(0.0, 0.3).is_empty());
        assert!(f.interior_points(f64::NAN, 0.3).is_empty());
        assert!(f.boundary_points(-1.0).is_empty());
    }

    #[test]
    fn a_long_band_yields_about_one_point_per_spacing() {
        // A 20 × 4 mm strip: band 0 at 0.3 mm in is a loop about
        // 2·(19.3 + 3.3) mm long.
        let mut b = RunsBuilder::new();
        for j in 0..40 {
            b.push(j, [0, 200]);
        }
        let f = Footprint::new(b.finish(), 0.1);
        let points = f.interior_points(1.0, 0.3);
        let band0 = points
            .iter()
            .filter(|p| p[0].min(p[1]).min(20.0 - p[0]).min(4.0 - p[1]) < 0.5)
            .count() as f64;
        let expected = 2.0 * (19.3 + 3.3);
        assert!(band0 > 0.6 * expected && band0 < 1.4 * expected, "{band0}");
        assert!(apart(&points, 0.9));
    }
}
