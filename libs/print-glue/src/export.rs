/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! The printer-file export of a finished slice: the full print configuration,
//! its checks against the layers the contours were cut on, and the machine
//! program a printer file carries.

use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;

use sc_print_primitives::{AaLevel, PositiveFiniteMm};
use sc_print_profiles::{
    EffectiveMaterial, PrinterProfile, ResolveError, ResolvedPrintConfig, SceneOverrides, resolve,
    snap_to_z_step,
};
use sc_sl1cer::profile::PackingMode;
use sc_sla_formats::layer_images::lit_layer_count;
use sc_sla_formats::{
    PrintPreviews, PrintProgram, PrinterFileFormat, RasterSetup, WriterError, write_printer_file,
};

use crate::print_program::{UnprojectablePrint, creation_time_now, project_to_print_program};
use crate::projection::project_hardware_to_slice_profile_on;
use crate::slice_plate::PlateContours;

/// A printer-file export ready to write: the contours, the print configuration
/// they were checked against, and the machine program built from both.
#[derive(Debug)]
pub struct ExportJob {
    pub(crate) contours: PlateContours,
    pub(crate) config: ResolvedPrintConfig,
    pub(crate) program: PrintProgram,
    /// What Z anti-aliasing cuts the models from, when the file smooths the
    /// surfaces that face up (#814).
    pub(crate) z_source: Option<ZSource>,
}

/// What Z anti-aliasing cuts a plate's models from (#814): the scene the
/// slice cut, as [`crate::z_layers`] reads it. The cuts are made when the
/// file is written, on the writer's thread.
#[derive(Clone, Debug)]
pub struct ZSource {
    /// The scene the slice cut.
    pub scene: sc_scene::Scene,
    /// The printer it was cut for.
    pub printer: PrinterProfile,
    /// The resin it was cut under.
    pub material: EffectiveMaterial,
    /// The slicing inputs it was cut with.
    pub params: crate::SlicingParams,
    /// The support leaves and the models they stand on, as the slice scaled
    /// them.
    pub owners: crate::SupportOwners,
    /// Every support leaf: kept whole.
    pub supports: Vec<sc_scene::node::NodeId>,
}

impl ExportJob {
    /// Return the resolved print configuration, for a frontend to report the
    /// values no profile supplied.
    pub fn config(&self) -> &ResolvedPrintConfig {
        &self.config
    }

    /// Return the machine program the file will carry: the per-layer
    /// timings and the print time, volume and mass it reports.
    pub fn program(&self) -> &PrintProgram {
        &self.program
    }

    /// The same job with the surfaces that face up smoothed by `z_layers`
    /// (#814), or without Z anti-aliasing for `None`.
    #[must_use]
    pub fn with_z_layers(
        mut self,
        z_layers: Option<std::sync::Arc<sc_sla_formats::z_aa::ZLayers>>,
    ) -> Self {
        self.program.raster = self.program.raster.clone().with_z_layers(z_layers);
        self
    }

    /// The same job with the surfaces that face up smoothed (#814), the
    /// models cut from `source` when the file is written.
    #[must_use]
    pub fn with_z_source(mut self, source: ZSource) -> Self {
        self.z_source = Some(source);
        self
    }

    /// The same job opening with the layers of `mix` (#692): the plate
    /// stirs the resin before the first layer. The print time counts them.
    /// Only a format that [mixes the resin](PrinterFileFormat::mixes_resin)
    /// writes such a job.
    #[must_use]
    pub fn with_resin_mix(mut self, mix: crate::ResinMix) -> Self {
        self.program = crate::print_program::with_resin_mix(
            self.program,
            mix,
            &self.config.printer.time_calibration,
        );
        self
    }

    /// Write the job to `output` as a printer file of `format`.
    pub fn write(
        &self,
        output: &Path,
        format: PrinterFileFormat,
        previews: Option<&PrintPreviews>,
    ) -> Result<(), WriterError> {
        let Some(source) = &self.z_source else {
            return write_printer_file(
                self.contours.stack(),
                output,
                format,
                &self.program,
                previews,
            );
        };
        let z_layers = crate::z_layers(
            &source.scene,
            &source.printer,
            &source.material,
            &source.params,
            &source.owners,
            &source.supports,
            &sc_sl1cer::CancelToken::new(),
        )
        .map_err(|err| WriterError::PrinterFileUnencodable {
            reason: format!("the models could not be cut for Z anti-aliasing: {err}"),
        })?;
        let mut program = self.program.clone();
        program.raster = program
            .raster
            .clone()
            .with_z_layers(z_layers.map(std::sync::Arc::new));
        write_printer_file(self.contours.stack(), output, format, &program, previews)
    }
}

/// Why a slice cannot be exported as a printer file.
#[derive(Clone, Debug, PartialEq)]
pub enum UnexportableSlice {
    /// The full print configuration does not resolve.
    Configuration(ResolveError),
    /// The configuration resolves a layer height other than the one the
    /// contours were cut at.
    LayerHeightMismatch {
        /// The layer height the contours were cut at.
        sliced: PositiveFiniteMm,
        /// The layer height the configuration resolves.
        resolved: PositiveFiniteMm,
    },
    /// The first layer's height is not on the printer's Z step.
    FirstLayerOffZStep {
        /// The first layer's height.
        first_layer: PositiveFiniteMm,
        /// The nearest height on the printer's Z step.
        nearest: PositiveFiniteMm,
    },
    /// The print program cannot be built.
    Program(UnprojectablePrint),
}

impl fmt::Display for UnexportableSlice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(err) => {
                write!(f, "could not resolve the print configuration: {err}")
            }
            Self::LayerHeightMismatch { sliced, resolved } => write!(
                f,
                "the print configuration resolves {resolved} mm layers for contours cut at {sliced} mm",
            ),
            Self::FirstLayerOffZStep {
                first_layer,
                nearest,
            } => write!(
                f,
                "the first layer is {first_layer} mm high, off the printer's Z step; the nearest height on the step is {nearest} mm",
            ),
            Self::Program(err) => write!(f, "cannot describe this print to the machine: {err}"),
        }
    }
}

impl std::error::Error for UnexportableSlice {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Configuration(err) => Some(err),
            Self::Program(err) => Some(err),
            Self::LayerHeightMismatch { .. } | Self::FirstLayerOffZStep { .. } => None,
        }
    }
}

/// Measure the resin `contours` cure on `printer` with `aa_level`, under the
/// raster an export of them rasterises with, and keep it with them: a later
/// [`prepare_export`] of the same contours reads it at once (#115, #434).
/// The perimeters of the same pixels are kept with it, for the window that
/// shows each layer's peel (#240): one rasterisation gives both.
/// Returns the volume, in cubic millimetres.
pub fn measure_cured_resin(
    contours: &PlateContours,
    printer: &PrinterProfile,
    aa_level: AaLevel,
) -> f64 {
    let raster = export_raster(contours, printer, aa_level);
    contours.lit_measures(&raster);
    contours.lit_volume_mm3(&raster)
}

/// The raster an export of `contours` for `printer` with `aa_level` writes
/// its layer images with: the plate, pixels, mirror, panel turn and
/// anti-aliasing of the file (#429). Its pixels for a layer are
/// [`sc_sla_formats::layer_images::layer_pixels`].
pub fn export_raster(
    contours: &PlateContours,
    printer: &PrinterProfile,
    aa_level: AaLevel,
) -> RasterSetup {
    let profile = project_hardware_to_slice_profile_on(
        &printer.hardware,
        contours.schedule().clone(),
        aa_level,
        PackingMode::None,
    );
    RasterSetup::from_profile(&profile).with_panel_rotation(printer.hardware.panel_rotation())
}

/// Prepare the printer-file export of `contours` for the chosen printer and
/// material. The resin it reports is what the layers light (#115, #434),
/// measured once per slice and raster ([`PlateContours::lit_volume_mm3`]).
///
/// `overrides` holds the per-print values the contours were sliced with, such
/// as a requested layer height, and `aa_level` the anti-aliasing level to
/// rasterise with. A caller that holds a slice from an earlier run checks first
/// that the profiles and the scene still give the same contours.
///
/// The layers above the last one that lights a pixel are left out of the job
/// (#309): they print nothing, and a machine can stall on a dark last layer.
/// A plate that lights no pixel at all keeps its layers, which the writers
/// fill with a placeholder pixel each.
///
/// # Errors
///
/// [`UnexportableSlice`] when the full configuration does not resolve, when it
/// resolves another layer height than the contours were cut at, when the first
/// layer is off the printer's Z step, or when the print program cannot be
/// built.
pub fn prepare_export(
    contours: PlateContours,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    overrides: &SceneOverrides,
    aa_level: AaLevel,
    slicer_version: &'static str,
) -> Result<ExportJob, UnexportableSlice> {
    let config = resolve(printer, material, overrides).map_err(UnexportableSlice::Configuration)?;
    let schedule = contours.schedule().clone();
    let sliced = schedule.nominal_layer_height();
    let resolved = config.material_resolved.layer_height_mm;
    if sliced != resolved {
        return Err(UnexportableSlice::LayerHeightMismatch { sliced, resolved });
    }
    let first_layer = schedule.first_layer_height();
    let nearest = snap_to_z_step(&printer.constraints, first_layer);
    if nearest != first_layer {
        return Err(UnexportableSlice::FirstLayerOffZStep {
            first_layer,
            nearest,
        });
    }
    let profile_for = |layers: NonZeroU32| {
        project_hardware_to_slice_profile_on(
            &printer.hardware,
            schedule.truncated(layers),
            aa_level,
            PackingMode::None,
        )
    };
    let total = NonZeroU32::new(schedule.total_layers()).unwrap_or(NonZeroU32::MIN);
    let mut profile = profile_for(total);
    let lit = lit_layer_count(contours.stack(), &RasterSetup::from_profile(&profile));
    let contours = match u32::try_from(lit).ok().and_then(NonZeroU32::new) {
        Some(lit) if lit < total => {
            profile = profile_for(lit);
            contours.truncated(lit)
        }
        _ => contours,
    };
    let volume_mm3 = contours.lit_volume_mm3(&RasterSetup::from_profile(&profile));
    let program = project_to_print_program(
        volume_mm3,
        &config,
        &profile,
        creation_time_now(),
        slicer_version,
    )
    .map_err(UnexportableSlice::Program)?;
    Ok(ExportJob {
        z_source: None,
        contours,
        config,
        program,
    })
}
