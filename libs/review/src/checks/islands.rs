/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! Parts and islands (#84, #432): pixels that light with nothing under them.
//!
//! Reports [`CheckKind::Island`], [`CheckKind::SurfaceGrowth`] and the
//! [`CheckKind::CleanUp`] notes. It reads only the sweep's tables and the
//! support tips as data ([`crate::tips`]).
//!
//! # Parts
//!
//! A *part* is a stretch of the model from its first layer until it joins
//! something else ([`Part`]). Walking the tables from the plate up, a solid
//! region continues the parts of the regions it stands on, through the links
//! that hold it. A region no link holds starts a part of its own
//! ([`PartStart`](crate::regions::PartStart)): size does not matter, and a
//! neck too fine to hold anything does not count as being held. Where parts
//! meet, the one that is held goes on, the largest if both or neither are,
//! and the others end there.
//!
//! # What holds a part
//!
//! Only its first pixels are judged:
//!
//! - a part that starts on the first [`PLATE_LAYERS`] layers stands on the
//!   build plate;
//! - a region that grows out of a part a tip holds, one that has just begun,
//!   goes on as that part, however thin its link: the first pixels of a
//!   model are few, and the next layer is the same part, not a new one with
//!   nothing under it. A neck off a body is no such thing: what it hangs from
//!   began long before and goes on elsewhere;
//! - any other part is held when, on the layer below its first layer, the
//!   pixels of a support tip lie under it, however few: pixels within
//!   [`TIP_REACH_MM`] of the part's own pixels, outside what the model has
//!   on that layer ([`MIN_TIP_SHARE`] can ask for more). Its own pixels
//!   decide, never its box: a tip under the neighbour a part hangs from does
//!   not hold it. Tips are read as data, whatever piece of the support graph
//!   they belong to.
//!
//! # What is done with a part nothing holds
//!
//! - One that lasts fewer than [`MIN_PART_LAYERS`] layers is debris, whatever
//!   its size: it comes loose in the vat. Its pixels are erased from the
//!   layers, with the stray pixels of the sweep, and one note reports them.
//!   A part that a tip too thin to hold it touches stays: erasing it would
//!   leave the tip short of what comes above.
//! - Any other is an island, an error with a [`SuggestedFix::AddSupport`] at
//!   its first pixels. Its [`Island`] tells where to place supports: its
//!   first pixels, its area layer by layer, and where it joins the rest.
//!
//! # Surface growth
//!
//! A region at least [`GROWTH_FACTOR`] times as large as what stood under it
//! wants tips of its own, held or not: the peel force of the new surface
//! comes on all at once. The pixels counted are lit pixels, so it counts from
//! the first pixel that exists. It wants [`GROWTH_TIPS`], and
//! [`CHAINED_GROWTH_TIPS`] more if the next layer grows
//! [`CHAINED_GROWTH_FACTOR`] times over it (#437). A tip counts for it when it
//! touches the surface the region gained, on its layer or on one of the next
//! [`GROWTH_WINDOW_LAYERS`] until it joins something else: the pixels with no
//! model under them, read as the first pixels of a part are. A region that has
//! the tips it wants is not listed.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::fill::CavityFill;
use crate::finding::{
    CheckKind, Finding, MAX_FOOTPRINT_LAYERS, PlatePoint, RoleScope, Severity, SuggestedFix,
};
use crate::input::ReviewInput;
use crate::regions::{
    LayerRead, PartStart, PixelBox, PlateRegions, Region, SweepOptions, WantedRegions, link_holds,
    read_layers, runs_in, wanted,
};
use crate::runner::ReviewContext;
use crate::runs::{Run, difference, dilate_square, union};
use crate::tip_plan::{CHAINED_GROWTH_FACTOR, CHAINED_GROWTH_TIPS, GROWTH_TIPS};
use crate::tip_plan::{IslandLayer, IslandPixels};
use crate::tips::{TipCone, TipContact, TipGrid, TipIndex, TipStretch, TipTarget};
use crate::union_find::RegionRef;

/// The layers that rest on the build plate: 2. Nothing that starts on them
/// is an island.
///
/// Layer 0 lies on the plate. A pixel of layer 1 with nothing below it hangs
/// one layer above the plate, and the long exposure of the first layers cures
/// through that gap, so it bonds to the plate as well; no support would fit
/// there either.
pub const PLATE_LAYERS: usize = 2;

/// The layers a part nothing holds must last to be an island: 3. A shorter
/// one is debris that comes loose in the vat, whatever its size.
pub const MIN_PART_LAYERS: usize = 3;

/// How many times what stood under it a region must be for its growth to be
/// listed: 10.
pub const GROWTH_FACTOR: f64 = 10.0;

/// How far below an island a tip that does not reach it is still told of,
/// in layers: 4. Past that it is no tip of this island.
pub const TIP_GAP_LAYERS: usize = 4;

/// How many layers above a region that grew at once count for its tips: 20,
/// a millimetre at 0.05 mm. What does not fit on its layer goes on these,
/// where it has grown.
pub const GROWTH_WINDOW_LAYERS: usize = 20;

/// The share of its section a tip must reach a part with to hold it: 0, any
/// pixel of a tip under the part's own pixels holds it, however few. A cone
/// ends in the middle of a layer, so how much of it shows on the layer right
/// below says where the cut fell, not whether a support is there.
///
/// Measured on real scenes, the islands listed with 0 and with a half: a
/// 171 mm hollowed model, 1 and 8; three well-supported minis, 29 and 175.
/// Go back to 0.5 if prints show that the last sliver of a tip does not hold
/// what starts on it: a tip then has to reach a part with half its section,
/// or a part smaller than the tip has to stand with half of itself on tips.
pub const MIN_TIP_SHARE: f64 = 0.0;

/// How far from a part's pixels a tip's pixels on the layer below still
/// touch it, in millimetres: 0.07, a tip beside a part's edge cures into it.
pub const TIP_REACH_MM: f64 = 0.07;

/// The largest section of an island that can be deleted, in square
/// millimetres (#462): 1, the size under which an island no support reaches
/// is only a note. A piece of a miniature that hangs below the body and no
/// tip fits under grew to 0.003 to 0.80 mm² on real scenes.
pub const REMOVABLE_MM2: f64 = 1.0;

/// The most layers an island that can be deleted lasts before it joins the
/// rest (#462): [`MAX_FOOTPRINT_LAYERS`], 3.2 mm at 0.05 mm, the layers
/// whose pixels the review keeps for it.
pub const REMOVABLE_LAYERS: usize = MAX_FOOTPRINT_LAYERS;

/// How close the ends of two cones are to be the same tip, in millimetres: a
/// neck and the cone above it.
const SAME_TIP_MM: f64 = 0.05;

/// Settings of the island check.
#[derive(Clone, Debug, PartialEq)]
pub struct IslandOptions {
    /// The layers a part nothing holds must last to be an island. Default
    /// [`MIN_PART_LAYERS`].
    pub min_part_layers: usize,
    /// The growth a region must reach to be listed. Default
    /// [`GROWTH_FACTOR`].
    pub growth_factor: f64,
    /// The share of its section a tip must reach a part with to hold it.
    /// Default [`MIN_TIP_SHARE`]; 0 lets any pixel of a tip hold it.
    pub min_tip_share: f64,
    /// How far from a part's pixels a tip's still touch it, in millimetres.
    /// Default [`TIP_REACH_MM`].
    pub tip_reach_mm: f64,
}

impl Default for IslandOptions {
    fn default() -> Self {
        Self {
            min_part_layers: MIN_PART_LAYERS,
            growth_factor: GROWTH_FACTOR,
            min_tip_share: MIN_TIP_SHARE,
            tip_reach_mm: TIP_REACH_MM,
        }
    }
}

/// What holds a part's first pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Held {
    /// The build plate.
    Plate,
    /// A support tip under them.
    Tip,
    /// Nothing.
    Nothing,
}

/// One part of the model: from its first layer until it joins something
/// else or ends.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    /// The layer it starts on.
    pub first_layer: usize,
    /// The solid region it starts with, on that layer.
    pub start: u32,
    /// What holds it.
    pub held: Held,
    /// The pixels of tips it touches on the layer below its first, whether
    /// they hold it or not.
    pub tip_contact_px: usize,
    /// Its pixels on each layer from its first, until it joins something.
    pub area_px: Vec<u64>,
    /// The layer it joins another part on and that part's index, when it
    /// does.
    pub joined: Option<(usize, usize)>,
    /// Its regions on its first [`MAX_FOOTPRINT_LAYERS`] layers.
    pub members: Vec<RegionRef>,
}

impl Part {
    /// The layers it lasts on its own.
    pub fn layers(&self) -> usize {
        self.area_px.len()
    }

    /// The last layer it is on, before it joins anything.
    pub fn last_layer(&self) -> usize {
        self.first_layer + self.area_px.len().max(1) - 1
    }

    /// Its largest section, in pixels.
    pub fn largest_px(&self) -> u64 {
        self.area_px.iter().copied().max().unwrap_or(0)
    }

    fn add(&mut self, layer: usize, index: u32, area_px: u64) {
        let at = layer - self.first_layer;
        if at >= self.area_px.len() {
            self.area_px.resize(at + 1, 0);
        }
        self.area_px[at] += area_px;
        if at < MAX_FOOTPRINT_LAYERS {
            self.members.push(RegionRef { layer, index });
        }
    }
}

const NO_PART: u32 = u32::MAX;

/// How far from a part a tip's pixel still touches it, in columns and rows.
fn tip_reach_px(input: &ReviewInput<'_>, options: &IslandOptions) -> [u32; 2] {
    input
        .pixel_size_mm()
        .map(|size| (options.tip_reach_mm / size).round() as u32)
}

/// The parts of the plate, in the order they start, and what they became.
fn walk_parts(
    input: &ReviewInput<'_>,
    regions: &PlateRegions,
    tips: &TipIndex,
    options: &IslandOptions,
    sweep: &SweepOptions,
) -> Vec<Part> {
    let min_link_px = sweep.min_link_px(input);
    let reach_px = tip_reach_px(input, options);
    let grid = TipGrid::of(input);
    let contact_of = |layer: usize, start: &PartStart, region: &Region| {
        let target = TipTarget {
            runs: &start.runs,
            area_px: region.area_px,
            bbox: region.bbox,
            below: &start.below,
        };
        let z_mm = input.layers()[layer - 1].sample_mm;
        tips.contact(&grid, z_mm, &target, reach_px, options.min_tip_share)
    };
    let mut parts: Vec<Part> = Vec::new();
    // The part each part went on as, itself while it goes on.
    let mut went_on: Vec<u32> = Vec::new();
    fn root(went_on: &mut [u32], mut part: u32) -> u32 {
        while went_on[part as usize] != part {
            let next = went_on[went_on[part as usize] as usize];
            went_on[part as usize] = next;
            part = next;
        }
        part
    }
    let mut below: Vec<u32> = Vec::new();
    for (layer, table) in regions.layers().iter().enumerate() {
        let mut by_upper: Vec<(u32, u32, u64)> = regions
            .solid_links(layer)
            .iter()
            .map(|link| (link.upper, link.lower, link.pixels))
            .collect();
        by_upper.sort_unstable();
        let mut here = vec![NO_PART; table.solid.len()];
        let mut at = 0;
        for (index, region) in table.solid.iter().enumerate() {
            let index = index as u32;
            let from = at;
            while at < by_upper.len() && by_upper[at].0 == index {
                at += 1;
            }
            let links = &by_upper[from..at];
            let holding = if layer == 0 {
                Vec::new()
            } else if table.start_of(index).is_none() {
                holding_links(links, region, min_link_px)
            } else {
                let lower = regions.layer(layer - 1);
                links
                    .iter()
                    .filter(|(_, part_below, px)| {
                        let part = &parts[root(&mut went_on, below[*part_below as usize]) as usize];
                        let area_px = lower.solid[*part_below as usize].area_px;
                        part.held == Held::Tip && begins_it(layer, part, *px, area_px)
                    })
                    .collect()
            };
            if holding.is_empty() {
                let start = table.start_of(index);
                let contact = match start {
                    Some(start) if layer >= PLATE_LAYERS => contact_of(layer, start, region),
                    _ => TipContact {
                        px: 0,
                        holds: false,
                        under: 0,
                    },
                };
                let held = if layer < PLATE_LAYERS {
                    Held::Plate
                } else if contact.holds {
                    Held::Tip
                } else {
                    Held::Nothing
                };
                here[index as usize] = parts.len() as u32;
                went_on.push(parts.len() as u32);
                parts.push(Part {
                    first_layer: layer,
                    start: index,
                    held,
                    tip_contact_px: contact.px,
                    area_px: Vec::new(),
                    joined: None,
                    members: Vec::new(),
                });
                continue;
            }
            let mut standing: Vec<u32> = holding
                .iter()
                .map(|(_, lower, _)| root(&mut went_on, below[*lower as usize]))
                .collect();
            standing.sort_unstable();
            standing.dedup();
            let keep = *standing
                .iter()
                .max_by_key(|&&p| {
                    let part = &parts[p as usize];
                    (
                        part.held != Held::Nothing,
                        part.area_px.last().copied().unwrap_or(0),
                        std::cmp::Reverse(p),
                    )
                })
                .expect("a region held by something");
            for &other in standing.iter().filter(|&&p| p != keep) {
                parts[other as usize].joined = Some((layer, keep as usize));
                went_on[other as usize] = keep;
            }
            here[index as usize] = keep;
        }
        for (index, region) in table.solid.iter().enumerate() {
            let part = root(&mut went_on, here[index]);
            here[index] = part;
            parts[part as usize].add(layer, index as u32, region.area_px);
        }
        below = here;
    }
    parts
}

/// Whether `part`, whose region of `area_px` pixels on the layer below stands
/// `link_px` of them under a region of `layer`, is where that region begins:
/// it has just begun, and most of it goes on into it.
fn begins_it(layer: usize, part: &Part, link_px: u64, area_px: u64) -> bool {
    layer - part.first_layer <= MIN_PART_LAYERS && 2 * link_px >= area_px
}

/// The links of `links` that hold `region`: those that do alone, or all of
/// them when they only do together.
fn holding_links<'l>(
    links: &'l [(u32, u32, u64)],
    region: &Region,
    min_link_px: u64,
) -> Vec<&'l (u32, u32, u64)> {
    let strong: Vec<_> = links
        .iter()
        .filter(|(_, _, px)| link_holds(*px, region.area_px, min_link_px))
        .collect();
    if strong.is_empty() {
        links.iter().collect()
    } else {
        strong
    }
}

/// An island, as a placement of supports needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct Island {
    /// The layer it starts on.
    pub first_layer: usize,
    /// The centres of its first pixels, in plate millimetres.
    pub first_pixels_mm: Vec<[f64; 2]>,
    /// The area of its first pixels, in square millimetres.
    pub first_area_mm2: f64,
    /// Its area on each layer from its first, in square millimetres, until
    /// it joins the rest of the model.
    pub growth_mm2: Vec<f64>,
    /// The layer it joins the rest of the model on, `None` when it never
    /// does.
    pub joins_on: Option<usize>,
    /// Where its finding's [`SuggestedFix::AddSupport`] points: what names
    /// this island among the findings.
    pub at: PlatePoint,
    /// Its pixels, layer by layer.
    pub pixels: Arc<IslandPixels>,
    /// The tips that stand in it already, higher than its first pixels, in
    /// plate millimetres.
    pub tips_mm: Vec<[f64; 3]>,
    /// What decides whether a tip holds it.
    pub start: Arc<IslandStart>,
    /// How many layers below its first pixels a tip under them ends, when
    /// one does and it does not reach them.
    pub tip_gap_layers: Option<usize>,
}

/// A region that grew at once and wants more tips, as a placement of supports
/// needs it (#437).
#[derive(Clone, Debug, PartialEq)]
pub struct Growth {
    /// The layer it grew on.
    pub layer: usize,
    /// Where its finding's [`SuggestedFix::AddSupport`] points: what names
    /// it among the findings.
    pub at: PlatePoint,
    /// The tips its growth asks for.
    pub wanted: usize,
    /// The ends of the tips that touch what it gained, in plate millimetres.
    pub tips_mm: Vec<[f64; 3]>,
    /// The surface it gained, layer by layer: the pixels with no model
    /// under them, from the layer it grew on.
    pub pixels: Arc<IslandPixels>,
    /// What decides whether a tip counts for it.
    pub start: Arc<IslandStart>,
}

/// How tips hold an island ([`IslandStart::holding`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holding {
    /// They do not.
    No,
    /// They do, but none stands right under its first pixels: one beside
    /// them, close enough.
    Beside,
    /// One stands right under its first pixels.
    Under,
}

/// An island's first pixels as the review judged them, kept so a tip can be
/// judged the same way once the review is over, before anything is sliced
/// again (#433): nothing here is another rule.
#[derive(Clone, Debug, PartialEq)]
pub struct IslandStart {
    grid: TipGrid,
    /// What a tip is judged on: an island's first pixels, or what a region
    /// that grew gained, layer by layer.
    surfaces: Vec<StartSurface>,
    reach_px: [u32; 2],
    share: f64,
}

/// Pixels with nothing of the model under them, read as a part's first
/// pixels are.
#[derive(Clone, Debug, PartialEq)]
struct StartSurface {
    /// The height of the layer below them.
    z_mm: f64,
    runs: Vec<Run>,
    area_px: u64,
    bbox: PixelBox,
    below: Vec<Run>,
}

impl StartSurface {
    fn target(&self) -> TipTarget<'_> {
        TipTarget {
            runs: &self.runs,
            area_px: self.area_px,
            bbox: self.bbox,
            below: &self.below,
        }
    }
}

impl IslandStart {
    /// Whether `tips`, in plate millimetres, hold the island: what the next
    /// review of the plate says of a plate with them on it.
    pub fn held_by(&self, tips: &[TipCone]) -> bool {
        self.holding(tips) != Holding::No
    }

    /// How `tips` hold the island, if they do: one placing a tip takes one
    /// under the island's first pixels over one that holds it from beside.
    pub fn holding(&self, tips: &[TipCone]) -> Holding {
        let index = TipIndex::new(tips);
        let mut holding = Holding::No;
        for surface in &self.surfaces {
            let target = surface.target();
            let contact =
                index.contact(&self.grid, surface.z_mm, &target, self.reach_px, self.share);
            if contact.holds {
                if contact.under > 0 {
                    return Holding::Under;
                }
                holding = Holding::Beside;
            }
        }
        holding
    }

    /// The ends of the tips of `index` that touch what this judges, each tip
    /// once.
    fn touching(&self, index: &TipIndex) -> Vec<[f64; 3]> {
        let mut found: Vec<TipStretch> = Vec::new();
        for surface in &self.surfaces {
            let target = surface.target();
            index.touching(&self.grid, surface.z_mm, &target, self.reach_px, &mut found);
        }
        found.iter().map(|stretch| stretch.tip_mm).collect()
    }
}

/// What the check gives: the findings, what they found and what to erase.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IslandReport {
    /// Every finding: islands, surface growth and the clean-up notes.
    pub findings: Vec<Finding>,
    /// Every island of `findings`, in the same order, whichever findings a
    /// raft explains later.
    pub islands: Vec<Island>,
    /// Every region of `findings` that grew at once and wants more tips.
    pub growths: Vec<Growth>,
    /// Every part of the plate.
    pub parts: Vec<Part>,
    /// The pixels that leave the layers: every stray pixel and all of the
    /// debris, as rectangles on each layer.
    pub erased: CavityFill,
}

/// Finds the parts and islands of the plate.
pub fn run(ctx: &ReviewContext<'_>, options: &IslandOptions, sweep: &SweepOptions) -> IslandReport {
    let (input, regions) = (ctx.input, ctx.regions);
    if input.layer_count() == 0 {
        return IslandReport::default();
    }
    let tips = TipIndex::new(input.tips());
    let parts = walk_parts(input, regions, &tips, options, sweep);
    let islands: Vec<&Part> = parts
        .iter()
        .filter(|part| part.held == Held::Nothing && part.layers() >= options.min_part_layers)
        .collect();
    let debris: Vec<&Part> = parts
        .iter()
        .filter(|part| is_debris(part, options))
        .collect();
    // Who asks for pixels: each island, for its footprint, then the debris.
    let mut wants: Vec<WantedRegions> = Vec::new();
    for (asker, part) in islands.iter().enumerate() {
        wants.extend(part.members.iter().map(|member| wanted(member, asker)));
    }
    let debris_asker = islands.len();
    for part in &debris {
        wants.extend(part.members.iter().map(|m| wanted(m, debris_asker)));
    }
    // Then each growth, for what it gained and what stood under it: one
    // read rasterises each layer once for all of them.
    let (jumps, lineages) = growth_jumps(regions, options, &parts);
    let askers = islands.len() + 1;
    wants.extend(gained_wants(regions, &lineages, askers));
    let mut pixels = read_layers(
        input,
        sweep,
        LayerRead::Solid,
        wants,
        askers + 2 * lineages.len(),
        |pixels, regions| runs_in(&pixels.solid, &pixels.solid_labels, regions),
    );
    let surfaces = gained_of(pixels.split_off(askers));
    let mut findings = Vec::new();
    let mut reported = Vec::with_capacity(islands.len());
    for (part, runs) in islands.iter().zip(pixels.iter()) {
        let footprint = CavityFill::from_runs(input, runs.clone());
        let mut finding = island_finding(input, regions, part).with_footprint(Arc::new(footprint));
        if removable(input, part) {
            finding = finding.with_removal(Arc::new(removal_pixels(input, runs)));
        }
        reported.push(island_of(
            input, regions, part, &finding, runs, &tips, options,
        ));
        findings.push(finding);
    }
    let (growth_found, growths) = growth_findings(ctx, options, &jumps, &lineages, surfaces, &tips);
    findings.extend(growth_found);
    let debris_runs = pixels.last().cloned().unwrap_or_default();
    findings.extend(debris_note(input, regions, &debris));
    findings.extend(stray_note(input, regions));
    let erased = erased_pixels(input, regions, debris_runs);
    IslandReport {
        findings,
        islands: reported,
        growths,
        parts,
        erased,
    }
}

/// Whether `part` comes loose: it starts on nothing, not even a tip too thin
/// to hold it, and lasts too little to be an island. What stands on a tip is
/// never erased: the tip would stop short of what comes above.
fn is_debris(part: &Part, options: &IslandOptions) -> bool {
    part.held == Held::Nothing
        && part.tip_contact_px == 0
        && part.layers() < options.min_part_layers
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The finding of island `part`.
fn island_finding(input: &ReviewInput<'_>, regions: &PlateRegions, part: &Part) -> Finding {
    let pixel_mm2 = input.pixel_area_mm2();
    let start = regions.layer(part.first_layer).solid[part.start as usize];
    let focus = input.focus(part.first_layer, start.inside_point());
    let first_mm2 = start.area_px as f64 * pixel_mm2;
    let largest_mm2 = part.largest_px() as f64 * pixel_mm2;
    let last = part.last_layer();
    let span = plural(part.layers(), "layer", "layers");
    let contact_mm2 = part.tip_contact_px as f64 * pixel_mm2;
    let under = if part.tip_contact_px == 0 {
        "nothing under it".to_owned()
    } else {
        format!("only {contact_mm2:.3} mm² of a support tip under it")
    };
    let detail = match part.joined {
        Some(_) if largest_mm2 > first_mm2 => format!(
            "{first_mm2:.3} mm² of model starts with {under} and grows to {largest_mm2:.3} mm² over {span} before it joins the rest."
        ),
        Some(_) => format!(
            "{first_mm2:.3} mm² of model starts with {under} and lasts {span} before it joins the rest."
        ),
        None => format!(
            "{first_mm2:.3} mm² of model starts with {under}, reaches {largest_mm2:.3} mm² over {span} and never joins anything."
        ),
    };
    Finding::new(
        CheckKind::Island,
        Severity::Error,
        part.first_layer,
        last,
        focus,
        RoleScope::Model,
        "Unsupported island",
        detail,
    )
    .with_fix(SuggestedFix::AddSupport {
        at: input.underside(part.first_layer, focus),
    })
    .with_largest_mm2(largest_mm2)
}

/// Island `part`, found as `finding` and of the pixels `layers`, as a
/// placement of supports needs it.
fn island_of(
    input: &ReviewInput<'_>,
    regions: &PlateRegions,
    part: &Part,
    finding: &Finding,
    layers: &[(usize, Vec<Run>)],
    tips: &TipIndex,
    options: &IslandOptions,
) -> Island {
    let pixel_mm2 = input.pixel_area_mm2();
    let table = regions.layer(part.first_layer);
    let part_start = table.start_of(part.start);
    let runs = part_start.map_or(&[][..], |start| start.runs.as_slice());
    let region = &table.solid[part.start as usize];
    let surface = StartSurface {
        z_mm: input.layers()[part.first_layer.saturating_sub(1)].sample_mm,
        runs: runs.to_vec(),
        area_px: region.area_px,
        bbox: region.bbox,
        below: part_start.map_or_else(Vec::new, |start| start.below.clone()),
    };
    let reach_px = tip_reach_px(input, options);
    let grid = TipGrid::of(input);
    let tip_gap_layers = tip_gap(input, tips, &grid, part.first_layer, &surface, reach_px);
    // A tip under the few pixels this grows out of holds it too: they are
    // where the model begins, and the next review goes on from them.
    let mut surfaces = vec![surface];
    surfaces.extend(beginning(input, regions, part));
    let start = IslandStart {
        grid,
        surfaces,
        reach_px,
        share: options.min_tip_share,
    };
    let first_pixels_mm = runs
        .iter()
        .flat_map(|run| {
            (run.x0..run.x1)
                .map(|x| input.pixel_to_plate([f64::from(x) + 0.5, f64::from(run.row) + 0.5]))
        })
        .collect();
    let pixels = island_pixels(input, layers);
    let at = match finding.fix {
        Some(SuggestedFix::AddSupport { at }) => at,
        _ => finding.focus,
    };
    Island {
        first_layer: part.first_layer,
        first_pixels_mm,
        first_area_mm2: table.solid[part.start as usize].area_px as f64 * pixel_mm2,
        growth_mm2: part
            .area_px
            .iter()
            .map(|px| *px as f64 * pixel_mm2)
            .collect(),
        joins_on: part.joined.map(|(layer, _)| layer),
        at,
        tips_mm: tips.standing_in(input, &pixels, SAME_TIP_MM),
        pixels: Arc::new(pixels),
        start: Arc::new(start),
        tip_gap_layers,
    }
}

/// The part-starts right under `part`'s first pixels that it grows out of,
/// read as first pixels.
fn beginning(input: &ReviewInput<'_>, regions: &PlateRegions, part: &Part) -> Vec<StartSurface> {
    if part.first_layer < 2 {
        return Vec::new();
    }
    let lower = regions.layer(part.first_layer - 1);
    regions
        .solid_links(part.first_layer)
        .iter()
        .filter(|link| link.upper == part.start)
        .filter_map(|link| {
            let start = lower.start_of(link.lower)?;
            let region = &lower.solid[link.lower as usize];
            (2 * link.pixels >= region.area_px).then(|| StartSurface {
                z_mm: input.layers()[part.first_layer - 2].sample_mm,
                runs: start.runs.clone(),
                area_px: region.area_px,
                bbox: region.bbox,
                below: start.below.clone(),
            })
        })
        .collect()
}

/// How many layers below `first_layer` the nearest tip under `surface` ends,
/// up to [`TIP_GAP_LAYERS`]: with nothing cured between, it holds nothing, and
/// the row of the island must not read as if no tip were there.
fn tip_gap(
    input: &ReviewInput<'_>,
    tips: &TipIndex,
    grid: &TipGrid,
    first_layer: usize,
    surface: &StartSurface,
    reach_px: [u32; 2],
) -> Option<usize> {
    let target = surface.target();
    (2..=TIP_GAP_LAYERS.min(first_layer)).find(|gap| {
        let z_mm = input.layers()[first_layer - gap].sample_mm;
        tips.contact(grid, z_mm, &target, reach_px, 0.0).px > 0
    })
}

/// The pixels of an island, with how raster pixels land on the plate.
fn island_pixels(input: &ReviewInput<'_>, layers: &[(usize, Vec<Run>)]) -> IslandPixels {
    let origin_mm = input.pixel_to_plate([0.0, 0.0]);
    let next = input.pixel_to_plate([1.0, 1.0]);
    IslandPixels {
        origin_mm,
        step_mm: [next[0] - origin_mm[0], next[1] - origin_mm[1]],
        layers: layers
            .iter()
            .map(|(layer, runs)| IslandLayer {
                layer: *layer,
                bottom_mm: input.layers()[*layer].bottom_mm,
                top_mm: input.layers()[*layer].top_mm,
                runs: runs.clone(),
            })
            .collect(),
    }
}

/// One finding per region at least `growth_factor` times what stood under
/// it, leaving out what the list already tells: debris, which leaves the
/// layers, and the first pixels of an island.
fn growth_jumps(
    regions: &PlateRegions,
    options: &IslandOptions,
    parts: &[Part],
) -> (Vec<Jump>, Vec<Vec<RegionRef>>) {
    let mut left_out: Vec<RegionRef> = parts
        .iter()
        .filter(|part| is_debris(part, options))
        .flat_map(|part| part.members.iter().copied())
        .chain(
            parts
                .iter()
                .filter(|part| part.held == Held::Nothing)
                .map(|part| RegionRef {
                    layer: part.first_layer,
                    index: part.start,
                }),
        )
        .collect();
    left_out.sort_unstable();
    let is_left_out =
        |layer: usize, index: u32| left_out.binary_search(&RegionRef { layer, index }).is_ok();
    let mut jumps = Vec::new();
    for layer in 1..regions.layers().len() {
        let table = regions.layer(layer);
        let lower = regions.layer(layer - 1);
        let mut links: Vec<(u32, u32)> = regions
            .solid_links(layer)
            .iter()
            .map(|link| (link.upper, link.lower))
            .collect();
        links.sort_unstable();
        for stood in links.chunk_by(|a, b| a.0 == b.0) {
            let index = stood[0].0;
            let region = &table.solid[index as usize];
            let from_px: u64 = stood
                .iter()
                .filter(|(_, below)| !is_left_out(layer - 1, *below))
                .map(|(_, below)| lower.solid[*below as usize].area_px)
                .sum();
            if from_px == 0
                || (region.area_px as f64) < options.growth_factor * from_px as f64
                || is_left_out(layer, index)
            {
                continue;
            }
            jumps.push(Jump {
                layer,
                index,
                from_px,
            });
        }
    }
    let lineages: Vec<Vec<RegionRef>> = jumps
        .iter()
        .map(|jump| lineage(regions, jump.layer, jump.index))
        .collect();
    (jumps, lineages)
}

/// The growths `jumps` makes, with their `lineages` and the `surfaces` each
/// gained, that fewer tips hold than it wants.
fn growth_findings(
    ctx: &ReviewContext<'_>,
    options: &IslandOptions,
    jumps: &[Jump],
    lineages: &[Vec<RegionRef>],
    surfaces: Vec<Vec<GainedLayer>>,
    tips: &TipIndex,
) -> (Vec<Finding>, Vec<Growth>) {
    let (input, regions) = (ctx.input, ctx.regions);
    let pixel_mm2 = input.pixel_area_mm2();
    let grid = TipGrid::of(input);
    let reach_px = tip_reach_px(input, options);
    let mut findings = Vec::new();
    let mut growths = Vec::new();
    for ((jump, lineage), gained) in jumps.iter().zip(lineages).zip(surfaces) {
        let region = &regions.layer(jump.layer).solid[jump.index as usize];
        let wanted = wanted_tips(regions, lineage, options);
        let start = IslandStart {
            grid,
            surfaces: gained
                .iter()
                .filter_map(|layer| layer.surface(input))
                .collect(),
            reach_px,
            share: 0.0,
        };
        let tips_mm = start.touching(tips);
        if tips_mm.len() >= wanted {
            continue;
        }
        let (from_mm2, to_mm2) = (
            jump.from_px as f64 * pixel_mm2,
            region.area_px as f64 * pixel_mm2,
        );
        let focus = input.focus(jump.layer, region.inside_point());
        growths.push(Growth {
            layer: jump.layer,
            at: focus,
            wanted,
            pixels: Arc::new(gained_pixels(input, &gained)),
            start: Arc::new(start),
            tips_mm: tips_mm.clone(),
        });
        findings.push(
            Finding::new(
                CheckKind::SurfaceGrowth,
                Severity::Warning,
                jump.layer,
                jump.layer,
                focus,
                RoleScope::Model,
                "Surface grows at once",
                format!(
                    "The section grows from {from_mm2:.3} mm² to {to_mm2:.3} mm² on one layer (×{:.0}): it wants {wanted} support tips, and {} stand under what it gained.",
                    region.area_px as f64 / jump.from_px as f64,
                    tips_mm.len()
                ),
            )
            .with_largest_mm2(to_mm2)
            .with_fix(SuggestedFix::AddSupport { at: focus }),
        );
    }
    (findings, growths)
}

/// A region that grew at once.
struct Jump {
    layer: usize,
    index: u32,
    from_px: u64,
}

/// The region `index` of `layer` and what it goes on as, by its widest link,
/// up to [`GROWTH_WINDOW_LAYERS`] layers above and until it joins something
/// else: past that, what is new belongs to the rest of the model, and a tip
/// there holds nothing of this growth.
fn lineage(regions: &PlateRegions, layer: usize, index: u32) -> Vec<RegionRef> {
    let mut line = vec![RegionRef { layer, index }];
    let top = (layer + GROWTH_WINDOW_LAYERS).min(regions.layers().len() - 1);
    for above in layer + 1..=top {
        let lower = line[line.len() - 1].index;
        let next = regions
            .solid_links(above)
            .iter()
            .filter(|link| link.lower == lower)
            .max_by_key(|link| link.pixels);
        let Some(next) = next else {
            break;
        };
        let joins = regions
            .solid_links(above)
            .iter()
            .any(|link| link.upper == next.upper && link.lower != lower);
        if joins {
            break;
        }
        line.push(RegionRef {
            layer: above,
            index: next.upper,
        });
    }
    line
}

/// The tips the growth along `line` asks for: [`GROWTH_TIPS`], and
/// [`CHAINED_GROWTH_TIPS`] more when the next layer grows
/// [`CHAINED_GROWTH_FACTOR`] times over it, short of a growth of its own.
fn wanted_tips(regions: &PlateRegions, line: &[RegionRef], options: &IslandOptions) -> usize {
    let area = |member: &RegionRef| {
        regions.layer(member.layer).solid[member.index as usize].area_px as f64
    };
    let chained = line.get(1).is_some_and(|next| {
        let ratio = area(next) / area(&line[0]);
        (CHAINED_GROWTH_FACTOR..options.growth_factor).contains(&ratio)
    });
    GROWTH_TIPS + if chained { CHAINED_GROWTH_TIPS } else { 0 }
}

/// What a region gained on one layer.
struct GainedLayer {
    layer: usize,
    /// Its pixels with no model under them.
    runs: Vec<Run>,
    /// What stood under it.
    below: Vec<Run>,
}

impl GainedLayer {
    fn surface(&self, input: &ReviewInput<'_>) -> Option<StartSurface> {
        let bbox = run_box(&self.runs)?;
        Some(StartSurface {
            z_mm: input.layers()[self.layer - 1].sample_mm,
            area_px: self.runs.iter().map(|run| u64::from(run.len())).sum(),
            runs: self.runs.clone(),
            bbox,
            below: self.below.clone(),
        })
    }
}

/// The box of `runs`, `None` for no pixel.
fn run_box(runs: &[Run]) -> Option<PixelBox> {
    Some(PixelBox {
        x0: runs.iter().map(|run| run.x0).min()?,
        y0: runs.first()?.row,
        x1: runs.iter().map(|run| run.x1).max()?,
        y1: runs.last()?.row + 1,
    })
}

/// What each of `lineages` asks to read, as askers from `first`: twice
/// each, for its regions and for what stood under them.
fn gained_wants(
    regions: &PlateRegions,
    lineages: &[Vec<RegionRef>],
    first: usize,
) -> Vec<WantedRegions> {
    let mut wants: Vec<WantedRegions> = Vec::new();
    for (i, line) in lineages.iter().enumerate() {
        let asker = first + 2 * i;
        for member in line {
            wants.push(wanted(member, asker));
            for link in regions.solid_links(member.layer) {
                if link.upper == member.index {
                    wants.push((member.layer - 1, asker + 1, link.lower));
                }
            }
        }
    }
    wants
}

/// What each lineage gained on each of its layers, from what
/// [`gained_wants`] read: its pixels and what stood under them.
fn gained_of(read: Vec<Vec<(usize, Vec<Run>)>>) -> Vec<Vec<GainedLayer>> {
    let mut read = read.into_iter();
    let mut gained = Vec::with_capacity(read.len() / 2);
    while let (Some(own), Some(under)) = (read.next(), read.next()) {
        gained.push(
            own.into_iter()
                .map(|(layer, runs)| {
                    let below = under
                        .iter()
                        .find(|(at, _)| *at + 1 == layer)
                        .map_or_else(Vec::new, |(_, runs)| runs.clone());
                    GainedLayer {
                        layer,
                        runs: difference(&runs, &below),
                        below,
                    }
                })
                .collect(),
        );
    }
    gained
}

/// What `gained` lit, as a placement of tips reads it: each layer holds all
/// it has gained by then. On a slope a layer adds a thin ring no contact fits
/// on: the surface a tip stands on is what the rings make together.
fn gained_pixels(input: &ReviewInput<'_>, gained: &[GainedLayer]) -> IslandPixels {
    let mut surface: Vec<Run> = Vec::new();
    let layers: Vec<(usize, Vec<Run>)> = gained
        .iter()
        .map(|layer| {
            surface = union(&surface, &layer.runs);
            (layer.layer, surface.clone())
        })
        .collect();
    island_pixels(input, &layers)
}

/// Whether island `part` is small enough to be deleted (#462): it never
/// grows past [`REMOVABLE_MM2`] and joins the rest, or ends, within
/// [`REMOVABLE_LAYERS`].
fn removable(input: &ReviewInput<'_>, part: &Part) -> bool {
    part.layers() <= REMOVABLE_LAYERS
        && part.largest_px() as f64 * input.pixel_area_mm2() <= REMOVABLE_MM2 + 1e-12
}

/// The pixels deleting an island takes off, its `layers` with their runs:
/// a pixel around them, as debris goes. The island stands alone on each of
/// its layers until it joins the rest, so that pixel is air or stray.
fn removal_pixels(input: &ReviewInput<'_>, layers: &[(usize, Vec<Run>)]) -> CavityFill {
    let (width_px, height_px) = (input.width_px(), input.height_px());
    CavityFill::from_runs(
        input,
        layers
            .iter()
            .map(|(layer, runs)| (*layer, dilate_square(runs, 1, width_px, height_px)))
            .collect(),
    )
}

/// The note that takes the place of `island`, a small island the person
/// chose to delete (#462), once its pixels are off the layers: the same
/// layers and place, and the pixels it took.
pub fn deleted_island_note(island: &Finding) -> Finding {
    let layers = island.last_layer - island.first_layer + 1;
    let largest_mm2 = island.largest_mm2.unwrap_or(0.0);
    let mut note = Finding::new(
        CheckKind::CleanUp,
        Severity::Info,
        island.first_layer,
        island.last_layer,
        island.focus,
        RoleScope::Model,
        "Island deleted",
        format!(
            "An island of up to {largest_mm2:.3} mm² over {} that no support could reach was taken off the layers, as chosen.",
            plural(layers, "layer", "layers"),
        ),
    )
    .with_largest_mm2(largest_mm2);
    note.footprint = island.footprint.clone();
    note.removal = island.removal.clone();
    note
}

/// The one note about the debris erased from the layers.
fn debris_note(
    input: &ReviewInput<'_>,
    regions: &PlateRegions,
    debris: &[&Part],
) -> Option<Finding> {
    let first = debris.iter().map(|part| part.first_layer).min()?;
    let last = debris.iter().map(|part| part.last_layer()).max()?;
    let lowest = debris.iter().min_by_key(|part| part.first_layer)?;
    let start = regions.layer(lowest.first_layer).solid[lowest.start as usize];
    let largest_mm2 = debris
        .iter()
        .map(|part| part.largest_px())
        .max()
        .map_or(0.0, |px| px as f64 * input.pixel_area_mm2());
    Some(
        Finding::new(
            CheckKind::CleanUp,
            Severity::Info,
            first,
            last,
            input.focus(lowest.first_layer, start.inside_point()),
            RoleScope::Model,
            "Debris removed",
            format!(
                "{} that started on nothing and lasted under {MIN_PART_LAYERS} layers removed on layers {}–{}, the largest {largest_mm2:.3} mm²: they would come loose in the vat.",
                plural(debris.len(), "part", "parts"),
                first + 1,
                last + 1,
            ),
        )
        .with_largest_mm2(largest_mm2),
    )
}

/// The one note about the stray pixels taken off the layers.
fn stray_note(input: &ReviewInput<'_>, regions: &PlateRegions) -> Option<Finding> {
    let layers = regions.layers();
    let first = layers.iter().position(|layer| !layer.stray.is_empty())?;
    let last = layers.iter().rposition(|layer| !layer.stray.is_empty())?;
    let pixels: u64 = layers
        .iter()
        .flat_map(|layer| &layer.stray)
        .map(|run| u64::from(run.len()))
        .sum();
    let run = layers[first].stray[0];
    Some(Finding::new(
        CheckKind::CleanUp,
        Severity::Info,
        first,
        last,
        input.focus(first, [f64::from(run.x0) + 0.5, f64::from(run.row) + 0.5]),
        RoleScope::Model,
        "Stray pixels removed",
        format!(
            "{} removed on layers {}–{}: walls, pins and edges thinner than a pixel, which do not print.",
            plural(pixels as usize, "stray pixel", "stray pixels"),
            first + 1,
            last + 1,
        ),
    ))
}

/// The pixels that leave the layers: the sweep's stray pixels and `debris`,
/// the layers of the debris with their runs. Debris goes with a pixel around
/// it: it stands alone on its layer, so that pixel is air or stray, and it
/// takes the part of its polygons too thin to light a pixel, which an
/// anti-aliased layer would still grey. Each layer's pixels are one list, so
/// no rectangle of it overlaps another: a ring would be cancelled twice.
fn erased_pixels(
    input: &ReviewInput<'_>,
    regions: &PlateRegions,
    debris: Vec<(usize, Vec<Run>)>,
) -> CavityFill {
    let (width_px, height_px) = (input.width_px(), input.height_px());
    let mut by_layer: BTreeMap<usize, Vec<Run>> = regions
        .layers()
        .iter()
        .enumerate()
        .filter(|(_, table)| !table.stray.is_empty())
        .map(|(layer, table)| (layer, table.stray.clone()))
        .collect();
    for (layer, runs) in debris {
        let grown = dilate_square(&runs, 1, width_px, height_px);
        let layer_runs = by_layer.entry(layer).or_default();
        *layer_runs = union(layer_runs, &grown);
    }
    CavityFill::from_runs(input, by_layer.into_iter().collect())
}

#[cfg(test)]
#[path = "tests_islands.rs"]
mod tests;
