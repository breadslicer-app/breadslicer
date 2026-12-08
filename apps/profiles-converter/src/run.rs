/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The conversion pipeline.
//!
//! [`run`] ties the pieces together: it dispatches the request's
//! [`SourceFormat`](crate::format::SourceFormat) to the matching reader,
//! reads the input paths into domain profiles, and hands them to the
//! writer. This is the seam where a new source format is wired in, and
//! the only place that pairs a format with its adapter.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::anycubic_wiki::{AnycubicWikiError, AnycubicWikiReader};
use crate::creality_blog::{CrealityBlogError, CrealityBlogReader};
use crate::creality_wiki::{CrealityWikiError, CrealityWikiReader};
use crate::elegoo_settings::{ElegooSettingsError, ElegooSettingsReader};
use crate::format::SourceFormat;
use crate::liqcreate::{LiqcreateError, LiqcreateReader};
use crate::material_curation::{MaterialCuration, MaterialCurationError};
use crate::material_fold::{FoldError, fold};
use crate::phrozen_api::{PhrozenApiError, PhrozenApiReader};
use crate::printer_library::{PrinterLibrary, PrinterLibraryError};
use crate::profile::ConvertedProfile;
use crate::prusa_sla::{PrusaSlaError, PrusaSlaReader};
use crate::reader::ProfileReader;
use crate::request::ConversionRequest;
use crate::siraya_profiles::{SirayaProfilesError, SirayaProfilesReader};
use crate::source_note::SourceNote;
use crate::uvtools_catalog::{UvtoolsCatalogError, UvtoolsCatalogReader};
use crate::writer::{WriteError, WriteReport, write_profiles};

/// Returned by [`run`] when reading a source, opening one of our own
/// inputs, applying our curation, or writing the output fails.
#[derive(Debug)]
pub enum RunError {
    SirayaProfiles(SirayaProfilesError),
    ElegooSettings(ElegooSettingsError),
    AnycubicWiki(AnycubicWikiError),
    CrealityBlog(CrealityBlogError),
    CrealityWiki(CrealityWikiError),
    PhrozenApi(PhrozenApiError),
    Liqcreate(LiqcreateError),
    PrusaSla(PrusaSlaError),
    UvtoolsCatalog(UvtoolsCatalogError),
    PrinterLibrary(PrinterLibraryError),
    MaterialCuration(MaterialCurationError),
    Fold(FoldError),
    Write(WriteError),
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SirayaProfiles(err) => write!(f, "{err}"),
            Self::ElegooSettings(err) => write!(f, "{err}"),
            Self::AnycubicWiki(err) => write!(f, "{err}"),
            Self::CrealityBlog(err) => write!(f, "{err}"),
            Self::CrealityWiki(err) => write!(f, "{err}"),
            Self::PhrozenApi(err) => write!(f, "{err}"),
            Self::Liqcreate(err) => write!(f, "{err}"),
            Self::PrusaSla(err) => write!(f, "{err}"),
            Self::UvtoolsCatalog(err) => write!(f, "{err}"),
            Self::PrinterLibrary(err) => write!(f, "{err}"),
            Self::MaterialCuration(err) => write!(f, "{err}"),
            Self::Fold(err) => write!(f, "{err}"),
            Self::Write(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SirayaProfiles(err) => Some(err),
            Self::ElegooSettings(err) => Some(err),
            Self::AnycubicWiki(err) => Some(err),
            Self::CrealityBlog(err) => Some(err),
            Self::CrealityWiki(err) => Some(err),
            Self::PhrozenApi(err) => Some(err),
            Self::Liqcreate(err) => Some(err),
            Self::PrusaSla(err) => Some(err),
            Self::UvtoolsCatalog(err) => Some(err),
            Self::PrinterLibrary(err) => Some(err),
            Self::MaterialCuration(err) => Some(err),
            Self::Fold(err) => Some(err),
            Self::Write(err) => Some(err),
        }
    }
}

/// What one conversion produced: the per-kind counts of what was
/// written, and what the reader wants the operator to know.
#[derive(Debug)]
pub struct RunReport {
    pub written: WriteReport,
    pub notes: Vec<SourceNote>,
}

/// Convert the request's inputs and write the result into its output
/// root.
pub fn run(request: &ConversionRequest) -> Result<RunReport, RunError> {
    let paths: Vec<&Path> = request.inputs().iter().map(PathBuf::as_path).collect();
    let printers = request
        .printer_library()
        .map(PrinterLibrary::open)
        .transpose()
        .map_err(RunError::PrinterLibrary)?;
    let curation = request
        .material_curation()
        .map(MaterialCuration::open)
        .transpose()
        .map_err(RunError::MaterialCuration)?;
    let reading = match request.format() {
        SourceFormat::SirayaProfiles => {
            let reader = SirayaProfilesReader::consulting(
                printers.iter().flat_map(PrinterLibrary::profiles),
            );
            reader.read(&paths).map_err(RunError::SirayaProfiles)?
        }
        SourceFormat::ElegooSettingsSheet => ElegooSettingsReader
            .read(&paths)
            .map_err(RunError::ElegooSettings)?,
        SourceFormat::AnycubicWikiPage => AnycubicWikiReader
            .read(&paths)
            .map_err(RunError::AnycubicWiki)?,
        SourceFormat::CrealityBlogPost => CrealityBlogReader
            .read(&paths)
            .map_err(RunError::CrealityBlog)?,
        SourceFormat::CrealityWikiPages => CrealityWikiReader
            .read(&paths)
            .map_err(RunError::CrealityWiki)?,
        SourceFormat::PhrozenApi => PhrozenApiReader
            .read(&paths)
            .map_err(RunError::PhrozenApi)?,
        SourceFormat::LiqcreatePages => {
            LiqcreateReader.read(&paths).map_err(RunError::Liqcreate)?
        }
        SourceFormat::PrusaSla => PrusaSlaReader.read(&paths).map_err(RunError::PrusaSla)?,
        SourceFormat::UvtoolsCatalog => {
            let reader = match printers {
                Some(printers) => UvtoolsCatalogReader::consulting(printers),
                None => UvtoolsCatalogReader::without_a_library(),
            };
            reader.read(&paths).map_err(RunError::UvtoolsCatalog)?
        }
    };
    let mut notes = reading.notes;
    // Folding comes first, so the resin a profile joins decides whether
    // it is discarded and what figures it carries.
    let (mut profiles, folded) =
        fold(reading.profiles, curation.as_ref()).map_err(RunError::Fold)?;
    notes.extend(folded);
    notes.extend(discard(&mut profiles, curation.as_ref()));
    notes.extend(curate(&mut profiles, curation.as_ref()));
    let written =
        write_profiles(&profiles, request.out(), request.with_images()).map_err(RunError::Write)?;
    Ok(RunReport { written, notes })
}

/// Drop every material our own curation rejects, reporting each one.
///
/// A source keeps publishing tunings for resins that are no longer
/// worth shipping, and only a person can say which. Dropping them here
/// rather than after the write is what stops a regeneration from
/// resurrecting a profile somebody deleted on purpose. It runs before
/// the curation below, so a dropped resin raises no notes about
/// figures no profile will carry.
fn discard(
    profiles: &mut Vec<ConvertedProfile>,
    curation: Option<&MaterialCuration>,
) -> Vec<SourceNote> {
    let Some(curation) = curation else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    profiles.retain(|profile| {
        let ConvertedProfile::Material(material) = profile else {
            return true;
        };
        let Some(entry) = curation.of(&material.identity.id).filter(|e| e.discarded) else {
            return true;
        };
        notes.push(SourceNote::MaterialDiscarded {
            material: material.identity.id.clone(),
            status: entry.status.as_str(),
        });
        false
    });
    notes
}

/// Fill in what our own curation knows and the sources do not, over
/// every material the read produced.
///
/// This is the pipeline's step rather than a reader's, because what a
/// resin weighs has nothing to do with how any source is read, and
/// every source format needs it. A run that converted no material is
/// told nothing about a missing curation, since there is nothing it
/// could have filled.
fn curate(
    profiles: &mut [ConvertedProfile],
    curation: Option<&MaterialCuration>,
) -> Vec<SourceNote> {
    let mut materials = profiles.iter_mut().filter_map(|profile| match profile {
        ConvertedProfile::Material(material) => Some(material),
        ConvertedProfile::Printer(_) => None,
    });
    let Some(curation) = curation else {
        return match materials.next() {
            Some(_) => vec![SourceNote::NoMaterialCuration],
            None => Vec::new(),
        };
    };
    materials
        .flat_map(|material| curation.apply(material))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use sc_print_primitives::MaterialId;
    use tempfile::tempdir;

    use super::*;
    use crate::cli::RawCliArgs;

    /// A printer library holding one machine, the one the export below is
    /// for.
    const PRINTER_TOML: &str = "\
[identity]
id = \"testcorp-e2e\"
manufacturer = \"TestCorp\"
family = \"Series\"
name = \"E2E\"
profile_version = \"1.0.0\"

[hardware.build_volume]
x_mm = 100.0
y_mm = 100.0
z_mm = 40.0

[hardware.pixel_resolution]
x = 1000
y = 1000

[hardware.pixel_size_microns]
x = 100.0
y = 100.0

[hardware.mirror]
x = true
y = false

[capabilities]
supports_grayscale = true
two_stage_lift = false
has_camera = false

[[capabilities.output_formats]]
format = \"goo\"

[constraints]

[defaults]

[time_calibration]
";

    /// One resin for that machine, as Siraya Tech's older CHITUBOX export
    /// (`.cfg`) lays it out.
    fn export(resin: &str, exposure: f64) -> String {
        let at = format!("@@Siraya Tech - {resin}- 50um@@");
        format!(
            "machineType:TestCorp E2E\nresolutionX:1000\nresolutionY:1000\n\
             machineWidth:100\nmachineDepth:100\n\
             {at}layerHeight:0.05\n{at}normalExposureTime:{exposure}\n\
             {at}bottomLayerExposureTime:25\n{at}bottomLayerCount:5\n\
             {at}normalLayerLiftHeight:7\n{at}normalLayerLiftSpeed:45\n\
             {at}normalLayerDropSpeed:240\n{at}bottomLayerLiftHeight:7\n\
             {at}bottomLayerLiftSpeed:40\n{at}bottomLayerDropSpeed:210\n\
             {at}normalLightIntensityPWM:255\n{at}bottomLightIntensityPWM:255\n"
        )
    }

    /// The folder `dir` with the printer library and `exports`, each under
    /// its file name.
    fn setup(dir: &Path, exports: &[(&str, String)]) -> (PathBuf, Vec<PathBuf>) {
        let library = dir.join("printers-library");
        fs::create_dir_all(library.join("printers")).unwrap();
        fs::write(
            library.join("printers").join("testcorp-e2e.toml"),
            PRINTER_TOML,
        )
        .unwrap();
        let inputs = exports
            .iter()
            .map(|(name, text)| {
                let path = dir.join(name);
                fs::write(&path, text).unwrap();
                path
            })
            .collect();
        (library, inputs)
    }

    fn request(
        inputs: Vec<PathBuf>,
        out: PathBuf,
        library: Option<PathBuf>,
        curation: Option<PathBuf>,
    ) -> ConversionRequest {
        ConversionRequest::from_raw(RawCliArgs {
            format: SourceFormat::SirayaProfiles,
            inputs,
            out,
            with_images: false,
            printer_library: library,
            material_curation: curation,
        })
        .unwrap()
    }

    fn material(id: &str) -> MaterialId {
        MaterialId::new(id).unwrap()
    }

    /// Freezes the exact TOML a resin converts to, so a change of the
    /// reader that alters an emitted value cannot pass unnoticed.
    #[test]
    fn a_resin_converts_to_this_exact_file() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(dir.path(), &[("e2e.cfg", export("Fast (Grey)", 2.0))]);
        let out = dir.path().join("out");

        let report = run(&request(inputs, out.clone(), Some(library), None)).unwrap();

        assert_eq!(report.written.materials, 1);
        assert_eq!(report.notes, vec![SourceNote::NoMaterialCuration]);
        let written =
            fs::read_to_string(out.join("materials").join("siraya-tech-fast-grey.toml")).unwrap();
        assert_eq!(
            written,
            "\
[identity]
id = \"siraya-tech-fast-grey\"
brand = \"Siraya Tech\"
family = \"abs-like\"
name = \"Fast (Grey)\"
profile_version = \"1.0.0\"

[intent]
target_layer_height_mm = 0.05

[defaults]

[physical]

[per_printer.testcorp-e2e]
normal_exposure_sec = 2.0
bottom_exposure_sec = 25.0
bottom_layer_count = 5
lift_distance_mm = 7.0
lift_speed_mm_min = 45.0
retract_speed_mm_min = 240.0
bottom_lift_distance_mm = 7.0
bottom_lift_speed_mm_min = 40.0
bottom_retract_speed_mm_min = 210.0
light_pwm = 100.0
bottom_light_pwm = 100.0
",
        );
    }

    #[test]
    fn without_a_printer_library_nothing_is_read() {
        let dir = tempdir().unwrap();
        let (_, inputs) = setup(dir.path(), &[("e2e.cfg", export("Fast (Grey)", 2.0))]);
        let err = run(&request(inputs, dir.path().join("out"), None, None)).unwrap_err();
        assert!(
            matches!(
                err,
                RunError::SirayaProfiles(SirayaProfilesError::NoPrinterLibrary)
            ),
            "{err}"
        );
    }

    #[test]
    fn an_export_for_a_machine_we_do_not_ship_is_reported() {
        let dir = tempdir().unwrap();
        let other = export("Fast (Grey)", 2.0).replace("TestCorp E2E", "OtherCorp Z9");
        let (library, inputs) = setup(dir.path(), &[("z9.cfg", other)]);

        let report = run(&request(
            inputs,
            dir.path().join("out"),
            Some(library),
            None,
        ))
        .unwrap();

        assert_eq!(report.written.materials, 0);
        assert_eq!(
            report.notes,
            vec![SourceNote::RowsForAMachineWeDoNotShip {
                model: "OtherCorp Z9".into(),
                rows: 1,
            }],
        );
    }

    #[test]
    fn reports_a_read_error_from_a_broken_input() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(dir.path(), &[("broken.cfgx", "{ not json ]".into())]);
        let err = run(&request(
            inputs,
            dir.path().join("out"),
            Some(library),
            None,
        ))
        .unwrap_err();
        assert!(matches!(err, RunError::SirayaProfiles(_)), "{err}");
    }

    /// Our own curation is the only thing that puts a density into a
    /// resin: the exports state none.
    #[test]
    fn our_curation_puts_the_densities_the_source_lacks_into_the_resin() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(dir.path(), &[("e2e.cfg", export("Fast (Grey)", 2.0))]);
        let curated = dir.path().join("materials.toml");
        fs::write(
            &curated,
            "[siraya-tech-fast-grey]\nsource = \"https://example.com/tds\"\nread_on = \"2026-12-07\"\nphysical = { liquid_density_g_per_cm3 = 1.1, cured_density_g_per_cm3 = 1.15 }\n",
        )
        .unwrap();
        let out = dir.path().join("out");

        let report = run(&request(inputs, out.clone(), Some(library), Some(curated))).unwrap();

        assert!(report.notes.is_empty(), "{:?}", report.notes);
        let written =
            fs::read_to_string(out.join("materials").join("siraya-tech-fast-grey.toml")).unwrap();
        assert!(
            written.contains("liquid_density_g_per_cm3 = 1.1\n"),
            "{written}"
        );
        assert!(
            written.contains("cured_density_g_per_cm3 = 1.15\n"),
            "{written}"
        );
    }

    #[test]
    fn a_resin_our_curation_does_not_cover_is_reported() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(dir.path(), &[("e2e.cfg", export("Fast (Grey)", 2.0))]);
        let curated = dir.path().join("materials.toml");
        fs::write(
            &curated,
            "[siraya-tech-other]\nsource = \"s\"\nread_on = \"d\"\n",
        )
        .unwrap();

        let report = run(&request(
            inputs,
            dir.path().join("out"),
            Some(library),
            Some(curated),
        ))
        .unwrap();

        assert_eq!(
            report.notes,
            vec![SourceNote::NoCurationForMaterial {
                material: material("siraya-tech-fast-grey"),
            }],
        );
    }

    #[test]
    fn a_resin_our_curation_discards_is_not_written() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(dir.path(), &[("e2e.cfg", export("Easy (Grey)", 2.0))]);
        let curated = dir.path().join("materials.toml");
        fs::write(
            &curated,
            "[siraya-tech-easy-grey]\nsource = \"s\"\nread_on = \"d\"\nstatus = \"discontinued\"\ndiscarded = true\n",
        )
        .unwrap();
        let out = dir.path().join("out");

        let report = run(&request(inputs, out.clone(), Some(library), Some(curated))).unwrap();

        assert_eq!(report.written.materials, 0);
        assert!(
            !out.join("materials")
                .join("siraya-tech-easy-grey.toml")
                .exists()
        );
        assert_eq!(
            report.notes,
            vec![SourceNote::MaterialDiscarded {
                material: material("siraya-tech-easy-grey"),
                status: "discontinued",
            }],
        );
    }

    #[test]
    fn a_curation_that_does_not_parse_fails_the_run() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(dir.path(), &[("e2e.cfg", export("Fast (Grey)", 2.0))]);
        let curated = dir.path().join("materials.toml");
        fs::write(&curated, "[siraya-tech-fast-grey]\nviscosity = 60\n").unwrap();

        let err = run(&request(
            inputs,
            dir.path().join("out"),
            Some(library),
            Some(curated),
        ))
        .unwrap_err();

        assert!(matches!(err, RunError::MaterialCuration(_)), "{err}");
    }

    /// Our curation, filing a cut-off spelling under the whole name.
    const CURATED_WITH_AN_ALIAS: &str = "\
[siraya-tech-fast-grey]
source = \"https://example.com/tds\"
read_on = \"2026-12-07\"
physical = { cured_density_g_per_cm3 = 1.15 }
aliases = [\"siraya-tech-fast-gr\"]
";

    /// The fold comes before the curation: the resin the second spelling
    /// joins is the one whose figures it ends up carrying.
    #[test]
    fn a_resin_the_source_names_2_ways_is_written_once_under_the_id_we_file_it_under() {
        let dir = tempdir().unwrap();
        let cut = export("Fast (Gr", 2.0);
        let (library, inputs) = setup(
            dir.path(),
            &[("a.cfg", export("Fast (Grey)", 2.0)), ("b.cfg", cut)],
        );
        let curated = dir.path().join("materials.toml");
        fs::write(&curated, CURATED_WITH_AN_ALIAS).unwrap();
        let out = dir.path().join("out");

        let report = run(&request(inputs, out.clone(), Some(library), Some(curated))).unwrap();

        assert_eq!(report.written.materials, 1);
        assert_eq!(
            report.notes,
            vec![SourceNote::MaterialFolded {
                material: material("siraya-tech-fast-gr"),
                into: material("siraya-tech-fast-grey"),
            }],
        );
    }

    #[test]
    fn a_resin_named_2_ways_that_calibrates_one_machine_2_ways_fails_the_run() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(
            dir.path(),
            &[
                ("a.cfg", export("Fast (Grey)", 2.0)),
                ("b.cfg", export("Fast (Gr", 3.6)),
            ],
        );
        let curated = dir.path().join("materials.toml");
        fs::write(&curated, CURATED_WITH_AN_ALIAS).unwrap();
        let out = dir.path().join("out");

        let err = run(&request(inputs, out.clone(), Some(library), Some(curated))).unwrap_err();

        assert!(matches!(err, RunError::Fold(_)), "{err}");
        assert!(
            !out.join("materials").exists(),
            "a refused fold writes nothing"
        );
    }

    /// One machine stated twice for a resin with different values: which
    /// one is meant is unknown, so neither is written.
    #[test]
    fn a_machine_calibrated_2_ways_for_one_resin_is_left_out() {
        let dir = tempdir().unwrap();
        let (library, inputs) = setup(
            dir.path(),
            &[
                ("a.cfg", export("Fast (Grey)", 2.0)),
                ("b.cfg", export("Fast (Grey)", 3.6)),
            ],
        );

        let report = run(&request(
            inputs,
            dir.path().join("out"),
            Some(library),
            None,
        ))
        .unwrap();

        assert_eq!(report.written.materials, 0);
        assert_eq!(
            report.notes,
            vec![SourceNote::RowsDisagree {
                material: material("siraya-tech-fast-grey"),
                printer: sc_print_primitives::PrinterId::new("testcorp-e2e").unwrap(),
            }],
        );
    }
}
