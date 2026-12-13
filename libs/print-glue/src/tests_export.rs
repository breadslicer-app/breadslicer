/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

use std::error::Error;

use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_fixtures::unit_cube_mesh;
use sc_print_primitives::{AaLevel, PositiveFiniteMm};
use sc_print_profiles::{
    EffectiveMaterial, MaterialProfile, PrinterProfile, ResolveError, ResolvedField,
    SceneOverrides, resolve_layer_height,
};
use sc_scene::Scene;
use sc_scene_fixtures::{leaves_as_roots, trio_as_roots};
use sc_sl1cer::CancelToken;
use sc_sl1cer::adaptive::AdaptiveLayers;
use sc_sl1cer::contour::{ContourLayer, ContourStack};
use sc_sl1cer::profile::LayerSchedule;
use sc_sla_formats::RasterSetup;

use super::export::{ExportJob, UnexportableSlice, prepare_export};
use super::fallback_report::fallbacks_used;
use super::print_program::{SlabTopOutOfRange, UnprojectablePrint, layer_times_sec};
use super::scale_compensation::SupportOwners;
use super::slice_plate::{PlateContours, SliceRun, SlicedPlate, SlicingParams, slice_plate};

const PRINTER_TOML: &str = r#"
[identity]
id = "elegoo-mars-5"
manufacturer = "ELEGOO"
family = "Mars"
name = "Mars 5"
profile_version = "1.0.0"

[hardware]
build_volume = { x_mm = 143.43, y_mm = 89.6, z_mm = 150.0 }
pixel_resolution = { x = 4098, y = 2560 }
pixel_size_microns = { x = 35.0, y = 35.0 }
mirror = { x = true, y = false }

[capabilities]
output_formats = [{ format = "goo", version = "v3.0" }]
supports_grayscale = true
two_stage_lift = false
transition_layers = 5
has_camera = false

[constraints]
z_step_mm = 0.01
light_intensity_mw_per_cm2 = 5.0
"#;

const MATERIAL_TOML: &str = r#"
[identity]
id = "testcorp-blu"
brand = "Siraya Tech"
family = "standard"
name = "Blu"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }

[per_printer."elegoo-mars-5"]
normal_exposure_sec = 2.5
bottom_exposure_sec = 30.0
bottom_layer_count = 8
lift_distance_mm = 5.0
lift_speed_mm_min = 120.0
retract_speed_mm_min = 150.0
"#;

/// The same resin with its calibration for this printer removed, which is what
/// every shipped resin looks like on a machine it was never measured on.
const UNCALIBRATED_MATERIAL_TOML: &str = r#"
[identity]
id = "testcorp-blu"
brand = "Siraya Tech"
family = "standard"
name = "Blu"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }
"#;

const SLICER_VERSION: &str = "0.0.12";

fn printer() -> PrinterProfile {
    toml_edit::de::from_str(PRINTER_TOML).expect("printer fixture parses")
}

fn material(toml: &str) -> EffectiveMaterial {
    let profile: MaterialProfile = toml_edit::de::from_str(toml).expect("material fixture parses");
    EffectiveMaterial::from(profile)
}

fn calibrated() -> EffectiveMaterial {
    material(MATERIAL_TOML)
}

fn mm(value: f64) -> PositiveFiniteMm {
    PositiveFiniteMm::new(value).expect("test lengths are positive finite")
}

fn resin_defaults() -> SlicingParams {
    SlicingParams {
        layer_height_request: None,
        first_layer_height: None,
        aa_level: AaLevel::Off,
        adaptive: None,
    }
}

/// Requests 0.25 mm layers, which the 0.01 mm Z step leaves as they are.
fn quarter_mm_layers() -> SlicingParams {
    SlicingParams {
        layer_height_request: Some(mm(0.25)),
        ..resin_defaults()
    }
}

fn slice(scene: &Scene, material: &EffectiveMaterial, params: &SlicingParams) -> SlicedPlate {
    match slice_plate(
        scene,
        &printer(),
        material,
        params,
        &SupportOwners::new(),
        &CancelToken::new(),
        |_| {},
    )
    .expect("the fixture scene slices")
    {
        SliceRun::Completed(plate) => plate,
        SliceRun::Cancelled => panic!("an uncancelled run cannot report Cancelled"),
    }
}

fn contours_of(scene: &Scene, params: &SlicingParams) -> PlateContours {
    slice(scene, &calibrated(), params)
        .merge()
        .expect("the leaves of 1 run merge")
}

fn export(
    contours: PlateContours,
    material: &EffectiveMaterial,
    overrides: &SceneOverrides,
) -> Result<ExportJob, UnexportableSlice> {
    prepare_export(
        contours,
        &printer(),
        material,
        overrides,
        AaLevel::Off,
        SLICER_VERSION,
    )
}

fn requesting(layer_height: f64) -> SceneOverrides {
    SceneOverrides {
        layer_height_mm: Some(mm(layer_height)),
        ..SceneOverrides::default()
    }
}

#[test]
fn contours_cut_at_a_requested_layer_height_export_under_the_same_request() {
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &quarter_mm_layers());

    let job = export(contours, &calibrated(), &requesting(0.25)).expect("the export prepares");

    assert_eq!(job.program.layer_height_mm, mm(0.25));
    // The prisms reach z = 2: 8 slabs of 0.25 mm.
    let slab_tops: Vec<f64> = job
        .program
        .layers
        .iter()
        .map(|layer| layer.slab_top_mm.value())
        .collect();
    assert_eq!(slab_tops, [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0]);
}

#[test]
fn the_same_contours_exported_without_the_request_are_refused() {
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &quarter_mm_layers());

    let err = export(contours, &calibrated(), &SceneOverrides::default())
        .expect_err("the resin's own layer height is 0.05 mm");

    assert_eq!(
        err,
        UnexportableSlice::LayerHeightMismatch {
            sliced: mm(0.25),
            resolved: mm(0.05),
        },
    );
}

#[test]
fn a_first_layer_off_the_z_step_is_refused() {
    // Slicing snaps the first layer onto the Z step, so only contours built by
    // hand reach this check.
    let layer_height = resolve_layer_height(&printer(), &calibrated(), None)
        .expect("the resin names a layer height");
    let schedule = LayerSchedule::uniform(layer_height.value(), 0.057, 3)
        .expect("a positive, non-empty schedule");
    let stack = ContourStack::new(
        schedule
            .iter_z()
            .map(|z| ContourLayer::new(z, vec![]))
            .collect(),
    )
    .expect("z is strictly increasing");
    let contours = PlateContours::new(stack, schedule).expect("3 layers pair with 3");

    let err = export(contours, &calibrated(), &SceneOverrides::default())
        .expect_err("a 0.057 mm first layer is off a 0.01 mm step");

    match err {
        UnexportableSlice::FirstLayerOffZStep {
            first_layer,
            nearest,
        } => {
            assert_eq!(first_layer, mm(0.057));
            assert!((nearest.value() - 0.06).abs() < 1e-12, "nearest: {nearest}");
        }
        other => panic!("expected a first layer off the Z step, got {other:?}"),
    }
}

#[test]
fn a_first_layer_that_slicing_snapped_onto_the_z_step_is_accepted() {
    let scene = trio_as_roots();
    let params = SlicingParams {
        first_layer_height: Some(mm(0.057)),
        ..resin_defaults()
    };
    let contours = contours_of(&scene, &params);

    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");

    let first = job.program.layers[0].slab_top_mm.value();
    assert!((first - 0.06).abs() < 1e-12, "first slab top: {first}");
}

#[test]
fn a_fresh_slice_exports_with_the_raster_and_the_layers_it_was_sliced_with() {
    let scene = trio_as_roots();
    let params = SlicingParams {
        aa_level: AaLevel::X4,
        ..resin_defaults()
    };
    let plate = slice(&scene, &calibrated(), &params);
    let sliced_raster = RasterSetup::from_profile(plate.profile());
    let sliced_tops: Vec<f64> = plate.schedule().iter_slab_tops().collect();
    let contours = plate.merge().expect("the leaves of 1 run merge");

    let job = prepare_export(
        contours,
        &printer(),
        &calibrated(),
        &SceneOverrides::default(),
        AaLevel::X4,
        SLICER_VERSION,
    )
    .expect("the export prepares");

    assert_eq!(job.program.raster, sliced_raster);
    let tops: Vec<f64> = job
        .program
        .layers
        .iter()
        .map(|layer| layer.slab_top_mm.value())
        .collect();
    assert_eq!(tops, sliced_tops);
}

#[test]
fn the_program_carries_a_record_for_each_contour_layer() {
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &resin_defaults());

    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");

    assert_eq!(
        job.program.layers.len(),
        job.contours.stack().layers().len()
    );
}

#[test]
fn the_program_names_the_machine_and_the_resin_it_was_sliced_for() {
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &resin_defaults());

    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");

    assert_eq!(job.program.machine_name.as_str(), "Mars 5");
    assert_eq!(job.program.material_name.as_str(), "Blu");
}

#[test]
fn the_job_reports_the_values_the_resin_left_to_the_resolver() {
    // The fixture resin names what resolution requires and none of the optional
    // values, so the whole optional set falls back.
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &resin_defaults());

    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");

    assert_eq!(fallbacks_used(job.config()).len(), 12);
}

#[test]
fn a_resin_without_print_calibration_is_refused_by_the_resolver() {
    // The same pairing slices geometry: a printer file also needs the
    // exposures, which this resin carries for no printer.
    let scene = trio_as_roots();
    let uncalibrated = material(UNCALIBRATED_MATERIAL_TOML);
    let contours = slice(&scene, &uncalibrated, &resin_defaults())
        .merge()
        .expect("the leaves of 1 run merge");

    let err = export(contours, &uncalibrated, &SceneOverrides::default())
        .expect_err("an unresolvable configuration cannot be written");

    assert!(matches!(err, UnexportableSlice::Configuration(_)), "{err}");
}

#[test]
fn parts_that_overlap_count_once_in_the_resin() {
    // Two 4 mm cubes, the second 2 mm along: 96 mm3 cured, though the meshes
    // hold 128 (#434). Each layer's pixels, counted by their grey, give it.
    let cube = |x: f64| {
        let scale = AffineTransform3D::from_uniform_scale(4.0);
        let place = AffineTransform3D::from_translation([x, 0.0, 2.0]);
        (unit_cube_mesh(), Transform3D::Affine(place.compose(&scale)))
    };
    let scene = leaves_as_roots([cube(0.0), cube(2.0)]);
    for aa in [AaLevel::Off, AaLevel::X4] {
        let params = SlicingParams {
            aa_level: aa,
            ..resin_defaults()
        };
        let contours = contours_of(&scene, &params);
        let job = prepare_export(
            contours,
            &printer(),
            &calibrated(),
            &SceneOverrides::default(),
            aa,
            SLICER_VERSION,
        )
        .expect("the export prepares");
        let volume = job.program.volume_mm3.value();
        assert!((volume - 96.0).abs() < 0.96, "{aa:?}: {volume} mm3");
    }
}

#[test]
fn a_configuration_failure_keeps_the_resolver_message() {
    let cause = ResolveError::MissingRequiredField {
        field: ResolvedField::NormalExposureSec,
    };
    let err = UnexportableSlice::Configuration(cause);

    assert_eq!(
        err.to_string(),
        format!("could not resolve the print configuration: {cause}"),
    );
    assert_eq!(
        err.source().map(ToString::to_string),
        Some(cause.to_string())
    );
}

#[test]
fn a_layer_height_mismatch_names_both_heights() {
    let err = UnexportableSlice::LayerHeightMismatch {
        sliced: mm(0.25),
        resolved: mm(0.05),
    };

    assert_eq!(
        err.to_string(),
        "the print configuration resolves 0.05 mm layers for contours cut at 0.25 mm",
    );
    assert!(err.source().is_none());
}

#[test]
fn a_first_layer_off_the_z_step_names_the_nearest_height_on_it() {
    let err = UnexportableSlice::FirstLayerOffZStep {
        first_layer: mm(0.057),
        nearest: mm(0.06),
    };

    assert_eq!(
        err.to_string(),
        "the first layer is 0.057 mm high, off the printer's Z step; the nearest height on the step is 0.06 mm",
    );
    assert!(err.source().is_none());
}

#[test]
fn a_program_failure_keeps_the_projection_message() {
    let cause = UnprojectablePrint::SlabTop(SlabTopOutOfRange {
        layer_index: 1,
        z_mm: f64::INFINITY,
    });
    let err = UnexportableSlice::Program(cause);

    assert_eq!(
        err.to_string(),
        "cannot describe this print to the machine: layer 1 sits at z = inf mm, which is not a positive finite height",
    );
    assert!(err.source().is_some());
}

/// `contours` with `extra` empty layers stacked on top, on the same grid.
fn with_dark_top(contours: PlateContours, extra: u32) -> PlateContours {
    let LayerSchedule::Uniform(grid) = contours.schedule().clone() else {
        panic!("sliced on a uniform schedule")
    };
    let schedule = LayerSchedule::uniform(
        grid.layer_height().value(),
        grid.first_layer_height().value(),
        grid.total_layers().get() + extra,
    )
    .expect("a positive, non-empty schedule");
    let mut layers = contours.stack().layers().to_vec();
    layers.extend(
        schedule
            .iter_z()
            .skip(layers.len())
            .map(|z| ContourLayer::new(z, vec![])),
    );
    let stack = ContourStack::new(layers).expect("z is strictly increasing");
    PlateContours::new(stack, schedule).expect("the counts pair")
}

#[test]
fn empty_layers_on_top_are_left_out_of_the_printer_file() {
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &resin_defaults());
    let lit = contours.stack().layers().len();
    let lit_tops: Vec<f64> = contours.schedule().iter_slab_tops().collect();

    let job = export(
        with_dark_top(contours, 2),
        &calibrated(),
        &SceneOverrides::default(),
    )
    .expect("the export prepares");

    assert_eq!(job.contours.stack().layers().len(), lit);
    assert_eq!(job.contours.schedule().total_layers() as usize, lit);
    let tops: Vec<f64> = job
        .program
        .layers
        .iter()
        .map(|layer| layer.slab_top_mm.value())
        .collect();
    assert_eq!(tops, lit_tops);
}

#[test]
fn a_slice_whose_top_layer_is_lit_exports_every_layer() {
    let scene = trio_as_roots();
    let contours = contours_of(&scene, &resin_defaults());
    let layers = contours.stack().layers().len();

    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");

    assert_eq!(job.program.layers.len(), layers);
}

#[test]
fn a_plate_that_lights_nothing_keeps_its_layers() {
    let schedule = LayerSchedule::uniform(0.05, 0.05, 3).expect("a positive, non-empty schedule");
    let stack = ContourStack::new(
        schedule
            .iter_z()
            .map(|z| ContourLayer::new(z, vec![]))
            .collect(),
    )
    .expect("z is strictly increasing");
    let contours = PlateContours::new(stack, schedule).expect("3 layers pair with 3");

    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");

    assert_eq!(job.program.layers.len(), 3);
}

/// A 4 mm cube standing on the plate: upright walls and a flat top.
fn standing_cube() -> Scene {
    let scale = AffineTransform3D::from_uniform_scale(4.0);
    let place = AffineTransform3D::from_translation([0.0, 0.0, 2.0]);
    leaves_as_roots([(unit_cube_mesh(), Transform3D::Affine(place.compose(&scale)))])
}

#[test]
fn adaptive_layers_thicken_on_walls_and_expose_each_layer_for_its_height() {
    let params = SlicingParams {
        adaptive: Some(AdaptiveLayers {
            min_mm: mm(0.03),
            max_mm: mm(0.1),
        }),
        ..resin_defaults()
    };
    let contours = contours_of(&standing_cube(), &params);
    let schedule = contours.schedule().clone();
    assert!(!schedule.is_uniform());
    assert_eq!(schedule.nominal_layer_height(), mm(0.05));
    let heights: Vec<f64> = schedule.iter_slab_heights().collect();
    // 8 bottom and 5 transition layers keep the resin's 0.05 mm.
    for height in &heights[..13] {
        assert!((height - 0.05).abs() < 1e-9, "{heights:?}");
    }
    // The walls take the thickest layer; the flat top, the thinnest.
    assert!(
        heights[13..]
            .iter()
            .filter(|h| (*h - 0.1).abs() < 1e-9)
            .count()
            > 30
    );
    assert!((heights.last().unwrap() - 0.03).abs() < 1e-9, "{heights:?}");
    let top = schedule.iter_slab_tops().last().unwrap();
    assert!((top - 4.0).abs() < 0.03, "{top}");
    assert!(heights.len() < 80, "{} layers", heights.len());

    let job = export(contours, &calibrated(), &SceneOverrides::default())
        .expect("an adaptive slice exports");
    let program = job.program();
    assert_eq!(program.layers.len(), heights.len());
    for (index, (layer, height)) in program.layers.iter().zip(&heights).enumerate().skip(13) {
        let expected = 2.5 * ((height - 0.05) / 0.164).exp();
        assert!(
            (layer.exposure_sec.value() - expected).abs() < 1e-9,
            "layer {index}: {} for {height}",
            layer.exposure_sec.value()
        );
    }
    // The resin is each layer's area times its own height: the 4 mm cube.
    assert!(
        (program.volume_mm3.value() - 64.0).abs() < 1.5,
        "{}",
        program.volume_mm3.value()
    );
    let times: f64 = layer_times_sec(program).iter().sum();
    assert!((times - program.print_time_sec.value()).abs() < 1e-6);
}

#[test]
fn a_uniform_slice_keeps_the_resin_exposure_on_every_layer() {
    let contours = contours_of(&standing_cube(), &resin_defaults());
    assert!(contours.schedule().is_uniform());
    let job =
        export(contours, &calibrated(), &SceneOverrides::default()).expect("the export prepares");
    let last = job.program().layers.last().unwrap();
    assert_eq!(last.exposure_sec.value(), 2.5);
}

/// Z anti-aliasing (#814): a cube tilted on the plate, its models cut 4
/// times in each layer, and the frames a file holds. Without it every pixel
/// is black or white; with it the faces turned up take greys, and the
/// pixels it does not grey stay as they were.
#[test]
fn z_anti_aliasing_greys_the_faces_of_a_tilted_cube_that_face_up() {
    use std::sync::Arc;

    use sc_sl1cer::raster::rle::RleRun;
    use sc_sla_formats::layer_images::write_layer_images;

    let tilt = AffineTransform3D::from_rotation_x(30_f64.to_radians());
    let scale = AffineTransform3D::from_uniform_scale(4.0);
    let place = AffineTransform3D::from_translation([0.0, 0.0, 6.0]);
    let scene = leaves_as_roots([(
        unit_cube_mesh(),
        Transform3D::Affine(place.compose(&tilt).compose(&scale)),
    )]);
    let params = resin_defaults();
    let contours = contours_of(&scene, &params);
    let layers = contours.stack().layers().len();
    let z = super::slice_plate::z_layers(
        &scene,
        &printer(),
        &calibrated(),
        &params,
        &SupportOwners::new(),
        &[],
        &CancelToken::new(),
    )
    .expect("the models cut")
    .expect("a model to cut");
    assert_eq!(z.sub(), super::slice_plate::Z_SUB_LAYERS);

    let job = export(contours.clone(), &calibrated(), &SceneOverrides::default())
        .expect("the export prepares");
    let frames = |raster: &RasterSetup| {
        let mut out: Vec<Vec<u8>> = Vec::new();
        write_layer_images(
            contours.stack(),
            raster,
            1,
            |_, rows: &[RleRun]| {
                rows.iter()
                    .flat_map(|run| std::iter::repeat_n(run.value, run.length as usize))
                    .collect::<Vec<u8>>()
            },
            |_, frame| -> Result<(), ()> {
                out.push(frame);
                Ok(())
            },
        )
        .expect("the frames are made");
        out
    };
    let plain = frames(&job.program.raster);
    let smooth = frames(&job.program.raster.clone().with_z_layers(Some(Arc::new(z))));
    assert_eq!(plain.len(), layers);
    assert_eq!(smooth.len(), layers);
    // The layers under the floating cube hold only the placeholder pixel of
    // a dark layer (#309), wherever it falls: left out.
    let lit = |frame: &&Vec<u8>| frame.iter().filter(|&&v| v > 0).count() > 1;
    let grey = |frames: &[Vec<u8>]| {
        frames
            .iter()
            .filter(lit)
            .flatten()
            .filter(|&&v| v > 0 && v < u8::MAX)
            .count()
    };
    assert_eq!(grey(&plain), 0, "anti-aliasing off: black and white");
    assert!(grey(&smooth) > 0, "the faces turned up take greys");
    // Z anti-aliasing only greys: a pixel it changes is grey, every other
    // one is as the layer cut at its middle has it.
    for (plain, smooth) in plain.iter().zip(&smooth).filter(|(plain, _)| lit(plain)) {
        for (&p, &s) in plain.iter().zip(smooth) {
            assert!(s == p || (s > 0 && s < u8::MAX), "{p} became {s}");
        }
    }
}

#[test]
fn mixing_the_resin_opens_the_program_with_strokes_at_the_first_layers_height() {
    use sc_sl1cer::raster::rle::RleRun;
    use sc_sla_formats::layer_images::{PLACEHOLDER_GREY, write_layer_images};

    use super::print_program::ResinMix;

    let contours = contours_of(&trio_as_roots(), &resin_defaults());
    let plain = export(contours.clone(), &calibrated(), &SceneOverrides::default())
        .expect("the export prepares");
    let mix = ResinMix::proposed();
    let mixed = export(contours, &calibrated(), &SceneOverrides::default())
        .expect("the export prepares")
        .with_resin_mix(mix);
    let (before, after) = (&plain.program, &mixed.program.clone());
    let lead = mix.layer_count();
    assert_eq!(lead, 7);

    // The strokes come first; the layers that print are untouched.
    assert_eq!(after.mixing_layer_count(), lead);
    assert_eq!(after.layers.len(), before.layers.len() + lead);
    assert_eq!(after.printed_layers(), &before.layers[..]);
    assert_eq!(
        after.bottom_layer_count,
        before.bottom_layer_count + lead as u32
    );
    assert!(!after.varies_layer_height());
    let first = before.layers[0];
    for (index, stroke) in after.layers[..lead].iter().enumerate() {
        assert_eq!(stroke.slab_top_mm, first.slab_top_mm, "stroke {index}");
        assert!(stroke.exposure_sec.value() <= 0.1, "stroke {index}");
        let lift = stroke.lift.expect("a stroke lifts");
        assert_eq!(lift.distance_mm, mix.stroke);
        let speed = if index + 1 < lead {
            mix.speed
        } else {
            mix.drain_speed
        };
        assert_eq!(lift.speed_mm_min, speed, "stroke {index}");
        assert_eq!(
            stroke.retract.expect("and comes back").distance_mm,
            mix.stroke
        );
    }

    // The time counts the strokes: 6 × (15 s up + 15 s down), then 60 s up
    // and 15 s down, with their light.
    let added = after.print_time_sec.value() - before.print_time_sec.value();
    assert!((added - (6.0 * 30.0 + 75.0 + 0.7)).abs() < 1e-6, "{added}");

    // Mixing twice is mixing once.
    let again = mixed.with_resin_mix(mix);
    assert_eq!(&again.program, after);

    // The images: a dark frame with the placeholder pixel for each stroke,
    // on a pixel the first layer lights fully; then the layers as they were.
    let mut frames: Vec<Vec<RleRun>> = Vec::new();
    write_layer_images(
        again.contours.stack(),
        &again.program.raster,
        1,
        |index, rows: &[RleRun]| {
            if index <= lead {
                rows.to_vec()
            } else {
                Vec::new()
            }
        },
        |index, rows| -> Result<(), ()> {
            assert_eq!(index, frames.len());
            frames.push(rows);
            Ok(())
        },
    )
    .expect("the frames are made");
    assert_eq!(frames.len(), again.program.layers.len());
    let value_at = |rows: &[RleRun], at: u64| {
        let mut start = 0_u64;
        rows.iter()
            .find(|run| {
                start += u64::from(run.length);
                at < start
            })
            .map_or(0, |run| run.value)
    };
    for (index, rows) in frames[..lead].iter().enumerate() {
        let lit: Vec<&RleRun> = rows.iter().filter(|run| run.value > 0).collect();
        assert_eq!(lit.len(), 1, "stroke {index}");
        assert_eq!((lit[0].value, lit[0].length), (PLACEHOLDER_GREY, 1));
        let at: u64 = rows
            .iter()
            .take_while(|run| run.value == 0)
            .map(|run| u64::from(run.length))
            .sum();
        assert_eq!(value_at(&frames[lead], at), u8::MAX, "stroke {index}");
    }
}
