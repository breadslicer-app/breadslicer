/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

//! Z anti-aliasing on the surfaces that face up (#814).
//!
//! A layer is cut once, at the middle of its slab, so a surface that lies
//! almost flat prints in steps one layer high. Cut the models again at a
//! few heights inside each slab instead, and a pixel lit at some of them
//! is lit that share of the layer: its grey cures part of the layer's
//! thickness, and the steps round off.
//!
//! Only where a surface faces up: a pixel lit at the bottom of its slab and
//! dark towards the top, never lit higher than lower. There the steps show,
//! on heads, shoulders and domes. A surface facing down keeps its pixels
//! whole, as the layer cut at its middle has them: a grey there would cure
//! less where an overhang starts, and a test print lost such an overhang.
//! Supports keep theirs whole too, wherever they stand: no grey weakens
//! them.

use std::sync::Arc;

use sc_sl1cer::contour::ContourStack;
use sc_sl1cer::raster::pixel_map::PixelMap;
use sc_sl1cer::raster::rasterize_layer;
use sc_sl1cer::raster::rle::RleRun;

use crate::raster_setup::RasterSetup;

/// What Z anti-aliasing composes a plate's layers from: the models alone,
/// cut `sub` times inside each layer's slab, and the supports alone, cut
/// as the layers are.
#[derive(Debug)]
pub struct ZLayers {
    sub: usize,
    models: ContourStack,
    supports: Option<ContourStack>,
}

/// Why a [`ZLayers`] cannot be put together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MismatchedSubLayers {
    /// The cuts inside each layer.
    pub sub: usize,
    /// The models' layers.
    pub models: usize,
    /// The supports' layers.
    pub supports: usize,
}

impl std::fmt::Display for MismatchedSubLayers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} model cuts do not make {} layers of {} cuts each",
            self.models, self.supports, self.sub
        )
    }
}

impl std::error::Error for MismatchedSubLayers {}

impl ZLayers {
    /// The models cut `sub` times in each of `layers` layers, from the
    /// bottom of each slab up, and the supports cut once in each (`None`
    /// without supports).
    pub fn new(
        sub: usize,
        layers: usize,
        models: ContourStack,
        supports: Option<ContourStack>,
    ) -> Result<Self, MismatchedSubLayers> {
        let mismatch = || MismatchedSubLayers {
            sub,
            models: models.layers().len(),
            supports: layers,
        };
        if sub < 2
            || models.layers().len() != sub * layers
            || supports
                .as_ref()
                .is_some_and(|stack| stack.layers().len() != layers)
        {
            return Err(mismatch());
        }
        Ok(Self {
            sub,
            models,
            supports,
        })
    }

    /// The cuts inside each layer.
    pub fn sub(&self) -> usize {
        self.sub
    }

    /// Layer `index` as the printer file has it: `base`, the layer cut at
    /// its middle, with the grey of the models' cuts where a model's
    /// surface faces up; supports stay whole over it. `None` when no model
    /// is cut in that layer, and `base` stands as it is.
    pub(crate) fn compose(
        &self,
        index: usize,
        base: &[RleRun],
        pixel_map: &PixelMap,
        raster: &RasterSetup,
    ) -> Option<Vec<RleRun>> {
        let cuts = self
            .models
            .layers()
            .get(index * self.sub..(index + 1) * self.sub)?;
        if cuts.iter().all(|layer| layer.polygons().is_empty()) {
            return None;
        }
        let pixels = |layer| {
            rasterize_layer(layer, pixel_map, raster.aa(), raster.min_alpha_pct())
                .runs()
                .to_vec()
        };
        let models: Vec<Vec<RleRun>> = cuts.iter().map(pixels).collect();
        let supports = self
            .supports
            .as_ref()
            .and_then(|stack| stack.layers().get(index))
            .filter(|layer| !layer.polygons().is_empty())
            .map(pixels);
        Some(compose_runs(base, supports.as_deref(), &models))
    }
}

/// One pixel: `base` as the layer cut at its middle has it, `support` the
/// supports there, `cuts` the models from the bottom of the slab up.
fn pixel(base: u8, support: u8, cuts: &[u8]) -> u8 {
    let (Some(&bottom), Some(&top)) = (cuts.first(), cuts.last()) else {
        return base;
    };
    let faces_up = bottom > top && cuts.windows(2).all(|pair| pair[0] >= pair[1]);
    if !faces_up {
        return base;
    }
    let sum: u32 = cuts.iter().map(|&grey| u32::from(grey)).sum();
    let count = cuts.len() as u32;
    let grey = ((sum + count / 2) / count) as u8;
    grey.max(support)
}

/// A run list read a stretch at a time.
struct Cursor<'a> {
    runs: &'a [RleRun],
    at: usize,
    left: u32,
}

impl<'a> Cursor<'a> {
    fn new(runs: &'a [RleRun]) -> Self {
        let mut cursor = Self {
            runs,
            at: 0,
            left: 0,
        };
        cursor.settle();
        cursor
    }

    /// Moves past runs of no length.
    fn settle(&mut self) {
        while self.left == 0 && self.at < self.runs.len() {
            self.left = self.runs[self.at].length;
            if self.left == 0 {
                self.at += 1;
            }
        }
    }

    /// The value here, dark past the end.
    fn value(&self) -> u8 {
        self.runs.get(self.at).map_or(0, |run| run.value)
    }

    /// How many pixels are left in this run; past the end, as many as asked.
    fn left(&self) -> u32 {
        if self.at < self.runs.len() {
            self.left
        } else {
            u32::MAX
        }
    }

    fn advance(&mut self, by: u32) {
        if self.at >= self.runs.len() {
            return;
        }
        self.left -= by;
        if self.left == 0 {
            self.at += 1;
            self.settle();
        }
    }
}

/// The pixels of `base` with the models' grey where their surface faces
/// up, as [`pixel`] takes each one, as long as `base`.
fn compose_runs(
    base: &[RleRun],
    supports: Option<&[RleRun]>,
    models: &[Vec<RleRun>],
) -> Vec<RleRun> {
    let mut base_at = Cursor::new(base);
    let mut support_at = supports.map(Cursor::new);
    let mut cuts: Vec<Cursor> = models.iter().map(|runs| Cursor::new(runs)).collect();
    let mut values = vec![0u8; cuts.len()];
    let mut out: Vec<RleRun> = Vec::with_capacity(base.len());
    while base_at.at < base.len() {
        let mut step = base_at.left();
        if let Some(cursor) = &support_at {
            step = step.min(cursor.left());
        }
        for cursor in &cuts {
            step = step.min(cursor.left());
        }
        for (value, cursor) in values.iter_mut().zip(&cuts) {
            *value = cursor.value();
        }
        let support = support_at.as_ref().map_or(0, Cursor::value);
        let value = pixel(base_at.value(), support, &values);
        match out.last_mut() {
            Some(last) if last.value == value && last.length <= u32::MAX - step => {
                last.length += step;
            }
            _ => out.push(RleRun {
                value,
                length: step,
            }),
        }
        base_at.advance(step);
        if let Some(cursor) = &mut support_at {
            cursor.advance(step);
        }
        for cursor in &mut cuts {
            cursor.advance(step);
        }
    }
    out
}

/// A [`ZLayers`] a [`RasterSetup`] carries, the same one when shared.
#[derive(Clone, Debug)]
pub(crate) struct SharedZLayers(pub(crate) Arc<ZLayers>);

impl PartialEq for SharedZLayers {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(values: &[(u8, u32)]) -> Vec<RleRun> {
        values
            .iter()
            .map(|&(value, length)| RleRun { value, length })
            .collect()
    }

    fn pixels(runs: &[RleRun]) -> Vec<u8> {
        runs.iter()
            .flat_map(|run| std::iter::repeat_n(run.value, run.length as usize))
            .collect()
    }

    #[test]
    fn a_surface_facing_up_takes_the_share_of_the_layer_it_fills() {
        // Lit in the bottom half of the slab, dark above: half a layer.
        assert_eq!(pixel(255, 0, &[255, 255, 0, 0]), 128);
        assert_eq!(pixel(0, 0, &[255, 0, 0, 0]), 64);
        assert_eq!(pixel(255, 0, &[255, 255, 255, 0]), 191);
    }

    #[test]
    fn a_surface_facing_down_and_a_wall_keep_the_layer_as_it_was_cut() {
        // Dark at the bottom, lit above: an overhang starting.
        assert_eq!(pixel(255, 0, &[0, 0, 255, 255]), 255);
        assert_eq!(pixel(0, 0, &[0, 0, 0, 255]), 0);
        // The same all the way up: a wall, solid or empty.
        assert_eq!(pixel(255, 0, &[255, 255, 255, 255]), 255);
        assert_eq!(pixel(128, 0, &[128, 128, 128, 128]), 128);
        // Lit, dark, lit: neither.
        assert_eq!(pixel(255, 0, &[255, 0, 255, 0]), 255);
    }

    #[test]
    fn a_support_stays_whole_over_a_model_facing_up() {
        assert_eq!(pixel(255, 255, &[255, 0, 0, 0]), 255);
    }

    #[test]
    fn runs_compose_pixel_by_pixel_whatever_their_breaks() {
        // The base has the support too: every leaf is in it.
        let base = runs(&[(0, 2), (255, 6), (0, 1), (255, 1)]);
        let supports = runs(&[(0, 9), (255, 1)]);
        let models = vec![
            runs(&[(0, 2), (255, 6), (0, 2)]),
            runs(&[(0, 3), (255, 4), (0, 3)]),
            runs(&[(0, 4), (255, 2), (0, 4)]),
            runs(&[(0, 4), (255, 1), (0, 0), (255, 1), (0, 4)]),
        ];
        let out = compose_runs(&base, Some(&supports), &models);
        let want: Vec<u8> = (0..10)
            .map(|x| {
                let cuts: Vec<u8> = models.iter().map(|m| pixels(m)[x]).collect();
                pixel(pixels(&base)[x], pixels(&supports)[x], &cuts)
            })
            .collect();
        assert_eq!(pixels(&out), want);
        assert_eq!(pixels(&out), vec![0, 0, 64, 128, 255, 255, 128, 64, 0, 255]);
        assert!(out.windows(2).all(|pair| pair[0].value != pair[1].value));
    }
}
