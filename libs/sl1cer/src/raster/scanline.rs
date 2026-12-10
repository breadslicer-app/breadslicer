/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! Binary scanline polygon fill from a vector contour layer.
//!
//! Each integer pixel row is sampled at its centre `Y + 0.5`. The
//! row's edge crossings are computed in subpixel pixel space, sorted
//! by X, and walked left to right while maintaining a signed winding
//! count: an upward-going edge contributes `+1`, a downward one `-1`.
//! A pixel is filled (`255`) iff the running count is non-zero at
//! its centre `X + 0.5`, and `0` otherwise.
//!
//! The non-zero winding rule is invariant under raster mirroring:
//! flipping an axis flips the sign of every edge's contribution, but
//! the `!= 0` partition stays the same. The same fill rule therefore
//! handles outer-CCW + holes-CW polygons (interior count = `+1`,
//! hole interior count = `0`) and their mirror-image variants
//! without special casing.
//!
//! Only the edges whose Y span reaches a row are tested against it
//! ([`EdgeRows`]): each row scans the few edges that can cross it
//! instead of the whole layer. The crossing test and the crossing
//! itself are the same arithmetic either way, and the edges are kept
//! in their original order, so the output does not depend on it.
//!
//! For each row, runs of equal-value adjacent pixels are pushed into
//! a single [`RleRunAccumulator`], which merges across row breaks
//! when consecutive rows end and begin with the same value.
//!
//! The per-row crossing sort uses `f64::total_cmp`, so contour input
//! carrying NaN coordinates (constructible through the public
//! [`ContourLayer`] API, which performs no coordinate validation)
//! degrades to deterministic garbage output instead of panicking.

use crate::contour::{ClosedRing, ContourLayer};
use crate::profile::AaLevel;
use crate::raster::pixel_map::PixelMap;
use crate::raster::rle::{LayerRaster, RleRunAccumulator};

#[derive(Clone, Copy)]
struct Edge {
    y_lo: f64,
    y_hi: f64,
    x_at_lo: f64,
    dx_dy: f64,
    dir: i32,
}

fn push_ring_edges(ring: &ClosedRing, pixel_map: &PixelMap, height_f: f64, edges: &mut Vec<Edge>) {
    let vertices = ring.vertices();
    let n = vertices.len();
    if n < 2 {
        return;
    }
    edges.reserve(n);
    let first = pixel_map.mm_to_pixel(vertices[0]);
    let mut prev = first;
    for i in 1..=n {
        let next = if i == n {
            first
        } else {
            pixel_map.mm_to_pixel(vertices[i])
        };
        let (ax, ay) = prev;
        let (bx, by) = next;
        prev = next;
        if ay == by {
            continue;
        }
        let (y_lo, y_hi, x_at_lo, dx_dy, dir) = if ay < by {
            (ay, by, ax, (bx - ax) / (by - ay), 1)
        } else if by < ay {
            (by, ay, bx, (ax - bx) / (ay - by), -1)
        } else {
            continue;
        };
        if y_hi <= 0.0 || y_lo >= height_f {
            continue;
        }
        edges.push(Edge {
            y_lo,
            y_hi,
            x_at_lo,
            dx_dy,
            dir,
        });
    }
}

/// The edges a pixel row can cross, kept up to date row by row.
///
/// An edge can only cross a sample line `y` with `y_lo <= y < y_hi`, so for
/// rows with samples in `(row, row + 1)` it matters from `floor(y_lo)` through
/// `ceil(y_hi) - 1`. Empty spans between edges can be skipped in O(1) via
/// [`EdgeRows::next_entry_row`].
struct EdgeRows {
    /// `(first_row, last_row, edge_index)` sorted by `first_row`.
    entries: Vec<(u32, u32, u32)>,
    next: usize,
    /// Active `(last_row, edge_index)` entries.
    active: Vec<(u32, u32)>,
}

impl EdgeRows {
    fn new(edges: &[Edge], height_px: u32) -> Self {
        if height_px == 0 || edges.is_empty() {
            return Self {
                entries: Vec::new(),
                next: 0,
                active: Vec::new(),
            };
        }
        let max_row = i64::from(height_px - 1);
        let mut entries = Vec::with_capacity(edges.len());
        for (i, e) in edges.iter().enumerate() {
            let first = (e.y_lo.floor() as i64).max(0) as u32;
            let last = (e.y_hi.ceil() as i64).saturating_sub(1).clamp(0, max_row) as u32;
            if first <= last {
                entries.push((first, last, i as u32));
            }
        }
        entries.sort_unstable_by_key(|&(first, _, _)| first);
        Self {
            entries,
            next: 0,
            active: Vec::new(),
        }
    }

    /// The edges that can cross `row`. Rows must be visited in increasing order.
    fn at(&mut self, row: u32) -> &[(u32, u32)] {
        let mut i = 0;
        while i < self.active.len() {
            if self.active[i].0 < row {
                self.active.swap_remove(i);
            } else {
                i += 1;
            }
        }
        while let Some(&(first, last, edge_idx)) = self.entries.get(self.next) {
            if first > row {
                break;
            }
            self.next += 1;
            if last >= row {
                self.active.push((last, edge_idx));
            }
        }
        &self.active
    }

    #[inline]
    fn next_entry_row(&self) -> Option<u32> {
        self.entries.get(self.next).map(|&(first, _, _)| first)
    }
}

fn push_zero_rows(acc: &mut RleRunAccumulator, rows: u32, width_px: u32) {
    let mut remaining = u64::from(rows) * u64::from(width_px);
    while remaining > 0 {
        let chunk = remaining.min(u64::from(u32::MAX)) as u32;
        acc.push(0, chunk);
        remaining -= u64::from(chunk);
    }
}

fn push_layer_edges(
    layer: &ContourLayer,
    pixel_map: &PixelMap,
    height_f: f64,
    edges: &mut Vec<Edge>,
) {
    for polygon in layer.polygons() {
        push_ring_edges(polygon.outer(), pixel_map, height_f, edges);
        for hole in polygon.holes() {
            push_ring_edges(hole, pixel_map, height_f, edges);
        }
    }
}

fn collect_edges(layer: &ContourLayer, pixel_map: &PixelMap) -> Vec<Edge> {
    let height_f = f64::from(pixel_map.pixel_resolution().y());
    let mut edges = Vec::new();
    push_layer_edges(layer, pixel_map, height_f, &mut edges);
    edges
}

/// Rasterise `layer` to a binary (`0` or `255`) [`LayerRaster`]
/// sized by `pixel_map`'s pixel resolution. The layer's coordinates
/// are printer-frame millimetres (XY centred on the plate origin);
/// the centring shift into the pixel grid is `pixel_map`'s job, not
/// the caller's. The output layer inherits `layer.z_mm()`.
pub fn rasterize_layer_binary(layer: &ContourLayer, pixel_map: &PixelMap) -> LayerRaster {
    rasterize_layers_binary(&[layer], pixel_map)
}

/// [`rasterize_layer_binary`] of `layers` taken as one layer, as if their
/// polygons were listed together: their windings add up, so a stack merged
/// into a plate keeps cancelling what it cancels there, and nothing is
/// copied to get them together. The output layer inherits the first layer's
/// height, 0 with no layers.
pub fn rasterize_layers_binary(layers: &[&ContourLayer], pixel_map: &PixelMap) -> LayerRaster {
    let width_px = pixel_map.pixel_resolution().x();
    let height_px = pixel_map.pixel_resolution().y();
    let height_f = f64::from(height_px);
    let mut edges = Vec::new();
    for layer in layers {
        push_layer_edges(layer, pixel_map, height_f, &mut edges);
    }

    let mut rows = EdgeRows::new(&edges, height_px);
    let mut acc = RleRunAccumulator::new();
    let mut crossings: Vec<(f64, i32)> = Vec::new();
    let width_minus_1 = i64::from(width_px) - 1;

    let mut row = 0u32;
    while row < height_px {
        let active = rows.at(row);
        if active.is_empty() {
            let skip_to = rows.next_entry_row().unwrap_or(height_px).min(height_px);
            push_zero_rows(&mut acc, skip_to - row, width_px);
            row = skip_to;
            continue;
        }
        let y = f64::from(row) + 0.5;
        crossings.clear();
        for &(_, i) in active {
            let edge = &edges[i as usize];
            if edge.y_lo <= y && y < edge.y_hi {
                let x_int = edge.dx_dy.mul_add(y - edge.y_lo, edge.x_at_lo);
                crossings.push((x_int, edge.dir));
            }
        }
        crossings.sort_unstable_by(|p, q| p.0.total_cmp(&q.0));

        let mut prev_pixel: u32 = 0;
        let mut winding: i32 = 0;
        for (x_c, dir) in &crossings {
            let last_before = ((*x_c - 0.5).ceil() as i64 - 1).clamp(-1, width_minus_1);
            if last_before >= i64::from(prev_pixel) {
                let count = (last_before as u32) - prev_pixel + 1;
                let value = if winding != 0 { 255 } else { 0 };
                acc.push(value, count);
                prev_pixel = last_before as u32 + 1;
            }
            winding += dir;
        }
        if prev_pixel < width_px {
            let count = width_px - prev_pixel;
            let value = if winding != 0 { 255 } else { 0 };
            acc.push(value, count);
        }
        row += 1;
    }

    let z_mm = layers.first().map_or(0.0, |layer| layer.z_mm());
    LayerRaster::new(z_mm, width_px, height_px, acc.into_runs())
}

/// Rasterise `layer` with the chosen anti-aliasing level. As in
/// [`rasterize_layer_binary`], the layer's coordinates are
/// printer-frame millimetres (XY centred on the plate origin).
///
/// [`AaLevel::Off`] short-circuits to [`rasterize_layer_binary`].
/// [`AaLevel::X2`] / [`AaLevel::X4`] / [`AaLevel::X8`] run N Y
/// sub-scanlines per pixel row and accumulate analytic X-span
/// coverage per pixel column. The per-pixel coverage in `[0, 1]` is
/// then mapped to `[0, 255]` and rounded to the nearest integer.
///
/// `min_alpha_pct` is the resin printer's practical exposure floor:
/// any non-zero pixel whose 8-bit value sits strictly below
/// `round(min_alpha_pct / 100 * 255)` is clamped to `0`. Pass `0.0`
/// to disable the floor.
pub fn rasterize_layer(
    layer: &ContourLayer,
    pixel_map: &PixelMap,
    aa: AaLevel,
    min_alpha_pct: f32,
) -> LayerRaster {
    match aa {
        AaLevel::Off => rasterize_layer_binary(layer, pixel_map),
        AaLevel::X2 => rasterize_layer_aa(layer, pixel_map, 2, min_alpha_pct),
        AaLevel::X4 => rasterize_layer_aa(layer, pixel_map, 4, min_alpha_pct),
        AaLevel::X8 => rasterize_layer_aa(layer, pixel_map, 8, min_alpha_pct),
    }
}

fn rasterize_layer_aa(
    layer: &ContourLayer,
    pixel_map: &PixelMap,
    n: u32,
    min_alpha_pct: f32,
) -> LayerRaster {
    debug_assert!(
        n.is_power_of_two(),
        "full columns add up exactly only for 1 / 2^k"
    );
    let width_px = pixel_map.pixel_resolution().x();
    let height_px = pixel_map.pixel_resolution().y();
    let edges = collect_edges(layer, pixel_map);

    let mut rows = EdgeRows::new(&edges, height_px);
    let mut acc = RleRunAccumulator::new();
    let mut crossings: Vec<(f64, i32)> = Vec::new();
    let mut row = RowSpans::default();

    let threshold_raw = (f64::from(min_alpha_pct) / 100.0 * 255.0).round() as i32;
    let threshold = threshold_raw.clamp(0, 256) as u32;
    let per_sub_strip = 1.0 / f64::from(n);
    let quantize = |cov: f64| {
        let clamped = ((cov * 255.0).round() as i32).clamp(0, 255) as u32;
        if clamped > 0 && clamped < threshold {
            0
        } else {
            clamped as u8
        }
    };

    let mut row_index = 0u32;
    while row_index < height_px {
        let active = rows.at(row_index);
        if active.is_empty() {
            let skip_to = rows.next_entry_row().unwrap_or(height_px).min(height_px);
            push_zero_rows(&mut acc, skip_to - row_index, width_px);
            row_index = skip_to;
            continue;
        }
        row.clear();

        for k in 0..n {
            let y = f64::from(row_index) + (f64::from(k) + 0.5) * per_sub_strip;
            crossings.clear();
            for &(_, i) in active {
                let edge = &edges[i as usize];
                if edge.y_lo <= y && y < edge.y_hi {
                    let x_int = edge.dx_dy.mul_add(y - edge.y_lo, edge.x_at_lo);
                    crossings.push((x_int, edge.dir));
                }
            }
            crossings.sort_unstable_by(|p, q| p.0.total_cmp(&q.0));

            let mut winding = 0i32;
            let mut span_start: Option<f64> = None;
            for (x_c, dir) in &crossings {
                let prev_winding = winding;
                winding += dir;
                if prev_winding == 0 && winding != 0 {
                    span_start = Some(*x_c);
                } else if prev_winding != 0
                    && winding == 0
                    && let Some(start) = span_start.take()
                {
                    row.push(start, *x_c, width_px, per_sub_strip);
                }
            }
        }

        if row.partials.is_empty() {
            acc.push(0, width_px);
            row_index += 1;
            continue;
        }
        row.sweep(width_px, per_sub_strip, &quantize, &mut acc);
        row_index += 1;
    }

    LayerRaster::new(layer.z_mm(), width_px, height_px, acc.into_runs())
}

/// The spans of one pixel row, kept as events instead of a dense row of
/// coverage, so a row costs its edge crossings and not its width.
///
/// Whole-column interiors accumulate as integer counts (`count * per_sub_strip`,
/// exact for power-of-two `n`); partial endpoint columns accumulate their
/// fractional shares directly in `partials`, avoiding binary-search replay.
#[derive(Default)]
struct RowSpans {
    /// `(column, +1 or -1)`: whole-column coverage starts or stops.
    counts: Vec<(usize, i32)>,
    /// `(column, fractional_coverage)` for span endpoints.
    partials: Vec<(usize, f64)>,
}

impl RowSpans {
    fn clear(&mut self) {
        self.counts.clear();
        self.partials.clear();
    }

    fn push(&mut self, x_start: f64, x_end: f64, width_px: u32, per_sub_strip: f64) {
        let x_start = x_start.max(0.0);
        let x_end = x_end.min(f64::from(width_px));
        if x_end <= x_start {
            return;
        }
        let left = x_start.floor() as usize;
        let right = (x_end.ceil() as i64 - 1) as usize;
        if left == right {
            self.partials
                .push((left, per_sub_strip * (x_end - x_start)));
        } else {
            self.partials
                .push((left, per_sub_strip * ((left + 1) as f64 - x_start)));
            if right > left + 1 {
                self.counts.push((left + 1, 1));
                self.counts.push((right, -1));
            }
            self.partials
                .push((right, per_sub_strip * (x_end - right as f64)));
        }
    }

    fn sweep(
        &mut self,
        width_px: u32,
        per_sub_strip: f64,
        quantize: &impl Fn(f64) -> u8,
        acc: &mut RleRunAccumulator,
    ) {
        self.counts.sort_unstable_by_key(|&(col, _)| col);
        self.partials.sort_by_key(|&(col, _)| col);
        let width = width_px as usize;
        let (mut next_count, mut next_partial) = (0, 0);
        let mut count = 0i32;
        let mut col = 0;
        while col < width {
            while let Some(&(at, delta)) = self.counts.get(next_count)
                && at <= col
            {
                count += delta;
                next_count += 1;
            }
            if let Some(&(pcol, _)) = self.partials.get(next_partial)
                && pcol == col
            {
                let mut cov = f64::from(count) * per_sub_strip;
                while let Some(&(c, delta)) = self.partials.get(next_partial)
                    && c == col
                {
                    cov += delta;
                    next_partial += 1;
                }
                acc.push(quantize(cov), 1);
                col += 1;
                continue;
            }
            let stop = [
                self.counts.get(next_count).map(|&(at, _)| at),
                self.partials.get(next_partial).map(|&(at, _)| at),
            ]
            .into_iter()
            .flatten()
            .fold(width, usize::min);
            acc.push(
                quantize(f64::from(count) * per_sub_strip),
                (stop - col) as u32,
            );
            col = stop;
        }
    }
}

/// Distribute one sub-scanline's `[x_start, x_end]` X interval over
/// the pixel columns it touches, weighted by `per_sub_strip` (the
/// 1 / N Y-fraction one sub-scanline contributes). Returns the
/// columns written, `[first, last + 1)`, or `None` for an interval
/// that misses the raster. The dense row the event sweep replaced,
/// kept as the tests' reference.
#[cfg(test)]
fn accumulate_span(
    row_acc: &mut [f64],
    x_start: f64,
    x_end: f64,
    width_px: u32,
    per_sub_strip: f64,
) -> Option<(usize, usize)> {
    let x_start = x_start.max(0.0);
    let x_end = x_end.min(f64::from(width_px));
    if x_end <= x_start {
        return None;
    }

    let left = x_start.floor() as i64;
    let right = x_end.ceil() as i64 - 1;

    if left == right {
        let col = left as usize;
        let frac = x_end - x_start;
        row_acc[col] += per_sub_strip * frac;
    } else {
        let left_col = left as usize;
        let left_frac = (left + 1) as f64 - x_start;
        row_acc[left_col] += per_sub_strip * left_frac;
        for v in &mut row_acc[(left + 1) as usize..right as usize] {
            *v += per_sub_strip;
        }
        let right_col = right as usize;
        let right_frac = x_end - right as f64;
        row_acc[right_col] += per_sub_strip * right_frac;
    }
    Some((left as usize, right as usize + 1))
}

#[cfg(test)]
#[path = "tests_active_edges.rs"]
mod tests_active_edges;

#[cfg(test)]
mod scanline_tests {
    use super::*;
    use crate::contour::{ClosedRing, Polygon};
    use crate::geom2d::Point2D;
    use crate::profile::{Mirror, PixelResolution, PositiveFiniteMm};

    fn p(x: f64, y: f64) -> Point2D {
        Point2D::new(x, y)
    }

    fn mm(v: f64) -> PositiveFiniteMm {
        PositiveFiniteMm::new(v).unwrap()
    }

    /// 1 mm x 1 mm plate, 100 px x 100 px resolution. One pixel
    /// equals 1/100 mm.
    fn one_mm_per_hundred_pixels() -> PixelMap {
        PixelMap::new(
            mm(1.0),
            mm(1.0),
            PixelResolution::new(100, 100).unwrap(),
            Mirror::default(),
        )
    }

    fn pixel_value(layer: &LayerRaster, x: u32, y: u32) -> u8 {
        let target_idx = u64::from(y) * u64::from(layer.width_px()) + u64::from(x);
        let mut cumulative = 0u64;
        for run in layer.runs() {
            cumulative += u64::from(run.length);
            if cumulative > target_idx {
                return run.value;
            }
        }
        panic!("pixel ({x}, {y}) sits past the end of the run buffer");
    }

    fn ccw_square(min: Point2D, max: Point2D) -> ClosedRing {
        ClosedRing::new(vec![min, p(max.x, min.y), max, p(min.x, max.y)])
    }

    fn cw_square(min: Point2D, max: Point2D) -> ClosedRing {
        ClosedRing::new(vec![min, p(min.x, max.y), max, p(max.x, min.y)])
    }

    #[test]
    fn empty_layer_emits_a_single_zero_run_spanning_the_raster() {
        let layer = ContourLayer::new(0.05, vec![]);
        let raster = rasterize_layer_binary(&layer, &one_mm_per_hundred_pixels());
        assert_eq!(raster.runs().len(), 1);
        assert_eq!(raster.runs()[0].value, 0);
        assert_eq!(u64::from(raster.runs()[0].length), 100 * 100);
    }

    #[test]
    fn layers_rasterised_together_add_their_windings() {
        let map = one_mm_per_hundred_pixels();
        let square = |min, max| Polygon::new(ccw_square(min, max), vec![]).unwrap();
        let left = ContourLayer::new(0.05, vec![square(p(-0.5, -0.5), p(0.0, 0.5))]);
        let right = ContourLayer::new(0.05, vec![square(p(0.0, -0.5), p(0.5, 0.5))]);
        let whole = ContourLayer::new(0.05, vec![square(p(-0.5, -0.5), p(0.5, 0.5))]);
        let both = rasterize_layers_binary(&[&left, &right], &map);
        assert_eq!(both, rasterize_layer_binary(&whole, &map));

        // A ring wound the other way cancels what it covers.
        let hole = Polygon::new_unchecked(cw_square(p(-0.5, -0.5), p(0.0, 0.5)), vec![]);
        let cut = ContourLayer::new(0.05, vec![hole]);
        let both = rasterize_layers_binary(&[&whole, &cut], &map);
        assert_eq!(both, rasterize_layer_binary(&right, &map));
    }

    #[test]
    fn no_layers_raster_to_nothing() {
        let raster = rasterize_layers_binary(&[], &one_mm_per_hundred_pixels());
        assert_eq!(raster.runs().len(), 1);
        assert_eq!(raster.runs()[0].value, 0);
    }

    #[test]
    fn unit_square_fills_every_pixel_with_255() {
        let outer = ccw_square(p(-0.5, -0.5), p(0.5, 0.5));
        let polygon = Polygon::new(outer, vec![]).unwrap();
        let layer = ContourLayer::new(0.05, vec![polygon]);
        let raster = rasterize_layer_binary(&layer, &one_mm_per_hundred_pixels());

        assert_eq!(raster.width_px(), 100);
        assert_eq!(raster.height_px(), 100);
        assert_eq!(raster.z_mm(), 0.05);

        let total: u64 = raster.runs().iter().map(|r| u64::from(r.length)).sum();
        assert_eq!(total, 100 * 100);
        for run in raster.runs() {
            assert_eq!(run.value, 255);
        }
    }

    #[test]
    fn polygon_with_hole_leaves_hole_pixels_at_zero() {
        // CCW outer covering the whole [-0.5, 0.5]^2 mm plate, with
        // a CW hole over [-0.25, 0.25]^2 mm. On a 100x100 / 1x1 mm
        // build the hole covers integer pixel rows / cols 25..=74.
        let outer = ccw_square(p(-0.5, -0.5), p(0.5, 0.5));
        let hole = cw_square(p(-0.25, -0.25), p(0.25, 0.25));
        let polygon = Polygon::new(outer, vec![hole]).unwrap();
        let layer = ContourLayer::new(0.05, vec![polygon]);
        let raster = rasterize_layer_binary(&layer, &one_mm_per_hundred_pixels());

        // Centre of hole sits at 0.
        assert_eq!(pixel_value(&raster, 50, 50), 0);
        // Corner inside the hole sits at 0.
        assert_eq!(pixel_value(&raster, 30, 30), 0);
        assert_eq!(pixel_value(&raster, 70, 70), 0);
        // Outside-the-hole-but-inside-the-outer pixels are filled.
        assert_eq!(pixel_value(&raster, 10, 50), 255);
        assert_eq!(pixel_value(&raster, 90, 50), 255);
        assert_eq!(pixel_value(&raster, 50, 10), 255);
        assert_eq!(pixel_value(&raster, 50, 90), 255);
        // Top-left corner of the raster is inside the outer.
        assert_eq!(pixel_value(&raster, 0, 0), 255);
    }

    #[test]
    fn small_polygon_fills_only_the_pixels_it_covers() {
        // Half-mm square centred on the build plate. With 1 mm
        // build and 100 px resolution this covers pixel rows /
        // cols 25..=74.
        let outer = ccw_square(p(-0.25, -0.25), p(0.25, 0.25));
        let polygon = Polygon::new(outer, vec![]).unwrap();
        let layer = ContourLayer::new(0.05, vec![polygon]);
        let raster = rasterize_layer_binary(&layer, &one_mm_per_hundred_pixels());

        // Outside the polygon stays 0.
        assert_eq!(pixel_value(&raster, 10, 10), 0);
        assert_eq!(pixel_value(&raster, 90, 90), 0);
        // Inside is 255.
        assert_eq!(pixel_value(&raster, 50, 50), 255);
        assert_eq!(pixel_value(&raster, 30, 30), 255);
        assert_eq!(pixel_value(&raster, 70, 70), 255);

        // Total 255 pixels: 50x50 = 2500.
        let filled: u64 = raster
            .runs()
            .iter()
            .filter(|r| r.value == 255)
            .map(|r| u64::from(r.length))
            .sum();
        assert_eq!(filled, 50 * 50);
    }

    #[test]
    fn negative_quadrant_polygon_fills_the_lower_left_pixels() {
        // Printer-frame coordinates are centred on the plate origin:
        // a square at x, y in [-0.4, -0.1] mm on the 1 mm plate sits
        // in the plate's lower-left quarter and must render there
        // (pixel rows / cols 10..=39), not be clipped away.
        let outer = ccw_square(p(-0.4, -0.4), p(-0.1, -0.1));
        let polygon = Polygon::new(outer, vec![]).unwrap();
        let layer = ContourLayer::new(0.05, vec![polygon]);
        let raster = rasterize_layer_binary(&layer, &one_mm_per_hundred_pixels());

        // Inside the square.
        assert_eq!(pixel_value(&raster, 25, 25), 255);
        assert_eq!(pixel_value(&raster, 10, 10), 255);
        assert_eq!(pixel_value(&raster, 39, 39), 255);
        // Outside: below the square, the plate origin, the far corner.
        assert_eq!(pixel_value(&raster, 5, 5), 0);
        assert_eq!(pixel_value(&raster, 50, 50), 0);
        assert_eq!(pixel_value(&raster, 90, 90), 0);

        // Exactly the 30x30 covered pixels are filled.
        let filled: u64 = raster
            .runs()
            .iter()
            .filter(|r| r.value == 255)
            .map(|r| u64::from(r.length))
            .sum();
        assert_eq!(filled, 30 * 30);
    }

    #[test]
    fn rasterise_inherits_layer_z_and_pixel_map_dimensions() {
        let outer = ccw_square(p(-0.5, -0.5), p(0.5, 0.5));
        let polygon = Polygon::new(outer, vec![]).unwrap();
        let layer = ContourLayer::new(0.42, vec![polygon]);
        let pm = PixelMap::new(
            mm(1.0),
            mm(1.0),
            PixelResolution::new(50, 80).unwrap(),
            Mirror::default(),
        );
        let raster = rasterize_layer_binary(&layer, &pm);
        assert_eq!(raster.z_mm(), 0.42);
        assert_eq!(raster.width_px(), 50);
        assert_eq!(raster.height_px(), 80);
        let total: u64 = raster.runs().iter().map(|r| u64::from(r.length)).sum();
        assert_eq!(total, 50 * 80);
    }

    fn unit_diamond_layer() -> ContourLayer {
        // Unit square rotated 45 degrees about the plate origin.
        // Every edge crosses pixels at non-integer Y, so the AA pass
        // produces gradient pixels along every edge.
        let outer = ClosedRing::new(vec![p(0.0, -0.5), p(0.5, 0.0), p(0.0, 0.5), p(-0.5, 0.0)]);
        let polygon = Polygon::new(outer, vec![]).unwrap();
        ContourLayer::new(0.05, vec![polygon])
    }

    #[test]
    fn aa_off_matches_the_binary_path_bitwise() {
        let outer = ccw_square(p(-0.5, -0.5), p(0.5, 0.5));
        let hole = cw_square(p(-0.25, -0.25), p(0.25, 0.25));
        let polygon = Polygon::new(outer, vec![hole]).unwrap();
        let layer = ContourLayer::new(0.05, vec![polygon]);
        let pm = one_mm_per_hundred_pixels();
        let binary = rasterize_layer_binary(&layer, &pm);
        let aa_off = rasterize_layer(&layer, &pm, AaLevel::Off, 0.0);
        assert_eq!(aa_off, binary);
    }

    #[test]
    fn aa_produces_intermediate_grayscale_values_on_diagonal_edges() {
        let layer = unit_diamond_layer();
        let raster = rasterize_layer(&layer, &one_mm_per_hundred_pixels(), AaLevel::X4, 0.0);
        let has_intermediate = raster.runs().iter().any(|r| r.value > 0 && r.value < 255);
        assert!(
            has_intermediate,
            "AA on a diamond must produce some grayscale (0 < value < 255) pixels",
        );
    }

    #[test]
    fn aa_axis_aligned_unit_square_is_uniformly_filled() {
        // Pixel edges line up with the polygon's mm edges, so even
        // with AA on every pixel ends up at exactly 100% coverage.
        let outer = ccw_square(p(-0.5, -0.5), p(0.5, 0.5));
        let polygon = Polygon::new(outer, vec![]).unwrap();
        let layer = ContourLayer::new(0.05, vec![polygon]);
        let raster = rasterize_layer(&layer, &one_mm_per_hundred_pixels(), AaLevel::X4, 0.0);
        for run in raster.runs() {
            assert_eq!(run.value, 255);
        }
        let total: u64 = raster.runs().iter().map(|r| u64::from(r.length)).sum();
        assert_eq!(total, 100 * 100);
    }

    #[test]
    fn aa_output_is_deterministic_across_invocations() {
        let layer = unit_diamond_layer();
        let pm = one_mm_per_hundred_pixels();
        let first = rasterize_layer(&layer, &pm, AaLevel::X8, 0.0);
        let second = rasterize_layer(&layer, &pm, AaLevel::X8, 0.0);
        assert_eq!(first, second);
    }

    #[test]
    fn aa_min_alpha_threshold_clamps_sub_threshold_pixels_to_zero() {
        // Non-45-degree diamond so edge pixels genuinely span coverages across
        // (0, 0.5) rather than landing on exact 0.5 diagonal cuts.
        let outer = ClosedRing::new(vec![p(0.0, -0.5), p(0.35, 0.0), p(0.0, 0.5), p(-0.35, 0.0)]);
        let layer = ContourLayer::new(0.05, vec![Polygon::new(outer, vec![]).unwrap()]);
        let pm = one_mm_per_hundred_pixels();
        // No threshold: gradient pixels appear in the (0, 128) range.
        let no_floor = rasterize_layer(&layer, &pm, AaLevel::X8, 0.0);
        let any_sub_half = no_floor.runs().iter().any(|r| r.value > 0 && r.value < 128);
        assert!(
            any_sub_half,
            "AA without floor must surface at least one sub-50% pixel on a diamond",
        );

        // 50% floor: every pixel is either 0 or at least round(50/100 * 255) = 128.
        let with_floor = rasterize_layer(&layer, &pm, AaLevel::X8, 50.0);
        for run in with_floor.runs() {
            assert!(
                run.value == 0 || run.value >= 128,
                "pixel value {} fell into the clamped band",
                run.value,
            );
        }
    }

    /// A unit square whose first vertex has a NaN X coordinate but a
    /// finite Y: the edge into that vertex still straddles sample
    /// rows, so its crossing interpolates to a NaN X and lands in the
    /// per-row sort. `ClosedRing` accepts the point verbatim (the
    /// pre-slice gate is a different layer), so the raster tier must
    /// stay panic-free on its own.
    fn nan_x_layer() -> ContourLayer {
        let ring = ClosedRing::new(vec![
            p(f64::NAN, -0.5),
            p(0.5, -0.5),
            p(0.5, 0.5),
            p(-0.5, 0.5),
        ]);
        ContourLayer::new(0.05, vec![Polygon::new_unchecked(ring, vec![])])
    }

    #[test]
    fn nan_x_contour_does_not_panic_in_the_binary_fill() {
        let raster = rasterize_layer_binary(&nan_x_layer(), &one_mm_per_hundred_pixels());
        let total: u64 = raster.runs().iter().map(|r| u64::from(r.length)).sum();
        assert_eq!(total, 100 * 100, "the raster must still cover every pixel");
    }

    #[test]
    fn nan_x_contour_does_not_panic_in_the_aa_fill() {
        let raster = rasterize_layer(
            &nan_x_layer(),
            &one_mm_per_hundred_pixels(),
            AaLevel::X4,
            0.0,
        );
        let total: u64 = raster.runs().iter().map(|r| u64::from(r.length)).sum();
        assert_eq!(total, 100 * 100, "the raster must still cover every pixel");
    }

    #[test]
    fn nan_x_contour_output_is_deterministic_across_invocations() {
        let layer = nan_x_layer();
        let pm = one_mm_per_hundred_pixels();
        assert_eq!(
            rasterize_layer_binary(&layer, &pm),
            rasterize_layer_binary(&layer, &pm),
        );
        assert_eq!(
            rasterize_layer(&layer, &pm, AaLevel::X4, 0.0),
            rasterize_layer(&layer, &pm, AaLevel::X4, 0.0),
        );
    }
}
