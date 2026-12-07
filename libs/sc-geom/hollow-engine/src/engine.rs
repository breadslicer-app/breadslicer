//! The hollow's interface: a [`Session`] per model and grid, asked for a
//! [`Session::preview`] (the cavity to see and put drains on) and an
//! [`Session::apply`] (the printable hollow, drains cut).
//!
//! A session works in the model's own frame, so moving or turning the model
//! keeps it; a new mesh, voxel or scale needs a new one. What it holds and
//! how it answers:
//!
//! - one cavity per settings, kept: a preview builds it and the apply that
//!   follows cuts the hollow from the very same mesh, vertex for vertex
//!   (#29); drains are measured against it, so one that opens on screen
//!   opens in the hollow;
//! - the wall comes from exact distances to the model's triangles near its
//!   surface (within the wall and [`WALL_BAND_MARGIN_VOXELS`] more), kept
//!   and grown as thicker walls ask for more;
//! - the cavity is the contour of those distances as they are: over exact
//!   distances it is even already (#266, #29), and closed as it is made;
//! - the grid built is reported ([`GridInfo`]), with why it is not the one
//!   asked for: too fine for the resolution or the memory allowed, or too
//!   coarse;
//! - solid areas keep material: voxels, spheres or boxes in millimetres, or
//!   a region drawn on screen (#179);
//! - drains (see [`crate::drains`]): measured on the cavity's wall alone,
//!   cut from the model and the wall, then from each infill beam on its
//!   own, as beams overlap the wall and each other (#321); a drain clears
//!   the infill members its channel reaches, whole (#339), and can make a
//!   plug (#318);
//! - volumes are read off the meshes.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use rayon::prelude::*;

pub use crate::drains::{
    DEFAULT_PLUG_CLEARANCE_MM, DRAIN_INFILL_CLEARANCE_MM, DRAIN_OUTSIDE_PROTRUSION_MM,
    DRAIN_PAST_WALL_MM, DrainDepth, DrainHole, DrainPlug, DrainReport,
};
pub use crate::request::{
    BYTES_PER_CELL, DEFAULT_VOXEL_SIZE_MM, GRID_MEMORY_LIMIT_BYTES, GridInfo, GridRequest,
    RESOLUTION_LIMIT, ResolutionBound,
};

use crate::cavity::{CavitySpec, ExactCavity, exact_cavity};
use crate::control::{Cancelled, Control, Stage};
use crate::drains::{clear_channels, drain_cutter, infill_cutter, measure, plug_cutter};
use crate::grid::GridSpec;
use crate::hole::{CutError, intersect, subtract};
use crate::infill::InfillMode;
use crate::mesh::{IndexedMesh, Vec3};
use crate::request::chosen_grid;
use crate::shells::append;
use crate::solid::LassoRegion;
use crate::surface::Surface;
use crate::topology::{EdgeDefects, edge_defects, is_edge_manifold};
use crate::volume::Volume;
use crate::wall::WallDistances;

/// The wall asked for when nothing else is.
pub const DEFAULT_WALL_THICKNESS_MM: f32 = 2.0;
/// How far past the wall distances are exact, in voxels: the contour reads a
/// cell at most a cube's diagonal (√3 voxels) past the wall.
pub const WALL_BAND_MARGIN_VOXELS: f32 = 2.0;

/// What fills the hollow.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HollowFill {
    /// One empty cavity.
    Cavity,
    /// The cavity crossed by beams: a diagonal lattice, or pillars upright
    /// in the session's frame (they turn with the model).
    Infill {
        pattern: InfillMode,
        cell_mm: f32,
        beam_radius_mm: f32,
    },
}

/// Material the hollow keeps.
#[derive(Debug, Clone, PartialEq)]
pub enum SolidArea {
    /// Cells of this session's grid, by index.
    Voxels(Vec<usize>),
    /// Every cell whose centre lies within `radius_mm` of `center`.
    Sphere { center: [f32; 3], radius_mm: f32 },
    /// Every cell whose centre lies in the box.
    Box { min: [f32; 3], max: [f32; 3] },
    /// What lies behind a curve drawn on screen (#179): the cells whose
    /// centres it holds, with the cavity's wall laid on its surface.
    Lasso(LassoRegion),
}

/// What to hollow, whatever the grid.
#[derive(Debug, Clone, PartialEq)]
pub struct HollowSettings {
    pub fill: HollowFill,
    pub wall_thickness_mm: f32,
    pub solid_areas: Vec<SolidArea>,
    /// The narrowest a channel of the cavity may be (#454); 0 keeps all.
    pub min_cavity_width_mm: f32,
}

impl Default for HollowSettings {
    fn default() -> Self {
        Self {
            fill: HollowFill::Cavity,
            wall_thickness_mm: DEFAULT_WALL_THICKNESS_MM,
            solid_areas: Vec::new(),
            min_cavity_width_mm: 0.0,
        }
    }
}

/// Counts and volumes of a preview or a hollow.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HollowStats {
    pub grid: GridInfo,
    pub wall_thickness_mm: f32,
    pub source_triangles: usize,
    pub output_triangles: usize,
    /// Cells inside the model.
    pub occupied_voxels: usize,
    /// Cells the hollow empties.
    pub removed_voxels: usize,
    /// `removed_voxels` times a cell's volume.
    pub voxel_removed_volume_mm3: f64,
    pub source_volume_mm3: f64,
    /// What the cavity's surface encloses (the infill not taken off).
    pub cavity_volume_mm3: f64,
    /// A hollow's own volume.
    pub output_volume_mm3: Option<f64>,
    /// The resin a hollow saves: the model's volume less its own.
    pub removed_volume_mm3: Option<f64>,
}

/// The cavity [`Session::preview`] shows: the one [`Session::apply`] cuts
/// the hollow from with the same settings.
#[derive(Debug, Clone)]
pub struct HollowPreview {
    /// The cavity's wall, facing into the cavity.
    pub cavity: IndexedMesh,
    pub infill: Option<IndexedMesh>,
    pub blocked_voxel_centers: Vec<f32>,
    pub blocked_voxel_indices: Vec<u32>,
    pub stats: HollowStats,
}

/// The printable hollow [`Session::apply`] makes.
#[derive(Debug, Clone)]
pub struct HollowApplied {
    /// Closed: the model, the cavity's wall (and infill), drains cut.
    pub mesh: IndexedMesh,
    /// The cavity's wall (and infill), facing in: the preview's, as it was.
    pub cavity: IndexedMesh,
    pub drains: Vec<DrainReport>,
    /// One for each drain cut that asked for a plug, in drain order.
    pub plugs: Vec<DrainPlug>,
    pub stats: HollowStats,
}

/// Why a hollow could not be made.
#[derive(Debug, Clone, PartialEq)]
pub enum HollowError {
    Cancelled,
    /// The mesh has no triangles.
    EmptyMesh,
    /// The grid would have more cells than the caller allows.
    GridTooLarge {
        cells: usize,
        limit_cells: usize,
    },
    /// The hollow would not be closed: usually an open or self-crossing
    /// model.
    NotClosed(EdgeDefects),
    /// Drain `index` could not be cut.
    Drain {
        index: usize,
        error: CutError,
    },
}

impl std::fmt::Display for HollowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HollowError::Cancelled => f.write_str("cancelled"),
            HollowError::EmptyMesh => f.write_str("the mesh has no triangles"),
            HollowError::GridTooLarge { cells, limit_cells } => write!(
                f,
                "the voxel grid would have {cells} cells (limit {limit_cells})"
            ),
            HollowError::NotClosed(d) => write!(f, "the hollow mesh is not closed ({d:?})"),
            HollowError::Drain { index, error } => write!(f, "drain {}: {error}", index + 1),
        }
    }
}

impl std::error::Error for HollowError {}

impl From<Cancelled> for HollowError {
    fn from(_: Cancelled) -> Self {
        HollowError::Cancelled
    }
}

/// A cavity as a session keeps it, with what drains are measured on (built
/// the first time one is) and the infill the last drains asked for cleared.
#[derive(Debug)]
struct BuiltCavity {
    exact: ExactCavity,
    /// The wall and the infill as one mesh, when there is infill.
    with_infill: OnceLock<IndexedMesh>,
    /// The wall's surface, for measuring drains.
    tree: OnceLock<Surface>,
    /// The infill with the channels of the drains asked for last (#339), and
    /// those drains: a preview's, which the apply after it reuses.
    drained: Mutex<Option<(Vec<DrainHole>, Arc<IndexedMesh>)>>,
}

impl BuiltCavity {
    fn new(exact: ExactCavity) -> Self {
        Self {
            exact,
            with_infill: OnceLock::new(),
            tree: OnceLock::new(),
            drained: Mutex::new(None),
        }
    }

    /// The cavity the hollow carries: the wall, and the infill.
    fn surface(&self) -> &IndexedMesh {
        match &self.exact.infill {
            None => &self.exact.wall,
            Some(infill) => self
                .with_infill
                .get_or_init(|| self.exact.wall.joined(infill)),
        }
    }

    /// The wall and its surface, which a drain opens into: the infill is left
    /// out, since its beams reach into the wall (#321).
    fn drain_target(&self) -> (&IndexedMesh, &Surface) {
        let wall = &self.exact.wall;
        (wall, self.tree.get_or_init(|| Surface::new(wall)))
    }
}

/// The model as a hollow carries it, and what keeps it from being closed.
#[derive(Debug, Clone)]
struct SourceShell {
    /// `None` when that is the session's model as it is.
    mesh: Option<IndexedMesh>,
    defects: EdgeDefects,
}

impl SourceShell {
    /// The model welded (a hair at first, a little more while hairline
    /// cracks stay and nothing else is wrong), unless it is closed as it is
    /// and welding would open it (by dropping a triangle with no area).
    fn of(source: &IndexedMesh) -> Self {
        let own = edge_defects(source);
        let mut welded = source.welded(1e-6);
        let mut defects = edge_defects(&welded);
        let only_cracks = |d: &EdgeDefects| d.open > 0 && d.crowded == 0 && d.same_way == 0;
        if only_cracks(&defects) {
            for fraction in [2e-6_f32, 5e-6, 1e-5] {
                let wider = source.welded(fraction);
                let found = edge_defects(&wider);
                if found.is_clean() {
                    (welded, defects) = (wider, found);
                    break;
                }
            }
        }
        if !defects.is_clean() && own.is_clean() {
            return Self {
                mesh: None,
                defects: own,
            };
        }
        // A closed, compact model welds to itself, numbered anew: keep it.
        let unchanged = own.is_clean()
            && defects.is_clean()
            && welded.triangles.len() == source.triangles.len()
            && welded.positions.len() == source.positions.len();
        Self {
            mesh: (!unchanged).then_some(welded),
            defects,
        }
    }
}

/// A model in voxels, ready for any number of previews and hollows.
#[derive(Debug)]
pub struct Session {
    volume: Volume,
    grid: GridInfo,
    source_volume_mm3: f64,
    /// Whether the model's parts overlapped and are hollowed as one solid,
    /// their union (#453).
    joined_parts: bool,
    /// The exact wall distances measured so far, for the widest band asked:
    /// they only grow, and a narrower wall reads them cut to its band, so a
    /// result never depends on what came before.
    wall: Mutex<Option<Arc<WallDistances>>>,
    /// The cavity built last and the settings it was built for.
    cavity: Mutex<Option<(HollowSettings, Arc<BuiltCavity>)>>,
    /// The model as hollows carry it, made on the first one.
    shell: OnceLock<SourceShell>,
}

impl Clone for Session {
    fn clone(&self) -> Self {
        Self {
            volume: self.volume.clone(),
            grid: self.grid,
            source_volume_mm3: self.source_volume_mm3,
            joined_parts: self.joined_parts,
            wall: Mutex::new(self.measured_wall()),
            cavity: Mutex::new(self.cached_cavity()),
            shell: self.shell.clone(),
        }
    }
}

impl Session {
    /// Puts `mesh` (in a frame of physical millimetres) in voxels of about
    /// the size `request` asks. `max_cells`, when given, refuses a larger
    /// grid before making it. A model whose parts overlap is hollowed as
    /// their union (#453, [`Session::joined_parts`]).
    pub fn build(
        mesh: IndexedMesh,
        request: &GridRequest,
        max_cells: Option<usize>,
        ctl: Control<'_>,
    ) -> Result<Self, HollowError> {
        if mesh.triangles.is_empty() || mesh.positions.is_empty() {
            return Err(HollowError::EmptyMesh);
        }
        let (mesh, joined_parts) = match crate::overlap::joined_parts(&mesh) {
            Some(union) => (union, true),
            None => (mesh, false),
        };
        let bbox = mesh.bbox();
        let (voxel_mm, resolution, bound) = chosen_grid(&bbox, request);
        let cells = GridSpec::for_bbox_with_voxel(&bbox, voxel_mm).cell_count();
        if let Some(limit_cells) = max_cells.filter(|&limit| cells > limit) {
            return Err(HollowError::GridTooLarge { cells, limit_cells });
        }
        let source_volume_mm3 = mesh.signed_volume();
        let volume = Volume::build(mesh, voxel_mm, ctl)?;
        let grid = GridInfo::of(&volume.grid(), request.voxel_size_mm, resolution, bound);
        Ok(Self {
            volume,
            grid,
            source_volume_mm3,
            joined_parts,
            wall: Mutex::new(None),
            cavity: Mutex::new(None),
            shell: OnceLock::new(),
        })
    }

    pub fn grid(&self) -> &GridInfo {
        &self.grid
    }

    /// The model's voxels.
    pub fn inner(&self) -> &Volume {
        &self.volume
    }

    pub fn source_mesh(&self) -> &IndexedMesh {
        self.volume.source_mesh()
    }

    /// Whether the model's parts overlapped and the hollow is of their
    /// union (#453).
    pub fn joined_parts(&self) -> bool {
        self.joined_parts
    }

    fn cached_cavity(&self) -> Option<(HollowSettings, Arc<BuiltCavity>)> {
        self.cavity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn measured_wall(&self) -> Option<Arc<WallDistances>> {
        self.wall
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The cavity of `settings`: the one kept if it was built for them, else
    /// built now and kept instead. Its stages are reported either way.
    fn cavity(
        &self,
        settings: &HollowSettings,
        ctl: Control<'_>,
    ) -> Result<Arc<BuiltCavity>, Cancelled> {
        if let Some((built_for, kept)) = self.cached_cavity()
            && built_for == *settings
        {
            for stage in [Stage::Wall, Stage::Keep, Stage::Contour] {
                ctl.stage(stage)?;
            }
            return Ok(kept);
        }
        // A narrowest channel reads how far past the wall the cavity goes.
        let reach = settings.wall_thickness_mm + 0.5 * settings.min_cavity_width_mm.max(0.0);
        let distances = self.wall_distances(reach, ctl)?;
        let exact = exact_cavity(&self.volume, &self.options(settings), &distances, ctl)?;
        let built = Arc::new(BuiltCavity::new(exact));
        *self.cavity.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((settings.clone(), built.clone()));
        Ok(built)
    }

    /// The wall distances a wall `wall_mm` thick reads, in voxels: exact
    /// within it and [`WALL_BAND_MARGIN_VOXELS`] more. A band once measured
    /// is kept; a wider one measures only the cells it adds, a narrower one
    /// reads the kept band cut to it.
    fn wall_distances(&self, wall_mm: f32, ctl: Control<'_>) -> Result<Vec<f32>, Cancelled> {
        ctl.stage(Stage::Wall)?;
        let band = wall_mm.max(0.2) / self.grid.voxel_mm + WALL_BAND_MARGIN_VOXELS;
        let kept = self.measured_wall();
        let distances = match kept {
            Some(kept) if kept.band() >= band => kept,
            kept => {
                // Whole voxels: dragging the wall measures in fewer steps.
                let fresh = Arc::new(WallDistances::measure(
                    &self.volume,
                    band.ceil(),
                    kept.as_deref(),
                    ctl,
                )?);
                let mut slot = self.wall.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.as_ref().is_none_or(|k| k.band() < fresh.band()) {
                    *slot = Some(fresh.clone());
                }
                fresh
            }
        };
        Ok(distances.clamped(band))
    }

    /// What `hole` would do on the hollow of `settings`, measured as
    /// [`Session::apply`] measures it: a drain reported as missing the
    /// cavity is left out, one that reaches it is cut. Quick enough to ask
    /// on every frame (a few dozen rays). `None` while the session holds no
    /// cavity for `settings`: this never builds one.
    pub fn drain_report(&self, settings: &HollowSettings, hole: &DrainHole) -> Option<DrainReport> {
        let (built_for, built) = self.cached_cavity()?;
        (built_for == *settings).then(|| self.measure(settings, &built, hole))
    }

    /// Makes ready what [`Session::drain_report`] reads on the cavity of
    /// `settings`, if the session holds it, so the first ask is as quick as
    /// the rest. Whether it holds it.
    pub fn prepare_drain_reports(&self, settings: &HollowSettings) -> bool {
        match self.cached_cavity() {
            Some((built_for, built)) if built_for == *settings => {
                built.drain_target();
                true
            }
            _ => false,
        }
    }

    fn measure(
        &self,
        settings: &HollowSettings,
        built: &BuiltCavity,
        hole: &DrainHole,
    ) -> DrainReport {
        measure(
            hole,
            settings.wall_thickness_mm,
            self.volume.source_surface(),
            built.drain_target().1,
        )
    }

    /// The cells of this grid inside the model that `area` covers.
    pub fn solid_area_voxels(&self, area: &SolidArea) -> Vec<usize> {
        let grid = self.volume.grid();
        let covers: Box<dyn Fn(Vec3) -> bool + Send + Sync> = match area {
            SolidArea::Voxels(cells) => {
                return cells
                    .iter()
                    .copied()
                    .filter(|&i| self.volume.is_solid(i))
                    .collect();
            }
            SolidArea::Sphere { center, radius_mm } => {
                let c = Vec3::new(center[0], center[1], center[2]);
                let r2 = radius_mm * radius_mm;
                Box::new(move |p: Vec3| {
                    let d = p.sub(c);
                    d.dot(d) <= r2
                })
            }
            SolidArea::Box { min, max } => {
                let (lo, hi) = (*min, *max);
                Box::new(move |p: Vec3| {
                    let p = p.to_array();
                    (0..3).all(|k| lo[k] <= p[k] && p[k] <= hi[k])
                })
            }
            SolidArea::Lasso(region) => match region.prepared() {
                Some(region) => Box::new(move |p: Vec3| region.contains(p)),
                None => return Vec::new(),
            },
        };
        (0..grid.cell_count())
            .into_par_iter()
            .filter(|&i| {
                self.volume.is_solid(i) && {
                    let (x, y, z) = grid.coords(i);
                    covers(grid.center_world(x, y, z))
                }
            })
            .collect()
    }

    /// What the cavity of `settings` is made to.
    pub(crate) fn options(&self, settings: &HollowSettings) -> CavitySpec {
        let mut blocked: Vec<usize> = settings
            .solid_areas
            .iter()
            .flat_map(|area| self.solid_area_voxels(area))
            .collect();
        blocked.sort_unstable();
        blocked.dedup();
        let infill = match settings.fill {
            HollowFill::Cavity => None,
            HollowFill::Infill {
                pattern,
                cell_mm,
                beam_radius_mm,
            } => Some((pattern, cell_mm, beam_radius_mm)),
        };
        let solid_regions = settings
            .solid_areas
            .iter()
            .filter_map(|area| match area {
                SolidArea::Lasso(region) => Some(region.clone()),
                _ => None,
            })
            .collect();
        CavitySpec {
            wall_mm: settings.wall_thickness_mm,
            blocked,
            infill,
            min_width_mm: settings.min_cavity_width_mm.max(0.0),
            solid_regions,
        }
    }

    fn stats(
        &self,
        settings: &HollowSettings,
        removed_voxels: usize,
        output_triangles: usize,
        cavity: &IndexedMesh,
    ) -> HollowStats {
        let cell = (self.grid.voxel_mm as f64).powi(3);
        HollowStats {
            grid: self.grid,
            wall_thickness_mm: settings.wall_thickness_mm,
            source_triangles: self.source_mesh().triangle_count(),
            output_triangles,
            occupied_voxels: self.volume.occupied_voxels(),
            removed_voxels,
            voxel_removed_volume_mm3: removed_voxels as f64 * cell,
            source_volume_mm3: self.source_volume_mm3,
            // The wall faces into the cavity: its volume comes out negative.
            cavity_volume_mm3: -cavity.signed_volume(),
            output_volume_mm3: None,
            removed_volume_mm3: None,
        }
    }

    /// The cavity `settings` carve, as [`Session::apply`] cuts it.
    pub fn preview(
        &self,
        settings: &HollowSettings,
        ctl: Control<'_>,
    ) -> Result<HollowPreview, HollowError> {
        self.preview_with_drains(settings, &[], ctl)
    }

    /// [`Session::preview`] with `drains` in place: the infill shows the
    /// channels they clear (#339), as the hollow will have it. When that
    /// clearing fails the infill shows whole, and the apply says why.
    pub fn preview_with_drains(
        &self,
        settings: &HollowSettings,
        drains: &[DrainHole],
        ctl: Control<'_>,
    ) -> Result<HollowPreview, HollowError> {
        let built = self.cavity(settings, ctl)?;
        let exact = &built.exact;
        let mut infill = exact.infill.clone();
        if infill.is_some() && !drains.is_empty() {
            let reports: Vec<DrainReport> = drains
                .iter()
                .map(|hole| self.measure(settings, &built, hole))
                .collect();
            match self.drained_infill(&built, drains, &reports, ctl) {
                Ok(Some(cleared)) => infill = Some(cleared.as_ref().clone()),
                Ok(None) | Err(HollowError::Drain { .. }) => {}
                Err(other) => return Err(other),
            }
        }
        Ok(HollowPreview {
            cavity: exact.wall.clone(),
            infill,
            blocked_voxel_centers: exact.blocked_voxel_centers.clone(),
            blocked_voxel_indices: exact.blocked_voxel_indices.clone(),
            stats: self.stats(
                settings,
                exact.removed_voxels,
                exact.wall.triangle_count(),
                &exact.wall,
            ),
        })
    }

    /// The infill of `built` with the channels of `drains` (as `reports`
    /// measured them) cleared, kept for the next ask with the same drains.
    /// `None` without infill or when no drain opens.
    fn drained_infill(
        &self,
        built: &BuiltCavity,
        drains: &[DrainHole],
        reports: &[DrainReport],
        ctl: Control<'_>,
    ) -> Result<Option<Arc<IndexedMesh>>, HollowError> {
        let Some(infill) = built.exact.infill.as_ref() else {
            return Ok(None);
        };
        let channels: Vec<_> = drains
            .iter()
            .zip(reports)
            .enumerate()
            .filter(|(_, (_, report))| report.reaches_cavity)
            .map(|(i, (hole, report))| (i, infill_cutter(hole, report)))
            .collect();
        if channels.is_empty() {
            return Ok(None);
        }
        {
            let kept = built.drained.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((for_drains, cleared)) = kept.as_ref()
                && for_drains == drains
            {
                return Ok(Some(cleared.clone()));
            }
        }
        ctl.check()?;
        let cleared = Arc::new(clear_channels(infill, &channels, built.drain_target()));
        *built.drained.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((drains.to_vec(), cleared.clone()));
        Ok(Some(cleared))
    }

    /// The printable hollow with `drains` cut, or why it cannot be made.
    pub fn apply(
        &self,
        settings: &HollowSettings,
        drains: &[DrainHole],
        ctl: Control<'_>,
    ) -> Result<HollowApplied, HollowError> {
        let built = self.cavity(settings, ctl)?;
        let exact = &built.exact;
        ctl.stage(Stage::Join)?;
        let cavity = built.surface().clone();
        if !exact.closed {
            return Err(HollowError::NotClosed(edge_defects(&cavity)));
        }
        let shell = self
            .shell
            .get_or_init(|| SourceShell::of(self.source_mesh()));
        if !shell.defects.is_clean() {
            return Err(HollowError::NotClosed(shell.defects));
        }
        // Every drain is measured before any is cut, as drain_report does, so
        // none depends on the others or their order.
        let mut reports = Vec::with_capacity(drains.len());
        let mut cut = Vec::new();
        if !drains.is_empty() {
            ctl.stage(Stage::Drains)?;
            for (index, hole) in drains.iter().enumerate() {
                ctl.check()?;
                let report = self.measure(settings, &built, hole);
                if report.reaches_cavity {
                    cut.push((index, drain_cutter(hole, &report)));
                }
                reports.push(report);
            }
        }
        // The model and the cavity on vertices of their own (welding across
        // could move or join them): two closed meshes make a closed one. The
        // infill overlaps the wall and itself, so with drains to cut it joins
        // after them, its channels cleared.
        let infill_after = exact.infill.is_some() && !cut.is_empty();
        let model = shell.mesh.as_ref().unwrap_or(self.source_mesh());
        let mut mesh = model.joined(if infill_after { &exact.wall } else { &cavity });
        // A plug is what its drain takes out of the model and the wall, from
        // the mesh before any drain is cut.
        let mut plugs = Vec::new();
        for (index, _) in &cut {
            let hole = &drains[*index];
            if let Some(clearance) = hole.plug_clearance_mm {
                ctl.check()?;
                let cutter = plug_cutter(hole, &reports[*index], clearance);
                plugs.push(DrainPlug {
                    drain: *index,
                    mesh: intersect(&mesh, &cutter)
                        .ok()
                        .filter(|plug| !plug.triangles.is_empty()),
                });
            }
        }
        for (index, cutter) in &cut {
            ctl.check()?;
            mesh = subtract(&mesh, cutter).map_err(|error| HollowError::Drain {
                index: *index,
                error,
            })?;
        }
        if infill_after && let Some(cleared) = self.drained_infill(&built, drains, &reports, ctl)? {
            append(&mut mesh, &cleared);
        }
        // The model, the cavity and every cut were each checked closed.
        ctl.stage(Stage::Check)?;
        debug_assert!(is_edge_manifold(&mesh));
        let output_volume = mesh.signed_volume();
        let mut stats = self.stats(
            settings,
            exact.removed_voxels,
            mesh.triangle_count(),
            &cavity,
        );
        stats.output_volume_mm3 = Some(output_volume);
        stats.removed_volume_mm3 = Some(self.source_volume_mm3 - output_volume);
        Ok(HollowApplied {
            mesh,
            cavity,
            drains: reports,
            plugs,
            stats,
        })
    }
}

#[cfg(test)]
#[path = "engine_basics.rs"]
mod basics;
#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
