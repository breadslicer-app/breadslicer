/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Discriminator for the `slice --target-format` flag value.
//!
//! The flag spans the 2 output vocabularies the writer crate keeps apart, and
//! reaches 1 of its 2 entry points accordingly: `Format` names the slice
//! outputs `write_slice` produces, and `PrinterFileFormat` names the files
//! `write_printer_file` produces for a machine. Someone naming a format on the
//! command line is choosing between all of them at once, so the parsed value
//! carries whichever vocabulary the word landed in.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use sc_print_primitives::{FormatKind, OutputFormatBinding, OutputFormatBindings};
use sc_sla_formats::format::format_from_path;
use sc_sla_formats::{
    AnycubicBinaryVariant, AnycubicZipVariant, Format, OtherFormat, PrinterFileFormat, Sl1Variant,
    UnwritableFamily, printer_file_family_from_path,
};

/// Every spelling the flag accepts, in help-text order. A family name may also
/// carry the revision a profile would declare, as in `ctb@v5`.
pub(crate) const ACCEPTED_TARGET_FORMATS: &str = "svg-per-layer, svg-combined, png-per-layer, 3mf, goo, ctb, cxdlp, anycubic_zip, anycubic_binary, sl1, cxdlpv4, prz, gktwo.ctb@v4, photon@v2, zip, zip@klipper, phz, cws, rgb.cws, xml.cws, svgx, fdg, lgs, lgs30, lgs120, lgs4k, osf, nanodlp, qdt, jxs, n4, n7, zcodex";

/// A `--target-format` flag value: a slice output, a printer file, or the
/// family of one whose revision the printer still has to name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetFormat {
    Slices(Format),
    PrinterFile(PrinterFileFormat),
    PrinterFamily(FormatKind),
}

impl TargetFormat {
    /// Names the target format an output path's extension asks for.
    ///
    /// A printer file's extension names only its family, since 1 extension
    /// covers every revision of a container, except in Anycubic's ZIP and
    /// binary families and Prusa's SL1, where each variant has its own
    /// extension and the extension names it.
    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        if let Some(format) =
            anycubic_format_from_path(path).or_else(|| other_format_from_path(path))
        {
            return Some(Self::PrinterFile(format));
        }
        format_from_path(path)
            .map(Self::Slices)
            .or_else(|| printer_file_family_from_path(path).map(Self::PrinterFamily))
    }

    /// Reports whether the target path is a directory to fill.
    pub(crate) fn is_directory_format(&self) -> bool {
        match self {
            Self::Slices(format) => format.is_directory_format(),
            Self::PrinterFile(_) | Self::PrinterFamily(_) => false,
        }
    }
}

/// Names the Anycubic ZIP or binary variant, or the Prusa SL1 one, an output
/// path's extension is.
fn anycubic_format_from_path(path: &Path) -> Option<PrinterFileFormat> {
    let extension = path.extension()?.to_str()?;
    AnycubicZipVariant::from_extension(extension)
        .map(PrinterFileFormat::AnycubicZip)
        .or_else(|| {
            AnycubicBinaryVariant::from_extension(extension).map(PrinterFileFormat::AnycubicBinary)
        })
        .or_else(|| Sl1Variant::from_extension(extension).map(PrinterFileFormat::Sl1))
}

/// Names the printer file an output path's own extension is, for the formats
/// a printer names by extension alone. A `.zip` names several, so it is left
/// to the printer.
fn other_format_from_path(path: &Path) -> Option<PrinterFileFormat> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    OtherFormat::ALL
        .into_iter()
        .filter(|format| format.extension() != "zip")
        .filter(|format| name.ends_with(&format!(".{}", format.extension())))
        .max_by_key(|format| format.extension().len())
        .map(PrinterFileFormat::Other)
}

impl fmt::Display for TargetFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Slices(format) => format.fmt(f),
            Self::PrinterFile(format) => format.fmt(f),
            Self::PrinterFamily(kind) => f.write_str(kind.as_canonical()),
        }
    }
}

/// A target format with nothing left to resolve, which is what the writers
/// take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettledTarget {
    Slices(Format),
    PrinterFile(PrinterFileFormat),
}

/// Settles `target` against the outputs `declared` by the printer that will run
/// the file, so a bare family name takes the highest revision that printer
/// lists and this build writes.
///
/// A slice output and a format already spelled with its revision pass through:
/// naming a revision outright is how a caller asks for one the printer does not
/// declare.
///
/// # Errors
///
/// [`UnwritableTarget`] when the printer declares no revision of the requested
/// family that this build writes, or when a named revision has no writer yet.
pub(crate) fn settle_for_printer(
    target: TargetFormat,
    declared: &OutputFormatBindings,
) -> Result<SettledTarget, UnwritableTarget> {
    let format = match target {
        TargetFormat::Slices(format) => return Ok(SettledTarget::Slices(format)),
        TargetFormat::PrinterFile(format) => format,
        TargetFormat::PrinterFamily(family) => {
            return PrinterFileFormat::highest_writable(&family, declared)
                .map(SettledTarget::PrinterFile)
                .map_err(|err| {
                    if err.refused.is_empty() {
                        UnwritableTarget::FamilyNotDeclared {
                            err,
                            declared: declared
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", "),
                        }
                    } else {
                        UnwritableTarget::NoneWritable(err)
                    }
                });
        }
    };
    if format.has_writer() {
        Ok(SettledTarget::PrinterFile(format))
    } else {
        Err(UnwritableTarget::NoWriter(format))
    }
}

/// Returned when a target format gives no printer file this build writes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum UnwritableTarget {
    FamilyNotDeclared {
        err: UnwritableFamily,
        declared: String,
    },
    NoneWritable(UnwritableFamily),
    NoWriter(PrinterFileFormat),
}

impl fmt::Display for UnwritableTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FamilyNotDeclared { err, declared } => {
                write!(f, "{err}; it declares: {declared}")
            }
            Self::NoneWritable(err) => err.fmt(f),
            Self::NoWriter(format) => {
                write!(f, "this build has no writer for \"{format}\" yet")
            }
        }
    }
}

impl std::error::Error for UnwritableTarget {}

/// Returned when a flag value names no output this build writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UnknownTargetFormat {
    value: String,
}

impl fmt::Display for UnknownTargetFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown target format \"{}\"; expected one of: {ACCEPTED_TARGET_FORMATS}",
            self.value,
        )
    }
}

impl std::error::Error for UnknownTargetFormat {}

impl FromStr for TargetFormat {
    type Err = UnknownTargetFormat;

    /// Parses a `--target-format` flag value. A bare family name defers the
    /// revision to the printer, which declares one. Spelling the revision after
    /// it, as in `ctb@v5`, names the format outright and overrides whatever the
    /// printer declares.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(format) = Format::from_str(s) {
            return Ok(Self::Slices(format));
        }
        let unknown = || UnknownTargetFormat {
            value: s.to_owned(),
        };
        let binding = OutputFormatBinding::from_str(s).map_err(|_| unknown())?;
        match binding.version {
            Some(_) => PrinterFileFormat::from_binding(&binding)
                .map(Self::PrinterFile)
                .map_err(|_| unknown()),
            None if matches!(
                binding.format,
                FormatKind::Goo
                    | FormatKind::Ctb
                    | FormatKind::Cxdlp
                    | FormatKind::AnycubicZip
                    | FormatKind::AnycubicBinary
                    | FormatKind::Sl1
            ) =>
            {
                Ok(Self::PrinterFamily(binding.format))
            }
            None => match &binding.format {
                FormatKind::Unknown(family) => OtherFormat::from_declared(family, None)
                    .map(|format| Self::PrinterFile(PrinterFileFormat::Other(format)))
                    .ok_or_else(unknown),
                _ => Err(unknown()),
            },
        }
    }
}

#[cfg(test)]
mod target_format_tests {
    use std::path::PathBuf;

    use sc_print_primitives::NonEmptyString;
    use sc_sla_formats::{CtbVariant, GooVersion};

    use super::*;

    fn goo_v3_0() -> TargetFormat {
        TargetFormat::from_str("goo@v3.0").unwrap()
    }

    fn binding(family: &str, version: Option<&str>) -> OutputFormatBinding {
        OutputFormatBinding {
            format: FormatKind::from_canonical(family),
            version: version.map(|v| NonEmptyString::new(v).unwrap()),
        }
    }

    fn declared(bindings: &[OutputFormatBinding]) -> OutputFormatBindings {
        let mut iter = bindings.iter().cloned();
        let mut out = OutputFormatBindings::new(iter.next().expect("at least one binding"));
        for binding in iter {
            out.push(binding);
        }
        out
    }

    #[test]
    fn every_slice_output_name_parses_into_the_slice_vocabulary() {
        for (name, format) in [
            ("svg-per-layer", Format::SvgPerLayer),
            ("svg-combined", Format::SvgCombined),
            ("png-per-layer", Format::PngPerLayer),
            ("3mf", Format::ThreeMf),
        ] {
            assert_eq!(
                TargetFormat::from_str(name),
                Ok(TargetFormat::Slices(format)),
                "{name}",
            );
        }
    }

    #[test]
    fn a_bare_family_name_leaves_the_revision_to_the_printer() {
        assert_eq!(
            TargetFormat::from_str("goo"),
            Ok(TargetFormat::PrinterFamily(FormatKind::Goo)),
        );
        assert_eq!(
            TargetFormat::from_str("ctb"),
            Ok(TargetFormat::PrinterFamily(FormatKind::Ctb)),
        );
        assert_eq!(
            TargetFormat::from_str("cxdlp"),
            Ok(TargetFormat::PrinterFamily(FormatKind::Cxdlp)),
        );
        assert_eq!(
            TargetFormat::from_str("anycubic_zip"),
            Ok(TargetFormat::PrinterFamily(FormatKind::AnycubicZip)),
        );
        assert_eq!(
            TargetFormat::from_str("anycubic_binary"),
            Ok(TargetFormat::PrinterFamily(FormatKind::AnycubicBinary)),
        );
        assert_eq!(
            TargetFormat::from_str("sl1"),
            Ok(TargetFormat::PrinterFamily(FormatKind::Sl1)),
        );
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.sl1s")),
            Some(TargetFormat::PrinterFile(PrinterFileFormat::Sl1(
                Sl1Variant::Sl1s
            ))),
        );
    }

    #[test]
    fn the_formats_ported_from_uvtools_settle_once_installed() {
        bread_sla_formats_uvtools::install();
        // The first revision a printer lists is its default: the Halot One
        // lists v2, the dialect of the files it prints from.
        for (listed, first) in [
            (["v2", "v3"], sc_sla_formats::CxdlpVersion::V2),
            (["v3", "v2"], sc_sla_formats::CxdlpVersion::V3),
        ] {
            let halot = declared(&listed.map(|version| binding("cxdlp", Some(version))));
            assert_eq!(
                settle_for_printer(TargetFormat::from_str("cxdlp").unwrap(), &halot),
                Ok(SettledTarget::PrinterFile(PrinterFileFormat::Cxdlp(first))),
                "{listed:?}",
            );
        }
        let m7_pro = declared(&[binding("anycubic_zip", Some("pwsz"))]);
        assert_eq!(
            settle_for_printer(TargetFormat::from_str("anycubic_zip").unwrap(), &m7_pro),
            Ok(SettledTarget::PrinterFile(PrinterFileFormat::AnycubicZip(
                AnycubicZipVariant::Pwsz
            ))),
        );
        let mono_x = declared(&[binding("anycubic_binary", Some("pwmx"))]);
        assert_eq!(
            settle_for_printer(TargetFormat::from_str("anycubic_binary").unwrap(), &mono_x),
            Ok(SettledTarget::PrinterFile(
                PrinterFileFormat::AnycubicBinary(AnycubicBinaryVariant::Pwmx)
            )),
        );
    }

    #[test]
    fn a_family_spelled_with_its_revision_names_the_format_outright() {
        for spelling in [
            "goo@v3.0",
            "goo@v5.1",
            "ctb@v5",
            "ctb@v5-encrypted",
            "cxdlp@v2",
            "cxdlp@v3",
            "anycubic_zip@pwsz",
            "anycubic_zip@pm7",
            "anycubic_zip@pm7m",
            "anycubic_zip@pp1",
            "anycubic_binary@pwmx",
            "anycubic_binary@pws",
            "anycubic_binary@m5sp",
        ] {
            assert!(
                matches!(
                    TargetFormat::from_str(spelling),
                    Ok(TargetFormat::PrinterFile(_)),
                ),
                "{spelling}",
            );
        }
        assert_eq!(goo_v3_0().to_string(), "goo@v3.0");
    }

    #[test]
    fn a_revision_no_container_here_names_is_refused() {
        for spelling in ["goo@v9", "ctb@v1", "sl1@v1", "goo@", "@v3.0"] {
            assert!(TargetFormat::from_str(spelling).is_err(), "{spelling}");
        }
    }

    #[test]
    fn parsing_is_case_sensitive() {
        assert!(TargetFormat::from_str("GOO").is_err());
        assert!(TargetFormat::from_str("SVG-Combined").is_err());
    }

    #[test]
    fn a_family_this_build_has_no_container_for_is_refused() {
        for name in ["future_format", "pwmx"] {
            assert!(TargetFormat::from_str(name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_bare_family_takes_the_revision_the_printer_declares() {
        let declared = declared(&[binding("ctb", Some("v5"))]);

        assert_eq!(
            settle_for_printer(TargetFormat::from_str("ctb").unwrap(), &declared),
            Ok(SettledTarget::PrinterFile(PrinterFileFormat::Ctb(
                CtbVariant::PlainV5
            ))),
        );
    }

    #[test]
    fn a_printer_declaring_two_families_answers_for_the_one_asked_about() {
        let declared = declared(&[
            binding("ctb", Some("v5-encrypted")),
            binding("goo", Some("v3.0")),
        ]);

        assert_eq!(
            settle_for_printer(TargetFormat::from_str("goo").unwrap(), &declared),
            Ok(SettledTarget::PrinterFile(PrinterFileFormat::Goo(
                GooVersion::V3_0
            ))),
        );
    }

    #[test]
    fn a_bare_family_takes_the_highest_revision_this_build_writes() {
        let declared = declared(&[binding("goo", Some("v5.1")), binding("goo", Some("v3.0"))]);

        assert_eq!(
            settle_for_printer(TargetFormat::from_str("goo").unwrap(), &declared),
            Ok(SettledTarget::PrinterFile(PrinterFileFormat::Goo(
                GooVersion::V3_0
            ))),
        );
    }

    #[test]
    fn a_bare_ctb_takes_the_encrypted_revision_when_both_are_listed() {
        let declared = declared(&[
            binding("ctb", Some("v5")),
            binding("ctb", Some("v5-encrypted")),
        ]);

        assert_eq!(
            settle_for_printer(TargetFormat::from_str("ctb").unwrap(), &declared),
            Ok(SettledTarget::PrinterFile(PrinterFileFormat::Ctb(
                CtbVariant::EncryptedV5
            ))),
        );
    }

    #[test]
    fn a_family_the_printer_does_not_declare_names_what_it_does() {
        let declared = declared(&[binding("goo", Some("v3.0"))]);
        let err = settle_for_printer(TargetFormat::from_str("ctb").unwrap(), &declared)
            .unwrap_err()
            .to_string();

        assert!(err.contains("no \"ctb\""), "{err}");
        assert!(err.contains("goo@v3.0"), "{err}");
    }

    #[test]
    fn a_declared_revision_without_a_writer_is_refused_by_name() {
        let declared = declared(&[binding("goo", Some("v5.1"))]);
        let err = settle_for_printer(TargetFormat::from_str("goo").unwrap(), &declared)
            .unwrap_err()
            .to_string();

        assert!(err.contains("goo@v5.1"), "{err}");
    }

    #[test]
    fn a_declared_revision_this_build_cannot_name_is_refused() {
        let declared = declared(&[binding("ctb", Some("v9"))]);

        assert!(settle_for_printer(TargetFormat::from_str("ctb").unwrap(), &declared).is_err(),);
    }

    #[test]
    fn a_spelled_revision_overrides_what_the_printer_declares() {
        let declared = declared(&[binding("ctb", Some("v5-encrypted"))]);

        assert_eq!(
            settle_for_printer(TargetFormat::from_str("ctb@v5").unwrap(), &declared),
            Ok(SettledTarget::PrinterFile(PrinterFileFormat::Ctb(
                CtbVariant::PlainV5
            ))),
        );
    }

    #[test]
    fn a_slice_output_settles_to_itself_whatever_the_printer_declares() {
        let declared = declared(&[binding("ctb", Some("v5-encrypted"))]);

        assert_eq!(
            settle_for_printer(TargetFormat::Slices(Format::PngPerLayer), &declared),
            Ok(SettledTarget::Slices(Format::PngPerLayer)),
        );
    }

    #[test]
    fn the_failure_names_the_value_and_every_accepted_spelling() {
        let message = TargetFormat::from_str("xyz").unwrap_err().to_string();
        assert!(message.contains("xyz"), "message: {message}");
        for accepted in ACCEPTED_TARGET_FORMATS.split(", ") {
            assert!(message.contains(accepted), "{accepted} in: {message}");
        }
    }

    #[test]
    fn a_format_named_by_its_extension_is_its_printer_file() {
        let v4 = TargetFormat::PrinterFile(PrinterFileFormat::Other(OtherFormat::Cxdlpv4));
        assert_eq!(TargetFormat::from_str("cxdlpv4"), Ok(v4.clone()));
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("out/mini.cxdlpv4")),
            Some(v4)
        );
    }

    #[test]
    fn every_accepted_spelling_parses() {
        for accepted in ACCEPTED_TARGET_FORMATS.split(", ") {
            assert!(TargetFormat::from_str(accepted).is_ok(), "{accepted}");
        }
    }

    #[test]
    fn a_slice_output_extension_infers_its_own_vocabulary() {
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.svg")),
            Some(TargetFormat::Slices(Format::SvgCombined)),
        );
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.slices.3mf")),
            Some(TargetFormat::Slices(Format::ThreeMf)),
        );
    }

    #[test]
    fn a_printer_file_extension_infers_its_family_and_no_revision() {
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.goo")),
            Some(TargetFormat::PrinterFamily(FormatKind::Goo)),
        );
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.ctb")),
            Some(TargetFormat::PrinterFamily(FormatKind::Ctb)),
        );
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.cxdlp")),
            Some(TargetFormat::PrinterFamily(FormatKind::Cxdlp)),
        );
    }

    #[test]
    fn an_anycubic_zip_extension_names_its_variant() {
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.pwsz")),
            Some(TargetFormat::PrinterFile(PrinterFileFormat::AnycubicZip(
                AnycubicZipVariant::Pwsz
            ))),
        );
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.PM7M")),
            Some(TargetFormat::PrinterFile(PrinterFileFormat::AnycubicZip(
                AnycubicZipVariant::Pm7m
            ))),
        );
    }

    #[test]
    fn an_anycubic_binary_extension_names_its_variant() {
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.pwmx")),
            Some(TargetFormat::PrinterFile(
                PrinterFileFormat::AnycubicBinary(AnycubicBinaryVariant::Pwmx)
            )),
        );
        assert_eq!(
            TargetFormat::from_path(&PathBuf::from("plate.M5SP")),
            Some(TargetFormat::PrinterFile(
                PrinterFileFormat::AnycubicBinary(AnycubicBinaryVariant::M5sp)
            )),
        );
    }

    #[test]
    fn an_extension_no_writer_claims_infers_nothing() {
        assert_eq!(TargetFormat::from_path(&PathBuf::from("plate.stl")), None);
        assert_eq!(TargetFormat::from_path(&PathBuf::from("plate")), None);
    }

    #[test]
    fn only_the_per_layer_slice_outputs_fill_a_directory() {
        assert!(TargetFormat::Slices(Format::SvgPerLayer).is_directory_format());
        assert!(TargetFormat::Slices(Format::PngPerLayer).is_directory_format());
        assert!(!TargetFormat::Slices(Format::SvgCombined).is_directory_format());
        assert!(!TargetFormat::Slices(Format::ThreeMf).is_directory_format());
        assert!(!goo_v3_0().is_directory_format());
        assert!(!TargetFormat::PrinterFamily(FormatKind::Ctb).is_directory_format());
    }

    #[test]
    fn a_target_renders_the_way_it_was_named() {
        assert_eq!(goo_v3_0().to_string(), "goo@v3.0");
        assert_eq!(
            TargetFormat::PrinterFamily(FormatKind::Ctb).to_string(),
            "ctb",
        );
        assert_eq!(
            TargetFormat::Slices(Format::PngPerLayer).to_string(),
            "png-per-layer",
        );
    }
}
