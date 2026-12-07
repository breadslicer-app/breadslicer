// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit): `src/volumeAnalysis/Islands/`.
// See this crate's NOTICE.

//! A model's islands: where a print starts in the air (by layer, at a low
//! point of the surface, or under an overhang), each with its contact.

pub mod intersection;
pub mod types;
pub mod use_islands;
pub mod voxel_footprint;
