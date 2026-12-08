/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Breadslicer's support engine.
//!
//! A support is a path: from the contact where its tip meets the model,
//! down to what holds it, the plate (or the raft on it), the model below,
//! or another support it hangs from. What it is called (a pillar that
//! others hang from, a trunk standing alone, a branch, a stick from model
//! to model) is not a kind it has: it is read from where its path ends and
//! who hangs from it ([`Role`]). Braces join 2 paths.
//!
//! - [`model`]: the supports of one model, its braces and its raft.
//! - [`mesh`]: what they look like: every piece a closed solid, so the
//!   slicer takes the set as it is.
//! - [`raft`]: the raft under the supports that stand on the plate.
//! - [`surface`]: what of a model's surface wants supports, by zone.
//! - [`document`]: the set as saved in a project.
//!
//! Every coordinate is in millimetres, in the model's own frame; the plate
//! is `z = 0`.

pub mod document;
pub mod forces;
pub mod generate;
pub mod mesh;
pub mod model;
pub mod options;
pub mod place;
pub mod presets;
pub mod raft;
pub mod route;
pub mod rules;
mod run;
mod session;
pub mod shapes;
pub mod surface;
mod vec3;

pub use model::{
    Brace, Contact, End, Origin, Profile, ProfileTip, Raft, RaftKind, Role, SetError, Support,
    SupportSet,
};

// The session the app edits a set through, and the run that makes one.
pub use options::{
    DEFAULT_SUPPORT_LIFT_MM, RaftMode, SupportOptions, profile_of, recommended_lift_mm, size_of,
};
pub use presets::{
    AreaBand, AutoBracingPattern, BaseTip, BracingPreset, GridDiagonal, IgnoreSmallIslands,
    OverhangRule, StabilizationRule, StackedBracing, SupportSize, VolumeBand, ZonePreset,
    ZoneRules,
};
pub use run::{
    IMPORTED_SUPPORTS_NAME, KeepOut, MeshRole, ModelSupportSet, PLATE_RAFT_NAME, PlateReport,
    SameDrawing, ScanCache, SupportOutcome, SupportPrescan, SupportRequest, TimingEntry, Timings,
    empty_session, is_any_support_mesh, is_any_support_mesh_name, is_imported_supports,
    is_imported_supports_name, is_overhang_normal_z, is_plate_raft, is_support_mesh,
    is_support_mesh_name, model_from_scene_mesh, model_from_world_mesh, model_index,
    overhang_and_stability_from_soup, overhang_normal_z_limit, painted_detail, plate_raft, role_of,
    scene_model_leaves, scene_models, start_prescan, start_settle, start_supports,
    tip_diameter_for,
};
pub use session::{
    AddNote, AddOptions, BraceEnd, COVERED_AGREEMENT, COVERED_SURFACE_MM, Drawings, EditError,
    EditPreview, Geometry, HandBraceRefusal, HandEditKind, HandShape, ImportedPlan, KeptEdits,
    LostEdit, LostWhy, MIN_TIP_PIXELS, ModelInput, PartSizes, REVIEW_NUDGE_MM, RaftRoot,
    RemadeSets, RestoreError, RestoredSet, SUPPORT_DOCUMENT_VERSION, SUPPORT_GENERATOR,
    SUPPORT_MESH_NAME, SupportContact, SupportJoint, SupportParts, SupportPiece, SupportPieceKind,
    SupportSession, is_support_generator, narrowest_tip_mm,
};

/// The zone presets that ship, and their sizes and braces.
pub mod zone_presets {
    pub use crate::presets::*;
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_generate;
#[cfg(test)]
mod tests_session;
#[cfg(test)]
mod tests_surface;
