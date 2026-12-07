// Derived in part from DragonFruit (Open Resin Alliance and contributors, MIT,
// https://github.com/Open-Resin-Alliance/DragonFruit). See this crate's NOTICE.

//! Hollowing for Breadslicer: a model's cavity, its infill and its drains.
//!
//! - [`volume`]: the model as voxels (inside by winding number along the
//!   grid's lines) and how far each is from the surface;
//! - the cavity: exact wall distances near the wall, the cubes carved, and
//!   the wall as a closed contour, the same surface for the preview and the
//!   result (#29);
//! - [`infill`]: lattice or pillar beams across the cavity;
//! - [`hole`]: a convex solid cut out of a closed mesh, exactly, for drains
//!   and their plugs; [`shells`]: the separate pieces of an infill;
//!   [`drill`]: drains into a model that is already hollow;
//! - [`engine`]: the interface: grid request with the effective voxel
//!   reported, preview and apply, solid areas, drains, volumes;
//! - [`mesh`], [`surface`], [`topology`]: the mesh, the ray, nearest-surface
//!   and inside questions (on the shared `bread-geometry` tree), and the edge
//!   checks the hollow uses.
//!
//! See `NOTICE` for licensing.

mod air;
mod cavity;
mod contour;
pub mod control;
pub mod drill;
pub mod engine;
pub mod grid;
pub mod hole;
pub mod infill;
pub mod mesh;
pub mod overlap;
pub mod shapes;
pub mod shells;
pub mod solid;
pub mod surface;
pub mod topology;
pub mod volume;
mod wall;

pub use control::{CancelToken, Cancelled, Control, Stage};
pub use drill::{DrillTarget, Drilled, sealed_cavities};
pub use engine::{
    DrainDepth, DrainHole, DrainPlug, DrainReport, GridInfo, GridRequest, HollowApplied,
    HollowError, HollowFill, HollowPreview, HollowSettings, HollowStats, ResolutionBound, Session,
    SolidArea,
};
pub use infill::InfillMode;
pub use mesh::{Aabb, IndexedMesh, Vec3};
pub use solid::LassoRegion;
pub use volume::Volume;
