/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The engine run on a scene: which leaves are models, the request and what
//! a run hands back, the run itself (groups, copies that share a drawing,
//! neighbours kept clear), settling a set against its neighbours, and the
//! warm-up a run can reuse.
//!
//! A run plans work units first: a group of models made as one structure
//! (#475), or a model alone. A model standing as an earlier one stands,
//! moved in X/Y and turned about Z, is a copy (#561): it is not generated,
//! it takes the earlier one's supports turned and moved. Units run in
//! parallel; what they make comes back in scene order.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use bread_geometry::Tree;
use rayon::prelude::*;
use sc_geom_transport_inprocess::{CancelToken, JobError, JobHandle, JobProgress};
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_scene::{CsgPolicy, NodeId, PaintKind, Scene, SceneError, UNPAINTED};

use crate::model::{End, Role, SupportSet};
use crate::print_scan::{PrintScan, ScanReport, hold_islands};
use crate::session::{Geometry, KeptEdits, ModelInput, Recipe, SupportSession, obstacle_of};
use crate::settings::SupportSettings;

pub use crate::place::KeepOut;
pub use sc_mesh_core::MeshRole;
pub use sc_mesh_core::presupported::{
    IMPORTED_SUPPORTS_NAME, is_imported_supports, is_imported_supports_name,
};

/// The name the one raft for all carries in the scene (#556).
pub const PLATE_RAFT_NAME: &str = "Raft";

fn role(mesh: &IndexedMesh) -> Option<MeshRole> {
    mesh.meta().as_ref().and_then(|m| m.role)
}

/// Whether `mesh` is a one raft for all.
pub fn is_plate_raft(mesh: &IndexedMesh) -> bool {
    role(mesh) == Some(MeshRole::Raft)
}

/// Whether `mesh` is supports this engine drew.
pub fn is_support_mesh(mesh: &IndexedMesh) -> bool {
    role(mesh) == Some(MeshRole::Supports)
}

/// Whether a mesh named `name`, carrying no role, is supports this engine
/// drew.
pub fn is_support_mesh_name(name: &str) -> bool {
    // Projects saved before 2026-11-21 named it "Supports (<engine>)".
    name == crate::session::SUPPORT_MESH_NAME
        || (name.starts_with("Supports (") && name.ends_with(')'))
}

/// Whether `mesh` is anything but a model: supports, imported supports or a
/// raft.
pub fn is_any_support_mesh(mesh: &IndexedMesh) -> bool {
    role(mesh).is_some()
}

/// Whether a mesh named `name`, carrying no role, is anything but a model.
pub fn is_any_support_mesh_name(name: &str) -> bool {
    is_support_mesh_name(name) || is_imported_supports_name(name) || name == PLATE_RAFT_NAME
}

/// What a run is asked for.
#[derive(Debug, Clone)]
pub struct SupportRequest {
    pub layer_height_mm: f64,
    /// The screen's pixel (X, Y mm); tips are never thinner than three.
    pub pixel_pitch_mm: Option<[f64; 2]>,
    /// What a warm-up built for this scene, to reuse.
    pub warm: Option<Arc<WarmCache>>,
    pub settings: SupportSettings,
    /// The models to make supports for; `None`: every model of the scene.
    pub models: Option<Vec<NodeId>>,
    /// Sets whose hand edits a model's new set puts back (#408).
    pub keep_edits: Vec<(NodeId, SupportSession)>,
    /// Models on a raft of their own (#198): only the raft is read.
    pub own_rafts: Vec<(NodeId, SupportSettings)>,
    /// Models with settings of their own (#723).
    pub model_settings: Vec<(NodeId, SupportSettings)>,
    /// Channels no tip lands in (#465), in world space.
    pub keep_out: Vec<KeepOut>,
    /// Groups of models made as one structure (#475).
    pub together: Vec<Vec<NodeId>>,
    /// Faces painted as detail (#186), per leaf, per triangle; read from the
    /// scene when empty.
    pub detail: Vec<(NodeId, Arc<[bool]>)>,
    /// The printer the run is made for: once its sets are drawn, each
    /// model is swept at its pixels and its islands get the tips they want
    /// ([`crate::print_scan`]). `None`: no scan.
    pub scan: Option<PrintScan>,
}

impl Default for SupportRequest {
    fn default() -> Self {
        SupportRequest {
            layer_height_mm: 0.05,
            pixel_pitch_mm: None,
            warm: None,
            settings: SupportSettings::default(),
            models: None,
            keep_edits: Vec::new(),
            own_rafts: Vec::new(),
            model_settings: Vec::new(),
            keep_out: Vec::new(),
            together: Vec::new(),
            detail: Vec::new(),
            scan: None,
        }
    }
}

impl SupportRequest {
    fn recipe(&self, settings: SupportSettings) -> Recipe {
        Recipe {
            layer_height_mm: self.layer_height_mm,
            pixel_pitch_mm: self.pixel_pitch_mm,
            settings,
        }
    }

    /// The contact diameter of a tip added without a size: the overhang
    /// rule's, else the first island band's, else the first size's.
    pub fn added_tip_diameter_mm(&self) -> f64 {
        let rules = self.recipe(self.settings.clone()).rules();
        let i = rules
            .overhang
            .map(|z| z.profile)
            .or_else(|| rules.island_bands.first().map(|b| b.profile))
            .unwrap_or(0);
        rules.profiles[i.min(rules.profiles.len() - 1)]
            .tip
            .diameter_mm
    }

    /// The settings model `model` is made with.
    fn settings_of(&self, model: NodeId) -> SupportSettings {
        let mut s = self
            .model_settings
            .iter()
            .find(|(m, _)| *m == model)
            .map_or_else(|| self.settings.clone(), |(_, s)| s.clone());
        if let Some((_, own)) = self.own_rafts.iter().find(|(m, _)| *m == model) {
            s.raft = own.raft;
            s.raft_thickness_mm = own.raft_thickness_mm;
            s.one_raft = false;
        }
        s
    }

    fn group_of(&self, model: NodeId) -> Option<usize> {
        self.together.iter().position(|g| g.contains(&model))
    }
}

/// How a set's supports are shown.
#[derive(Debug, Clone)]
pub enum SetDrawing {
    /// Its own mesh, in world space.
    Own(IndexedMesh),
    /// The drawing of `sets[of]`, turned by `turn` radians about Z through
    /// the origin, then shifted by `shift` (#561).
    Copy {
        of: usize,
        turn: f64,
        shift: [f64; 2],
    },
    /// Nothing placed.
    Nothing,
}

impl SetDrawing {
    /// Where a copy's drawing goes: its shift after its turn.
    pub fn copy_transform(&self) -> Option<Transform3D> {
        let SetDrawing::Copy { turn, shift, .. } = self else {
            return None;
        };
        Some(Transform3D::Affine(
            AffineTransform3D::from_translation([shift[0], shift[1], 0.0])
                .compose(&AffineTransform3D::from_rotation_z(*turn)),
        ))
    }
}

/// One model's set, as a run made it.
#[derive(Debug, Clone)]
pub struct ModelSet {
    pub model: NodeId,
    pub session: SupportSession,
    pub drawing: SetDrawing,
    /// What its old set's hand edits came to (#408).
    pub kept: Option<KeptEdits>,
}

/// How long one stage took, summed over the units it ran in.
#[derive(Debug, Clone, PartialEq)]
pub struct TimingEntry {
    pub label: String,
    pub total: Duration,
    pub count: u64,
}

/// How long a run took, by stage.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timings {
    pub total: Duration,
    pub entries: Vec<TimingEntry>,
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

    fn merge(&mut self, other: Timings) {
        for e in other.entries {
            match self.entries.iter_mut().find(|x| x.label == e.label) {
                Some(x) => {
                    x.total += e.total;
                    x.count += e.count;
                }
                None => self.entries.push(e),
            }
        }
    }

    /// The entries whose label starts with `prefix`, the costliest first.
    pub fn by_cost(&self, prefix: &str) -> Vec<&TimingEntry> {
        let mut out: Vec<&TimingEntry> = self
            .entries
            .iter()
            .filter(|e| e.label.starts_with(prefix))
            .collect();
        out.sort_by(|a, b| b.total.cmp(&a.total).then(a.label.cmp(&b.label)));
        out
    }

    /// One line per stage, the costliest first.
    pub fn report(&self) -> String {
        let mut out = format!("total {:.3} s", self.total.as_secs_f64());
        for e in self.by_cost("") {
            out.push_str(&format!(
                "\n  {}: {:.3} s ({}x)",
                e.label,
                e.total.as_secs_f64(),
                e.count
            ));
        }
        out
    }
}

/// What a run made.
#[derive(Debug, Clone, Default)]
pub struct SupportOutcome {
    /// One per model covered, in scene order.
    pub sets: Vec<ModelSet>,
    pub models: usize,
    pub islands: usize,
    /// Supports by role.
    pub placed: Vec<(String, u64)>,
    /// Faces of the sets drawn on their own.
    pub triangles: usize,
    /// Tips left out, the ones the neighbours took included.
    pub unplaced: usize,
    /// Tips the neighbour pass could not place again (#725).
    pub neighbours_lost: usize,
    /// What the scan at the printer's pixels did; `None` without one.
    pub scan: Option<ScanReport>,
    pub timings: Timings,
}

/// A model generated on its own: its geometry, turn, offset and world tree.
type PosedTree = (Arc<Geometry>, f64, [f64; 3], Arc<Tree>);

/// What a warm-up built: kept alive for the run that follows.
#[derive(Debug, Default)]
pub struct WarmCache {
    /// Per model generated on its own: its geometry, pose and world tree.
    trees: Vec<PosedTree>,
    /// The geometries' own trees, which neighbours are kept clear of.
    obstacles: Vec<Arc<Tree>>,
}

impl WarmCache {
    fn tree_of(&self, model: &ModelInput) -> Option<Arc<Tree>> {
        self.trees
            .iter()
            .find(|(g, turn, offset, _)| {
                Arc::ptr_eq(g, &model.geometry)
                    && turn.to_bits() == model.turn.to_bits()
                    && offset.map(f64::to_bits) == model.offset.map(f64::to_bits)
            })
            .map(|(.., t)| t.clone())
    }
}

/// What a warm-up did.
#[derive(Debug, Clone)]
pub struct WarmUp {
    pub cache: Arc<WarmCache>,
    pub models: usize,
    pub elapsed: Duration,
}

// Models of a scene.

/// The geometries in use, shared by the copies of a mesh that stand alike
/// (#561): keyed by the mesh and the rest of the transform, rounded.
#[allow(clippy::type_complexity)]
static GEOMETRIES: Mutex<Vec<(Weak<IndexedMesh>, [i64; 9], Weak<Geometry>)>> =
    Mutex::new(Vec::new());

/// The step the rest of a transform is rounded to before geometries are
/// shared. Copies made by Arrange or Fill bed compose the same numbers, and
/// float noise in a composed rest is about 1e-15; a real tilt or scale
/// changes an entry by far more than 1e-9.
const SAME_REST: f64 = 1e-9;

/// The rest of `linear` once its turn about Z is taken out, and the turn.
fn turn_and_rest(l: &[[f64; 3]; 3]) -> (f64, [[f64; 3]; 3]) {
    let turn = if l[0][0].hypot(l[1][0]) > 1e-9 {
        l[1][0].atan2(l[0][0])
    } else {
        l[1][1].atan2(l[0][1]) - std::f64::consts::FRAC_PI_2
    };
    let (s, c) = turn.sin_cos();
    // Rz(-turn) · L.
    let mut rest = [[0.0; 3]; 3];
    for j in 0..3 {
        rest[0][j] = c * l[0][j] + s * l[1][j];
        rest[1][j] = -s * l[0][j] + c * l[1][j];
        rest[2][j] = l[2][j];
    }
    (turn, rest)
}

fn determinant(m: &[[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

fn faces_of(mesh: &IndexedMesh, flip: bool) -> Vec<[u32; 3]> {
    mesh.faces()
        .iter()
        .map(|f| {
            let [a, b, c] = f.vertices.map(u32::from);
            if flip { [a, c, b] } else { [a, b, c] }
        })
        .collect()
}

/// A model from a scene mesh shown under `world`: its geometry is the mesh
/// under the transform's rest once the turn about Z is taken out, shared
/// with every copy of the mesh standing alike; `None` when `world` flattens
/// it.
pub fn model_from_scene_mesh(
    id: String,
    mesh: &Arc<IndexedMesh>,
    world: &Transform3D,
) -> Option<ModelInput> {
    let (linear, offset) = match world {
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
    let (turn, rest) = turn_and_rest(&linear);
    let mut key = [0i64; 9];
    for (k, v) in rest.iter().flatten().enumerate() {
        key[k] = (v / SAME_REST).round() as i64;
    }
    let found = {
        let mut geometries = GEOMETRIES.lock().expect("not poisoned");
        geometries.retain(|(m, _, g)| m.strong_count() > 0 && g.strong_count() > 0);
        geometries.iter().find_map(|(m, k, g)| {
            (std::ptr::eq(m.as_ptr(), Arc::as_ptr(mesh)) && *k == key)
                .then(|| g.upgrade())
                .flatten()
        })
    };
    let geometry = match found {
        Some(g) => g,
        None => {
            let positions = mesh
                .vertices()
                .iter()
                .map(|v| {
                    let p = v.coords().map(f64::from);
                    [0, 1, 2]
                        .map(|i| (rest[i][0] * p[0] + rest[i][1] * p[1] + rest[i][2] * p[2]) as f32)
                })
                .collect();
            let geometry = Arc::new(Geometry {
                positions,
                triangles: faces_of(mesh, determinant(&rest) < 0.0),
            });
            GEOMETRIES.lock().expect("not poisoned").push((
                Arc::downgrade(mesh),
                key,
                Arc::downgrade(&geometry),
            ));
            geometry
        }
    };
    Some(ModelInput {
        id,
        geometry,
        turn,
        offset,
    })
}

/// A model from a mesh already in world space: its own geometry.
pub fn model_from_world_mesh(id: String, mesh: &IndexedMesh) -> ModelInput {
    ModelInput {
        id,
        geometry: Arc::new(Geometry {
            positions: mesh.vertices().iter().map(|v| v.coords()).collect(),
            triangles: faces_of(mesh, false),
        }),
        turn: 0.0,
        offset: [0.0; 3],
    }
}

/// The models of `scene`, in scene order: every leaf with faces that is not
/// supports or a raft, only `only`'s when given.
pub fn scene_model_leaves(
    scene: &Scene,
    only: Option<&[NodeId]>,
) -> Result<Vec<(NodeId, ModelInput)>, SceneError> {
    let mut out = Vec::new();
    scene.for_each_expanded_leaf::<SceneError, _>(CsgPolicy::Refuse, |id, world, mesh| {
        if is_any_support_mesh(mesh) || mesh.faces().is_empty() {
            return Ok(());
        }
        if only.is_some_and(|o| !o.contains(&id)) {
            return Ok(());
        }
        let name = format!("node-{}", id.get());
        let shared = scene
            .leaf_mesh_arc(id)
            .filter(|arc| std::ptr::eq(arc.as_ref(), mesh));
        let model = match shared {
            Some(arc) => model_from_scene_mesh(name, arc, world),
            None => sc_scene::bake_mesh_to_world(mesh, world)
                .ok()
                .map(|baked| model_from_world_mesh(name, &baked)),
        };
        if let Some(model) = model {
            out.push((id, model));
        }
        Ok(())
    })?;
    Ok(out)
}

/// The detail painted on `scene`'s leaves (#186): a flag per face, for the
/// leaves with any.
fn painted_detail(scene: &Scene) -> Vec<(NodeId, Arc<[bool]>)> {
    let mut leaves: Vec<NodeId> = Vec::new();
    let _ = scene.for_each_expanded_leaf::<SceneError, _>(CsgPolicy::Descend, |id, _, _| {
        if !leaves.contains(&id) {
            leaves.push(id);
        }
        Ok(())
    });
    leaves
        .into_iter()
        .filter_map(|leaf| {
            let tags = scene.surface_tags(leaf, PaintKind::Detail)?;
            if tags.is_blank() {
                return None;
            }
            let flags: Arc<[bool]> = tags.values().iter().map(|v| *v != UNPAINTED).collect();
            Some((leaf, flags))
        })
        .collect()
}

// The run.

/// A model of a run with what decides how it is made.
#[derive(Debug, Clone)]
struct Planned {
    node: NodeId,
    model: ModelInput,
    settings: SupportSettings,
    /// Its detail flags, when they fit its faces and any is set.
    detail: Option<Arc<[bool]>>,
    group: Option<usize>,
    keep: Option<SupportSession>,
    /// The earlier model it is a copy of, by index.
    copy_of: Option<usize>,
}

fn plan(models: Vec<(NodeId, ModelInput)>, request: &SupportRequest) -> Vec<Planned> {
    let mut planned: Vec<Planned> = models
        .into_iter()
        .map(|(node, model)| {
            let detail = request
                .detail
                .iter()
                .find(|(n, _)| *n == node)
                .map(|(_, d)| d.clone())
                .filter(|d| d.len() == model.geometry.triangles.len() && d.iter().any(|&f| f));
            Planned {
                node,
                settings: request.settings_of(node),
                detail,
                group: request.group_of(node),
                keep: request
                    .keep_edits
                    .iter()
                    .find(|(n, _)| *n == node)
                    .map(|(_, s)| s.clone()),
                copy_of: None,
                model,
            }
        })
        .collect();
    let alone = |p: &Planned| p.keep.is_none() && p.group.is_none() && p.detail.is_none();
    for i in 0..planned.len() {
        if !alone(&planned[i]) {
            continue;
        }
        let source = (0..i).find(|&j| {
            let (a, b) = (&planned[j], &planned[i]);
            a.copy_of.is_none()
                && alone(a)
                && Arc::ptr_eq(&a.model.geometry, &b.model.geometry)
                // The same float-noise allowance as the geometries share.
                && (a.model.offset[2] - b.model.offset[2]).abs() < SAME_REST
                && a.settings == b.settings
        });
        planned[i].copy_of = source;
    }
    planned
}

/// A work unit: one model alone, or a group's members, by index.
fn units(planned: &[Planned]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    let mut groups: Vec<(usize, usize)> = Vec::new();
    for (i, p) in planned.iter().enumerate() {
        if p.copy_of.is_some() {
            continue;
        }
        match p.group {
            Some(g) => match groups.iter().find(|(gg, _)| *gg == g) {
                Some(&(_, u)) => out[u].push(i),
                None => {
                    groups.push((g, out.len()));
                    out.push(vec![i]);
                }
            },
            None => out.push(vec![i]),
        }
    }
    out
}

/// What a unit made.
struct Made {
    /// Per member: its index and its session.
    sessions: Vec<(usize, SupportSession, Option<KeptEdits>)>,
    islands: usize,
    unplaced: usize,
    timings: Timings,
}

fn stage_timings(stages: &[(&'static str, Duration)]) -> Timings {
    let mut t = Timings::default();
    for (name, took) in stages {
        t.add(format!("stage:{name}"), *took);
    }
    t
}

fn make_unit(
    planned: &[Planned],
    unit: &[usize],
    request: &SupportRequest,
    stop: &(dyn Fn() -> bool + Sync),
) -> Made {
    let first = &planned[unit[0]];
    let recipe = request.recipe(first.settings.clone());
    let rules = recipe.rules();
    if first.group.is_none() {
        let positions = first.model.world_positions();
        let tree = request.warm.as_ref().and_then(|w| w.tree_of(&first.model));
        let made = crate::generate::generate(
            &positions,
            &first.model.geometry.triangles,
            tree,
            &rules,
            first.detail.as_deref(),
            &request.keep_out,
            stop,
        );
        let session =
            SupportSession::new(vec![first.model.clone()], recipe, made.set, Some(made.tree));
        let (session, kept) = with_kept(session, first.keep.as_ref(), stop);
        return Made {
            sessions: vec![(unit[0], session, kept)],
            islands: made.islands.len(),
            unplaced: made.unplaced.len(),
            timings: stage_timings(&made.timings),
        };
    }
    // A group: each member alone, braced as one after (#475).
    let mut alone_rules = rules.clone();
    alone_rules.bracing = None;
    let mut set = SupportSet {
        raft: rules.raft,
        ..SupportSet::default()
    };
    let mut owners = std::collections::BTreeMap::new();
    let (mut islands, mut unplaced) = (0, 0);
    let mut timings = Timings::default();
    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut triangles: Vec<[u32; 3]> = Vec::new();
    for (k, &i) in unit.iter().enumerate() {
        let p = &planned[i];
        let world = p.model.world_positions();
        let made = crate::generate::generate(
            &world,
            &p.model.geometry.triangles,
            None,
            &alone_rules,
            p.detail.as_deref(),
            &request.keep_out,
            stop,
        );
        islands += made.islands.len();
        unplaced += made.unplaced.len();
        timings.merge(stage_timings(&made.timings));
        let shift = set.next_id;
        for mut s in made.set.supports {
            s.id += shift;
            if let End::Hung { from } = &mut s.end {
                *from += shift;
            }
            owners.insert(s.id, k);
            set.supports.push(s);
        }
        set.next_id += made.set.next_id;
        let base = positions.len() as u32;
        positions.extend(world);
        triangles.extend(
            p.model
                .geometry
                .triangles
                .iter()
                .map(|t| t.map(|v| v + base)),
        );
    }
    let tree = Arc::new(Tree::new(&positions, &triangles));
    if let Some(bracing) = &rules.bracing
        && !stop()
    {
        let started = Instant::now();
        let member = |id: u32| owners.get(&id).copied().unwrap_or(0);
        crate::forces::brace(
            &mut set,
            &positions,
            &triangles,
            bracing,
            Some(&member),
            &|a, b, r| crate::route::clear_of_model(&tree, a, b, r),
        );
        timings.add("stage:braces".to_owned(), started.elapsed());
    }
    let models: Vec<ModelInput> = unit.iter().map(|&i| planned[i].model.clone()).collect();
    let mut whole = SupportSession::new(models, recipe, set, Some(tree));
    whole.owners = owners;
    whole.own_all();
    let sessions = whole
        .split_by_model()
        .into_iter()
        .zip(unit)
        .map(|(mut s, &i)| {
            // The group stands on one raft, which the app draws.
            s.recipe.settings.one_raft = true;
            let (s, kept) = with_kept(s, planned[i].keep.as_ref(), stop);
            (i, s, kept)
        })
        .collect();
    Made {
        sessions,
        islands,
        unplaced,
        timings,
    }
}

fn with_kept(
    session: SupportSession,
    old: Option<&SupportSession>,
    stop: &dyn Fn() -> bool,
) -> (SupportSession, Option<KeptEdits>) {
    match old.and_then(|old| session.with_hand_edits_of(old, stop)) {
        Some((s, kept)) => (s, Some(kept)),
        None => (session, None),
    }
}

fn drawing_of(session: &SupportSession) -> SetDrawing {
    match session.mesh() {
        Ok(Some(mesh)) => SetDrawing::Own(mesh),
        _ => SetDrawing::Nothing,
    }
}

fn label(role: Role) -> &'static str {
    match role {
        Role::Pillar => "pillar",
        Role::Trunk => "column",
        Role::Branch => "hanging",
        Role::OnModel => "on model",
    }
}

/// Runs the engine on `models` (from the scene, in its order) as `request`
/// asks; `None` once `stop`.
pub(crate) fn run_models(
    models: Vec<(NodeId, ModelInput)>,
    request: &SupportRequest,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(u32, u32) + Sync),
) -> Option<SupportOutcome> {
    let started = Instant::now();
    let planned = plan(models, request);
    let units = units(&planned);
    let total = units.len() as u32;
    let done = std::sync::atomic::AtomicU32::new(0);
    let made: Vec<Made> = units
        .par_iter()
        .map(|unit| {
            let made = make_unit(&planned, unit, request, stop);
            let n = done.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            progress(n, total);
            made
        })
        .collect();
    if stop() {
        return None;
    }
    let mut outcome = SupportOutcome::default();
    let mut sessions: Vec<Option<(SupportSession, Option<KeptEdits>)>> =
        (0..planned.len()).map(|_| None).collect();
    for m in made {
        outcome.islands += m.islands;
        outcome.unplaced += m.unplaced;
        outcome.timings.merge(m.timings);
        for (i, s, kept) in m.sessions {
            sessions[i] = Some((s, kept));
        }
    }
    // The copies: their source's supports, turned and moved along.
    for i in 0..planned.len() {
        let Some(j) = planned[i].copy_of else {
            continue;
        };
        let (src, copy) = (&planned[j].model, &planned[i].model);
        let turn = copy.turn - src.turn;
        let (s, c) = turn.sin_cos();
        let shift = [
            copy.offset[0] - (c * src.offset[0] - s * src.offset[1]),
            copy.offset[1] - (s * src.offset[0] + c * src.offset[1]),
        ];
        let source = sessions[j].as_ref().expect("a source is made").0.clone();
        let session = source.turned_in_plane(0, copy.clone(), turn, shift);
        sessions[i] = Some((session, None));
    }
    let mut sets: Vec<ModelSet> = Vec::with_capacity(planned.len());
    for (i, p) in planned.iter().enumerate() {
        let (session, kept) = sessions[i].take().expect("every model is made");
        sets.push(ModelSet {
            model: p.node,
            session,
            drawing: SetDrawing::Nothing,
            kept,
        });
    }
    // Draw the sets made, and point the copies at them.
    let drawings: Vec<Option<SetDrawing>> = sets
        .par_iter()
        .zip(&planned)
        .map(|(set, p)| p.copy_of.is_none().then(|| drawing_of(&set.session)))
        .collect();
    for (i, d) in drawings.into_iter().enumerate() {
        sets[i].drawing = match (d, planned[i].copy_of) {
            (Some(d), _) => d,
            (None, Some(j)) => {
                let turn = planned[i].model.turn - planned[j].model.turn;
                let (s, c) = turn.sin_cos();
                let src = &planned[j].model.offset;
                let copy = &planned[i].model.offset;
                SetDrawing::Copy {
                    of: j,
                    turn,
                    shift: [
                        copy[0] - (c * src[0] - s * src[1]),
                        copy[1] - (s * src[0] + c * src[1]),
                    ],
                }
            }
            (None, None) => SetDrawing::Nothing,
        };
    }
    for i in 0..sets.len() {
        if let SetDrawing::Copy { of, .. } = sets[i].drawing
            && matches!(sets[of].drawing, SetDrawing::Nothing)
        {
            sets[i].drawing = SetDrawing::Nothing;
        }
    }
    // Every set kept clear of the run's other models outside its group
    // (#725).
    if planned.len() > 1 && !stop() {
        let cleared = Instant::now();
        let all: Vec<ModelInput> = planned.iter().map(|p| p.model.clone()).collect();
        let settled: Vec<Option<(SupportSession, usize)>> = sets
            .par_iter_mut()
            .enumerate()
            .map(|(i, set)| {
                let others: Vec<ModelInput> = (0..planned.len())
                    .filter(|&k| {
                        k != i
                            && (planned[i].group.is_none() || planned[k].group != planned[i].group)
                    })
                    .map(|k| all[k].clone())
                    .collect();
                set.session.set_neighbours(&others);
                set.session
                    .settled()
                    .map(|(session, how)| (session, how.lost))
            })
            .collect();
        let mut changed = vec![false; sets.len()];
        for (i, s) in settled.into_iter().enumerate() {
            if let Some((session, lost)) = s {
                outcome.unplaced += lost;
                outcome.neighbours_lost += lost;
                sets[i].session = session;
                changed[i] = true;
            }
        }
        // A copy stays shared only while both it and its source are what
        // the run made.
        for i in 0..sets.len() {
            let shared_with = match sets[i].drawing {
                SetDrawing::Copy { of, .. } => Some(of),
                _ => None,
            };
            if changed[i] || shared_with.is_some_and(|of| changed[of]) {
                sets[i].drawing = drawing_of(&sets[i].session);
            }
        }
        outcome
            .timings
            .add("stage:neighbours".to_owned(), cleared.elapsed());
    }
    let mut placed: Vec<(String, u64)> = Vec::new();
    for set in &sets {
        let s = set.session.set();
        for support in &s.supports {
            if let Some(role) = s.role(support.id) {
                let name = label(role);
                match placed.iter_mut().find(|(n, _)| n == name) {
                    Some(entry) => entry.1 += 1,
                    None => placed.push((name.to_owned(), 1)),
                }
            }
        }
    }
    outcome.placed = placed;
    outcome.triangles = sets
        .iter()
        .map(|s| match &s.drawing {
            SetDrawing::Own(m) => m.faces().len(),
            _ => 0,
        })
        .sum();
    outcome.models = sets.len();
    outcome.sets = sets;
    outcome.timings.total = started.elapsed();
    Some(outcome)
}

/// The models of `scene` and the request's detail filled from its paint.
fn prepare(
    scene: &Scene,
    request: &mut SupportRequest,
) -> Result<Vec<(NodeId, ModelInput)>, SceneError> {
    if request.detail.is_empty() {
        request.detail = painted_detail(scene);
    }
    scene_model_leaves(scene, request.models.as_deref())
}

/// Runs the engine on `scene` here and now (for a project opening).
pub(crate) fn run_blocking(
    scene: &Scene,
    mut request: SupportRequest,
) -> Result<SupportOutcome, SceneError> {
    let models = prepare(scene, &mut request)?;
    Ok(run_models(models, &request, &|| false, &|_, _| {}).unwrap_or_default())
}

/// Starts a run on `scene` as `request` asks, on a thread of its own.
pub fn start_supports(
    scene: &Scene,
    request: SupportRequest,
) -> Result<JobHandle<SupportOutcome>, SceneError> {
    // What would refuse the walk refuses here, before the thread.
    scene.expanded_leaf_count(CsgPolicy::Refuse)?;
    let scene = scene.clone();
    Ok(JobHandle::spawn(move |worker| {
        let mut request = request;
        let models = prepare(&scene, &mut request).map_err(|e| JobError::Failed(e.to_string()))?;
        let token: CancelToken = worker.cancel_token().clone();
        let stop = || token.is_cancelled();
        let progress = Mutex::new((0u32, 0u32));
        let mut out = run_models(models, &request, &stop, &|done, total| {
            *progress.lock().expect("not poisoned") = (done, total);
        });
        if let (Some(scan), Some(outcome)) = (&request.scan, out.as_mut()) {
            worker.report_progress(JobProgress {
                phase: "print scan".to_owned(),
                completed: 0,
                total: 1,
            });
            if !scan_outcome(&scene, outcome, scan, &stop) {
                out = None;
            }
        }
        let (done, total) = *progress.lock().expect("not poisoned");
        worker.report_progress(JobProgress {
            phase: "supports".to_owned(),
            completed: done,
            total,
        });
        out.ok_or(JobError::Cancelled)
    }))
}

/// Sweeps `outcome`'s sets at the printer's pixels and redraws the ones the
/// scan added tips to, and the copies sharing their drawings. `false` when
/// `stop` asked to stop.
fn scan_outcome(
    scene: &Scene,
    outcome: &mut SupportOutcome,
    scan: &PrintScan,
    stop: &(dyn Fn() -> bool + Sync),
) -> bool {
    let started = Instant::now();
    let Some((report, changed)) = hold_islands(scene, &mut outcome.sets, scan, stop) else {
        return false;
    };
    let redraw: Vec<bool> = (0..outcome.sets.len())
        .map(|i| {
            changed[i]
                || matches!(outcome.sets[i].drawing, SetDrawing::Copy { of, .. } if changed[of])
        })
        .collect();
    let drawings: Vec<Option<SetDrawing>> = outcome
        .sets
        .par_iter()
        .zip(&redraw)
        .map(|(set, &r)| r.then(|| drawing_of(&set.session)))
        .collect();
    for (set, d) in outcome.sets.iter_mut().zip(drawings) {
        if let Some(d) = d {
            set.drawing = d;
        }
    }
    outcome.triangles = outcome
        .sets
        .iter()
        .map(|s| match &s.drawing {
            SetDrawing::Own(m) => m.faces().len(),
            _ => 0,
        })
        .sum();
    outcome.scan = Some(report);
    outcome
        .timings
        .add("stage:print-scan".to_owned(), started.elapsed());
    outcome.timings.total += started.elapsed();
    true
}

/// Keeps `sets` clear of their neighbours (#725): every model of the scene
/// outside a set's own model and its group. The outcome holds only the
/// sets that changed.
pub fn start_settle(
    scene: &Scene,
    sets: Vec<(NodeId, SupportSession)>,
    request: SupportRequest,
) -> JobHandle<SupportOutcome> {
    let models = scene_model_leaves(scene, None).unwrap_or_default();
    JobHandle::spawn(move |worker| {
        let started = Instant::now();
        let token = worker.cancel_token().clone();
        let changed: Vec<Option<(ModelSet, usize)>> = sets
            .into_par_iter()
            .map(|(node, mut session)| {
                if token.is_cancelled() {
                    return None;
                }
                let group = request.group_of(node);
                let others: Vec<ModelInput> = models
                    .iter()
                    .filter(|(n, _)| {
                        *n != node && (group.is_none() || request.group_of(*n) != group)
                    })
                    .map(|(_, m)| m.clone())
                    .collect();
                session.set_neighbours(&others);
                let (session, how) = session.settled()?;
                Some((
                    ModelSet {
                        model: node,
                        drawing: drawing_of(&session),
                        session,
                        kept: None,
                    },
                    how.lost,
                ))
            })
            .collect();
        if token.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        let mut outcome = SupportOutcome::default();
        for (set, lost) in changed.into_iter().flatten() {
            outcome.unplaced += lost;
            outcome.neighbours_lost += lost;
            if let SetDrawing::Own(m) = &set.drawing {
                outcome.triangles += m.faces().len();
            }
            outcome.sets.push(set);
        }
        outcome.models = outcome.sets.len();
        outcome.timings.total = started.elapsed();
        Ok(outcome)
    })
}

/// Builds, off the UI thread, what a run of `scene` with `request` can
/// reuse: the trees of the models it will generate, and the trees their
/// neighbours are kept clear of.
pub fn start_warm_up(scene: &Scene, request: SupportRequest) -> JobHandle<WarmUp> {
    let scene = scene.clone();
    JobHandle::spawn(move |worker| {
        let started = Instant::now();
        let token = worker.cancel_token().clone();
        let mut request = request;
        let models = prepare(&scene, &mut request).map_err(|e| JobError::Failed(e.to_string()))?;
        let planned = plan(models, &request);
        let count = planned.len();
        let built: Vec<(Option<PosedTree>, Arc<Tree>)> = planned
            .par_iter()
            .filter(|_| !token.is_cancelled())
            .map(|p| {
                let alone = (p.copy_of.is_none() && p.group.is_none()).then(|| {
                    let world = p.model.world_positions();
                    let tree = Arc::new(Tree::new(&world, &p.model.geometry.triangles));
                    (p.model.geometry.clone(), p.model.turn, p.model.offset, tree)
                });
                (alone, obstacle_of(&p.model).tree)
            })
            .collect();
        if token.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        let mut cache = WarmCache::default();
        for (tree, obstacle) in built {
            cache.trees.extend(tree);
            if !cache.obstacles.iter().any(|t| Arc::ptr_eq(t, &obstacle)) {
                cache.obstacles.push(obstacle);
            }
        }
        Ok(WarmUp {
            cache: Arc::new(cache),
            models: count,
            elapsed: started.elapsed(),
        })
    })
}

/// An empty session of `model` (#444), to add supports to by hand; `None`
/// when `model` is no model of `scene`.
pub fn empty_session(
    scene: &Scene,
    model: NodeId,
    request: &SupportRequest,
) -> Result<Option<SupportSession>, SceneError> {
    let Some((_, input)) = scene_model_leaves(scene, Some(&[model]))?
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let settings = request.settings_of(model);
    let raft = settings.raft_model();
    Ok(Some(SupportSession::new(
        vec![input],
        request.recipe(settings),
        SupportSet {
            raft,
            ..SupportSet::default()
        },
        None,
    )))
}

/// The one raft for all under `sets` (#556), each moved by its transform:
/// drawn under the sets that stand on it; `None` with none, or nothing to
/// draw.
pub fn plate_raft(sets: &[(&SupportSession, AffineTransform3D)]) -> Option<IndexedMesh> {
    let standing: Vec<&(&SupportSession, AffineTransform3D)> = sets
        .iter()
        .filter(|(s, _)| s.stands_on_one_raft())
        .collect();
    let raft = standing.first()?.0.raft();
    let mut roots: Vec<crate::raft::Root> = standing
        .iter()
        .flat_map(|(s, motion)| s.raft_roots(motion))
        .map(|r| crate::raft::Root {
            at: [r.x, r.y],
            radius: r.r,
        })
        .collect();
    // The same sets give the same raft, whatever their order.
    roots.sort_by(|a, b| {
        a.at[0]
            .total_cmp(&b.at[0])
            .then(a.at[1].total_cmp(&b.at[1]))
            .then(a.radius.total_cmp(&b.radius))
    });
    let drawn = crate::raft::raft(&raft, &roots);
    let mut mesh = crate::session::named(drawn)?;
    mesh.meta = Some(sc_mesh_core::MeshMetadata {
        name: Some(PLATE_RAFT_NAME.to_owned()),
        role: Some(MeshRole::Raft),
        ..Default::default()
    });
    Some(mesh)
}
