/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! Progress and cancellation: the stages a hollow goes through, reported to
//! the caller as each starts.

pub use bread_engine_base::{CancelToken, Cancelled};

/// What a stage reports to and is stopped by.
pub type Control<'a> = bread_engine_base::Control<'a, Stage>;

/// The stages of a hollow, in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stage {
    Crossings,
    Inside,
    Depth,
    Wall,
    Keep,
    Contour,
    Infill,
    Join,
    Drains,
    Check,
}

impl Stage {
    /// Every stage, in order.
    pub const ALL: [Stage; 10] = [
        Stage::Crossings,
        Stage::Inside,
        Stage::Depth,
        Stage::Wall,
        Stage::Keep,
        Stage::Contour,
        Stage::Infill,
        Stage::Join,
        Stage::Drains,
        Stage::Check,
    ];

    /// What the stage does, as the app shows it (and translates it, by this
    /// very text).
    pub fn label(self) -> &'static str {
        match self {
            Stage::Crossings => "Finding the surface",
            Stage::Inside => "Telling inside from outside",
            Stage::Depth => "Measuring depth",
            Stage::Wall => "Measuring the wall",
            Stage::Keep => "Choosing what stays solid",
            Stage::Contour => "Shaping the cavity",
            Stage::Infill => "Building infill",
            Stage::Join => "Joining the hollow",
            Stage::Drains => "Cutting drains",
            Stage::Check => "Checking the result",
        }
    }
}
