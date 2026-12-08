/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! The voxel grid a model is hollowed on, and how its cell is chosen from
//! what the caller asks.

use crate::mesh::{Aabb, Vec3};

/// The cell edge a hollow is made on when nothing else is asked, in mm.
///
/// What it must do: let the cavity follow a limb a few millimetres thick (a
/// 5 mm arm with a 2 mm wall leaves a 1 mm channel, which shows only when a
/// cell centre falls in it: any cell under 1 mm), keep the wall's error well
/// inside its 0.1 mm tolerance (the cavity's corners sit on the exact wall
/// distance; between them, where the model curves inward with a radius about
/// the wall, a flat facet strays about `cell² / (8·2 mm)`, 0.03 mm here),
/// and let a 91 mm miniature meet the time budget.
///
/// Measured on the 91 mm Wolverine (208 × 185 × 91 mm, 1.9 M triangles,
/// 2 mm wall, 16 threads, quick build): at 0.7 mm prepare 0.74–0.76 s, the
/// first preview 0.19–0.20 s and an apply after it 0.27–0.29 s, inside their
/// 1 s, 0.25 s and 0.6 s; at 0.65 mm the preview takes 0.23–0.24 s and at
/// 0.6 mm 0.26 s, so 0.7 mm is the finest that keeps a fifth of the
/// preview's budget for a busy machine.
pub const DEFAULT_CELL_MM: f32 = 0.7;

/// The most cells along a model's longest side.
///
/// The largest resin plates are about 220 × 125 mm under a 250 mm tall
/// build: their longest side is 357 cells at [`DEFAULT_CELL_MM`], and a
/// 265 mm model (#263) 379. 600 keeps the default cell up to 420 mm, past
/// any plate; the memory budget, not this cap, is what stops a model too
/// large to hollow at the cell asked.
pub const MOST_CELLS_PER_SIDE: u16 = 600;

/// The fewest cells along a model's longest side: a model a few millimetres
/// long (a 5 mm charm) still gets cells of about 0.15 mm, fine enough to
/// show whether a 1 mm wall leaves any room.
pub const LEAST_CELLS_PER_SIDE: u16 = 32;

/// What one cell of the grid costs at the session's peak, in bytes: the
/// inside mask and the seed distance kept with the model, its solid parts,
/// the exact wall distances (kept, and clamped for a request), the cavity's
/// field, its pocket labels, and the buffers of preparing (the seed marks,
/// the distance transform).
///
/// Measured with `tests/memory.rs` (every allocation counted; the peak heap
/// growth of a prepare, a preview and an apply): a 40 mm sphere at 0.3 mm
/// (2.6 M cells) peaks at 36 bytes a cell less its meshes, at 0.2 mm
/// (8.6 M) at 28; the Wolverine grows by 22 bytes for each cell more between
/// 0.7 mm (10.9 M) and 0.5 mm (29.4 M), on top of about 600 MB its 1.9 M
/// triangle meshes take (their trees, the result, its closure check). 40
/// covers the worst measured with room, so the estimate never undercounts.
pub const CELL_COST_BYTES: usize = 40;

/// The most memory a model's grid may take, in bytes, before its cell is
/// made coarser: fixed, never read from the machine, so a model gets the
/// same grid everywhere (#263).
///
/// 1.5 GiB leaves room for the app, the meshes and a slicer beside it on an
/// 8 GB machine. At [`CELL_COST_BYTES`] it holds 40 M cells: a cube of 342
/// cells a side with its margin, so a 230 mm cube keeps the default cell
/// (the test `a_cube_that_keeps_the_default_cell_fits_the_default_memory`),
/// and so does a 265 mm figure of a plate's width.
pub const DEFAULT_GRID_BUDGET_BYTES: usize = 1536 << 20;

/// Cells of margin round a model's box on every side: the outermost layer
/// of cells is then outside the model (each column of the inside fill
/// starts outside), and so is the next, so no cell next to the grid's edge
/// can be inside the cavity, which lies a whole wall (at least 1 mm, over a
/// cell) inside the model: its surface never reaches the edge.
const MARGIN_CELLS: usize = 2;

/// A grid of cubes along the axes: `dims` of them per axis, of edge
/// `cell_mm`, the corner of cube (0, 0, 0) at `origin`. Cubes are numbered x
/// fastest, then y, then z.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoxelGrid {
    pub dims: [usize; 3],
    pub cell_mm: f32,
    pub origin: Vec3,
}

impl VoxelGrid {
    /// Cubes of `cell_mm` over `bbox`, with [`MARGIN_CELLS`] more on every
    /// side.
    pub fn around(bbox: &Aabb, cell_mm: f32) -> Self {
        let pad = MARGIN_CELLS as f32 * cell_mm;
        let extent = bbox.max.sub(bbox.min);
        let count = |e: f32| {
            let n = (e / cell_mm).floor();
            (if n.is_finite() && n > 0.0 {
                n as usize
            } else {
                0
            }) + 1
                + 2 * MARGIN_CELLS
        };
        Self {
            dims: [count(extent.x), count(extent.y), count(extent.z)],
            cell_mm,
            origin: bbox.min.sub(Vec3::new(pad, pad, pad)),
        }
    }

    /// How many cubes.
    pub fn len(&self) -> usize {
        self.dims[0] * self.dims[1] * self.dims[2]
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn index(&self, x: usize, y: usize, z: usize) -> usize {
        x + self.dims[0] * (y + self.dims[1] * z)
    }

    pub fn coords(&self, index: usize) -> (usize, usize, usize) {
        let x = index % self.dims[0];
        let rest = index / self.dims[0];
        (x, rest % self.dims[1], rest / self.dims[1])
    }

    pub fn contains(&self, x: isize, y: isize, z: isize) -> bool {
        x >= 0
            && y >= 0
            && z >= 0
            && (x as usize) < self.dims[0]
            && (y as usize) < self.dims[1]
            && (z as usize) < self.dims[2]
    }

    /// The centre of cube `(x, y, z)`.
    pub fn center(&self, x: usize, y: usize, z: usize) -> Vec3 {
        let at = |i: usize, from: f32| from + (i as f32 + 0.5) * self.cell_mm;
        Vec3::new(
            at(x, self.origin.x),
            at(y, self.origin.y),
            at(z, self.origin.z),
        )
    }

    /// The cube holding `p`.
    pub fn cell_of(&self, p: Vec3) -> Option<usize> {
        let at = |v: f32, from: f32| ((v - from) / self.cell_mm).floor();
        let (x, y, z) = (
            at(p.x, self.origin.x),
            at(p.y, self.origin.y),
            at(p.z, self.origin.z),
        );
        if !(x.is_finite() && y.is_finite() && z.is_finite()) {
            return None;
        }
        let (x, y, z) = (x as isize, y as isize, z as isize);
        self.contains(x, y, z)
            .then(|| self.index(x as usize, y as usize, z as usize))
    }
}

/// The grid a caller asks for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct GridAsk {
    /// The cell edge wanted, in mm.
    pub cell_mm: f32,
    /// The most cells along the model's longest side.
    pub max_cells_per_side: u16,
    /// The most memory the model's grid may take ([`CELL_COST_BYTES`] a
    /// cell).
    pub max_bytes: usize,
}

impl Default for GridAsk {
    fn default() -> Self {
        Self {
            cell_mm: DEFAULT_CELL_MM,
            max_cells_per_side: MOST_CELLS_PER_SIDE,
            max_bytes: DEFAULT_GRID_BUDGET_BYTES,
        }
    }
}

/// Why the cell built differs from the one asked, beyond rounding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GridLimit {
    /// Coarser: the cells along the longest side were capped.
    TooManyPerSide { wanted: u32, most: u16 },
    /// Coarser: the finest grid that fits the memory budget.
    OverMemory { wanted: u32, budget_bytes: usize },
    /// Finer: a small model gets at least this many cells a side.
    TooFewPerSide { wanted: u32, least: u16 },
}

/// The grid a model was prepared on.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct GridReport {
    pub asked_cell_mm: f32,
    /// The cell edge built: the longest side over `cells_on_longest_side`.
    pub cell_mm: f32,
    pub cells_on_longest_side: u16,
    /// `None` when only rounding separates built from asked.
    pub limit: Option<GridLimit>,
    /// Cells per axis, the margin included.
    pub dims: [usize; 3],
    /// The corner of cell (0, 0, 0).
    pub origin: [f32; 3],
    /// `dims`' product times [`CELL_COST_BYTES`].
    pub estimated_bytes: usize,
}

/// A grid that would hold more cells than the caller allows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct TooLarge {
    pub(crate) cells: usize,
    pub(crate) limit_cells: usize,
}

/// The grid for a model of box `bbox` (with a positive, finite longest side)
/// as `ask` asks, or the error when it holds more than `max_cells` cells.
/// Nothing is allocated.
pub(crate) fn choose(
    bbox: &Aabb,
    ask: &GridAsk,
    max_cells: Option<usize>,
) -> Result<(VoxelGrid, GridReport), TooLarge> {
    let extent = bbox.max.sub(bbox.min);
    let longest = extent.x.max(extent.y).max(extent.z);
    let asked = if ask.cell_mm.is_finite() && ask.cell_mm > 0.0 {
        ask.cell_mm
    } else {
        DEFAULT_CELL_MM
    };
    // The nearest whole number of cells to the cell asked, so the cell
    // built is within half a cell's worth of it over the model.
    let wanted_f = (longest / asked).round().max(1.0);
    let wanted = wanted_f.min(u32::MAX as f32) as u32;
    let most = u32::from(ask.max_cells_per_side.min(MOST_CELLS_PER_SIDE)).max(1);
    let least = u32::from(LEAST_CELLS_PER_SIDE).min(most);
    let (mut cells, mut limit) = if wanted > most {
        (
            most,
            Some(GridLimit::TooManyPerSide {
                wanted,
                most: most as u16,
            }),
        )
    } else if wanted < least {
        (
            least,
            Some(GridLimit::TooFewPerSide {
                wanted,
                least: least as u16,
            }),
        )
    } else {
        (wanted, None)
    };
    let grid_of = |n: u32| VoxelGrid::around(bbox, longest / n as f32);
    let bytes = |g: &VoxelGrid| g.len().saturating_mul(CELL_COST_BYTES);
    if bytes(&grid_of(cells)) > ask.max_bytes {
        // The finest that fits: the largest count whose grid does.
        let (mut lo, mut hi) = (1u32, cells);
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if bytes(&grid_of(mid)) <= ask.max_bytes {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        cells = lo;
        limit = Some(GridLimit::OverMemory {
            wanted,
            budget_bytes: ask.max_bytes,
        });
    }
    let grid = grid_of(cells);
    if let Some(limit_cells) = max_cells
        && grid.len() > limit_cells
    {
        return Err(TooLarge {
            cells: grid.len(),
            limit_cells,
        });
    }
    let report = GridReport {
        asked_cell_mm: asked,
        cell_mm: grid.cell_mm,
        cells_on_longest_side: cells.min(u32::from(u16::MAX)) as u16,
        limit,
        dims: grid.dims,
        origin: grid.origin.to_array(),
        estimated_bytes: bytes(&grid),
    };
    Ok((grid, report))
}
