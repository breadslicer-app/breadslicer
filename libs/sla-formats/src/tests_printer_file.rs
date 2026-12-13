/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

use std::fs;

use sc_print_primitives::{
    AaLevel, BuildVolume, LightPwm, MassG, Mirror, NonEmptyString, NonNegativeFiniteSec,
    PixelResolution, PositiveFiniteMm, PositiveFiniteMmPerMin, PositiveFiniteSec, VolumeMm3,
};
use sc_sl1cer::contour::{ClosedRing, ContourLayer, ContourStack, Polygon};
use sc_sl1cer::geom2d::Point2D;
use sc_sl1cer::profile::{LayerSchedule, PackingMode, SliceProfile};
use tempfile::tempdir;

use crate::error::WriterError;
use crate::print_program::{CreationTime, LayerProgram, MotionStage, PrintProgram};
use crate::printer_file_format::{CtbVariant, GooVersion, PrinterFileFormat};
use crate::raster_setup::RasterSetup;
use crate::write::write_printer_file;

const GOO_V3_0: PrinterFileFormat = PrinterFileFormat::Goo(GooVersion::V3_0);
const CTB_V5: PrinterFileFormat = PrinterFileFormat::Ctb(CtbVariant::PlainV5);
/// `0x12FD0106` little-endian, which opens every plain file at
/// format version 4 and 5.
const CTB_MAGIC: [u8; 4] = [0x06, 0x01, 0xFD, 0x12];
const HEADER_SIZE: usize = 195_477;
const FILE_MAGIC: [u8; 8] = [0x07, 0x00, 0x00, 0x00, 0x44, 0x4C, 0x50, 0x00];

fn mm(value: f64) -> PositiveFiniteMm {
    PositiveFiniteMm::new(value).unwrap()
}

fn raster() -> RasterSetup {
    let profile = SliceProfile::new(
        BuildVolume::new(10.0, 10.0, 100.0).unwrap(),
        PixelResolution::new(20, 20).unwrap(),
        LayerSchedule::uniform(0.1, 0.1, 2).unwrap(),
        Mirror::default(),
        AaLevel::Off,
        PackingMode::None,
    );
    RasterSetup::from_profile(&profile)
}

fn layer(slab_top_mm: f64) -> LayerProgram {
    LayerProgram {
        slab_top_mm: mm(slab_top_mm),
        exposure_sec: PositiveFiniteSec::new(2.5).unwrap(),
        wait_before_cure_sec: NonNegativeFiniteSec::ZERO,
        wait_after_cure_sec: NonNegativeFiniteSec::ZERO,
        wait_after_lift_sec: NonNegativeFiniteSec::ZERO,
        lift: Some(MotionStage {
            distance_mm: mm(5.0),
            speed_mm_min: PositiveFiniteMmPerMin::new(90.0).unwrap(),
        }),
        retract: Some(MotionStage {
            distance_mm: mm(5.0),
            speed_mm_min: PositiveFiniteMmPerMin::new(150.0).unwrap(),
        }),
        second_lift: None,
        second_retract: None,
        light_pwm: LightPwm::FULL,
    }
}

fn program(layer_count: usize) -> PrintProgram {
    PrintProgram {
        raster: raster(),
        machine_name: NonEmptyString::new("Mars 5").unwrap(),
        material_name: NonEmptyString::new("Blu").unwrap(),
        layers: (1..=layer_count)
            .map(|index| layer(0.1 * index as f64))
            .collect(),
        layer_height_mm: mm(0.1),
        bottom_layer_count: 1,
        transition_layer_count: 0,
        volume_mm3: VolumeMm3::ZERO,
        mass_g: MassG::ZERO,
        print_time_sec: NonNegativeFiniteSec::ZERO,
        created_at: CreationTime {
            rendered: NonEmptyString::new("2026-09-04 21:07:00").unwrap(),
            unix_sec: 1_788_721_620,
        },
        slicer_version: "0.0.12",
    }
}

fn stack(layer_count: usize) -> ContourStack {
    let layers = (0..layer_count)
        .map(|index| {
            let ring = ClosedRing::new(vec![
                Point2D::new(-2.0, -2.0),
                Point2D::new(2.0, -2.0),
                Point2D::new(2.0, 2.0),
                Point2D::new(-2.0, 2.0),
            ]);
            let z_mm = 0.1f64.mul_add(index as f64, 0.05);
            ContourLayer::new(z_mm, vec![Polygon::new_unchecked(ring, Vec::new())])
        })
        .collect();
    ContourStack::new_unchecked(layers)
}

#[test]
fn goo_v3_0_writes_a_file_bounded_by_the_magic() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.goo");
    write_printer_file(&stack(2), &out, GOO_V3_0, &program(2), None).unwrap();
    let bytes = fs::read(&out).unwrap();

    assert_eq!(&bytes[0..4], b"V3.0");
    assert_eq!(&bytes[4..12], &FILE_MAGIC);
    assert_eq!(&bytes[bytes.len() - 8..], &FILE_MAGIC);
    assert!(bytes.len() > HEADER_SIZE + 11);
}

#[test]
fn goo_v3_0_overwrites_a_file_that_is_already_there() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.goo");
    fs::write(&out, b"stale").unwrap();
    write_printer_file(&stack(1), &out, GOO_V3_0, &program(1), None).unwrap();

    assert_eq!(&fs::read(&out).unwrap()[0..4], b"V3.0");
}

#[test]
fn ctb_v5_writes_a_file_that_opens_with_its_magic() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.ctb");
    write_printer_file(&stack(2), &out, CTB_V5, &program(2), None).unwrap();
    let bytes = fs::read(&out).unwrap();

    assert_eq!(&bytes[0..4], &CTB_MAGIC);
    assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 5);
    assert_eq!(u32::from_le_bytes(bytes[68..72].try_into().unwrap()), 2);
}

#[test]
fn ctb_v5_overwrites_a_file_that_is_already_there() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.ctb");
    fs::write(&out, b"stale").unwrap();
    write_printer_file(&stack(1), &out, CTB_V5, &program(1), None).unwrap();

    assert_eq!(&fs::read(&out).unwrap()[0..4], &CTB_MAGIC);
}

#[test]
fn a_ctb_program_that_does_not_match_the_stack_leaves_the_target_alone() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.ctb");
    fs::write(&out, b"precious").unwrap();
    let err = write_printer_file(&stack(3), &out, CTB_V5, &program(2), None).unwrap_err();

    assert!(
        matches!(
            err,
            WriterError::ProgramLayerCountMismatch {
                program_layers: 2,
                stack_layers: 3,
            },
        ),
        "{err}",
    );
    assert_eq!(fs::read(&out).unwrap(), b"precious");
}

#[test]
fn a_format_without_a_writer_is_refused_and_writes_nothing() {
    let dir = tempdir().unwrap();
    let format = PrinterFileFormat::Goo(GooVersion::V5_1);
    let out = dir.path().join(format!("{format}.out"));
    let err = write_printer_file(&stack(1), &out, format, &program(1), None).unwrap_err();

    assert!(
        matches!(err, WriterError::PrinterFormatNotImplemented { format: refused } if refused == format),
        "{format}: {err}",
    );
    assert!(!out.exists(), "{format} left a file behind");
}

#[test]
fn a_program_that_does_not_match_the_stack_leaves_the_target_alone() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.goo");
    fs::write(&out, b"precious").unwrap();
    let err = write_printer_file(&stack(3), &out, GOO_V3_0, &program(2), None).unwrap_err();

    assert!(
        matches!(
            err,
            WriterError::ProgramLayerCountMismatch {
                program_layers: 2,
                stack_layers: 3,
            },
        ),
        "{err}",
    );
    assert_eq!(fs::read(&out).unwrap(), b"precious");
}

#[test]
fn a_directory_as_the_output_path_is_refused() {
    let dir = tempdir().unwrap();
    let err = write_printer_file(&stack(1), dir.path(), GOO_V3_0, &program(1), None).unwrap_err();

    assert!(
        matches!(err, WriterError::OutputPathInvalid { .. }),
        "{err}"
    );
}

#[test]
fn the_refusal_names_the_format_a_profile_would_declare() {
    let dir = tempdir().unwrap();
    let err = write_printer_file(&stack(1), dir.path(), GOO_V3_0, &program(1), None).unwrap_err();

    assert!(err.to_string().contains("goo@v3.0"), "{err}");
}

#[test]
fn an_empty_program_writes_a_header_and_a_footer() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("empty.goo");
    write_printer_file(&stack(0), &out, GOO_V3_0, &program(0), None).unwrap();

    assert_eq!(fs::metadata(&out).unwrap().len() as usize, HEADER_SIZE + 11);
}

/// [`program`] with its third layer half as high again as the others.
fn varied_program(layer_count: usize) -> PrintProgram {
    let mut program = program(layer_count);
    for layer in &mut program.layers[2..] {
        layer.slab_top_mm = mm(layer.slab_top_mm.value() + 0.05);
    }
    program
}

#[test]
fn a_format_that_keeps_one_layer_height_refuses_layers_that_vary_it() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.goo");
    assert!(!program(4).varies_layer_height());
    assert!(varied_program(4).varies_layer_height());
    let err = write_printer_file(&stack(4), &out, GOO_V3_0, &varied_program(4), None).unwrap_err();
    assert!(
        matches!(&err, WriterError::PrinterFileUnencodable { reason } if reason.contains("one layer height")),
        "{err}"
    );
    assert!(!out.exists());
}

#[test]
fn ctb_v5_writes_layers_that_vary_their_height() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("job.ctb");
    let format = PrinterFileFormat::Ctb(CtbVariant::PlainV5);
    write_printer_file(&stack(4), &out, format, &varied_program(4), None).unwrap();
    assert!(out.exists());
}

#[test]
fn a_format_not_tried_with_mixing_layers_refuses_them_and_writes_nothing() {
    // #692: only the Anycubic ZIP family writes the layers that mix the
    // resin before the first one, until a print shows another keeps the
    // model where it starts.
    let dir = tempdir().unwrap();
    for format in [GOO_V3_0, CTB_V5] {
        let out = dir.path().join(format!("{format}.out"));
        let mut mixing = program(3);
        mixing.raster = mixing.raster.clone().with_lead_layers(1);
        let err = write_printer_file(&stack(2), &out, format, &mixing, None).unwrap_err();

        assert!(
            matches!(&err, WriterError::PrinterFileUnencodable { reason } if reason.contains("mix the resin")),
            "{format}: {err}",
        );
        assert!(!out.exists(), "{format}");
    }
}
