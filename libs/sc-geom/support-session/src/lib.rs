//! Supports for a SoulCrafted scene (`bread_support_pipeline`), as a
//! cancellable background job.
//!
//! Every mesh leaf of the scene (CSG refused, as the slicer refuses it) is one
//! model, baked to world space. A mesh this crate produced earlier carries
//! [`SUPPORT_MESH_NAME`] and is skipped, so a second run does not support
//! the previous supports. The result is one support set per model (#197):
//! the slicer's tessellation of that model's supports and of a raft drawn
//! from its own roots, welded by exact position into one [`IndexedMesh`],
//! and the session that edits them.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use bread_support_geom::geom::Vec3;
use bread_support_geom::geom::buffer_geometry::BufferGeometry;
use bread_support_geom::perf::{PerfEntry, PerfFrame};
use bread_support_mesh::features::slicing::smooth_shafts::{ShaftStyle, SmoothShaftParams};
use bread_support_mesh::rafts::crenelated::geometry::model_plate_footprint::ModelTransform;
use bread_support_model::support_kinds::get_support_type_descriptor;
use bread_support_model::types::{SupportCollections, SupportState};
use bread_support_pipeline::plate::{
    NEIGHBOUR_CLEARANCE_MM, NEIGHBOUR_REACH_MM, PlateModel, as_hosts, crowding, without,
};
use bread_support_pipeline::{
    ModelInput, PipelineError, PipelineSettings, Stage, plan_supports_with, prescan_models,
};
use rayon::prelude::*;
use sc_geom_transport_inprocess::{JobError, JobHandle, JobProgress, JobWorker};
pub use sc_mesh_core::MeshRole;
use sc_mesh_core::{IndexedMesh, IndexedTriangle, MeshMetadata, Vertex};
use sc_scene::{CsgPolicy, NodeId, Scene, SceneError, bake_mesh_to_world};

mod compare;
mod document;
mod hand_log;
mod options;
mod pixels;
mod session;
mod shift;
/// The zone presets that ship, and how one is applied.
pub mod zone_presets {
    pub use bread_support_model::auto_support::presets::*;
    pub use bread_support_pipeline::apply_zone_preset;
}

pub use bread_support_bracing::auto_brace::HandBraceRefusal;
pub use bread_support_model::auto_bracing::settings::{AutoBracingPattern, GridDiagonal};
pub use bread_support_model::auto_support::zone_rules::{
    AreaBand, BaseTip, OverhangRule, StabilizationRule, SupportSize, ZoneRules,
};
pub use bread_support_pipeline::{KeepOut, ScanCache};
pub use bread_support_placement::native::overhang::{
    is_overhang_normal_z, overhang_and_stability_from_soup, overhang_normal_z_limit,
};
pub use document::{
    Drawings, ModelChanged, ModelStamp, RestoreError, RestoredSet, SUPPORT_DOCUMENT_VERSION,
    SUPPORT_GENERATOR, is_support_generator,
};
pub use hand_log::{HandEditKind, KeptEdits, LostEdit, LostWhy};
pub use options::{DEFAULT_SUPPORT_LIFT_MM, RaftMode, SupportOptions, recommended_lift_mm};
pub use pixels::{MIN_TIP_PIXELS, narrowest_tip_mm};
pub use session::{
    AddNote, AddOptions, BraceEnd, COVERED_AGREEMENT, COVERED_SURFACE_MM, EditError, EditPreview,
    HandShape, ImportedPlan, PartSizes, REVIEW_NUDGE_MM, SupportContact, SupportJoint,
    SupportParts, SupportPiece, SupportPieceKind, SupportSession,
};

/// The name the generated support mesh carries.
pub const SUPPORT_MESH_NAME: &str = "Supports";

/// The name one raft for all carries (#556): the raft under every set of a
/// plate standing on one, a mesh of its own.
pub const PLATE_RAFT_NAME: &str = "Raft";

/// Whether `mesh` is one raft for all (#556).
pub fn is_plate_raft(mesh: &IndexedMesh) -> bool {
    role_of(mesh) == Some(MeshRole::Raft)
}

/// What `mesh` is when it is not a model (#228).
pub fn role_of(mesh: &IndexedMesh) -> Option<MeshRole> {
    mesh.meta().as_ref().and_then(|m| m.role)
}

/// One raft for all (#556): a raft of lines under the roots of every set of
/// `sets` that stands on one, each moved by its motion (where its leaf moved
/// it since its session was drawn), in world space. `None` when none does
/// or nothing is drawn.
pub fn plate_raft(
    sets: &[(&SupportSession, sc_mesh_core::transform::AffineTransform3D)],
) -> Option<IndexedMesh> {
    let on: Vec<_> = sets
        .iter()
        .filter(|(session, _)| session.stands_on_one_raft())
        .collect();
    let raft = on.first()?.0.raft_settings();
    let mut circles: Vec<_> = on
        .iter()
        .flat_map(|(session, motion)| session.raft_roots(motion))
        .collect();
    // The same scene draws the same raft whatever order its sets come in.
    circles.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    let sink = bread_support_mesh::features::slicing::support_world_triangles::plate_raft_parts(
        &circles, &raft,
    )
    .ok()?;
    weld_parts(&sink.floats, &sink.parts, PLATE_RAFT_NAME)
}

/// The name support meshes carried before, still found in saved projects.
const LEGACY_SUPPORT_MESH_NAME: &str = "Supports (DragonFruit)";

/// Whether a mesh named `name` is generated supports, under the current name
/// or the one projects saved earlier carry.
pub fn is_support_mesh_name(name: &str) -> bool {
    name == SUPPORT_MESH_NAME || name == LEGACY_SUPPORT_MESH_NAME
}

/// Whether `mesh` is generated supports.
pub fn is_support_mesh(mesh: &IndexedMesh) -> bool {
    role_of(mesh) == Some(MeshRole::Supports)
}

pub use sc_mesh_core::presupported::{
    IMPORTED_SUPPORTS_NAME, is_imported_supports, is_imported_supports_name,
};

/// Whether a mesh named `name` is supports of any kind: generated here, or
/// imported with a pre-supported file (#258).
pub fn is_any_support_mesh_name(name: &str) -> bool {
    is_support_mesh_name(name) || is_imported_supports_name(name) || name == PLATE_RAFT_NAME
}

/// Whether `mesh` is supports of any kind: generated here, or imported with
/// a pre-supported file (#258). Neither is a model: a run supports neither,
/// and neither is hollowed, oriented or arranged on its own.
pub fn is_any_support_mesh(mesh: &IndexedMesh) -> bool {
    role_of(mesh).is_some()
}

/// What the run is asked for.
#[derive(Debug, Clone)]
pub struct SupportRequest {
    /// The slicing layer height the island scan bands by.
    pub layer_height_mm: f64,
    /// The printer's pixel pitch (X, Y) in mm, kept with the settings a set
    /// was made from.
    pub pixel_pitch_mm: Option<[f64; 2]>,
    /// Scans a [`start_prescan`] already made. Models it does not match
    /// (moved since, other settings) are scanned by the run as usual; the
    /// result is the same either way.
    pub prescanned: Option<Arc<ScanCache>>,
    /// The settings a person picked (a preset); ignored when `settings` is
    /// given.
    pub options: SupportOptions,
    /// Every other setting of the run.
    pub settings: Option<PipelineSettings>,
    /// The models to support, by leaf, in any order; `None` for every model
    /// of the scene. Leaves that are not models are skipped.
    pub models: Option<Vec<NodeId>>,
    /// Models whose supports are made again keeping the hand edits of their
    /// set (#408): by leaf, the session of the set before. Each such model's
    /// new set gets those edits put back where they still fit, and says how
    /// it went ([`ModelSupportSet::kept`]).
    pub keep_edits: Vec<(NodeId, SupportSession)>,
    /// Models that stand on a raft of their own (#198): by leaf, the options
    /// whose raft their new set is drawn on, in place of `options`' raft.
    pub own_rafts: Vec<(NodeId, SupportOptions)>,
    /// Models made with options of their own (#723): by leaf, the options
    /// their set is made with in place of `options` (a preset picked by
    /// the model's height). A group is made with its first member's.
    pub model_options: Vec<(NodeId, SupportOptions)>,
    /// Where no tip may land (#465): the channels of the hollows' drains,
    /// in world space.
    pub keep_out: Vec<KeepOut>,
    /// Groups of models made as one structure (#475), by leaf: run together
    /// as they stand, their supports braced to each other's.
    pub together: Vec<Vec<NodeId>>,
    /// The supports of a group hang from any member's trunks, not only
    /// their own model's (#725): a plate made as one structure. Supports
    /// placed again clear of a neighbour may hang from its trunks too.
    pub share_hosts: bool,
    /// Every set keeps clear of the models standing near its own (#725):
    /// the supports made for a model alone that come within their radius
    /// and [`NEIGHBOUR_CLEARANCE_MM`] of another model are placed again,
    /// routed round it. On by default.
    pub clear_of_neighbours: bool,
    /// The faces painted as detail (#186), by leaf, in the order of its
    /// mesh's faces: tips keep off them where they can. A run reads them off
    /// its scene; set by hand, they stand in for it.
    pub detail: Vec<(NodeId, Arc<[bool]>)>,
}

impl Default for SupportRequest {
    fn default() -> Self {
        SupportRequest {
            layer_height_mm: 0.05,
            pixel_pitch_mm: None,
            prescanned: None,
            options: SupportOptions::default(),
            settings: None,
            models: None,
            keep_edits: Vec::new(),
            own_rafts: Vec::new(),
            model_options: Vec::new(),
            keep_out: Vec::new(),
            together: Vec::new(),
            share_hosts: false,
            clear_of_neighbours: true,
            detail: Vec::new(),
        }
    }
}

/// One model's supports from a run (#197).
#[derive(Debug, Clone)]
pub struct ModelSupportSet {
    /// The model's leaf.
    pub model: NodeId,
    /// Its supports and raft as one welded mesh, `None` when nothing was
    /// placed on it.
    pub mesh: Option<IndexedMesh>,
    /// Its supports, kept for editing by hand.
    pub session: SupportSession,
    /// For a model of [`SupportRequest::keep_edits`]: which hand edits of
    /// its old set were put back.
    pub kept: Option<KeptEdits>,
    /// For a copy standing as another model of the run stands (#561): the
    /// set it took its supports from, and how they were turned and moved
    /// onto it. Its mesh is that set's, so a caller may show that set's
    /// mesh under [`SameDrawing::transform`] instead of a copy of it.
    pub same_as: Option<SameDrawing>,
}

/// Where a copy's supports come from (#561): set `set` of the outcome,
/// turned by `angle` radians about Z through the origin, then moved by
/// `delta` (mm along X and Y).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SameDrawing {
    pub set: usize,
    pub angle: f64,
    pub delta: [f64; 2],
}

impl SameDrawing {
    /// The motion as a scene transform: the turn, then the move.
    pub fn transform(&self) -> sc_mesh_core::transform::Transform3D {
        use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
        Transform3D::Affine(
            AffineTransform3D::from_translation([self.delta[0], self.delta[1], 0.0])
                .compose(&AffineTransform3D::from_rotation_z(self.angle)),
        )
    }
}

/// What a finished run hands back.
#[derive(Debug, Clone)]
pub struct SupportOutcome {
    /// One set per model the run covered, in scene order.
    pub sets: Vec<ModelSupportSet>,
    /// The support state the plans left, every model's.
    pub support: SupportState,
    /// Models the run covered, and the islands it found on them.
    pub models: usize,
    pub islands: usize,
    /// Placed supports by type (`trunk`, `branch`, ...), summed over models.
    pub placed: Vec<(String, u64)>,
    pub triangles: usize,
    /// Models whose supports, made for another copy (#561), run into a
    /// neighbouring model: Arrange all spaces them out.
    pub crowded: Vec<NodeId>,
    /// Models whose raft could not be cut clear of the models around it
    /// (#467): it was drawn without that clearance, under them.
    pub rafts_uncleared: Vec<NodeId>,
    /// Supports the plan took off once sized (they crossed the model or
    /// another shaft) and could not place again (#236): their contacts are
    /// left for Fix all. Contacts no support clear of the neighbours could
    /// hold (#725) count here too.
    pub unplaced: usize,
    /// How the sets were kept clear of their neighbours (#725).
    pub plate: PlateReport,
    /// Where the run spent its time.
    pub timings: PerfFrame,
}

/// How a run kept each set clear of the models standing near it (#725).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlateReport {
    /// Sets that had supports too near a neighbour.
    pub sets: usize,
    /// Supports found too near a neighbour.
    pub crowded: usize,
    /// Of them, how many of each kind (`trunk`, `brace`, ...).
    pub crowded_kinds: Vec<(String, usize)>,
    /// Supports taken off with them (what hung from them included).
    pub taken: usize,
    /// Contacts placed again clear of the neighbours.
    pub placed: usize,
    /// Of them, hanging from a neighbour's trunk.
    pub on_neighbours: usize,
    /// Contacts left without a support.
    pub lost: usize,
    /// Where the time went: the models' boxes and trees, finding what
    /// crowds, placing again, drawing the sets made again (ms).
    pub prepare_ms: f64,
    pub crowding_ms: f64,
    pub settle_ms: f64,
    pub draw_ms: f64,
    /// Summed over the sets made again (CPU ms): building their fields,
    /// placing, bracing again.
    pub field_ms: f64,
    pub place_ms: f64,
    pub brace_ms: f64,
    /// The engine's own timings of the sets made again, summed (ms).
    pub timings: Vec<(String, f64)>,
}

impl SupportOutcome {
    /// Every set's mesh in one, `None` when nothing was placed: for a caller
    /// that keeps the supports as a single object (the CLI).
    pub fn merged_mesh(&self) -> Option<IndexedMesh> {
        let meshes: Vec<&IndexedMesh> = self.sets.iter().filter_map(|s| s.mesh.as_ref()).collect();
        if meshes.is_empty() {
            return None;
        }
        let mut vertices = Vec::new();
        let mut faces = Vec::new();
        for mesh in &meshes {
            let offset = vertices.len() as u32;
            vertices.extend_from_slice(mesh.vertices());
            faces.extend(mesh.faces().iter().map(|f| {
                IndexedTriangle::from_raw_indices(f.vertices.map(|v| u32::from(v) + offset))
            }));
        }
        Some(IndexedMesh::new(meshes[0].meta().clone(), vertices, faces))
    }
}

/// Whether a run takes the mesh of a leaf as a model: it is not supports,
/// made here or imported, and not empty.
fn is_model_mesh(mesh: &IndexedMesh) -> bool {
    !is_any_support_mesh(mesh) && !mesh.faces().is_empty()
}

/// One model per mesh leaf, baked to world space; support meshes are left
/// out.
pub fn scene_models(scene: &Scene) -> Result<Vec<ModelInput>, SceneError> {
    Ok(scene_model_leaves(scene, None)?
        .into_iter()
        .map(|(_, model)| model)
        .collect())
}

/// [`scene_models`] with the leaf of each, only the leaves `only` names
/// when given.
pub fn scene_model_leaves(
    scene: &Scene,
    only: Option<&[NodeId]>,
) -> Result<Vec<(NodeId, ModelInput)>, SceneError> {
    let mut models = Vec::new();
    scene.for_each_expanded_leaf(CsgPolicy::Refuse, |id, world, mesh| {
        if !is_model_mesh(mesh) || only.is_some_and(|only| !only.contains(&id)) {
            return Ok::<(), SceneError>(());
        }
        let name = format!("node-{}", id.get());
        // The leaf's own mesh, shared with every copy standing the same way
        // (#561); a mesh met only through a reference is baked.
        let shared = scene
            .leaf_mesh_arc(id)
            .filter(|arc| std::ptr::eq(arc.as_ref(), mesh))
            .and_then(|arc| model_from_scene_mesh(name.clone(), arc, world));
        let model = match shared {
            Some(model) => model,
            None => model_from_world_mesh(name, &bake_mesh_to_world(mesh, world)?),
        };
        models.push((id, model));
        Ok(())
    })?;
    Ok(models)
}

/// A model geometry kept for every copy of a mesh that stands the same way
/// (#561), by the mesh and the linear part it is drawn with.
struct SharedGeometry {
    mesh: std::sync::Weak<IndexedMesh>,
    linear: [[i64; 3]; 3],
    geometry: std::sync::Weak<BufferGeometry>,
}

/// The geometries copies share, while one of them holds each.
static SHARED_GEOMETRIES: std::sync::Mutex<Vec<SharedGeometry>> = std::sync::Mutex::new(Vec::new());

/// How finely two copies' linear parts must agree to share a geometry: a
/// billionth, far under any rounding a turn leaves.
const LINEAR_QUANTUM: f64 = 1e9;

/// The model of a scene mesh standing where `world` puts it, its geometry
/// shared with every copy of `mesh` that differs from it only by a move and
/// a turn about Z (#561): the geometry is the mesh under the rest of the
/// transform, and the turn and the move are the model's transform, as the
/// pipeline places a model. `None` for a transform that flattens the mesh.
pub fn model_from_scene_mesh(
    id: String,
    mesh: &Arc<IndexedMesh>,
    world: &sc_mesh_core::transform::Transform3D,
) -> Option<ModelInput> {
    use sc_mesh_core::transform::Transform3D;
    let (linear, translation) = match world {
        Transform3D::Identity => (
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            [0.0; 3],
        ),
        Transform3D::Affine(a) => {
            if !a.is_invertible() {
                return None;
            }
            (*a.linear(), *a.translation())
        }
    };
    // The turn about Z: where the mesh's X axis points in the plane, or its
    // Y axis a quarter turn back when X stands upright.
    let turn = if linear[0][0].hypot(linear[1][0]) > 1e-9 {
        linear[1][0].atan2(linear[0][0])
    } else {
        linear[1][1].atan2(linear[0][1]) - std::f64::consts::FRAC_PI_2
    };
    let (sin, cos) = turn.sin_cos();
    // What is left once the turn is taken out: Rz(-turn) · linear.
    let mut rest = [[0.0f64; 3]; 3];
    for c in 0..3 {
        rest[0][c] = cos * linear[0][c] + sin * linear[1][c];
        rest[1][c] = -sin * linear[0][c] + cos * linear[1][c];
        rest[2][c] = linear[2][c];
    }
    let key = rest.map(|row| row.map(|v| (v * LINEAR_QUANTUM).round() as i64));
    let geometry = {
        let mut shared = SHARED_GEOMETRIES.lock().ok()?;
        shared.retain(|s| s.mesh.strong_count() > 0 && s.geometry.strong_count() > 0);
        let found = shared.iter().find_map(|s| {
            let same = s.linear == key && s.mesh.upgrade().is_some_and(|m| Arc::ptr_eq(&m, mesh));
            same.then(|| s.geometry.upgrade()).flatten()
        });
        match found {
            Some(geometry) => geometry,
            None => {
                let geometry = Arc::new(geometry_under(mesh, &rest));
                shared.push(SharedGeometry {
                    mesh: Arc::downgrade(mesh),
                    linear: key,
                    geometry: Arc::downgrade(&geometry),
                });
                geometry
            }
        }
    };
    let c = bread_support_pipeline::bounding_box_center(&geometry);
    let position = Vec3::new(
        cos * c.x - sin * c.y + translation[0],
        sin * c.x + cos * c.y + translation[1],
        c.z + translation[2],
    );
    Some(ModelInput {
        id,
        geometry,
        transform: ModelTransform {
            position,
            rotation: Vec3::new(0.0, 0.0, turn),
            scale: Vec3::new(1.0, 1.0, 1.0),
        },
        visible: true,
    })
}

/// `mesh` under the linear part `linear` (row-major), as a model geometry:
/// a mirroring part turns the faces' winding, as baking does.
fn geometry_under(mesh: &IndexedMesh, linear: &[[f64; 3]; 3]) -> BufferGeometry {
    let position: Vec<f32> = mesh
        .vertices()
        .iter()
        .flat_map(|v| {
            let [x, y, z] = v.as_array().map(f64::from);
            linear.map(|row| (row[0] * x + row[1] * y + row[2] * z) as f32)
        })
        .collect();
    let det = linear[0][0] * (linear[1][1] * linear[2][2] - linear[1][2] * linear[2][1])
        - linear[0][1] * (linear[1][0] * linear[2][2] - linear[1][2] * linear[2][0])
        + linear[0][2] * (linear[1][0] * linear[2][1] - linear[1][1] * linear[2][0]);
    let index: Vec<u32> = mesh
        .faces()
        .iter()
        .flat_map(|f| {
            let [a, b, c] = f.vertices.map(u32::from);
            if det < 0.0 { [a, c, b] } else { [a, b, c] }
        })
        .collect();
    BufferGeometry {
        position: Some(position),
        index: Some(index),
        ..Default::default()
    }
}

/// Where the leaf `leaf` stands among the models of `scene`, in the order
/// [`scene_models`] lists them: the index a session made on the scene knows
/// it by. `None` when it is not a model, or stands in the scene more than
/// once.
pub fn model_index(scene: &Scene, leaf: NodeId) -> Option<usize> {
    let mut count = 0;
    let mut found = Vec::new();
    scene
        .for_each_expanded_leaf(CsgPolicy::Refuse, |id, _, mesh| {
            if is_model_mesh(mesh) {
                if id == leaf {
                    found.push(count);
                }
                count += 1;
            }
            Ok::<(), SceneError>(())
        })
        .ok()?;
    match found[..] {
        [index] => Some(index),
        _ => None,
    }
}

/// A world-space mesh as a model: the pipeline re-centres a model on its
/// bounding box and then applies its transform, so the transform here only
/// moves it back.
pub fn model_from_world_mesh(id: String, mesh: &IndexedMesh) -> ModelInput {
    let position: Vec<f32> = mesh.vertices().iter().flat_map(|v| *v.as_array()).collect();
    let index: Vec<u32> = mesh
        .faces()
        .iter()
        .flat_map(|f| f.vertices.map(u32::from))
        .collect();
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for v in position.as_chunks::<3>().0 {
        for k in 0..3 {
            min[k] = min[k].min(v[k]);
            max[k] = max[k].max(v[k]);
        }
    }
    let center = Vec3::new(
        (min[0] as f64 + max[0] as f64) * 0.5,
        (min[1] as f64 + max[1] as f64) * 0.5,
        (min[2] as f64 + max[2] as f64) * 0.5,
    );
    ModelInput {
        id,
        geometry: Arc::new(BufferGeometry {
            position: Some(position),
            index: Some(index),
            ..Default::default()
        }),
        transform: ModelTransform {
            position: center,
            rotation: Vec3::ZERO,
            scale: Vec3::new(1.0, 1.0, 1.0),
        },
        visible: true,
    }
}

/// How far below the plate a vertex may round and still be put on it.
///
/// The tessellation rotates each frustum into place, and a base that should
/// sit at `Z = 0` comes out a few 1e-16 mm below it; SoulCrafted's viewport
/// (and the build-volume check) reads any vertex under `Z = 0` as the object
/// breaching the plate. The engine's output stays exact; only this scene
/// mesh is snapped.
pub const PLATE_SNAP_MM: f32 = 1e-4;

/// Vertices of one piece closer than this are the same vertex. The
/// tessellation interpolates some corners (the crenelated wall lerps along
/// each edge), and `t = 1` does not always land on the next
/// corner to the last bit: a 1e-15 mm crack the rasteriser never saw, but an
/// open edge to the slicer's manifold check. Far below any print resolution.
pub const WELD_TOLERANCE_MM: f32 = 1e-5;

/// Welds positions within [`WELD_TOLERANCE_MM`] on a grid of that cell
/// size, looking in the neighbouring cells too so two points either side of
/// a cell boundary still meet.
#[derive(Default)]
struct Welder {
    cells: HashMap<[i64; 3], Vec<u32>, ahash::RandomState>,
}

impl Welder {
    fn index_of(&mut self, p: [f32; 3], vertices: &mut Vec<Vertex>) -> u32 {
        let cell = p.map(|v| (v / WELD_TOLERANCE_MM).floor() as i64);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let key = [cell[0] + dx, cell[1] + dy, cell[2] + dz];
                    if let Some(ids) = self.cells.get(&key) {
                        for &id in ids {
                            let q = vertices[id as usize].as_array();
                            let d2 = (0..3).map(|k| (q[k] - p[k]).powi(2)).sum::<f32>();
                            if d2 <= WELD_TOLERANCE_MM * WELD_TOLERANCE_MM {
                                return id;
                            }
                        }
                    }
                }
            }
        }
        vertices.push(Vertex::new(p));
        let id = (vertices.len() - 1) as u32;
        self.cells.entry(cell).or_default().push(id);
        id
    }
}

/// One piece of a soup welded on its own: its vertices and its triangles,
/// numbered from 0.
fn weld_piece(piece: &[f32]) -> (Vec<Vertex>, Vec<[u32; 3]>) {
    let mut vertices = Vec::new();
    let mut faces = Vec::with_capacity(piece.len() / 9);
    let mut welder = Welder::default();
    for tri in piece.as_chunks::<9>().0 {
        let mut ids = [0u32; 3];
        for (k, p) in tri.as_chunks::<3>().0.iter().enumerate() {
            let z = if p[2] <= 0.0 && p[2] > -PLATE_SNAP_MM {
                0.0
            } else {
                p[2]
            };
            ids[k] = welder.index_of([p[0], p[1], z], &mut vertices);
        }
        if ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2] {
            faces.push(ids);
        }
    }
    (vertices, faces)
}

/// A triangle soup welded into one mesh **piece by piece**: each closed piece
/// of `parts` (`soup.len()` at each piece's end) gets its own vertices, welded
/// within [`WELD_TOLERANCE_MM`] inside it, so pieces that touch or overlap never share
/// an edge and the mesh stays edge-manifold (the slicer's precondition). A
/// piece identical to an earlier one is dropped. Vertices a rounding error
/// below the plate are put on it ([`PLATE_SNAP_MM`]); triangles the weld
/// collapses are dropped.
///
/// The pieces being apart, they are welded in parallel and joined in their
/// order (#3): the mesh is the one welding them in turn gives, several times
/// sooner (a set of 600k triangles took ~0.6 s, the most of a hand click).
pub fn weld_parts(soup: &[f32], parts: &[usize], name: &str) -> Option<IndexedMesh> {
    use std::hash::{BuildHasher, Hash, Hasher};

    // The pieces in order, each exact repeat of an earlier one left out:
    // pieces are told apart by their bits, through a hash of them.
    let same_bits = |a: &[f32], b: &[f32]| {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    };
    let hasher = ahash::RandomState::with_seeds(1, 2, 3, 4);
    let mut kept: Vec<&[f32]> = Vec::new();
    let mut seen: HashMap<u64, Vec<usize>, ahash::RandomState> = HashMap::default();
    let mut start = 0;
    for &end in parts.iter().chain(std::iter::once(&soup.len())) {
        let piece = &soup[start..end.max(start)];
        start = end.max(start);
        if piece.is_empty() {
            continue;
        }
        let mut h = hasher.build_hasher();
        for v in piece {
            v.to_bits().hash(&mut h);
        }
        let same = seen.entry(h.finish()).or_default();
        if same.iter().any(|&k| same_bits(kept[k], piece)) {
            continue;
        }
        same.push(kept.len());
        kept.push(piece);
    }
    let welded: Vec<(Vec<Vertex>, Vec<[u32; 3]>)> =
        kept.par_iter().map(|piece| weld_piece(piece)).collect();
    let (vertex_count, face_count) = welded
        .iter()
        .fold((0, 0), |(v, f), (vs, fs)| (v + vs.len(), f + fs.len()));
    if face_count == 0 {
        return None;
    }
    let mut vertices: Vec<Vertex> = Vec::with_capacity(vertex_count);
    let mut faces: Vec<IndexedTriangle> = Vec::with_capacity(face_count);
    for (piece_vertices, piece_faces) in welded {
        let offset = vertices.len() as u32;
        vertices.extend(piece_vertices);
        faces.extend(
            piece_faces
                .into_iter()
                .map(|f| IndexedTriangle::from_raw_indices(f.map(|i| i + offset))),
        );
    }
    Some(IndexedMesh::new(
        Some(MeshMetadata {
            name: Some(name.to_owned()),
            // The mesh is what its maker named it: supports or a raft (#228).
            role: MeshRole::from_legacy_name(name),
            ..Default::default()
        }),
        vertices,
        faces,
    ))
}

fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::WorldGeometry => "Preparing models",
        Stage::ScanIslands => "Scanning islands",
        Stage::DeriveIslands => "Deriving islands",
        Stage::PlanSupports => "Placing supports",
        Stage::Tessellate => "Tessellating supports",
    }
}

static RUN: AtomicU64 = AtomicU64::new(0);

/// Starts the run on its own thread. Cancelling the handle stops it at the
/// next stage boundary.
pub fn start_supports(
    scene: &Scene,
    request: SupportRequest,
) -> Result<JobHandle<SupportOutcome>, SceneError> {
    // Baking a dense model takes a while: done on the worker, so the caller
    // (the UI thread) only clones the graph, whose meshes are shared.
    let scene = scene.clone();
    let mut request = request;
    if request.detail.is_empty() {
        request.detail = painted_detail(&scene);
    }
    let run = RUN.fetch_add(1, Ordering::Relaxed) + 1;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    Ok(JobHandle::spawn(
        move |worker: &JobWorker<SupportOutcome>| {
            let models = scene_model_leaves(&scene, request.models.as_deref())
                .map_err(|e| JobError::Failed(e.to_string()))?;
            run_with_copies(
                &scene,
                &models,
                &request,
                worker,
                format!("df{stamp}-{run}"),
            )
        },
    ))
}

/// The faces painted as detail (#186) of every leaf that has any, in the
/// order of its mesh's faces.
pub fn painted_detail(scene: &Scene) -> Vec<(NodeId, Arc<[bool]>)> {
    scene
        .surface_tags_iter()
        .filter(|(_, kind, _)| *kind == sc_scene::PaintKind::Detail)
        .filter_map(|(leaf, _, tags)| {
            let painted: Arc<[bool]> = tags
                .values()
                .iter()
                .map(|&v| v != sc_scene::UNPAINTED)
                .collect();
            painted.contains(&true).then_some((leaf, painted))
        })
        .collect()
}

/// For each model, the earlier model of `models` it is a copy of standing
/// the same way (#561): the same mesh at the same height, tilted and scaled
/// alike, only moved in X/Y and turned about Z. Such a copy's supports are
/// that model's, turned and moved with it. A model whose hand edits are to
/// be kept is no one's copy, and has none.
fn copies_of(models: &[(NodeId, ModelInput)], request: &SupportRequest) -> Vec<Option<usize>> {
    // A model of a group (#475) is made with its group, as it stands; one
    // with painted detail (#186), with its own paint.
    let keeps = |leaf: &NodeId| {
        request.keep_edits.iter().any(|(m, _)| m == leaf)
            || request.together.iter().any(|g| g.contains(leaf))
            || request.detail.iter().any(|(m, _)| m == leaf)
    };
    let mut of = vec![None; models.len()];
    for i in 0..models.len() {
        let (leaf, model) = &models[i];
        if keeps(leaf) {
            continue;
        }
        // Copies are made with the same options (#723).
        let options_of = |leaf: &NodeId| {
            request
                .model_options
                .iter()
                .find(|(m, _)| m == leaf)
                .map(|(_, o)| o)
        };
        of[i] = (0..i).find(|&k| {
            let (other_leaf, other) = &models[k];
            of[k].is_none()
                && !keeps(other_leaf)
                && Arc::ptr_eq(&model.geometry, &other.geometry)
                && (model.transform.position.z - other.transform.position.z).abs() < 1e-6
                && options_of(leaf) == options_of(other_leaf)
        });
    }
    of
}

/// Where a model is made its supports standing alone (mm): near the
/// plate's middle, off its very origin, where a lone tip right above it
/// found no way down (a 1 mm cube got no support); in eighths of a
/// millimetre, so moving a model there and back adds no rounding.
const STANDING_ALONE_AT: [f64; 2] = [0.375, 0.625];

/// `model` as it stands, but at [`STANDING_ALONE_AT`] and not turned about
/// Z (#556): its supports made there are the same wherever it is moved in
/// X/Y and however it is turned about Z, so the room Fill bed and Arrange
/// keep for them, worked out before, is the room they take.
fn standing_alone(model: &ModelInput) -> ModelInput {
    let mut model = model.clone();
    model.transform.position.x = STANDING_ALONE_AT[0];
    model.transform.position.y = STANDING_ALONE_AT[1];
    model.transform.rotation.z = 0.0;
    model
}

/// What the Supports tab shows of runs made side by side (#232): the
/// reports of all of them, counted together, out of `total`.
struct RunProgress {
    done: AtomicU32,
    total: u32,
    models: usize,
}

/// Runs over models one by one, as one: their sets in order, their counts
/// summed.
fn merged(runs: Vec<SupportOutcome>) -> SupportOutcome {
    let mut runs = runs.into_iter();
    let Some(mut out) = runs.next() else {
        return SupportOutcome {
            sets: Vec::new(),
            support: SupportState::default(),
            models: 0,
            islands: 0,
            placed: Vec::new(),
            triangles: 0,
            crowded: Vec::new(),
            rafts_uncleared: Vec::new(),
            unplaced: 0,
            plate: PlateReport::default(),
            timings: PerfFrame::default(),
        };
    };
    for run in runs {
        out.unplaced += run.unplaced;
        out.sets.extend(run.sets);
        out.rafts_uncleared.extend(run.rafts_uncleared);
        out.models += run.models;
        out.islands += run.islands;
        out.triangles += run.triangles;
        for (name, count) in run.placed {
            match out.placed.iter_mut().find(|(k, _)| *k == name) {
                Some(entry) => entry.1 += count,
                None => out.placed.push((name, count)),
            }
        }
        let (to, from) = (&mut out.support.collections, run.support.collections);
        to.roots.extend(from.roots);
        to.trunks.extend(from.trunks);
        to.branches.extend(from.branches);
        to.leaves.extend(from.leaves);
        to.twigs.extend(from.twigs);
        to.sticks.extend(from.sticks);
        to.braces.extend(from.braces);
        to.stumps.extend(from.stumps);
        to.kickstands.extend(from.kickstands);
        to.knots.extend(from.knots);
        out.timings.total += run.timings.total;
        for entry in run.timings.entries {
            match out
                .timings
                .entries
                .iter_mut()
                .find(|e| e.label == entry.label)
            {
                Some(e) => {
                    e.total += entry.total;
                    e.count += entry.count;
                }
                None => out.timings.entries.push(entry),
            }
        }
    }
    out
}

/// The run of `request` over `models`, made once for each group of copies
/// standing alike ([`copies_of`]) and handed to the rest of the group: the
/// supports made for the model [`standing_alone`] turned and moved onto
/// each, drawn as its mesh. A model whose hand edits are kept is run alone
/// too, and its edits go back on where it stands, so Recalculate gives
/// what Generate gives with them (#408). The supports of a copy are not placed knowing its neighbours:
/// the sets that run into another model are named in
/// [`SupportOutcome::crowded`].
fn run_with_copies(
    scene: &Scene,
    models: &[(NodeId, ModelInput)],
    request: &SupportRequest,
    worker: &JobWorker<SupportOutcome>,
    id_prefix: String,
) -> Result<SupportOutcome, JobError> {
    let of = copies_of(models, request);
    // The groups of two or more models of the run (#475), as model indices.
    let groups: Vec<Vec<usize>> = request
        .together
        .iter()
        .map(|g| {
            (0..models.len())
                .filter(|&i| g.contains(&models[i].0))
                .collect::<Vec<_>>()
        })
        .filter(|g| g.len() >= 2)
        .collect();
    let grouped = |i: usize| groups.iter().any(|g| g.contains(&i));
    let firsts: Vec<usize> = (0..models.len()).filter(|&i| of[i].is_none()).collect();
    // What is run: each first one not in a group by itself, each group as
    // one run (#475).
    struct Unit {
        members: Vec<usize>,
        copies: Vec<u64>,
        /// What a single first one is run as: alone. A group runs as it
        /// stands.
        alone: Option<ModelInput>,
    }
    let mut units: Vec<Unit> = firsts
        .iter()
        .filter(|&&f| !grouped(f))
        .map(|&f| Unit {
            members: vec![f],
            copies: vec![1 + of.iter().filter(|o| **o == Some(f)).count() as u64],
            alone: Some(standing_alone(&models[f].1)),
        })
        .collect();
    for g in &groups {
        units.push(Unit {
            members: g.clone(),
            copies: vec![1; g.len()],
            alone: None,
        });
    }
    // Each unit in a run of its own: standing alone in the middle of the
    // plate, models would stand in each other. The runs share nothing, so
    // they run side by side (#232), each on its share of the cores.
    let progress = RunProgress {
        done: AtomicU32::new(0),
        total: (5 * units.len()) as u32,
        models: units.len(),
    };
    // A model run alone gets its hand edits back once carried to where it
    // stands, not where it was run.
    let alone_request = SupportRequest {
        keep_edits: Vec::new(),
        ..request.clone()
    };
    let runs = units
        .par_iter()
        .enumerate()
        .map(|(k, unit)| {
            let prefix = if k == 0 {
                id_prefix.clone()
            } else {
                format!("{id_prefix}m{k}")
            };
            let leaves: Vec<(NodeId, ModelInput)> = match &unit.alone {
                Some(input) => vec![(models[unit.members[0]].0, input.clone())],
                None => unit.members.iter().map(|&i| models[i].clone()).collect(),
            };
            let together = (unit.members.len() > 1)
                .then(|| leaves.iter().map(|(_, m)| m.id.clone()).collect::<Vec<_>>());
            let base = if unit.alone.is_some() {
                &alone_request
            } else {
                request
            };
            // A model with options of its own is made with them (#723).
            let own = request
                .model_options
                .iter()
                .find(|(leaf, _)| *leaf == models[unit.members[0]].0)
                .map(|(_, options)| SupportRequest {
                    options: options.clone(),
                    ..base.clone()
                });
            run_supports(
                &leaves,
                own.as_ref().unwrap_or(base),
                worker,
                prefix,
                &unit.copies,
                together,
                (&progress, k),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut outcome = merged(runs);
    let mut made: Vec<Option<ModelSupportSet>> = outcome.sets.drain(..).map(Some).collect();
    // Where each model's set lies in `made`, and what its unit ran it as.
    let mut made_at: Vec<Option<(usize, Option<&ModelInput>)>> = vec![None; models.len()];
    let mut next = 0;
    for unit in &units {
        for &i in &unit.members {
            made_at[i] = Some((next, unit.alone.as_ref()));
            next += 1;
        }
    }
    // The sets in model order: each first one's, then each copy's from it.
    let mut sets: Vec<ModelSupportSet> = Vec::with_capacity(models.len());
    let mut at: Vec<usize> = vec![usize::MAX; models.len()];
    for i in 0..models.len() {
        if worker.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        let set = match of[i] {
            None => {
                let (k, alone) = made_at[i].expect("a first");
                // Made standing alone: turned and moved to where it stands,
                // its own drawing.
                match (alone, made.get_mut(k).and_then(Option::take)) {
                    (Some(input), Some(set)) => {
                        let mut carried = carried_set(&set, 0, input, &models[i]);
                        carried.same_as = None;
                        carried.kept = set.kept;
                        if let Some((_, old)) =
                            request.keep_edits.iter().find(|(m, _)| *m == models[i].0)
                        {
                            put_back_hand_edits(&mut carried, old, request, worker, &mut outcome)?;
                        }
                        Some(carried)
                    }
                    (_, set) => set,
                }
            }
            Some(first) if at[first] != usize::MAX => {
                let source = &sets[at[first]];
                Some(carried_set(source, at[first], &models[first].1, &models[i]))
            }
            Some(_) => None,
        };
        if let Some(set) = set {
            at[i] = sets.len();
            sets.push(set);
        }
    }
    let everyone = scene_model_leaves(scene, None).unwrap_or_default();
    // The members of a group stand side by side on purpose: crowding one
    // another is no news (#475).
    let together = |a: NodeId, b: NodeId| {
        request
            .together
            .iter()
            .any(|g| g.contains(&a) && g.contains(&b))
    };
    // Each set clear of the models standing near it (#725).
    if request.clear_of_neighbours && everyone.len() > 1 {
        let started = Instant::now();
        outcome.plate = settle_plate(&mut sets, &everyone, request, &together, worker)?;
        outcome.unplaced += outcome.plate.lost;
        let took = started.elapsed();
        outcome.timings.total += took;
        outcome.timings.entries.push(PerfEntry {
            label: "stage:plate".to_owned(),
            total: took,
            count: 1,
        });
    }
    outcome.models = models.len();
    outcome.triangles = sets
        .iter()
        .filter_map(|s| s.mesh.as_ref())
        .map(|m| m.faces().len())
        .sum();
    outcome.crowded = crowded_sets(&sets, &everyone, &together);
    outcome.sets = sets;
    Ok(outcome)
}

/// Keeps every set of `sets` clear of the models of `everyone` standing
/// near its own (#725), its group's aside: the supports that come within
/// their radius and [`NEIGHBOUR_CLEARANCE_MM`] of one are taken off, with
/// what hangs from them, and their contacts placed again routed round the
/// neighbours, hanging from the neighbours' trunks too when the request
/// shares them. A set made again is drawn again, and a copy that showed its
/// drawing shows its own. Sets with nothing too near are left as they are.
fn settle_plate(
    sets: &mut [ModelSupportSet],
    everyone: &[(NodeId, ModelInput)],
    request: &SupportRequest,
    together: &(dyn Fn(NodeId, NodeId) -> bool + Sync),
    worker: &JobWorker<SupportOutcome>,
) -> Result<PlateReport, JobError> {
    let prepared = Instant::now();
    // Every model's box on the plate, from its geometry's box (one pass per
    // geometry, copies share it) placed where it stands.
    let mut local: HashMap<*const BufferGeometry, bread_support_geom::geom::Box3> = HashMap::new();
    let boxes: Vec<bread_support_geom::geom::Box3> = everyone
        .iter()
        .map(|(_, m)| {
            let b = *local.entry(Arc::as_ptr(&m.geometry)).or_insert_with(|| {
                let mut b = bread_support_geom::geom::Box3::EMPTY;
                for p in m
                    .geometry
                    .position
                    .as_deref()
                    .unwrap_or(&[])
                    .as_chunks::<3>()
                    .0
                {
                    b.expand_by_point(Vec3::new(f64::from(p[0]), f64::from(p[1]), f64::from(p[2])));
                }
                // As the pipeline re-centres it.
                let c = b.min.add(b.max).multiply_scalar(0.5);
                bread_support_geom::geom::Box3 {
                    min: b.min.sub(c),
                    max: b.max.sub(c),
                }
            });
            b.apply_matrix4(&bread_support_pipeline::model_matrix(&m.transform))
        })
        .collect();
    let close = |a: &bread_support_geom::geom::Box3, b: &bread_support_geom::geom::Box3| {
        !(a.max.x + NEIGHBOUR_REACH_MM < b.min.x
            || b.max.x + NEIGHBOUR_REACH_MM < a.min.x
            || a.max.y + NEIGHBOUR_REACH_MM < b.min.y
            || b.max.y + NEIGHBOUR_REACH_MM < a.min.y)
    };
    let at: Vec<Option<usize>> = sets
        .iter()
        .map(|set| everyone.iter().position(|(leaf, _)| *leaf == set.model))
        .collect();
    // Each set's neighbours on the plate, by index into `everyone`.
    let near: Vec<Vec<usize>> = sets
        .iter()
        .zip(&at)
        .map(|(set, at)| match at {
            Some(k) => (0..everyone.len())
                .filter(|&j| {
                    j != *k && !together(everyone[j].0, set.model) && close(&boxes[j], &boxes[*k])
                })
                .collect(),
            None => Vec::new(),
        })
        .collect();
    // The models some set stands near, and those sets' own: their BVHs,
    // shared by copies.
    let mut needed = vec![false; everyone.len()];
    for (near, at) in near.iter().zip(&at) {
        if let (Some(k), false) = (at, near.is_empty()) {
            needed[*k] = true;
            for &j in near {
                needed[j] = true;
            }
        }
    }
    let plate: Vec<Option<PlateModel>> = everyone
        .par_iter()
        .zip(&needed)
        .map(|((leaf, m), needed)| {
            needed.then(|| {
                PlateModel::new(
                    format!("node-{}", leaf.get()),
                    session::shared_bvh(m),
                    bread_support_pipeline::model_matrix(&m.transform),
                )
            })
        })
        .collect();
    let plate_of = |j: usize| plate[j].as_ref().expect("a neighbour's model");
    let model_id = |set: &ModelSupportSet| set.session.first_model().map(|m| m.id.clone());
    // What of each set comes too near a neighbour.
    let started = Instant::now();
    let found: Vec<Vec<bread_support_pipeline::plate::Crowded>> = sets
        .par_iter()
        .zip(&near)
        .map(|(set, near)| {
            let Some(id) = model_id(set) else {
                return Vec::new();
            };
            let others: Vec<&PlateModel> = near.iter().map(|&j| plate_of(j)).collect();
            crowding(
                &set.session.state().collections,
                &|_, model| model == id,
                &others,
                NEIGHBOUR_CLEARANCE_MM,
            )
        })
        .collect();
    let crowded: Vec<HashSet<String>> = found
        .iter()
        .map(|f| f.iter().map(|c| c.id.clone()).collect())
        .collect();
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for c in found.iter().flatten() {
        let name = get_support_type_descriptor(c.kind).singular.to_owned();
        match kinds.iter_mut().find(|(k, _)| *k == name) {
            Some(entry) => entry.1 += 1,
            None => kinds.push((name, 1)),
        }
    }
    kinds.sort();
    let mut report = PlateReport {
        sets: crowded.iter().filter(|c| !c.is_empty()).count(),
        crowded: crowded.iter().map(HashSet::len).sum(),
        crowded_kinds: kinds,
        crowding_ms: started.elapsed().as_secs_f64() * 1000.0,
        prepare_ms: (started - prepared).as_secs_f64() * 1000.0,
        ..PlateReport::default()
    };
    if report.sets == 0 {
        return Ok(report);
    }
    if worker.is_cancelled() {
        return Err(JobError::Cancelled);
    }
    // What each set offers its neighbours to hang from: its supports but
    // the crowded ones, under ids of its own.
    let set_of: HashMap<usize, usize> = at
        .iter()
        .enumerate()
        .filter_map(|(s, at)| at.map(|k| (k, s)))
        .collect();
    let offered: Vec<Option<SupportCollections>> = if request.share_hosts {
        sets.par_iter()
            .zip(&crowded)
            .enumerate()
            .map(|(s, (set, crowded))| {
                let own = without(&set.session.state().collections, crowded);
                Some(as_hosts(&own, &format!("@{s}")))
            })
            .collect()
    } else {
        vec![None; sets.len()]
    };
    let started = Instant::now();
    let settled: Vec<Option<(SupportSession, bread_support_pipeline::plate::Settled)>> = sets
        .par_iter()
        .enumerate()
        .map(|(s, set)| {
            if crowded[s].is_empty() || worker.is_cancelled() {
                return None;
            }
            let others: Vec<&PlateModel> = near[s].iter().map(|&j| plate_of(j)).collect();
            let hosts = request.share_hosts.then(|| {
                let mut hosts = SupportCollections::default();
                for j in &near[s] {
                    if let Some(offer) = set_of.get(j).and_then(|&n| offered[n].as_ref()) {
                        hosts.roots.extend(offer.roots.clone());
                        hosts.trunks.extend(offer.trunks.clone());
                        hosts.branches.extend(offer.branches.clone());
                        hosts.leaves.extend(offer.leaves.clone());
                        hosts.knots.extend(offer.knots.clone());
                    }
                }
                hosts
            });
            Some(
                set.session
                    .settled_among(&others, hosts.as_ref(), &crowded[s]),
            )
        })
        .collect();
    if worker.is_cancelled() {
        return Err(JobError::Cancelled);
    }
    report.settle_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    // The sets made again, drawn side by side.
    let drawn: Vec<Option<Result<Option<IndexedMesh>, JobError>>> = settled
        .par_iter()
        .map(|done| {
            let (session, _) = done.as_ref()?;
            Some(if session.is_empty() {
                Ok(None)
            } else {
                session
                    .drawn()
                    .map(|(mesh, _)| mesh)
                    .map_err(|e| JobError::Failed(e.to_string()))
            })
        })
        .collect();
    let mut changed = vec![false; sets.len()];
    for (s, (done, mesh)) in settled.into_iter().zip(drawn).enumerate() {
        let (Some((session, settled)), Some(mesh)) = (done, mesh) else {
            continue;
        };
        report.taken += settled.taken;
        report.placed += settled.placed;
        report.on_neighbours += settled.on_neighbours;
        report.lost += settled.lost.len();
        report.field_ms += settled.field_ms;
        report.place_ms += settled.place_ms;
        report.brace_ms += settled.brace_ms;
        for (label, ms) in &settled.timings {
            match report.timings.iter_mut().find(|(l, _)| l == label) {
                Some(entry) => entry.1 += ms,
                None => report.timings.push((label.clone(), *ms)),
            }
        }
        let set = &mut sets[s];
        set.mesh = mesh?;
        set.session = session;
        set.same_as = None;
        changed[s] = true;
    }
    report.draw_ms = started.elapsed().as_secs_f64() * 1000.0;
    // A copy that showed a set made again shows its own drawing.
    for set in sets.iter_mut() {
        if set
            .same_as
            .is_some_and(|same| changed.get(same.set) == Some(&true))
        {
            set.same_as = None;
        }
    }
    Ok(report)
}

/// The hand edits of `old` put back on `set`, carried to where its model
/// stands (#408), and the set drawn again: its own raft too, as a run
/// draws one.
fn put_back_hand_edits(
    set: &mut ModelSupportSet,
    old: &SupportSession,
    request: &SupportRequest,
    worker: &JobWorker<SupportOutcome>,
    outcome: &mut SupportOutcome,
) -> Result<(), JobError> {
    let (session, kept) = set
        .session
        .with_hand_edits_of(old, &|| worker.is_cancelled())
        .ok_or(JobError::Cancelled)?;
    let session = match request.own_rafts.iter().find(|(m, _)| *m == set.model) {
        Some((_, own)) => session.with_raft_of(own).unwrap_or(session),
        None => session,
    };
    set.mesh = if session.is_empty() {
        None
    } else {
        let (mesh, uncleared) = session
            .drawn()
            .map_err(|e| JobError::Failed(e.to_string()))?;
        if uncleared && !outcome.rafts_uncleared.contains(&set.model) {
            outcome.rafts_uncleared.push(set.model);
        }
        mesh
    };
    set.session = session;
    set.kept = Some(kept);
    Ok(())
}

/// The set `source` (set `index` of the run, on `first`) turned and moved
/// onto `copy`, which stands as `first` does but for a move in X/Y and a
/// turn about Z (#561).
fn carried_set(
    source: &ModelSupportSet,
    index: usize,
    first: &ModelInput,
    (leaf, copy): &(NodeId, ModelInput),
) -> ModelSupportSet {
    let angle = copy.transform.rotation.z - first.transform.rotation.z;
    let (s, c) = angle.sin_cos();
    let from = first.transform.position;
    let delta = [
        copy.transform.position.x - (c * from.x - s * from.y),
        copy.transform.position.y - (s * from.x + c * from.y),
    ];
    let same = SameDrawing {
        set: index,
        angle,
        delta,
    };
    let motion = same.transform();
    let mesh = source.mesh.as_ref().map(|m| {
        let vertices = m
            .vertices()
            .iter()
            .map(|v| motion.apply_to_vertex(*v))
            .collect();
        IndexedMesh::new(m.meta().clone(), vertices, m.faces().to_vec())
    });
    ModelSupportSet {
        model: *leaf,
        mesh,
        session: source
            .session
            .turned_in_plane(0, copy.clone(), angle, delta),
        kept: None,
        same_as: Some(same),
    }
}

/// How far into another model a support may reach before it runs into it
/// (mm): the tips of a set sink into their own model, never another.
const CROWDED_DEPTH_MM: f64 = 0.05;

/// The models of `sets` whose supports run into a model of `everyone` other
/// than their own: some point of their mesh lies inside it, deeper than
/// [`CROWDED_DEPTH_MM`].
fn crowded_sets(
    sets: &[ModelSupportSet],
    everyone: &[(NodeId, ModelInput)],
    together: &dyn Fn(NodeId, NodeId) -> bool,
) -> Vec<NodeId> {
    let bounds: Vec<([f64; 3], [f64; 3])> = everyone
        .iter()
        .map(|(_, m)| {
            let (lo, hi) = document::model_world_bounds(m);
            (lo.map(f64::from), hi.map(f64::from))
        })
        .collect();
    let placed: Vec<OnceLock<session::PlacedBvh>> =
        everyone.iter().map(|_| OnceLock::new()).collect();
    sets.iter()
        .filter(|set| {
            let Some(mesh) = set.mesh.as_ref() else {
                return false;
            };
            let (lo, hi) = mesh_bounds(mesh);
            everyone.iter().enumerate().any(|(k, (leaf, model))| {
                let (mlo, mhi) = bounds[k];
                if *leaf == set.model
                    || together(*leaf, set.model)
                    || (0..3).any(|a| hi[a] < mlo[a] || lo[a] > mhi[a])
                {
                    return false;
                }
                let bvh = placed[k].get_or_init(|| session::PlacedBvh::of(model));
                mesh.vertices().iter().any(|v| {
                    let p = v.as_array().map(f64::from);
                    if (0..3).any(|a| p[a] < mlo[a] || p[a] > mhi[a]) {
                        return false;
                    }
                    let p = Vec3::new(p[0], p[1], p[2]);
                    let Some(hit) = bvh.closest_point_to_point(p, 0.0, f64::INFINITY) else {
                        return false;
                    };
                    let t = bvh.triangle(hit.face_index);
                    let n = Vec3::sub_vectors(t.b, t.a).cross(Vec3::sub_vectors(t.c, t.a));
                    hit.distance > CROWDED_DEPTH_MM && p.sub(hit.point).dot(n) < 0.0
                })
            })
        })
        .map(|set| set.model)
        .collect()
}

/// The box of `mesh`'s vertices.
fn mesh_bounds(mesh: &IndexedMesh) -> ([f64; 3], [f64; 3]) {
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for v in mesh.vertices() {
        for (a, x) in v.as_array().iter().enumerate() {
            lo[a] = lo[a].min(f64::from(*x));
            hi[a] = hi[a].max(f64::from(*x));
        }
    }
    (lo, hi)
}

/// Keeps the support sets `sets` (by the leaf of the model each stands
/// under) clear of the models of `scene` standing near them (#725), as a
/// run does once it has made them: for sets moved since (Arrange, Fill
/// bed) that now crowd a neighbour, without making them again. The outcome
/// holds only the sets it made again, drawn; its [`SupportOutcome::plate`]
/// says what it did and [`SupportOutcome::crowded`] which still run into a
/// model. `request` says whether supports may hang from a neighbour's
/// trunks ([`SupportRequest::share_hosts`]) and which models stand as a
/// group ([`SupportRequest::together`]).
pub fn start_settle(
    scene: &Scene,
    sets: Vec<(NodeId, SupportSession)>,
    request: SupportRequest,
) -> JobHandle<SupportOutcome> {
    let scene = scene.clone();
    JobHandle::spawn(move |worker: &JobWorker<SupportOutcome>| {
        let started = Instant::now();
        let everyone =
            scene_model_leaves(&scene, None).map_err(|e| JobError::Failed(e.to_string()))?;
        let mut made: Vec<ModelSupportSet> = sets
            .into_iter()
            .map(|(model, session)| ModelSupportSet {
                model,
                mesh: None,
                session,
                kept: None,
                same_as: None,
            })
            .collect();
        let before: Vec<SupportState> = made.iter().map(|s| s.session.state().clone()).collect();
        let together = |a: NodeId, b: NodeId| {
            request
                .together
                .iter()
                .any(|g| g.contains(&a) && g.contains(&b))
        };
        let plate = settle_plate(&mut made, &everyone, &request, &together, worker)?;
        let changed: Vec<ModelSupportSet> = made
            .into_iter()
            .zip(&before)
            .filter(|(set, before)| set.session.state() != *before)
            .map(|(set, _)| set)
            .collect();
        let crowded = crowded_sets(&changed, &everyone, &together);
        let took = started.elapsed();
        Ok(SupportOutcome {
            triangles: changed
                .iter()
                .filter_map(|s| s.mesh.as_ref())
                .map(|m| m.faces().len())
                .sum(),
            support: SupportState::default(),
            models: changed.len(),
            islands: 0,
            placed: Vec::new(),
            crowded,
            rafts_uncleared: Vec::new(),
            unplaced: plate.lost,
            plate,
            timings: PerfFrame {
                total: took,
                entries: vec![PerfEntry {
                    label: "stage:plate".to_owned(),
                    total: took,
                    count: 1,
                }],
            },
            sets: changed,
        })
    })
}

/// A session of `model` with no support on it yet, made as `request` says, for
/// a set born from its first tip (#444): nothing runs and nothing is scanned.
/// `None` when `model` is no model of `scene`.
pub fn empty_session(
    scene: &Scene,
    model: NodeId,
    request: &SupportRequest,
) -> Result<Option<SupportSession>, SceneError> {
    let leaves = scene_model_leaves(scene, Some(&[model]))?;
    let run = RUN.fetch_add(1, Ordering::Relaxed) + 1;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    Ok((!leaves.is_empty()).then(|| {
        SupportSession::new(
            leaves.into_iter().map(|(_, input)| input).collect(),
            settings_for(request),
            request
                .settings
                .is_none()
                .then(|| SettingsRecipe::of(request)),
            SupportState::default(),
            format!("df{stamp}-{run}"),
        )
    }))
}

/// The contact diameter of the tips a set made as `request` says places.
pub fn tip_diameter_for(request: &SupportRequest) -> f64 {
    session::tip_contact_diameter(&settings_for(request))
}

/// The pipeline settings a request runs with: its explicit `settings`, or
/// SoulCrafted's defaults with the person's `options` applied. Public for a
/// caller that runs the pipeline itself with the settings a run would use,
/// as the support scorecard does to read the plan's analytics (#234).
pub fn settings_for(request: &SupportRequest) -> PipelineSettings {
    let mut settings = match &request.settings {
        Some(settings) => settings.clone(),
        None => SettingsRecipe::of(request).settings(),
    };
    // No tip in a drain's channel (#465).
    settings.keep_out.extend(request.keep_out.iter().copied());
    settings
}

/// What a request's settings are made from when it gives none explicitly:
/// enough to make them again, so a saved session rebuilds with the settings
/// it ran with.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SettingsRecipe {
    pub(crate) layer_height_mm: f64,
    pub(crate) pixel_pitch_mm: Option<[f64; 2]>,
    pub(crate) options: SupportOptions,
}

impl SettingsRecipe {
    fn of(request: &SupportRequest) -> Self {
        SettingsRecipe {
            layer_height_mm: request.layer_height_mm,
            pixel_pitch_mm: request.pixel_pitch_mm,
            options: request.options.clone(),
        }
    }

    /// SoulCrafted's defaults with the options applied.
    pub(crate) fn settings(&self) -> PipelineSettings {
        let mut settings = PipelineSettings {
            // SoulCrafted draws smooth tubes with bicones by default.
            shaft_style: ShaftStyle::Smooth(SmoothShaftParams::default()),
            ..PipelineSettings::defaults(self.layer_height_mm)
        };
        self.options.apply(&mut settings);
        // No tip thinner than the printer's screen draws (#724).
        if let Some(pitch) = self.pixel_pitch_mm {
            pixels::widen_tips(&mut settings, narrowest_tip_mm(pitch));
        }
        settings
    }
}

/// What a prescan hands back.
#[derive(Debug, Clone)]
pub struct SupportPrescan {
    pub scans: Arc<ScanCache>,
    pub models: usize,
    pub elapsed: Duration,
}

/// The pool prescans run in: half the cores, so a scan running while the
/// user works leaves the rest to the viewport.
fn prescan_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores / 2).max(1))
            .thread_name(|i| format!("support-prescan-{i}"))
            .build()
            .expect("prescan thread pool")
    })
}

/// Starts the geometry-only part of a run (the island and overhang scans) on
/// a worker, in a pool of half the cores, for a later [`start_supports`]
/// to reuse through [`SupportRequest::prescanned`]. `request` must carry
/// the settings that run will use, or the scans will not match; its own
/// `prescanned`, when set, is an earlier prescan whose models are reused
/// where they still match. Cancelling stops it between models.
pub fn start_prescan(scene: &Scene, request: SupportRequest) -> JobHandle<SupportPrescan> {
    let scene = scene.clone();
    JobHandle::spawn(move |worker: &JobWorker<SupportPrescan>| {
        let started = Instant::now();
        let settings = settings_for(&request);
        prescan_pool().install(|| {
            let leaves =
                scene_model_leaves(&scene, None).map_err(|e| JobError::Failed(e.to_string()))?;
            // A copy standing as an earlier model does takes that one's
            // supports (#561): only the first of each is scanned, as the run
            // makes its supports, standing alone (#556).
            let of = copies_of(&leaves, &request);
            let keeps = |leaf: &NodeId| request.keep_edits.iter().any(|(m, _)| m == leaf);
            let models: Vec<ModelInput> = leaves
                .iter()
                .zip(&of)
                .filter(|(_, of)| of.is_none())
                .map(|((leaf, model), _)| {
                    if keeps(leaf) {
                        model.clone()
                    } else {
                        standing_alone(model)
                    }
                })
                .collect();
            let mut scans = ScanCache::default();
            for model in &models {
                if worker.is_cancelled() {
                    return Err(JobError::Cancelled);
                }
                let previous = request.prescanned.as_deref();
                match prescan_models(
                    std::slice::from_ref(model),
                    &settings,
                    previous,
                    worker.cancel_token(),
                ) {
                    Ok(one) => scans.extend(one),
                    Err(PipelineError::Cancelled) => return Err(JobError::Cancelled),
                    Err(e) => return Err(JobError::Failed(e.to_string())),
                }
            }
            Ok(SupportPrescan {
                scans: Arc::new(scans),
                models: leaves.len(),
                elapsed: started.elapsed(),
            })
        })
    })
}

fn run_supports(
    leaves: &[(NodeId, ModelInput)],
    request: &SupportRequest,
    worker: &JobWorker<SupportOutcome>,
    id_prefix: String,
    copies: &[u64],
    together: Option<Vec<String>>,
    (progress, at): (&RunProgress, usize),
) -> Result<SupportOutcome, JobError> {
    let mut settings = settings_for(request);
    // Tips keep off painted detail where they can (#186).
    settings.detail_faces = leaves
        .iter()
        .filter_map(|(leaf, model)| {
            let (_, painted) = request.detail.iter().find(|(m, _)| m == leaf)?;
            Some((model.id.clone(), painted.clone()))
        })
        .collect();
    // A group's supports are braced to each other's (#475).
    if let Some(group) = together {
        settings.supports.auto_bracing.brace_together = vec![group];
        // And hang from each other's trunks, when asked (#725).
        settings.supports.auto_support.share_hosts = request.share_hosts;
    }
    let models: Vec<ModelInput> = leaves.iter().map(|(_, m)| m.clone()).collect();
    let models = &models[..];
    let n = models.len();
    let report = |phase: String| {
        worker.report_progress(JobProgress {
            phase,
            completed: progress.done.fetch_add(1, Ordering::Relaxed),
            total: progress.total,
        });
    };
    let place = format!("{}/{}", at + 1, progress.models);
    // The job's own token: a cancel reaches the plan at its next poll.
    let cancel = worker.cancel_token().clone();
    let mut next = 0u64;
    let mut new_id = || {
        next += 1;
        format!("{id_prefix}-{next}")
    };
    // Each model's supports and raft are drawn below, set by set: the
    // pipeline's scene-wide rafts and tessellation would go unused.
    let result = plan_supports_with(
        models,
        &SupportState::default(),
        &settings,
        request.prescanned.as_deref(),
        &mut new_id,
        &mut |p| report(format!("{} ({place})", stage_label(p.stage))),
        &cancel,
    );
    let mut out = match result {
        Ok(out) => out,
        Err(PipelineError::Cancelled) => return Err(JobError::Cancelled),
        Err(e) => return Err(JobError::Failed(e.to_string())),
    };
    let mut placed: Vec<(String, u64)> = Vec::new();
    let mut islands = 0;
    let mut unplaced = 0;
    for (i, m) in out.models.iter().enumerate() {
        // A model stands for its copies too (#561).
        let copies = copies.get(i).copied().unwrap_or(1);
        islands += m.islands.filtered.len() * copies as usize;
        if let Some(plan) = &m.plan {
            unplaced += plan
                .result
                .analytics
                .as_ref()
                .and_then(|a| a.forest_report.as_ref())
                .and_then(|f| f.orphans.as_ref())
                .map_or(0, |orphans| {
                    orphans
                        .iter()
                        .filter(|o| o.was_placed_again() == Some(false))
                        .count()
                })
                * copies as usize;
            for (&kind, &count) in &plan.result.placed {
                if count <= 0 {
                    continue;
                }
                let name = get_support_type_descriptor(kind).singular.to_owned();
                match placed.iter_mut().find(|(k, _)| *k == name) {
                    Some(entry) => entry.1 += count as u64 * copies,
                    None => placed.push((name, count as u64 * copies)),
                }
            }
        }
    }
    let drawing = Instant::now();
    let session = SupportSession::new(
        models.to_vec(),
        settings.clone(),
        request
            .settings
            .is_none()
            .then(|| SettingsRecipe::of(request)),
        out.support.clone(),
        id_prefix.clone(),
    );
    // The model's BVH, so the first hover preview is quick: built in the
    // model's frame, once for every copy of it (#561). The plans' own BVHs
    // and distance fields were in world space, one per copy, and go with
    // the run.
    session.warm();
    // Each model's supports and raft are drawn on their own.
    let mut sets = Vec::with_capacity(n);
    let mut rafts_uncleared = Vec::new();
    for ((model, _), session) in leaves.iter().zip(session.split_by_model()) {
        if worker.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        report(format!("{} ({place})", stage_label(Stage::Tessellate)));
        // The hand edits of the model's old set go back on (#408), before
        // the set is drawn: a model the run found nothing on may still
        // carry supports added by hand.
        let (session, kept) = match request.keep_edits.iter().find(|(m, _)| m == model) {
            Some((_, old)) => {
                report(format!("Putting back the edits made by hand ({place})"));
                let (session, kept) = session
                    .with_hand_edits_of(old, &|| worker.is_cancelled())
                    .ok_or(JobError::Cancelled)?;
                (session, Some(kept))
            }
            None => (session, None),
        };
        // A model with a raft of its own stands on it (#198).
        let session = match request.own_rafts.iter().find(|(m, _)| m == model) {
            Some((_, own)) => session.with_raft_of(own).unwrap_or(session),
            None => session,
        };
        let mesh = if session.is_empty() {
            None
        } else {
            let (mesh, uncleared) = session
                .drawn()
                .map_err(|e| JobError::Failed(e.to_string()))?;
            if uncleared {
                rafts_uncleared.push(*model);
            }
            mesh
        };
        sets.push(ModelSupportSet {
            model: *model,
            mesh,
            session,
            kept,
            same_as: None,
        });
    }
    // The sets are part of the run's time, as the pipeline's own drawing was.
    let drawn = drawing.elapsed();
    out.timings.total += drawn;
    out.timings.entries.push(PerfEntry {
        label: "stage:draw-sets".to_owned(),
        total: drawn,
        count: 1,
    });
    Ok(SupportOutcome {
        triangles: sets
            .iter()
            .filter_map(|s| s.mesh.as_ref())
            .map(|m| m.faces().len())
            .sum(),
        sets,
        support: out.support,
        timings: out.timings,
        models: n,
        islands,
        placed,
        crowded: Vec::new(),
        rafts_uncleared,
        unplaced,
        plate: PlateReport::default(),
    })
}
