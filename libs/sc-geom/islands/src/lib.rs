/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Where a posed model starts in thin air, layer by layer.
//!
//! A resin printer builds a model one layer at a time, each layer curing
//! against the one before. Material a layer adds that the layer below does
//! not hold would cure in mid-air: that is an island start, and the support
//! generator puts tips on it. [`scan`] cuts the mesh into the printer's
//! layers, finds every start, and tells for each how big it is, how much new
//! material grows over it just above, and what hangs from it until it joins
//! the rest of the model.
//!
//! How it works:
//!
//! - each layer is read at its middle height, as the printer file is cut,
//!   into a plan image of cells kept as runs per row (memory follows the
//!   outline of the cross-section, not its area);
//! - a solid cell is held when solid material of the layer below lies
//!   within the hold distance of it; the cells nothing holds, grouped by
//!   side or corner, are the starts;
//! - layers are cut and read in parallel batches; what hangs from each start
//!   is then followed region by region up through the batch in order;
//! - tiny starts close together are merged into one (see `specks`);
//! - one last pass over the triangles finds the height of every anchor.
//!
//! Choices this crate makes where its brief left them open:
//!
//! - growth is read `GROWTH_LAYERS` layers above a start, within
//!   `GROWTH_SPREAD_CELLS` cells of it;
//! - a cell is held by material whose centre lies within the hold distance
//!   plus half a cell (see `layer::HOLD_SLACK_CELLS`);
//! - starts only merge with starts of their own kind, free or attached.

mod anchor;
mod footprint;
mod hanging;
mod layer;
mod runs;
mod slicer;
mod specks;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rayon::prelude::*;

pub use footprint::Footprint;

use crate::hanging::{Followed, Follower, Wanted};
use crate::layer::{Analysis, Layer, Reach, analyse};
use crate::runs::Runs;
use crate::slicer::Mesh;

/// Layers above a start at which its growth is read.
///
/// Two layers (0.1 mm at the usual 0.05 mm) is high enough for a real start
/// to have spread past its first speck of cells (a cone tip widens by its
/// own slope, a flat underside is already whole), and low enough that the
/// material around it is still the start's own and not the wider body it
/// joins a few layers up. One layer is often only a cell wider than the
/// first, three begins to take in the neighbouring surface on textured
/// models.
const GROWTH_LAYERS: usize = 2;

/// Cells around a start's footprint over which its growth is read.
///
/// Two cells (0.07 mm at a 0.035 mm pixel) take in how far a surface leaning
/// out at a printable angle spreads in two layers, so a start that widens as
/// it rises is measured whole, while a neighbouring wall a few tenths of a
/// millimetre away stays out of it.
const GROWTH_SPREAD_CELLS: i32 = 2;

/// How the scan reads the mesh.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanSettings {
    /// Printer layer height (mm), > 0.
    pub layer_height_mm: f64,
    /// Plan resolution of the scan (mm), > 0: the printer's pixel pitch.
    pub cell_mm: f64,
    /// How far a layer may reach past the one below and still rest on it
    /// (mm), >= 0.
    pub hold_distance_mm: f64,
    pub hanging: HangingQuery,
    /// Also return the starts joined in their layer to material resting on
    /// the layer below (ledges, `Hanging::attached_below`). A caller that
    /// leaves ledges to its overhang rule turns this off: a textured model
    /// has tens of thousands of them, and each costs an anchor height. Free
    /// starts come out the same either way (specks join only their own
    /// kind).
    pub ledges: bool,
}

/// What to learn about the part hanging from each free start.
#[derive(Debug, Clone, PartialEq)]
pub struct HangingQuery {
    /// Heights above a start's layer bottom at which its plan outline is
    /// wanted (mm).
    pub section_heights_mm: Vec<f64>,
    /// Past this volume (and every asked height) the hanging part need not
    /// be followed further (mm³).
    pub volume_enough_mm3: f64,
}

/// Ways to stop a scan or watch it go.
#[derive(Default)]
pub struct ScanControl<'a> {
    /// Asked often (from any thread); once it answers true the scan stops.
    pub cancel: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Told the share done, 0..=1, non-decreasing, ending at 1.
    pub progress: Option<&'a (dyn Fn(f32) + Sync)>,
}

impl std::fmt::Debug for ScanControl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanControl")
            .field("cancel", &self.cancel.is_some())
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

/// The scan was cancelled through [`ScanControl::cancel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanCancelled;

impl std::fmt::Display for ScanCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the island scan was cancelled")
    }
}

impl std::error::Error for ScanCancelled {}

/// A place where the model starts with nothing under it.
#[derive(Debug, Clone, PartialEq)]
pub struct IslandStart {
    /// Printed layer, counted from the plate: layer `k` spans
    /// `[k·h, (k+1)·h]`.
    pub layer_index: i32,
    /// `layer_index × layer height`.
    pub layer_bottom_mm: f64,
    /// One point of the surface where the start begins, for a single
    /// support.
    pub anchor: [f64; 3],
    /// Area of the start in its first layer (merged specks included).
    pub first_area_mm2: f64,
    /// New material standing over and around it a little higher (merged
    /// specks included); never less than `first_area_mm2`.
    pub growth_area_mm2: f64,
    /// The start's own cells in its first layer.
    pub footprint: Footprint,
    pub hanging: Hanging,
}

/// What hangs from a start.
#[derive(Debug, Clone, PartialEq)]
pub struct Hanging {
    /// The start's first layer is joined, in its layer, to material resting
    /// on the layer below: a ledge of it, not a free island.
    pub attached_below: bool,
    pub volume_mm3: f64,
    /// How tall it was followed: a whole number of layers.
    pub rise_mm: f64,
    /// One per asked height it reached, in the asked order.
    pub sections: Vec<Section>,
}

impl Hanging {
    /// The section asked at `height_mm`, if the hanging part reached it.
    pub fn section_at(&self, height_mm: f64) -> Option<&Footprint> {
        self.sections
            .iter()
            .find(|s| (s.height_mm - height_mm).abs() < 1e-9)
            .map(|s| &s.footprint)
    }
}

/// The hanging part's cells at one asked height.
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    /// The height as asked.
    pub height_mm: f64,
    pub footprint: Footprint,
}

/// Cancelling and progress, shared by the scan's tasks.
struct Watch<'a> {
    control: &'a ScanControl<'a>,
    stopped: AtomicBool,
    /// Last share reported, as `f32` bits.
    reported: AtomicU32,
}

impl<'a> Watch<'a> {
    fn new(control: &'a ScanControl<'a>) -> Self {
        Self {
            control,
            stopped: AtomicBool::new(false),
            reported: AtomicU32::new(0f32.to_bits()),
        }
    }

    fn stopped(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return true;
        }
        if self.control.cancel.is_some_and(|cancel| cancel()) {
            self.stopped.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn check(&self) -> Result<(), ScanCancelled> {
        if self.stopped() {
            Err(ScanCancelled)
        } else {
            Ok(())
        }
    }

    /// Reports `share` when it moved on by at least a hundredth, or at the
    /// end: about a hundred calls at most.
    fn progress(&self, share: f32) {
        let Some(tell) = self.control.progress else {
            return;
        };
        let last = f32::from_bits(self.reported.load(Ordering::Relaxed));
        let share = share.clamp(0.0, 1.0);
        if share >= last + 0.01 || (share >= 1.0 && last < 1.0) {
            self.reported.store(share.to_bits(), Ordering::Relaxed);
            tell(share);
        }
    }
}

/// A start found while sweeping, before merging and anchor heights.
struct Pending {
    /// Layer number from the plate.
    layer: i64,
    cells: Runs,
    own_cells: u64,
    growth_cells: u64,
    plan: [f64; 2],
    attached: bool,
    hanging: Option<Followed>,
}

/// Finds every island start of the mesh `positions` / `triangles`, posed for
/// printing with the plate at `z = 0`, in layer order (then by lowest row,
/// then lowest column within a layer).
pub fn scan(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    settings: &ScanSettings,
    control: &ScanControl<'_>,
) -> Result<Vec<IslandStart>, ScanCancelled> {
    let h = settings.layer_height_mm;
    let c = settings.cell_mm;
    let watch = Watch::new(control);
    if !(h.is_finite() && h > 0.0)
        || !(c.is_finite() && c > 0.0)
        || triangles.is_empty()
        || positions.is_empty()
    {
        watch.progress(1.0);
        return Ok(Vec::new());
    }
    let hold = if settings.hold_distance_mm.is_finite() {
        settings.hold_distance_mm.max(0.0)
    } else {
        0.0
    };
    let mesh = Mesh {
        positions,
        triangles,
    };
    watch.check()?;
    let Some(index) = slicer::index_layers(mesh, h, c) else {
        watch.check()?;
        watch.progress(1.0);
        return Ok(Vec::new());
    };
    watch.check()?;
    let wanted = Wanted::new(
        &settings.hanging.section_heights_mm,
        settings.hanging.volume_enough_mm3,
        h,
        c,
    );
    let reach = Reach::new(hold, c);
    let mut pending = sweep(mesh, &index, &reach, &wanted, h, c, &watch)?;
    if !settings.ledges {
        pending.retain(|p| !p.attached);
    }

    // Tiny starts close together become one.
    let specks: Vec<specks::Speck> = pending
        .iter()
        .map(|p| specks::Speck {
            layer: p.layer,
            plan: p.plan,
            growth_mm2: p.growth_cells as f64 * c * c,
            attached: p.attached,
        })
        .collect();
    let joined = specks::join_specks(&specks);
    let mut extra = vec![(0u64, 0u64); pending.len()];
    for (n, j) in joined.iter().enumerate() {
        if let Some(k) = *j {
            extra[k].0 += pending[n].own_cells;
            extra[k].1 += pending[n].growth_cells;
        }
    }
    let kept: Vec<usize> = (0..pending.len())
        .filter(|&n| joined[n].is_none())
        .collect();

    let probes: Vec<anchor::Probe> = kept
        .iter()
        .map(|&n| anchor::Probe {
            plan: pending[n].plan,
            layer: pending[n].layer,
        })
        .collect();
    let stopped = || watch.stopped();
    let heights = anchor::surface_heights(mesh, &probes, h, &stopped).ok_or(ScanCancelled)?;
    watch.check()?;

    let mut pending: Vec<Option<Pending>> = pending.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(kept.len());
    for (&n, z) in kept.iter().zip(heights) {
        let Some(p) = pending[n].take() else {
            continue;
        };
        let layer_index = p.layer as i32;
        let layer_bottom_mm = f64::from(layer_index) * h;
        let cell_area = c * c;
        let hanging = match p.hanging {
            Some(f) if !p.attached => Hanging {
                attached_below: false,
                volume_mm3: f.volume_mm3,
                rise_mm: f64::from(f.layers) * h,
                sections: f
                    .sections
                    .into_iter()
                    .map(|(height_mm, cells)| Section {
                        height_mm,
                        footprint: Footprint::new(cells, c),
                    })
                    .collect(),
            },
            Some(f) => Hanging {
                attached_below: true,
                volume_mm3: f.volume_mm3,
                rise_mm: h,
                sections: Vec::new(),
            },
            None => Hanging {
                attached_below: p.attached,
                volume_mm3: 0.0,
                rise_mm: h,
                sections: Vec::new(),
            },
        };
        out.push(IslandStart {
            layer_index,
            layer_bottom_mm,
            anchor: [p.plan[0], p.plan[1], z.unwrap_or(layer_bottom_mm)],
            first_area_mm2: (p.own_cells + extra[n].0) as f64 * cell_area,
            growth_area_mm2: (p.growth_cells + extra[n].1) as f64 * cell_area,
            footprint: Footprint::new(p.cells, c),
            hanging,
        });
    }
    watch.progress(1.0);
    Ok(out)
}

/// Layers cut and read together, a few per thread so every thread has work
/// while the batch's slices stay few in memory.
fn batch_layers() -> usize {
    (4 * rayon::current_num_threads()).clamp(8, 128)
}

/// Cuts and reads every layer from the bottom up, following what hangs from
/// each free start. Returns the starts in output order.
fn sweep(
    mesh: Mesh<'_>,
    index: &slicer::LayerIndex,
    reach: &Reach,
    wanted: &Wanted,
    h: f64,
    c: f64,
    watch: &Watch<'_>,
) -> Result<Vec<Pending>, ScanCancelled> {
    let count = index.count;
    let batch = batch_layers();
    let mut layers: Vec<Option<Layer>> = (0..count).map(|_| None).collect();
    let mut pending: Vec<Pending> = Vec::new();
    let mut followers: Vec<Follower> = Vec::new();
    let mut b0 = 0;
    while b0 < count {
        let b1 = (b0 + batch).min(count);
        let need = b0.saturating_sub(1)..=(b1 - 1 + GROWTH_LAYERS).min(count - 1);
        let fresh: Vec<(usize, Layer)> = need
            .into_par_iter()
            .filter(|&li| layers[li].is_none())
            .filter_map(|li| {
                if watch.stopped() {
                    return None;
                }
                let k = index.first + li as i64;
                let cells = slicer::slice_layer(mesh, index.triangles_of(li), k, h, c);
                Some((li, Layer::new(cells)))
            })
            .collect();
        watch.check()?;
        for (li, layer) in fresh {
            layers[li] = Some(layer);
        }
        let read: Vec<Option<Analysis>> = (b0..b1)
            .into_par_iter()
            .map(|li| {
                if watch.stopped() {
                    return None;
                }
                let this = layers[li].as_ref()?;
                let below = if li > 0 {
                    layers[li - 1].as_ref()
                } else {
                    None
                };
                let above = layers[(li + GROWTH_LAYERS).min(count - 1)].as_ref()?;
                Some(analyse(below, this, above, reach, GROWTH_SPREAD_CELLS, c))
            })
            .collect();
        watch.check()?;
        for (li, analysis) in (b0..b1).zip(read) {
            let (Some(analysis), Some(layer)) = (analysis, layers[li].as_ref()) else {
                continue;
            };
            // Older hanging parts take this layer first.
            let mut n = 0;
            while n < followers.len() {
                let f = &mut followers[n];
                if f.step(&analysis.links, layer, wanted) && !f.has_enough(wanted) {
                    n += 1;
                } else {
                    let f = followers.swap_remove(n);
                    let start = f.start;
                    pending[start].hanging = Some(f.finish(wanted));
                }
            }
            for found in analysis.found {
                let start = pending.len();
                let first_cells: u64 = found
                    .regions
                    .iter()
                    .map(|&r| layer.region_cells[r as usize])
                    .sum();
                let hanging = if found.attached {
                    Some(Followed {
                        volume_mm3: first_cells as f64 * wanted.cell_mm3,
                        layers: 1,
                        sections: Vec::new(),
                    })
                } else {
                    let f = Follower::new(start, found.regions, layer, wanted);
                    if f.has_enough(wanted) {
                        Some(f.finish(wanted))
                    } else {
                        followers.push(f);
                        None
                    }
                };
                pending.push(Pending {
                    layer: index.first + li as i64,
                    cells: found.cells,
                    own_cells: found.own_cells,
                    growth_cells: found.growth_cells,
                    plan: found.plan,
                    attached: found.attached,
                    hanging,
                });
            }
        }
        // Keep the last layer of the batch (the next one reads against it)
        // and the ones already cut above it.
        for slot in &mut layers[b0.saturating_sub(1)..b1 - 1] {
            *slot = None;
        }
        watch.progress(0.9 * b1 as f32 / count as f32);
        b0 = b1;
    }
    for f in followers {
        let start = f.start;
        pending[start].hanging = Some(f.finish(wanted));
    }
    Ok(pending)
}
