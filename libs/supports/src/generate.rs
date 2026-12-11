/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! One model's supports, from its posed mesh: the surface read by zone,
//! its islands found, the tips placed, and each tip's way down.

use bread_geometry::Tree;
use bread_islands::{HangingQuery, IslandStart, ScanControl, ScanSettings};

use crate::model::SupportSet;
use crate::place::{Candidate, KeepOut, PlaceInput, place};
use crate::route::{Unplaced, route};
use crate::rules::Rules;
use crate::surface::{Surface, SurfaceAsk};

/// What a generation made, and what it found on the way.
#[derive(Debug, Clone)]
pub struct Generated {
    pub set: SupportSet,
    /// The model's tree, for what is done on the set next.
    pub tree: std::sync::Arc<Tree>,
    pub unplaced: Vec<Unplaced>,
    pub islands: Vec<IslandStart>,
    pub candidates: Vec<Candidate>,
    pub timings: Vec<(&'static str, std::time::Duration)>,
}

/// How many layers a face may hang over the model below and still rest on
/// it.
const RESTING_LAYERS: f64 = 2.0;

/// The supports for `positions` and `triangles`, posed on the plate (the
/// plate at `z = 0`, the model lifted as it prints). `stop` is asked as it
/// goes.
pub fn generate(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    tree: Option<std::sync::Arc<Tree>>,
    rules: &Rules,
    detail: Option<&[bool]>,
    keep_out: &[KeepOut],
    stop: &dyn Fn() -> bool,
) -> Generated {
    let mut timings = Vec::new();
    let mut clock = std::time::Instant::now();
    let mut lap = |name: &'static str, timings: &mut Vec<_>| {
        timings.push((name, clock.elapsed()));
        clock = std::time::Instant::now();
    };
    let tree = tree.unwrap_or_else(|| std::sync::Arc::new(Tree::new(positions, triangles)));
    lap("tree", &mut timings);
    let (surface, islands) = rayon::join(
        || read_surface(positions, triangles, &tree, rules),
        || find_islands(positions, triangles, rules),
    );
    lap("surface and islands", &mut timings);
    let candidates = place(
        &PlaceInput {
            positions,
            triangles,
            tree: &tree,
            surface: &surface,
            islands: &islands,
            detail,
            keep_out,
        },
        rules,
    );
    lap("tips", &mut timings);
    let footprint = positions.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |b, p| {
            [
                b[0].min(f64::from(p[0])),
                b[1].min(f64::from(p[1])),
                b[2].max(f64::from(p[0])),
                b[3].max(f64::from(p[1])),
            ]
        },
    );
    let (mut set, unplaced) = route(&tree, &candidates, rules, footprint, stop);
    lap("ways down", &mut timings);
    if let Some(bracing) = &rules.bracing
        && !stop()
    {
        crate::forces::brace(&mut set, positions, triangles, bracing, None, &|a, b, r| {
            crate::route::clear_of_model(&tree, a, b, r)
        });
        lap("braces", &mut timings);
    }
    Generated {
        set,
        tree,
        unplaced,
        islands,
        candidates,
        timings,
    }
}

fn read_surface(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    tree: &Tree,
    rules: &Rules,
) -> Surface {
    let ask = SurfaceAsk {
        overhang_deg: rules.overhang_deg,
        overhang_min_area_mm2: rules.overhang.map_or(f64::INFINITY, |r| r.min_area_mm2),
        stabilization: rules.stabilization.is_some(),
        stabilization_min_area_mm2: rules
            .stabilization
            .map_or(f64::INFINITY, |r| r.min_area_mm2),
        resting_mm: RESTING_LAYERS * rules.layer_mm,
    };
    crate::surface::read(positions, triangles, tree, &ask)
}

/// The islands, with the bodies the reinforcement bands ask about. A layer
/// stands on the one below where it reaches past it no further than an
/// overhang at the rule's angle does in one layer.
fn find_islands(positions: &[[f32; 3]], triangles: &[[u32; 3]], rules: &Rules) -> Vec<IslandStart> {
    let heights: Vec<f64> = rules.reinforcement.iter().map(|r| r.height_mm).collect();
    let enough = rules
        .reinforcement
        .iter()
        .map(|r| r.min_volume_mm3)
        .chain(rules.ignore_small_islands.map(|(v, _)| v))
        .fold(0.0, f64::max);
    let settings = ScanSettings {
        layer_height_mm: rules.layer_mm,
        cell_mm: rules.pixel_mm,
        hold_distance_mm: rules.layer_mm * rules.overhang_deg.to_radians().tan().min(4.0),
        hanging: HangingQuery {
            section_heights_mm: heights,
            volume_enough_mm3: enough.max(1.0),
        },
        // Ledges are the overhang rule's (see `place::island_candidates`).
        ledges: false,
    };
    bread_islands::scan(positions, triangles, &settings, &ScanControl::default())
        .unwrap_or_default()
}
