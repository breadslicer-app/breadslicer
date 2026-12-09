/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What a generation follows: a support preset's rules by zone, with the
//! profiles they name, and the print's layer and pixel.

use crate::forces::Bracing;
use crate::model::{Profile, Raft};

/// One zone's rule: its supports' profile (an index into
/// [`Rules::profiles`]) and how far apart they stand.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoneRule {
    pub profile: usize,
    pub spacing_mm: f64,
    pub min_area_mm2: f64,
}

/// Islands whose first layer covers at least `min_area_mm2` take this.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IslandBand {
    pub min_area_mm2: f64,
    pub profile: usize,
    pub spacing_mm: f64,
}

/// Islands whose body holds at least `min_volume_mm3` take these round
/// their flank, `height_mm` above their first layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reinforcement {
    pub min_volume_mm3: f64,
    pub height_mm: f64,
    pub profile: usize,
    pub spacing_mm: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub profiles: Vec<Profile>,
    /// Faces leaning more than `overhang_deg` from a wall.
    pub overhang_deg: f64,
    pub overhang: Option<ZoneRule>,
    pub stabilization: Option<ZoneRule>,
    /// By least area, the largest first.
    pub island_bands: Vec<IslandBand>,
    pub reinforcement: Vec<Reinforcement>,
    /// Islands under both are left alone: (volume mm³, height mm).
    pub ignore_small_islands: Option<(f64, f64)>,
    /// The grid pillars stand on, this far apart; none without.
    pub grid_mm: Option<f64>,
    /// How far down a support may stand on the model below.
    pub search_ground_mm: f64,
    /// Every support stands on the plate.
    pub plate_only: bool,
    pub raft: Raft,
    /// The preset's braces; none without.
    pub bracing: Option<Bracing>,
    pub layer_mm: f64,
    pub pixel_mm: f64,
}

impl Rules {
    /// The band an island of `area_mm2` falls in.
    pub fn island_band(&self, area_mm2: f64) -> Option<&IslandBand> {
        self.island_bands
            .iter()
            .filter(|b| area_mm2 >= b.min_area_mm2)
            .max_by(|a, b| a.min_area_mm2.total_cmp(&b.min_area_mm2))
    }

    /// The thinnest tip's profile, for what nothing else fits.
    pub fn thinnest(&self) -> usize {
        (0..self.profiles.len())
            .min_by(|&a, &b| {
                self.profiles[a]
                    .tip
                    .diameter_mm
                    .total_cmp(&self.profiles[b].tip.diameter_mm)
            })
            .unwrap_or(0)
    }
}
