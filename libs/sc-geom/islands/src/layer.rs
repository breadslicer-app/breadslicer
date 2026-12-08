/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What one layer holds: its regions, how they rest on the layer below, and
//! the island starts it brings.

use crate::runs::{
    Lists, Runs, RunsBuilder, Touch, count_outside, intersect, merge, regions, subtract_one,
};

/// One sliced layer with its regions: groups of solid cells joined through
/// shared sides.
#[derive(Debug)]
pub(crate) struct Layer {
    pub(crate) cells: Runs,
    /// The region of each run of `cells`.
    pub(crate) region_of_run: Vec<u32>,
    /// Number of cells of each region.
    pub(crate) region_cells: Vec<u64>,
}

impl Layer {
    pub(crate) fn new(cells: Runs) -> Self {
        let (region_of_run, count) = regions(&cells, Touch::Side);
        let mut region_cells = vec![0u64; count];
        for (s, &r) in cells.spans().iter().zip(&region_of_run) {
            region_cells[r as usize] += (s[1] - s[0]) as u64;
        }
        Self {
            cells,
            region_of_run,
            region_cells,
        }
    }

    /// The cells of the given regions (sorted region numbers).
    pub(crate) fn cells_of(&self, chosen: &[u32]) -> Runs {
        let mut out = RunsBuilder::new();
        for (n, (j, s)) in self.cells.iter().enumerate() {
            if chosen.binary_search(&self.region_of_run[n]).is_ok() {
                out.push(j, s);
            }
        }
        out.finish()
    }
}

/// Cells added to the hold distance when it is read on the grid.
///
/// A sampled cell stands for material up to half a cell round its centre,
/// so where a layer's edge really lies is known to half a cell; reading the
/// hold distance half a cell wider gives that edge the benefit of the doubt,
/// and the result stays within half a cell of the exact rule along an edge.
/// A full cell was measured too: it hides the one-layer ledges a flank
/// leaning out at the rule's angle shows every few layers, but it also lets
/// a ledge that does stick out past the hold distance go unseen on some
/// layers, and it brought the island count of reference miniatures about
/// 40 % under the scan this one replaces, where half a cell lands within
/// about 10 %.
const HOLD_SLACK_CELLS: f64 = 0.5;

/// The plan neighbourhood within which material of the layer below holds a
/// cell.
///
/// A cell is held when a solid cell of the layer below has its centre within
/// `r + c/2` of the cell's centre ([`HOLD_SLACK_CELLS`]).
#[derive(Debug, Clone)]
pub(crate) struct Reach {
    /// Half-width in cells at each row offset `dy = index − radius`.
    half_widths: Vec<i32>,
}

impl Reach {
    pub(crate) fn new(hold_mm: f64, c: f64) -> Self {
        let limit = hold_mm / c + HOLD_SLACK_CELLS;
        // A hair over the limit, so a neighbour exactly at it counts.
        let limit2 = limit * limit * (1.0 + 1e-9);
        let radius = limit.floor() as i32;
        let half_widths = (-radius..=radius)
            .map(|dy| {
                let left = limit2 - f64::from(dy * dy);
                left.max(0.0).sqrt().floor() as i32
            })
            .collect();
        Self { half_widths }
    }

    fn radius(&self) -> i32 {
        (self.half_widths.len() / 2) as i32
    }

    /// The cells of `below` that hold row `j`, widened by the reach, into
    /// `out` (sorted, joined).
    fn held_row(&self, below: &Runs, j: i32, out: &mut Vec<[i32; 2]>) {
        out.clear();
        let radius = self.radius();
        for (n, &w) in self.half_widths.iter().enumerate() {
            let dy = n as i32 - radius;
            for s in below.row(j + dy) {
                out.push([s[0] - w, s[1] + w]);
            }
        }
        merge(out);
    }
}

/// An island start as one layer sees it.
#[derive(Debug)]
pub(crate) struct Found {
    /// The start's own cells.
    pub(crate) cells: Runs,
    /// The regions of its layer that hold its cells.
    pub(crate) regions: Vec<u32>,
    /// Whether one of those regions also stands on the layer below.
    pub(crate) attached: bool,
    pub(crate) own_cells: u64,
    pub(crate) growth_cells: u64,
    /// Plan point of the anchor (mm).
    pub(crate) plan: [f64; 2],
}

/// How the regions of a layer and the layer below overlap.
#[derive(Debug, Default)]
pub(crate) struct Links {
    /// For each region below, the regions of this layer standing on it.
    pub(crate) up: Lists,
    /// For each region of this layer, the regions below it stands on.
    pub(crate) down: Lists,
}

/// The result of reading one layer against its neighbours.
#[derive(Debug)]
pub(crate) struct Analysis {
    /// Island starts, by first row then first column.
    pub(crate) found: Vec<Found>,
    pub(crate) links: Links,
}

/// Reads `this` layer: which regions stand on `below` (`None` under the
/// lowest layer), and its island starts, each measured against `above`, the
/// layer the growth is read on.
pub(crate) fn analyse(
    below: Option<&Layer>,
    this: &Layer,
    above: &Layer,
    reach: &Reach,
    spread: i32,
    c: f64,
) -> Analysis {
    let links = below.map(|b| link(b, this)).unwrap_or_default();

    // Solid cells that nothing below holds, each with the run it came from.
    let mut loose = RunsBuilder::new();
    let mut source = Vec::new();
    let mut held = Vec::new();
    for j in this.cells.first_row()..this.cells.end_row() {
        let range = this.cells.row_range(j);
        if range.is_empty() {
            continue;
        }
        match below {
            Some(b) => reach.held_row(&b.cells, j, &mut held),
            None => held.clear(),
        }
        for run in range {
            subtract_one(this.cells.spans()[run], &held, |piece| {
                loose.push(j, piece);
                source.push(run as u32);
            });
        }
    }
    let loose = loose.finish();
    let (group_of_run, groups) = regions(&loose, Touch::Corner);

    let mut builders: Vec<RunsBuilder> = (0..groups).map(|_| RunsBuilder::new()).collect();
    let mut touched: Vec<Vec<u32>> = vec![Vec::new(); groups];
    for (n, (j, s)) in loose.iter().enumerate() {
        let g = group_of_run[n] as usize;
        builders[g].push(j, s);
        touched[g].push(this.region_of_run[source[n] as usize]);
    }
    let found = builders
        .into_iter()
        .zip(touched)
        .map(|(cells, mut regions)| {
            let cells = cells.finish();
            regions.sort_unstable();
            regions.dedup();
            let attached = regions.iter().any(|&r| !links.down.get(r).is_empty());
            let own_cells = cells.cell_count();
            let growth_cells =
                growth(&cells, &above.cells, below.map(|b| &b.cells), spread).max(own_cells);
            let plan = anchor_plan(&cells, c);
            Found {
                cells,
                regions,
                attached,
                own_cells,
                growth_cells,
                plan,
            }
        })
        .collect();
    Analysis { found, links }
}

/// The overlaps between the regions of `below` and those of `this`.
fn link(below: &Layer, this: &Layer) -> Links {
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let from = this.cells.first_row().max(below.cells.first_row());
    let to = this.cells.end_row().min(below.cells.end_row());
    for j in from..to {
        let a = below.cells.row_range(j);
        let b = this.cells.row_range(j);
        let (mut i, mut k) = (a.start, b.start);
        while i < a.end && k < b.end {
            let (x, y) = (below.cells.spans()[i], this.cells.spans()[k]);
            if x[0] < y[1] && y[0] < x[1] {
                pairs.push((below.region_of_run[i], this.region_of_run[k]));
            }
            if x[1] < y[1] {
                i += 1;
            } else {
                k += 1;
            }
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    let up = Lists::from_sorted(below.region_cells.len(), pairs.iter().copied());
    let mut flipped: Vec<(u32, u32)> = pairs.iter().map(|&(a, b)| (b, a)).collect();
    flipped.sort_unstable();
    let down = Lists::from_sorted(this.region_cells.len(), flipped.into_iter());
    Links { up, down }
}

/// New material over a start: the cells of `above` within `spread` cells
/// (in both directions) of the start's cells that were not solid in
/// `below`.
fn growth(cells: &Runs, above: &Runs, below: Option<&Runs>, spread: i32) -> u64 {
    let mut grown = Vec::new();
    let mut common = Vec::new();
    let mut n = 0u64;
    for j in cells.first_row() - spread..cells.end_row() + spread {
        let over = above.row(j);
        if over.is_empty() {
            continue;
        }
        grown.clear();
        for dy in -spread..=spread {
            for s in cells.row(j + dy) {
                grown.push([s[0] - spread, s[1] + spread]);
            }
        }
        if grown.is_empty() {
            continue;
        }
        merge(&mut grown);
        common.clear();
        intersect(&grown, over, &mut common);
        n += match below {
            Some(b) => count_outside(&common, b.row(j)),
            None => common.iter().map(|s| (s[1] - s[0]) as u64).sum(),
        };
    }
    n
}

/// The plan point a single support would take: the centroid of the cells
/// when it falls inside one of them, else the centre of the cell nearest to
/// it (the first in row order on a tie), so a ring gets a point on itself.
pub(crate) fn anchor_plan(cells: &Runs, c: f64) -> [f64; 2] {
    let mut sx = 0.0;
    let mut sy = 0.0;
    let mut n = 0.0;
    for (j, s) in cells.iter() {
        let len = f64::from(s[1] - s[0]);
        // Sum of the column centres s0 + 0.5 .. s1 − 0.5.
        sx += len * (f64::from(s[0]) + f64::from(s[1])) / 2.0;
        sy += len * (f64::from(j) + 0.5);
        n += len;
    }
    if n == 0.0 {
        return [0.0, 0.0];
    }
    let (gx, gy) = (sx / n, sy / n);
    let (ci, cj) = (gx.floor(), gy.floor());
    if cells.contains(ci as i32, cj as i32) {
        return [gx * c, gy * c];
    }
    let mut best = f64::INFINITY;
    let mut at = [0.0, 0.0];
    for (j, s) in cells.iter() {
        let col = (gx - 0.5)
            .round()
            .clamp(f64::from(s[0]), f64::from(s[1] - 1));
        let (dx, dy) = (col + 0.5 - gx, f64::from(j) + 0.5 - gy);
        let d = dx * dx + dy * dy;
        if d < best {
            best = d;
            at = [(col + 0.5) * c, (f64::from(j) + 0.5) * c];
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reach_is_the_hold_distance_and_half_a_cell() {
        // r = c: the limit is 1.5 cells, so the 3 × 3 block.
        assert_eq!(Reach::new(0.1, 0.1).half_widths, vec![1, 1, 1]);
        // r = 0: only the cell itself.
        assert_eq!(Reach::new(0.0, 0.1).half_widths, vec![0]);
        // r = 2c: limit 2.5 cells.
        assert_eq!(Reach::new(0.2, 0.1).half_widths, vec![1, 2, 2, 2, 1]);
    }

    #[test]
    fn a_ring_takes_its_anchor_on_itself() {
        let mut b = RunsBuilder::new();
        for j in 0..10 {
            if !(3..7).contains(&j) {
                b.push(j, [0, 10]);
            } else {
                b.push(j, [0, 3]);
                b.push(j, [7, 10]);
            }
        }
        let ring = b.finish();
        let p = anchor_plan(&ring, 0.1);
        let (i, j) = ((p[0] / 0.1).floor() as i32, (p[1] / 0.1).floor() as i32);
        assert!(ring.contains(i, j), "{p:?}");
    }
}
