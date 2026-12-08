/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The support presets as data: the sizes a preset names, the rules by
//! zone that place them, the braces, and the three presets that ship
//! (Damian's, #360).
//!
//! Everything here is a stored format: the user's settings, the saved
//! changes of the built-in presets, own presets and share files carry these
//! keys. Every struct reads with every key absent (the struct's default
//! fills it) and never refuses a key it does not know.
//!
//! [`ZonePreset::clamped`] keeps every number inside the bounds the engine
//! works in; each bound carries its reason next to it.

use serde::{Deserialize, Deserializer, Serialize};

/// One support size: its tip, its shaft and its base.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SupportSize {
    /// What presets and hand sizes call it.
    pub id: String,
    pub tip_diameter_mm: f64,
    pub tip_length_mm: f64,
    /// How much deeper than its radius the tip sinks into the model.
    pub penetration_mm: f64,
    /// A neck where the support breaks off; 0 for none.
    pub break_point_mm: f64,
    pub trunk_diameter_mm: f64,
    pub base_diameter_mm: f64,
    pub base_thickness_mm: f64,
    /// The cone from the base up to the trunk; 0 for none.
    pub join_cone_mm: f64,
    /// The tip a support standing on the model ends in, below; `None` ends
    /// it in the top tip's shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_tip: Option<BaseTip>,
}

/// The tip an on-model support ends in, below.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BaseTip {
    pub length_mm: f64,
    pub diameter_mm: f64,
}

impl Default for BaseTip {
    fn default() -> Self {
        BaseTip {
            length_mm: 2.0,
            diameter_mm: 0.30,
        }
    }
}

impl Default for SupportSize {
    /// A profile for a preset that names no size at all: a middle tip on
    /// the trunk and base the hand sizes share.
    fn default() -> Self {
        SupportSize {
            id: String::new(),
            tip_diameter_mm: 0.30,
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

/// `v` inside `lo..=hi`, or `fallback` when it is not a number.
fn within(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

// Bounds of a size (section 7.4 of the support settings' specification).
/// Three pixels (#724) of the finest panel the printer library has (17 µm),
/// rounded up to the next hundredth: a thinner tip no printer draws whole.
const TIP_MIN_MM: f64 = 0.06;
/// The widest shaft a shipped size has (heavy, 3 mm): a tip wider than any
/// shaft is no longer a tip.
const TIP_MAX_MM: f64 = 3.0;
/// Two layers at 0.2 mm, the thickest layer a shipped resin profile uses:
/// shorter, the cone does not show in the slice.
const TIP_LENGTH_MIN_MM: f64 = 0.4;
/// A 0.3 mm tip 10 mm long buckles (both ends held, E 1000 MPa) under
/// about 0.01 N, a fifth of what a Miniatures overhang tip carries.
const TIP_LENGTH_MAX_MM: f64 = 10.0;
/// The tip sinks its radius already; a millimetre more eats half of
/// Hollow's default 2 mm wall.
const PENETRATION_MAX_MM: f64 = 1.0;
/// Three pixels of the coarsest panel in the library (137 µm), rounded up:
/// every printer draws every shaft.
const TRUNK_MIN_MM: f64 = 0.42;
/// A 10 mm shaft is a column, not a support.
const TRUNK_MAX_MM: f64 = 10.0;
/// Under a third of the shortest plate side in the library (68 mm).
const BASE_MAX_MM: f64 = 20.0;
/// One layer at 0.05 mm at least; under the 5 mm lift at most.
const BASE_THICKNESS_MM: (f64, f64) = (0.05, 3.0);
/// Under the 5 mm lift.
const JOIN_CONE_MAX_MM: f64 = 5.0;

impl SupportSize {
    /// The size with every number inside the engine's bounds.
    pub fn clamped(&self) -> Self {
        let tip = within(self.tip_diameter_mm, TIP_MIN_MM, TIP_MAX_MM, 0.30);
        let length = within(
            self.tip_length_mm,
            TIP_LENGTH_MIN_MM,
            TIP_LENGTH_MAX_MM,
            2.3,
        );
        let trunk = within(self.trunk_diameter_mm, TRUNK_MIN_MM, TRUNK_MAX_MM, 1.1);
        SupportSize {
            id: self.id.clone(),
            tip_diameter_mm: tip,
            tip_length_mm: length,
            penetration_mm: within(self.penetration_mm, 0.0, PENETRATION_MAX_MM, 0.0),
            // The neck is part of the tip.
            break_point_mm: within(self.break_point_mm, 0.0, length, 0.0),
            trunk_diameter_mm: trunk,
            // A base narrower than its shaft is no base.
            base_diameter_mm: within(
                self.base_diameter_mm,
                trunk,
                BASE_MAX_MM,
                5.0_f64.max(trunk),
            ),
            base_thickness_mm: within(
                self.base_thickness_mm,
                BASE_THICKNESS_MM.0,
                BASE_THICKNESS_MM.1,
                0.25,
            ),
            join_cone_mm: within(self.join_cone_mm, 0.0, JOIN_CONE_MAX_MM, 0.4),
            // The same part as the top tip, below.
            base_tip: self.base_tip.map(|t| BaseTip {
                length_mm: within(t.length_mm, TIP_LENGTH_MIN_MM, TIP_LENGTH_MAX_MM, length),
                diameter_mm: within(t.diameter_mm, TIP_MIN_MM, TIP_MAX_MM, tip),
            }),
        }
    }
}

/// Islands whose first layer covers at least `min_area_mm2` take tips of
/// `size`, `spacing_mm` apart.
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
            size: "small".to_owned(),
        }
    }
}

/// Islands whose body holds at least `min_volume_mm3` take tips of `size`
/// round their flank, `height_mm` over their first layer.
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
            size: "small".to_owned(),
        }
    }
}

/// Islands under both numbers are left alone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IgnoreSmallIslands {
    pub enabled: bool,
    pub volume_mm3: f64,
    pub height_mm: f64,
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

/// Faces leaning past `angle_deg` from a wall take tips of `size`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OverhangRule {
    pub enabled: bool,
    /// From vertical: 0° a wall, 90° a ceiling.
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
            size: "small".to_owned(),
            min_area_mm2: 1.0,
        }
    }
}

/// Down-facing faces short of the overhang angle take a few tips of `size`.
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
            size: "extrasmall".to_owned(),
            min_area_mm2: 4.0,
        }
    }
}

/// A preset's rules by zone, with the sizes they name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZoneRules {
    pub sizes: Vec<SupportSize>,
    /// The islands' first layers, by area.
    pub first_layer: Vec<AreaBand>,
    pub ignore_small_islands: IgnoreSmallIslands,
    /// Round the islands' bodies, by volume.
    pub reinforcement: Vec<VolumeBand>,
    pub overhang: OverhangRule,
    pub stabilization: StabilizationRule,
    /// How far down a support may stand on the model below.
    pub search_ground_mm: f64,
    /// Every support stands on the plate.
    pub plate_only: bool,
    /// Kept for the panel; the engine does not read it (#471).
    pub keep_long_island_branches: bool,
    /// Kept for the panel; the engine does not read it (#471).
    pub adaptive_base: bool,
    /// Kept for the panel; the engine does not read it (#471).
    pub braces_follow_trunks: bool,
}

impl Default for ZoneRules {
    /// The Miniatures preset's: a file that names no rules means it.
    fn default() -> Self {
        miniatures().rules
    }
}

// Bounds of the rules (section 7.4).
/// Two 0.24 mm tips (Miniatures' overhang) closer than 0.3 mm touch; past
/// 50 mm (the grid's largest bound) a wider spacing helps nothing.
const SPACING_MM: (f64, f64) = (0.3, 50.0);
/// Larger than the largest plate in the library (about 300 × 300 mm).
const AREA_MAX_MM2: f64 = 1e5;
/// At least two layers; 30 mm is above any island body a band looks at.
const REINFORCEMENT_HEIGHT_MM: (f64, f64) = (0.1, 30.0);
const VOLUME_MAX_MM3: f64 = 1e9;
/// The panel's ranges for an island small enough to leave alone.
const SMALL_ISLAND_VOLUME_MAX_MM3: f64 = 1000.0;
const SMALL_ISLAND_HEIGHT_MAX_MM: f64 = 10.0;
/// Within 10° of vertical a face is a wall no tip holds square; past 80° a
/// ceiling would go unsupported, which no preset may ask for.
const OVERHANG_DEG: (f64, f64) = (10.0, 80.0);
/// The panel's range; 0 never looks for the model below.
const SEARCH_GROUND_MAX_MM: f64 = 200.0;

fn spacing(v: f64) -> f64 {
    within(v, SPACING_MM.0, SPACING_MM.1, 2.0)
}

fn area(v: f64, fallback: f64) -> f64 {
    within(v, 0.0, AREA_MAX_MM2, fallback)
}

impl ZoneRules {
    /// The rules with every number inside the engine's bounds.
    pub fn clamped(&self) -> Self {
        let mut out = self.clone();
        out.sizes = self.sizes.iter().map(SupportSize::clamped).collect();
        for b in &mut out.first_layer {
            b.min_area_mm2 = area(b.min_area_mm2, 0.0);
            b.spacing_mm = spacing(b.spacing_mm);
        }
        for b in &mut out.reinforcement {
            b.min_volume_mm3 = within(b.min_volume_mm3, 0.0, VOLUME_MAX_MM3, 0.1);
            b.height_mm = within(
                b.height_mm,
                REINFORCEMENT_HEIGHT_MM.0,
                REINFORCEMENT_HEIGHT_MM.1,
                1.5,
            );
            b.spacing_mm = spacing(b.spacing_mm);
        }
        let small = &mut out.ignore_small_islands;
        small.volume_mm3 = within(small.volume_mm3, 0.0, SMALL_ISLAND_VOLUME_MAX_MM3, 0.02);
        small.height_mm = within(small.height_mm, 0.0, SMALL_ISLAND_HEIGHT_MAX_MM, 0.1);
        let o = &mut out.overhang;
        o.angle_deg = within(o.angle_deg, OVERHANG_DEG.0, OVERHANG_DEG.1, 45.0);
        o.spacing_mm = spacing(o.spacing_mm);
        o.min_area_mm2 = area(o.min_area_mm2, 1.0);
        let s = &mut out.stabilization;
        s.spacing_mm = spacing(s.spacing_mm);
        s.min_area_mm2 = area(s.min_area_mm2, 4.0);
        out.search_ground_mm = within(out.search_ground_mm, 0.0, SEARCH_GROUND_MAX_MM, 30.0);
        out
    }

    /// Where the size `id` stands in [`Self::sizes`].
    pub fn size_index(&self, id: &str) -> Option<usize> {
        self.sizes.iter().position(|s| s.id == id)
    }

    /// The size a support takes when none is asked for: the overhang's when
    /// that rule is on and its size is known, else the first first-layer
    /// band's whose size is known, else the first size.
    pub fn default_size_index(&self) -> Option<usize> {
        if self.overhang.enabled
            && let Some(i) = self.size_index(&self.overhang.size)
        {
            return Some(i);
        }
        self.first_layer
            .iter()
            .find_map(|b| self.size_index(&b.size))
            .or_else(|| (!self.sizes.is_empty()).then_some(0))
    }
}

/// How the panel's bracing rows read a link between two shafts. Kept for
/// the panel; the engine does not read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoBracingPattern {
    /// One diagonal per link.
    Single,
    /// Two diagonals crossing.
    Crossed,
    /// Diagonals leaning each way in turn.
    Alternating,
}

/// The diagonal across the reinforcement rings the panel shows. Kept for
/// the panel; the engine does not read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GridDiagonal {
    None,
    Single,
    Cross,
}

/// The stacking the panel shows for a bracing preset (#363). Kept for the
/// panel; the engine does not read it: braces are laid by
/// [`crate::forces`] from their loads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StackedBracing {
    pub bottom_pattern: AutoBracingPattern,
    pub middle_pattern: AutoBracingPattern,
    pub top_pattern: AutoBracingPattern,
    pub reinforcement_diagonal: GridDiagonal,
    pub gap_mm: f64,
    pub bottom_repeat: u32,
    pub top_repeat: u32,
    pub reinforcement_heights_mm: Vec<f64>,
}

impl Default for StackedBracing {
    fn default() -> Self {
        StackedBracing {
            bottom_pattern: AutoBracingPattern::Crossed,
            middle_pattern: AutoBracingPattern::Single,
            top_pattern: AutoBracingPattern::Single,
            reinforcement_diagonal: GridDiagonal::None,
            gap_mm: 0.0,
            bottom_repeat: 1,
            top_repeat: 1,
            reinforcement_heights_mm: Vec::new(),
        }
    }
}

/// Reads a stacking, or the default one from anything it cannot read:
/// earlier files wrote it in a shape of their own, and the engine never
/// reads it, so a file opens whatever it holds there.
fn lenient_stacking<'de, D: Deserializer<'de>>(d: D) -> Result<StackedBracing, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        Read(StackedBracing),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Either::deserialize(d)? {
        Either::Read(s) => s,
        Either::Other(_) => StackedBracing::default(),
    })
}

/// The braces of a preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BracingPreset {
    pub diameter_mm: f64,
    /// Over the raft, where braces may start.
    pub start_mm: f64,
    /// Kept for the panel; the engine does not read it.
    #[serde(deserialize_with = "lenient_stacking")]
    pub chain: StackedBracing,
}

impl Default for BracingPreset {
    /// The "auto support" bracing.
    fn default() -> Self {
        bracing(0.7, 5.0)
    }
}

fn bracing(diameter_mm: f64, start_mm: f64) -> BracingPreset {
    BracingPreset {
        diameter_mm,
        start_mm,
        chain: StackedBracing::default(),
    }
}

impl BracingPreset {
    /// The panel's ranges.
    pub fn clamped(&self) -> Self {
        BracingPreset {
            diameter_mm: within(self.diameter_mm, 0.1, 10.0, 0.7),
            start_mm: within(self.start_mm, 0.0, 100.0, 5.0),
            chain: self.chain.clone(),
        }
    }
}

/// A preset: its rules by zone, its braces, how high it lifts a model off
/// the plate and the grid its pillars stand on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ZonePreset {
    pub rules: ZoneRules,
    pub bracing: BracingPreset,
    pub auto_lift_mm: f64,
    /// Absent: no grid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_mm: Option<f64>,
}

impl Default for ZonePreset {
    fn default() -> Self {
        miniatures()
    }
}

/// The panel's range for the lift.
const AUTO_LIFT_MAX_MM: f64 = 50.0;
/// Under 2 mm, neighbouring pillars (shafts of 1 to 3 mm) touch.
const GRID_MM: (f64, f64) = (2.0, 50.0);

impl ZonePreset {
    /// The preset with every number inside the engine's bounds.
    pub fn clamped(&self) -> Self {
        ZonePreset {
            rules: self.rules.clamped(),
            bracing: self.bracing.clamped(),
            auto_lift_mm: within(self.auto_lift_mm, 0.0, AUTO_LIFT_MAX_MM, 5.0),
            grid_mm: self.grid_mm.map(|g| within(g, GRID_MM.0, GRID_MM.1, 7.0)),
        }
    }
}

// The presets that ship: Damian's (#360), as data.

fn size(
    id: &str,
    tip: f64,
    length: f64,
    trunk: f64,
    base: f64,
    thick: f64,
    cone: f64,
) -> SupportSize {
    SupportSize {
        id: id.to_owned(),
        tip_diameter_mm: tip,
        tip_length_mm: length,
        penetration_mm: 0.0,
        break_point_mm: 0.0,
        trunk_diameter_mm: trunk,
        base_diameter_mm: base,
        base_thickness_mm: thick,
        join_cone_mm: cone,
        base_tip: None,
    }
}

fn hand_size(id: &str, tip: f64) -> SupportSize {
    SupportSize {
        base_tip: Some(BaseTip {
            length_mm: 2.0,
            diameter_mm: tip,
        }),
        ..size(id, tip, 2.3, 1.1, 5.0, 0.25, 0.4)
    }
}

/// The seven sizes the presets ship with, in order.
pub fn shipped_sizes() -> Vec<SupportSize> {
    vec![
        hand_size("extrasmall", 0.18),
        hand_size("small", 0.24),
        hand_size("medium", 0.30),
        hand_size("large", 0.40),
        size("light", 0.30, 2.00, 1.00, 6.00, 0.25, 0.0),
        size("factory-medium", 0.60, 3.00, 1.30, 9.00, 0.50, 0.0),
        size("heavy", 1.00, 4.00, 3.00, 12.00, 0.50, 0.0),
    ]
}

/// The shipped size with the narrowest tip.
pub fn smallest_size() -> SupportSize {
    shipped_sizes()
        .into_iter()
        .min_by(|a, b| a.tip_diameter_mm.total_cmp(&b.tip_diameter_mm))
        .expect("sizes ship")
}

/// The bracing presets, in order.
pub fn bracing_presets() -> Vec<(&'static str, BracingPreset)> {
    vec![
        ("auto support", bracing(0.7, 5.0)),
        ("default", bracing(0.9, 1.0)),
        ("small object", bracing(0.8, 1.0)),
        ("tall object", bracing(2.0, 1.0)),
        ("strong", bracing(1.0, 0.0)),
    ]
}

fn area_band(min: f64, spacing: f64, size: &str) -> AreaBand {
    AreaBand {
        enabled: true,
        min_area_mm2: min,
        spacing_mm: spacing,
        size: size.to_owned(),
    }
}

fn volume_band(min: f64, height: f64, spacing: f64, size: &str) -> VolumeBand {
    VolumeBand {
        enabled: true,
        min_volume_mm3: min,
        height_mm: height,
        spacing_mm: spacing,
        size: size.to_owned(),
    }
}

/// "Miniatures 20~65 mm".
pub fn miniatures() -> ZonePreset {
    ZonePreset {
        rules: ZoneRules {
            sizes: shipped_sizes(),
            first_layer: vec![
                area_band(0.0, 0.80, "small"),
                area_band(1.05, 2.00, "medium"),
                area_band(50.0, 2.00, "large"),
            ],
            ignore_small_islands: IgnoreSmallIslands {
                enabled: false,
                volume_mm3: 0.02,
                height_mm: 0.10,
            },
            reinforcement: vec![
                volume_band(0.1, 1.5, 1.00, "small"),
                volume_band(10.0, 1.5, 1.80, "medium"),
                volume_band(95.0, 1.5, 2.50, "large"),
            ],
            overhang: OverhangRule {
                enabled: true,
                angle_deg: 38.0,
                spacing_mm: 1.80,
                size: "small".to_owned(),
                min_area_mm2: 0.80,
            },
            stabilization: StabilizationRule {
                enabled: true,
                spacing_mm: 3.80,
                size: "extrasmall".to_owned(),
                min_area_mm2: 4.0,
            },
            search_ground_mm: 30.0,
            plate_only: false,
            keep_long_island_branches: false,
            adaptive_base: false,
            braces_follow_trunks: false,
        },
        bracing: BracingPreset::default(),
        auto_lift_mm: 5.0,
        grid_mm: Some(7.0),
    }
}

/// "Statues 150 mm+".
pub fn statues() -> ZonePreset {
    ZonePreset {
        rules: ZoneRules {
            sizes: shipped_sizes(),
            first_layer: vec![
                area_band(0.0, 1.40, "small"),
                area_band(5.0, 1.40, "medium"),
                area_band(10.0, 3.00, "large"),
            ],
            ignore_small_islands: IgnoreSmallIslands {
                enabled: true,
                volume_mm3: 0.02,
                height_mm: 0.10,
            },
            reinforcement: vec![
                volume_band(0.1, 1.8, 1.80, "small"),
                volume_band(10.0, 3.0, 1.80, "medium"),
                volume_band(200.0, 3.0, 1.80, "large"),
            ],
            overhang: OverhangRule {
                enabled: true,
                angle_deg: 35.0,
                spacing_mm: 2.80,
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
        bracing: BracingPreset::default(),
        auto_lift_mm: 5.0,
        grid_mm: Some(4.0),
    }
}

/// "Figures 65~150 mm": the Statues' preset with a finer overhang (#479).
pub fn figures() -> ZonePreset {
    let mut p = statues();
    p.rules.overhang.spacing_mm = 2.40;
    p.rules.overhang.size = "large".to_owned();
    p
}
