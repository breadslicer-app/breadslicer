/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! Hollowing for Breadslicer.
//!
//! A resin model is printed hollow to save resin and to pull less on the
//! film. [`HollowModel::prepare`] voxelizes a closed mesh once; then
//! [`HollowModel::show`] gives the cavity a plan makes (a wall exactly as
//! thick as asked, the areas kept solid, the narrowest channel kept, one
//! pocket per solid part), with struts across it if asked, and
//! [`HollowModel::carve`] the printable hollow with drains cut and plugs
//! made, built on that very cavity: what is shown is what prints (#29).
//! [`DrillTarget`] drills drains into a hollow that came from a file, as it
//! is.

pub mod control;
pub mod drill;
pub mod hole;
pub mod mesh;
pub mod overlap;
pub mod shapes;
pub mod shells;
pub mod solid;
pub mod surface;
pub mod topology;
pub mod volume;

mod air;
mod cavity;
mod contour;
mod drains;
mod engine;
mod grid;
mod plan;
mod struts;
mod wall;

pub use control::{CancelToken, Cancelled, Control, Stage};
pub use drains::{
    DEFAULT_OUTSIDE_MM, DEFAULT_PLUG_CLEARANCE_MM, DrainCheck, DrainDepth, DrainSpec, PAST_WALL_MM,
    Plug, STRUT_CLEARANCE_MM, drain_sides,
};
pub use drill::{DrillTarget, Drilled, sealed_cavities};
pub use engine::{Carved, CavityView, HollowCounts, HollowFailure, HollowModel};
pub use grid::{
    CELL_COST_BYTES, DEFAULT_CELL_MM, DEFAULT_GRID_BUDGET_BYTES, GridAsk, GridLimit, GridReport,
    LEAST_CELLS_PER_SIDE, MOST_CELLS_PER_SIDE, VoxelGrid,
};
pub use mesh::{Aabb, IndexedMesh, Vec3};
pub use plan::{CavityPlan, DEFAULT_WALL_MM, Fill, KeepSolid, StrutStyle};
pub use solid::{LassoRegion, PreparedLasso};
pub use struts::LATTICE_CLIMB_DEG;
pub use volume::Volume;
