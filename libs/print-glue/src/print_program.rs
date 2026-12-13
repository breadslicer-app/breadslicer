/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! Projection from a resolved print configuration to the program a printer file
//! hands the machine.

use std::fmt;

use chrono::Local;
use sc_print_primitives::{
    LightPwm, MassOutOfRange, NegativeDuration, NonEmptyString, NonNegativeFiniteSec,
    PositiveFiniteMm, PositiveFiniteMmPerMin, PositiveFiniteSec, VolumeMm3, VolumeOutOfRange,
};
use sc_print_profiles::{MaterialResolved, PrinterCapabilities, ResolvedPrintConfig};
use sc_sl1cer::profile::SliceProfile;
use sc_sla_formats::{CreationTime, LayerProgram, MotionStage, PrintProgram, RasterSetup};

const SEC_PER_MIN: f64 = 60.0;

/// Returned when a schedule places a layer's slab top outside the range a
/// length can hold.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlabTopOutOfRange {
    /// Position of the offending layer in the schedule.
    pub layer_index: u32,
    /// The offending slab top.
    pub z_mm: f64,
}

impl fmt::Display for SlabTopOutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "layer {} sits at z = {} mm, which is not a positive finite height",
            self.layer_index, self.z_mm,
        )
    }
}

impl std::error::Error for SlabTopOutOfRange {}

/// Why a scene and its resolved configuration yield no print program.
#[derive(Clone, Debug, PartialEq)]
pub enum UnprojectablePrint {
    /// A scheduled layer has no representable height.
    SlabTop(SlabTopOutOfRange),
    /// The resin the layers cure is not a volume.
    Volume(VolumeOutOfRange),
    /// That volume at the resin's density is not a mass.
    Mass(MassOutOfRange),
    /// The schedule, once the printer's calibration is applied, is not a
    /// duration.
    PrintTime(NegativeDuration),
}

impl fmt::Display for UnprojectablePrint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SlabTop(err) => err.fmt(f),
            Self::Volume(err) => err.fmt(f),
            Self::Mass(err) => err.fmt(f),
            Self::PrintTime(err) => write!(f, "the print takes no expressible time: {err}"),
        }
    }
}

impl std::error::Error for UnprojectablePrint {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SlabTop(err) => Some(err),
            Self::Volume(err) => Some(err),
            Self::Mass(err) => Some(err),
            Self::PrintTime(err) => Some(err),
        }
    }
}

/// Build the [`PrintProgram`] for a scene under a resolved configuration, 1
/// record per layer of `profile`'s schedule.
///
/// `profile` must be the one the contours were sliced under, and `volume_mm3`
/// the resin its layers cure ([`crate::PlateContours::lit_volume_mm3`]): what
/// the machine lights, parts that overlap counted once (#434). The reported
/// weight is that volume at the resin's cured density, which is what the
/// print's resin weighs rather than what pouring it costs. The reported duration is what the layer
/// schedule adds up to under the printer's own time calibration.
///
/// # Errors
///
/// [`UnprojectablePrint`] when a scheduled layer has no representable height,
/// when the volume is not one, or when the calibrated schedule
/// overflows a duration.
pub(crate) fn project_to_print_program(
    volume_mm3: f64,
    config: &ResolvedPrintConfig,
    profile: &SliceProfile,
    created_at: CreationTime,
    slicer_version: &'static str,
) -> Result<PrintProgram, UnprojectablePrint> {
    let material = &config.material_resolved;
    let transition_count = material.transition_layer_count;
    let schedule = profile.layer_schedule();
    // A uniform schedule exposes every layer as the resin says; a variable
    // one scales each layer above the bottom ones to its height (#60).
    let heights: Vec<f64> = if schedule.is_uniform() {
        Vec::new()
    } else {
        schedule.iter_slab_heights().collect()
    };

    let layers = (0u32..)
        .zip(schedule.iter_slab_tops())
        .map(|(layer_index, slab_top)| {
            let slab_top_mm = PositiveFiniteMm::new(slab_top).map_err(|_| {
                UnprojectablePrint::SlabTop(SlabTopOutOfRange {
                    layer_index,
                    z_mm: slab_top,
                })
            })?;
            let waits = waits_for(layer_index, material);
            let motion = motion_for(layer_index, material, &config.printer.capabilities);
            let exposure_sec = exposure_for(layer_index, transition_count, material);
            let exposure_sec = match heights.get(layer_index as usize) {
                Some(&height) if layer_index >= material.bottom_layer_count => {
                    exposure_for_height(exposure_sec, height, material.layer_height_mm.value())
                }
                _ => exposure_sec,
            };
            Ok(LayerProgram {
                slab_top_mm,
                exposure_sec,
                wait_before_cure_sec: waits.before_cure_sec,
                wait_after_cure_sec: waits.after_cure_sec,
                wait_after_lift_sec: waits.after_lift_sec,
                lift: motion.lift,
                retract: motion.retract,
                second_lift: motion.second_lift,
                second_retract: motion.second_retract,
                light_pwm: light_pwm_for(layer_index, material),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let volume_mm3 = VolumeMm3::new(volume_mm3).map_err(UnprojectablePrint::Volume)?;
    let mass_g = material
        .cured_density_g_per_cm3
        .mass_of(volume_mm3)
        .map_err(UnprojectablePrint::Mass)?;
    let corrected = config
        .printer
        .time_calibration
        .corrected_sec(schedule_duration_sec(&layers), layers.len());
    let print_time_sec =
        NonNegativeFiniteSec::new(corrected).map_err(UnprojectablePrint::PrintTime)?;

    Ok(PrintProgram {
        raster: RasterSetup::from_profile(profile)
            .with_panel_rotation(config.printer.hardware.panel_rotation()),
        machine_name: config.printer.identity.name.clone(),
        material_name: material.identity.name.clone(),
        layers,
        layer_height_mm: material.layer_height_mm,
        bottom_layer_count: material.bottom_layer_count,
        transition_layer_count: transition_count,
        volume_mm3,
        mass_g,
        print_time_sec,
        created_at,
        slicer_version,
    })
}

/// How the build plate mixes the resin before the first layer (#692): settled
/// pigment and fillers lifted off the vat's floor, inside the print file
/// itself. Each stroke is a layer of its own at the first layer's height, so
/// the model starts where it would without them: the plate rises
/// `stroke_mm` and comes back, `strokes` times, then once more slowly so it
/// drips and the surface settles before the first layer.
///
/// A few long strokes that take the plate out of the resin, not many short
/// ones: at these speeds the resin flows like syrup, and what goes down and
/// back up the same way mostly puts it back where it was. Leaving the resin
/// and dripping back is what stirs it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResinMix {
    /// The strokes before the slow one.
    pub strokes: u32,
    /// How far each stroke lifts the plate from the first layer's height.
    pub stroke: PositiveFiniteMm,
    /// The speed of each stroke, up and down: near the film, no faster than
    /// the machine's own bottom layers move the whole plate.
    pub speed: PositiveFiniteMmPerMin,
    /// The slow last stroke's lift.
    pub drain_speed: PositiveFiniteMmPerMin,
}

impl ResinMix {
    /// The mixing proposed for the first prints (#692): 6 strokes of 30 mm at
    /// 2 mm/s, then one at 0.5 mm/s, about 4.5 minutes.
    pub fn proposed() -> Self {
        let speed =
            |mm_s: f64| PositiveFiniteMmPerMin::new(mm_s * SEC_PER_MIN).expect("a positive speed");
        Self {
            strokes: 6,
            stroke: PositiveFiniteMm::new(30.0).expect("a positive length"),
            speed: speed(2.0),
            drain_speed: speed(0.5),
        }
    }

    /// The layers the mixing takes: one per stroke and the slow one.
    pub fn layer_count(&self) -> usize {
        self.strokes as usize + 1
    }
}

/// The light on a layer that mixes the resin, on its one placeholder pixel at
/// half grey: well under what cures resin, and on a pixel the first layer
/// cures anyway (#692). Not 0.01 s, in case a firmware rounds a time that
/// short away.
const MIX_EXPOSURE_SEC: f64 = 0.1;

/// `program` opening with the layers of `mix` (#692): at the first layer's
/// height, before it, among the bottom layers so the real ones keep their
/// settings. Their images are dark but for a placeholder pixel
/// ([`sc_sla_formats::RasterSetup::lead_layers`]), and the print time counts
/// them under the printer's `calibration`. A program without layers stays
/// as it is.
pub(crate) fn with_resin_mix(
    mut program: PrintProgram,
    mix: ResinMix,
    calibration: &sc_print_profiles::PrinterTimeCalibration,
) -> PrintProgram {
    let Some(first) = program.printed_layers().first().copied() else {
        return program;
    };
    let exposure_sec = PositiveFiniteSec::new(MIX_EXPOSURE_SEC).expect("a positive time");
    let stroke = |speed| {
        Some(MotionStage {
            distance_mm: mix.stroke,
            speed_mm_min: speed,
        })
    };
    let mixing = (0..mix.layer_count()).map(|index| LayerProgram {
        slab_top_mm: first.slab_top_mm,
        exposure_sec,
        wait_before_cure_sec: NonNegativeFiniteSec::ZERO,
        wait_after_cure_sec: NonNegativeFiniteSec::ZERO,
        wait_after_lift_sec: NonNegativeFiniteSec::ZERO,
        lift: stroke(if index + 1 < mix.layer_count() {
            mix.speed
        } else {
            mix.drain_speed
        }),
        retract: stroke(mix.speed),
        second_lift: None,
        second_retract: None,
        light_pwm: first.light_pwm,
    });
    // A program that mixes already gets this mixing in place of its own.
    let had = u32::try_from(program.mixing_layer_count()).unwrap_or(u32::MAX);
    let printed = program.printed_layers().to_vec();
    let lead = mix.layer_count();
    let ours = u32::try_from(printed.len()).unwrap_or(u32::MAX);
    program.layers = mixing.chain(printed).collect();
    program.bottom_layer_count = program
        .bottom_layer_count
        .saturating_sub(had)
        .min(ours)
        .saturating_add(u32::try_from(lead).unwrap_or(u32::MAX));
    program.raster = program.raster.clone().with_lead_layers(lead);
    let corrected =
        calibration.corrected_sec(schedule_duration_sec(&program.layers), program.layers.len());
    if let Ok(time) = NonNegativeFiniteSec::new(corrected) {
        program.print_time_sec = time;
    }
    program
}

/// Add up what the layer records ask for: light, pauses and travel, second
/// stages included.
///
/// A real machine takes longer, spending time on ramps and per-layer overhead
/// that no record carries. The printer's time calibration is what adds those
/// back.
fn schedule_duration_sec(layers: &[LayerProgram]) -> f64 {
    layers.iter().map(layer_duration_sec).sum()
}

fn layer_duration_sec(layer: &LayerProgram) -> f64 {
    let travel: f64 = [
        layer.lift,
        layer.retract,
        layer.second_lift,
        layer.second_retract,
    ]
    .into_iter()
    .flatten()
    .map(travel_duration_sec)
    .sum();

    // A layer that does not lift is peeled by the vat tilting, which takes
    // about as long whatever the layer.
    let tilt = if layer.lift.is_none() {
        TILT_CYCLE_SEC
    } else {
        0.0
    };

    layer.exposure_sec.value()
        + layer.wait_before_cure_sec.value()
        + layer.wait_after_cure_sec.value()
        + layer.wait_after_lift_sec.value()
        + travel
        + tilt
}

/// How long each layer of `program` takes, in seconds: what its record asks
/// for, scaled so the layers add up to the print time the program reports,
/// the printer's time calibration included (#94).
pub fn layer_times_sec(program: &PrintProgram) -> Vec<f64> {
    let raw: Vec<f64> = program.layers.iter().map(layer_duration_sec).collect();
    let total: f64 = raw.iter().sum();
    let reported = program.print_time_sec.value();
    let scale = if total > 0.0 { reported / total } else { 0.0 };
    raw.into_iter().map(|sec| sec * scale).collect()
}

/// The speed each layer of `program` peels at: its first lift's, in mm/min,
/// `None` for a layer the vat tilts off instead (#240).
pub fn layer_lift_speeds_mm_min(program: &PrintProgram) -> Vec<Option<f64>> {
    program
        .layers
        .iter()
        .map(|layer| layer.lift.map(|stage| stage.speed_mm_min.value()))
        .collect()
}

/// How long one tilt of the vat takes, out and back. Read from a file written
/// for a Mars 5 Ultra: its print time less its layers' light, pauses and
/// bottom travel, over the layers that tilt (0.80 s).
const TILT_CYCLE_SEC: f64 = 0.8;

/// Compute the time 1 stage of platform travel takes, from the per-minute speed
/// these files record.
fn travel_duration_sec(stage: MotionStage) -> f64 {
    stage.distance_mm.value() / stage.speed_mm_min.value() * SEC_PER_MIN
}

/// Take the current local time as a printer file's creation time.
///
/// A clock set before the unix epoch yields 0 seconds, which is what the oldest
/// real files carry anyway.
pub(crate) fn creation_time_now() -> CreationTime {
    let now = Local::now();
    let rendered = now.format("%Y-%m-%d %H:%M:%S").to_string();
    CreationTime {
        rendered: NonEmptyString::new(&rendered).expect("a formatted timestamp is never empty"),
        unix_sec: u64::try_from(now.timestamp()).unwrap_or_default(),
    }
}

/// The 3 pauses 1 layer's record carries.
#[derive(Clone, Copy, Debug)]
struct LayerWaits {
    before_cure_sec: NonNegativeFiniteSec,
    after_cure_sec: NonNegativeFiniteSec,
    after_lift_sec: NonNegativeFiniteSec,
}

/// Pick 1 layer's pauses: the bottom layers hold the bottom waits and every
/// other layer the normal ones. The transition band takes the normal waits,
/// because only the exposure changes across it.
fn waits_for(layer_index: u32, material: &MaterialResolved) -> LayerWaits {
    if layer_index < material.bottom_layer_count {
        LayerWaits {
            before_cure_sec: material.bottom_wait_before_cure_sec,
            after_cure_sec: material.bottom_wait_after_cure_sec,
            after_lift_sec: material.bottom_wait_after_lift_sec,
        }
    } else {
        LayerWaits {
            before_cure_sec: material.wait_before_cure_sec,
            after_cure_sec: material.wait_after_cure_sec,
            after_lift_sec: material.wait_after_lift_sec,
        }
    }
}

/// The platform travel 1 layer's record carries.
#[derive(Clone, Copy, Debug)]
struct LayerMotion {
    lift: Option<MotionStage>,
    retract: Option<MotionStage>,
    second_lift: Option<MotionStage>,
    second_retract: Option<MotionStage>,
}

/// Pick 1 layer's platform travel: the bottom layers hold the bottom distance
/// and speeds and every other layer the normal ones. The transition band takes
/// the normal travel, because only the exposure changes across it.
///
/// The platform returns the distance it rose. 1 stage returns it in a single
/// move; a split travel returns the 2 parts in reverse order, so the retract
/// carries the second lift's distance and the second retract carries the first
/// lift's.
///
/// On a printer with a tilting vat only the bottom layers lift: every other
/// layer is peeled by the tilt, and the platform just steps up by the layer
/// height, which the layer's own height carries. A printer whose bottom
/// layers tilt too (the Prusa SL1 and SL1S) lifts none.
fn motion_for(
    layer_index: u32,
    material: &MaterialResolved,
    capabilities: &PrinterCapabilities,
) -> LayerMotion {
    let bottom = layer_index < material.bottom_layer_count;
    if capabilities.tilting_vat && (!bottom || capabilities.tilts_bottom_layers) {
        return LayerMotion {
            lift: None,
            retract: None,
            second_lift: None,
            second_retract: None,
        };
    }
    let (distance_mm, lift_speed_mm_min, retract_speed_mm_min, second) = if bottom {
        (
            material.bottom_lift_distance_mm,
            material.bottom_lift_speed_mm_min,
            material.bottom_retract_speed_mm_min,
            material.bottom_second_travel,
        )
    } else {
        (
            material.lift_distance_mm,
            material.lift_speed_mm_min,
            material.retract_speed_mm_min,
            material.second_travel,
        )
    };
    let lift = MotionStage {
        distance_mm,
        speed_mm_min: lift_speed_mm_min,
    };
    let lift = Some(lift);
    let Some(second) = second else {
        return LayerMotion {
            lift,
            retract: Some(MotionStage {
                distance_mm,
                speed_mm_min: retract_speed_mm_min,
            }),
            second_lift: None,
            second_retract: None,
        };
    };
    // The platform covers the same 2 distances on the way down in reverse
    // order, so the first part of the return is the second lift's distance and
    // the last part is the first lift's. Each stage states its own return
    // speed; none is derived from a lift speed.
    LayerMotion {
        lift,
        retract: Some(MotionStage {
            distance_mm: second.lift_distance_mm,
            speed_mm_min: second.retract_speed_mm_min,
        }),
        second_lift: Some(MotionStage {
            distance_mm: second.lift_distance_mm,
            speed_mm_min: second.lift_speed_mm_min,
        }),
        second_retract: Some(MotionStage {
            distance_mm,
            speed_mm_min: retract_speed_mm_min,
        }),
    }
}

/// Pick the light PWM for the layer at `layer_index`: the bottom value for
/// bottom layers, the normal value for all other layers. The light PWM sets the
/// UV source's average power while the layer cures. Transition layers get the
/// normal value, because only their exposure ramps.
fn light_pwm_for(layer_index: u32, material: &MaterialResolved) -> LightPwm {
    if layer_index < material.bottom_layer_count {
        material.bottom_light_pwm
    } else {
        material.light_pwm
    }
}

/// How deep, in millimetres, one more e-fold of light cures in the vendors'
/// own tables: across 741 pairs of profiles of one resin on one printer,
/// 0.1 mm layers take a median 1.357 times the exposure of 0.05 mm ones,
/// and 0.025 mm layers 0.857 times; `exp(Δh / 0.164)` gives both (#60).
/// Jacobs' working curve has the same form, `E = Ec·exp(Cd/Dp)`.
const EXPOSURE_DEPTH_MM: f64 = 0.164;

/// `exposure` for a layer `height_mm` high, from the one the resin states
/// for layers `nominal_mm` high (#60).
fn exposure_for_height(
    exposure: PositiveFiniteSec,
    height_mm: f64,
    nominal_mm: f64,
) -> PositiveFiniteSec {
    let factor = ((height_mm - nominal_mm) / EXPOSURE_DEPTH_MM).exp();
    PositiveFiniteSec::new(exposure.value() * factor).unwrap_or(exposure)
}

/// Pick 1 layer's exposure: the bottom layers hold the bottom exposure, the
/// transition band steps from it towards the normal exposure, and every layer
/// after the band holds the normal exposure.
fn exposure_for(
    layer_index: u32,
    transition_count: u32,
    material: &MaterialResolved,
) -> PositiveFiniteSec {
    if layer_index < material.bottom_layer_count {
        return material.bottom_exposure_sec;
    }
    let band_end = material.bottom_layer_count.saturating_add(transition_count);
    if layer_index >= band_end {
        return material.normal_exposure_sec;
    }

    let step = f64::from(layer_index - material.bottom_layer_count) + 1.0;
    // Stepping over 1 more layer than the band holds keeps its last layer above
    // the normal exposure, which the layer after the band is the first to
    // carry.
    let steps = f64::from(transition_count) + 1.0;
    material
        .bottom_exposure_sec
        .interpolate_towards(material.normal_exposure_sec, step / steps)
}

#[cfg(test)]
mod schedule_tests {
    use sc_print_primitives::PositiveFiniteMmPerMin;

    use super::*;

    fn stage(distance_mm: f64, speed_mm_min: f64) -> MotionStage {
        MotionStage {
            distance_mm: PositiveFiniteMm::new(distance_mm).unwrap(),
            speed_mm_min: PositiveFiniteMmPerMin::new(speed_mm_min).unwrap(),
        }
    }

    /// Build a layer that costs 2.5 s of light, 4.1 s of pauses, a 5 mm lift at
    /// 120 mm/min and a 5 mm retract at 150 mm/min, so 2.5 s and 2 s of travel.
    fn layer() -> LayerProgram {
        LayerProgram {
            slab_top_mm: PositiveFiniteMm::new(0.05).unwrap(),
            exposure_sec: PositiveFiniteSec::new(2.5).unwrap(),
            wait_before_cure_sec: NonNegativeFiniteSec::new(0.4).unwrap(),
            wait_after_cure_sec: NonNegativeFiniteSec::new(1.2).unwrap(),
            wait_after_lift_sec: NonNegativeFiniteSec::new(2.5).unwrap(),
            lift: Some(stage(5.0, 120.0)),
            retract: Some(stage(5.0, 150.0)),
            second_lift: None,
            second_retract: None,
            light_pwm: LightPwm::FULL,
        }
    }

    const LAYER_SEC: f64 = 11.1;

    #[test]
    fn a_layer_costs_its_light_its_pauses_and_its_travel() {
        let total = schedule_duration_sec(&[layer()]);
        assert!((total - LAYER_SEC).abs() < 1e-9, "total: {total}");
    }

    #[test]
    fn every_layer_adds_to_the_schedule() {
        let total = schedule_duration_sec(&[layer(), layer(), layer()]);
        assert!((total - 3.0 * LAYER_SEC).abs() < 1e-9, "total: {total}");
    }

    #[test]
    fn a_split_travel_adds_both_of_its_stages() {
        let mut split = layer();
        split.second_lift = Some(stage(2.0, 60.0));
        split.second_retract = Some(stage(2.0, 40.0));

        // 2 mm at 60 mm/min takes 2 s, and at 40 mm/min 3 s.
        let total = schedule_duration_sec(&[split]);
        assert!((total - (LAYER_SEC + 5.0)).abs() < 1e-9, "total: {total}");
    }

    #[test]
    fn an_empty_schedule_takes_no_time() {
        assert_eq!(schedule_duration_sec(&[]), 0.0);
    }
}
