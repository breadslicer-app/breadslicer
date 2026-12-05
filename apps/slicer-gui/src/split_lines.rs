/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The zones a line drawn across the plate cuts it into, seen from above
//! (#817).
//!
//! The stroke is a polyline in world X/Y. It is carried on straight past
//! its ends, along the way each end runs, to the edge of the area the zones
//! cover, so a stroke that stops short of the plate's edge still cuts all
//! the way. The area is drawn on a grid of square cells: the cells the
//! carried-on stroke passes are the line, and the rest fall into zones,
//! cells that touch along a side being in the same zone. The line is
//! marked densely enough that no zone leaks through it at a corner.

use sc_mesh_core::IndexedMesh;
use sc_mesh_core::primitives::FaceIndex;
use sc_mesh_core::shells::Bodies;
use sc_mesh_core::transform::Transform3D;

/// The finest cell the zones are drawn with, mm.
const FINEST_CELL_MM: f32 = 0.1;
/// The most cells along a side of the grid: a wider area takes wider cells.
const MOST_CELLS_PER_SIDE: usize = 2048;
/// How far, mm, back from each end of a stroke its way on is read: shorter
/// than that, a hand's wobble at the end would turn it.
const END_HEADING_MM: f32 = 3.0;
/// Marks a cell the line passes.
const LINE: u32 = u32::MAX;
/// Marks a cell no zone has taken yet.
const OPEN: u32 = u32::MAX - 1;

/// The zones a stroke cuts an area into.
pub(crate) struct Zones {
    lo: [f32; 2],
    cell: f32,
    width: usize,
    height: usize,
    /// The zone of each cell, row after row; [`LINE`] on the line.
    cells: Vec<u32>,
    count: u32,
}

impl Zones {
    /// The zones `stroke` cuts the area from `lo` to `hi` into. `None` for
    /// a stroke too short to have a way, or an empty area.
    #[cfg(test)]
    pub(crate) fn of_stroke(stroke: &[[f32; 2]], lo: [f32; 2], hi: [f32; 2]) -> Option<Self> {
        Self::of_strokes(&[stroke.to_vec()], lo, hi)
    }

    /// The zones every stroke of `strokes` together cuts the area from `lo`
    /// to `hi` into: a grid of lines makes a zone per cell. Strokes too
    /// short to have a way are left out; `None` when none is left, or for
    /// an empty area.
    pub(crate) fn of_strokes(
        strokes: &[Vec<[f32; 2]>],
        lo: [f32; 2],
        hi: [f32; 2],
    ) -> Option<Self> {
        let span = [hi[0] - lo[0], hi[1] - lo[1]];
        if !(span[0] > 0.0 && span[1] > 0.0) {
            return None;
        }
        let reach = span[0].hypot(span[1]) * 2.0;
        let lines: Vec<Vec<[f32; 2]>> = strokes
            .iter()
            .filter_map(|stroke| carried_on(stroke, reach))
            .collect();
        if lines.is_empty() {
            return None;
        }
        let cell = (span[0].max(span[1]) / MOST_CELLS_PER_SIDE as f32).max(FINEST_CELL_MM);
        let width = (span[0] / cell).ceil() as usize + 1;
        let height = (span[1] / cell).ceil() as usize + 1;
        let mut zones = Self {
            lo,
            cell,
            width,
            height,
            cells: vec![OPEN; width * height],
            count: 0,
        };
        for ends in &lines {
            for pair in ends.windows(2) {
                zones.mark_line(pair[0], pair[1]);
            }
        }
        zones.fill();
        Some(zones)
    }

    /// How many zones there are.
    #[cfg(test)]
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// The zone the point `at` stands in: on the line, the nearest zone;
    /// past the area, the zone at its nearest edge.
    pub(crate) fn zone_at(&self, at: [f32; 2]) -> Option<u32> {
        let (x, y) = self.cell_of(at);
        let zone = self.cells[y * self.width + x];
        if zone != LINE {
            return Some(zone);
        }
        // On the line: the nearest cell off it, ring after ring.
        let rings = self.width.max(self.height);
        for r in 1..rings {
            let mut best: Option<(f32, u32)> = None;
            for dy in -(r as isize)..=(r as isize) {
                for dx in -(r as isize)..=(r as isize) {
                    if dx.unsigned_abs() != r && dy.unsigned_abs() != r {
                        continue;
                    }
                    let (cx, cy) = (x as isize + dx, y as isize + dy);
                    if cx < 0 || cy < 0 || cx as usize >= self.width || cy as usize >= self.height {
                        continue;
                    }
                    let zone = self.cells[cy as usize * self.width + cx as usize];
                    if zone == LINE {
                        continue;
                    }
                    let d = ((dx * dx + dy * dy) as f32).sqrt();
                    if best.is_none_or(|(b, _)| d < b) {
                        best = Some((d, zone));
                    }
                }
            }
            if let Some((_, zone)) = best {
                return Some(zone);
            }
        }
        None
    }

    /// Whether the point `at` stands on the line.
    fn on_line(&self, at: [f32; 2]) -> bool {
        let (x, y) = self.cell_of(at);
        self.cells[y * self.width + x] == LINE
    }

    /// The cell `at` stands in, held to the grid.
    fn cell_of(&self, at: [f32; 2]) -> (usize, usize) {
        let x = ((at[0] - self.lo[0]) / self.cell).floor();
        let y = ((at[1] - self.lo[1]) / self.cell).floor();
        (
            (x.max(0.0) as usize).min(self.width - 1),
            (y.max(0.0) as usize).min(self.height - 1),
        )
    }

    /// Marks the cells the segment from `a` to `b` passes, at most half a
    /// cell apart, so two marked cells after one another always share a
    /// side or a corner.
    fn mark_line(&mut self, a: [f32; 2], b: [f32; 2]) {
        let length = (b[0] - a[0]).hypot(b[1] - a[1]);
        let steps = ((length / (self.cell * 0.5)).ceil() as usize).max(1);
        let mut last = None;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let at = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            let inside = at[0] >= self.lo[0]
                && at[1] >= self.lo[1]
                && at[0] < self.lo[0] + self.cell * self.width as f32
                && at[1] < self.lo[1] + self.cell * self.height as f32;
            if !inside {
                last = None;
                continue;
            }
            let (x, y) = self.cell_of(at);
            // A step from a cell to a diagonal one also marks a cell beside
            // both, so nothing leaks past the line at the corner they share.
            if let Some((lx, ly)) = last
                && lx != x
                && ly != y
            {
                self.cells[ly * self.width + x] = LINE;
            }
            self.cells[y * self.width + x] = LINE;
            last = Some((x, y));
        }
    }

    /// Gives each run of open cells that touch along a side its zone.
    fn fill(&mut self) {
        let mut stack = Vec::new();
        for start in 0..self.cells.len() {
            if self.cells[start] != OPEN {
                continue;
            }
            let zone = self.count;
            self.count += 1;
            self.cells[start] = zone;
            stack.push(start);
            while let Some(at) = stack.pop() {
                let (x, y) = (at % self.width, at / self.width);
                let mut visit = |cell: usize, cells: &mut Vec<u32>| {
                    if cells[cell] == OPEN {
                        cells[cell] = zone;
                        stack.push(cell);
                    }
                };
                if x > 0 {
                    visit(at - 1, &mut self.cells);
                }
                if x + 1 < self.width {
                    visit(at + 1, &mut self.cells);
                }
                if y > 0 {
                    visit(at - self.width, &mut self.cells);
                }
                if y + 1 < self.height {
                    visit(at + self.width, &mut self.cells);
                }
            }
        }
    }
}

/// `stroke` carried on `reach` mm straight past each end, along the way the
/// end runs: the points to mark. `None` for a stroke with no length.
pub(crate) fn carried_on(stroke: &[[f32; 2]], reach: f32) -> Option<Vec<[f32; 2]>> {
    let length: f32 = stroke
        .windows(2)
        .map(|p| (p[1][0] - p[0][0]).hypot(p[1][1] - p[0][1]))
        .sum();
    if stroke.len() < 2 || length <= 0.0 {
        return None;
    }
    let heading = |points: &mut dyn Iterator<Item = [f32; 2]>| -> Option<[f32; 2]> {
        let end = points.next()?;
        let mut back = end;
        for p in points {
            back = p;
            if (end[0] - p[0]).hypot(end[1] - p[1]) >= END_HEADING_MM {
                break;
            }
        }
        let d = [end[0] - back[0], end[1] - back[1]];
        let n = d[0].hypot(d[1]);
        (n > 0.0).then(|| [end[0] + d[0] / n * reach, end[1] + d[1] / n * reach])
    };
    let after = heading(&mut stroke.iter().rev().copied())?;
    let before = heading(&mut stroke.iter().copied())?;
    let mut points = Vec::with_capacity(stroke.len() + 2);
    points.push(before);
    points.extend_from_slice(stroke);
    points.push(after);
    Some(points)
}

/// The pieces of the polyline `points` inside the box from `lo` to `hi`:
/// a drawn line carried on to the edge of the plate, and no further.
pub(crate) fn clipped_to(points: &[[f32; 2]], lo: [f32; 2], hi: [f32; 2]) -> Vec<Vec<[f32; 2]>> {
    let mut pieces: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut open = false;
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let d = [b[0] - a[0], b[1] - a[1]];
        // Liang-Barsky: the part of the segment inside the box.
        let (mut t0, mut t1) = (0.0f32, 1.0f32);
        let mut inside = true;
        for (p, q) in [
            (-d[0], a[0] - lo[0]),
            (d[0], hi[0] - a[0]),
            (-d[1], a[1] - lo[1]),
            (d[1], hi[1] - a[1]),
        ] {
            if p == 0.0 {
                if q < 0.0 {
                    inside = false;
                    break;
                }
                continue;
            }
            let r = q / p;
            if p < 0.0 {
                t0 = t0.max(r);
            } else {
                t1 = t1.min(r);
            }
            if t0 > t1 {
                inside = false;
                break;
            }
        }
        if !inside {
            open = false;
            continue;
        }
        let from = [a[0] + d[0] * t0, a[1] + d[1] * t0];
        let to = [a[0] + d[0] * t1, a[1] + d[1] * t1];
        if !open || t0 > 0.0 {
            pieces.push(vec![from]);
        }
        if let Some(piece) = pieces.last_mut() {
            piece.push(to);
        }
        open = t1 >= 1.0;
    }
    pieces
}

/// Which zone of `zones` each body of `mesh` (`bodies`), standing at
/// `world`, goes to: the one the middle of its footprint stands in. The
/// groups count from 0 in the order the zones first come up, how many
/// groups there are, and how many bodies the line crosses.
pub(crate) fn line_groups(
    mesh: &IndexedMesh,
    bodies: &Bodies,
    world: &Transform3D,
    zones: &Zones,
) -> (Vec<usize>, usize, usize) {
    let count = bodies.count();
    let xy: Vec<[f32; 2]> = mesh
        .vertices()
        .iter()
        .map(|&v| {
            let [x, y, _] = world.apply_to_vertex(v).coords();
            [x, y]
        })
        .collect();
    let mut lo = vec![[f32::INFINITY; 2]; count];
    let mut hi = vec![[f32::NEG_INFINITY; 2]; count];
    // The zones a body's corners stand in: two different ones, or one on
    // the line, and the line crosses it.
    let mut seen: Vec<Option<u32>> = vec![None; count];
    let mut crossed = vec![false; count];
    for (f, face) in mesh.faces().iter().enumerate() {
        let body = bodies.of(FaceIndex::from(f)) as usize;
        for v in face.vertices {
            let Some(&p) = xy.get(v.get() as usize) else {
                continue;
            };
            lo[body] = [lo[body][0].min(p[0]), lo[body][1].min(p[1])];
            hi[body] = [hi[body][0].max(p[0]), hi[body][1].max(p[1])];
            if crossed[body] {
                continue;
            }
            if zones.on_line(p) {
                crossed[body] = true;
                continue;
            }
            let zone = zones.zone_at(p);
            match seen[body] {
                None => seen[body] = zone,
                Some(was) if Some(was) != zone => crossed[body] = true,
                Some(_) => {}
            }
        }
    }
    let mut order: Vec<u32> = Vec::new();
    let groups = (0..count)
        .map(|body| {
            let middle = if lo[body][0].is_finite() {
                [
                    (lo[body][0] + hi[body][0]) / 2.0,
                    (lo[body][1] + hi[body][1]) / 2.0,
                ]
            } else {
                [0.0, 0.0]
            };
            let zone = zones.zone_at(middle).unwrap_or(0);
            match order.iter().position(|&z| z == zone) {
                Some(group) => group,
                None => {
                    order.push(zone);
                    order.len() - 1
                }
            }
        })
        .collect();
    let crossed = crossed.iter().filter(|&&c| c).count();
    (groups, order.len(), crossed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> ([f32; 2], [f32; 2]) {
        ([0.0, 0.0], [100.0, 60.0])
    }

    #[test]
    fn a_line_across_makes_two_zones_and_one_that_stops_short_reaches_the_edge() {
        let (lo, hi) = area();
        let across = Zones::of_stroke(&[[50.0, -10.0], [50.0, 70.0]], lo, hi).unwrap();
        assert_eq!(across.count(), 2);
        assert_ne!(across.zone_at([20.0, 30.0]), across.zone_at([80.0, 30.0]));
        // Stops 20 mm short of either edge: carried on, it still cuts.
        let short = Zones::of_stroke(&[[50.0, 20.0], [50.0, 40.0]], lo, hi).unwrap();
        assert_eq!(short.count(), 2);
        assert_ne!(short.zone_at([20.0, 5.0]), short.zone_at([80.0, 55.0]));
    }

    #[test]
    fn a_slanted_line_lets_no_zone_through_its_corners() {
        let (lo, hi) = area();
        for k in 0..40 {
            let t = k as f32 * 0.37;
            let stroke = [[10.0 + t, 0.0], [90.0 - t, 60.0]];
            let zones = Zones::of_stroke(&stroke, lo, hi).unwrap();
            assert_eq!(zones.count(), 2, "slant {k}");
        }
    }

    #[test]
    fn a_wobbly_stroke_keeps_its_way_at_the_ends() {
        let (lo, hi) = area();
        // Across in X at y 30, with a little hook at each end.
        let mut stroke: Vec<[f32; 2]> = (0..=40).map(|i| [10.0 + i as f32 * 2.0, 30.0]).collect();
        stroke.insert(0, [9.8, 30.3]);
        stroke.push([90.2, 29.8]);
        let zones = Zones::of_stroke(&stroke, lo, hi).unwrap();
        assert_eq!(zones.count(), 2);
        assert_ne!(zones.zone_at([2.0, 10.0]), zones.zone_at([2.0, 50.0]));
        assert_ne!(zones.zone_at([98.0, 10.0]), zones.zone_at([98.0, 50.0]));
    }

    #[test]
    fn a_point_on_the_line_goes_to_the_nearest_zone() {
        let (lo, hi) = area();
        let zones = Zones::of_stroke(&[[50.0, -10.0], [50.0, 70.0]], lo, hi).unwrap();
        let left = zones.zone_at([20.0, 30.0]);
        assert_eq!(zones.zone_at([49.96, 30.0]), left);
        assert!(zones.zone_at([50.0, 30.0]).is_some());
        assert!(Zones::of_stroke(&[[1.0, 1.0]], lo, hi).is_none());
    }

    #[test]
    fn two_lines_each_way_make_a_zone_per_cell_of_the_grid() {
        let (lo, hi) = area();
        let strokes = vec![
            vec![[33.0, 10.0], [33.0, 50.0]],
            vec![[66.0, 10.0], [66.0, 50.0]],
            vec![[10.0, 20.0], [90.0, 20.0]],
            vec![[10.0, 40.0], [90.0, 40.0]],
        ];
        let zones = Zones::of_strokes(&strokes, lo, hi).unwrap();
        assert_eq!(zones.count(), 9);
        let short = vec![vec![[1.0, 1.0]], strokes[0].clone()];
        assert_eq!(Zones::of_strokes(&short, lo, hi).unwrap().count(), 2);
    }

    #[test]
    fn a_line_carried_on_is_cut_at_the_plate_edge() {
        let pieces = clipped_to(
            &[[-50.0, 30.0], [50.0, 30.0], [150.0, 30.0]],
            [0.0, 0.0],
            [100.0, 60.0],
        );
        assert_eq!(pieces, vec![vec![[0.0, 30.0], [50.0, 30.0], [100.0, 30.0]]]);
        assert!(clipped_to(&[[-10.0, -10.0], [-5.0, -5.0]], [0.0, 0.0], [100.0, 60.0]).is_empty());
    }
}
