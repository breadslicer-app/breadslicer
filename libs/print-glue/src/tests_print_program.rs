/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

use std::num::NonZeroU32;

use sc_print_primitives::{
    LightPwm, NonEmptyString, NonNegativeFiniteSec, PanelRotation, PixelResolution,
    PositiveFiniteMm,
};
use sc_print_profiles::{
    EffectiveMaterial, MaterialProfile, PrinterProfile, ResolvedPrintConfig, SceneOverrides,
};
use sc_sl1cer::profile::{AaLevel, LayerSchedule, PackingMode, SliceProfile};
use sc_sla_formats::{CreationTime, PrintProgram};

use super::print_program::{
    SlabTopOutOfRange, UnprojectablePrint, creation_time_now, project_to_print_program,
};
use super::projection::project_to_slice_profile;

const BOTTOM_LAYER_COUNT: u32 = 8;
const TRANSITION_COUNT: u32 = 5;
const BOTTOM_EXPOSURE_SEC: f64 = 30.0;
const NORMAL_EXPOSURE_SEC: f64 = 2.5;
const LAYER_HEIGHT_MM: f64 = 0.05;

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
two_stage_lift = true
transition_layers = 5
has_camera = false

[constraints]
z_step_mm = 0.01
light_intensity_mw_per_cm2 = 5.0
"#;

const PRINTER_WITHOUT_TRANSITION_LAYERS_TOML: &str = r#"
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
two_stage_lift = true
transition_layers = 0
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

/// The same resin, with every wait calibrated for the same printer.
const MATERIAL_WITH_WAITS_TOML: &str = r#"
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
wait_before_cure_sec = 0.4
wait_after_cure_sec = 1.2
wait_after_lift_sec = 2.5
lift_distance_mm = 5.0
lift_speed_mm_min = 120.0
retract_speed_mm_min = 150.0
"#;

/// The same resin again, with the bottom layers' waits calibrated apart from
/// the normal ones.
const MATERIAL_WITH_BOTTOM_WAITS_TOML: &str = r#"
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
wait_before_cure_sec = 0.4
wait_after_cure_sec = 1.2
wait_after_lift_sec = 2.5
bottom_wait_before_cure_sec = 6.0
bottom_wait_after_cure_sec = 7.0
bottom_wait_after_lift_sec = 8.0
lift_distance_mm = 5.0
lift_speed_mm_min = 120.0
retract_speed_mm_min = 150.0
"#;

/// The same resin again, with the bottom layers' travel calibrated apart from
/// the normal one.
const MATERIAL_WITH_BOTTOM_MOTION_TOML: &str = r#"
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
bottom_lift_distance_mm = 8.0
bottom_lift_speed_mm_min = 40.0
bottom_retract_speed_mm_min = 90.0
"#;

/// A resin whose travel splits into 2 stages, carrying the numbers ELEGOO's own
/// slicer wrote for the normal layers of a Mars 5 and Lychee wrote for its
/// bottom layers.
const MATERIAL_WITH_SPLIT_TRAVEL_TOML: &str = r#"
[identity]
id = "elegoo-standard-grey"
brand = "ELEGOO"
family = "standard"
name = "Standard Grey"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }

[per_printer."elegoo-mars-5"]
normal_exposure_sec = 2.5
bottom_exposure_sec = 32.0
bottom_layer_count = 8
lift_distance_mm = 2.0
lift_speed_mm_min = 75.0
retract_speed_mm_min = 75.0
second_travel = { lift_distance_mm = 3.0, lift_speed_mm_min = 230.0, retract_speed_mm_min = 230.0 }
bottom_lift_distance_mm = 3.0
bottom_lift_speed_mm_min = 60.0
bottom_retract_speed_mm_min = 60.0
bottom_second_travel = { lift_distance_mm = 3.0, lift_speed_mm_min = 120.0, retract_speed_mm_min = 120.0 }
"#;

/// The same split travel with round numbers, so a 2 layer schedule adds up by
/// hand.
const MATERIAL_WITH_SPLIT_TRAVEL_TIMING_TOML: &str = r#"
[identity]
id = "elegoo-standard-grey"
brand = "ELEGOO"
family = "standard"
name = "Standard Grey"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }

[per_printer."elegoo-mars-5"]
normal_exposure_sec = 2.0
bottom_exposure_sec = 30.0
bottom_layer_count = 1
lift_distance_mm = 2.0
lift_speed_mm_min = 120.0
retract_speed_mm_min = 120.0
second_travel = { lift_distance_mm = 3.0, lift_speed_mm_min = 180.0, retract_speed_mm_min = 180.0 }
bottom_lift_distance_mm = 4.0
bottom_lift_speed_mm_min = 120.0
bottom_retract_speed_mm_min = 120.0
bottom_second_travel = { lift_distance_mm = 2.0, lift_speed_mm_min = 120.0, retract_speed_mm_min = 120.0 }
"#;

/// The same resin again, driving the light at 2 different duties.
const MATERIAL_WITH_LIGHT_PWM_TOML: &str = r#"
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
light_pwm = 80.0
bottom_light_pwm = 60.0
"#;

/// The same resin again, with a single bottom layer and every pause and travel
/// calibrated apart, so a 2 layer schedule adds up by hand.
const MATERIAL_FOR_TIMING_TOML: &str = r#"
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
bottom_layer_count = 1
wait_before_cure_sec = 0.4
wait_after_cure_sec = 1.2
wait_after_lift_sec = 2.5
bottom_wait_before_cure_sec = 6.0
bottom_wait_after_cure_sec = 7.0
bottom_wait_after_lift_sec = 8.0
lift_distance_mm = 5.0
lift_speed_mm_min = 120.0
retract_speed_mm_min = 150.0
bottom_lift_distance_mm = 8.0
bottom_lift_speed_mm_min = 40.0
bottom_retract_speed_mm_min = 96.0
"#;

fn resolved_config(printer_toml: &str) -> ResolvedPrintConfig {
    resolved_config_for(printer_toml, MATERIAL_TOML)
}

fn resolved_config_for(printer_toml: &str, material_toml: &str) -> ResolvedPrintConfig {
    let printer: PrinterProfile = toml_edit::de::from_str(printer_toml).unwrap();
    let material: MaterialProfile = toml_edit::de::from_str(material_toml).unwrap();
    let material = EffectiveMaterial::from(material);
    sc_print_profiles::resolve(&printer, &material, &SceneOverrides::default()).unwrap()
}

fn slice_profile(config: &ResolvedPrintConfig, total_layers: u32) -> SliceProfile {
    project_to_slice_profile(
        config,
        AaLevel::Off,
        PackingMode::None,
        PositiveFiniteMm::new(LAYER_HEIGHT_MM).unwrap(),
        NonZeroU32::new(total_layers).expect("test counts are non-zero"),
    )
}

/// The 3 fixture solids together: a unit cube, plus 2 prisms of 8 mm3 each
/// holding a 0.8 x 0.8 x 2 tunnel.
const SCENE_VOLUME_MM3: f64 = 1.0 + 2.0 * (8.0 - 1.28);

const CREATED_AT: &str = "2026-09-04 17:31:02";
const CREATED_AT_UNIX_SEC: u64 = 1_788_708_662;

fn created_at() -> CreationTime {
    CreationTime {
        rendered: NonEmptyString::new(CREATED_AT).unwrap(),
        unix_sec: CREATED_AT_UNIX_SEC,
    }
}

fn program(printer_toml: &str, total_layers: u32) -> PrintProgram {
    let config = resolved_config(printer_toml);
    let profile = slice_profile(&config, total_layers);
    project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12").unwrap()
}

fn exposures(program: &PrintProgram) -> Vec<f64> {
    program
        .layers
        .iter()
        .map(|layer| layer.exposure_sec.value())
        .collect()
}

#[test]
fn one_record_lands_per_scheduled_layer() {
    let program = program(PRINTER_TOML, 20);
    assert_eq!(program.layers.len(), 20);
}

#[test]
fn the_bottom_layers_carry_the_bottom_exposure() {
    let exposures = exposures(&program(PRINTER_TOML, 20));
    for (index, exposure) in exposures
        .iter()
        .enumerate()
        .take(BOTTOM_LAYER_COUNT as usize)
    {
        assert_eq!(*exposure, BOTTOM_EXPOSURE_SEC, "layer {index}");
    }
}

#[test]
fn the_transition_band_steps_towards_the_normal_exposure() {
    let exposures = exposures(&program(PRINTER_TOML, 20));
    let span = BOTTOM_EXPOSURE_SEC - NORMAL_EXPOSURE_SEC;
    let step = span / f64::from(TRANSITION_COUNT + 1);
    for offset in 0..TRANSITION_COUNT {
        let index = (BOTTOM_LAYER_COUNT + offset) as usize;
        let expected = f64::from(offset + 1).mul_add(-step, BOTTOM_EXPOSURE_SEC);
        assert!(
            (exposures[index] - expected).abs() < 1e-12,
            "layer {index}: {} against {expected}",
            exposures[index],
        );
    }
}

#[test]
fn the_transition_band_stays_above_the_normal_exposure() {
    let exposures = exposures(&program(PRINTER_TOML, 20));
    for offset in 0..TRANSITION_COUNT {
        let index = (BOTTOM_LAYER_COUNT + offset) as usize;
        assert!(
            exposures[index] > NORMAL_EXPOSURE_SEC,
            "layer {index}: {}",
            exposures[index],
        );
    }
}

#[test]
fn the_layer_after_the_band_is_the_first_at_the_normal_exposure() {
    let exposures = exposures(&program(PRINTER_TOML, 20));
    let first_normal = (BOTTOM_LAYER_COUNT + TRANSITION_COUNT) as usize;
    assert_ne!(exposures[first_normal - 1], NORMAL_EXPOSURE_SEC);
    for (index, exposure) in exposures.iter().enumerate().skip(first_normal) {
        assert_eq!(*exposure, NORMAL_EXPOSURE_SEC, "layer {index}");
    }
}

#[test]
fn without_transition_layers_the_normal_exposure_follows_the_bottom_layers() {
    let exposures = exposures(&program(PRINTER_WITHOUT_TRANSITION_LAYERS_TOML, 20));
    assert_eq!(
        exposures[(BOTTOM_LAYER_COUNT - 1) as usize],
        BOTTOM_EXPOSURE_SEC,
    );
    assert_eq!(exposures[BOTTOM_LAYER_COUNT as usize], NORMAL_EXPOSURE_SEC);
}

#[test]
fn a_schedule_shorter_than_the_bottom_layers_is_all_bottom_layers() {
    let exposures = exposures(&program(PRINTER_TOML, 3));
    assert_eq!(exposures, vec![BOTTOM_EXPOSURE_SEC; 3]);
}

#[test]
fn every_layer_records_its_slab_top() {
    let config = resolved_config(PRINTER_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    let scheduled: Vec<f64> = profile.layer_schedule().iter_slab_tops().collect();
    let recorded: Vec<f64> = program
        .layers
        .iter()
        .map(|layer| layer.slab_top_mm.value())
        .collect();
    assert_eq!(recorded, scheduled);
}

#[test]
fn the_raster_setup_comes_from_the_slice_profile() {
    let config = resolved_config(PRINTER_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    assert_eq!(program.raster.build_volume(), profile.build_volume());
    assert_eq!(
        program.raster.pixel_resolution(),
        profile.pixel_resolution()
    );
    assert_eq!(program.raster.mirror(), profile.mirror());
    assert_eq!(program.raster.aa(), profile.aa_level());
}

#[test]
fn the_panel_rotation_comes_from_the_printer() {
    assert_eq!(
        program(PRINTER_TOML, 20).raster.panel_rotation(),
        PanelRotation::None
    );

    let turned = PRINTER_TOML.replace(
        "[hardware]
",
        "[hardware]
panel_rotation = \"ccw90\"
",
    );
    let program = program(&turned, 20);
    assert_eq!(program.raster.panel_rotation(), PanelRotation::Ccw90);
    assert_eq!(
        program.raster.panel_resolution(),
        PixelResolution::new(2560, 4098).unwrap()
    );
}

#[test]
fn the_machine_and_material_names_come_from_the_profiles() {
    let program = program(PRINTER_TOML, 20);
    assert_eq!(program.machine_name.as_str(), "Mars 5");
    assert_eq!(program.material_name.as_str(), "Blu");
    assert_eq!(program.slicer_version, "0.0.12");
}

#[test]
fn the_creation_time_is_the_callers() {
    let created_at = program(PRINTER_TOML, 20).created_at;

    assert_eq!(created_at.rendered.as_str(), CREATED_AT);
    assert_eq!(created_at.unix_sec, CREATED_AT_UNIX_SEC);
}

#[test]
fn the_layer_height_is_the_resolved_one() {
    let program = program(PRINTER_TOML, 20);
    assert_eq!(program.layer_height_mm.value(), LAYER_HEIGHT_MM);
}

#[test]
fn the_bottom_and_transition_counts_come_from_the_profiles() {
    let program = program(PRINTER_TOML, 20);
    assert_eq!(program.bottom_layer_count, BOTTOM_LAYER_COUNT);
    assert_eq!(program.transition_layer_count, TRANSITION_COUNT);
}

#[test]
fn a_printer_declaring_no_transition_layers_carries_a_count_of_zero() {
    let program = program(PRINTER_WITHOUT_TRANSITION_LAYERS_TOML, 20);
    assert_eq!(program.transition_layer_count, 0);
}

/// #96: a printer that says nothing of them, with a resin that says nothing
/// either, steps the exposure down over five layers.
#[test]
fn a_printer_stating_no_transition_layers_ramps_over_five() {
    let unstated = PRINTER_TOML.replace(
        "transition_layers = 5
",
        "",
    );
    assert!(!unstated.contains("transition_layers"));
    let program = program(&unstated, 20);
    assert_eq!(program.transition_layer_count, 5);
    let exposures = exposures(&program);
    let bottom = BOTTOM_LAYER_COUNT as usize;
    assert!(exposures[bottom] < BOTTOM_EXPOSURE_SEC);
    assert!(exposures[bottom + 4] > NORMAL_EXPOSURE_SEC);
    assert_eq!(exposures[bottom + 5], NORMAL_EXPOSURE_SEC);
}

/// #96: the resin's own count for the printer wins over the printer's.
#[test]
fn a_resin_stating_its_transition_layers_wins_over_the_printer() {
    let material = MATERIAL_TOML.replace(
        "bottom_layer_count = 8
",
        "bottom_layer_count = 8
transition_layer_count = 2
",
    );
    let config = resolved_config_for(PRINTER_TOML, &material);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();
    assert_eq!(program.transition_layer_count, 2);
    assert_eq!(
        exposures(&program)[(BOTTOM_LAYER_COUNT + 2) as usize],
        NORMAL_EXPOSURE_SEC
    );
}

#[test]
fn the_counts_describe_the_exposures_the_records_carry() {
    let program = program(PRINTER_TOML, 20);
    let bottom = program.bottom_layer_count as usize;
    let band_end = bottom + program.transition_layer_count as usize;

    assert_eq!(
        program.layers[bottom - 1].exposure_sec,
        program.layers[0].exposure_sec,
        "the layer before the count is still a bottom layer",
    );
    assert_ne!(
        program.layers[bottom].exposure_sec, program.layers[0].exposure_sec,
        "the layer at the count has left the bottom exposure",
    );
    assert_eq!(
        program.layers[band_end].exposure_sec,
        program.layers[program.layers.len() - 1].exposure_sec,
        "the layer after the band already holds the normal exposure",
    );
}

#[test]
fn the_retract_repeats_the_lift_distance_at_its_own_speed() {
    let program = program(PRINTER_TOML, 20);
    for layer in &program.layers {
        assert_eq!(layer.lift.unwrap().distance_mm.value(), 5.0);
        assert_eq!(layer.lift.unwrap().speed_mm_min.value(), 120.0);
        assert_eq!(layer.retract.unwrap().distance_mm.value(), 5.0);
        assert_eq!(layer.retract.unwrap().speed_mm_min.value(), 150.0);
    }
}

#[test]
fn the_bottom_motion_stops_where_the_bottom_layers_do() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_BOTTOM_MOTION_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();
    let bottom = BOTTOM_LAYER_COUNT as usize;

    for layer in &program.layers[..bottom] {
        assert_eq!(layer.lift.unwrap().distance_mm.value(), 8.0);
        assert_eq!(layer.lift.unwrap().speed_mm_min.value(), 40.0);
        assert_eq!(layer.retract.unwrap().distance_mm.value(), 8.0);
        assert_eq!(layer.retract.unwrap().speed_mm_min.value(), 90.0);
    }
    for layer in &program.layers[bottom..] {
        assert_eq!(layer.lift.unwrap().distance_mm.value(), 5.0);
        assert_eq!(layer.lift.unwrap().speed_mm_min.value(), 120.0);
        assert_eq!(layer.retract.unwrap().distance_mm.value(), 5.0);
        assert_eq!(layer.retract.unwrap().speed_mm_min.value(), 150.0);
    }
}

#[test]
fn a_split_travel_lands_as_the_vendor_files_record_it() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_SPLIT_TRAVEL_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    for layer in &program.layers[BOTTOM_LAYER_COUNT as usize..] {
        assert_eq!(layer.lift.unwrap().distance_mm.value(), 2.0);
        assert_eq!(layer.lift.unwrap().speed_mm_min.value(), 75.0);
        let second_lift = layer.second_lift.expect("the travel splits in two");
        assert_eq!(second_lift.distance_mm.value(), 3.0);
        assert_eq!(second_lift.speed_mm_min.value(), 230.0);
        assert_eq!(layer.retract.unwrap().distance_mm.value(), 3.0);
        assert_eq!(layer.retract.unwrap().speed_mm_min.value(), 230.0);
        let second_retract = layer.second_retract.expect("the return splits in two");
        assert_eq!(second_retract.distance_mm.value(), 2.0);
        assert_eq!(second_retract.speed_mm_min.value(), 75.0);
    }
}

#[test]
fn a_split_travel_rises_and_returns_the_same_distance() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_SPLIT_TRAVEL_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    for layer in &program.layers {
        let up = layer.lift.unwrap().distance_mm.value()
            + layer.second_lift.expect("a split lift").distance_mm.value();
        let down = layer.retract.unwrap().distance_mm.value()
            + layer
                .second_retract
                .expect("a split return")
                .distance_mm
                .value();
        assert_eq!(up, down, "the platform would drift");
    }
}

#[test]
fn the_bottom_layers_take_their_own_split_travel() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_SPLIT_TRAVEL_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    for layer in &program.layers[..BOTTOM_LAYER_COUNT as usize] {
        assert_eq!(layer.lift.unwrap().distance_mm.value(), 3.0);
        assert_eq!(layer.lift.unwrap().speed_mm_min.value(), 60.0);
        let second_lift = layer.second_lift.expect("the travel splits in two");
        assert_eq!(second_lift.distance_mm.value(), 3.0);
        assert_eq!(second_lift.speed_mm_min.value(), 120.0);
        assert_eq!(layer.retract.unwrap().speed_mm_min.value(), 120.0);
        assert_eq!(
            layer
                .second_retract
                .expect("the return splits in two")
                .speed_mm_min
                .value(),
            60.0,
        );
    }
}

#[test]
fn a_resin_that_moves_in_one_stage_leaves_the_split_travel_empty() {
    let program = program(PRINTER_TOML, 20);
    for layer in &program.layers {
        assert!(layer.second_lift.is_none());
        assert!(layer.second_retract.is_none());
    }
}

#[test]
fn a_resin_naming_no_pause_leaves_every_record_at_zero() {
    let program = program(PRINTER_TOML, 20);
    for layer in &program.layers {
        assert_eq!(layer.wait_before_cure_sec, NonNegativeFiniteSec::ZERO);
        assert_eq!(layer.wait_after_cure_sec, NonNegativeFiniteSec::ZERO);
        assert_eq!(layer.wait_after_lift_sec, NonNegativeFiniteSec::ZERO);
    }
}

#[test]
fn the_calibrated_waits_reach_every_record() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_WAITS_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    for layer in &program.layers {
        assert_eq!(layer.wait_before_cure_sec.value(), 0.4);
        assert_eq!(layer.wait_after_cure_sec.value(), 1.2);
        assert_eq!(layer.wait_after_lift_sec.value(), 2.5);
    }
}

#[test]
fn the_bottom_waits_stop_where_the_bottom_layers_do() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_BOTTOM_WAITS_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();
    let bottom = BOTTOM_LAYER_COUNT as usize;

    for layer in &program.layers[..bottom] {
        assert_eq!(layer.wait_before_cure_sec.value(), 6.0);
        assert_eq!(layer.wait_after_cure_sec.value(), 7.0);
        assert_eq!(layer.wait_after_lift_sec.value(), 8.0);
    }
    for layer in &program.layers[bottom..] {
        assert_eq!(layer.wait_before_cure_sec.value(), 0.4);
        assert_eq!(layer.wait_after_cure_sec.value(), 1.2);
        assert_eq!(layer.wait_after_lift_sec.value(), 2.5);
    }
}

#[test]
fn the_transition_band_holds_the_normal_waits_while_its_exposure_still_ramps() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_BOTTOM_WAITS_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();
    let band = BOTTOM_LAYER_COUNT as usize..(BOTTOM_LAYER_COUNT + TRANSITION_COUNT) as usize;

    for layer in &program.layers[band] {
        assert!(layer.exposure_sec.value() > NORMAL_EXPOSURE_SEC);
        assert_eq!(layer.wait_before_cure_sec.value(), 0.4);
        assert_eq!(layer.wait_after_cure_sec.value(), 1.2);
        assert_eq!(layer.wait_after_lift_sec.value(), 2.5);
    }
}

#[test]
fn a_light_nobody_dialled_down_runs_at_full_power() {
    let program = program(PRINTER_TOML, 20);
    for layer in &program.layers {
        assert_eq!(layer.light_pwm, LightPwm::FULL);
    }
}

#[test]
fn the_bottom_light_pwm_stops_where_the_bottom_layers_do() {
    let config = resolved_config_for(PRINTER_TOML, MATERIAL_WITH_LIGHT_PWM_TOML);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();
    let bottom = BOTTOM_LAYER_COUNT as usize;

    for layer in &program.layers[..bottom] {
        assert_eq!(layer.light_pwm.percent(), 60.0);
    }
    for layer in &program.layers[bottom..] {
        assert_eq!(layer.light_pwm.percent(), 80.0);
    }
}

#[test]
fn no_layer_carries_a_second_motion_stage() {
    let program = program(PRINTER_TOML, 20);
    for layer in &program.layers {
        assert_eq!(layer.second_lift, None);
        assert_eq!(layer.second_retract, None);
    }
}

#[test]
fn a_layer_beyond_the_representable_height_names_itself() {
    let config = resolved_config(PRINTER_TOML);
    let profile = SliceProfile::new(
        config.printer.hardware.build_volume(),
        config.printer.hardware.pixel_resolution(),
        LayerSchedule::uniform(f64::MAX, f64::MAX, 3).unwrap(),
        config.printer.hardware.mirror(),
        AaLevel::Off,
        PackingMode::None,
    );

    let err = project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
        .unwrap_err();
    match err {
        UnprojectablePrint::SlabTop(err) => {
            assert_eq!(err.layer_index, 1);
            assert!(!err.z_mm.is_finite(), "z_mm: {}", err.z_mm);
        }
        other => panic!("expected a slab top failure, got {other:?}"),
    }
}

#[test]
fn the_program_reports_the_resin_it_is_given() {
    let program = program(PRINTER_TOML, 20);
    let volume = program.volume_mm3.value();
    assert!((volume - SCENE_VOLUME_MM3).abs() < 1e-6, "volume: {volume}",);
}

#[test]
fn the_program_weighs_that_material_at_the_resins_cured_density() {
    // The fixture resin states none, so the resolver's typical photopolymer
    // stands in: 14.44 mm3 at 1.17 g/cm3.
    let program = program(PRINTER_TOML, 20);
    let expected = SCENE_VOLUME_MM3 / 1_000.0 * 1.17;
    let mass = program.mass_g.value();
    assert!((mass - expected).abs() < 1e-9, "mass: {mass}");
}

#[test]
fn a_denser_resin_weighs_more_for_the_same_plate() {
    let dense = MATERIAL_TOML.replace(
        "[intent]",
        "[physical]\ncured_density_g_per_cm3 = 2.0\n\n[intent]",
    );
    let config = resolved_config_for(PRINTER_TOML, &dense);
    let profile = slice_profile(&config, 20);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    let expected = SCENE_VOLUME_MM3 / 1_000.0 * 2.0;
    let mass = program.mass_g.value();
    assert!((mass - expected).abs() < 1e-9, "mass: {mass}");
}

#[test]
fn an_empty_plate_weighs_nothing() {
    let config = resolved_config(PRINTER_TOML);
    let profile = slice_profile(&config, 20);
    let program = project_to_print_program(0.0, &config, &profile, created_at(), "0.0.12").unwrap();
    assert_eq!(program.mass_g.value(), 0.0);
}

/// What [`MATERIAL_FOR_TIMING_TOML`] asks of a 2 layer schedule: 30 + 21 + 12 +
/// 5 seconds for the bottom layer, 2.5 + 4.1 + 2.5 + 2 for the normal one.
const SCHEDULE_SEC: f64 = 68.0 + 11.1;

fn timed_program(printer_toml: &str) -> PrintProgram {
    let config = resolved_config_for(printer_toml, MATERIAL_FOR_TIMING_TOML);
    let profile = slice_profile(&config, 2);
    project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12").unwrap()
}

#[test]
fn an_uncalibrated_printer_reports_what_the_schedule_itself_asks_for() {
    let reported = timed_program(PRINTER_WITHOUT_TRANSITION_LAYERS_TOML)
        .print_time_sec
        .value();
    assert!(
        (reported - SCHEDULE_SEC).abs() < 1e-9,
        "print time: {reported}",
    );
}

/// What [`MATERIAL_WITH_SPLIT_TRAVEL_TIMING_TOML`] asks of a 2 layer schedule:
/// 30 seconds of light and 6 of travel for the bottom layer, 2 and 4 for the
/// normal one.
const SPLIT_TRAVEL_SCHEDULE_SEC: f64 = 36.0 + 6.0;

#[test]
fn the_reported_time_counts_both_halves_of_a_split_travel() {
    let config = resolved_config_for(
        PRINTER_WITHOUT_TRANSITION_LAYERS_TOML,
        MATERIAL_WITH_SPLIT_TRAVEL_TIMING_TOML,
    );
    let profile = slice_profile(&config, 2);
    let program =
        project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
            .unwrap();

    let reported = program.print_time_sec.value();
    assert!(
        (reported - SPLIT_TRAVEL_SCHEDULE_SEC).abs() < 1e-9,
        "print time: {reported}",
    );
}

#[test]
fn a_calibrated_printer_reports_the_corrected_schedule() {
    let calibrated = format!(
        "{PRINTER_WITHOUT_TRANSITION_LAYERS_TOML}\n[time_calibration]\nprint_time_multiplier = 1.5\nprint_time_offset_sec = 30.0\n",
    );
    let reported = timed_program(&calibrated).print_time_sec.value();
    assert!((reported - 148.65).abs() < 1e-9, "print time: {reported}");
}

#[test]
fn a_calibration_that_subtracts_more_than_the_print_takes_reports_no_time() {
    let calibrated = format!(
        "{PRINTER_WITHOUT_TRANSITION_LAYERS_TOML}\n[time_calibration]\nprint_time_offset_sec = -1000.0\n",
    );
    assert_eq!(timed_program(&calibrated).print_time_sec.value(), 0.0);
}

#[test]
fn an_empty_plate_encloses_nothing() {
    let config = resolved_config(PRINTER_TOML);
    let profile = slice_profile(&config, 20);
    let program = project_to_print_program(0.0, &config, &profile, created_at(), "0.0.12").unwrap();
    assert_eq!(program.volume_mm3.value(), 0.0);
}

#[test]
fn a_volume_that_is_not_one_stops_the_projection() {
    let config = resolved_config(PRINTER_TOML);
    let profile = slice_profile(&config, 20);

    let err =
        project_to_print_program(f64::NAN, &config, &profile, created_at(), "0.0.12").unwrap_err();
    assert!(matches!(err, UnprojectablePrint::Volume(_)), "err: {err:?}");
}

#[test]
fn the_creation_time_renders_as_a_date_and_a_wall_clock_time() {
    const SEPARATORS: [(usize, char); 5] = [(4, '-'), (7, '-'), (10, ' '), (13, ':'), (16, ':')];

    let now = creation_time_now();
    let text = now.rendered.as_str();

    assert_eq!(text.len(), 19, "text: {text}");
    for (index, separator) in SEPARATORS {
        assert_eq!(
            text.chars().nth(index),
            Some(separator),
            "position {index} of {text}",
        );
    }
    for (index, character) in text.char_indices() {
        if SEPARATORS.iter().any(|(at, _)| *at == index) {
            continue;
        }
        assert!(
            character.is_ascii_digit(),
            "position {index} of {text} should be a digit",
        );
    }
}

#[test]
fn the_creation_time_counts_the_same_moment_in_seconds() {
    // 2026-01-01, comfortably behind any clock that can build this.
    const A_PAST_MOMENT: u64 = 1_767_225_600;

    let now = creation_time_now();
    let year: i32 = now.rendered.as_str()[..4]
        .parse()
        .expect("4 leading digits");

    assert!(now.unix_sec > A_PAST_MOMENT, "seconds: {}", now.unix_sec);
    // 2 renderings of 1 instant, so the epoch seconds must land in the year the
    // text names.
    let seconds_in_year = 365 * 24 * 60 * 60;
    let years_since_1970 = (now.unix_sec / seconds_in_year) as i32 + 1970;
    assert!(
        (year - years_since_1970).abs() <= 1,
        "text says {year}, seconds say about {years_since_1970}",
    );
}

#[test]
fn slab_top_out_of_range_display_names_the_layer_and_the_height() {
    let err = SlabTopOutOfRange {
        layer_index: 7,
        z_mm: f64::INFINITY,
    };
    let msg = err.to_string();
    assert!(msg.contains("layer 7"), "msg: {msg}");
    assert!(msg.contains("inf"), "msg: {msg}");
}

#[test]
fn a_per_layer_overhead_is_paid_by_every_layer_on_top_of_the_offset() {
    let calibrated = format!(
        "{PRINTER_WITHOUT_TRANSITION_LAYERS_TOML}\n[time_calibration]\nprint_time_offset_sec = 144.0\nper_layer_overhead_sec = 1.14\n",
    );
    let reported = timed_program(&calibrated).print_time_sec.value();
    let expected = SCHEDULE_SEC + 2.0 * 1.14 + 144.0;
    assert!((reported - expected).abs() < 1e-9, "print time: {reported}");
}

/// The Photon Mono M7 Pro profile the app ships, with its measured time
/// calibration.
const SHIPPED_M7_PRO_TOML: &str =
    include_str!("../../../assets/profiles/printers/anycubic-photon-mono-m7-pro.toml");

/// The resin settings of a real 404 layer print on the M7 Pro: 4 bottom
/// layers of 25 s, 2 s after them, half a second before each cure, and 8 mm
/// of travel each way in 2 stages at 6 mm/s.
const M7_PRO_PRINT_MATERIAL_TOML: &str = r#"
[identity]
id = "m7-pro-print"
brand = "Siraya Tech"
family = "standard"
name = "M7 Pro print"
profile_version = "1.0.0"

[intent]
target_layer_height_mm = 0.05

[defaults]
scale_compensation_pct = { x = 0.0, y = 0.0, z = 0.0 }

[per_printer."anycubic-photon-mono-m7-pro"]
normal_exposure_sec = 2.0
bottom_exposure_sec = 25.0
bottom_layer_count = 4
wait_before_cure_sec = 0.5
bottom_wait_before_cure_sec = 0.5
lift_distance_mm = 3.0
lift_speed_mm_min = 360.0
retract_speed_mm_min = 360.0
bottom_lift_distance_mm = 3.0
bottom_lift_speed_mm_min = 360.0
bottom_retract_speed_mm_min = 360.0
second_travel = { lift_distance_mm = 5.0, lift_speed_mm_min = 360.0, retract_speed_mm_min = 360.0 }
bottom_second_travel = { lift_distance_mm = 5.0, lift_speed_mm_min = 360.0, retract_speed_mm_min = 360.0 }
"#;

fn m7_pro_print_time_sec(printer_toml: &str) -> f64 {
    let config = resolved_config_for(printer_toml, M7_PRO_PRINT_MATERIAL_TOML);
    let profile = slice_profile(&config, 404);
    project_to_print_program(SCENE_VOLUME_MM3, &config, &profile, created_at(), "0.0.12")
        .unwrap()
        .print_time_sec
        .value()
}

#[test]
fn the_shipped_m7_pro_estimate_lands_near_a_real_print() {
    // Without the calibration, the schedule alone: the 2248.33 s (37.5 min)
    // the file of that print carried.
    let uncalibrated = SHIPPED_M7_PRO_TOML.replace(
        "print_time_offset_sec = 144.0\nper_layer_overhead_sec = 1.14\n",
        "",
    );
    let schedule = m7_pro_print_time_sec(&uncalibrated);
    assert!((schedule - 2248.33).abs() < 0.01, "schedule: {schedule}");

    // With it, 1.14 s more per layer and 144 s more per print: 47.5 min,
    // where the machine took at most 45.3 from receiving the file to
    // reporting it done.
    let estimate = m7_pro_print_time_sec(SHIPPED_M7_PRO_TOML);
    let expected = schedule + 404.0 * 1.14 + 144.0;
    assert!((estimate - expected).abs() < 1e-6, "estimate: {estimate}");
    assert!(
        (estimate / 60.0 - 47.5).abs() < 0.05,
        "estimate: {estimate}"
    );
}

#[test]
fn a_tilting_vat_lifts_its_bottom_layers_alone() {
    let tilting = PRINTER_TOML.replace(
        "has_camera = false",
        "has_camera = false\ntilting_vat = true",
    );
    let program = program(&tilting, 20);
    let bottom = BOTTOM_LAYER_COUNT as usize;

    for layer in &program.layers[..bottom] {
        assert!(layer.lift.is_some() && layer.retract.is_some());
    }
    for (index, layer) in program.layers.iter().enumerate().skip(bottom) {
        assert_eq!(layer.lift, None, "layer {index}");
        assert_eq!(layer.retract, None, "layer {index}");
        assert_eq!(layer.second_lift, None, "layer {index}");
        assert_eq!(layer.second_retract, None, "layer {index}");
    }
}

#[test]
fn a_vat_that_tilts_its_bottom_layers_too_lifts_no_layer() {
    let tilting = PRINTER_TOML.replace(
        "has_camera = false",
        "has_camera = false
tilting_vat = true
tilts_bottom_layers = true",
    );
    let program = program(&tilting, 20);

    for (index, layer) in program.layers.iter().enumerate() {
        assert_eq!(layer.lift, None, "layer {index}");
        assert_eq!(layer.retract, None, "layer {index}");
    }
}

#[test]
fn a_tilting_vat_spends_a_tilt_where_it_lifted() {
    let lifting = program(PRINTER_TOML, 20);
    let tilting = program(
        &PRINTER_TOML.replace(
            "has_camera = false",
            "has_camera = false\ntilting_vat = true",
        ),
        20,
    );
    assert!(tilting.print_time_sec.value() < lifting.print_time_sec.value());
    assert!(tilting.print_time_sec.value() > 0.0);
}

#[test]
fn layer_times_add_up_to_the_reported_print_time() {
    let calibrated = format!(
        "{PRINTER_WITHOUT_TRANSITION_LAYERS_TOML}\n[time_calibration]\nprint_time_multiplier = 1.5\nprint_time_offset_sec = 30.0\n",
    );
    for program in [
        timed_program(PRINTER_WITHOUT_TRANSITION_LAYERS_TOML),
        timed_program(&calibrated),
    ] {
        let times = crate::layer_times_sec(&program);
        assert_eq!(times.len(), program.layers.len());
        let total: f64 = times.iter().sum();
        assert!((total - program.print_time_sec.value()).abs() < 1e-9);
        // The bottom layer's long light takes longer than the normal one.
        assert!(times[0] > times[1]);
    }
    let speeds =
        crate::layer_lift_speeds_mm_min(&timed_program(PRINTER_WITHOUT_TRANSITION_LAYERS_TOML));
    assert_eq!(speeds.len(), 2);
    assert!(speeds.iter().all(|speed| speed.is_some_and(|v| v > 0.0)));
}
