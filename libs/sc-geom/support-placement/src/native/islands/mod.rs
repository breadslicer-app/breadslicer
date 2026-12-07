// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit): `rust/dragonfruit-islands/`.
// See this crate's NOTICE.

//! The islands crate's island bodies, under the names the support stages use.

pub mod body {
    pub use bread_islands::{Body as IslandBody, BodyAsk as IslandBodyScan, Patch, Slice};
}
