/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! Millimetre-to-pixel projection for the raster tier.
//!
//! [`PixelMap`] derives the per-axis mm-to-pixel ratios from the
//! plate's XY extents and a [`PixelResolution`], and applies the
//! per-axis [`Mirror`] flags so downstream scanline fill code can
//! ignore raster orientation.
//!
//! Frame conventions:
//!
//! - Input points are printer-frame millimetres: XY centred on the
//!   plate origin. Mm `(0, 0)` (the plate centre) projects to the
//!   raster centre; the plate's minimum corner
//!   `(-plate_x/2, -plate_y/2)` projects to pixel `(0, 0)` and its
//!   maximum corner to pixel
//!   `(pixel_resolution.x(), pixel_resolution.y())`.
//! - Pixel coordinates are subpixel `f64`, not integer indices.
//!   Integer rounding is the scanline fill's job; keeping subpixel
//!   precision through this layer lets analytic-coverage AA read
//!   fractional positions without re-projecting.

use crate::geom2d::Point2D;
use crate::profile::{Mirror, PixelResolution, PositiveFiniteMm};

/// Mapping from millimetres in the build-plate frame to subpixel
/// coordinates in raster space. The projection needs only the
/// plate's XY extents; the machine's Z height plays no part in it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PixelMap {
    plate_x: PositiveFiniteMm,
    plate_y: PositiveFiniteMm,
    pixel_resolution: PixelResolution,
    mirror: Mirror,
    rotated_ccw90: bool,
    scale_x: f64,
    offset_x: f64,
    scale_y: f64,
    offset_y: f64,
}

impl PixelMap {
    /// Assemble a [`PixelMap`] from its already-validated components.
    /// Infallible: the plate extents and the pixel resolution are
    /// checked by their own constructors.
    #[inline]
    pub fn new(
        plate_x: PositiveFiniteMm,
        plate_y: PositiveFiniteMm,
        pixel_resolution: PixelResolution,
        mirror: Mirror,
    ) -> Self {
        let res_x = f64::from(pixel_resolution.x());
        let res_y = f64::from(pixel_resolution.y());
        let raw_scale_x = res_x / plate_x.value();
        let raw_scale_y = res_y / plate_y.value();
        Self {
            plate_x,
            plate_y,
            pixel_resolution,
            mirror,
            rotated_ccw90: false,
            scale_x: if mirror.x { -raw_scale_x } else { raw_scale_x },
            offset_x: 0.5 * res_x,
            scale_y: if mirror.y { -raw_scale_y } else { raw_scale_y },
            offset_y: 0.5 * res_y,
        }
    }

    /// Return a projection whose raster space is turned a quarter turn
    /// counter-clockwise: `(px, py) -> (py, res_x - px)`, with swapped
    /// pixel dimensions `(res_y, res_x)`.
    #[inline]
    #[must_use]
    pub fn rotated_ccw90(&self) -> Self {
        let pixel_resolution =
            PixelResolution::new(self.pixel_resolution.y(), self.pixel_resolution.x())
                .expect("swapping non-zero pixel dimensions keeps both non-zero");
        Self {
            plate_x: self.plate_x,
            plate_y: self.plate_y,
            pixel_resolution,
            mirror: self.mirror,
            rotated_ccw90: !self.rotated_ccw90,
            scale_x: self.scale_y,
            offset_x: self.offset_y,
            scale_y: -self.scale_x,
            offset_y: self.offset_x,
        }
    }

    #[inline]
    pub fn plate_x(&self) -> PositiveFiniteMm {
        self.plate_x
    }

    #[inline]
    pub fn plate_y(&self) -> PositiveFiniteMm {
        self.plate_y
    }

    #[inline]
    pub fn pixel_resolution(&self) -> &PixelResolution {
        &self.pixel_resolution
    }

    #[inline]
    pub fn mirror(&self) -> Mirror {
        self.mirror
    }

    /// Project a 2D point in printer-frame millimetres (XY centred
    /// on the plate origin) to subpixel raster coordinates. With the
    /// corresponding mirror flag set, the projected axis is
    /// reflected across the centre of the raster; in printer-frame
    /// terms that reflection is the same as negating the coordinate
    /// before projecting.
    #[inline]
    pub fn mm_to_pixel(&self, point: Point2D) -> (f64, f64) {
        if self.rotated_ccw90 {
            (
                self.scale_x.mul_add(point.y, self.offset_x),
                self.scale_y.mul_add(point.x, self.offset_y),
            )
        } else {
            (
                self.scale_x.mul_add(point.x, self.offset_x),
                self.scale_y.mul_add(point.y, self.offset_y),
            )
        }
    }
}

#[cfg(test)]
mod pixel_map_tests {
    use super::*;

    fn p(x: f64, y: f64) -> Point2D {
        Point2D::new(x, y)
    }

    fn mm(v: f64) -> PositiveFiniteMm {
        PositiveFiniteMm::new(v).unwrap()
    }

    fn unmirrored_pixel_map(bx: f64, by: f64, res_x: u32, res_y: u32) -> PixelMap {
        PixelMap::new(
            mm(bx),
            mm(by),
            PixelResolution::new(res_x, res_y).unwrap(),
            Mirror::default(),
        )
    }

    #[test]
    fn plate_centre_maps_to_raster_centre_without_mirror() {
        let pm = unmirrored_pixel_map(60.0, 60.0, 1920, 1080);
        assert_eq!(pm.mm_to_pixel(p(0.0, 0.0)), (960.0, 540.0));
    }

    #[test]
    fn envelope_min_corner_maps_to_pixel_origin_without_mirror() {
        let pm = unmirrored_pixel_map(60.0, 60.0, 1920, 1080);
        assert_eq!(pm.mm_to_pixel(p(-30.0, -30.0)), (0.0, 0.0));
    }

    #[test]
    fn envelope_max_corner_maps_to_pixel_resolution_without_mirror() {
        let pm = unmirrored_pixel_map(60.0, 60.0, 1920, 1080);
        assert_eq!(pm.mm_to_pixel(p(30.0, 30.0)), (1920.0, 1080.0));
    }

    #[test]
    fn axes_are_independent() {
        let pm = unmirrored_pixel_map(60.0, 40.0, 600, 400);
        // -20 mm along X with build = 60 mm and res = 600 px -> 100 px.
        // +10 mm along Y with build = 40 mm and res = 400 px -> 300 px.
        assert_eq!(pm.mm_to_pixel(p(-20.0, 10.0)), (100.0, 300.0));
    }

    #[test]
    fn subpixel_input_yields_subpixel_output() {
        let pm = unmirrored_pixel_map(2.0, 2.0, 200, 200);
        let (px, py) = pm.mm_to_pixel(p(-0.877, 0.876));
        // (-0.877 + 1) mm * 100 px/mm = 12.3 px;
        // (0.876 + 1) mm * 100 px/mm = 187.6 px.
        assert!((px - 12.3).abs() < 1e-12);
        assert!((py - 187.6).abs() < 1e-12);
    }

    #[test]
    fn mirror_x_reflects_min_corner_to_right_edge() {
        let pm = PixelMap::new(
            mm(60.0),
            mm(60.0),
            PixelResolution::new(1920, 1080).unwrap(),
            Mirror { x: true, y: false },
        );
        assert_eq!(pm.mm_to_pixel(p(-30.0, -30.0)), (1920.0, 0.0));
        assert_eq!(pm.mm_to_pixel(p(30.0, 30.0)), (0.0, 1080.0));
    }

    #[test]
    fn mirror_y_reflects_min_corner_to_top_edge() {
        let pm = PixelMap::new(
            mm(60.0),
            mm(60.0),
            PixelResolution::new(1920, 1080).unwrap(),
            Mirror { x: false, y: true },
        );
        assert_eq!(pm.mm_to_pixel(p(-30.0, -30.0)), (0.0, 1080.0));
        assert_eq!(pm.mm_to_pixel(p(30.0, 30.0)), (1920.0, 0.0));
    }

    #[test]
    fn mirror_both_reflects_to_opposite_corner() {
        let pm = PixelMap::new(
            mm(60.0),
            mm(60.0),
            PixelResolution::new(1920, 1080).unwrap(),
            Mirror { x: true, y: true },
        );
        assert_eq!(pm.mm_to_pixel(p(-30.0, -30.0)), (1920.0, 1080.0));
        assert_eq!(pm.mm_to_pixel(p(30.0, 30.0)), (0.0, 0.0));
    }

    #[test]
    fn mirror_preserves_plate_centre() {
        let pm = PixelMap::new(
            mm(60.0),
            mm(40.0),
            PixelResolution::new(600, 400).unwrap(),
            Mirror { x: true, y: true },
        );
        assert_eq!(pm.mm_to_pixel(p(0.0, 0.0)), (300.0, 200.0));
    }

    #[test]
    fn mirror_equals_negating_the_printer_coordinate() {
        let plain = unmirrored_pixel_map(60.0, 40.0, 600, 400);
        let mirrored = PixelMap::new(
            mm(60.0),
            mm(40.0),
            PixelResolution::new(600, 400).unwrap(),
            Mirror { x: true, y: true },
        );
        assert_eq!(
            mirrored.mm_to_pixel(p(12.5, -7.25)),
            plain.mm_to_pixel(p(-12.5, 7.25)),
        );
    }

    #[test]
    fn accessors_round_trip_construction_inputs() {
        let plate_x = mm(60.0);
        let plate_y = mm(40.0);
        let res = PixelResolution::new(600, 400).unwrap();
        let mirror = Mirror { x: true, y: false };
        let pm = PixelMap::new(plate_x, plate_y, res, mirror);
        assert_eq!(pm.plate_x(), plate_x);
        assert_eq!(pm.plate_y(), plate_y);
        assert_eq!(pm.pixel_resolution(), &res);
        assert_eq!(pm.mirror(), mirror);
    }
}
