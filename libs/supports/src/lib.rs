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
pub mod place;
pub mod preset_data;
pub mod print_scan;
pub mod raft;
pub mod route;
pub mod rules;
mod scene_run;
mod session;
pub mod settings;
pub mod shapes;
pub mod surface;
mod vec3;

pub use model::{
    Brace, Contact, End, Origin, Profile, ProfileTip, Raft, RaftKind, Role, SetError, Support,
    SupportSet,
};

// The settings a run is made with, and the presets.
pub use preset_data::{
    AreaBand, BaseTip, BracePattern, BracingPreset, GridDiagonal, IgnoreSmallIslands, OverhangRule,
    StabilizationRule, StackedBracing, SupportSize, VolumeBand, ZonePreset, ZoneRules,
};
pub use settings::{
    DEFAULT_SUPPORT_LIFT_MM, RaftMode, SupportSettings, profile_of, recommended_lift_mm, size_of,
};

// The run on a scene, and the session the app edits a set through.
pub use print_scan::{PrintScan, SCAN_PASSES, ScanReport};
pub use scene_run::{
    IMPORTED_SUPPORTS_NAME, KeepOut, MeshRole, ModelSet, PLATE_RAFT_NAME, SetDrawing,
    SupportOutcome, SupportRequest, TimingEntry, Timings, WarmCache, WarmUp, empty_session,
    is_any_support_mesh, is_any_support_mesh_name, is_imported_supports, is_imported_supports_name,
    is_plate_raft, is_support_mesh, is_support_mesh_name, model_from_scene_mesh,
    model_from_world_mesh, plate_raft, scene_model_leaves, start_settle, start_supports,
    start_warm_up,
};
pub use session::{
    AddNote, AddOptions, BraceEnd, COVERED_AGREEMENT, COVERED_SURFACE_MM, Drawings,
    DroppedEditCaches, EditError, EditPreview, Geometry, HandBraceRefusal, HandEditKind, HandShape,
    ImportedPlan, KeptEdits, LostEdit, LostWhy, MIN_TIP_PIXELS, ModelInput, PartSizes, PieceKind,
    REVIEW_NUDGE_MM, RaftRoot, RemadeSets, RestoreError, RestoredSet, SUPPORT_DOCUMENT_VERSION,
    SUPPORT_GENERATOR, SUPPORT_MESH_NAME, SupportContact, SupportJoint, SupportParts, SupportPiece,
    SupportSession, is_support_generator, narrowest_tip_mm,
};
pub use surface::{down_facing_normal_z, down_facing_regions};

/// The zone presets that ship, and their sizes and braces.
pub mod zone_presets {
    pub use crate::preset_data::*;
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_generate;
#[cfg(test)]
mod tests_print_scan;
#[cfg(test)]
mod tests_session;
#[cfg(test)]
mod tests_settings;
#[cfg(test)]
mod tests_surface;
