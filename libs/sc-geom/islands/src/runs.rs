/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Sets of plan cells kept row by row as runs of whole cells.
//!
//! Cell `(i, j)` is the square `[i·c, (i+1)·c) × [j·c, (j+1)·c)` of the
//! world plan, centred at `((i+0.5)·c, (j+0.5)·c)`. A run `[a, b)` of row
//! `j` holds the cells `a..b` of that row. Runs of one row are sorted, never
//! overlap and never touch (touching runs are joined). Memory grows with the
//! number of runs, i.e. with the boundary of the cross-section, not with its
//! area.

/// A set of cells, row by row.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Runs {
    /// Row of the first stored row.
    row0: i32,
    /// `spans[starts[r]..starts[r + 1]]` are the runs of row `row0 + r`.
    /// Empty when the set is empty.
    starts: Vec<u32>,
    spans: Vec<[i32; 2]>,
}

impl Runs {
    pub(crate) fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Number of stored rows (empty rows in between included).
    pub(crate) fn row_count(&self) -> usize {
        self.starts.len().saturating_sub(1)
    }

    /// First stored row.
    pub(crate) fn first_row(&self) -> i32 {
        self.row0
    }

    /// One past the last stored row.
    pub(crate) fn end_row(&self) -> i32 {
        self.row0 + self.row_count() as i32
    }

    /// Indices into [`Runs::spans`] of the runs of row `j`.
    pub(crate) fn row_range(&self, j: i32) -> std::ops::Range<usize> {
        let r = i64::from(j) - i64::from(self.row0);
        if r < 0 || r >= self.row_count() as i64 {
            return 0..0;
        }
        let r = r as usize;
        self.starts[r] as usize..self.starts[r + 1] as usize
    }

    /// The runs of row `j` (empty outside the stored rows).
    pub(crate) fn row(&self, j: i32) -> &[[i32; 2]] {
        &self.spans[self.row_range(j)]
    }

    /// All runs, row after row.
    pub(crate) fn spans(&self) -> &[[i32; 2]] {
        &self.spans
    }

    /// Every run with its row, row after row.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (i32, [i32; 2])> + '_ {
        (0..self.row_count()).flat_map(move |r| {
            let j = self.row0 + r as i32;
            self.spans[self.starts[r] as usize..self.starts[r + 1] as usize]
                .iter()
                .map(move |s| (j, *s))
        })
    }

    /// Number of cells.
    pub(crate) fn cell_count(&self) -> u64 {
        self.spans.iter().map(|s| (s[1] - s[0]) as u64).sum()
    }

    /// Smallest and one-past-largest column, or `None` when empty.
    pub(crate) fn column_bounds(&self) -> Option<[i32; 2]> {
        let lo = self.spans.iter().map(|s| s[0]).min()?;
        let hi = self.spans.iter().map(|s| s[1]).max()?;
        Some([lo, hi])
    }

    /// Whether cell `(i, j)` is in the set.
    pub(crate) fn contains(&self, i: i32, j: i32) -> bool {
        let row = self.row(j);
        let at = row.partition_point(|s| s[1] <= i);
        at < row.len() && row[at][0] <= i
    }
}

/// Builds a [`Runs`] from runs given in row order, left to right.
#[derive(Debug, Default)]
pub(crate) struct RunsBuilder {
    runs: Runs,
}

impl RunsBuilder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds run `span` to row `j`. Rows come in increasing order, and runs of
    /// one row from left to right; a run touching the previous one of the
    /// same row is joined to it. Empty runs are ignored.
    pub(crate) fn push(&mut self, j: i32, span: [i32; 2]) {
        if span[1] <= span[0] {
            return;
        }
        let runs = &mut self.runs;
        if runs.starts.is_empty() {
            runs.row0 = j;
            runs.starts.push(0);
        }
        while runs.end_row() <= j {
            runs.starts.push(runs.spans.len() as u32);
        }
        let row_start = runs.starts[runs.starts.len() - 2] as usize;
        if runs.spans.len() > row_start
            && let Some(last) = runs.spans.last_mut()
            && span[0] <= last[1]
        {
            last[1] = last[1].max(span[1]);
        } else {
            runs.spans.push(span);
        }
        let count = runs.spans.len() as u32;
        if let Some(end) = runs.starts.last_mut() {
            *end = count;
        }
    }

    pub(crate) fn finish(self) -> Runs {
        self.runs
    }
}

/// Sorts `list` and joins overlapping or touching runs, in place.
pub(crate) fn merge(list: &mut Vec<[i32; 2]>) {
    if list.len() < 2 {
        return;
    }
    list.sort_unstable();
    let mut w = 0;
    for r in 1..list.len() {
        let s = list[r];
        if s[0] <= list[w][1] {
            list[w][1] = list[w][1].max(s[1]);
        } else {
            w += 1;
            list[w] = s;
        }
    }
    list.truncate(w + 1);
}

/// The parts of run `span` not covered by the sorted, disjoint `cover`,
/// passed to `emit` from left to right.
pub(crate) fn subtract_one(span: [i32; 2], cover: &[[i32; 2]], mut emit: impl FnMut([i32; 2])) {
    let mut from = span[0];
    let first = cover.partition_point(|c| c[1] <= span[0]);
    for c in &cover[first..] {
        if c[0] >= span[1] {
            break;
        }
        if c[0] > from {
            emit([from, c[0]]);
        }
        from = from.max(c[1]);
        if from >= span[1] {
            return;
        }
    }
    if from < span[1] {
        emit([from, span[1]]);
    }
}

/// The cells common to two sorted, disjoint run lists, appended to `out`.
pub(crate) fn intersect(a: &[[i32; 2]], b: &[[i32; 2]], out: &mut Vec<[i32; 2]>) {
    let (mut i, mut k) = (0, 0);
    while i < a.len() && k < b.len() {
        let lo = a[i][0].max(b[k][0]);
        let hi = a[i][1].min(b[k][1]);
        if lo < hi {
            out.push([lo, hi]);
        }
        if a[i][1] < b[k][1] {
            i += 1;
        } else {
            k += 1;
        }
    }
}

/// Number of cells of `a` not in `b` (both sorted and disjoint).
pub(crate) fn count_outside(a: &[[i32; 2]], b: &[[i32; 2]]) -> u64 {
    let mut n = 0u64;
    for s in a {
        subtract_one(*s, b, |p| n += (p[1] - p[0]) as u64);
    }
    n
}

/// Disjoint sets over run indices. The smallest index of a set is its root,
/// so labels follow the order the runs are stored in, whatever the order of
/// the unions.
#[derive(Debug)]
pub(crate) struct Sets {
    parent: Vec<u32>,
}

impl Sets {
    pub(crate) fn new(n: usize) -> Self {
        Self {
            parent: (0..n as u32).collect(),
        }
    }

    fn root(&mut self, mut a: u32) -> u32 {
        while self.parent[a as usize] != a {
            let up = self.parent[self.parent[a as usize] as usize];
            self.parent[a as usize] = up;
            a = up;
        }
        a
    }

    pub(crate) fn join(&mut self, a: u32, b: u32) {
        let (ra, rb) = (self.root(a), self.root(b));
        if ra != rb {
            let (lo, hi) = (ra.min(rb), ra.max(rb));
            self.parent[hi as usize] = lo;
        }
    }

    /// A label per element, numbered 0.. in order of first appearance, and
    /// the number of labels.
    pub(crate) fn labels(mut self) -> (Vec<u32>, usize) {
        let n = self.parent.len();
        let mut label = vec![u32::MAX; n];
        let mut out = vec![0u32; n];
        let mut next = 0u32;
        for e in 0..n as u32 {
            let r = self.root(e) as usize;
            if label[r] == u32::MAX {
                label[r] = next;
                next += 1;
            }
            out[e as usize] = label[r];
        }
        (out, next as usize)
    }
}

/// How cells of neighbouring rows join a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Touch {
    /// Through a shared side only.
    Side,
    /// Through a side or a corner.
    Corner,
}

/// Groups the runs of `cells` into connected regions: a label per run (in
/// order of first appearance) and the number of regions.
pub(crate) fn regions(cells: &Runs, touch: Touch) -> (Vec<u32>, usize) {
    let slack = match touch {
        Touch::Side => 0,
        Touch::Corner => 1,
    };
    let mut sets = Sets::new(cells.spans.len());
    for j in cells.first_row()..cells.end_row().saturating_sub(1) {
        let a = cells.row_range(j);
        let b = cells.row_range(j + 1);
        let (mut i, mut k) = (a.start, b.start);
        while i < a.end && k < b.end {
            let (x, y) = (cells.spans[i], cells.spans[k]);
            if x[0] < y[1] + slack && y[0] < x[1] + slack {
                sets.join(i as u32, k as u32);
            }
            if x[1] < y[1] {
                i += 1;
            } else {
                k += 1;
            }
        }
    }
    sets.labels()
}

/// Lists of `u32` addressed by index, stored flat.
#[derive(Debug, Default)]
pub(crate) struct Lists {
    offsets: Vec<u32>,
    items: Vec<u32>,
}

impl Lists {
    /// Lists for `count` keys from `(key, item)` pairs sorted by key.
    pub(crate) fn from_sorted(count: usize, pairs: impl Iterator<Item = (u32, u32)>) -> Self {
        let mut offsets = vec![0u32; count + 1];
        let mut items = Vec::new();
        for (key, item) in pairs {
            offsets[key as usize + 1] += 1;
            items.push(item);
        }
        for i in 0..count {
            offsets[i + 1] += offsets[i];
        }
        Self { offsets, items }
    }

    pub(crate) fn get(&self, key: u32) -> &[u32] {
        let k = key as usize;
        if k + 1 >= self.offsets.len() {
            return &[];
        }
        &self.items[self.offsets[k] as usize..self.offsets[k + 1] as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_builder_joins_touching_runs_and_fills_gaps() {
        let mut b = RunsBuilder::new();
        b.push(3, [0, 2]);
        b.push(3, [2, 4]);
        b.push(5, [1, 3]);
        let r = b.finish();
        assert_eq!(r.first_row(), 3);
        assert_eq!(r.end_row(), 6);
        assert_eq!(r.row(3), &[[0, 4]]);
        assert!(r.row(4).is_empty());
        assert_eq!(r.row(5), &[[1, 3]]);
        assert_eq!(r.cell_count(), 6);
        assert!(r.contains(3, 3) && !r.contains(4, 3) && !r.contains(0, 5));
    }

    #[test]
    fn subtraction_and_intersection_work_on_sorted_runs() {
        let mut pieces = Vec::new();
        subtract_one([0, 10], &[[2, 3], [5, 7], [9, 12]], |p| pieces.push(p));
        assert_eq!(pieces, vec![[0, 2], [3, 5], [7, 9]]);
        let mut both = Vec::new();
        intersect(&[[0, 4], [6, 9]], &[[3, 7]], &mut both);
        assert_eq!(both, vec![[3, 4], [6, 7]]);
        assert_eq!(count_outside(&[[0, 10]], &[[2, 5]]), 7);
        let mut list = vec![[5, 6], [0, 2], [2, 3], [1, 2]];
        merge(&mut list);
        assert_eq!(list, vec![[0, 3], [5, 6]]);
    }

    #[test]
    fn corners_join_regions_only_when_asked() {
        let mut b = RunsBuilder::new();
        b.push(0, [0, 1]);
        b.push(1, [1, 2]);
        let r = b.finish();
        assert_eq!(regions(&r, Touch::Side).1, 2);
        assert_eq!(regions(&r, Touch::Corner).1, 1);
    }
}
