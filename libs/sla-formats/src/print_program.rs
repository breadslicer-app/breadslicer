/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! What a printer file asks the machine to do, layer by layer.
//!
//! GOO and CTB both store a full copy of the exposure, motion and
//! light settings on every layer.

use sc_print_primitives::{
    LightPwm, MassG, NonEmptyString, NonNegativeFiniteSec, PositiveFiniteMm,
    PositiveFiniteMmPerMin, PositiveFiniteSec, VolumeMm3,
};

use crate::raster_setup::RasterSetup;

/// When a file was written, in the 2 shapes these containers store.
///
/// GOO keeps a free-form string it never parses; CTB keeps seconds
/// since the unix epoch, which its machine's browser sorts by. Both
/// describe the same moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreationTime {
    pub rendered: NonEmptyString,
    pub unix_sec: u64,
}

/// One stage of build-platform travel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MotionStage {
    pub distance_mm: PositiveFiniteMm,
    pub speed_mm_min: PositiveFiniteMmPerMin,
}

/// One layer's machine record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerProgram {
    /// Top of this layer's slab, measured from the plate.
    pub slab_top_mm: PositiveFiniteMm,
    pub exposure_sec: PositiveFiniteSec,
    /// Pause after the platform returns, before the light comes on.
    pub wait_before_cure_sec: NonNegativeFiniteSec,
    /// Pause after the light goes off, before the lift starts.
    pub wait_after_cure_sec: NonNegativeFiniteSec,
    /// Pause at the top of the lift.
    pub wait_after_lift_sec: NonNegativeFiniteSec,
    /// Absent when the platform stays put after the layer: a printer with a
    /// tilting vat peels by tilting it, and a lift on top of that would only
    /// add time.
    pub lift: Option<MotionStage>,
    /// Absent along with `lift`.
    pub retract: Option<MotionStage>,
    /// Present only on machines that split the travel in two.
    pub second_lift: Option<MotionStage>,
    /// Present only on machines that split the travel in two.
    pub second_retract: Option<MotionStage>,
    pub light_pwm: LightPwm,
}

/// Everything a printer file records apart from the layer images.
#[derive(Clone, Debug, PartialEq)]
pub struct PrintProgram {
    pub raster: RasterSetup,
    pub machine_name: NonEmptyString,
    pub material_name: NonEmptyString,
    pub layers: Vec<LayerProgram>,
    /// Nominal slab thickness. The first slab may be thicker.
    pub layer_height_mm: PositiveFiniteMm,
    pub bottom_layer_count: u32,
    /// How many layers step from the bottom exposure to the normal
    /// one. The steps themselves are in the layer records.
    pub transition_layer_count: u32,
    /// Material the whole plate encloses. These formats carry it for
    /// the machine's own display; nothing the machine does depends on
    /// it.
    pub volume_mm3: VolumeMm3,
    /// What that material weighs once cured, likewise for display.
    pub mass_g: MassG,
    /// How long the whole print is expected to take, likewise for
    /// display.
    pub print_time_sec: NonNegativeFiniteSec,
    pub created_at: CreationTime,
    pub slicer_version: &'static str,
}

impl PrintProgram {
    /// How many layers the file opens with to mix the resin (#692): at the
    /// first layer's height, before it, each dark but for a placeholder
    /// pixel. They count among [`Self::bottom_layer_count`].
    pub fn mixing_layer_count(&self) -> usize {
        self.raster.lead_layers().min(self.layers.len())
    }

    /// The layers that print: the ones after those that mix the resin.
    pub fn printed_layers(&self) -> &[LayerProgram] {
        &self.layers[self.mixing_layer_count()..]
    }

    /// Whether a printed layer above the first is not
    /// [`Self::layer_height_mm`] high, to a tenth of a micrometre (#60).
    /// The layers that mix the resin repeat the first layer's height and
    /// do not count (#692).
    pub fn varies_layer_height(&self) -> bool {
        let nominal = self.layer_height_mm.value();
        self.printed_layers().windows(2).any(|pair| {
            ((pair[1].slab_top_mm.value() - pair[0].slab_top_mm.value()) - nominal).abs() > 1e-4
        })
    }
}
