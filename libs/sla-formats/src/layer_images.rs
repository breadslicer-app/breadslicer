/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! The layer images of a printer file, made on every core.
//!
//! A layer's image depends on that layer alone: its rasterisation,
//! turn, compression and (for the encrypted container) its
//! obfuscation. Only where it lands in the file depends on the layers
//! before it, so images are made in parallel, a batch at a time, and
//! handed to the writer strictly in layer order. A batch is a few
//! layers per core: enough to keep every core busy, few enough that
//! the images waiting to be written stay small.
//!
//! No image is written dark (#309): a machine can stall on a layer with
//! nothing lit, so such a layer carries one placeholder pixel, as
//! UVtools writes the layers its own tools add.

use rayon::prelude::*;
use std::cell::RefCell;

use sc_print_primitives::{AaLevel, Mirror, PanelRotation};
use sc_sl1cer::contour::{ContourLayer, ContourStack};
use sc_sl1cer::raster::pixel_map::PixelMap;
use sc_sl1cer::raster::rasterize_layer;
use sc_sl1cer::raster::rle::{LayerRaster, RleRun};

use crate::raster_setup::RasterSetup;

/// Layers made per core before the batch is written.
const LAYERS_PER_CORE: usize = 4;

/// The grey of the one pixel a layer that would be stored dark gets
/// instead: UVtools' dummy pixel for files without G-code, which its own
/// tools put in every layer they add "to prevent an empty image and to
/// ensure the correct handle by the firmware". The M7 Pro stalled on a
/// dark last layer (#309).
pub const PLACEHOLDER_GREY: u8 = 128;

/// Layers with contours below, then above, a dark layer whose pixels
/// are tried for its placeholder before the panel's centre is taken.
const PLACEHOLDER_CANDIDATES: usize = 16;

/// Rasterises every layer of `stack` with `raster`'s settings, turns
/// it the way the panel stores it and passes its rows to `encode`
/// (with the layer's index), on every core; then hands each encoded
/// image to `write`, in layer order. The first error `write` returns
/// stops the run.
///
/// The rows reach `encode` as one run-length list over the whole
/// frame, `panel_resolution().x()` pixels per row. On an unturned panel
/// that is the plate's image, unmirrored: the plate seen from above
/// from behind, its first row the plate's minimum Y (front) edge and
/// its first column the maximum X edge. That is how the printers lay a
/// file out, checked against files of the same scene from a slicer
/// that prints right on the M7 Pro (#277). On a panel turned
/// [`PanelRotation::Ccw90`] that image comes turned a quarter turn
/// counter-clockwise: the first row is the plate's minimum X edge and
/// the first column its minimum Y edge.
///
/// No frame reaches `encode` dark. `dimmest_stored` is the dimmest grey
/// the format's codec stores lit; a layer without a pixel that bright
/// (no contour, or contours too thin to light one) is handed over as a
/// dark frame with one pixel at [`PLACEHOLDER_GREY`], as UVtools does,
/// so the machine processes it like any other layer (#309). The pixel
/// sits on a fully lit pixel of the nearest lit layer below (above,
/// under the first lit layer), where it only adds to resin cured
/// there; on the panel's centre when no lit layer is near.
///
/// The file opens with [`RasterSetup::lead_layers`] layers before the
/// stack's first (the ones that mix the resin, #692): each is a dark
/// frame with the placeholder pixel on the first lit layer's, where the
/// first layer cures anyway. The indices `encode` and `write` get count
/// those layers: they are the file's, not the stack's.
pub fn write_layer_images<T: Send, E>(
    stack: &ContourStack,
    raster: &RasterSetup,
    dimmest_stored: u8,
    encode: impl Fn(usize, &[RleRun]) -> T + Sync,
    mut write: impl FnMut(usize, T) -> Result<(), E>,
) -> Result<(), E> {
    let layers = stack.layers();
    let frames = Frames::new(layers, raster, dimmest_stored);
    let batch = rayon::current_num_threads().max(1) * LAYERS_PER_CORE;
    let lead = raster.lead_layers();
    let lead_frame = (lead > 0).then(|| frames.lead_placeholder());
    let total = lead + layers.len();

    let mut start = 0;
    while start < total {
        let end = (start + batch).min(total);
        let images: Vec<T> = (start..end)
            .into_par_iter()
            .map(|index| {
                let Some(layer) = index.checked_sub(lead) else {
                    return encode(index, lead_frame.as_deref().unwrap_or_default());
                };
                frames.with_rows(layer, |rows| {
                    if frames.lit_pixel(rows).is_some() {
                        encode(index, rows)
                    } else {
                        encode(index, &frames.placeholder(layer))
                    }
                })
            })
            .collect();
        for (offset, image) in images.into_iter().enumerate() {
            write(start + offset, image)?;
        }
        start = end;
    }
    Ok(())
}

/// How many layers of `stack`, from the first, hold every layer that
/// lights a pixel with `raster`'s settings: the last lit layer's index
/// plus 1, or 0 when no layer is lit. The layers above print nothing,
/// so a printer file leaves them out (#309).
///
/// Only the top layers are rasterised, down to the first lit one, and
/// a layer without contours is skipped without it.
pub fn lit_layer_count(stack: &ContourStack, raster: &RasterSetup) -> usize {
    let layers = stack.layers();
    let frames = Frames::new(layers, raster, 1);
    (0..layers.len())
        .rev()
        .find(|&index| {
            !layers[index].polygons().is_empty()
                && frames.with_rows(index, |rows| frames.lit_pixel(rows).is_some())
        })
        .map_or(0, |index| index + 1)
}

/// The area each layer of `stack` lights with `raster`'s settings, in
/// square millimetres: every pixel counted by its grey, as the printer
/// cures it, so parts that overlap count once (#115, #434). A layer
/// without contours lights nothing; the placeholder pixel of a dark
/// layer (#309) is left out. Every core takes a share of the layers.
pub fn lit_areas_mm2(stack: &ContourStack, raster: &RasterSetup) -> Vec<f64> {
    let layers = stack.layers();
    let pixel_map = plate_pixel_map(raster);
    let plate = raster.build_volume();
    let res = raster.pixel_resolution();
    let pixel_mm = [
        plate.x().value() / f64::from(res.x().max(1)),
        plate.y().value() / f64::from(res.y().max(1)),
    ];
    layers
        .par_iter()
        .map(|layer| {
            if layer.polygons().is_empty() {
                return 0.0;
            }
            let pixels = rasterize_layer(layer, &pixel_map, raster.aa(), raster.min_alpha_pct());
            let grey: u64 = pixels
                .runs()
                .iter()
                .map(|run| u64::from(run.value) * u64::from(run.length))
                .sum();
            // In the order [`lit_measures`] counts, so both give the same
            // area to the last bit.
            grey as f64 / f64::from(u8::MAX) * pixel_mm[0] * pixel_mm[1]
        })
        .collect()
}

/// What one layer lights: its area, as [`lit_areas_mm2`] counts it, and the
/// length of its edges, in millimetres (#240, #94).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LitMeasure {
    /// The area lit, every pixel counted by its grey, mm².
    pub area_mm2: f64,
    /// The length of the edges of the pixels lit at all, mm, measured so a
    /// diagonal edge is not the length of its stair steps
    /// ([`bread_peel::PerimeterMeter`]).
    pub perimeter_mm: f64,
}

/// The area and the perimeter each layer of `stack` lights with `raster`'s
/// settings, from one rasterisation of each, on every core. A layer without
/// contours lights nothing.
pub fn lit_measures(stack: &ContourStack, raster: &RasterSetup) -> Vec<LitMeasure> {
    let layers = stack.layers();
    let pixel_map = plate_pixel_map(raster);
    let plate = raster.build_volume();
    let width = raster.pixel_resolution().x();
    let height = raster.pixel_resolution().y();
    let pixel_mm = [
        plate.x().value() / f64::from(width.max(1)),
        plate.y().value() / f64::from(height.max(1)),
    ];
    layers
        .par_iter()
        .map(|layer| {
            if layer.polygons().is_empty() {
                return LitMeasure::default();
            }
            let pixels = rasterize_layer(layer, &pixel_map, raster.aa(), raster.min_alpha_pct());
            measure_pixels(&pixels, width, pixel_mm)
        })
        .collect()
}

/// The area and perimeter of `pixels`, rows `width` pixels wide.
fn measure_pixels(pixels: &LayerRaster, width: u32, pixel_mm: [f64; 2]) -> LitMeasure {
    let width = u64::from(width.max(1));
    let mut meter = bread_peel::PerimeterMeter::new(pixel_mm);
    let mut grey = 0u64;
    let mut at = 0u64;
    for run in pixels.runs() {
        let length = u64::from(run.length);
        if run.value > 0 {
            grey += u64::from(run.value) * length;
            // A run may go on past the end of its row.
            let (mut from, end) = (at, at + length);
            while from < end {
                let row = from / width;
                let to = end.min((row + 1) * width);
                let x0 = (from - row * width) as u32;
                let x1 = (to - row * width) as u32;
                meter.push_row(row as u32, [(x0, x1)]);
                from = to;
            }
        }
        at += length;
    }
    LitMeasure {
        area_mm2: grey as f64 / f64::from(u8::MAX) * pixel_mm[0] * pixel_mm[1],
        perimeter_mm: meter.finish(),
    }
}

/// The projection a printer file's layer images are rasterised with:
/// `raster`'s plate and pixels, rows from the plate's minimum Y (front)
/// edge, and columns from its maximum X edge unless the printer mirrors X
/// (then from its minimum X edge); rows run the other way when it mirrors
/// Y. The plate's image runs its columns the other way from the raster
/// tier, so its X mirror is the raster's X mirror inverted.
pub fn plate_pixel_map(raster: &RasterSetup) -> PixelMap {
    let plate = raster.build_volume();
    let mirror = raster.mirror();
    PixelMap::new(
        plate.x(),
        plate.y(),
        *raster.pixel_resolution(),
        Mirror {
            x: !mirror.x,
            y: mirror.y,
        },
    )
}

/// The pixels a printer file holds for `layer` with `raster`'s settings,
/// before the panel's turn: the very rasterisation [`write_layer_images`]
/// encodes, laid out as [`plate_pixel_map`] says, with the greys of its
/// anti-aliasing (#429). A layer that lights nothing comes back dark: the
/// file's placeholder pixel (#309) is not part of it.
pub fn layer_pixels(layer: &ContourLayer, raster: &RasterSetup) -> LayerRaster {
    rasterize_layer(
        layer,
        &plate_pixel_map(raster),
        raster.aa(),
        raster.min_alpha_pct(),
    )
}

/// What every layer's frame is made with.
struct Frames<'a> {
    layers: &'a [ContourLayer],
    raster: &'a RasterSetup,
    /// The projection the layers are rasterised with: straight into the
    /// stored panel frame, or the plate's frame when the rows are turned
    /// afterwards (`turn`).
    pixel_map: PixelMap,
    /// Whether the rasterised rows are turned a quarter turn before they
    /// reach the codec.
    turn: bool,
    /// The panel frame, as stored.
    width: u32,
    height: u32,
    dimmest_stored: u8,
}

thread_local! {
    /// The buffers a turn reuses from layer to layer on one core.
    static TURN_BUFFERS: RefCell<(Vec<u8>, Vec<RleRun>)> = RefCell::default();
}

impl<'a> Frames<'a> {
    /// On a panel turned [`PanelRotation::Ccw90`], a layer without any
    /// anti-aliasing is rasterised straight into the turned frame: the same
    /// pixels, faster. With anti-aliasing (or Z anti-aliasing) the
    /// sub-samples run along the plate's rows, so the layer is rasterised in
    /// the plate's frame and its rows are turned: the greys the layer view
    /// shows are the file's own (#929).
    fn new(layers: &'a [ContourLayer], raster: &'a RasterSetup, dimmest_stored: u8) -> Self {
        let plate_map = plate_pixel_map(raster);
        let plate = *raster.pixel_resolution();
        let smoothed = raster.aa() != AaLevel::Off || raster.z_layers().is_some();
        let (pixel_map, turn, width, height) = match raster.panel_rotation() {
            PanelRotation::None => (plate_map, false, plate.x(), plate.y()),
            PanelRotation::Ccw90 if smoothed => (plate_map, true, plate.y(), plate.x()),
            PanelRotation::Ccw90 => {
                let turned = plate_map.rotated_ccw90();
                let panel = turned.pixel_resolution();
                (turned, false, panel.x(), panel.y())
            }
        };
        Self {
            layers,
            raster,
            pixel_map,
            turn,
            width,
            height,
            dimmest_stored: dimmest_stored.max(1),
        }
    }

    /// Hands layer `index`'s rows, in file order, to `use_rows`.
    fn with_rows<R>(&self, index: usize, use_rows: impl FnOnce(&[RleRun]) -> R) -> R {
        let pixels = rasterize_layer(
            &self.layers[index],
            &self.pixel_map,
            self.raster.aa(),
            self.raster.min_alpha_pct(),
        );
        // The surfaces that face up, smoothed (#814).
        let composed = self
            .raster
            .z_layers()
            .and_then(|z| z.compose(index, pixels.runs(), &self.pixel_map, self.raster));
        let rows = composed.as_deref().unwrap_or(pixels.runs());
        if !self.turn {
            return use_rows(rows);
        }
        // Taken out, not borrowed: a dark layer's placeholder turns another
        // layer from inside `use_rows`.
        let (mut lit, mut turned) = TURN_BUFFERS.with_borrow_mut(std::mem::take);
        // The plate's frame is the panel's turned back: as wide as the panel
        // is tall.
        turn_quarter(rows, self.height, self.width, &mut lit, &mut turned);
        let out = use_rows(&turned);
        TURN_BUFFERS.with_borrow_mut(|buffers| *buffers = (lit, turned));
        out
    }

    /// Where in `rows` the first fully lit pixel sits, or failing one
    /// the first pixel the codec stores lit; `None` for a frame the
    /// codec stores dark.
    fn lit_pixel(&self, rows: &[RleRun]) -> Option<u64> {
        let mut first_stored = None;
        let mut position = 0_u64;
        for run in rows.iter().filter(|run| run.length > 0) {
            if run.value == u8::MAX {
                return Some(position);
            }
            if run.value >= self.dimmest_stored && first_stored.is_none() {
                first_stored = Some(position);
            }
            position += u64::from(run.length);
        }
        first_stored
    }

    /// The frame dark layer `index` is written as.
    fn placeholder(&self, index: usize) -> Vec<RleRun> {
        let at = self
            .nearest_lit(&mut (0..index).rev())
            .or_else(|| self.nearest_lit(&mut (index + 1..self.layers.len())));
        self.placeholder_on(at)
    }

    /// The frame a layer the file opens with before the stack's first is
    /// written as (#692): its pixel on the first lit layer's.
    fn lead_placeholder(&self) -> Vec<RleRun> {
        self.placeholder_on(self.nearest_lit(&mut (0..self.layers.len())))
    }

    /// The first lit pixel of the first of `candidates` with one, trying the
    /// first [`PLACEHOLDER_CANDIDATES`] with contours.
    fn nearest_lit(&self, candidates: &mut dyn Iterator<Item = usize>) -> Option<u64> {
        candidates
            .filter(|&layer| !self.layers[layer].polygons().is_empty())
            .take(PLACEHOLDER_CANDIDATES)
            .find_map(|layer| self.with_rows(layer, |rows| self.lit_pixel(rows)))
    }

    /// A dark frame with the placeholder pixel at `at`, or on the panel's
    /// centre without one.
    fn placeholder_on(&self, at: Option<u64>) -> Vec<RleRun> {
        let pixels = u64::from(self.width) * u64::from(self.height);
        let centre = u64::from(self.height / 2) * u64::from(self.width) + u64::from(self.width / 2);
        placeholder_frame(pixels, at.unwrap_or(centre).min(pixels.saturating_sub(1)))
    }
}

/// `rows`, a frame `width` pixels wide and `height` tall, turned a quarter
/// turn counter-clockwise into `out`: `height` pixels wide and `width` tall,
/// the pixel at column `x`, row `y` going to column `y`, row
/// `width - 1 - x`. Only the box around the lit pixels is unpacked, into
/// `lit`, so a mostly dark frame stays cheap; equal neighbours come out as
/// one run.
fn turn_quarter(
    rows: &[RleRun],
    width: u32,
    height: u32,
    lit: &mut Vec<u8>,
    out: &mut Vec<RleRun>,
) {
    out.clear();
    let (w, h) = (u64::from(width), u64::from(height));
    let frame = w * h;
    if frame == 0 {
        return;
    }
    // The box around the lit pixels, as [first, last] columns and rows.
    let mut columns = (u64::MAX, 0_u64);
    let mut lines = (u64::MAX, 0_u64);
    let mut at = 0_u64;
    for run in rows {
        let end = (at + u64::from(run.length)).min(frame);
        if run.value > 0 && end > at {
            let (first, last) = (at / w, (end - 1) / w);
            lines = (lines.0.min(first), lines.1.max(last));
            if first == last {
                columns = (columns.0.min(at % w), columns.1.max((end - 1) % w));
            } else {
                columns = (0, w - 1);
            }
        }
        at = end;
    }
    let mut emit = |value: u8, length: u64| {
        let mut left = length;
        while left > 0 {
            let piece = left.min(u64::from(u32::MAX));
            match out.last_mut() {
                Some(last)
                    if last.value == value
                        && u64::from(last.length) + piece <= u64::from(u32::MAX) =>
                {
                    last.length += piece as u32;
                }
                _ => out.push(RleRun {
                    value,
                    length: piece as u32,
                }),
            }
            left -= piece;
        }
    };
    if lines.0 > lines.1 {
        emit(0, frame);
        return;
    }
    let box_w = columns.1 - columns.0 + 1;
    let box_h = lines.1 - lines.0 + 1;
    lit.clear();
    lit.resize((box_w * box_h) as usize, 0);
    let mut at = 0_u64;
    for run in rows {
        let end = (at + u64::from(run.length)).min(frame);
        if run.value > 0 {
            for position in at..end {
                let (x, y) = (position % w, position / w);
                lit[((y - lines.0) * box_w + (x - columns.0)) as usize] = run.value;
            }
        }
        at = end;
    }
    // Row `r` of the turned frame is column `width - 1 - r` of the plate's,
    // read from its first row to its last.
    for r in 0..w {
        let x = w - 1 - r;
        if x < columns.0 || x > columns.1 {
            emit(0, h);
            continue;
        }
        emit(0, lines.0);
        for y in lines.0..=lines.1 {
            emit(lit[((y - lines.0) * box_w + (x - columns.0)) as usize], 1);
        }
        emit(0, h - 1 - lines.1);
    }
}

/// A frame of `pixels` pixels, dark but for the one at `at`, which is
/// lit at [`PLACEHOLDER_GREY`].
fn placeholder_frame(pixels: u64, at: u64) -> Vec<RleRun> {
    let dark = |length: u64| RleRun {
        value: 0,
        length: u32::try_from(length).unwrap_or(u32::MAX),
    };
    let mut rows = Vec::with_capacity(3);
    if at > 0 {
        rows.push(dark(at));
    }
    rows.push(RleRun {
        value: PLACEHOLDER_GREY,
        length: 1,
    });
    if pixels > at + 1 {
        rows.push(dark(pixels - at - 1));
    }
    rows
}

#[cfg(test)]
mod tests_layer_images;
