/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Following what hangs from a free start, layer after layer.
//!
//! The hanging part is kept as a set of regions of the current layer. A
//! region of the next layer that stands on it belongs to it unless it also
//! stands on something else; the first layer where that happens (the island
//! has joined the rest of the model) or where nothing stands on it any more
//! ends the part, below that layer.

use crate::layer::{Layer, Links};
use crate::runs::Runs;

/// What to collect while following.
#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    /// Asked section heights with the layer offset each is read at.
    pub(crate) sections: Vec<(f64, u32)>,
    /// Highest of those offsets (0 without sections).
    pub(crate) last_offset: u32,
    /// Volume past which following may stop, once every section is passed.
    pub(crate) enough_mm3: f64,
    /// Volume of one cell one layer high.
    pub(crate) cell_mm3: f64,
}

impl Wanted {
    pub(crate) fn new(heights: &[f64], enough_mm3: f64, h: f64, c: f64) -> Self {
        let sections: Vec<(f64, u32)> = heights
            .iter()
            .filter(|s| s.is_finite() && **s > 0.0)
            .map(|&s| {
                (
                    s,
                    ((s / h).round().max(1.0)).min(f64::from(u32::MAX)) as u32,
                )
            })
            .collect();
        let last_offset = sections.iter().map(|s| s.1).max().unwrap_or(0);
        Self {
            sections,
            last_offset,
            enough_mm3,
            cell_mm3: c * c * h,
        }
    }
}

/// A hanging part being followed.
#[derive(Debug)]
pub(crate) struct Follower {
    /// Index of its start in the scan's list.
    pub(crate) start: usize,
    /// Its regions in the last included layer (sorted).
    regions: Vec<u32>,
    /// Layers included so far.
    layers: u32,
    /// Cells over all included layers.
    cells: u64,
    sections: Vec<Option<Runs>>,
}

/// What a finished follower measured.
#[derive(Debug)]
pub(crate) struct Followed {
    pub(crate) volume_mm3: f64,
    pub(crate) layers: u32,
    /// Asked height with the cells there, for each section reached.
    pub(crate) sections: Vec<(f64, Runs)>,
}

impl Follower {
    /// Starts on the regions of the start's own layer that hold it.
    pub(crate) fn new(start: usize, regions: Vec<u32>, layer: &Layer, wanted: &Wanted) -> Self {
        let cells = regions
            .iter()
            .map(|&r| layer.region_cells[r as usize])
            .sum();
        Self {
            start,
            regions,
            layers: 1,
            cells,
            sections: vec![None; wanted.sections.len()],
        }
    }

    /// Takes the next layer (`links` tie its regions to the current ones).
    /// Returns false when the part ended below it.
    pub(crate) fn step(&mut self, links: &Links, layer: &Layer, wanted: &Wanted) -> bool {
        let mut next: Vec<u32> = Vec::new();
        for &r in &self.regions {
            next.extend_from_slice(links.up.get(r));
        }
        if next.is_empty() {
            return false;
        }
        next.sort_unstable();
        next.dedup();
        for &d in &next {
            if links
                .down
                .get(d)
                .iter()
                .any(|b| self.regions.binary_search(b).is_err())
            {
                return false;
            }
        }
        let offset = self.layers;
        self.layers += 1;
        self.cells += next
            .iter()
            .map(|&d| layer.region_cells[d as usize])
            .sum::<u64>();
        let mut taken: Option<Runs> = None;
        for (slot, &(_, at)) in self.sections.iter_mut().zip(&wanted.sections) {
            if at == offset {
                let cells = taken.get_or_insert_with(|| layer.cells_of(&next));
                *slot = Some(cells.clone());
            }
        }
        self.regions = next;
        true
    }

    fn volume(&self, wanted: &Wanted) -> f64 {
        self.cells as f64 * wanted.cell_mm3
    }

    /// Whether following may stop here: enough volume and every section
    /// passed.
    pub(crate) fn has_enough(&self, wanted: &Wanted) -> bool {
        self.layers > wanted.last_offset && self.volume(wanted) >= wanted.enough_mm3
    }

    pub(crate) fn finish(self, wanted: &Wanted) -> Followed {
        let volume_mm3 = self.volume(wanted);
        let sections = self
            .sections
            .into_iter()
            .zip(&wanted.sections)
            .filter_map(|(cells, &(height, _))| cells.map(|c| (height, c)))
            .collect();
        Followed {
            volume_mm3,
            layers: self.layers,
            sections,
        }
    }
}
