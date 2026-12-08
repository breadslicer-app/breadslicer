/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! What a hollow is asked to be: the wall, what fills the cavity, what stays
//! solid, the narrowest channel kept.

use crate::mesh::Vec3;
use crate::solid::{LassoRegion, PreparedLasso};

/// The wall a hollow gets when nothing else is asked, in mm.
///
/// A miniature 25–75 mm tall is peeled off the film on every layer and
/// scrubbed in alcohol: a wall under about 1.5 mm cracks along a layer
/// line when it is pulled, and shows the cavity through as a soft, darker
/// patch once cured. The app recommends 1.5 mm plus 1 % of the longest side
/// (`recommended_wall_mm`): 2.0 mm for a 50 mm figure, the default here.
/// On a 50 mm sphere a 2 mm wall keeps 78 % of its resin out of the print;
/// on the 91 mm Wolverine, limbs and all, it saves 322 of 500 ml (64 %).
pub const DEFAULT_WALL_MM: f32 = 2.0;

/// The settings that make a cavity.
#[derive(Clone, PartialEq, Debug)]
pub struct CavityPlan {
    pub fill: Fill,
    /// How far the cavity keeps from the model's surface, in mm.
    pub wall_mm: f32,
    /// Material the cavity must not take.
    pub keep_solid: Vec<KeepSolid>,
    /// The narrowest channel of the cavity kept (#454): a ball this wide
    /// sweeps the cavity, and what it cannot reach stays solid. 0 keeps every
    /// channel.
    pub min_channel_mm: f32,
}

impl Default for CavityPlan {
    fn default() -> Self {
        Self {
            fill: Fill::Empty,
            wall_mm: DEFAULT_WALL_MM,
            keep_solid: Vec::new(),
            min_channel_mm: 0.0,
        }
    }
}

/// What the cavity holds.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fill {
    /// Nothing: one empty cavity.
    Empty,
    /// Straight struts holding the shell, `spacing_mm` apart, of radius
    /// `radius_mm`.
    Struts {
        style: StrutStyle,
        spacing_mm: f32,
        radius_mm: f32,
    },
}

/// How the struts are laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StrutStyle {
    /// A network bracing in every direction, no strut near level.
    Lattice,
    /// Upright columns on a square plan grid, floor to ceiling.
    Columns,
}

/// Material the cavity must not take.
#[derive(Clone, PartialEq, Debug)]
pub enum KeepSolid {
    Ball {
        center: [f32; 3],
        radius_mm: f32,
    },
    Box {
        min: [f32; 3],
        max: [f32; 3],
    },
    /// A region drawn on screen (#179), or a box drawn through a depth range
    /// (#700).
    Drawn(LassoRegion),
}

/// A [`KeepSolid`] ready to be asked about many points.
#[derive(Debug)]
pub(crate) enum KeepArea {
    Ball { center: Vec3, radius: f32 },
    Box { min: Vec3, max: Vec3 },
    Drawn(Box<PreparedLasso>),
}

impl KeepArea {
    /// The area ready, or `None` when it holds nothing (a radius not above
    /// zero, a box turned inside out, a degenerate drawing, numbers that are
    /// not numbers).
    pub(crate) fn of(area: &KeepSolid) -> Option<Self> {
        let v = |a: [f32; 3]| Vec3::new(a[0], a[1], a[2]);
        match area {
            KeepSolid::Ball { center, radius_mm } => {
                let center = v(*center);
                (center.is_finite() && radius_mm.is_finite() && *radius_mm > 0.0).then_some(
                    KeepArea::Ball {
                        center,
                        radius: *radius_mm,
                    },
                )
            }
            KeepSolid::Box { min, max } => {
                let (min, max) = (v(*min), v(*max));
                (min.is_finite()
                    && max.is_finite()
                    && min.x < max.x
                    && min.y < max.y
                    && min.z < max.z)
                    .then_some(KeepArea::Box { min, max })
            }
            KeepSolid::Drawn(region) => region.prepared().map(|p| KeepArea::Drawn(Box::new(p))),
        }
    }

    /// The distance from `p` to the area's surface, positive inside.
    pub(crate) fn depth_mm(&self, p: Vec3) -> f32 {
        match self {
            KeepArea::Ball { center, radius } => radius - p.sub(*center).length(),
            KeepArea::Box { min, max } => {
                let below = min.sub(p);
                let above = p.sub(*max);
                let out = below.max(above);
                if out.x <= 0.0 && out.y <= 0.0 && out.z <= 0.0 {
                    -out.x.max(out.y).max(out.z)
                } else {
                    -out.max(Vec3::ZERO).length()
                }
            }
            KeepArea::Drawn(region) => region.signed_distance_mm(p),
        }
    }
}
