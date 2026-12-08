/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The live overhang map (#91): the fragment shader paints each model's faces
//! by the support engine's own overhang test, so a pose shows where supports
//! will go while it is being set. It reads the world face normal of the frame
//! being drawn: turning a model only changes the model matrix every frame
//! writes anyway, with no vertex walked and no buffer uploaded.
//!
//! Faces the engine calls overhangs are red; faces a few degrees from it are
//! rose. A face resting on the plate is left plain.

use sc_geom::supports::down_facing_normal_z;

/// How close to the plate, mm, a face counts as resting on it: what "on the
/// plate" means for lifting a model before its supports (#389).
const PLATE_CONTACT_MM: f32 = 0.01;

/// The overhang map's setting: the support engine's overhang angle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverhangMap {
    overhang_angle_deg: f32,
}

impl OverhangMap {
    /// A map for `overhang_angle_deg`, degrees from horizontal (0° = flat
    /// ceiling): the number the support scans classify by.
    pub fn new(overhang_angle_deg: f32) -> Self {
        Self { overhang_angle_deg }
    }

    /// The angle the map paints by.
    pub fn overhang_angle_deg(self) -> f32 {
        self.overhang_angle_deg
    }

    /// The `overhang` lane of the frame uniforms, for a plate at world height
    /// `plate_z`.
    pub(super) fn uniform(self, plate_z: f32) -> [f32; 4] {
        [
            normal_z_limit(self.overhang_angle_deg),
            self.overhang_angle_deg.to_radians(),
            plate_z + PLATE_CONTACT_MM,
            0.0,
        ]
    }
}

/// The engine's limit on a face normal's `z` for a overhang angle from
/// horizontal: the engine reads its overhang angle from vertical.
fn normal_z_limit(self_support_from_horizontal_deg: f32) -> f32 {
    down_facing_normal_z(f64::from(90.0 - self_support_from_horizontal_deg)) as f32
}

#[cfg(test)]
mod overhang_map_tests {
    use super::*;

    #[test]
    fn the_uniform_carries_the_engines_limit_and_the_plate_contact() {
        let [limit, radians, contact, _] = OverhangMap::new(52.0).uniform(0.0);
        assert_eq!(limit, normal_z_limit(52.0));
        assert_eq!(radians, 52f32.to_radians());
        assert_eq!(contact, PLATE_CONTACT_MM);
    }
}
