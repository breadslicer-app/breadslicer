/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What a person sets for a run (the Supports tab, a saved preset): the
//! zone preset, braces on or off, and the raft. Saved as it always was, so
//! the presets a person kept open as they were.
//!
//! [`SupportOptions::rules`] turns them into the [`Rules`] a run follows.

use serde::{Deserialize, Serialize};

use crate::forces::Bracing;
use crate::model::{Profile, ProfileTip, Raft, RaftKind};
use crate::presets::{SupportSize, ZonePreset, ZoneRules, minis_30, zone_self_support_angle_deg};
use crate::rules::{IslandBand, Reinforcement, Rules, ZoneRule};

/// How high a model is lifted off the plate to leave room for its supports
/// under it, mm (#131).
pub const DEFAULT_SUPPORT_LIFT_MM: f64 = 5.0;

/// The lift to recommend for a model standing in the raft: the default,
/// or the lift a person set when it is higher.
pub fn recommended_lift_mm(configured_mm: Option<f64>) -> f64 {
    configured_mm
        .filter(|mm| mm.is_finite())
        .map_or(DEFAULT_SUPPORT_LIFT_MM, |mm| {
            mm.max(DEFAULT_SUPPORT_LIFT_MM)
        })
}

/// The raft under the supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RaftMode {
    #[default]
    Solid,
    Lines,
    Off,
}

/// How far a solid raft reaches past the bases it joins (mm).
pub const RAFT_MARGIN_MM: f64 = 1.0;
/// How wide a raft of lines' beams are (mm).
pub const RAFT_LINE_MM: f64 = 1.0;
/// How many neighbours each support standing on the plate is braced to.
pub const BRACED_NEIGHBOURS: usize = 2;

/// What a person sets for a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SupportOptions {
    /// Braces between the supports.
    pub bracing: bool,
    /// Kept for presets that carry it; every shaft is drawn round.
    pub smooth_shafts: bool,
    pub raft: RaftMode,
    /// The raft's thickness, mm.
    pub raft_thickness_mm: f64,
    /// Kept for presets that carry it.
    pub raft_wall: bool,
    /// Kept for presets that carry it (#138).
    #[serde(skip_serializing_if = "is_zero")]
    pub raft_holes_mm: f64,
    /// Kept for presets that carry it (#138).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub raft_pads: bool,
    /// Kept for presets that carry it (#99).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub raft_tabs: bool,
    /// One raft of lines under every set on the plate, drawn once (#556);
    /// a set's own drawing leaves it out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub one_raft: bool,
    /// The zone preset (#360): the size and spacing of every support by the
    /// zone it lands in, and the braces. Options saved without one take
    /// Miniatures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zones: Option<ZonePreset>,
}

impl Default for SupportOptions {
    fn default() -> Self {
        SupportOptions {
            bracing: true,
            smooth_shafts: true,
            raft: RaftMode::Lines,
            raft_thickness_mm: 0.5,
            raft_wall: true,
            raft_holes_mm: 0.0,
            raft_pads: false,
            raft_tabs: false,
            one_raft: false,
            zones: Some(minis_30()),
        }
    }
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

fn clamp(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

/// A preset's size as the engine draws it.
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

/// A profile as a preset's size, named `id`.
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
        base_tip: profile.foot_tip.map(|t| crate::presets::BaseTip {
            length_mm: t.length_mm,
            diameter_mm: t.diameter_mm,
        }),
    }
}

impl SupportOptions {
    /// The options with every value inside its bounds and a zone preset.
    pub fn clamped(&self) -> Self {
        let d = SupportOptions::default();
        SupportOptions {
            raft_thickness_mm: clamp(self.raft_thickness_mm, 0.1, 3.0, d.raft_thickness_mm),
            raft_holes_mm: if self.raft_holes_mm > 0.0 {
                clamp(self.raft_holes_mm, 0.5, 10.0, 0.0)
            } else {
                0.0
            },
            zones: Some(self.zone_preset()),
            ..self.clone()
        }
    }

    /// The zone preset inside its bounds: Miniatures for options saved
    /// without one.
    pub fn zone_preset(&self) -> ZonePreset {
        let z = self.zones.clone().unwrap_or_else(minis_30);
        ZonePreset {
            rules: z.rules.clamped(),
            auto_lift_mm: clamp(z.auto_lift_mm, 0.0, 50.0, DEFAULT_SUPPORT_LIFT_MM),
            bracing: z.bracing,
            grid_mm: z.grid_mm.map(|mm| clamp(mm, 1.0, 50.0, 7.0)),
        }
    }

    /// How high a model stands above the plate for these supports.
    pub fn lift_mm(&self) -> f64 {
        self.zones
            .as_ref()
            .map_or(minis_30().auto_lift_mm, |z| z.auto_lift_mm)
    }

    /// The angle overhangs are read by, from horizontal (0° a flat
    /// ceiling): faces flatter than it want supports.
    pub fn self_support_angle_deg(&self) -> f64 {
        zone_self_support_angle_deg(&self.zone_preset().rules)
    }

    /// How far round itself a tip holds an overhang (mm): the spacing of
    /// overhang tips (#484).
    pub fn tip_reach_mm(&self) -> f64 {
        self.zone_preset().rules.overhang.spacing_mm
    }

    /// The raft these options draw: one raft for all is one of lines (#556).
    pub fn raft_drawn(&self) -> RaftMode {
        if self.one_raft {
            RaftMode::Lines
        } else {
            self.raft
        }
    }

    /// The raft a set made with these options stands on.
    pub fn raft_model(&self) -> Raft {
        let o = self.clamped();
        Raft {
            kind: match o.raft_drawn() {
                RaftMode::Solid => RaftKind::Solid,
                RaftMode::Lines => RaftKind::Lines,
                RaftMode::Off => RaftKind::Off,
            },
            thickness_mm: o.raft_thickness_mm,
            margin_mm: RAFT_MARGIN_MM,
            line_width_mm: RAFT_LINE_MM,
        }
    }

    /// How high the raft's top stands above the plate (mm); `None` with the
    /// raft off.
    pub fn raft_top_mm(&self) -> Option<f64> {
        let raft = self.raft_model();
        (raft.kind != RaftKind::Off && raft.top_mm() > 0.0).then(|| raft.top_mm())
    }

    /// The layers of `layer_height_mm` the raft takes from the plate up; 0
    /// with the raft off.
    pub fn raft_layers(&self, layer_height_mm: f64) -> usize {
        match self.raft_top_mm() {
            Some(top) if layer_height_mm.is_finite() && layer_height_mm > 0.0 => {
                (top / layer_height_mm - 1e-6).ceil().max(0.0) as usize
            }
            _ => 0,
        }
    }

    /// The rules a run with these options follows, at `layer_mm` and
    /// `pixel_mm`.
    pub fn rules(&self, layer_mm: f64, pixel_mm: f64) -> Rules {
        let preset = self.zone_preset();
        rules_of(&preset.rules, &preset, self, layer_mm, pixel_mm)
    }
}

/// The rules of a zone preset.
fn rules_of(
    zones: &ZoneRules,
    preset: &ZonePreset,
    options: &SupportOptions,
    layer_mm: f64,
    pixel_mm: f64,
) -> Rules {
    let profiles: Vec<Profile> = zones.sizes.iter().map(profile_of).collect();
    let index = |id: &str| zones.size_index(id);
    let overhang = zones
        .overhang
        .enabled
        .then(|| {
            index(&zones.overhang.size).map(|profile| ZoneRule {
                profile,
                spacing_mm: zones.overhang.spacing_mm,
                min_area_mm2: zones.overhang.min_area_mm2,
            })
        })
        .flatten();
    let stabilization = zones
        .stabilization
        .enabled
        .then(|| {
            index(&zones.stabilization.size).map(|profile| ZoneRule {
                profile,
                spacing_mm: zones.stabilization.spacing_mm,
                min_area_mm2: zones.stabilization.min_area_mm2,
            })
        })
        .flatten();
    let island_bands = zones
        .first_layer
        .iter()
        .filter(|b| b.enabled)
        .filter_map(|b| {
            index(&b.size).map(|profile| IslandBand {
                min_area_mm2: b.min_area_mm2,
                profile,
                spacing_mm: b.spacing_mm,
            })
        })
        .collect();
    let reinforcement = zones
        .reinforcement
        .iter()
        .filter(|b| b.enabled)
        .filter_map(|b| {
            index(&b.size).map(|profile| Reinforcement {
                min_volume_mm3: b.min_volume_mm3,
                height_mm: b.height_mm,
                profile,
                spacing_mm: b.spacing_mm,
            })
        })
        .collect();
    let small = &zones.ignore_small_islands;
    let grid = preset.grid_mm;
    Rules {
        profiles: if profiles.is_empty() {
            vec![profile_of(&SupportSize::default())]
        } else {
            profiles
        },
        overhang_deg: zones.overhang.angle_deg,
        overhang,
        stabilization,
        island_bands,
        reinforcement,
        ignore_small_islands: small.enabled.then_some((small.volume_mm3, small.height_mm)),
        grid_mm: grid,
        search_ground_mm: zones.search_ground_mm,
        plate_only: zones.plate_only,
        raft: options.raft_model(),
        bracing: options.bracing.then(|| Bracing {
            diameter_mm: preset.bracing.diameter_mm,
            start_mm: preset.bracing.start_mm,
            neighbours: BRACED_NEIGHBOURS,
            // Two grid cells: a pillar's neighbours on the grid.
            reach_mm: 2.0 * grid.unwrap_or(7.0),
        }),
        layer_mm,
        pixel_mm,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miniatures_reads_as_its_rules() {
        let rules = SupportOptions::default().rules(0.05, 0.035);
        assert_eq!(rules.profiles.len(), 7);
        assert_eq!(rules.overhang_deg, 38.0);
        let overhang = rules.overhang.unwrap();
        assert_eq!(rules.profiles[overhang.profile].tip.diameter_mm, 0.24);
        assert_eq!(overhang.spacing_mm, 1.8);
        assert_eq!(rules.island_bands.len(), 3);
        assert_eq!(rules.grid_mm, Some(7.0));
        assert_eq!(rules.raft.kind, RaftKind::Lines);
        assert_eq!(rules.bracing.unwrap().diameter_mm, 0.7);
    }

    #[test]
    fn options_saved_before_keep_reading() {
        let saved = r#"{"bracing":false,"smoothShafts":true,"raft":"solid","raftThicknessMm":0.8,"raftWall":true}"#;
        let o: SupportOptions = serde_json::from_str(saved).unwrap();
        assert!(!o.bracing);
        assert_eq!(o.raft, RaftMode::Solid);
        assert_eq!(o.zone_preset(), minis_30());
        assert_eq!(o.raft_top_mm(), Some(0.8));
    }

    #[test]
    fn a_size_goes_and_comes_back_as_it_was() {
        for size in crate::presets::support_sizes() {
            assert_eq!(size_of(&profile_of(&size), &size.id), size.clamped());
        }
    }
}
