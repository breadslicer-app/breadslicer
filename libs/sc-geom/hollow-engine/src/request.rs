//! How fine a grid a hollow is worked out on: what is asked for, and what is
//! built.

use crate::grid::GridSpec;
use crate::mesh::Aabb;

/// The voxel edge asked for when nothing else is.
pub const DEFAULT_VOXEL_SIZE_MM: f32 = 0.65;
/// The most voxels a grid may have along the model's longest side.
pub const RESOLUTION_LIMIT: u16 = 512;
/// The fewest voxels a grid has along the model's longest side.
pub(crate) const MIN_VOXEL_RESOLUTION: u16 = 24;
/// What one cell of the grid costs at the session's peak, in bytes: its
/// masks, rough and exact distances and their working copy, labels, and the
/// cavity's field.
pub const BYTES_PER_CELL: usize = 28;
/// The memory a grid may take unless asked otherwise: 1 GiB, about 38 M
/// cells. Fixed, not read from the free memory, so a model gets the same
/// grid on every machine, run after run, preview and hollow alike.
pub const GRID_MEMORY_LIMIT_BYTES: usize = 1 << 30;

/// How fine a grid to build.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridRequest {
    /// The voxel edge wanted, in millimetres.
    pub voxel_size_mm: f32,
    /// The most voxels along the longest side, up to [`RESOLUTION_LIMIT`].
    pub max_resolution: u16,
    /// The most memory the grid may take, at [`BYTES_PER_CELL`]; past it the
    /// voxel grows to the finest that fits.
    pub max_memory_bytes: usize,
}

impl Default for GridRequest {
    fn default() -> Self {
        Self {
            voxel_size_mm: DEFAULT_VOXEL_SIZE_MM,
            max_resolution: RESOLUTION_LIMIT,
            max_memory_bytes: GRID_MEMORY_LIMIT_BYTES,
        }
    }
}

/// Why the voxel built is not the one asked for (beyond rounding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionBound {
    /// More voxels were wanted than `max` allows: the voxel is larger.
    Coarsened { wanted: u32, max: u16 },
    /// The grid would have taken more than `limit_bytes`: the voxel is the
    /// finest that fits. `wanted` is the resolution asked for.
    MemoryLimited { wanted: u32, limit_bytes: usize },
    /// Fewer voxels were wanted than `min`: the voxel is smaller.
    Refined { wanted: u32, min: u16 },
}

/// The grid a session built.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridInfo {
    pub requested_voxel_mm: f32,
    /// The voxel edge built: the longest side over `resolution`.
    pub voxel_mm: f32,
    /// Voxels along the longest side.
    pub resolution: u16,
    pub bound: Option<ResolutionBound>,
    /// Cells along each axis, a margin included.
    pub dims: [usize; 3],
    /// The corner of cell `(0, 0, 0)` in the session's frame.
    pub origin: [f32; 3],
    pub memory_estimate_bytes: usize,
}

/// The grid to build round `bbox` for `request`: the voxel edge, the
/// resolution it makes along the longest side, and why it is not the one
/// asked for.
pub(crate) fn chosen_grid(
    bbox: &Aabb,
    request: &GridRequest,
) -> (f32, u16, Option<ResolutionBound>) {
    let size = bbox.max.sub(bbox.min);
    let longest = size.x.max(size.y).max(size.z).max(1e-3);
    let wanted = (longest / request.voxel_size_mm.max(0.05)).round().max(1.0) as u32;
    let most = request
        .max_resolution
        .clamp(MIN_VOXEL_RESOLUTION, RESOLUTION_LIMIT);
    let (mut resolution, mut bound) = match wanted {
        w if w > most as u32 => (most, Some(ResolutionBound::Coarsened { wanted, max: most })),
        w if w < MIN_VOXEL_RESOLUTION as u32 => (
            MIN_VOXEL_RESOLUTION,
            Some(ResolutionBound::Refined {
                wanted,
                min: MIN_VOXEL_RESOLUTION,
            }),
        ),
        w => (w as u16, None),
    };
    let edge = |r: u16| (longest / r as f32).max(0.05);
    let cells = |r: u16| GridSpec::for_bbox_with_voxel(bbox, edge(r)).cell_count();
    let room = request.max_memory_bytes / BYTES_PER_CELL;
    if cells(resolution) > room {
        // Down a step at a time to the finest grid that fits: cells only
        // shrink with the resolution, and there are at most a few hundred.
        while resolution > MIN_VOXEL_RESOLUTION && cells(resolution) > room {
            resolution -= 1;
        }
        bound = Some(ResolutionBound::MemoryLimited {
            wanted,
            limit_bytes: request.max_memory_bytes,
        });
    }
    (edge(resolution), resolution, bound)
}

impl GridInfo {
    pub(crate) fn of(
        grid: &GridSpec,
        requested_voxel_mm: f32,
        resolution: u16,
        bound: Option<ResolutionBound>,
    ) -> Self {
        Self {
            requested_voxel_mm,
            voxel_mm: grid.voxel_mm,
            resolution,
            bound,
            dims: [grid.nx, grid.ny, grid.nz],
            origin: grid.min.to_array(),
            memory_estimate_bytes: grid.cell_count() * BYTES_PER_CELL,
        }
    }
}
