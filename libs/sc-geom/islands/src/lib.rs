//! Where a posed model starts in thin air, for placing its supports.
//!
//! The model is read layer by layer as pixels ([`slab`]). An island starts
//! where a layer reaches out past the support buffer from everything below
//! it ([`rise`]); its contact is the middle of its first pixels, dropped
//! onto the surface that faces down there. A tip is often only a speck in
//! its first layer: how much model stands over the island
//! [`GROWTH_LAYERS`] layers up tells a real start from a speck of noise. Each island's body says how much model hangs on it before
//! it meets the rest ([`body`]). Apart from the layers, the surface's lowest
//! points come from the mesh itself ([`low`]).

pub mod body;
mod column;
pub mod low;
pub mod patch;
pub mod rise;
pub mod sheet;
pub mod slab;

use rayon::prelude::*;

pub use body::{Body, BodyAsk, Slice};
pub use low::LowPoint;
pub use patch::Patch;

use crate::column::Columns;
use crate::sheet as slab_sheet;
use crate::slab::{Layering, Raster};

/// What to look for.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub layer_mm: f64,
    pub pixel_mm: f64,
    /// How far a layer may reach past the one below and still stand on it.
    pub reach_mm: f64,
    /// Pixels meeting at a corner are one piece.
    pub diagonal: bool,
    /// How many edges away a lowest point must be lower than every vertex.
    pub rings: usize,
    pub bodies: Option<BodyAsk>,
}

/// An island, where it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Island {
    /// Its contact, on the surface.
    pub contact: [f32; 3],
    /// The floor of its first layer.
    pub floor_z: f64,
    /// The area of its first layer (mm²).
    pub start_mm2: f32,
    /// What stands over its first pixels [`GROWTH_LAYERS`] layers up, at
    /// least its own first area (mm²).
    pub grown_mm2: f32,
    pub layer: u32,
    pub body: Option<Body>,
}

/// How many layers up an island's growth is measured.
pub const GROWTH_LAYERS: usize = 2;

/// The islands of a posed mesh, by layer, and its lowest points.
pub fn find(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    ask: &Ask,
) -> (Vec<Island>, Vec<LowPoint>) {
    if positions.is_empty() || triangles.is_empty() || !(ask.layer_mm > 0.0 && ask.pixel_mm > 0.0) {
        return (Vec::new(), Vec::new());
    }
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for p in positions {
        for k in 0..3 {
            lo[k] = lo[k].min(f64::from(p[k]));
            hi[k] = hi[k].max(f64::from(p[k]));
        }
    }
    let raster = Raster {
        left: lo[0],
        bottom: lo[1],
        pixel: ask.pixel_mm,
        columns: ((hi[0] - lo[0]) / ask.pixel_mm).ceil().max(1.0) as i32,
        rows: ((hi[1] - lo[1]) / ask.pixel_mm).ceil().max(1.0) as i32,
    };
    // Layers on the plate's grid (the plate at z 0), read at their middle
    // as the printer file cuts them, so an island is found on the layer it
    // prints on.
    let floor = (lo[2] / ask.layer_mm).floor() * ask.layer_mm;
    let layering = Layering {
        floor,
        thickness: ask.layer_mm,
        count: ((hi[2] - floor) / ask.layer_mm).ceil().max(0.0) as usize,
    };
    let ((starts, bodies, grown, columns), low) = rayon::join(
        || {
            let (layers, columns) = rayon::join(
                || slab::layers(positions, triangles, raster, layering),
                || Columns::new(positions, triangles),
            );
            let starts = rise::starts(&layers, ask.reach_mm / ask.pixel_mm, ask.diagonal);
            let bodies = match &ask.bodies {
                Some(b) => body::bodies(&layers, &starts, ask.layer_mm, raster, b),
                None => vec![None; starts.len()],
            };
            let reach = 2;
            let grown: Vec<i64> = starts
                .par_iter()
                .map(|s| growth(&layers, s, reach))
                .collect();
            (starts, bodies, grown, columns)
        },
        || low::low_points(positions, triangles, ask.rings),
    );
    // The surface an island starts on lies between the middle of the layer
    // below, which had nothing there, and the middle of its own layer, which
    // has: within half a layer of the floor.
    let reach = 0.5 * ask.layer_mm;
    let islands = starts
        .par_iter()
        .zip(bodies)
        .zip(grown)
        .map(|((start, body), grown)| {
            let (x, y) = contact_point(start, raster);
            let floor = layering.floor + f64::from(start.layer) * ask.layer_mm;
            Island {
                contact: [x as f32, y as f32, columns.land(x, y, floor, reach) as f32],
                floor_z: floor,
                start_mm2: (start.count as f64 * ask.pixel_mm * ask.pixel_mm) as f32,
                grown_mm2: (start.count.max(grown) as f64 * ask.pixel_mm * ask.pixel_mm) as f32,
                layer: start.layer,
                body,
            }
        })
        .collect();
    (gather(islands), low)
}

/// Islands that start this close in plan (mm) and at most
/// [`GATHER_LAYERS`] apart, each growing to less than
/// [`GATHER_BELOW_MM2`], are one island: a textured surface (hair, scales,
/// cloth) starts in specks that one support holds together.
pub const GATHER_MM: f64 = 1.0;
pub const GATHER_LAYERS: u32 = 2;
pub const GATHER_BELOW_MM2: f32 = 1.0;

/// Small islands joined to the biggest small island near them. Each joins
/// one that stays on its own (no chains), so a whole textured face does not
/// end up one island.
fn gather(islands: Vec<Island>) -> Vec<Island> {
    let small = |i: &Island| i.grown_mm2 < GATHER_BELOW_MM2;
    let mut order: Vec<usize> = (0..islands.len()).filter(|&i| small(&islands[i])).collect();
    order.sort_by(|&a, &b| {
        islands[b]
            .grown_mm2
            .total_cmp(&islands[a].grown_mm2)
            .then(a.cmp(&b))
    });
    let cell = |v: f32| (f64::from(v) / GATHER_MM).floor() as i64;
    let mut kept: std::collections::HashMap<(i64, i64), Vec<usize>> = Default::default();
    let mut joins: Vec<Option<usize>> = vec![None; islands.len()];
    for &i in &order {
        let me = &islands[i];
        let (cx, cy) = (cell(me.contact[0]), cell(me.contact[1]));
        let mut best: Option<(f64, usize)> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                for &j in kept.get(&(cx + dx, cy + dy)).into_iter().flatten() {
                    let other = &islands[j];
                    if me.layer.abs_diff(other.layer) > GATHER_LAYERS {
                        continue;
                    }
                    let d = f64::from(me.contact[0] - other.contact[0])
                        .hypot(f64::from(me.contact[1] - other.contact[1]));
                    if d <= GATHER_MM && best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, j));
                    }
                }
            }
        }
        match best {
            Some((_, j)) => joins[i] = Some(j),
            None => kept.entry((cx, cy)).or_default().push(i),
        }
    }
    let mut out: Vec<Option<Island>> = islands.into_iter().map(Some).collect();
    for i in 0..out.len() {
        if let Some(j) = joins[i] {
            let speck = out[i].take().expect("joined once");
            let into = out[j].as_mut().expect("kept islands stay");
            into.start_mm2 += speck.start_mm2;
            into.grown_mm2 += speck.grown_mm2;
        }
    }
    out.into_iter().flatten().collect()
}

/// The new material over a start [`GROWTH_LAYERS`] layers up (or at the
/// top layer): the pixels there, close to the start's box, that the layer
/// under the start did not have. Material that was there all along (a wall
/// a speck sits against) does not count.
fn growth(layers: &[slab_sheet::Sheet], start: &rise::Start, reach: i32) -> i64 {
    let l = start.layer as usize;
    let up = (l + GROWTH_LAYERS).min(layers.len() - 1);
    let (mut x0, mut x1, mut y0, mut y1) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    for &(y, r) in &start.pixels {
        x0 = x0.min(r[0]);
        x1 = x1.max(r[1]);
        y0 = y0.min(y);
        y1 = y1.max(y);
    }
    let (x0, x1) = (x0 - reach, x1 + reach);
    let new_rows = (y0 - reach)..=(y1 + reach);
    let fresh = match l {
        0 => None,
        _ => Some(&layers[l - 1]),
    };
    new_rows
        .map(|y| {
            let clip = |r: &[i32; 2]| [r[0].max(x0), r[1].min(x1)];
            let row: Vec<[i32; 2]> = layers[up]
                .row(y)
                .iter()
                .map(clip)
                .filter(|r| r[0] < r[1])
                .collect();
            let before: Vec<[i32; 2]> = fresh.map_or_else(Vec::new, |b| b.row(y).to_vec());
            let mut count = 0i64;
            for r in row {
                let mut covered = 0;
                for b in &before {
                    covered += (r[1].min(b[1]) - r[0].max(b[0])).max(0);
                }
                count += i64::from(r[1] - r[0] - covered);
            }
            count
        })
        .sum()
}

/// Where an island's support goes in plan: the middle of its first pixels,
/// or, when that middle falls outside them (a ring, a hook), the centre of
/// its pixel nearest the middle.
fn contact_point(start: &rise::Start, raster: Raster) -> (f64, f64) {
    let (mx, my) = start.middle;
    let row = my.floor() as i32;
    let inside = start
        .pixels
        .iter()
        .any(|&(y, r)| y == row && f64::from(r[0]) <= mx && mx < f64::from(r[1]));
    let (cx, cy) = if inside {
        (mx, my)
    } else {
        let mut best = (f64::INFINITY, mx, my);
        for &(y, r) in &start.pixels {
            let px = (mx - 0.5)
                .round()
                .clamp(f64::from(r[0]), f64::from(r[1] - 1))
                + 0.5;
            let py = f64::from(y) + 0.5;
            let d = (px - mx).powi(2) + (py - my).powi(2);
            if d < best.0 {
                best = (d, px, py);
            }
        }
        (best.1, best.2)
    };
    (
        raster.left + cx * raster.pixel,
        raster.bottom + cy * raster.pixel,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    type Mesh = (Vec<[f32; 3]>, Vec<[u32; 3]>);

    /// Closed boxes (outward faces) from their low and high corners.
    pub(crate) fn boxes(list: &[([f32; 3], [f32; 3])]) -> Mesh {
        let mut positions = Vec::new();
        let mut triangles = Vec::new();
        for (lo, hi) in list {
            let base = positions.len() as u32;
            for i in 0..8usize {
                positions.push([
                    if i & 1 == 0 { lo[0] } else { hi[0] },
                    if i & 2 == 0 { lo[1] } else { hi[1] },
                    if i & 4 == 0 { lo[2] } else { hi[2] },
                ]);
            }
            for q in [
                [0, 2, 3, 1],
                [4, 5, 7, 6],
                [0, 1, 5, 4],
                [2, 6, 7, 3],
                [0, 4, 6, 2],
                [1, 3, 7, 5],
            ] {
                triangles.push([base + q[0], base + q[1], base + q[2]]);
                triangles.push([base + q[0], base + q[2], base + q[3]]);
            }
        }
        (positions, triangles)
    }

    /// The same mesh with every face turned the other way.
    pub(crate) fn flipped((positions, triangles): Mesh) -> Mesh {
        (
            positions,
            triangles.into_iter().map(|t| [t[0], t[2], t[1]]).collect(),
        )
    }

    fn ask() -> Ask {
        Ask {
            layer_mm: 0.05,
            pixel_mm: 0.1,
            reach_mm: 0.1,
            diagonal: false,
            rings: 2,
            bodies: Some(BodyAsk::new(&[0.5], 1e9)),
        }
    }

    #[test]
    fn the_faces_of_a_box_point_out() {
        let (positions, triangles) = boxes(&[([0.0, 0.0, 0.0], [1.0, 1.0, 1.0])]);
        let volume: f32 = triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| positions[i as usize]);
                a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                    + a[2] * (b[0] * c[1] - b[1] * c[0])
            })
            .sum();
        assert!(volume > 0.0);
    }

    /// A box floating over another: two islands, the lower box's base and the
    /// upper box's underside, each on its surface, the upper one a body of
    /// its own.
    #[test]
    fn two_boxes_one_above_the_other_start_twice() {
        let (positions, triangles) = boxes(&[
            ([0.0, 0.0, 0.0], [4.0, 4.0, 2.0]),
            ([0.0, 0.0, 3.0], [4.0, 4.0, 5.0]),
        ]);
        let (islands, low) = find(&positions, &triangles, &ask());
        assert_eq!(islands.len(), 2, "{islands:?}");
        let upper = &islands[1];
        assert!((upper.contact[2] - 3.0).abs() < 1e-3, "{upper:?}");
        assert!((upper.contact[0] - 2.0).abs() < 0.06 && (upper.contact[1] - 2.0).abs() < 0.06);
        assert!((upper.start_mm2 - 16.0).abs() < 0.5);
        let body = upper.body.as_ref().unwrap();
        assert!(!body.leaning);
        assert!((body.volume_mm3 - 32.0).abs() < 1.0, "{body:?}");
        assert!(body.at(0.5).is_some_and(|p| !p.is_empty()));
        assert!(low.is_empty());
    }

    /// A ring hanging in the air: its contact goes on the ring, not in the
    /// hole in its middle.
    #[test]
    fn a_ring_gets_its_contact_on_itself() {
        let (positions, triangles) = boxes(&[
            ([0.0, 0.0, 0.0], [1.0, 1.0, 4.0]),
            ([3.0, 0.0, 2.0], [7.0, 1.0, 2.5]),
            ([3.0, 3.0, 2.0], [7.0, 4.0, 2.5]),
            ([3.0, 0.0, 2.0], [4.0, 4.0, 2.5]),
            ([6.0, 0.0, 2.0], [7.0, 4.0, 2.5]),
        ]);
        let (islands, _) = find(&positions, &triangles, &ask());
        let ring = islands.iter().find(|i| i.layer > 0).unwrap();
        let [x, y, z] = ring.contact;
        let on_ring = (3.0..=4.0).contains(&x)
            || (6.0..=7.0).contains(&x)
            || (0.0..=1.0).contains(&y)
            || (3.0..=4.0).contains(&y);
        assert!(on_ring, "{ring:?}");
        assert!((z - 2.0).abs() < 1e-3);
    }
}
