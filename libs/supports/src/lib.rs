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
pub mod shapes;
pub mod surface;
mod vec3;

pub use model::{
    Brace, Contact, End, Origin, Profile, ProfileTip, Raft, RaftKind, Role, SetError, Support,
    SupportSet,
};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_generate;
#[cfg(test)]
mod tests_surface;
