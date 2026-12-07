//! Cancellation and progress for the long stages of a hollow: every stage
//! reports itself, and every long loop asks whether to stop.

pub use bread_engine_base::{CancelToken, Cancelled};

/// The stages of a hollow, in the order they run: building a session takes
/// the first three, a preview or a result the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// Where the grid's lines cross the surface, and the surface's tree.
    Crossings,
    /// Which cubes of the grid lie inside.
    Inside,
    /// How deep each inside cube lies, roughly.
    Depth,
    /// Exact distances to the surface near the wall (kept for the session
    /// and the wall band, then reused).
    Wall,
    /// Which cubes stay solid: the wall, the solid areas.
    Keep,
    /// The cavity's surface.
    Contour,
    /// Lattice or pillar beams across the cavity.
    Infill,
    /// Putting the source, the cavity and the infill together and checking
    /// them.
    Join,
    /// Cutting the drains.
    Drains,
    /// The last check that the result is closed.
    Check,
}

impl Stage {
    /// What the stage does, in English, for progress reports.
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

/// What a hollow stage reports to.
pub type Control<'a> = bread_engine_base::Control<'a, Stage>;
