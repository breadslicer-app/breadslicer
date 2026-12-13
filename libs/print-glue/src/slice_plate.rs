/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: Apache-2.0
 */

//! The scene-slicing application service.
//!
//! - [`slice_plate`] slices a scene for a printer + material pairing and yields
//!   a [`SlicedPlate`], with the material's scale compensation applied to each
//!   model and its supports (#227).
//! - [`schedule_for_selection`] resolves the layer schedule such a slice would
//!   use, without slicing.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};

use sc_print_primitives::{AaLevel, PanelRotation, PositiveFiniteMm, ScaleCompensation};
use sc_print_profiles::{EffectiveMaterial, PrinterProfile, resolve_scale_compensation};
use sc_scene::Scene;
use sc_scene::node::NodeId;
use sc_sl1cer::adaptive::AdaptiveLayers;
use sc_sl1cer::contour::{ContourStack, LayerAlignmentError, merge_stacks};
use sc_sl1cer::error::SliceSceneError;
use sc_sl1cer::profile::{LayerSchedule, PackingMode, SliceProfile, VariableSchedule};
use sc_sl1cer::{
    CancelToken, LeafSlices, SliceOutcome, SliceProgress, slice_scene_leaves,
    slice_scene_with_progress,
};
use sc_sla_formats::RasterSetup;
use sc_sla_formats::layer_images::{LitMeasure, lit_areas_mm2, lit_measures};
use sc_sla_formats::z_aa::ZLayers;

use crate::prepare::{UnsliceableSelection, adaptive_profile, slice_profile_for_selection};
use crate::scale_compensation::{
    LeafPivots, SupportOwners, compensated_heights, compensated_scene, scale_factors,
    support_box_mm,
};

/// The per-print slicing inputs that come from neither profile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlicingParams {
    /// Per-print layer-height choice; `None` resolves it from the printer +
    /// material pairing.
    pub layer_height_request: Option<PositiveFiniteMm>,
    /// Thicker first layer; `None` inherits the layer height.
    pub first_layer_height: Option<PositiveFiniteMm>,
    /// Anti-aliasing level forwarded to the engine's slice profile.
    pub aa_level: AaLevel,
    /// Adaptive layer heights (#60), in this range; `None` slices every
    /// layer at the layer height.
    pub adaptive: Option<AdaptiveLayers>,
}

/// Why [`slice_plate`] produced no slices.
#[derive(Debug)]
pub enum SlicePlateError {
    /// The selection or the scene yields no slice profile.
    Prepare(UnsliceableSelection),
    /// The engine rejected the scene.
    Engine(SliceSceneError),
}

impl fmt::Display for SlicePlateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prepare(err) => err.fmt(f),
            Self::Engine(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for SlicePlateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Prepare(err) => Some(err),
            Self::Engine(err) => Some(err),
        }
    }
}

/// How a [`slice_plate`] run ended.
#[derive(Debug)]
pub enum SliceRun {
    /// The run finished and produced the plate's slices.
    Completed(SlicedPlate),
    /// The cancel token was tripped; no slices were produced.
    Cancelled,
}

/// One completed slicing run: every leaf's contour stack, all on the layer grid
/// of one shared schedule.
#[derive(Debug)]
pub struct SlicedPlate {
    pub(crate) leaves: Vec<LeafSlices>,
    pub(crate) profile: SliceProfile,
    pub(crate) scale: ScaleCompensation,
    /// The point each leaf was scaled about in X and Y, for a compensation
    /// that changes anything.
    pub(crate) pivots: LeafPivots,
    /// The box the support leaves take once scaled.
    pub(crate) support_box_mm: Option<[f64; 5]>,
}

/// Where a run's scale compensation sends the scene's points: what a tip
/// placed after the run needs to be read as the run's slices are.
#[derive(Clone, Debug, PartialEq)]
pub struct PlateFrame {
    factors: [f64; 3],
    pivots: LeafPivots,
    /// Where the sliced plate's centre stands in the scene, mm: a run of one
    /// of several plates slices its models moved to the origin (#547).
    origin: [f64; 2],
}

impl Default for PlateFrame {
    /// A run that changed no dimension.
    fn default() -> Self {
        Self {
            factors: [1.0; 3],
            pivots: Vec::new(),
            origin: [0.0; 2],
        }
    }
}

impl PlateFrame {
    /// The same frame for a run of the plate whose centre stands at `origin`
    /// in the scene (#547): its points move to the origin before anything.
    pub fn with_origin(self, origin: [f64; 2]) -> Self {
        Self { origin, ..self }
    }

    /// Where the sliced plate's centre stands in the scene, mm: what a point
    /// of the run's slices is moved by to stand where the scene has it.
    pub fn origin(&self) -> [f64; 2] {
        self.origin
    }

    /// Return where `point` (millimetres, as the scene has it) of `leaf`
    /// lands in the sliced leaves, once scaled about that leaf's pivot in X
    /// and Y and about the plate in Z.
    pub fn point_mm(&self, leaf: NodeId, point: [f64; 3]) -> [f64; 3] {
        let point = [
            point[0] - self.origin[0],
            point[1] - self.origin[1],
            point[2],
        ];
        let [fx, fy, fz] = self.factors;
        let [cx, cy] = self
            .pivots
            .iter()
            .find(|(id, _)| *id == leaf)
            .map_or([0.0, 0.0], |(_, pivot)| *pivot);
        [
            cx + (point[0] - cx) * fx,
            cy + (point[1] - cy) * fy,
            point[2] * fz,
        ]
    }
}

impl SlicedPlate {
    /// Return the per-leaf stacks, in the engine's discovery order.
    pub fn leaves(&self) -> &[LeafSlices] {
        &self.leaves
    }

    /// Return the layer schedule shared by every leaf stack.
    pub fn schedule(&self) -> &LayerSchedule {
        self.profile.layer_schedule()
    }

    /// Return the engine input the run was sliced with.
    pub fn profile(&self) -> &SliceProfile {
        &self.profile
    }

    /// Return the scale compensation the leaves were sliced with.
    pub fn scale_compensation(&self) -> ScaleCompensation {
        self.scale
    }

    /// Return where a height of `height_mm` above the plate in the scene
    /// lands in the sliced leaves, once scaled in Z about the plate.
    pub fn compensated_height_mm(&self, height_mm: f64) -> f64 {
        height_mm * scale_factors(self.scale)[2]
    }

    /// Return where `point` (millimetres, as the scene has it) of leaf `leaf`
    /// lands in the sliced leaves, once scaled about that leaf's pivot in X
    /// and Y and about the plate in Z.
    pub fn compensated_point_mm(&self, leaf: NodeId, point: [f64; 3]) -> [f64; 3] {
        self.frame().point_mm(leaf, point)
    }

    /// Return where the run sends the scene's points.
    pub fn frame(&self) -> PlateFrame {
        PlateFrame {
            factors: scale_factors(self.scale),
            pivots: self.pivots.clone(),
            origin: [0.0; 2],
        }
    }

    /// Return the box the support leaves take once scaled, `[min x, min y,
    /// max x, max y, top]` in millimetres; `None` without support leaves. It
    /// is read from the meshes' vertices, whatever the layers.
    pub fn support_box_mm(&self) -> Option<[f64; 5]> {
        self.support_box_mm
    }

    /// Merge the per-leaf stacks into the whole plate's contours.
    ///
    /// Fails only when stacks disagree on their layer grid; the leaves of one
    /// run share one schedule and always merge.
    pub fn merge(self) -> Result<PlateContours, LayerAlignmentError> {
        self.merge_with(None)
    }

    /// Merge the per-leaf stacks, then `extra` stacks cut on the same
    /// schedule, into the whole plate's contours: solid added to the plate
    /// after slicing, such as the cavities a review fills (#132).
    ///
    /// Fails when a stack does not follow the run's layer grid.
    pub fn merge_with(
        self,
        extra: impl IntoIterator<Item = ContourStack>,
    ) -> Result<PlateContours, LayerAlignmentError> {
        let stack = merge_stacks(
            self.leaves
                .into_iter()
                .map(LeafSlices::into_stack)
                .chain(extra)
                .collect(),
        )?;
        Ok(PlateContours {
            stack: Arc::new(stack),
            schedule: self.profile.layer_schedule().clone(),
            lit: Arc::default(),
        })
    }
}

/// The whole plate's contour stack and the layer schedule it was cut on. The
/// stack is shared: a clone costs nothing, and the stack can outlive the holder
/// on another thread, as a save needs.
#[derive(Clone, Debug)]
pub struct PlateContours {
    stack: Arc<ContourStack>,
    schedule: LayerSchedule,
    /// The area each layer lights, once measured, and the raster it was
    /// measured with; shared by the clones, as the stack is.
    lit: Arc<Mutex<Option<LitAreas>>>,
}

/// The area each layer of a plate lights (#115, #434), and the raster
/// that lights them, unturned and without anti-aliasing: neither changes the
/// area.
#[derive(Debug)]
struct LitAreas {
    raster: RasterSetup,
    areas_mm2: Arc<[f64]>,
    /// Each layer's area with its perimeter, from the same pixels (#240),
    /// once something asks for the perimeters: an export alone needs only
    /// the areas, which take two thirds of the time.
    measures: Option<Arc<[LitMeasure]>>,
}

impl PlateContours {
    /// Pair a stack with the layer schedule it was cut on.
    ///
    /// Only the layer counts are compared, so a stack cut on another grid with
    /// the same number of layers is accepted.
    pub fn new(stack: ContourStack, schedule: LayerSchedule) -> Result<Self, MismatchedLayerCount> {
        let stack_layers = stack.layers().len();
        let schedule_layers = schedule.total_layers();
        if u32::try_from(stack_layers) != Ok(schedule_layers) {
            return Err(MismatchedLayerCount {
                stack_layers,
                schedule_layers,
            });
        }
        Ok(Self {
            stack: Arc::new(stack),
            schedule,
            lit: Arc::default(),
        })
    }

    /// Return the plate's contour stack.
    pub fn stack(&self) -> &ContourStack {
        &self.stack
    }

    /// Return the plate's contour stack as a handle that shares it.
    pub fn shared_stack(&self) -> Arc<ContourStack> {
        Arc::clone(&self.stack)
    }

    /// Return the layer schedule the stack was cut on.
    pub fn schedule(&self) -> &LayerSchedule {
        &self.schedule
    }

    /// Return the area each layer lights on `raster`'s pixels, in square
    /// millimetres (#115, #434). Measured once per raster and kept, so a slice
    /// can measure it in the background and an estimate read it at once.
    ///
    /// The pixels are taken whole, without anti-aliasing: its greys add up to
    /// the same area, at a 30th of the time (Worm, 3536 layers on the M7 Pro:
    /// 329.944 ml in 0.9 s; with 4× anti-aliasing 329.942 ml in 26.6 s).
    pub fn lit_areas_mm2(&self, raster: &RasterSetup) -> Arc<[f64]> {
        self.lit(raster, false, |known| Arc::clone(&known.areas_mm2))
    }

    /// Return the area and the perimeter each layer lights on `raster`'s
    /// pixels (#240, #94), measured with [`Self::lit_areas_mm2`] and kept
    /// with it: the peel of each layer grows with them.
    pub fn lit_measures(&self, raster: &RasterSetup) -> Arc<[LitMeasure]> {
        self.lit(raster, true, |known| {
            Arc::clone(known.measures.as_ref().expect("measured with perimeters"))
        })
    }

    /// What `read` takes of the layers' lit areas on `raster`, measured
    /// the first time.
    fn lit<T>(
        &self,
        raster: &RasterSetup,
        perimeters: bool,
        read: impl FnOnce(&LitAreas) -> T,
    ) -> T {
        let raster = raster
            .clone()
            .with_panel_rotation(PanelRotation::None)
            .with_aa(AaLevel::Off)
            .with_z_layers(None)
            .with_lead_layers(0);
        let mut lit = self.lit.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = lit
            .as_ref()
            .filter(|known| known.raster == raster && (known.measures.is_some() || !perimeters))
        {
            return read(known);
        }
        let known = if perimeters {
            let measures: Arc<[LitMeasure]> = lit_measures(&self.stack, &raster).into();
            LitAreas {
                raster,
                areas_mm2: measures.iter().map(|measure| measure.area_mm2).collect(),
                measures: Some(measures),
            }
        } else {
            LitAreas {
                areas_mm2: lit_areas_mm2(&self.stack, &raster).into(),
                raster,
                measures: None,
            }
        };
        let value = read(&known);
        *lit = Some(known);
        value
    }

    /// Return the resin the layers cure with `raster`'s settings, in cubic
    /// millimetres: each layer's lit area times its height, so parts that
    /// overlap count once and a hollow counts what its walls take (#115,
    /// #434).
    pub fn lit_volume_mm3(&self, raster: &RasterSetup) -> f64 {
        let areas = self.lit_areas_mm2(raster);
        let mut below = 0.0;
        self.schedule
            .iter_slab_tops()
            .zip(areas.iter())
            .map(|(top, area)| {
                let height = top - below;
                below = top;
                area * height
            })
            .sum()
    }

    /// Keep only the first `layers` layers, and the schedule's slabs under
    /// them. A count at or past the stack's length keeps everything.
    pub(crate) fn truncated(self, layers: NonZeroU32) -> Self {
        let kept = usize::try_from(layers.get()).unwrap_or(usize::MAX);
        if kept >= self.stack.layers().len() {
            return self;
        }
        let lit = self
            .lit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|known| LitAreas {
                raster: known.raster.clone(),
                areas_mm2: known.areas_mm2[..kept.min(known.areas_mm2.len())].into(),
                measures: known
                    .measures
                    .as_ref()
                    .map(|measures| measures[..kept.min(measures.len())].into()),
            });
        Self {
            lit: Arc::new(Mutex::new(lit)),
            stack: Arc::new(ContourStack::new_unchecked(
                self.stack.layers()[..kept].to_vec(),
            )),
            schedule: self.schedule.truncated(layers),
        }
    }
}

/// Returned when a stack and a schedule disagree on the number of layers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MismatchedLayerCount {
    /// Layers in the stack.
    pub stack_layers: usize,
    /// Layers in the schedule.
    pub schedule_layers: u32,
}

impl fmt::Display for MismatchedLayerCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the contour stack has {} layers, but its layer schedule has {}",
            self.stack_layers, self.schedule_layers,
        )
    }
}

impl std::error::Error for MismatchedLayerCount {}

/// Slice every mesh leaf of `scene` for the chosen printer and material:
/// scale each model and its supports by the material's scale compensation,
/// resolve the layer schedule from the profiles and `params`, then run the
/// engine under `cancel`, reporting per-layer progress through `on_progress`.
///
/// `supports` names the support leaves and the model each stands on; every
/// other leaf is a model. With no compensation the scene is sliced as it is.
pub fn slice_plate<F>(
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    params: &SlicingParams,
    supports: &SupportOwners,
    cancel: &CancelToken,
    on_progress: F,
) -> Result<SliceRun, SlicePlateError>
where
    F: Fn(SliceProgress) + Sync,
{
    let scale = resolve_scale_compensation(printer, material);
    let (compensated, pivots) = compensated_scene(scene, scale, supports).unzip();
    let scene = compensated.as_ref().unwrap_or(scene);
    let profile =
        profile_for(scene, printer, material, params).map_err(SlicePlateError::Prepare)?;
    let support_box_mm = support_box_mm(scene, supports);
    match slice_scene_with_progress(scene, &profile, cancel, on_progress)
        .map_err(SlicePlateError::Engine)?
    {
        SliceOutcome::Cancelled => Ok(SliceRun::Cancelled),
        SliceOutcome::Completed(leaves) => Ok(SliceRun::Completed(SlicedPlate {
            leaves,
            profile,
            scale,
            pivots: pivots.unwrap_or_default(),
            support_box_mm,
        })),
    }
}

/// How many times Z anti-aliasing cuts the models inside each layer (#814).
pub const Z_SUB_LAYERS: usize = 4;

/// Why the models could not be cut for Z anti-aliasing (#814).
pub type ZLayersError = Box<dyn std::error::Error + Send + Sync>;

/// The models of `scene` cut [`Z_SUB_LAYERS`] times inside each layer a
/// [`slice_plate`] of it with the same selection cuts, and its `supports`
/// leaves cut on those layers, for Z anti-aliasing (#814). Each model and
/// support is scaled as that slice scales it (`owners`), so they stand where
/// its layers have them. `None` without models, or once `cancel` trips.
#[allow(clippy::too_many_arguments)]
pub fn z_layers(
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    params: &SlicingParams,
    owners: &SupportOwners,
    supports: &[NodeId],
    cancel: &CancelToken,
) -> Result<Option<ZLayers>, ZLayersError> {
    let sub = Z_SUB_LAYERS;
    let scale = resolve_scale_compensation(printer, material);
    let compensated = compensated_scene(scene, scale, owners).map(|(scene, _)| scene);
    let scene = compensated.as_ref().unwrap_or(scene);
    let profile = profile_for(scene, printer, material, params)?;
    let schedule = profile.layer_schedule();
    let layers = schedule.total_layers() as usize;
    // The slab of each layer, cut `sub` times from its bottom up: each cut
    // at the middle of a sub-slab.
    let mut tops = Vec::with_capacity(layers * sub);
    let mut below = 0.0;
    for top in schedule.iter_slab_tops() {
        for k in 1..=sub {
            let at = below + (top - below) * k as f64 / sub as f64;
            tops.push(PositiveFiniteMm::new(at)?);
        }
        below = top;
    }
    let nominal = PositiveFiniteMm::new(schedule.nominal_layer_height().value() / sub as f64)?;
    let fine = SliceProfile::new(
        *profile.build_volume(),
        *profile.pixel_resolution(),
        LayerSchedule::Variable(VariableSchedule::new(tops, nominal)?),
        profile.mirror(),
        profile.aa_level(),
        profile.packing_mode(),
    );
    let is_support = |leaf: NodeId| supports.contains(&leaf);
    let SliceOutcome::Completed(models) =
        slice_scene_leaves(scene, &fine, cancel, &|leaf| !is_support(leaf))?
    else {
        return Ok(None);
    };
    if models.is_empty() {
        return Ok(None);
    }
    let unaligned = |err: LayerAlignmentError| format!("the cuts do not line up: {err:?}");
    let models = merge_stacks(models.into_iter().map(LeafSlices::into_stack).collect())
        .map_err(unaligned)?;
    let supports = if supports.is_empty() {
        None
    } else {
        let SliceOutcome::Completed(cut) =
            slice_scene_leaves(scene, &profile, cancel, &is_support)?
        else {
            return Ok(None);
        };
        (!cut.is_empty())
            .then(|| merge_stacks(cut.into_iter().map(LeafSlices::into_stack).collect()))
            .transpose()
            .map_err(unaligned)?
    };
    Ok(Some(ZLayers::new(sub, layers, models, supports)?))
}

/// Resolve the layer schedule that slicing `scene` with this selection would
/// use, without slicing: the scene's height once scaled in Z by the
/// material's scale compensation, as [`slice_plate`] scales it.
pub fn schedule_for_selection(
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    params: &SlicingParams,
) -> Result<LayerSchedule, UnsliceableSelection> {
    let scale = resolve_scale_compensation(printer, material);
    let compensated = compensated_heights(scene, scale);
    let scene = compensated.as_ref().unwrap_or(scene);
    Ok(profile_for(scene, printer, material, params)?
        .layer_schedule()
        .clone())
}

/// The engine input slicing `scene` with this selection would use, without
/// slicing: its layers, screen and height, as [`slice_plate`] resolves them.
pub fn plate_profile(
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    params: &SlicingParams,
) -> Result<SliceProfile, UnsliceableSelection> {
    let scale = resolve_scale_compensation(printer, material);
    let compensated = compensated_heights(scene, scale);
    let scene = compensated.as_ref().unwrap_or(scene);
    profile_for(scene, printer, material, params)
}

fn profile_for(
    scene: &Scene,
    printer: &PrinterProfile,
    material: &EffectiveMaterial,
    params: &SlicingParams,
) -> Result<SliceProfile, UnsliceableSelection> {
    let profile = slice_profile_for_selection(
        scene,
        printer,
        material,
        params.layer_height_request,
        params.first_layer_height,
        params.aa_level,
        PackingMode::None,
    )?;
    Ok(match params.adaptive {
        Some(layers) => adaptive_profile(scene, printer, material, profile, layers),
        None => profile,
    })
}
