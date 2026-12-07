// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit):
// `src/supports/rendering/calculateTipOffset.ts`. See this crate's NOTICE.

//! How far the slice sinks contact tips into the model, so the
//! anti-aliasing blur does not leave them short of it: the Z blur of the
//! balanced anti-aliasing, `(2 r + 1)` layers.
