/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What the person picks for a run: the preset, the raft and the braces,
//! and how those become the [`Rules`] a generation follows.
//!
//! The keys are a stored format (the settings file, the built-in presets'
//! saved changes, own presets, share files, the recipe of a saved set), so
//! they stay as they are; keys an earlier file carries that no field reads
//! any more are passed over.

use serde::{Deserialize, Serialize};

use crate::forces::Bracing;
use crate::model::{Profile, ProfileTip, Raft, RaftKind};
use crate::preset_data::{SupportSize, ZonePreset, miniatures};
use crate::rules::{IslandBand, Reinforcement, Rules, ZoneRule};

/// What lies under the supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RaftMode {
    #[default]
    Solid,
    Lines,
    Off,
}

/// How high a model resting on the plate is raised before its supports are
/// made, unless its preset says otherwise: Damian's auto-lift (#360, #131).
pub const DEFAULT_SUPPORT_LIFT_MM: f64 = 5.0;

/// The lift a model resting on the plate takes: what is configured, never
/// under [`DEFAULT_SUPPORT_LIFT_MM`].
pub fn recommended_lift_mm(configured_mm: Option<f64>) -> f64 {
    match configured_mm {
        Some(v) if v.is_finite() => v.max(DEFAULT_SUPPORT_LIFT_MM),
        _ => DEFAULT_SUPPORT_LIFT_MM,
    }
}

/// The profile a support of `size` is made of.
pub fn profile_of(size: &SupportSize) -> Profile {
    let s = size.clamped();
    Profile {
        tip: ProfileTip {
            diameter_mm: s.tip_diameter_mm,
            length_mm: s.tip_length_mm,
        },
        penetration_mm: s.penetration_mm,
        neck_mm: s.break_point_mm,
        shaft_mm: s.trunk_diameter_mm,
        base_mm: s.base_diameter_mm,
        base_thickness_mm: s.base_thickness_mm,
        join_cone_mm: s.join_cone_mm,
        foot_tip: s.base_tip.map(|t| ProfileTip {
            diameter_mm: t.diameter_mm,
            length_mm: t.length_mm,
        }),
    }
}

/// The size a support of `profile` is, called `id`.
pub fn size_of(profile: &Profile, id: &str) -> SupportSize {
    SupportSize {
        id: id.to_owned(),
        tip_diameter_mm: profile.tip.diameter_mm,
        tip_length_mm: profile.tip.length_mm,
        penetration_mm: profile.penetration_mm,
        break_point_mm: profile.neck_mm,
        trunk_diameter_mm: profile.shaft_mm,
        base_diameter_mm: profile.base_mm,
        base_thickness_mm: profile.base_thickness_mm,
        join_cone_mm: profile.join_cone_mm,
        base_tip: profile.foot_tip.map(|t| crate::preset_data::BaseTip {
            length_mm: t.length_mm,
            diameter_mm: t.diameter_mm,
        }),
    }
}

/// The settings of a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SupportSettings {
    pub bracing: bool,
    pub raft: RaftMode,
    pub raft_thickness_mm: f64,
    /// One raft of lines under every set that asks for it (#556).
    #[serde(skip_serializing_if = "is_false")]
    pub one_raft: bool,
    #[serde(rename = "zones", skip_serializing_if = "Option::is_none")]
    pub preset: Option<ZonePreset>,
    /// Kept for the panel; the engine does not read it (#138).
    pub raft_wall: bool,
    /// Kept for the panel; the engine does not read it (#99).
    pub raft_holes_mm: f64,
    /// Kept for the panel; the engine does not read it (#138).
    pub raft_pads: bool,
    /// Kept for the panel; the engine does not read it (#138).
    pub raft_tabs: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl Default for SupportSettings {
    fn default() -> Self {
        SupportSettings {
            bracing: true,
            raft: RaftMode::Lines,
            raft_thickness_mm: 0.5,
            one_raft: false,
            preset: Some(miniatures()),
            raft_wall: true,
            raft_holes_mm: 0.0,
            raft_pads: false,
            raft_tabs: false,
        }
    }
}

/// Two layers at 0.05 mm at least, under the 5 mm lift at most.
const RAFT_THICKNESS_MM: (f64, f64) = (0.1, 3.0);
/// Our raft (#435, #518): how far a solid one reaches past the bases, and
/// how wide a lines one's beams are. #360 kept ours as it was.
const RAFT_MARGIN_MM: f64 = 1.0;
const RAFT_LINE_MM: f64 = 1.0;
/// How many neighbours each pillar is braced to (the design's §4.4).
const BRACED_NEIGHBOURS: usize = 2;
/// A neighbour is braced within this many grid cells (§4.5): the ring of
/// nodes round a pillar and the next.
const BRACE_REACH_CELLS: f64 = 2.0;
/// The cell the reach counts in without a grid: the Miniatures' grid.
const CELL_WITHOUT_GRID_MM: f64 = 7.0;

impl SupportSettings {
    /// The settings with every number inside the engine's bounds, and a
    /// preset always named.
    pub fn clamped(&self) -> Self {
        let thickness = if self.raft_thickness_mm.is_finite() {
            self.raft_thickness_mm
                .clamp(RAFT_THICKNESS_MM.0, RAFT_THICKNESS_MM.1)
        } else {
            0.5
        };
        SupportSettings {
            raft_thickness_mm: thickness,
            preset: Some(self.zone_preset()),
            raft_holes_mm: if self.raft_holes_mm.is_finite() {
                self.raft_holes_mm.max(0.0)
            } else {
                0.0
            },
            ..self.clone()
        }
    }

    /// The preset, inside the engine's bounds: Miniatures without one.
    pub fn zone_preset(&self) -> ZonePreset {
        self.preset.clone().unwrap_or_else(miniatures).clamped()
    }

    /// How high a model resting on the plate is raised.
    pub fn lift_mm(&self) -> f64 {
        self.zone_preset().auto_lift_mm
    }

    /// The overhang angle, from vertical (0° a wall, 90° a ceiling).
    pub fn overhang_angle_deg(&self) -> f64 {
        self.zone_preset().rules.overhang.angle_deg
    }

    /// The same angle from horizontal: the steepest a face leans and still
    /// prints on its own (the overhang map's).
    pub fn free_standing_angle_deg(&self) -> f64 {
        90.0 - self.overhang_angle_deg()
    }

    /// How far apart the overhang rule spaces its tips (#484).
    pub fn tip_reach_mm(&self) -> f64 {
        self.zone_preset().rules.overhang.spacing_mm
    }

    /// The raft drawn: lines under one raft for all (#556).
    pub fn raft_drawn(&self) -> RaftMode {
        if self.one_raft {
            RaftMode::Lines
        } else {
            self.raft
        }
    }

    fn thickness(&self) -> f64 {
        if self.raft_thickness_mm.is_finite() {
            self.raft_thickness_mm
                .clamp(RAFT_THICKNESS_MM.0, RAFT_THICKNESS_MM.1)
        } else {
            0.5
        }
    }

    /// The raft a set stands on.
    pub fn raft_model(&self) -> Raft {
        Raft {
            kind: match self.raft_drawn() {
                RaftMode::Solid => RaftKind::Solid,
                RaftMode::Lines => RaftKind::Lines,
                RaftMode::Off => RaftKind::Off,
            },
            thickness_mm: self.thickness(),
            margin_mm: RAFT_MARGIN_MM,
            line_width_mm: RAFT_LINE_MM,
        }
    }

    /// The raft's top over the plate; `None` without a raft.
    pub fn raft_top_mm(&self) -> Option<f64> {
        match self.raft_drawn() {
            RaftMode::Off => None,
            _ => {
                let t = self.thickness();
                (t > 0.0).then_some(t)
            }
        }
    }

    /// How many layers of `layer_height_mm` the raft takes.
    pub fn raft_layers(&self, layer_height_mm: f64) -> usize {
        match self.raft_top_mm() {
            Some(top) if layer_height_mm > 0.0 => {
                (top / layer_height_mm - 1e-6).ceil().max(0.0) as usize
            }
            _ => 0,
        }
    }

    /// The rules a generation follows, for layers `layer_mm` thick on a
    /// screen of pixels `pixel_mm` wide.
    pub(crate) fn rules(&self, layer_mm: f64, pixel_mm: f64) -> Rules {
        let preset = self.zone_preset();
        let r = &preset.rules;
        let mut profiles: Vec<Profile> = r.sizes.iter().map(profile_of).collect();
        if profiles.is_empty() {
            profiles.push(profile_of(&SupportSize::default()));
        }
        let zone = |enabled: bool, size: &str, spacing_mm: f64, min_area_mm2: f64| {
            let profile = r.size_index(size)?;
            enabled.then_some(ZoneRule {
                profile,
                spacing_mm,
                min_area_mm2,
            })
        };
        let overhang = zone(
            r.overhang.enabled,
            &r.overhang.size,
            r.overhang.spacing_mm,
            r.overhang.min_area_mm2,
        );
        let stabilization = zone(
            r.stabilization.enabled,
            &r.stabilization.size,
            r.stabilization.spacing_mm,
            r.stabilization.min_area_mm2,
        );
        let island_bands = r
            .first_layer
            .iter()
            .filter(|b| b.enabled)
            .filter_map(|b| {
                Some(IslandBand {
                    min_area_mm2: b.min_area_mm2,
                    profile: r.size_index(&b.size)?,
                    spacing_mm: b.spacing_mm,
                })
            })
            .collect();
        let reinforcement = r
            .reinforcement
            .iter()
            .filter(|b| b.enabled)
            .filter_map(|b| {
                Some(Reinforcement {
                    min_volume_mm3: b.min_volume_mm3,
                    height_mm: b.height_mm,
                    profile: r.size_index(&b.size)?,
                    spacing_mm: b.spacing_mm,
                })
            })
            .collect();
        let cell = preset.grid_mm.unwrap_or(CELL_WITHOUT_GRID_MM);
        Rules {
            profiles,
            overhang_deg: r.overhang.angle_deg,
            overhang,
            stabilization,
            island_bands,
            reinforcement,
            ignore_small_islands: r.ignore_small_islands.enabled.then_some((
                r.ignore_small_islands.volume_mm3,
                r.ignore_small_islands.height_mm,
            )),
            grid_mm: preset.grid_mm,
            search_ground_mm: r.search_ground_mm,
            plate_only: r.plate_only,
            raft: self.raft_model(),
            bracing: self.bracing.then_some(Bracing {
                diameter_mm: preset.bracing.diameter_mm,
                start_mm: preset.bracing.start_mm,
                neighbours: BRACED_NEIGHBOURS,
                reach_mm: BRACE_REACH_CELLS * cell,
                lean_deg: r.overhang.angle_deg,
                layer_mm,
            }),
            layer_mm,
            pixel_mm,
        }
    }
}
