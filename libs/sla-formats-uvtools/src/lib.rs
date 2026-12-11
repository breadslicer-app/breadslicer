/*
 * SPDX-FileCopyrightText: 2020-2026 PTRTECH, Tiago Conceição (sn4k3) and UVtools contributors
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 *
 * Part of the Rust port of UVtools file formats for Breadslicer. The formats
 * written here are ported from UVtools (https://github.com/sn4k3/UVtools),
 * v7.1.1, commit 8b5c91fd41b60bd6265ba1c1f2b2b64636b873e8, and modified for
 * Breadslicer; each module names the UVtools file it ports. See NOTICE.
 *
 * This program is free software: you can redistribute it and/or modify it
 * under the terms of the GNU Affero General Public License as published by the
 * Free Software Foundation, either version 3 of the License, or (at your
 * option) any later version. It is distributed WITHOUT ANY WARRANTY; see the
 * GNU Affero General Public License (LICENSE.md) for details.
 */

//! Printer-file writers ported from UVtools.
//!
//! `sc-sla-formats` names these formats and stays free of their code, since it
//! is published under a different license. This crate encodes them and plugs
//! into it at run time: call [`install`] once at start-up, and from then on
//! [`sc_sla_formats::PrinterFileFormat::has_writer`] reports them writable and
//! [`sc_sla_formats::write_printer_file`] writes them.
//!
//! - [`cxdlp`]: Creality CXDLP, versions 2 and 3 (Halot One, One Pro, One
//!   Plus, ...).
//! - [`anycubic_zip`]: the Anycubic ZIP family (`.pwsz` for the Photon Mono M7
//!   Pro, `.pm7` for the M7, `.pm7m` for the M7 Max, `.pm4u`, `.pp1`,
//!   `.pp1m`).
//! - [`anycubic_binary`]: the Anycubic binary family (`.pwmx`, `.pwma`, `.pm3`,
//!   `.pws` and the rest Photon Workshop wrote before the ZIP).
//! - [`ctb_legacy`]: ChiTuBox CTB versions 2 to 4 (version 5 is written by
//!   `sc-sla-formats` itself), and version 4 for the UniFormation GKtwo
//!   (`.gktwo.ctb`), and the layout before it for the Anycubic Photon
//!   (`.photon`).
//! - [`sl1`]: Prusa's SL1 archive (`.sl1` for the SL1, `.sl1s` for the SL1S).
//! - [`cxdlpv4`]: Creality CXDLP version 4 (Halot Mage, Mage S, Play, R6 and
//!   the Halot X1 family).
//! - [`chitubox_zip`]: ChiTuBox's ZIP of layer images and G-code (Phrozen
//!   Sonic and Shuffle, Wanhao CGR and D8, Kelant S400), and its Klipper
//!   layout ([`klipper_zip`], UnizMaker IBEE).
//! - [`cws`]: Creation Workshop's CWS, `.cws` and `.rgb.cws` for NovaMaker
//!   (Nova3D) and `.xml.cws` for the Wanhao D7.
//! - [`svgx`]: FlashForge's SVGX, layers as vector outlines (FlashForge Foto,
//!   Focus, Hunter, Explorer Max; Voxelab Proxima 6).
//! - [`lgs`]: Longer's LGS (Orange 10, 30, 120 and 4K).
//! - [`fdg`]: Voxelab's FDG (Ceres 8.9, Polaris 5.5, Proxima 6) and ChiTuBox's
//!   PHZ (Phrozen Sonic Mini).
//! - [`jxs`]: UniFormation's JXS (GKone).
//! - [`zcodex`]: Z-Suite's ZCodex (Zortrax Inkspire).
//! - [`anet`]: Anet's `.n4` and `.n7`.
//! - [`qdt`]: Emake3D's QDT (Galaxy 1).
//! - [`nanodlp`]: NanoDLP's plate export (Concepts3D Athena 8K and 12K).
//! - [`osf`]: Vlare's OSF (Peopoly Phenom Forge and XXL v2).
//! - [`goo_v5`]: Elegoo's GOO V5.1 (Jupiter 2).
//!
//! [`read`] decodes them back, for tests and for checking a written file.

pub mod anet;
pub mod anycubic_binary;
pub mod anycubic_zip;
pub mod chitubox_zip;
pub mod ctb_legacy;
pub mod cws;
pub mod cxdlp;
pub mod cxdlpv4;
pub mod fdg;
mod gcode;
pub mod goo_v5;
pub mod jxs;
pub mod klipper_zip;
mod layer_stats;
pub mod lgs;
pub mod nanodlp;
pub mod osf;
mod program;
mod pw0;
mod pws;
pub mod qdt;
pub mod read;
mod resample;
pub mod sl1;
mod stream_zip;
pub mod svgx;
pub mod zcodex;

use sc_sl1cer::contour::ContourStack;
use sc_sla_formats::{
    CtbVariant, GooVersion, OtherFormat, PreviewSizes, PrintPreviews, PrintProgram,
    PrinterFileFormat, PrinterFileSink, PrinterFileWriter, RasterSetup, WriteFailure,
};

/// The writer this crate installs.
#[derive(Debug)]
struct UvtoolsWriters;

static WRITERS: UvtoolsWriters = UvtoolsWriters;

impl PrinterFileWriter for UvtoolsWriters {
    fn writes(&self, format: PrinterFileFormat) -> bool {
        matches!(
            format,
            PrinterFileFormat::Ctb(CtbVariant::V2 | CtbVariant::V3 | CtbVariant::V4)
                | PrinterFileFormat::Goo(GooVersion::V5_1)
                | PrinterFileFormat::Cxdlp(_)
                | PrinterFileFormat::AnycubicZip(_)
                | PrinterFileFormat::AnycubicBinary(_)
                | PrinterFileFormat::Sl1(_)
                | PrinterFileFormat::Other(
                    OtherFormat::Cxdlpv4
                        | OtherFormat::GktwoCtb
                        | OtherFormat::ChituboxZip
                        | OtherFormat::KlipperZip
                        | OtherFormat::Cws
                        | OtherFormat::RgbCws
                        | OtherFormat::XmlCws
                        | OtherFormat::Svgx
                        | OtherFormat::Lgs
                        | OtherFormat::Lgs30
                        | OtherFormat::Lgs120
                        | OtherFormat::Lgs4k
                        | OtherFormat::Fdg
                        | OtherFormat::Photon
                        | OtherFormat::Jxs
                        | OtherFormat::Zcodex
                        | OtherFormat::AnetN4
                        | OtherFormat::AnetN7
                        | OtherFormat::Qdt
                        | OtherFormat::Phz
                        | OtherFormat::NanoDlp
                        | OtherFormat::Osf
                )
        )
    }

    fn preview_sizes(&self, format: PrinterFileFormat) -> Option<PreviewSizes> {
        match format {
            PrinterFileFormat::Ctb(CtbVariant::V2 | CtbVariant::V3 | CtbVariant::V4)
            | PrinterFileFormat::Other(OtherFormat::GktwoCtb | OtherFormat::Photon) => {
                Some(sc_sla_formats::ctb::PREVIEW_SIZES)
            }
            PrinterFileFormat::Goo(GooVersion::V5_1) => Some(goo_v5::PREVIEW_SIZES),
            PrinterFileFormat::Cxdlp(_) => Some(cxdlp::PREVIEW_SIZES),
            PrinterFileFormat::AnycubicZip(_) => Some(anycubic_zip::PREVIEW_SIZES),
            PrinterFileFormat::AnycubicBinary(_) => Some(anycubic_binary::PREVIEW_SIZES),
            PrinterFileFormat::Sl1(_) => Some(sl1::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::Cxdlpv4) => Some(cxdlpv4::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::ChituboxZip) => Some(chitubox_zip::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::KlipperZip) => Some(klipper_zip::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::Svgx) => Some(svgx::PREVIEW_SIZES),
            PrinterFileFormat::Other(
                OtherFormat::Lgs | OtherFormat::Lgs30 | OtherFormat::Lgs120 | OtherFormat::Lgs4k,
            ) => Some(lgs::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::Fdg | OtherFormat::Phz) => {
                Some(fdg::PREVIEW_SIZES)
            }
            PrinterFileFormat::Other(OtherFormat::Zcodex) => Some(zcodex::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::NanoDlp) => Some(nanodlp::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::Osf) => Some(osf::PREVIEW_SIZES),
            PrinterFileFormat::Other(OtherFormat::AnetN4 | OtherFormat::AnetN7) => {
                Some(anet::PREVIEW_SIZES)
            }
            _ => None,
        }
    }

    fn stored_grey(&self, format: PrinterFileFormat, raster: &RasterSetup, grey: u8) -> u8 {
        match format {
            PrinterFileFormat::Ctb(CtbVariant::V2 | CtbVariant::V3 | CtbVariant::V4)
            | PrinterFileFormat::Other(OtherFormat::GktwoCtb) => {
                sc_sla_formats::ctb::rle7::stored_grey(grey)
            }
            PrinterFileFormat::Goo(GooVersion::V5_1) => goo_v5::stored_grey(grey),
            PrinterFileFormat::AnycubicZip(_) => pw0::stored_grey(grey),
            PrinterFileFormat::AnycubicBinary(variant) => {
                if anycubic_binary::uses_bit_planes(variant) {
                    pws::quantise(grey, raster.aa().factor())
                } else {
                    pw0::stored_grey(grey)
                }
            }
            PrinterFileFormat::Other(OtherFormat::Cxdlpv4) => {
                let resolution = raster.panel_resolution();
                if cxdlpv4::is_pixel_pair_panel((resolution.x(), resolution.y())) {
                    cxdlpv4::pixel_pair_grey(grey)
                } else {
                    sc_sla_formats::ctb::rle7::stored_grey(grey)
                }
            }
            PrinterFileFormat::Other(
                OtherFormat::Lgs | OtherFormat::Lgs30 | OtherFormat::Lgs120 | OtherFormat::Lgs4k,
            ) => lgs::stored_grey(grey),
            PrinterFileFormat::Other(OtherFormat::Fdg | OtherFormat::Phz) => fdg::stored_grey(grey),
            PrinterFileFormat::Other(
                OtherFormat::AnetN4 | OtherFormat::AnetN7 | OtherFormat::Qdt,
            ) => anet::stored_grey(grey),
            PrinterFileFormat::Other(OtherFormat::Osf) => osf::stored_grey(grey),
            PrinterFileFormat::Other(OtherFormat::Photon) => {
                ctb_legacy::cbddlp_stored_grey(u32::from(raster.aa().factor()), grey)
            }
            _ => grey,
        }
    }

    fn write(
        &self,
        format: PrinterFileFormat,
        program: &PrintProgram,
        previews: Option<&PrintPreviews>,
        stack: &ContourStack,
        out: &mut dyn PrinterFileSink,
    ) -> Result<(), WriteFailure> {
        match format {
            PrinterFileFormat::Ctb(
                variant @ (CtbVariant::V2 | CtbVariant::V3 | CtbVariant::V4),
            ) => ctb_legacy::write_file(variant, program, previews, stack, out),
            PrinterFileFormat::Cxdlp(version) => {
                cxdlp::write_file(version, program, previews, stack, out)
            }
            PrinterFileFormat::AnycubicZip(variant) => {
                anycubic_zip::write_file(variant, program, previews, stack, out)
            }
            PrinterFileFormat::AnycubicBinary(variant) => {
                anycubic_binary::write_file(variant, program, previews, stack, out)
            }
            PrinterFileFormat::Sl1(variant) => {
                sl1::write_file(variant, program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Cxdlpv4) => {
                cxdlpv4::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::GktwoCtb) => {
                ctb_legacy::write_gktwo(program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::ChituboxZip) => {
                chitubox_zip::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::KlipperZip) => {
                klipper_zip::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Cws) => {
                cws::write_file(cws::CwsVariant::Cws, program, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::RgbCws) => {
                cws::write_file(cws::CwsVariant::Rgb, program, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::XmlCws) => {
                cws::write_file(cws::CwsVariant::Xml, program, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Svgx) => {
                svgx::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Other(
                other @ (OtherFormat::Lgs
                | OtherFormat::Lgs30
                | OtherFormat::Lgs120
                | OtherFormat::Lgs4k),
            ) => lgs::write_file(other, program, previews, stack, out),
            PrinterFileFormat::Other(OtherFormat::Fdg) => {
                fdg::write_file(fdg::Variant::Fdg, program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Phz) => {
                fdg::write_file(fdg::Variant::Phz, program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Photon) => {
                ctb_legacy::write_photon(program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Jxs) => jxs::write_file(program, stack, out),
            PrinterFileFormat::Other(OtherFormat::Zcodex) => {
                zcodex::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Other(other @ (OtherFormat::AnetN4 | OtherFormat::AnetN7)) => {
                anet::write_file(other, program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::Qdt) => qdt::write_file(program, stack, out),
            PrinterFileFormat::Other(OtherFormat::Osf) => {
                osf::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Goo(GooVersion::V5_1) => {
                goo_v5::write_file(program, previews, stack, out)
            }
            PrinterFileFormat::Other(OtherFormat::NanoDlp) => {
                nanodlp::write_file(program, previews, stack, out)
            }
            other => Err(WriteFailure::Unencodable(format!(
                "\"{other}\" is not a format ported from UVtools"
            ))),
        }
    }
}

/// Installs this crate's writers into `sc-sla-formats`, for the rest of the
/// process. Calling it again changes nothing.
pub fn install() {
    sc_sla_formats::install_printer_file_writer(&WRITERS);
}

#[cfg(test)]
mod test_fixture;
#[cfg(test)]
mod tests_install;
