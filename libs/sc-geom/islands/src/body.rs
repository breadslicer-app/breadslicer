//! How much model hangs on an island before it meets the rest (#360).
//!
//! Every layer's solid pixels fall into parts (joined through a side), and
//! a part of one layer leans on the parts of the layer below it shares a
//! pixel with. An island's body starts as the parts its first pixels lie
//! in and climbs through the parts that lean on them, until a part above
//! also leans on something that is not the body (it met the rest), or
//! nothing goes on. It is only followed as far as the caller reads it.

use std::collections::BTreeSet;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::patch::Patch;
use crate::rise::Start;
use crate::sheet::{Pieces, Sheet, touching};
use crate::slab::Raster;

/// What to measure of each island's body: where it stands at some heights
/// above its first layer, and the volume past which it need not be followed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BodyAsk {
    pub heights_mm: Vec<f64>,
    pub enough_mm3: f64,
}

impl BodyAsk {
    pub fn new(heights_mm: &[f64], enough_mm3: f64) -> Self {
        Self {
            heights_mm: heights_mm.to_vec(),
            enough_mm3,
        }
    }
}

/// An island's body.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Body {
    pub volume_mm3: f64,
    /// How far up it went before it met the rest or ended (mm).
    pub height_mm: f64,
    /// Its first layer leans on what stands below: a ledge of that, not a
    /// body of its own.
    pub leaning: bool,
    /// Its first layer.
    pub first: Patch,
    /// Where it stands at each asked height it reached.
    pub slices: Vec<Slice>,
}

/// A body at one height above its first layer.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Slice {
    pub height_mm: f64,
    pub patch: Patch,
}

impl Body {
    /// Where it stands `height_mm` above its first layer, if asked and
    /// reached.
    pub fn at(&self, height_mm: f64) -> Option<&Patch> {
        self.slices
            .iter()
            .find(|s| (s.height_mm - height_mm).abs() < 1e-9)
            .map(|s| &s.patch)
    }
}

/// A layer's parts and how big each one is.
struct Parts {
    pieces: Pieces,
    /// For each part of this layer, the parts of the layer above leaning on
    /// it; and for each part, the parts below it leans on.
    above: Vec<Vec<u32>>,
    below: Vec<Vec<u32>>,
}

/// The body of every start, in the starts' order.
pub fn bodies(
    layers: &[Sheet],
    starts: &[Start],
    thickness: f64,
    raster: Raster,
    ask: &BodyAsk,
) -> Vec<Option<Body>> {
    if layers.is_empty() || thickness.is_nan() || thickness <= 0.0 {
        return vec![None; starts.len()];
    }
    let pieces: Vec<Pieces> = layers.par_iter().map(|s| s.pieces(false)).collect();
    let pairs: Vec<Vec<(u32, u32)>> = (0..layers.len().saturating_sub(1))
        .into_par_iter()
        .map(|l| touching(&layers[l], &pieces[l], &layers[l + 1], &pieces[l + 1], 0))
        .collect();
    let mut parts: Vec<Parts> = pieces
        .into_iter()
        .map(|p| {
            let n = p.info.len();
            Parts {
                pieces: p,
                above: vec![Vec::new(); n],
                below: vec![Vec::new(); n],
            }
        })
        .collect();
    for (l, list) in pairs.iter().enumerate() {
        for &(lower, upper) in list {
            parts[l].above[lower as usize].push(upper);
            parts[l + 1].below[upper as usize].push(lower);
        }
    }
    let pixel_area = raster.pixel * raster.pixel;
    let at_layers: Vec<usize> = ask
        .heights_mm
        .iter()
        .map(|h| (h / thickness).round().max(1.0) as usize)
        .collect();
    let deepest = at_layers.iter().copied().max().unwrap_or(0);
    let cap = ask.enough_mm3;
    let corner = [raster.left, raster.bottom];

    starts
        .par_iter()
        .map(|start| {
            let first = start.layer as usize;
            let here = parts.get(first)?;
            let first_patch = Patch::from_runs(corner, raster.pixel, start.pixels.iter().copied());
            let mut body: BTreeSet<u32> = BTreeSet::new();
            let solid = &layers[first];
            for &(row, run) in &start.pixels {
                let first_run = solid.row_start(row);
                for (k, r) in solid.row(row).iter().enumerate() {
                    if r[0] < run[1] && run[0] < r[1] {
                        body.insert(here.pieces.of_run[first_run + k]);
                    }
                }
            }
            let size = |l: usize, set: &BTreeSet<u32>| -> f64 {
                set.iter()
                    .map(|&p| parts[l].pieces.info[p as usize].pixels as f64)
                    .sum::<f64>()
                    * pixel_area
            };
            let leaning = first > 0 && body.iter().any(|&p| !here.below[p as usize].is_empty());
            let mut volume = size(first, &body) * thickness;
            let mut layers_up = 1usize;
            let mut slices: Vec<Slice> = Vec::new();
            let mut l = first;
            while !leaning && l + 1 < parts.len() && !body.is_empty() {
                if volume >= cap && layers_up > deepest {
                    break;
                }
                let next: BTreeSet<u32> = body
                    .iter()
                    .flat_map(|&p| parts[l].above[p as usize].iter().copied())
                    .collect();
                let met = next.iter().any(|&q| {
                    parts[l + 1].below[q as usize]
                        .iter()
                        .any(|b| !body.contains(b))
                });
                if met || next.is_empty() {
                    break;
                }
                l += 1;
                body = next;
                volume += size(l, &body) * thickness;
                for (k, &at) in at_layers.iter().enumerate() {
                    if at == layers_up {
                        let sheet = &layers[l];
                        let pieces = &parts[l].pieces;
                        slices.push(Slice {
                            height_mm: ask.heights_mm[k],
                            patch: Patch::from_runs(
                                corner,
                                raster.pixel,
                                sheet
                                    .run_rows()
                                    .zip(&pieces.of_run)
                                    .filter(|(_, p)| body.contains(p))
                                    .map(|(r, _)| r),
                            ),
                        });
                    }
                }
                layers_up += 1;
            }
            Some(Body {
                volume_mm3: volume,
                height_mm: layers_up as f64 * thickness,
                leaning,
                first: first_patch,
                slices,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rise::starts;

    fn sheet(width: i32, rows: &[&[[i32; 2]]]) -> Sheet {
        Sheet::from_rows(width, rows.iter().map(|r| r.to_vec()))
    }

    /// A block hanging beside a column is a body until it meets the column;
    /// the bridge that meets it leans on what stands below.
    #[test]
    fn a_body_climbs_until_it_meets_the_rest() {
        let layers = [
            sheet(30, &[&[[0, 4]]]),
            sheet(30, &[&[[0, 4], [20, 26]]]),
            sheet(30, &[&[[0, 4], [20, 26]]]),
            sheet(30, &[&[[0, 26]]]),
        ];
        let found = starts(&layers, 1.0, false);
        let raster = Raster {
            left: 0.0,
            bottom: 0.0,
            pixel: 0.05,
            columns: 30,
            rows: 1,
        };
        let all = bodies(&layers, &found, 0.05, raster, &BodyAsk::new(&[0.05], 1e9));
        let block = all[1].as_ref().unwrap();
        assert!(!block.leaning);
        assert!((block.height_mm - 0.1).abs() < 1e-6, "{block:?}");
        let expected = 2.0 * 6.0 * 0.0025 * 0.05;
        assert!((block.volume_mm3 - expected).abs() < 1e-9);
        assert_eq!(block.first.rows, vec![vec![[20, 26]]]);
        assert!((block.first.start_mm2() - 6.0 * 0.0025).abs() < 1e-12);
        let up = block.at(0.05).expect("a slice one layer up");
        assert_eq!(up.rows, vec![vec![[20, 26]]]);
        assert!(block.at(0.1).is_none());
        assert!(all[2].as_ref().unwrap().leaning);
    }
}
