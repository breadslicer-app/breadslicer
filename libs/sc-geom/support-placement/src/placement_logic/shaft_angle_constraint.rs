// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit):
// `src/supports/PlacementLogic/ShaftAngleConstraint.ts`. See this crate's NOTICE.

//! The steepest lean a shaft may take when the caller sets none.

/// Degrees from vertical: a shaft stays at least 10° off horizontal.
pub const DEFAULT_MAX_SHAFT_ANGLE_DEG: f64 = 80.0;
