/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Zone rules (#360): a support preset
//! that picks the size of every support by the zone it lands in, with sizes
//! drawn exactly as they are written.
//!
//! - **Island first layer:** an island's first layer, by its area: the band
//!   with the largest minimum area the island reaches sets the size and the
//!   spacing of the supports over that layer.
//! - **Island reinforcement:** extra supports around an island, by the volume
//!   of the island's own body (the model that grows from it until it joins
//!   the rest), on its flank at a height above its first layer.
//! - **Overhang:** faces that lean past an angle, over a least area.
//! - **Stabilization:** the down-facing surface the other zones leave, over a
//!   least area, at a sparse spacing.
//!
//! A size is the whole support: tip cone, trunk, base and the tip a support
//! standing on the model ends in. Nothing scales it: not the model's size,
//! not its weight, not the trunk (a tip is never widened to a share of it).

use serde::{Deserialize, Serialize};


/// One support size, every number in millimetres.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SupportSize {
    /// What the bands call it (`"small"`).
    pub id: String,
    /// The diameter where the tip touches the model surface.
    pub tip_diameter_mm: f64,
    /// The tip cone, from the surface to the trunk.
    pub tip_length_mm: f64,
    /// How far the tip sinks into the model past the surface.
    pub penetration_mm: f64,
    /// A neck of the tip diameter this long between the surface and the
    /// cone, where the support breaks off; 0 for none.
    pub break_point_mm: f64,
    /// The trunk, a cylinder.
    pub trunk_diameter_mm: f64,
    /// The disk the support stands on.
    pub base_diameter_mm: f64,
    pub base_thickness_mm: f64,
    /// The cone from the base disk up to the trunk; 0 for none.
    pub join_cone_mm: f64,
    /// The tip a support standing on the model ends in, below; `None` ends
    /// it in the same tip as the top.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_tip: Option<BaseTip>,
}

impl Default for SupportSize {
    fn default() -> Self {
        SupportSize {
            id: String::new(),
            tip_diameter_mm: 0.3,
            tip_length_mm: 2.3,
            penetration_mm: 0.0,
            break_point_mm: 0.0,
            trunk_diameter_mm: 1.1,
            base_diameter_mm: 5.0,
            base_thickness_mm: 0.25,
            join_cone_mm: 0.4,
            base_tip: None,
        }
    }
}

/// The lower tip of a support that stands on the model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseTip {
    pub length_mm: f64,
    pub diameter_mm: f64,
}

/// An island first-layer band: islands whose first layer covers at least
/// `min_area_mm2` take `size`, `spacing_mm` apart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AreaBand {
    pub enabled: bool,
    pub min_area_mm2: f64,
    pub spacing_mm: f64,
    pub size: String,
}

impl Default for AreaBand {
    fn default() -> Self {
        AreaBand {
            enabled: true,
            min_area_mm2: 0.0,
            spacing_mm: 2.0,
            size: String::new(),
        }
    }
}

/// An island reinforcement band: islands whose body holds at least
/// `min_volume_mm3` take `size` around their flank, `height_mm` above their
/// first layer, `spacing_mm` apart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VolumeBand {
    pub enabled: bool,
    pub min_volume_mm3: f64,
    pub height_mm: f64,
    pub spacing_mm: f64,
    pub size: String,
}

impl Default for VolumeBand {
    fn default() -> Self {
        VolumeBand {
            enabled: true,
            min_volume_mm3: 0.1,
            height_mm: 1.5,
            spacing_mm: 2.0,
            size: String::new(),
        }
    }
}

/// Islands under both limits are left alone: specks the next layers join at
/// once.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IgnoreSmallIslands {
    pub enabled: bool,
    /// An island gathering less resin than this before it joins the rest
    /// (mm³).
    pub volume_mm3: f64,
    /// An island that joins the rest within this height, its layers included
    /// (mm): 0.10 at 0.05 mm layers ignores islands of up to two layers
    /// (#406).
    pub height_mm: f64,
}

/// Slack on the island height comparison (mm): a body's height is its
/// layers times the layer height, in single precision.
const ISLAND_HEIGHT_TOLERANCE_MM: f64 = 1e-4;

impl IgnoreSmallIslands {
    /// Whether an island whose body gathers `volume_mm3` and joins the rest
    /// within `height_mm` (its layers times the layer height) is left alone:
    /// under the volume, and within the height, its last layer included
    /// (#406).
    pub fn ignores(&self, volume_mm3: f64, height_mm: f64) -> bool {
        self.enabled
            && volume_mm3 < self.volume_mm3
            && height_mm <= self.height_mm + ISLAND_HEIGHT_TOLERANCE_MM
    }
}

impl Default for IgnoreSmallIslands {
    fn default() -> Self {
        IgnoreSmallIslands {
            enabled: false,
            volume_mm3: 0.02,
            height_mm: 0.1,
        }
    }
}

/// Faces leaning more than `angle_deg` from vertical (0° a wall, 90° a flat
/// ceiling) need support, when their region covers at least `min_area_mm2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OverhangRule {
    pub enabled: bool,
    pub angle_deg: f64,
    pub spacing_mm: f64,
    pub size: String,
    pub min_area_mm2: f64,
}

impl Default for OverhangRule {
    fn default() -> Self {
        OverhangRule {
            enabled: true,
            angle_deg: 45.0,
            spacing_mm: 2.0,
            size: String::new(),
            min_area_mm2: 1.0,
        }
    }
}

/// The down-facing surface no other zone covers, in regions of at least
/// `min_area_mm2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StabilizationRule {
    pub enabled: bool,
    pub spacing_mm: f64,
    pub size: String,
    pub min_area_mm2: f64,
}

impl Default for StabilizationRule {
    fn default() -> Self {
        StabilizationRule {
            enabled: true,
            spacing_mm: 4.0,
            size: String::new(),
            min_area_mm2: 4.0,
        }
    }
}

/// A whole zone preset.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZoneRules {
    pub sizes: Vec<SupportSize>,
    pub first_layer: Vec<AreaBand>,
    pub ignore_small_islands: IgnoreSmallIslands,
    pub reinforcement: Vec<VolumeBand>,
    pub overhang: OverhangRule,
    pub stabilization: StabilizationRule,
    /// How far a trunk may wander sideways looking for a way down to the
    /// plate, mm.
    pub search_ground_mm: f64,
    /// SoulCrafted (#471): every support stands on the plate; none starts on
    /// the model below (no sticks or twigs). What cannot reach the plate is
    /// left out.
    pub plate_only: bool,
    /// SoulCrafted (#471): mini supports off: a long branch out to an island
    /// stays as it is, instead of hanging from the nearest support (#479).
    /// Mini supports are on unless this says otherwise.
    pub keep_long_island_branches: bool,
    /// SoulCrafted (#471): a tall support stands on a wider base
    /// ([`adaptive_base_factor`]): every peel levers it more.
    pub adaptive_base: bool,
    /// SoulCrafted (#471): a brace is [`BRACE_SHARE_OF_TRUNK`] of the
    /// thinner trunk it joins, instead of the preset's diameter.
    pub braces_follow_trunks: bool,
}

/// Where an adaptive base starts to grow, and where it stops (mm above the
/// plate), and how much wider it is there (#471).
pub const ADAPTIVE_BASE_FROM_MM: f64 = 20.0;
pub const ADAPTIVE_BASE_FULL_MM: f64 = 60.0;
pub const ADAPTIVE_BASE_GROWTH: f64 = 1.5;

/// How much wider than the preset's the base of a support whose tip stands
/// `height_mm` above the plate is, with an adaptive base (#471): as wide up
/// to [`ADAPTIVE_BASE_FROM_MM`], growing evenly to [`ADAPTIVE_BASE_GROWTH`]
/// times at [`ADAPTIVE_BASE_FULL_MM`] and above.
pub fn adaptive_base_factor(height_mm: f64) -> f64 {
    let t = ((height_mm - ADAPTIVE_BASE_FROM_MM) / (ADAPTIVE_BASE_FULL_MM - ADAPTIVE_BASE_FROM_MM))
        .clamp(0.0, 1.0);
    if t.is_nan() {
        return 1.0;
    }
    1.0 + (ADAPTIVE_BASE_GROWTH - 1.0) * t
}

/// The share of the thinner trunk a brace takes when braces follow their
/// trunks (#471).
pub const BRACE_SHARE_OF_TRUNK: f64 = 0.8;

/// The faces down-facing enough to stabilize: steeper than this from
/// horizontal is a wall, which a tip cannot hold.
pub const STABILIZATION_MAX_ANGLE_DEG: f64 = 75.0;

/// The closest two supports of the same zone may stand, as a share of their
/// spacing, and the floor on it (mm).
const DEDUP_SPACING_SHARE: f64 = 0.5;

/// The prefix the sizing table knows zone sizes by, so they never shadow a
/// Support Studio preset id.
pub const ZONE_SIZE_PREFIX: &str = "zone:";

fn finite_in(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

impl SupportSize {
    /// The size with every number inside what the geometry can draw.
    pub fn clamped(&self) -> Self {
        let d = SupportSize::default();
        let tip = finite_in(self.tip_diameter_mm, 0.05, 5.0, d.tip_diameter_mm);
        SupportSize {
            id: self.id.clone(),
            tip_diameter_mm: tip,
            tip_length_mm: finite_in(self.tip_length_mm, 0.1, 50.0, d.tip_length_mm),
            penetration_mm: finite_in(self.penetration_mm, 0.0, 2.0, 0.0),
            break_point_mm: finite_in(self.break_point_mm, 0.0, 5.0, 0.0),
            trunk_diameter_mm: finite_in(self.trunk_diameter_mm, 0.1, 10.0, d.trunk_diameter_mm),
            base_diameter_mm: finite_in(self.base_diameter_mm, 0.1, 30.0, d.base_diameter_mm),
            base_thickness_mm: finite_in(self.base_thickness_mm, 0.01, 5.0, d.base_thickness_mm),
            join_cone_mm: finite_in(self.join_cone_mm, 0.0, 10.0, d.join_cone_mm),
            base_tip: self.base_tip.map(|b| BaseTip {
                length_mm: finite_in(b.length_mm, 0.1, 50.0, d.tip_length_mm),
                diameter_mm: finite_in(b.diameter_mm, 0.05, 5.0, tip),
            }),
        }
    }
}


/// How many times farther apart the contacts inside a closed cavity stand
/// (#632), on tips that many times wider.
pub const CAVITY_SPREAD: f64 = 2.0;

/// How much thicker than its zone's a cavity support's trunk may be (#632).
pub const CAVITY_TRUNK_GROWTH: f64 = 1.5;

impl ZoneRules {
    /// The rules with every number inside its bounds.
    pub fn clamped(&self) -> Self {
        let spacing = |v: f64| finite_in(v, 0.2, 50.0, 2.0);
        ZoneRules {
            sizes: self.sizes.iter().map(SupportSize::clamped).collect(),
            first_layer: self
                .first_layer
                .iter()
                .map(|b| AreaBand {
                    min_area_mm2: finite_in(b.min_area_mm2, 0.0, 1e6, 0.0),
                    spacing_mm: spacing(b.spacing_mm),
                    ..b.clone()
                })
                .collect(),
            ignore_small_islands: IgnoreSmallIslands {
                enabled: self.ignore_small_islands.enabled,
                volume_mm3: finite_in(self.ignore_small_islands.volume_mm3, 0.0, 1e3, 0.02),
                height_mm: finite_in(self.ignore_small_islands.height_mm, 0.0, 100.0, 0.1),
            },
            reinforcement: self
                .reinforcement
                .iter()
                .map(|b| VolumeBand {
                    min_volume_mm3: finite_in(b.min_volume_mm3, 0.0, 1e9, 0.1),
                    height_mm: finite_in(b.height_mm, 0.1, 30.0, 1.5),
                    spacing_mm: spacing(b.spacing_mm),
                    ..b.clone()
                })
                .collect(),
            overhang: OverhangRule {
                angle_deg: finite_in(self.overhang.angle_deg, 15.0, 70.0, 45.0),
                spacing_mm: spacing(self.overhang.spacing_mm),
                min_area_mm2: finite_in(self.overhang.min_area_mm2, 0.0, 1e6, 1.0),
                ..self.overhang.clone()
            },
            stabilization: StabilizationRule {
                spacing_mm: spacing(self.stabilization.spacing_mm),
                min_area_mm2: finite_in(self.stabilization.min_area_mm2, 0.0, 1e6, 4.0),
                ..self.stabilization.clone()
            },
            search_ground_mm: finite_in(self.search_ground_mm, 1.0, 100.0, 30.0),
            plate_only: self.plate_only,
            keep_long_island_branches: self.keep_long_island_branches,
            adaptive_base: self.adaptive_base,
            braces_follow_trunks: self.braces_follow_trunks,
        }
    }

    /// The index of the size a band names.
    pub fn size_index(&self, id: &str) -> Option<usize> {
        self.sizes.iter().position(|s| s.id == id)
    }

    /// The sizing-table id of size `index`.
    pub fn band_id(&self, index: usize) -> String {
        format!("{ZONE_SIZE_PREFIX}{}", self.sizes[index].id)
    }

    /// The overhang threshold as the scans read it: the self-support angle
    /// from horizontal (faces flatter than it are overhangs).
    pub fn self_support_angle_deg(&self) -> f64 {
        90.0 - self.overhang.angle_deg
    }

    /// The first-layer band an island of `area_mm2` falls in: the enabled
    /// band with the largest minimum it reaches.
    pub fn first_layer_band(&self, area_mm2: f64) -> Option<&AreaBand> {
        self.first_layer
            .iter()
            .filter(|b| {
                b.enabled && area_mm2 >= b.min_area_mm2 && self.size_index(&b.size).is_some()
            })
            .max_by(|a, b| a.min_area_mm2.total_cmp(&b.min_area_mm2))
    }

    /// The reinforcement band an island body of `volume_mm3` falls in.
    pub fn reinforcement_band(&self, volume_mm3: f64) -> Option<&VolumeBand> {
        self.reinforcement
            .iter()
            .filter(|b| {
                b.enabled && volume_mm3 >= b.min_volume_mm3 && self.size_index(&b.size).is_some()
            })
            .max_by(|a, b| a.min_volume_mm3.total_cmp(&b.min_volume_mm3))
    }

    /// The heights above an island's first layer its reinforcement reads the
    /// body's section at, one per enabled band, ascending.
    pub fn section_heights_mm(&self) -> Vec<f64> {
        let mut heights: Vec<f64> = self
            .reinforcement
            .iter()
            .filter(|b| b.enabled)
            .map(|b| b.height_mm)
            .collect();
        heights.sort_by(f64::total_cmp);
        heights.dedup();
        heights
    }

    /// The largest body volume a band tells apart: an island body is
    /// measured up to it, never further.
    pub fn volume_cap_mm3(&self) -> f64 {
        let reinforce = self
            .reinforcement
            .iter()
            .filter(|b| b.enabled)
            .map(|b| b.min_volume_mm3)
            .fold(0.0, f64::max);
        let ignore = if self.ignore_small_islands.enabled {
            self.ignore_small_islands.volume_mm3
        } else {
            0.0
        };
        reinforce.max(ignore)
    }

    /// The size a support placed by hand takes: the overhang size, else the
    /// first island band's, else the first size.
    pub fn default_size_index(&self) -> Option<usize> {
        self.overhang
            .enabled
            .then(|| self.size_index(&self.overhang.size))
            .flatten()
            .or_else(|| {
                self.first_layer
                    .iter()
                    .find_map(|b| self.size_index(&b.size))
            })
            .or((!self.sizes.is_empty()).then_some(0))
    }

    /// SoulCrafted (#632): the size and spacing for a contact of size `size`,
    /// `spacing_mm` apart, inside a closed cavity, where nobody sees the mark
    /// a tip leaves. Up to [`CAVITY_SPREAD`] times farther apart, on a tip that
    /// many times wider (the same load on each square mm of contact), with a
    /// trunk no thinner, and no more than [`CAVITY_TRUNK_GROWTH`] times
    /// thicker: fewer, stiffer supports. `None` when the rules have no such
    /// size: the contact stays as the zone has it.
    pub fn cavity_size(&self, size: usize, spacing_mm: f64) -> Option<(usize, f64)> {
        let base = self.sizes.get(size)?;
        let fits = |s: &SupportSize| {
            s.trunk_diameter_mm >= base.trunk_diameter_mm - 1e-9
                && s.trunk_diameter_mm <= base.trunk_diameter_mm * CAVITY_TRUNK_GROWTH + 1e-9
                && s.tip_diameter_mm > base.tip_diameter_mm + 1e-9
        };
        let want = base.tip_diameter_mm * CAVITY_SPREAD;
        let sized = |a: &(usize, &SupportSize), b: &(usize, &SupportSize)| {
            a.1.tip_diameter_mm
                .total_cmp(&b.1.tip_diameter_mm)
                .then(a.1.trunk_diameter_mm.total_cmp(&b.1.trunk_diameter_mm))
        };
        let candidates = || self.sizes.iter().enumerate().filter(|(_, s)| fits(s));
        let (index, pick) = candidates()
            .filter(|(_, s)| s.tip_diameter_mm >= want - 1e-9)
            .min_by(sized)
            .or_else(|| candidates().max_by(sized))?;
        let spread = (pick.tip_diameter_mm / base.tip_diameter_mm).min(CAVITY_SPREAD);
        Some((index, spacing_mm * spread))
    }

    /// How close two supports `spacing_a_mm` and `spacing_b_mm` apart may
    /// stand before the less urgent one is dropped.
    pub fn dedup_radius_mm(spacing_a_mm: f64, spacing_b_mm: f64) -> f64 {
        (spacing_a_mm.max(spacing_b_mm) * DEDUP_SPACING_SHARE).max(0.2)
    }
}

/// How a pair of shafts is braced at one height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoBracingPattern {
    /// One diagonal, from the lower end of one shaft up to the other.
    SingleDiagonal,
    /// A diagonal each way: an X.
    CrossDiagonal,
    /// Diagonals one after the other, each leaning the other way.
    ZigZag,
}

/// The diagonal a reinforcement ring adds above itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GridDiagonal {
    None,
    Single,
    Cross,
}

/// The chain of braces a preset climbs every pair of shafts with (#360):
/// links `gap_mm` apart, one pattern for the bottom links, one for the
/// middle and one for the top, and a ring at each reinforcement height.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StackedBracing {
    /// From the top of one link to the bottom of the next (mm).
    pub gap_mm: f64,
    pub bottom_pattern: AutoBracingPattern,
    /// How many links, from the bottom, take `bottom_pattern`.
    pub bottom_repeat: u32,
    pub middle_pattern: AutoBracingPattern,
    pub top_pattern: AutoBracingPattern,
    /// How many links, from the top, take `top_pattern`.
    pub top_repeat: u32,
    /// Heights above the plate where every pair gets a ring (mm).
    pub reinforcement_heights_mm: Vec<f64>,
    /// What each ring adds in the link above it.
    pub reinforcement_diagonal: GridDiagonal,
}

impl Default for StackedBracing {
    fn default() -> Self {
        StackedBracing {
            gap_mm: 0.0,
            bottom_pattern: AutoBracingPattern::SingleDiagonal,
            bottom_repeat: 0,
            middle_pattern: AutoBracingPattern::SingleDiagonal,
            top_pattern: AutoBracingPattern::SingleDiagonal,
            top_repeat: 0,
            reinforcement_heights_mm: Vec::new(),
            reinforcement_diagonal: GridDiagonal::None,
        }
    }
}

/// A bracing preset: the brace diameter, the height the bracing starts at
/// above the plate, and its chain (gap, patterns, reinforcement rings).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BracingPreset {
    pub diameter_mm: f64,
    pub start_mm: f64,
    pub chain: StackedBracing,
}

impl Default for BracingPreset {
    fn default() -> Self {
        auto_support_bracing()
    }
}

/// A whole zone preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZonePreset {
    pub rules: ZoneRules,
    pub bracing: BracingPreset,
    /// How high the model stands above the plate for its supports, mm.
    pub auto_lift_mm: f64,
    /// The spacing of the pillars' grid, mm; `None` leaves the grid off, and
    /// a preset saved before the grid existed reads as that (#464).
    #[serde(default)]
    pub grid_mm: Option<f64>,
}

impl Default for ZonePreset {
    fn default() -> Self {
        minis_30()
    }
}

/// The trunk, base and base tip every J3D size shares; `tip` sets the rest.
fn j3d(id: &str, tip: f64) -> SupportSize {
    SupportSize {
        id: id.to_owned(),
        tip_diameter_mm: tip,
        tip_length_mm: 2.3,
        penetration_mm: 0.0,
        break_point_mm: 0.0,
        trunk_diameter_mm: 1.1,
        base_diameter_mm: 5.0,
        base_thickness_mm: 0.25,
        join_cone_mm: 0.4,
        base_tip: Some(BaseTip {
            length_mm: 2.0,
            diameter_mm: tip,
        }),
    }
}

/// A factory size: no join cone, no base tip of its own.
fn factory(
    id: &str,
    tip: f64,
    tip_length: f64,
    trunk: f64,
    base: f64,
    thickness: f64,
) -> SupportSize {
    SupportSize {
        id: id.to_owned(),
        tip_diameter_mm: tip,
        tip_length_mm: tip_length,
        penetration_mm: 0.0,
        break_point_mm: 0.0,
        trunk_diameter_mm: trunk,
        base_diameter_mm: base,
        base_thickness_mm: thickness,
        join_cone_mm: 0.0,
        base_tip: None,
    }
}

/// The sizes both setups pick from: the four J3D sizes and the three
/// factory ones.
pub fn support_sizes() -> Vec<SupportSize> {
    vec![
        j3d("extrasmall", 0.18),
        j3d("small", 0.24),
        j3d("medium", 0.30),
        j3d("large", 0.40),
        factory("light", 0.30, 2.0, 1.0, 6.0, 0.25),
        factory("factory-medium", 0.60, 3.0, 1.3, 9.0, 0.50),
        factory("heavy", 1.00, 4.0, 3.0, 12.0, 0.50),
    ]
}

/// The smallest tip there is: what goes on an island too narrow for the
/// tips of its preset, before it is given up as too small for any.
pub fn smallest_size() -> SupportSize {
    support_sizes()
        .into_iter()
        .min_by(|a, b| a.tip_diameter_mm.total_cmp(&b.tip_diameter_mm))
        .expect("the sizes that ship")
}

fn chain(
    gap_mm: f64,
    (bottom_pattern, bottom_repeat): (AutoBracingPattern, u32),
    middle_pattern: AutoBracingPattern,
    (top_pattern, top_repeat): (AutoBracingPattern, u32),
    reinforcement_heights_mm: [f64; 2],
    reinforcement_diagonal: GridDiagonal,
) -> StackedBracing {
    StackedBracing {
        gap_mm,
        bottom_pattern,
        bottom_repeat,
        middle_pattern,
        top_pattern,
        top_repeat,
        reinforcement_heights_mm: reinforcement_heights_mm.to_vec(),
        reinforcement_diagonal,
    }
}

const SIMPLE: AutoBracingPattern = AutoBracingPattern::SingleDiagonal;
const DOUBLE: AutoBracingPattern = AutoBracingPattern::CrossDiagonal;

/// "Auto support" bracing, the one both setups use: double diagonal at
/// the top, simple below.
pub fn auto_support_bracing() -> BracingPreset {
    BracingPreset {
        diameter_mm: 0.7,
        start_mm: 5.0,
        chain: chain(
            1.0,
            (SIMPLE, 1),
            SIMPLE,
            (DOUBLE, 1),
            [30.0, 60.0],
            GridDiagonal::None,
        ),
    }
}

/// The other bracing presets, by name, for a preset of the person's own.
pub fn bracing_presets() -> Vec<(&'static str, BracingPreset)> {
    let uniform = |p: AutoBracingPattern| (p, 0);
    vec![
        ("auto support", auto_support_bracing()),
        (
            "default",
            BracingPreset {
                diameter_mm: 0.9,
                start_mm: 1.0,
                chain: chain(
                    0.0,
                    (SIMPLE, 1),
                    SIMPLE,
                    (DOUBLE, 1),
                    [30.0, 60.0],
                    GridDiagonal::None,
                ),
            },
        ),
        (
            "small object",
            BracingPreset {
                diameter_mm: 0.8,
                start_mm: 1.0,
                chain: chain(
                    0.0,
                    uniform(DOUBLE),
                    DOUBLE,
                    uniform(DOUBLE),
                    [10.0, 30.0],
                    GridDiagonal::None,
                ),
            },
        ),
        (
            "tall object",
            BracingPreset {
                diameter_mm: 2.0,
                start_mm: 1.0,
                chain: chain(
                    0.0,
                    (DOUBLE, 1),
                    SIMPLE,
                    (DOUBLE, 2),
                    [20.0, 50.0],
                    GridDiagonal::Single,
                ),
            },
        ),
        (
            "strong",
            BracingPreset {
                diameter_mm: 1.0,
                // 0 in the setup; the bracing engine starts at 0.1 mm at least.
                start_mm: 0.1,
                chain: chain(
                    0.0,
                    uniform(DOUBLE),
                    DOUBLE,
                    uniform(DOUBLE),
                    [30.0, 50.0],
                    GridDiagonal::Cross,
                ),
            },
        ),
    ]
}

fn area(min_area_mm2: f64, spacing_mm: f64, size: &str) -> AreaBand {
    AreaBand {
        enabled: true,
        min_area_mm2,
        spacing_mm,
        size: size.to_owned(),
    }
}

fn volume(min_volume_mm3: f64, height_mm: f64, spacing_mm: f64, size: &str) -> VolumeBand {
    VolumeBand {
        enabled: true,
        min_volume_mm3,
        height_mm,
        spacing_mm,
        size: size.to_owned(),
    }
}

/// "Miniatures 20~65 mm".
pub fn minis_30() -> ZonePreset {
    ZonePreset {
        rules: ZoneRules {
            sizes: support_sizes(),
            first_layer: vec![
                area(0.0, 0.8, "small"),
                area(1.05, 2.0, "medium"),
                area(50.0, 2.0, "large"),
            ],
            ignore_small_islands: IgnoreSmallIslands {
                enabled: false,
                volume_mm3: 0.02,
                height_mm: 0.1,
            },
            reinforcement: vec![
                volume(0.1, 1.5, 1.0, "small"),
                volume(10.0, 1.5, 1.8, "medium"),
                volume(95.0, 1.5, 2.5, "large"),
            ],
            overhang: OverhangRule {
                enabled: true,
                angle_deg: 38.0,
                spacing_mm: 1.8,
                size: "small".to_owned(),
                min_area_mm2: 0.8,
            },
            stabilization: StabilizationRule {
                enabled: true,
                spacing_mm: 3.8,
                size: "extrasmall".to_owned(),
                min_area_mm2: 4.0,
            },
            search_ground_mm: 30.0,
            plate_only: false,
            keep_long_island_branches: false,
            adaptive_base: false,
            braces_follow_trunks: false,
        },
        bracing: auto_support_bracing(),
        auto_lift_mm: 5.0,
        grid_mm: Some(7.0),
    }
}

/// "Statues 150 mm+": Damian's setup for figures. Its overhang tips hold
/// a figure that big and are too thick on a smaller one (#479).
pub fn figures_150() -> ZonePreset {
    ZonePreset {
        rules: ZoneRules {
            sizes: support_sizes(),
            first_layer: vec![
                area(0.0, 1.4, "small"),
                area(5.0, 1.4, "medium"),
                area(10.0, 3.0, "large"),
            ],
            ignore_small_islands: IgnoreSmallIslands {
                enabled: true,
                volume_mm3: 0.02,
                height_mm: 0.1,
            },
            reinforcement: vec![
                volume(0.1, 1.8, 1.8, "small"),
                volume(10.0, 3.0, 1.8, "medium"),
                volume(200.0, 3.0, 1.8, "large"),
            ],
            overhang: OverhangRule {
                enabled: true,
                angle_deg: 35.0,
                spacing_mm: 2.8,
                size: "factory-medium".to_owned(),
                min_area_mm2: 8.84,
            },
            stabilization: StabilizationRule {
                enabled: true,
                spacing_mm: 10.0,
                size: "extrasmall".to_owned(),
                min_area_mm2: 10.0,
            },
            search_ground_mm: 30.0,
            plate_only: false,
            keep_long_island_branches: false,
            adaptive_base: false,
            braces_follow_trunks: false,
        },
        bracing: auto_support_bracing(),
        auto_lift_mm: 5.0,
        grid_mm: Some(4.0),
    }
}

/// "Figures 65~150 mm": "Statues 150 mm+" with thinner overhang tips, the
/// largest J3D tip 2.4 mm apart instead of the 0.60 mm factory tip 2.8 mm
/// apart, so each overhang tip carries a load for its contact between
/// those of the two other setups (#479).
pub fn figures_70() -> ZonePreset {
    let mut preset = figures_150();
    preset.rules.overhang.size = "large".to_owned();
    preset.rules.overhang.spacing_mm = 2.4;
    preset
}

/// The self-support angle a zone preset's rules classify by, degrees from
/// horizontal, inside the bounds the scans accept.
pub fn zone_self_support_angle_deg(rules: &ZoneRules) -> f64 {
    rules.self_support_angle_deg().clamp(20.0, 75.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_band_names_a_size_that_exists() {
        for preset in [minis_30(), figures_70(), figures_150()] {
            let r = &preset.rules;
            let names = r
                .first_layer
                .iter()
                .map(|b| &b.size)
                .chain(r.reinforcement.iter().map(|b| &b.size))
                .chain([&r.overhang.size, &r.stabilization.size]);
            for name in names {
                assert!(r.size_index(name).is_some(), "{name}");
            }
            assert_eq!(r.clamped(), *r, "the setups are inside every bound");
        }
    }

    #[test]
    fn the_figures_setups_differ_in_their_overhang_tips_alone() {
        let (mid, big) = (figures_70(), figures_150());
        let overhang =
            |p: &ZonePreset| (p.rules.overhang.size.clone(), p.rules.overhang.spacing_mm);
        assert_eq!(overhang(&mid), ("large".to_owned(), 2.4));
        assert_eq!(overhang(&big), ("factory-medium".to_owned(), 2.8));
        let mut back = mid;
        back.rules.overhang = big.rules.overhang.clone();
        assert_eq!(back, big);
    }

    #[test]
    fn the_sizes_are_the_setup_values() {
        let sizes = support_sizes();
        let tips: Vec<f64> = sizes.iter().map(|s| s.tip_diameter_mm).collect();
        assert_eq!(tips, [0.18, 0.24, 0.3, 0.4, 0.3, 0.6, 1.0]);
        let small = &sizes[1];
        assert_eq!(
            (
                small.tip_length_mm,
                small.trunk_diameter_mm,
                small.join_cone_mm
            ),
            (2.3, 1.1, 0.4)
        );
        assert_eq!(
            (small.base_diameter_mm, small.base_thickness_mm),
            (5.0, 0.25)
        );
        assert_eq!(small.base_tip.unwrap().length_mm, 2.0);
        assert_eq!(small.base_tip.unwrap().diameter_mm, 0.24);
        let medium = &sizes[5];
        assert_eq!(
            (
                medium.tip_diameter_mm,
                medium.tip_length_mm,
                medium.trunk_diameter_mm
            ),
            (0.6, 3.0, 1.3)
        );
        assert_eq!(
            (medium.base_diameter_mm, medium.base_thickness_mm),
            (9.0, 0.5)
        );
        assert!(medium.base_tip.is_none());
        assert!(
            sizes
                .iter()
                .all(|s| s.penetration_mm == 0.0 && s.break_point_mm == 0.0)
        );
    }
}
