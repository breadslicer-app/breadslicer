// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit): `src/supports/PlacementLogic/`.
// See this crate's NOTICE.

//! Where supports go: leans, collisions, tip cones, the pillars' grid and
//! the distance field the checks run on.

pub mod collision_utils;
pub mod grid;
pub mod pathfinding;
pub mod placement_utils;
pub mod shaft_angle_constraint;
pub mod smart_placement_search_utils;
pub mod standard_placement;
