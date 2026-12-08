/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: MIT
 */

//! A model prepared for hollowing, and what it answers: the cavity to show,
//! the hollow to print, what a drain would do.
//!
//! Preparing voxelizes the model once (what does not depend on the plan).
//! A plan's cavity is then made once and kept, the last one only: showing
//! it and carving it use the very same cavity, so the print is what the
//! preview showed, triangle for triangle (#29). The exact wall distances are
//! measured as far in as a plan needs and kept too; each plan reads them
//! clamped to its own reach, so a plan never depends on the ones before it.

use std::sync::{Arc, Mutex, OnceLock};

use crate::cavity::{bodies, shape};
use crate::control::{Cancelled, Control, Stage};
use crate::drains::{
    DrainCheck, DrainSpec, Opening, PROBE_START_MM, Plug, SAME_SURFACE_MM, channel_cutter,
    check_of, drain_line, drain_sides, opening_across, plug_cutter, strut_cutter,
};
use crate::grid::{GridAsk, GridReport, choose};
use crate::hole::{CutError, intersect, subtract};
use crate::mesh::{IndexedMesh, Vec3};
use crate::overlap::joined_parts;
use crate::plan::{CavityPlan, Fill, KeepArea};
use crate::shells::append;
use crate::struts::{Builder, remove_reached_struts};
use crate::surface::Surface;
use crate::topology::{EdgeDefects, edge_defects, is_edge_manifold};
use crate::volume::Volume;
use crate::wall::WallDistances;

/// How far in the wall distances prepare measures reach, in mm: the
/// default wall and half the 2 mm narrowest channel the app keeps by default
/// (#454), so the first preview of a model measures nothing more. A thicker
/// wall measures on from there, as far as it needs.
const PREPARED_REACH_MM: f32 = crate::plan::DEFAULT_WALL_MM + 1.0;

/// The band of wall distances, in cells, a cavity reaching `reach_mm` in
/// needs.
fn band_for(reach_mm: f32, cell_mm: f32) -> f32 {
    reach_mm / cell_mm + BAND_SLACK_CELLS
}

/// How many cells past the wall (and half the narrowest channel) the wall
/// distances are measured exactly: the cavity surface is placed between cell
/// centres up to a cell's diagonal (1.73 cells) apart, and the channel's
/// sweep reads the field a cell beyond its centres; 3 covers both.
const BAND_SLACK_CELLS: f32 = 3.0;

/// What a hollow counted.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct HollowCounts {
    pub grid: GridReport,
    pub wall_mm: f32,
    pub source_triangles: usize,
    /// The shown wall and struts for a show; the whole result for a carve.
    pub output_triangles: usize,
    /// Cells whose centre is inside the model.
    pub inside_cells: usize,
    /// Cells whose centre is inside the cavity; 0: no room to hollow (#448).
    pub cavity_cells: usize,
    pub cavity_cells_volume_mm3: f64,
    pub source_volume_mm3: f64,
    /// What the cavity surface encloses (struts not taken off).
    pub cavity_volume_mm3: f64,
    /// A carve's: the result's volume.
    pub result_volume_mm3: Option<f64>,
    /// A carve's: the source's volume less the result's.
    pub resin_saved_mm3: Option<f64>,
}

/// The cavity to show.
#[derive(Clone, Debug)]
pub struct CavityView {
    /// The cavity's surface, facing into it.
    pub wall: IndexedMesh,
    pub struts: Option<IndexedMesh>,
    pub counts: HollowCounts,
}

/// The hollow to print.
#[derive(Clone, Debug)]
pub struct Carved {
    /// Printable, edge-manifold.
    pub mesh: IndexedMesh,
    /// The view's wall and struts, joined, before any drain.
    pub cavity: IndexedMesh,
    /// One per drain asked, in order.
    pub drains: Vec<DrainCheck>,
    /// One per drain that opens and asked for a plug, in drain order.
    pub plugs: Vec<Plug>,
    pub counts: HollowCounts,
}

/// Why a hollow could not be made.
#[derive(Clone, PartialEq, Debug)]
pub enum HollowFailure {
    Cancelled,
    NoTriangles,
    GridTooLarge {
        cells: usize,
        limit_cells: usize,
    },
    /// The model, or the result, is not closed.
    NotClosed(EdgeDefects),
    /// Drain `index` (from 0) could not be cut.
    DrainCut {
        index: usize,
        error: CutError,
    },
}

impl std::fmt::Display for HollowFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HollowFailure::Cancelled => write!(f, "The hollow was cancelled."),
            HollowFailure::NoTriangles => write!(f, "The model has no triangles to hollow."),
            HollowFailure::GridTooLarge { cells, limit_cells } => write!(
                f,
                "The model needs a grid of {cells} cells to hollow, more than the {limit_cells} allowed."
            ),
            HollowFailure::NotClosed(defects) => write!(
                f,
                "The model is not closed, so it cannot be hollowed ({defects:?}). Repair it first."
            ),
            HollowFailure::DrainCut { index, error } => {
                write!(f, "Drain {} could not be cut: {error}.", index + 1)
            }
        }
    }
}

impl std::error::Error for HollowFailure {}

impl From<Cancelled> for HollowFailure {
    fn from(_: Cancelled) -> Self {
        HollowFailure::Cancelled
    }
}

/// A plan's cavity, as made once and kept.
#[derive(Debug)]
pub(crate) struct ShapedCavity {
    wall: IndexedMesh,
    struts: Option<IndexedMesh>,
    cells: usize,
    volume_mm3: f64,
    /// The wall's tree, for drains (and struts), built when first needed.
    wall_tree: OnceLock<Surface>,
}

impl ShapedCavity {
    fn tree(&self) -> &Surface {
        self.wall_tree.get_or_init(|| Surface::new(&self.wall))
    }

    /// What drains are measured against: the wall, without struts, and its
    /// tree.
    pub(crate) fn drain_target(&self) -> (&IndexedMesh, &Surface) {
        (&self.wall, self.tree())
    }

    /// The wall and struts, joined.
    fn joined(&self) -> IndexedMesh {
        match &self.struts {
            Some(struts) => self.wall.joined(struts),
            None => self.wall.clone(),
        }
    }
}

/// A model ready to be hollowed, as many times and ways as asked.
#[derive(Debug)]
pub struct HollowModel {
    volume: Volume,
    grid: GridReport,
    joined: bool,
    /// The solid part each cell belongs to.
    bodies: Vec<u32>,
    /// What keeps the source from being closed, worked out at the first
    /// carve.
    defects: OnceLock<EdgeDefects>,
    /// The wall distances prepare measured, out to [`PREPARED_REACH_MM`].
    first_band: Arc<WallDistances>,
    source_volume_mm3: f64,
    /// The widest band of exact wall distances measured so far.
    wall: Mutex<Option<Arc<WallDistances>>>,
    /// The last plan's cavity.
    cavity: Mutex<Option<(CavityPlan, Arc<ShapedCavity>)>>,
}

/// The surfaces a ray from `origin` along `dir` crosses, one distance each.
fn surfaces_along(tree: &Surface, origin: Vec3, dir: Vec3) -> Vec<f32> {
    let mut out: Vec<f32> = Vec::new();
    for t in tree.distances(origin, dir) {
        if out.last().is_none_or(|&last| t - last > SAME_SURFACE_MM) {
            out.push(t);
        }
    }
    out
}

impl HollowModel {
    /// Prepares `mesh` (closed, facing out, millimetres) on the grid `ask`
    /// asks for, failing before allocating it when it would hold more than
    /// `max_cells` cells.
    pub fn prepare(
        mesh: IndexedMesh,
        ask: &GridAsk,
        max_cells: Option<usize>,
        ctl: Control<'_>,
    ) -> Result<Self, HollowFailure> {
        if mesh.triangles.is_empty() {
            return Err(HollowFailure::NoTriangles);
        }
        ctl.check()?;
        let (source, joined) = match joined_parts(&mesh) {
            Some(union) => (union, true),
            None => (mesh, false),
        };
        let bbox = source.bbox();
        let extent = bbox.max.sub(bbox.min);
        let longest = extent.x.max(extent.y).max(extent.z);
        if !(longest.is_finite() && longest > 0.0) {
            return Err(HollowFailure::NoTriangles);
        }
        let (_, grid) = choose(&bbox, ask, max_cells).map_err(|e| HollowFailure::GridTooLarge {
            cells: e.cells,
            limit_cells: e.limit_cells,
        })?;
        let source_volume_mm3 = source.signed_volume();
        let volume = Volume::build(source, grid.cell_mm, ctl)?;
        ctl.stage(Stage::Wall)?;
        // The solid parts are labelled on one core while the others measure.
        let (first_band, bodies) = rayon::join(
            || {
                WallDistances::measure(
                    &volume,
                    band_for(PREPARED_REACH_MM, grid.cell_mm),
                    None,
                    ctl,
                )
            },
            || bodies(&volume, ctl),
        );
        let first_band = Arc::new(first_band?);
        let bodies = bodies?;
        Ok(Self {
            volume,
            grid,
            joined,
            bodies,
            defects: OnceLock::new(),
            first_band,
            source_volume_mm3,
            wall: Mutex::new(None),
            cavity: Mutex::new(None),
        })
    }

    pub fn grid(&self) -> &GridReport {
        &self.grid
    }

    pub fn volume(&self) -> &Volume {
        &self.volume
    }

    /// The mesh hollowed: the union of the model's parts when they overlapped
    /// (#453), the model as given otherwise.
    pub fn source(&self) -> &IndexedMesh {
        self.volume.source_mesh()
    }

    /// Whether overlapping parts were joined before hollowing (#453).
    pub fn parts_were_joined(&self) -> bool {
        self.joined
    }

    /// The cavity `plan` makes, to show.
    pub fn show(&self, plan: &CavityPlan, ctl: Control<'_>) -> Result<CavityView, HollowFailure> {
        self.show_with_drains(plan, &[], ctl)
    }

    /// The cavity `plan` makes, its struts without those `drains` take away
    /// (#339), as the carve with those drains will have them.
    pub fn show_with_drains(
        &self,
        plan: &CavityPlan,
        drains: &[DrainSpec],
        ctl: Control<'_>,
    ) -> Result<CavityView, HollowFailure> {
        let cavity = self.cavity_for(plan, ctl)?;
        let struts = cavity.struts.as_ref().map(|struts| {
            if drains.is_empty() {
                return struts.clone();
            }
            let cutters: Vec<_> = drains
                .iter()
                .enumerate()
                .filter_map(|(index, spec)| {
                    let check = self.check_on(&cavity, spec);
                    check.opens.then(|| (index, strut_cutter(spec, &check)))
                })
                .collect();
            remove_reached_struts(struts, &cutters, cavity.drain_target())
        });
        let output =
            cavity.wall.triangle_count() + struts.as_ref().map_or(0, |s| s.triangle_count());
        Ok(CavityView {
            wall: cavity.wall.clone(),
            struts,
            counts: self.counts(plan, &cavity, output, None),
        })
    }

    /// The hollow `plan` makes, with `drains` cut: the source, the cavity of
    /// [`HollowModel::show`] and its struts, every drain measured on that
    /// hollow before any is cut.
    pub fn carve(
        &self,
        plan: &CavityPlan,
        drains: &[DrainSpec],
        ctl: Control<'_>,
    ) -> Result<Carved, HollowFailure> {
        let cavity = self.cavity_for(plan, ctl)?;
        ctl.stage(Stage::Join)?;
        let defects = *self.defects.get_or_init(|| edge_defects(self.source()));
        if !defects.is_clean() {
            return Err(HollowFailure::NotClosed(defects));
        }
        let joined = cavity.joined();
        let checks: Vec<DrainCheck> = drains
            .iter()
            .map(|spec| self.check_on(&cavity, spec))
            .collect();
        let mut plugs = Vec::new();
        let opened: Vec<usize> = (0..drains.len()).filter(|&i| checks[i].opens).collect();
        let mesh = if drains.is_empty() {
            self.source().joined(&joined)
        } else {
            ctl.stage(Stage::Drains)?;
            if opened.is_empty() {
                self.source().joined(&joined)
            } else {
                let body = self.source().joined(&cavity.wall);
                for &index in &opened {
                    let spec = &drains[index];
                    if let Some(clearance) = spec.plug_clearance_mm {
                        ctl.check()?;
                        let cutter = plug_cutter(spec, &checks[index], clearance);
                        let mesh = intersect(&body, &cutter).ok().filter(|plug| {
                            !plug.triangles.is_empty()
                                && is_edge_manifold(plug)
                                && plug.signed_volume() > 0.0
                        });
                        plugs.push(Plug { drain: index, mesh });
                    }
                }
                let mut mesh = body;
                for &index in &opened {
                    ctl.check()?;
                    let cutter = channel_cutter(&drains[index], &checks[index]);
                    mesh = subtract(&mesh, &cutter)
                        .map_err(|error| HollowFailure::DrainCut { index, error })?;
                }
                if let Some(struts) = &cavity.struts {
                    ctl.check()?;
                    let cutters: Vec<_> = opened
                        .iter()
                        .map(|&i| (i, strut_cutter(&drains[i], &checks[i])))
                        .collect();
                    append(
                        &mut mesh,
                        &remove_reached_struts(struts, &cutters, cavity.drain_target()),
                    );
                }
                mesh
            }
        };
        ctl.stage(Stage::Check)?;
        let defects = edge_defects(&mesh);
        if !defects.is_clean() {
            return Err(HollowFailure::NotClosed(defects));
        }
        let result = mesh.signed_volume();
        let counts = self.counts(plan, &cavity, mesh.triangle_count(), Some(result));
        Ok(Carved {
            mesh,
            cavity: joined,
            drains: checks,
            plugs,
            counts,
        })
    }

    /// What `drain` does on the cavity of `plan`, as a carve would cut it;
    /// `None` when that cavity is not the one kept (nothing is built here).
    pub fn check_drain(&self, plan: &CavityPlan, drain: &DrainSpec) -> Option<DrainCheck> {
        let cavity = self.cached(plan)?;
        Some(self.check_on(&cavity, drain))
    }

    /// Builds what drain checks on the cavity of `plan` need (its tree), and
    /// says whether that cavity is the one kept.
    pub fn warm_drain_checks(&self, plan: &CavityPlan) -> bool {
        match self.cached(plan) {
            Some(cavity) => {
                cavity.tree();
                true
            }
            None => false,
        }
    }

    fn cached(&self, plan: &CavityPlan) -> Option<Arc<ShapedCavity>> {
        let slot = self.cavity.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|(kept, _)| kept == plan)
            .map(|(_, cavity)| cavity.clone())
    }

    /// The cavity of `plan`: the one kept, or one made now, which is then
    /// kept. Reports the stages a cavity goes through either way.
    fn cavity_for(
        &self,
        plan: &CavityPlan,
        ctl: Control<'_>,
    ) -> Result<Arc<ShapedCavity>, HollowFailure> {
        let struts = matches!(plan.fill, Fill::Struts { .. });
        ctl.stage(Stage::Wall)?;
        if let Some(cavity) = self.cached(plan) {
            ctl.stage(Stage::Keep)?;
            ctl.stage(Stage::Contour)?;
            if struts {
                ctl.stage(Stage::Infill)?;
            }
            return Ok(cavity);
        }
        let cell = self.grid.cell_mm;
        let wall_mm = if plan.wall_mm.is_finite() {
            plan.wall_mm.max(0.0)
        } else {
            0.0
        };
        let channel = if plan.min_channel_mm.is_finite() {
            plan.min_channel_mm.max(0.0)
        } else {
            0.0
        };
        let band = band_for(wall_mm + 0.5 * channel, cell);
        let distances = self.wall_distances(band, ctl)?;
        let dist = distances.clamped(band);
        drop(distances);
        let areas: Vec<KeepArea> = plan.keep_solid.iter().filter_map(KeepArea::of).collect();
        let plan_read = CavityPlan {
            wall_mm,
            min_channel_mm: channel,
            ..plan.clone()
        };
        let bodies = || -> Result<&[u32], Cancelled> { Ok(&self.bodies) };
        let struts_asked = matches!(plan.fill, Fill::Struts { .. });
        let shaped = shape(
            &self.volume,
            bodies,
            &dist,
            &plan_read,
            &areas,
            struts_asked,
            ctl,
        )?;
        drop(dist);
        let volume_mm3 = -shaped.wall.signed_volume();
        let cavity = ShapedCavity {
            wall: shaped.wall,
            struts: None,
            cells: shaped.cells,
            volume_mm3,
            wall_tree: OnceLock::new(),
        };
        let cavity = match plan.fill {
            Fill::Empty => cavity,
            Fill::Struts {
                style,
                spacing_mm,
                radius_mm,
            } => {
                ctl.stage(Stage::Infill)?;
                let built = Builder {
                    style,
                    spacing_mm,
                    radius_mm,
                    wall_mm,
                    cavity: &cavity.wall,
                    field: shaped.field.as_deref().unwrap_or(&[]),
                    grid: self.volume.grid(),
                    source_tree: self.volume.source_surface(),
                    areas: &areas,
                }
                .build(ctl)?;
                ShapedCavity {
                    struts: Some(built),
                    ..cavity
                }
            }
        };
        let cavity = Arc::new(cavity);
        *self.cavity.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((plan.clone(), cavity.clone()));
        Ok(cavity)
    }

    /// The exact wall distances out to `band` cells: the band kept when it
    /// reaches that far, else measured now (from the one kept) and kept.
    fn wall_distances(&self, band: f32, ctl: Control<'_>) -> Result<Arc<WallDistances>, Cancelled> {
        if self.first_band.band() >= band {
            return Ok(self.first_band.clone());
        }
        let kept = self.wall.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(kept) = &kept
            && kept.band() >= band
        {
            return Ok(kept.clone());
        }
        let kept = kept.or_else(|| Some(self.first_band.clone()));
        let measured = Arc::new(WallDistances::measure(
            &self.volume,
            band,
            kept.as_deref(),
            ctl,
        )?);
        let mut slot = self.wall.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_none_or(|old| old.band() < band) {
            *slot = Some(measured.clone());
        }
        Ok(measured)
    }

    /// Where `spec` meets `cavity` through the model's solid, if it does.
    fn opening_on(&self, cavity: &ShapedCavity, spec: &DrainSpec, sides: usize) -> Option<Opening> {
        let (center, axis) = drain_line(spec)?;
        let start = center.sub(axis.scale(PROBE_START_MM));
        let skin = surfaces_along(self.volume.source_surface(), start, axis);
        // The ray starts outside the model and enters it near the click.
        let entry = *skin.first()?;
        if skin.len() % 2 == 1 || entry > 2.0 * PROBE_START_MM + SAME_SURFACE_MM {
            return None;
        }
        let tree = cavity.tree();
        let walls = surfaces_along(tree, start, axis);
        let k = walls.iter().position(|&t| t > entry)?;
        let enter = walls[k];
        // Out of the solid into the air outside before the cavity: an arm,
        // a gap, then the body.
        if skin.get(1).is_some_and(|&out| out < enter) {
            return None;
        }
        let leave = walls.get(k + 1).copied().unwrap_or(f32::INFINITY);
        let probe = |offset: Vec3| -> Option<(f32, f32)> {
            let hits = surfaces_along(tree, start.add(offset), axis);
            let first = *hits.first()?;
            Some((first, hits.get(1).copied().unwrap_or(f32::INFINITY)))
        };
        Some(opening_across(spec, axis, sides, (enter, leave), probe))
    }

    fn check_on(&self, cavity: &ShapedCavity, spec: &DrainSpec) -> DrainCheck {
        let sides = drain_sides(spec);
        check_of(spec, self.opening_on(cavity, spec, sides), sides)
    }

    fn counts(
        &self,
        plan: &CavityPlan,
        cavity: &ShapedCavity,
        output_triangles: usize,
        result: Option<f64>,
    ) -> HollowCounts {
        let cell = f64::from(self.grid.cell_mm);
        HollowCounts {
            grid: self.grid,
            wall_mm: plan.wall_mm,
            source_triangles: self.source().triangle_count(),
            output_triangles,
            inside_cells: self.volume.occupied_voxels(),
            cavity_cells: cavity.cells,
            cavity_cells_volume_mm3: cavity.cells as f64 * cell * cell * cell,
            source_volume_mm3: self.source_volume_mm3,
            cavity_volume_mm3: cavity.volume_mm3,
            result_volume_mm3: result,
            resin_saved_mm3: result.map(|r| self.source_volume_mm3 - r),
        }
    }

    /// The cavity kept and the plan it was made for.
    #[cfg(test)]
    pub(crate) fn cached_cavity(&self) -> Option<(CavityPlan, Arc<ShapedCavity>)> {
        self.cavity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The exact wall distances measured so far.
    #[cfg(test)]
    pub(crate) fn measured_wall(&self) -> Option<Arc<WallDistances>> {
        self.wall.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "engine_basics.rs"]
mod basics;
