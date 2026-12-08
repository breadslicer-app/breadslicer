/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Siraya Tech's resin settings, as material profiles.
//!
//! Siraya Tech publishes its settings as CHITUBOX exports, one per printer
//! (`siraya.tech/pages/print-settings-download`, "Chitubox - 50um
//! Profiles"): a `.cfgx`, or for older machines the `.cfg` before it. Each
//! holds the printer and one resin profile per resin, named
//! `Siraya Tech - <resin>- 50um`. The inputs are those files, unzipped. The
//! printer is ours by its name and, to be sure, its panel; a file for a
//! machine we do not ship is noted and left out.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use sc_print_primitives::{MaterialId, NonEmptyString, PositiveFiniteMm, PrinterId};
use sc_print_profiles::import::{
    ImportError, ImportedPrinter, printer_named_in, read_chitubox, read_chitubox_cfg,
};
use sc_print_profiles::{
    CalibrationTarget, MaterialDefaults, MaterialIdentity, MaterialIntent, MaterialPhysical,
    MaterialProfile, PrinterProfile,
};
use semver::Version;

use crate::elegoo_settings::slug;
use crate::profile::ConvertedProfile;
use crate::reader::{ProfileReader, SourceReading};
use crate::source_note::SourceNote;

/// The brand every profile is filed under.
const BRAND: &str = "Siraya Tech";

/// Machines an export names otherwise than our profile does. Phrozen's 12K
/// upgrade kit of the Mighty 8K is our Mighty 12K Upgrade.
const NAMED_OTHERWISE: [(&str, &str); 1] = [("sonicmighty12k", "phrozen-sonic-mighty-12k-upgrade")];

/// Reads Siraya Tech's CHITUBOX exports against the printers we ship.
#[derive(Clone, Debug)]
pub struct SirayaProfilesReader {
    /// Each printer we ship: id, maker, name, panel.
    printers: Vec<(PrinterId, String, String, (u32, u32))>,
}

impl SirayaProfilesReader {
    /// A reader that files each export under one of `printers`.
    pub fn consulting<'a>(printers: impl IntoIterator<Item = &'a PrinterProfile>) -> Self {
        Self {
            printers: printers
                .into_iter()
                .map(|p| {
                    let panel = p.hardware.pixel_resolution();
                    (
                        p.identity.id.clone(),
                        p.identity.manufacturer.as_str().to_owned(),
                        p.identity.name.as_str().to_owned(),
                        (panel.x(), panel.y()),
                    )
                })
                .collect(),
        }
    }

    /// Our printer for an export's machine: named in its machine name, with
    /// the same panel either way round.
    fn printer_for(&self, printer: &ImportedPrinter) -> Option<PrinterId> {
        let letters: String = printer
            .name
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .flat_map(|c| c.to_lowercase())
            .collect();
        let otherwise = NAMED_OTHERWISE
            .iter()
            .find(|(named, _)| letters.ends_with(named))
            .and_then(|(_, id)| PrinterId::new(id).ok());
        let id = match otherwise {
            Some(id) => id,
            None => printer_named_in(
                &printer.name,
                self.printers
                    .iter()
                    .map(|(id, maker, name, _)| (id, maker.as_str(), name.as_str())),
            )?,
        };
        let (x, y) = printer.resolution;
        let (_, _, _, panel) = self.printers.iter().find(|(p, ..)| *p == id)?;
        (*panel == (x, y) || *panel == (y, x)).then_some(id)
    }
}

/// Everything that can stop this reader.
#[derive(Debug)]
pub enum SirayaProfilesError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A file is not a CHITUBOX export this reads.
    Unreadable { path: PathBuf, source: ImportError },
    /// No printer library was given to file the settings under.
    NoPrinterLibrary,
    /// A resin's name cannot be an id.
    InvalidId { resin: String },
}

impl fmt::Display for SirayaProfilesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Unreadable { path, source } => write!(f, "{}: {source}", path.display()),
            Self::NoPrinterLibrary => {
                f.write_str("siraya-profiles needs --printer-library to know our printers")
            }
            Self::InvalidId { resin } => write!(f, "{resin:?} cannot be a profile id"),
        }
    }
}

impl std::error::Error for SirayaProfilesError {}

/// What a profile's name says: the resin, and printing advice glued onto
/// it (`Use Extra Heavy support`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ProfileName {
    pub resin: String,
    pub advice: Option<String>,
}

/// The resin a profile's name names: `Siraya Tech - Fast (Navy Grey)- 50um`
/// is `Fast (Navy Grey)`. `None` for a profile that is not Siraya Tech's
/// (a slicer's own default left in the export) and for a variant of one,
/// named past its layer height (`… - 50um - 80 Light`): the plain profile
/// is the one Siraya means for the machine.
pub(crate) fn profile_name(profile: &str) -> Option<ProfileName> {
    let trimmed = profile.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rest = ["siraya tech", "sirayatech"]
        .iter()
        .find_map(|brand| lower.starts_with(brand).then(|| &trimmed[brand.len()..]))?;
    let mut name = rest.trim_start_matches([' ', '-']);
    // The layer height, and anything after it.
    let lower = name.to_ascii_lowercase();
    if let Some(at) = lower.rfind("um") {
        let digits = lower[..at].trim_end();
        let start = digits.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        if start < digits.len() {
            if !name[at + 2..].trim().is_empty() {
                return None;
            }
            name = name[..start].trim_end_matches([' ', '-', '*']);
        }
    }
    // Advice in brackets, after a dash: `-(Use Extra Heavy support)`.
    let mut advice = None;
    let mut resin = name.to_owned();
    if let Some(open) = resin.to_ascii_lowercase().find("(use ")
        && let Some(close) = resin[open..].find(')')
    {
        advice = Some(resin[open + 1..open + close].trim().to_owned());
        resin.replace_range(open..open + close + 1, "");
    }
    let resin = resin
        .trim_end_matches([' ', '-'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("( ", "(")
        .replace(" )", ")");
    (!resin.is_empty()).then_some(ProfileName { resin, advice })
}

/// Siraya's product lines, by the word a resin's name opens with, and the
/// family the vendor's own product titles sell each as (the store's resin
/// collection, <https://siraya.tech/collections/3d-printing-resins>, read
/// on 2026-12-08): "Fast - ABS-Like", which takes in Fast Tough, "Blu -
/// Tough", "Magna Durable", "Tenacious - Flexible", "Rebound 55A -
/// Fast-Rebound", "Sculpt - High Temperature Resistant", "Build - Drillable
/// Precision", "Cast - Castable", "Simple - Water washable". Craft, a
/// creative resin, is a standard one.
const LINES: [(&str, &str); 9] = [
    ("fast", "abs-like"),
    ("blu", "tough"),
    ("magna", "tough"),
    ("tenacious", "flexible"),
    ("rebound", "flexible"),
    ("sculpt", "engineering"),
    ("build", "engineering"),
    ("cast", "castable"),
    ("simple", "water-washable"),
];

/// The family of a resin, by the product line its name opens with; a line
/// not listed is a standard resin.
pub(crate) fn family_of(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    LINES
        .iter()
        .filter(|(line, _)| lower.starts_with(line))
        .max_by_key(|(line, _)| line.len())
        .map_or("standard", |(_, family)| family)
}

impl ProfileReader for SirayaProfilesReader {
    type Error = SirayaProfilesError;

    fn read(&self, inputs: &[&Path]) -> Result<SourceReading, Self::Error> {
        if self.printers.is_empty() {
            return Err(SirayaProfilesError::NoPrinterLibrary);
        }
        let mut files: Vec<PathBuf> = Vec::new();
        for input in inputs {
            collect(input, &mut files)?;
        }
        files.sort();
        let mut resins: BTreeMap<MaterialId, MaterialProfile> = BTreeMap::new();
        let mut disagree: BTreeSet<(MaterialId, PrinterId)> = BTreeSet::new();
        let mut notes = Vec::new();
        let mut spellings: BTreeMap<MaterialId, BTreeMap<String, usize>> = BTreeMap::new();
        let mut advised: BTreeSet<(MaterialId, String)> = BTreeSet::new();
        for path in files {
            let bytes = std::fs::read(&path).map_err(|source| SirayaProfilesError::Io {
                path: path.clone(),
                source,
            })?;
            let is_cfg = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("cfg"));
            let read = if is_cfg {
                read_chitubox_cfg(&bytes)
            } else {
                read_chitubox(&bytes)
            };
            let printers = read.map_err(|source| SirayaProfilesError::Unreadable {
                path: path.clone(),
                source,
            })?;
            for printer in printers {
                let Some(id) = self.printer_for(&printer) else {
                    notes.push(SourceNote::RowsForAMachineWeDoNotShip {
                        model: printer.name.clone(),
                        rows: printer.resins.len(),
                    });
                    continue;
                };
                for resin in printer.resins {
                    let Some(ProfileName {
                        resin: name,
                        advice,
                    }) = profile_name(&resin.name)
                    else {
                        continue;
                    };
                    let Some(height) = resin
                        .layer_height_mm
                        .and_then(|h| PositiveFiniteMm::new(h).ok())
                    else {
                        notes.push(SourceNote::RowsWeCannotRead {
                            model: printer.name.clone(),
                            rows: 1,
                        });
                        continue;
                    };
                    let material = MaterialId::new(&format!("{}-{}", slug(BRAND), slug(&name)))
                        .map_err(|_| SirayaProfilesError::InvalidId {
                            resin: name.clone(),
                        })?;
                    let profile =
                        resins
                            .entry(material.clone())
                            .or_insert_with(|| MaterialProfile {
                                extension: false,
                                identity: MaterialIdentity {
                                    id: material.clone(),
                                    brand: NonEmptyString::new(BRAND).expect("a constant"),
                                    family: NonEmptyString::new(family_of(&name))
                                        .expect("a constant"),
                                    name: NonEmptyString::new(&name)
                                        .unwrap_or_else(|_| NonEmptyString::new("Resin").unwrap()),
                                    profile_version: Version::new(1, 0, 0),
                                    origin: None,
                                },
                                intent: MaterialIntent {
                                    target_energy_density_mj_per_cm2: None,
                                    target_layer_height_mm: Some(height),
                                },
                                defaults: MaterialDefaults::default(),
                                physical: MaterialPhysical::default(),
                                per_printer: BTreeMap::new(),
                                notes: BTreeMap::new(),
                            });
                    *spellings
                        .entry(material.clone())
                        .or_default()
                        .entry(name.clone())
                        .or_default() += 1;
                    if let Some(advice) = advice {
                        advised.insert((material.clone(), advice));
                    }
                    let target = CalibrationTarget::from_printer(&id);
                    match profile.per_printer.get(&target) {
                        Some(held) if *held != resin.settings => {
                            disagree.insert((material, id.clone()));
                        }
                        Some(_) => {}
                        None => {
                            profile.per_printer.insert(target, resin.settings);
                        }
                    }
                }
            }
        }
        // A machine stated twice for one resin with different values: which
        // one Siraya means is unknown, so neither is kept.
        for (material, printer) in disagree {
            if let Some(profile) = resins.get_mut(&material) {
                profile
                    .per_printer
                    .remove(&CalibrationTarget::from_printer(&printer));
            }
            notes.push(SourceNote::RowsDisagree { material, printer });
        }
        // A resin spelled several ways (`BLU`, `Blu`) takes the spelling
        // most of its profiles use.
        for (material, names) in spellings {
            let Some(profile) = resins.get_mut(&material) else {
                continue;
            };
            let most = names
                .iter()
                .max_by_key(|(name, count)| (**count, std::cmp::Reverse((*name).clone())))
                .map(|(name, _)| name.clone());
            if let Some(name) = most.and_then(|n| NonEmptyString::new(&n).ok()) {
                profile.identity.name = name;
            }
        }
        notes.extend(
            advised
                .into_iter()
                .map(|(material, advice)| SourceNote::AdviceInTheName { material, advice }),
        );
        Ok(SourceReading {
            profiles: resins
                .into_values()
                .filter(|p| !p.per_printer.is_empty())
                .map(ConvertedProfile::Material)
                .collect(),
            notes,
        })
    }
}

/// The export files under `path`: itself, or every `.cfgx` and `.cfg` in a
/// directory, recursively.
fn collect(path: &Path, files: &mut Vec<PathBuf>) -> Result<(), SirayaProfilesError> {
    let io = |source| SirayaProfilesError::Io {
        path: path.to_owned(),
        source,
    };
    if path.is_dir() {
        for entry in std::fs::read_dir(path).map_err(io)? {
            collect(&entry.map_err(io)?.path(), files)?;
        }
    } else if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cfgx") || e.eq_ignore_ascii_case("cfg"))
    {
        files.push(path.to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_name_gives_its_resin() {
        let resin = |name: &str| profile_name(name).map(|p| p.resin);
        assert_eq!(
            resin("Siraya Tech - Fast (Navy Grey)- 50um").as_deref(),
            Some("Fast (Navy Grey)")
        );
        assert_eq!(
            resin("Siraya Tech - Tenacious Easy (Navy Grey) - 50um").as_deref(),
            Some("Tenacious Easy (Navy Grey)")
        );
        assert_eq!(
            resin("Siraya Tech - Blu (Lava Black )- 50um").as_deref(),
            Some("Blu (Lava Black)")
        );
        assert_eq!(
            resin("Siraya Tech - Sculpt (Dark Grey)-50um").as_deref(),
            Some("Sculpt (Dark Grey)")
        );
        assert_eq!(
            resin("Siraya Tech - Fast (Grey/White/Green/Smoky Black/Creamy/Metal Gr").as_deref(),
            Some("Fast (Grey/White/Green/Smoky Black/Creamy/Metal Gr")
        );
        assert_eq!(resin("Siraya Tech -Build - 50um").as_deref(), Some("Build"));
    }

    #[test]
    fn a_variant_and_a_default_are_not_resins() {
        assert_eq!(
            profile_name("Siraya Tech - Blu (Lava Grey) - 50um - 80 Light"),
            None
        );
        assert_eq!(
            profile_name("Siraya Tech - Tenacious Flex Black- 50um*1"),
            None
        );
        assert_eq!(profile_name("Standard Resin_Normal"), None);
    }

    #[test]
    fn advice_in_a_name_is_told_apart_from_the_resin() {
        assert_eq!(
            profile_name("Siraya Tech - Blu Nylon Black-(Use Extra Heavy support)- 50um"),
            Some(ProfileName {
                resin: "Blu Nylon Black".into(),
                advice: Some("Use Extra Heavy support".into()),
            })
        );
    }

    #[test]
    fn a_resin_s_line_gives_its_family() {
        assert_eq!(family_of("Fast Tough (Grey)"), "abs-like");
        assert_eq!(family_of("Fast (Navy Grey)"), "abs-like");
        assert_eq!(family_of("Blu Nylon Black"), "tough");
        assert_eq!(family_of("Cast (Purple)"), "castable");
        assert_eq!(family_of("Blu (Lava Black)"), "tough");
        assert_eq!(family_of("Rebound 55A Black"), "flexible");
        assert_eq!(family_of("Simple V2 (Grey)"), "water-washable");
        assert_eq!(family_of("Craft (High Clear)"), "standard");
    }
}
