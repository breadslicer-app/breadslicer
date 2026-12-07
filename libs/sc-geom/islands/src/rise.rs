//! Where the model rises out of thin air.
//!
//! A pixel of a layer stands on the layer below when a pixel of that layer
//! lies within reach: the support buffer, along rows and columns at once.
//! What stands on nothing is loose, and every piece of loose pixels starts
//! an island. The bottom layer stands on the plate: all of it starts.

use rayon::prelude::*;

use crate::sheet::Sheet;

/// An island's start.
#[derive(Debug, Clone, PartialEq)]
pub struct Start {
    pub layer: u32,
    /// Its pixels in its first layer, with their rows.
    pub pixels: Vec<(i32, [i32; 2])>,
    pub count: i64,
    /// The middle of its pixels (in pixels from the image's corner).
    pub middle: (f64, f64),
}

/// Every start over `layers`, by layer, then by first pixel.
pub fn starts(layers: &[Sheet], reach_px: f64, diagonal: bool) -> Vec<Start> {
    let found: Vec<Vec<Start>> = (0..layers.len())
        .into_par_iter()
        .map(|l| {
            let loose = match l {
                0 => layers[0].clone(),
                _ => layers[l].without(&layers[l - 1].spread(reach_px)),
            };
            let pieces = loose.pieces(diagonal);
            pieces
                .info
                .iter()
                .enumerate()
                .map(|(k, info)| Start {
                    layer: l as u32,
                    pixels: loose.runs_of(&pieces, k as u32).collect(),
                    count: info.pixels,
                    middle: info.middle(),
                })
                .collect()
        })
        .collect();
    found.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(width: i32, rows: &[&[[i32; 2]]]) -> Sheet {
        Sheet::from_rows(width, rows.iter().map(|r| r.to_vec()))
    }

    /// A column that widens past the reach starts an island on each side.
    #[test]
    fn islands_start_where_a_layer_reaches_past_the_one_below() {
        let layers = [
            sheet(30, &[&[[12, 18]]]),
            sheet(30, &[&[[6, 24]]]),
            sheet(30, &[&[[5, 25]]]),
        ];
        let found = starts(&layers, 1.0, false);
        let at: Vec<u32> = found.iter().map(|s| s.layer).collect();
        assert_eq!(at, vec![0, 1, 1]);
        assert_eq!(found[1].pixels, vec![(0, [6, 11])]);
        assert_eq!(found[1].count, 5);
    }

    /// A block floating beside a column starts one island; the bridge that
    /// later spans the gap between them starts another.
    #[test]
    fn a_floating_block_and_a_bridge_start_islands() {
        let layers = [
            sheet(30, &[&[[0, 4]]]),
            sheet(30, &[&[[0, 4], [20, 26]]]),
            sheet(30, &[&[[0, 4], [20, 26]]]),
            sheet(30, &[&[[0, 26]]]),
        ];
        let at: Vec<u32> = starts(&layers, 1.0, false)
            .iter()
            .map(|s| s.layer)
            .collect();
        assert_eq!(at, vec![0, 1, 3]);
    }
}
