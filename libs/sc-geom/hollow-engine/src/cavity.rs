/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! The cavity: a field on the grid that is positive where the cavity is,
//! and the surface where it crosses zero.
//!
//! The field starts as the exact distance to the model's surface less the
//! wall, so its zero lies exactly a wall in (#265). Each area kept solid
//! lowers it to the negative of its own signed distance, so the cavity stops
//! on the area's surface (#179). A minimum channel width `w` (#454) then
//! keeps only what a ball of diameter `w` rolling inside the cavity reaches:
//! where the field is at least `w/2`, a ball fits centred there; elsewhere
//! the field becomes `max(f(q) − |p − q|)` over those centres `q`, the
//! depth inside the nearest ball, which equals the field wherever a ball
//! touches the wall and drops below zero in a channel too narrow or a corner
//! too tight for one. Last, every pocket of the cavity but the largest of
//! each solid part of the model is left solid (each would trap resin and
//! need its own drain, #130); pockets an area kept solid split off on
//! purpose stay.
//!
//! Every step only lowers the field: nothing here moves the cavity closer
//! to the skin than the exact wall.

use rayon::prelude::*;

use crate::contour::zero_surface;
use crate::control::{Cancelled, Control, Stage};
use crate::grid::VoxelGrid;
use crate::mesh::IndexedMesh;
use crate::plan::{CavityPlan, KeepArea};
use crate::volume::Volume;

/// The field is kept at least this many cells' worth away from zero, either
/// way (values in between go just below it), so that no corner of the
/// cavity surface lands on a cell centre and no two corners of a triangle
/// meet: a thousandth of a cell, 0.6 µm at the default cell, which moves
/// the surface by as much at most and only ever away from the skin.
const OFF_ZERO_CELLS: f32 = 1e-3;
/// How far below zero, in cells, the field is worked out with care: past it
/// no cell can be next to a positive one (the field changes by at most a
/// cell's diagonal, 1.73 cells, between neighbours), so it is floored here.
const NEAR_CELLS: f32 = 2.0;

/// The 14 neighbours of a cell along the edges the cavity surface is cut on
/// (see [`crate::contour`]): two cells next to each other this way and both
/// in the cavity are in the same piece of it.
const NEIGHBOURS: [[isize; 3]; 14] = [
    [1, 0, 0],
    [0, 1, 0],
    [0, 0, 1],
    [1, 1, 0],
    [1, 0, 1],
    [0, 1, 1],
    [1, 1, 1],
    [-1, 0, 0],
    [0, -1, 0],
    [0, 0, -1],
    [-1, -1, 0],
    [-1, 0, -1],
    [0, -1, -1],
    [-1, -1, -1],
];

/// The six face neighbours: two inside cells next to each other this way
/// are in the same solid part.
const FACES: [[isize; 3]; 6] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 1, 0],
    [0, -1, 0],
    [0, 0, 1],
    [0, 0, -1],
];

/// Labels the pieces of the cells `member` says, joined across `steps`
/// (a set closed under negation), numbering them in the order their first
/// cell comes. Returns the label of each cell (`u32::MAX` outside every
/// piece) and each piece's cell count. No member may lie on the grid's
/// outer layer (none does: the model keeps clear of it by the grid's
/// margin), so a step never leaves the grid.
///
/// Each layer of cells is labelled on its own, in parallel, joined only
/// across steps within the layer; the pieces of neighbouring layers are
/// then joined across the steps between them.
fn pieces(
    grid: &VoxelGrid,
    member: impl Fn(usize) -> bool + Sync,
    steps: &[[isize; 3]],
    ctl: Control<'_>,
) -> Result<(Vec<u32>, Vec<usize>), Cancelled> {
    let [nx, ny, nz] = grid.dims;
    let layer = nx * ny;
    let offset = |d: &[isize; 3]| d[0] + nx as isize * (d[1] + ny as isize * d[2]);
    let flat: Vec<isize> = steps.iter().filter(|d| d[2] == 0).map(offset).collect();
    let up: Vec<isize> = steps.iter().filter(|d| d[2] == 1).map(offset).collect();
    let mut label = vec![u32::MAX; grid.len()];
    // Per layer: the first cell and the size of each of its pieces.
    let layers: Vec<Vec<(usize, usize)>> = label
        .par_chunks_mut(layer)
        .enumerate()
        .map(|(z, labels)| {
            let base = z * layer;
            let mut found = Vec::new();
            let mut stack = Vec::new();
            for start in 0..layer {
                if labels[start] != u32::MAX || !member(base + start) {
                    continue;
                }
                let id = found.len() as u32;
                labels[start] = id;
                stack.push(start);
                let mut size = 0;
                while let Some(i) = stack.pop() {
                    size += 1;
                    for &o in &flat {
                        let j = (i as isize + o) as usize;
                        if labels[j] == u32::MAX && member(base + j) {
                            labels[j] = id;
                            stack.push(j);
                        }
                    }
                }
                found.push((base + start, size));
            }
            found
        })
        .collect();
    ctl.check()?;
    let mut first = vec![0u32; nz + 1];
    for z in 0..nz {
        first[z + 1] = first[z] + layers[z].len() as u32;
    }
    let total = first[nz] as usize;
    // Joins across layers, found in parallel, made one after another.
    let joins: Vec<(u32, u32)> = (0..nz.saturating_sub(1))
        .into_par_iter()
        .flat_map_iter(|z| {
            let base = z * layer;
            let mut pairs = Vec::new();
            for i in base..base + layer {
                let mine = label[i];
                if mine == u32::MAX {
                    continue;
                }
                for &o in &up {
                    let theirs = label[(i as isize + o) as usize];
                    if theirs != u32::MAX {
                        pairs.push((first[z] + mine, first[z + 1] + theirs));
                    }
                }
            }
            pairs.sort_unstable();
            pairs.dedup();
            pairs
        })
        .collect();
    ctl.check()?;
    let mut parent: Vec<u32> = (0..total as u32).collect();
    fn root(parent: &mut [u32], mut i: u32) -> u32 {
        while parent[i as usize] != i {
            parent[i as usize] = parent[parent[i as usize] as usize];
            i = parent[i as usize];
        }
        i
    }
    for (a, b) in joins {
        let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
        if ra != rb {
            parent[ra.max(rb) as usize] = ra.min(rb);
        }
    }
    // Each joined piece takes the number of its first cell's order; the
    // first cell of a piece is that of its lowest layer piece, whose id is
    // the lowest of the piece's (layers and cells are in index order).
    let mut number = vec![u32::MAX; total];
    let mut sizes = Vec::new();
    for g in 0..total as u32 {
        let r = root(&mut parent, g) as usize;
        if number[r] == u32::MAX {
            number[r] = sizes.len() as u32;
            sizes.push(0);
        }
    }
    for (z, found) in layers.iter().enumerate() {
        for (k, &(_, size)) in found.iter().enumerate() {
            let r = root(&mut parent, first[z] + k as u32) as usize;
            sizes[number[r] as usize] += size;
        }
    }
    let global: Vec<u32> = (0..total as u32)
        .map(|g| number[root(&mut parent, g) as usize])
        .collect();
    label
        .par_chunks_mut(layer)
        .enumerate()
        .for_each(|(z, labels)| {
            for l in labels.iter_mut().filter(|l| **l != u32::MAX) {
                *l = global[(first[z] + *l) as usize];
            }
        });
    Ok((label, sizes))
}

/// The solid parts of the model: a label per cell, `u32::MAX` outside.
pub(crate) fn bodies(volume: &Volume, ctl: Control<'_>) -> Result<Vec<u32>, Cancelled> {
    let solid = volume.solid_mask();
    pieces(&volume.grid(), |i| solid[i], &FACES, ctl).map(|(label, _)| label)
}

/// The cavity's field before pockets are chosen: the wall, the areas kept
/// solid (`areas`), the narrowest channel.
fn field(
    volume: &Volume,
    dist_cells: &[f32],
    wall_mm: f32,
    areas: &[KeepArea],
    half_channel_mm: f32,
    ctl: Control<'_>,
) -> Result<(Vec<f32>, Vec<u32>), Cancelled> {
    let grid = volume.grid();
    let cell = grid.cell_mm;
    let near = NEAR_CELLS * cell;
    let solid = volume.solid_mask();
    let mut f: Vec<f32> = dist_cells
        .par_iter()
        .zip(solid.par_iter())
        .map(|(&d, &s)| if s { d * cell - wall_mm } else { -wall_mm })
        .collect();
    if !areas.is_empty() {
        ctl.check()?;
        f.par_chunks_mut(grid.dims[0])
            .enumerate()
            .for_each(|(row, values)| {
                let (y, z) = (row % grid.dims[1], row / grid.dims[1]);
                for (x, v) in values.iter_mut().enumerate() {
                    if *v <= -near {
                        continue;
                    }
                    let p = grid.center(x, y, z);
                    for area in areas {
                        *v = v.min(-area.depth_mm(p));
                    }
                }
            });
    }
    let mut lowered = Vec::new();
    if half_channel_mm > 0.0 {
        ctl.check()?;
        (f, lowered) = swept(&grid, f, half_channel_mm, near, ctl)?;
    }
    Ok((f, lowered))
}

/// The field `f` kept to what a ball of radius `r` inside it reaches (see
/// the module's notes), worked out for the cells from `−near` to `r`, and
/// the cells it lowered.
fn swept(
    grid: &VoxelGrid,
    f: Vec<f32>,
    r: f32,
    near: f32,
    ctl: Control<'_>,
) -> Result<(Vec<f32>, Vec<u32>), Cancelled> {
    let [nx, ny, nz] = grid.dims;
    let cell = grid.cell_mm;
    let centre = |i: usize| f[i] >= r;
    // The centres next to a cell that is not one: the nearest centres to
    // anything outside them lie among these.
    let rim: Vec<u32> = (0..grid.len())
        .into_par_iter()
        .filter(|&i| {
            centre(i) && {
                let (x, y, z) = grid.coords(i);
                FACES.iter().any(|d| {
                    let (a, b, c) = (x as isize + d[0], y as isize + d[1], z as isize + d[2]);
                    grid.contains(a, b, c)
                        && !centre(grid.index(a as usize, b as usize, c as usize))
                })
            }
        })
        .map(|i| i as u32)
        .collect();
    ctl.check()?;
    // Buckets of `side` cells a side: a cell's own and the 26 round it hold
    // every rim cell within `side` cells of it, more than the `r + near`
    // that can matter.
    let side = (((r + near) / cell).ceil() as usize + 1).max(1);
    let bdims = [nx.div_ceil(side), ny.div_ceil(side), nz.div_ceil(side)];
    let bucket_of =
        |x: usize, y: usize, z: usize| (x / side) + bdims[0] * ((y / side) + bdims[1] * (z / side));
    let mut starts = vec![0u32; bdims[0] * bdims[1] * bdims[2] + 1];
    for &i in &rim {
        let (x, y, z) = grid.coords(i as usize);
        starts[bucket_of(x, y, z) + 1] += 1;
    }
    for k in 1..starts.len() {
        starts[k] += starts[k - 1];
    }
    let mut fill = starts.clone();
    let mut sorted = vec![0u32; rim.len()];
    for &i in &rim {
        let (x, y, z) = grid.coords(i as usize);
        let b = bucket_of(x, y, z);
        sorted[fill[b] as usize] = i;
        fill[b] += 1;
    }
    let changed: Vec<(usize, f32)> = (0..grid.len())
        .into_par_iter()
        .filter(|&i| f[i] > -near && f[i] < r)
        .map(|i| {
            let (x, y, z) = grid.coords(i);
            let p = grid.center(x, y, z);
            let (bx, by, bz) = (x / side, y / side, z / side);
            let mut best = f32::NEG_INFINITY;
            for cz in bz.saturating_sub(1)..(bz + 2).min(bdims[2]) {
                for cy in by.saturating_sub(1)..(by + 2).min(bdims[1]) {
                    for cx in bx.saturating_sub(1)..(bx + 2).min(bdims[0]) {
                        let b = cx + bdims[0] * (cy + bdims[1] * cz);
                        for &q in &sorted[starts[b] as usize..starts[b + 1] as usize] {
                            let (qx, qy, qz) = grid.coords(q as usize);
                            let d = grid.center(qx, qy, qz).sub(p).length();
                            best = best.max(f[q as usize] - d);
                        }
                    }
                }
            }
            (i, f[i].min(best))
        })
        .collect();
    ctl.check()?;
    let mut f = f;
    let mut lowered = Vec::new();
    for (i, v) in changed {
        // Lowered past float noise: the ball does not reach it.
        if v < f[i] - 1e-5 * cell {
            lowered.push(i as u32);
        }
        f[i] = v;
    }
    Ok((f, lowered))
}

/// Moves every value off zero (see [`OFF_ZERO_CELLS`]) and floors the far
/// negative ones.
fn settle(f: &mut [f32], cell: f32) {
    let tiny = OFF_ZERO_CELLS * cell;
    let floor = -NEAR_CELLS * cell;
    f.par_iter_mut().for_each(|v| {
        if v.is_nan() {
            *v = floor;
        } else if *v < tiny {
            *v = v.min(-tiny).max(floor);
        }
    });
}

/// For each piece of the cavity `f` (positive cells, by [`NEIGHBOURS`]),
/// whether it is the largest of its solid part (`bodies`, asked only when
/// there is more than one piece): the one kept.
fn main_pieces<'b>(
    grid: &VoxelGrid,
    f: &[f32],
    bodies: impl FnOnce() -> Result<&'b [u32], Cancelled>,
    ctl: Control<'_>,
) -> Result<(Vec<u32>, Vec<bool>), Cancelled> {
    let (label, sizes) = pieces(grid, |i| f[i] > 0.0, &NEIGHBOURS, ctl)?;
    if sizes.len() < 2 {
        return Ok((label, vec![true; sizes.len()]));
    }
    let bodies = bodies()?;
    // The first cell of each piece tells its part.
    let mut part_of = vec![u32::MAX; sizes.len()];
    for (i, &l) in label.iter().enumerate() {
        if l != u32::MAX && part_of[l as usize] == u32::MAX {
            part_of[l as usize] = bodies[i];
        }
    }
    let mut best: std::collections::HashMap<u32, usize> = std::collections::HashMap::new();
    for (piece, &part) in part_of.iter().enumerate() {
        let entry = best.entry(part).or_insert(piece);
        if sizes[piece] > sizes[*entry] {
            *entry = piece;
        }
    }
    let mut main = vec![false; sizes.len()];
    for piece in best.into_values() {
        main[piece] = true;
    }
    Ok((label, main))
}

/// A cavity made for a plan.
#[derive(Debug)]
pub(crate) struct Shaped {
    /// Its surface, facing into it.
    pub(crate) wall: IndexedMesh,
    /// The cells whose centres it holds.
    pub(crate) cells: usize,
    /// Its field, positive inside it, when asked to keep it (for struts).
    pub(crate) field: Option<Vec<f32>>,
}

/// The cavity `plan` asks for in `volume`, whose solid parts `bodies` gives,
/// from the wall distances `dist_cells` (in cells, exact out to the wall
/// plus half the narrowest channel and a few cells).
pub(crate) fn shape<'b>(
    volume: &Volume,
    bodies: impl FnOnce() -> Result<&'b [u32], Cancelled>,
    dist_cells: &[f32],
    plan: &CavityPlan,
    areas: &[KeepArea],
    keep_field: bool,
    ctl: Control<'_>,
) -> Result<Shaped, Cancelled> {
    let grid = volume.grid();
    let cell = grid.cell_mm;
    ctl.stage(Stage::Keep)?;
    let half = 0.5 * plan.min_channel_mm.max(0.0);
    let half = if half.is_finite() { half } else { 0.0 };
    let wall = plan.wall_mm;
    // The cavity with no area kept solid: its pockets say which are kept.
    let (mut base, base_lowered) = field(volume, dist_cells, wall, &[], half, ctl)?;
    settle(&mut base, cell);
    let (label, main) = main_pieces(&grid, &base, bodies, ctl)?;
    let (mut f, lowered) = if areas.is_empty() {
        (base, base_lowered)
    } else {
        drop(base);
        let (mut f, lowered) = field(volume, dist_cells, wall, areas, half, ctl)?;
        settle(&mut f, cell);
        (f, lowered)
    };
    ctl.check()?;
    // Left solid: every cavity cell not in a kept pocket (an area only
    // lowers the field, so each cell of `f` lies in a pocket of the field
    // without areas).
    let tiny = OFF_ZERO_CELLS * cell;
    f.par_iter_mut().zip(label.par_iter()).for_each(|(v, &l)| {
        if *v > 0.0 && (l == u32::MAX || !main[l as usize]) {
            *v = -tiny;
        }
    });
    drop(label);
    let cells = f.par_iter().filter(|v| **v > 0.0).count();
    ctl.stage(Stage::Contour)?;
    if cells == 0 {
        return Ok(Shaped {
            wall: IndexedMesh::default(),
            cells,
            field: None,
        });
    }
    // Where the field is the wall's exact distance (and the areas'), a
    // corner of the surface is moved onto its true zero: the wall is then
    // exact at every corner, and sharp creases of the cavity (the edges of
    // a box's) are cut by a cell at most, not by the straight line's error
    // across them.
    let solid = volume.solid_mask();
    let mut exact_here: Vec<bool> = solid.to_vec();
    for &i in &lowered {
        exact_here[i as usize] = false;
    }
    let tree = volume.source_surface();
    // Every corner is first placed on the straight line between its edge's
    // values, within a fraction of a cell of the wall: the true distance
    // is only looked for that near (a short search in the model's tree).
    let reach = wall + 0.5 * cell;
    let value = |p: [f64; 3]| -> f64 {
        let q = crate::mesh::Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32);
        let mut v = tree.nearest(q, reach).map_or(0.5 * cell, |d| d - wall);
        for area in areas {
            v = v.min(-area.depth_mm(q));
        }
        f64::from(v)
    };
    // The straight line is off the true zero by about an eighth of the
    // field's second difference along the edge: where that is small (a
    // flat or gently curved wall, most of a cavity) the line is kept, and
    // only edges across a crease are worked out.
    let bend_limit = BEND_CELLS * f64::from(cell);
    let exact = |lo: usize, hi: usize, a: [f64; 3], b: [f64; 3], fa: f64, fb: f64| {
        if !(exact_here[lo] && exact_here[hi]) {
            return None;
        }
        let ahead = (2 * hi).checked_sub(lo).filter(|&k| k < f.len())?;
        let behind = (2 * lo).checked_sub(hi).filter(|&k| k < f.len())?;
        let bend = (f64::from(f[behind]) - 2.0 * fa + fb)
            .abs()
            .max((fa - 2.0 * fb + f64::from(f[ahead])).abs());
        if bend <= bend_limit {
            return None;
        }
        Some(zero_between(a, b, fa, fb, &value))
    };
    let wall = zero_surface(&grid, &f, Some(&exact));
    Ok(Shaped {
        wall,
        cells,
        field: keep_field.then_some(f),
    })
}

/// A corner placed this near the wall's true zero is near enough, in mm:
/// half the 0.01 mm a wall's median is held to.
const CLOSE_ENOUGH_MM: f64 = 0.005;
/// The field's second difference along an edge, in cells, past which its
/// corner is worked out exactly: the straight line misses the zero by about
/// an eighth of it, 0.0125 of a cell (0.009 mm at the default cell) here.
/// A box's crease bends the field by a third of a cell or more; a curved
/// wall of radius `R` by `cell / R` of one, under the limit down to a radius
/// of ten cells.
const BEND_CELLS: f64 = 0.25;

/// Where on the segment `a`–`b` (values `fa` ≤ 0 < `fb` at its ends) the
/// function `value` is zero, as a share of the way from `a`: a few steps of
/// false position, the end that keeps its side weighted down each time so
/// neither end stalls, then the crossing of the straight line between the
/// two true values that bracket the zero.
fn zero_between(
    a: [f64; 3],
    b: [f64; 3],
    fa: f64,
    fb: f64,
    value: &impl Fn([f64; 3]) -> f64,
) -> f64 {
    /// Steps taken: the wall's distance is all but straight along an edge
    /// (it bends only across a crease or a curve), so three land within
    /// 10⁻⁴ of a cell of its zero.
    const STEPS: usize = 2;
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    let (mut v_lo, mut v_hi) = (fa.min(0.0), fb.max(1e-12));
    let (mut w_lo, mut w_hi) = (v_lo, v_hi);
    let mut kept = 0i8;
    for step in 0..STEPS {
        let t = lo + (hi - lo) * w_lo / (w_lo - w_hi);
        if !(t > lo && t < hi) {
            break;
        }
        let p = [0, 1, 2].map(|k| a[k] + t * (b[k] - a[k]));
        let v = value(p);
        if step == 0 && v.abs() <= CLOSE_ENOUGH_MM {
            return t;
        }
        if v <= 0.0 {
            (lo, v_lo, w_lo) = (t, v, v);
            if kept == 1 {
                w_hi *= 0.5;
            }
            kept = 1;
        } else {
            (hi, v_hi, w_hi) = (t, v, v);
            if kept == -1 {
                w_lo *= 0.5;
            }
            kept = -1;
        }
    }
    lo + (hi - lo) * v_lo / (v_lo - v_hi)
}
