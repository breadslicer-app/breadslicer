/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Supports for a scene: the run as a cancellable job, one set per model,
//! and what tells the scene's support meshes apart.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use sc_geom_transport_inprocess::{JobError, JobHandle, JobWorker};
pub use sc_mesh_core::MeshRole;
pub use sc_mesh_core::presupported::{
    IMPORTED_SUPPORTS_NAME, is_imported_supports, is_imported_supports_name,
};
use sc_mesh_core::{IndexedMesh, MeshMetadata};
use sc_scene::{CsgPolicy, NodeId, Scene, SceneError, bake_mesh_to_world};

use crate::generate::generate;
use crate::options::SupportOptions;
pub use crate::place::KeepOut;
use crate::session::{Geometry, ModelInput, Recipe, SUPPORT_MESH_NAME, SupportSession, named};

/// The name one raft for all carries in the scene (#556).
pub const PLATE_RAFT_NAME: &str = "Raft";

/// What `mesh` is when it is not a model (#228).
pub fn role_of(mesh: &IndexedMesh) -> Option<MeshRole> {
    mesh.meta().as_ref().and_then(|m| m.role)
}

/// Whether `mesh` is one raft for all (#556).
pub fn is_plate_raft(mesh: &IndexedMesh) -> bool {
    role_of(mesh) == Some(MeshRole::Raft)
}

/// The name support meshes carried before, still found in saved projects.
const LEGACY_SUPPORT_MESH_NAME: &str = "Supports (DragonFruit)";

/// Whether a mesh named `name` is generated supports.
pub fn is_support_mesh_name(name: &str) -> bool {
    name == SUPPORT_MESH_NAME || name == LEGACY_SUPPORT_MESH_NAME
}

/// Whether `mesh` is generated supports.
pub fn is_support_mesh(mesh: &IndexedMesh) -> bool {
    role_of(mesh) == Some(MeshRole::Supports)
}

/// Whether a mesh named `name` is supports of any kind, or a raft.
pub fn is_any_support_mesh_name(name: &str) -> bool {
    is_support_mesh_name(name) || name == IMPORTED_SUPPORTS_NAME || name == PLATE_RAFT_NAME
}

/// Whether `mesh` is supports of any kind, or a raft: no model.
pub fn is_any_support_mesh(mesh: &IndexedMesh) -> bool {
    role_of(mesh).is_some()
}

/// One raft for all (#556): a raft of lines under the roots of every set of
/// `sets` standing on one, each moved by its motion, in world space.
pub fn plate_raft(
    sets: &[(&SupportSession, sc_mesh_core::transform::AffineTransform3D)],
) -> Option<IndexedMesh> {
    let on: Vec<_> = sets
        .iter()
        .filter(|(session, _)| session.stands_on_one_raft())
        .collect();
    let raft = on.first()?.0.raft();
    let mut roots: Vec<crate::raft::Root> = on
        .iter()
        .flat_map(|(session, motion)| session.raft_roots(motion))
        .map(|r| crate::raft::Root {
            at: [r.x, r.y],
            radius: r.r,
        })
        .collect();
    roots.sort_by(|a, b| {
        a.at[0]
            .total_cmp(&b.at[0])
            .then(a.at[1].total_cmp(&b.at[1]))
    });
    let mesh = named(crate::raft::raft(&raft, &roots))?;
    let meta = MeshMetadata {
        name: Some(PLATE_RAFT_NAME.to_owned()),
        role: Some(MeshRole::Raft),
        ..Default::default()
    };
    Some(IndexedMesh::new(
        Some(meta),
        mesh.vertices().to_vec(),
        mesh.faces().to_vec(),
    ))
}

/// A run's prescan: kept for the run's sake (#269). The run reads every
/// model whatever it holds.
#[derive(Debug, Default)]
pub struct ScanCache;

/// What a prescan hands back.
#[derive(Debug, Clone)]
pub struct SupportPrescan {
    pub scans: Arc<ScanCache>,
    pub models: usize,
    pub elapsed: Duration,
}

/// What the run is asked for.
#[derive(Debug, Clone)]
pub struct SupportRequest {
    /// The slicing layer height.
    pub layer_height_mm: f64,
    /// The printer's pixel pitch (X, Y), mm.
    pub pixel_pitch_mm: Option<[f64; 2]>,
    /// A prescan's work, when one ran.
    pub prescanned: Option<Arc<ScanCache>>,
    /// The settings a person picked (a preset).
    pub options: SupportOptions,
    /// The models to support, by leaf; `None` for every model of the scene.
    pub models: Option<Vec<NodeId>>,
    /// Models whose supports are made again keeping the hand edits of their
    /// set (#408).
    pub keep_edits: Vec<(NodeId, SupportSession)>,
    /// Models on a raft of their own (#198): the options their raft takes.
    pub own_rafts: Vec<(NodeId, SupportOptions)>,
    /// Models made with options of their own (#723).
    pub model_options: Vec<(NodeId, SupportOptions)>,
    /// Where no tip may land (#465), in world space.
    pub keep_out: Vec<KeepOut>,
    /// Groups of models made as one structure (#475).
    pub together: Vec<Vec<NodeId>>,
    /// Supports of a group hang from any member's supports (#725).
    pub share_hosts: bool,
    /// Every set keeps clear of the models standing near its own (#725).
    pub clear_of_neighbours: bool,
    /// The faces painted as detail (#186), by leaf.
    pub detail: Vec<(NodeId, Arc<[bool]>)>,
}

impl Default for SupportRequest {
    fn default() -> Self {
        SupportRequest {
            layer_height_mm: 0.05,
            pixel_pitch_mm: None,
            prescanned: None,
            options: SupportOptions::default(),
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

impl SupportRequest {
    /// The options model `leaf` is made with.
    fn options_of(&self, leaf: NodeId) -> SupportOptions {
        let mut options = self
            .model_options
            .iter()
            .find(|(m, _)| *m == leaf)
            .map_or_else(|| self.options.clone(), |(_, o)| o.clone());
        if let Some((_, own)) = self.own_rafts.iter().find(|(m, _)| *m == leaf) {
            options.raft = own.raft;
            options.raft_thickness_mm = own.raft_thickness_mm;
            options.raft_wall = own.raft_wall;
            options.raft_holes_mm = own.raft_holes_mm;
            options.raft_pads = own.raft_pads;
            options.raft_tabs = own.raft_tabs;
            options.one_raft = false;
        }
        options
    }

    fn recipe_of(&self, leaf: NodeId) -> Recipe {
        Recipe {
            layer_height_mm: self.layer_height_mm,
            pixel_pitch_mm: self.pixel_pitch_mm,
            options: self.options_of(leaf),
        }
    }
}

/// One model's supports from a run (#197).
#[derive(Debug, Clone)]
pub struct ModelSupportSet {
    /// The model's leaf.
    pub model: NodeId,
    /// Its supports and raft as one mesh; `None` when nothing was placed.
    pub mesh: Option<IndexedMesh>,
    pub session: SupportSession,
    /// For a model of [`SupportRequest::keep_edits`]: what of its hand edits
    /// was put back.
    pub kept: Option<crate::session::KeptEdits>,
    /// For a copy standing as another model of the run stands (#561): the
    /// set its supports are, turned and moved onto it.
    pub same_as: Option<SameDrawing>,
}

/// Where a copy's supports come from (#561): set `set` of the outcome,
/// turned by `angle` radians about Z through the origin, then moved by
/// `delta`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SameDrawing {
    pub set: usize,
    pub angle: f64,
    pub delta: [f64; 2],
}

impl SameDrawing {
    /// The motion as a scene transform.
    pub fn transform(&self) -> sc_mesh_core::transform::Transform3D {
        use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
        Transform3D::Affine(
            AffineTransform3D::from_translation([self.delta[0], self.delta[1], 0.0])
                .compose(&AffineTransform3D::from_rotation_z(self.angle)),
        )
    }
}

/// Where a run spent its time.
#[derive(Debug, Clone, Default)]
pub struct Timings {
    pub total: Duration,
    pub entries: Vec<TimingEntry>,
}

/// One measured part of a run, summed over its models.
#[derive(Debug, Clone, PartialEq)]
pub struct TimingEntry {
    pub label: String,
    pub total: Duration,
    pub count: u64,
}

impl Timings {
    fn add(&mut self, label: String, took: Duration) {
        match self.entries.iter_mut().find(|e| e.label == label) {
            Some(e) => {
                e.total += took;
                e.count += 1;
            }
            None => self.entries.push(TimingEntry {
                label,
                total: took,
                count: 1,
            }),
        }
    }

    /// The entries whose label starts with `prefix`, the costliest first.
    pub fn by_cost(&self, prefix: &str) -> Vec<&TimingEntry> {
        let mut out: Vec<&TimingEntry> = self
            .entries
            .iter()
            .filter(|e| e.label.starts_with(prefix))
            .collect();
        out.sort_by(|a, b| b.total.cmp(&a.total));
        out
    }

    /// The timings as lines, the costliest first.
    pub fn report(&self) -> String {
        let mut out = format!("total {:.1} ms\n", self.total.as_secs_f64() * 1e3);
        for e in self.by_cost("") {
            out.push_str(&format!(
                "  {}: {:.1} ms ({}x)\n",
                e.label,
                e.total.as_secs_f64() * 1e3,
                e.count
            ));
        }
        out
    }
}

/// How a run kept each set clear of the models near it (#725).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlateReport {
    pub sets: usize,
    pub crowded: usize,
    pub crowded_kinds: Vec<(String, usize)>,
    pub taken: usize,
    pub placed: usize,
    pub on_neighbours: usize,
    pub lost: usize,
}

/// What a finished run hands back.
#[derive(Debug, Clone)]
pub struct SupportOutcome {
    /// One set per model the run covered, in scene order.
    pub sets: Vec<ModelSupportSet>,
    pub models: usize,
    pub islands: usize,
    /// Placed supports by what they do, summed over models.
    pub placed: Vec<(String, u64)>,
    pub triangles: usize,
    /// Models whose supports run into a neighbouring model.
    pub crowded: Vec<NodeId>,
    /// Models whose raft could not be cut clear of the models round it.
    pub rafts_uncleared: Vec<NodeId>,
    /// Tips no support could hold: left for Fix all.
    pub unplaced: usize,
    pub plate: PlateReport,
    pub timings: Timings,
}

impl SupportOutcome {
    /// Every set's mesh in one; `None` when nothing was placed.
    pub fn merged_mesh(&self) -> Option<IndexedMesh> {
        let meshes: Vec<&IndexedMesh> = self.sets.iter().filter_map(|s| s.mesh.as_ref()).collect();
        let first = meshes.first()?;
        let mut vertices = Vec::new();
        let mut faces = Vec::new();
        for mesh in &meshes {
            let offset = vertices.len() as u32;
            vertices.extend_from_slice(mesh.vertices());
            faces.extend(mesh.faces().iter().map(|f| {
                sc_mesh_core::IndexedTriangle::from_raw_indices(
                    f.vertices.map(|v| u32::from(v) + offset),
                )
            }));
        }
        Some(IndexedMesh::new(first.meta().clone(), vertices, faces))
    }
}

/// Whether a run takes the mesh of a leaf as a model.
fn is_model_mesh(mesh: &IndexedMesh) -> bool {
    !is_any_support_mesh(mesh) && !mesh.faces().is_empty()
}

/// One model per mesh leaf, in world space; support meshes left out.
pub fn scene_models(scene: &Scene) -> Result<Vec<ModelInput>, SceneError> {
    Ok(scene_model_leaves(scene, None)?
        .into_iter()
        .map(|(_, model)| model)
        .collect())
}

/// [`scene_models`] with the leaf of each, only the leaves `only` names when
/// given.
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

/// The geometries copies share (#561), while one of them holds each.
struct SharedGeometry {
    mesh: std::sync::Weak<IndexedMesh>,
    rest: [[i64; 3]; 3],
    geometry: std::sync::Weak<Geometry>,
}

static SHARED: std::sync::Mutex<Vec<SharedGeometry>> = std::sync::Mutex::new(Vec::new());

/// How finely two copies' linear parts must agree to share a geometry.
const LINEAR_QUANTUM: f64 = 1e9;

/// The model of a scene mesh standing where `world` puts it, its geometry
/// shared with every copy differing only by a move and a turn about Z
/// (#561). `None` for a transform that flattens the mesh.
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
    // The turn about Z: where the mesh's X axis points in the plane.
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
        let mut shared = SHARED.lock().ok()?;
        shared.retain(|s| s.mesh.strong_count() > 0 && s.geometry.strong_count() > 0);
        let found = shared.iter().find_map(|s| {
            let same = s.rest == key && s.mesh.upgrade().is_some_and(|m| Arc::ptr_eq(&m, mesh));
            same.then(|| s.geometry.upgrade()).flatten()
        });
        match found {
            Some(geometry) => geometry,
            None => {
                let geometry = Arc::new(geometry_under(mesh, &rest));
                shared.push(SharedGeometry {
                    mesh: Arc::downgrade(mesh),
                    rest: key,
                    geometry: Arc::downgrade(&geometry),
                });
                geometry
            }
        }
    };
    Some(ModelInput {
        id,
        geometry,
        turn,
        offset: translation,
    })
}

/// `mesh` under the linear part `linear`: a mirroring part turns the
/// faces' winding, as baking does.
fn geometry_under(mesh: &IndexedMesh, linear: &[[f64; 3]; 3]) -> Geometry {
    let positions = mesh
        .vertices()
        .iter()
        .map(|v| {
            let [x, y, z] = v.as_array().map(f64::from);
            linear.map(|row| (row[0] * x + row[1] * y + row[2] * z) as f32)
        })
        .collect();
    let det = linear[0][0] * (linear[1][1] * linear[2][2] - linear[1][2] * linear[2][1])
        - linear[0][1] * (linear[1][0] * linear[2][2] - linear[1][2] * linear[2][0])
        + linear[0][2] * (linear[1][0] * linear[2][1] - linear[1][1] * linear[2][0]);
    let triangles = mesh
        .faces()
        .iter()
        .map(|f| {
            let [a, b, c] = f.vertices.map(u32::from);
            if det < 0.0 { [a, c, b] } else { [a, b, c] }
        })
        .collect();
    Geometry {
        positions,
        triangles,
    }
}

/// Where the leaf `leaf` stands among the models of `scene`, in the order
/// [`scene_models`] lists them.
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

/// A world-space mesh as a model.
pub fn model_from_world_mesh(id: String, mesh: &IndexedMesh) -> ModelInput {
    ModelInput {
        id,
        geometry: Arc::new(Geometry {
            positions: mesh.vertices().iter().map(|v| *v.as_array()).collect(),
            triangles: mesh
                .faces()
                .iter()
                .map(|f| f.vertices.map(u32::from))
                .collect(),
        }),
        turn: 0.0,
        offset: [0.0; 3],
    }
}

/// The faces painted as detail (#186) of every leaf that has any.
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

/// For each model, the earlier one it is a copy of standing the same way
/// (#561): the same geometry at the same height, only moved and turned
/// about Z.
fn copies_of(models: &[(NodeId, ModelInput)], request: &SupportRequest) -> Vec<Option<usize>> {
    let alone = |leaf: &NodeId| {
        request.keep_edits.iter().any(|(m, _)| m == leaf)
            || request.together.iter().any(|g| g.contains(leaf))
            || request.detail.iter().any(|(m, _)| m == leaf)
    };
    let mut of = vec![None; models.len()];
    for i in 0..models.len() {
        let (leaf, model) = &models[i];
        if alone(leaf) {
            continue;
        }
        of[i] = (0..i).find(|&j| {
            let (other_leaf, other) = &models[j];
            of[j].is_none()
                && !alone(other_leaf)
                && Arc::ptr_eq(&model.geometry, &other.geometry)
                && (model.offset[2] - other.offset[2]).abs() < 1e-9
                && request.options_of(*leaf) == request.options_of(*other_leaf)
        });
    }
    of
}

static RUN: AtomicU64 = AtomicU64::new(0);

/// One run's piece: models made together (a model alone, or a group).
struct Piece {
    leaves: Vec<NodeId>,
    models: Vec<ModelInput>,
}

/// Starts the run on its own thread. Cancelling the handle stops it between
/// models.
pub fn start_supports(
    scene: &Scene,
    request: SupportRequest,
) -> Result<JobHandle<SupportOutcome>, SceneError> {
    let scene = scene.clone();
    let mut request = request;
    if request.detail.is_empty() {
        request.detail = painted_detail(&scene);
    }
    RUN.fetch_add(1, Ordering::Relaxed);
    Ok(JobHandle::spawn(
        move |worker: &JobWorker<SupportOutcome>| {
            let models = scene_model_leaves(&scene, request.models.as_deref())
                .map_err(|e| JobError::Failed(e.to_string()))?;
            run(&models, &request, worker)
        },
    ))
}

fn run(
    models: &[(NodeId, ModelInput)],
    request: &SupportRequest,
    worker: &JobWorker<SupportOutcome>,
) -> Result<SupportOutcome, JobError> {
    let started = Instant::now();
    let of = copies_of(models, request);
    // The pieces made: each group once, each model not a copy once.
    let mut pieces: Vec<Piece> = Vec::new();
    let mut piece_of = vec![usize::MAX; models.len()];
    for (i, (leaf, model)) in models.iter().enumerate() {
        if of[i].is_some() || piece_of[i] != usize::MAX {
            continue;
        }
        let group = request.together.iter().find(|g| g.contains(leaf));
        let members: Vec<usize> = match group {
            Some(g) => (0..models.len())
                .filter(|&k| g.contains(&models[k].0))
                .collect(),
            None => vec![i],
        };
        for &k in &members {
            piece_of[k] = pieces.len();
        }
        let _ = model;
        pieces.push(Piece {
            leaves: members.iter().map(|&k| models[k].0).collect(),
            models: members.iter().map(|&k| models[k].1.clone()).collect(),
        });
    }
    let stop = || worker.is_cancelled();
    let made: Vec<(SupportSession, usize, usize, Vec<(String, Duration)>)> = pieces
        .par_iter()
        .map(|piece| make(piece, request, &stop))
        .collect();
    if worker.is_cancelled() {
        return Err(JobError::Cancelled);
    }
    // One set per model, in scene order.
    let mut sets: Vec<ModelSupportSet> = Vec::new();
    let mut set_of_piece = vec![usize::MAX; pieces.len()];
    let mut islands = 0;
    let mut unplaced = 0;
    let mut timings = Timings::default();
    let mut placed: std::collections::BTreeMap<String, u64> = Default::default();
    for (i, (leaf, model)) in models.iter().enumerate() {
        if let Some(source) = of[i] {
            let p = piece_of[source];
            let first = &models[source].1;
            let angle = model.turn - first.turn;
            let (s, c) = angle.sin_cos();
            let o = first.offset;
            let delta = [
                model.offset[0] - (c * o[0] - s * o[1]),
                model.offset[1] - (s * o[0] + c * o[1]),
            ];
            let session = made[p].0.turned_in_plane(0, model.clone(), angle, delta);
            count(&session, &mut placed);
            sets.push(ModelSupportSet {
                model: *leaf,
                mesh: Some(IndexedMesh::new(None, Vec::new(), Vec::new())),
                session,
                kept: None,
                same_as: Some(SameDrawing {
                    set: set_of_piece[p],
                    angle,
                    delta,
                }),
            });
            continue;
        }
        let p = piece_of[i];
        let (session, found, left, _) = &made[p];
        // A group is made as one, then each member keeps its own supports,
        // all on one raft (#475).
        let mut session = if pieces[p].leaves.len() > 1 {
            let k = pieces[p]
                .leaves
                .iter()
                .position(|l| l == leaf)
                .expect("a member");
            let mut one = session.split_by_model().swap_remove(k);
            one.recipe.options.one_raft = true;
            one
        } else {
            session.clone()
        };
        if set_of_piece[p] == usize::MAX {
            islands += found;
            unplaced += left;
            for (label, took) in made_timings(&made[p].3) {
                timings.add(label, took);
            }
        }
        count(&session, &mut placed);
        let mut kept = None;
        if let Some((_, old)) = request.keep_edits.iter().find(|(m, _)| m == leaf)
            && let Some((with, k)) = session.with_hand_edits_of(old, &stop)
        {
            session = with;
            kept = Some(k);
        }
        let mesh = session
            .mesh()
            .map_err(|e| JobError::Failed(e.to_string()))?;
        if set_of_piece[p] == usize::MAX {
            set_of_piece[p] = sets.len();
        }
        sets.push(ModelSupportSet {
            model: *leaf,
            mesh,
            session,
            kept,
            same_as: None,
        });
    }
    let plate = if request.clear_of_neighbours && models.len() > 1 {
        let everyone: Vec<(NodeId, ModelInput)> = models.to_vec();
        settle(&mut sets, &everyone, request, &stop)
    } else {
        PlateReport::default()
    };
    let unplaced = unplaced + plate.lost;
    let triangles = sets
        .iter()
        .filter(|s| s.same_as.is_none())
        .filter_map(|s| s.mesh.as_ref())
        .map(|m| m.faces().len())
        .sum();
    Ok(SupportOutcome {
        models: sets.len(),
        sets,
        islands,
        placed: placed.into_iter().collect(),
        triangles,
        crowded: Vec::new(),
        rafts_uncleared: Vec::new(),
        unplaced,
        plate,
        timings: Timings {
            total: started.elapsed(),
            ..timings
        },
    })
}

fn made_timings(timings: &[(String, Duration)]) -> impl Iterator<Item = (String, Duration)> + '_ {
    timings.iter().cloned()
}

/// Counts the supports of `session` by what they do.
fn count(session: &SupportSession, placed: &mut std::collections::BTreeMap<String, u64>) {
    for s in &session.set().supports {
        let name = match session.set().role(s.id) {
            Some(crate::model::Role::Pillar) => "pillar",
            Some(crate::model::Role::Trunk) => "trunk",
            Some(crate::model::Role::Branch) => "branch",
            _ => "on model",
        };
        *placed.entry(name.to_owned()).or_default() += 1;
    }
}

/// The supports of one piece: its session, the islands found, the tips
/// left out, and where the time went.
fn make(
    piece: &Piece,
    request: &SupportRequest,
    stop: &(dyn Fn() -> bool + Sync),
) -> (SupportSession, usize, usize, Vec<(String, Duration)>) {
    let recipe = request.recipe_of(piece.leaves[0]);
    let rules = recipe.rules();
    let mut positions = Vec::new();
    let mut triangles = Vec::new();
    let mut detail: Vec<bool> = Vec::new();
    let mut any_detail = false;
    for (leaf, model) in piece.leaves.iter().zip(&piece.models) {
        let base = positions.len() as u32;
        positions.extend(model.world_positions());
        triangles.extend(model.geometry.triangles.iter().map(|t| t.map(|i| i + base)));
        match request.detail.iter().find(|(m, _)| m == leaf) {
            Some((_, painted)) if painted.len() == model.geometry.triangles.len() => {
                detail.extend(painted.iter().copied());
                any_detail = true;
            }
            _ => detail.extend(std::iter::repeat_n(false, model.geometry.triangles.len())),
        }
    }
    if piece.models.len() == 1 {
        let made = generate(
            &positions,
            &triangles,
            None,
            &rules,
            any_detail.then_some(detail.as_slice()),
            &request.keep_out,
            stop,
        );
        let session = SupportSession::new(piece.models.clone(), recipe, made.set, Some(made.tree));
        let timings = made
            .timings
            .iter()
            .map(|(name, took)| (format!("stage:{name}"), *took))
            .collect();
        return (session, made.islands.len(), made.unplaced.len(), timings);
    }
    // A group (#475): each member's supports made on their own, then the
    // braces of the preset laid across them all, as one structure.
    let mut alone = rules.clone();
    alone.bracing = None;
    let mut set = crate::model::SupportSet {
        raft: rules.raft,
        ..Default::default()
    };
    let mut owners = std::collections::BTreeMap::new();
    let (mut islands, mut unplaced) = (0, 0);
    let mut timings = Vec::new();
    let mut start = 0;
    for (k, model) in piece.models.iter().enumerate() {
        let count = model.geometry.triangles.len();
        let own_positions = model.world_positions();
        let own_detail = &detail[start..start + count];
        start += count;
        let made = generate(
            &own_positions,
            &model.geometry.triangles,
            None,
            &alone,
            own_detail.contains(&true).then_some(own_detail),
            &request.keep_out,
            stop,
        );
        islands += made.islands.len();
        unplaced += made.unplaced.len();
        timings.extend(
            made.timings
                .iter()
                .map(|(name, took)| (format!("stage:{name}"), *took)),
        );
        // Their ids, past the set's.
        let base = set.next_id;
        for mut support in made.set.supports {
            support.id += base;
            if let crate::model::End::Hung { from } = &mut support.end {
                *from += base;
            }
            owners.insert(support.id, k);
            set.supports.push(support);
        }
        set.next_id = base + made.set.next_id;
    }
    let tree = Arc::new(bread_geometry::Tree::new(&positions, &triangles));
    if let Some(bracing) = &rules.bracing {
        crate::forces::brace(
            &mut set,
            &positions,
            &triangles,
            bracing,
            Some(&|id| owners[&id]),
            &|a, b, r| crate::route::clear_of_model(&tree, a, b, r),
        );
    }
    let mut session = SupportSession::new(piece.models.clone(), recipe, set, Some(tree));
    session.owners = owners;
    (session, islands, unplaced, timings)
}

/// Keeps `sets` (by their model's leaf) clear of the models standing near
/// them (#725), for sets moved since (Arrange, Fill bed) that now crowd a
/// neighbour: their supports too near one are placed again round it. The
/// outcome holds the sets it changed, drawn.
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
        let plate = settle(&mut made, &everyone, &request, &|| worker.is_cancelled());
        if worker.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        let changed: Vec<ModelSupportSet> = made.into_iter().filter(|s| s.mesh.is_some()).collect();
        Ok(SupportOutcome {
            triangles: changed
                .iter()
                .filter_map(|s| s.mesh.as_ref())
                .map(|m| m.faces().len())
                .sum(),
            models: changed.len(),
            islands: 0,
            placed: Vec::new(),
            crowded: Vec::new(),
            rafts_uncleared: Vec::new(),
            unplaced: plate.lost,
            plate,
            timings: Timings {
                total: started.elapsed(),
                entries: Vec::new(),
            },
            sets: changed,
        })
    })
}

/// Each set of `sets` kept clear of the models of `everyone` near it but
/// its own and its group's (#725). A set changed gets its mesh drawn and
/// loses what it shared with a copy; one left as it was keeps what it had.
fn settle(
    sets: &mut [ModelSupportSet],
    everyone: &[(NodeId, ModelInput)],
    request: &SupportRequest,
    stop: &(dyn Fn() -> bool + Sync),
) -> PlateReport {
    let together = |a: NodeId, b: NodeId| {
        a == b
            || request
                .together
                .iter()
                .any(|g| g.contains(&a) && g.contains(&b))
    };
    let done: Vec<Option<(SupportSession, crate::session::Settled)>> = sets
        .par_iter()
        .map(|set| {
            if stop() {
                return None;
            }
            let others: Vec<ModelInput> = everyone
                .iter()
                .filter(|(leaf, _)| !together(*leaf, set.model))
                .map(|(_, m)| m.clone())
                .collect();
            let mut session = set.session.clone();
            session.set_neighbours(&others);
            session.settled()
        })
        .collect();
    let mut report = PlateReport::default();
    for (set, done) in sets.iter_mut().zip(done) {
        let Some((session, settled)) = done else {
            continue;
        };
        report.sets += 1;
        report.crowded += settled.crowded;
        report.taken += settled.taken;
        report.placed += settled.placed;
        report.lost += settled.lost;
        set.mesh = session.mesh().ok().flatten();
        set.session = session;
        set.same_as = None;
    }
    report
}

/// A session of `model` with no support on it yet, made as `request` says,
/// for a set born from its first tip (#444). `None` when `model` is no
/// model of `scene`.
pub fn empty_session(
    scene: &Scene,
    model: NodeId,
    request: &SupportRequest,
) -> Result<Option<SupportSession>, SceneError> {
    let leaves = scene_model_leaves(scene, Some(&[model]))?;
    Ok((!leaves.is_empty()).then(|| {
        let recipe = request.recipe_of(model);
        let raft = recipe.options.raft_model();
        SupportSession::new(
            leaves.into_iter().map(|(_, input)| input).collect(),
            recipe,
            crate::model::SupportSet {
                raft,
                ..Default::default()
            },
            None,
        )
    }))
}

/// The contact diameter of the tips a set made as `request` says places.
pub fn tip_diameter_for(request: &SupportRequest) -> f64 {
    let recipe = Recipe {
        layer_height_mm: request.layer_height_mm,
        pixel_pitch_mm: request.pixel_pitch_mm,
        options: request.options.clone(),
    };
    let rules = recipe.rules();
    let i = rules
        .overhang
        .map(|z| z.profile)
        .or_else(|| rules.island_bands.first().map(|b| b.profile))
        .unwrap_or(0);
    rules.profiles[i.min(rules.profiles.len() - 1)]
        .tip
        .diameter_mm
}

/// Starts a prescan: the run reads every model itself, so nothing is
/// scanned ahead; it stands for the callers that wait for one.
pub fn start_prescan(scene: &Scene, _request: SupportRequest) -> JobHandle<SupportPrescan> {
    let models = scene_model_leaves(scene, None).map_or(0, |m| m.len());
    JobHandle::spawn(move |_: &JobWorker<SupportPrescan>| {
        Ok(SupportPrescan {
            scans: Arc::new(ScanCache),
            models,
            elapsed: Duration::ZERO,
        })
    })
}

/// The `z` a face's unit normal has at the overhang limit for an angle of
/// `self_support_angle_deg` from horizontal: faces whose normal's `z` is
/// under it are overhangs.
pub fn overhang_normal_z_limit(self_support_angle_deg: f32) -> f32 {
    -self_support_angle_deg.to_radians().cos()
}

/// Whether a face whose unit normal has this `z` is an overhang under
/// `limit`.
pub fn is_overhang_normal_z(normal_z: f32, limit: f32) -> bool {
    normal_z < limit
}

/// The overhang regions of a triangle soup, read as a run reads them, for
/// faces flatter than `self_support_angle_deg` from horizontal.
pub fn overhang_and_stability_from_soup(
    soup: &[f32],
    self_support_angle_deg: f32,
    _px_mm: f32,
    _has_raft: bool,
) -> (Vec<crate::surface::Region>, Option<()>) {
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for tri in soup.chunks_exact(9) {
        let base = positions.len() as u32;
        for k in 0..3 {
            positions.push([tri[3 * k], tri[3 * k + 1], tri[3 * k + 2]]);
        }
        triangles.push([base, base + 1, base + 2]);
    }
    let (positions, triangles) = bread_geometry::weld(&positions, &triangles, 1e-5);
    let tree = bread_geometry::Tree::new(&positions, &triangles);
    let ask = crate::surface::SurfaceAsk {
        overhang_deg: 90.0 - f64::from(self_support_angle_deg),
        overhang_min_area_mm2: 0.0,
        stabilization: false,
        stabilization_min_area_mm2: f64::INFINITY,
        resting_mm: 0.0,
    };
    let surface = crate::surface::read(&positions, &triangles, &tree, &ask);
    (
        surface
            .regions
            .into_iter()
            .filter(|r| r.zone == crate::surface::Zone::Overhang)
            .collect(),
        None,
    )
}
