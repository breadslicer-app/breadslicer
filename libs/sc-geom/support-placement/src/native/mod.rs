// Derived in part from DragonFruit (Open Resin Alliance and contributors,
// AGPL-3.0-or-later, https://github.com/Open-Resin-Alliance/DragonFruit). See this
// crate's NOTICE.

//! The scans of a posed model the support stages read: its islands, lowest
//! points and overhangs, on the model welded into an indexed mesh.

pub mod islands;
pub mod mesh_minima;
pub mod overhang;
pub mod welded;
