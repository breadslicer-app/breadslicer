/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The supports of a model, kept for editing: what the app holds per set.
//!
//! A session is the models it was made on (usually one, a group of models
//! made as one structure for more), the options it was made with, and its
//! [`SupportSet`] in world millimetres. Everything else (the models in
//! world space, their tree) is built when first asked for and shared by
//! every copy of the session.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bread_geometry::Tree;
use sc_mesh_core::{IndexedMesh, MeshMetadata, MeshRole, Vertex};

use crate::model::{End, Support, SupportSet};
use crate::preset_data::SupportSize;
use crate::rules::Rules;
use crate::settings::SupportSettings;
use crate::shapes::Builder;
use crate::vec3::{P3, distance};

mod edit;
mod hand;
mod parts;
mod readout;
mod saved;

pub use edit::{
    AddNote, AddOptions, BraceEnd, COVERED_AGREEMENT, COVERED_SURFACE_MM, EditError, EditPreview,
    HandBraceRefusal, HandShape, REVIEW_NUDGE_MM,
};
pub use hand::{HandEditKind, KeptEdits, LostEdit, LostWhy};
pub use parts::{ImportedPlan, PartSizes, SupportParts};
pub use readout::{PieceKind, SupportContact, SupportJoint, SupportPiece};
pub use saved::{
    Drawings, RemadeSets, RestoreError, RestoredSet, SUPPORT_DOCUMENT_VERSION, SUPPORT_GENERATOR,
    is_support_generator,
};

/// The name a set's mesh carries in the scene.
pub const SUPPORT_MESH_NAME: &str = "Supports";

/// How far a click may be from what it acts on (mm).
const CLICK_REACH_MM: f64 = 3.0;

/// A model's mesh in its own frame: the scene mesh under the part of its
/// transform that is not a turn about Z or a move. Copies of one mesh
/// standing the same way share it (#561).
#[derive(Debug, Clone, PartialEq)]
pub struct Geometry {
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

/// A model a run is made on: its geometry, turned by `turn` radians about
/// Z through the origin and moved by `offset`.
#[derive(Debug, Clone)]
pub struct ModelInput {
    pub id: String,
    pub geometry: Arc<Geometry>,
    pub turn: f64,
    pub offset: [f64; 3],
}

impl ModelInput {
    /// A point of the geometry in world space.
    pub fn place(&self, p: [f32; 3]) -> P3 {
        let (s, c) = self.turn.sin_cos();
        let [x, y, z] = p.map(f64::from);
        [
            c * x - s * y + self.offset[0],
            s * x + c * y + self.offset[1],
            z + self.offset[2],
        ]
    }

    /// The geometry's positions in world space.
    pub fn world_positions(&self) -> Vec<[f32; 3]> {
        self.geometry
            .positions
            .iter()
            .map(|p| self.place(*p).map(|v| v as f32))
            .collect()
    }

    /// Its box in world space, `[min, max]`.
    pub fn bounds(&self) -> [P3; 2] {
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        for p in &self.geometry.positions {
            let q = self.place(*p);
            for k in 0..3 {
                lo[k] = lo[k].min(q[k]);
                hi[k] = hi[k].max(q[k]);
            }
        }
        [lo, hi]
    }
}

/// The trees of the geometries kept by some model, in their own frame:
/// copies share one (#561). A tree lives as long as its geometry, so the
/// neighbours an edit by hand keeps clear of are not built again for every
/// support it tries.
static TREES: Mutex<Vec<(std::sync::Weak<Geometry>, Arc<Tree>)>> = Mutex::new(Vec::new());

/// `model` as an obstacle: its geometry's tree, shared with every copy.
pub(crate) fn obstacle_of(model: &ModelInput) -> crate::route::Obstacle {
    // Never built under the lock: building runs on rayon, which may take
    // another task asking for the same lock on this very thread.
    let found = {
        let mut trees = TREES.lock().expect("not poisoned");
        trees.retain(|(g, _)| g.strong_count() > 0);
        trees.iter().find_map(|(g, t)| {
            g.upgrade()
                .filter(|g| Arc::ptr_eq(g, &model.geometry))
                .map(|_| t.clone())
        })
    };
    let tree = match found {
        Some(tree) => tree,
        None => {
            let tree = Arc::new(Tree::new(
                &model.geometry.positions,
                &model.geometry.triangles,
            ));
            TREES
                .lock()
                .expect("not poisoned")
                .push((Arc::downgrade(&model.geometry), tree.clone()));
            tree
        }
    };
    let [lo, hi] = model.bounds();
    crate::route::Obstacle {
        tree,
        turn: model.turn,
        offset: model.offset,
        lo,
        hi,
    }
}

/// What keeping a set clear of its neighbours did (#725).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Settled {
    /// Supports found too near a neighbour.
    pub(crate) crowded: usize,
    /// Supports taken off with them (what hung from them too).
    pub(crate) taken: usize,
    /// Tips placed again clear of the neighbours.
    pub(crate) placed: usize,
    /// Tips left without a support.
    pub(crate) lost: usize,
}

/// The session's models in world space, and their tree.
#[derive(Debug)]
pub(crate) struct World {
    pub(crate) positions: Vec<[f32; 3]>,
    pub(crate) triangles: Vec<[u32; 3]>,
    /// Per model, its first triangle.
    pub(crate) starts: Vec<usize>,
    pub(crate) tree: Arc<Tree>,
}

impl World {
    fn of(models: &[ModelInput], tree: Option<Arc<Tree>>) -> Self {
        let mut positions = Vec::new();
        let mut triangles = Vec::new();
        let mut starts = Vec::new();
        for m in models {
            let base = positions.len() as u32;
            starts.push(triangles.len());
            positions.extend(m.world_positions());
            triangles.extend(m.geometry.triangles.iter().map(|t| t.map(|i| i + base)));
        }
        let tree = tree.unwrap_or_else(|| Arc::new(Tree::new(&positions, &triangles)));
        World {
            positions,
            triangles,
            starts,
            tree,
        }
    }

    /// The model a triangle belongs to.
    pub(crate) fn model_of(&self, face: u32) -> usize {
        self.starts
            .partition_point(|&s| s <= face as usize)
            .saturating_sub(1)
    }

    /// The footprint on the plate, `[x0, y0, x1, y1]`.
    pub(crate) fn footprint(&self) -> [f64; 4] {
        self.positions.iter().fold(
            [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ],
            |b, p| {
                [
                    b[0].min(f64::from(p[0])),
                    b[1].min(f64::from(p[1])),
                    b[2].max(f64::from(p[0])),
                    b[3].max(f64::from(p[1])),
                ]
            },
        )
    }
}

/// What a session's settings are made from: enough to make them again.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Recipe {
    pub(crate) layer_height_mm: f64,
    pub(crate) pixel_pitch_mm: Option<[f64; 2]>,
    /// Saved under the key the first documents used.
    #[serde(rename = "options")]
    pub(crate) settings: SupportSettings,
}

impl Recipe {
    pub(crate) fn rules(&self) -> Rules {
        let pixel = self
            .pixel_pitch_mm
            .map_or(0.035, |[x, y]| x.min(y))
            .max(0.001);
        let mut rules = self.settings.rules(self.layer_height_mm, pixel);
        // No tip thinner than the printer's screen draws (#724).
        if let Some(pitch) = self.pixel_pitch_mm {
            let least = narrowest_tip_mm(pitch);
            for p in &mut rules.profiles {
                p.tip.diameter_mm = p.tip.diameter_mm.max(least);
            }
        }
        rules
    }
}

/// How many pixels across the narrowest tip is (#724): thinner, the screen
/// may not draw it at all.
pub const MIN_TIP_PIXELS: f64 = 3.0;

/// The narrowest tip a screen of `pitch` (X, Y mm) draws whole.
pub fn narrowest_tip_mm(pitch: [f64; 2]) -> f64 {
    MIN_TIP_PIXELS * pitch[0].max(pitch[1])
}

/// The supports of a run, kept for editing.
#[derive(Clone)]
pub struct SupportSession {
    pub(crate) models: Arc<[ModelInput]>,
    pub(crate) recipe: Recipe,
    pub(crate) set: SupportSet,
    /// Per support, the model its tip touches.
    pub(crate) owners: BTreeMap<u32, usize>,
    /// What was done by hand since the run.
    pub(crate) hand: Vec<hand::HandEdit>,
    pub(crate) neighbours: Arc<[ModelInput]>,
    pub(crate) world: Arc<Mutex<Option<Arc<World>>>>,
}

impl std::fmt::Debug for SupportSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SupportSession")
            .field("models", &self.models.len())
            .field("supports", &self.set.supports.len())
            .field("braces", &self.set.braces.len())
            .finish()
    }
}

impl PartialEq for SupportSession {
    fn eq(&self, other: &Self) -> bool {
        self.set == other.set && self.recipe == other.recipe && self.owners == other.owners
    }
}

fn sid(id: u32) -> String {
    id.to_string()
}

fn parse(id: &str) -> Option<u32> {
    id.parse().ok()
}

impl SupportSession {
    /// A session of `models` holding `set`, made as `recipe` says.
    pub(crate) fn new(
        models: Vec<ModelInput>,
        recipe: Recipe,
        set: SupportSet,
        tree: Option<Arc<Tree>>,
    ) -> Self {
        let mut session = SupportSession {
            models: models.into(),
            recipe,
            set,
            owners: BTreeMap::new(),
            hand: Vec::new(),
            neighbours: Arc::from(Vec::new()),
            world: Arc::new(Mutex::new(None)),
        };
        if let Some(tree) = tree {
            let world = World::of(&session.models, Some(tree));
            *session.world.lock().expect("not poisoned") = Some(Arc::new(world));
        }
        session.own_all();
        session
    }

    /// The models in world space, built on first use.
    pub(crate) fn world(&self) -> Arc<World> {
        if let Some(world) = self.world.lock().expect("not poisoned").as_ref() {
            return world.clone();
        }
        // Built outside the lock: building runs on rayon (see `obstacle_of`).
        let world = Arc::new(World::of(&self.models, None));
        let mut slot = self.world.lock().expect("not poisoned");
        slot.get_or_insert(world).clone()
    }

    /// Gives every support without an owner the model its tip, or what it
    /// hangs from, touches.
    pub(crate) fn own_all(&mut self) {
        if self.models.len() <= 1 {
            self.owners = self.set.supports.iter().map(|s| (s.id, 0)).collect();
            return;
        }
        let world = self.world();
        let mut owners = BTreeMap::new();
        for s in &self.set.supports {
            if let Some(&m) = self.owners.get(&s.id) {
                owners.insert(s.id, m);
                continue;
            }
            let at = s
                .contact
                .map(|c| c.at)
                .unwrap_or_else(|| *s.path.last().expect("a path"));
            let m = world
                .tree
                .nearest(at, f64::INFINITY)
                .map_or(0, |n| world.model_of(n.face));
            owners.insert(s.id, m);
        }
        self.owners = owners;
    }

    /// The rules the session's supports are made by.
    pub(crate) fn rules(&self) -> Rules {
        self.recipe.rules()
    }

    /// The set as it stands.
    pub fn set(&self) -> &SupportSet {
        &self.set
    }

    /// The settings the run was made with.
    pub fn options(&self) -> Option<&SupportSettings> {
        Some(&self.recipe.settings)
    }

    /// The session on the raft of `options` (#519): the supports stay where
    /// they are; only the raft under them changes. `None` when it is that
    /// raft already.
    pub fn with_raft_of(&self, options: &SupportSettings) -> Option<Self> {
        let raft = options.raft_model();
        let mut recipe = self.recipe.clone();
        recipe.settings.raft = options.raft;
        recipe.settings.raft_thickness_mm = options.raft_thickness_mm;
        recipe.settings.raft_wall = options.raft_wall;
        recipe.settings.raft_holes_mm = options.raft_holes_mm;
        recipe.settings.raft_pads = options.raft_pads;
        recipe.settings.raft_tabs = options.raft_tabs;
        recipe.settings.one_raft = options.one_raft;
        if raft == self.set.raft && recipe == self.recipe {
            return None;
        }
        let mut out = self.clone();
        let lift = raft.top_mm() - self.set.raft.top_mm();
        out.recipe = recipe;
        out.set.raft = raft;
        // The feet stand on the new raft's top.
        for s in &mut out.set.supports {
            if s.end == End::Plate
                && let Some(last) = s.path.last_mut()
            {
                last[2] += lift;
            }
        }
        Some(out)
    }

    /// Whether anything was done by hand since the run: a run made again
    /// would not keep it.
    pub fn hand_edited(&self) -> bool {
        !self.hand.is_empty()
    }

    /// The spacing of the pillars' grid (#576), `None` without one.
    pub fn grid_mm(&self) -> Option<f64> {
        self.recipe.settings.zone_preset().grid_mm
    }

    /// The size a support added by hand takes when none is asked for.
    pub fn preset_hand_size(&self) -> Option<&str> {
        let zones = self.recipe.settings.preset.as_ref()?;
        let i = zones.rules.default_size_index()?;
        Some(zones.rules.sizes[i].id.as_str())
    }

    pub fn model_count(&self) -> usize {
        self.models.len()
    }

    /// Whether every support stands on model `index`.
    pub fn supports_only_on(&self, index: usize) -> bool {
        self.owners.values().all(|&m| m == index)
    }

    pub fn is_empty(&self) -> bool {
        self.set.supports.is_empty()
    }

    /// How many supports stand on the plate.
    pub fn root_count(&self) -> usize {
        self.set
            .supports
            .iter()
            .filter(|s| s.end == End::Plate)
            .count()
    }

    /// The session with model `index` moved by `delta` (X and Y, mm) and
    /// its supports with it (#119).
    pub fn moved_in_plane(&self, index: usize, delta: [f64; 2]) -> Self {
        self.carried(index, None, 0.0, delta)
    }

    /// The session with model `index` turned by `angle` radians about Z
    /// through the origin, then moved by `delta`, its supports taken along
    /// (#153): `now` is the model as it now stands.
    pub fn turned_in_plane(
        &self,
        index: usize,
        now: ModelInput,
        angle: f64,
        delta: [f64; 2],
    ) -> Self {
        self.carried(index, Some(now), angle, delta)
    }

    fn carried(&self, index: usize, now: Option<ModelInput>, angle: f64, delta: [f64; 2]) -> Self {
        let mut out = self.clone();
        let (s, c) = angle.sin_cos();
        let move_point = |p: &mut P3| {
            let (x, y) = (p[0], p[1]);
            p[0] = c * x - s * y + delta[0];
            p[1] = s * x + c * y + delta[1];
        };
        let turn = |v: &mut P3| {
            let (x, y) = (v[0], v[1]);
            v[0] = c * x - s * y;
            v[1] = s * x + c * y;
        };
        for support in &mut out.set.supports {
            if self.owners.get(&support.id).copied().unwrap_or(0) != index {
                continue;
            }
            for p in &mut support.path {
                move_point(p);
            }
            if let Some(contact) = &mut support.contact {
                move_point(&mut contact.at);
                turn(&mut contact.normal);
            }
            if let End::Model { normal } = &mut support.end {
                turn(normal);
            }
        }
        let mut models: Vec<ModelInput> = self.models.to_vec();
        if let Some(model) = models.get_mut(index) {
            match now {
                Some(now) => *model = now,
                None => {
                    model.offset[0] += delta[0];
                    model.offset[1] += delta[1];
                }
            }
        }
        out.models = models.into();
        out.world = Arc::new(Mutex::new(None));
        for edit in &mut out.hand {
            edit.carry(&move_point, &turn);
        }
        out
    }

    /// The session with model `index` replaced by `now`, its mesh mended by
    /// Repair (#477): every support stays. `None` when a tip of it is now
    /// further than `tolerance_mm` from the model.
    pub fn rebased(&self, index: usize, now: ModelInput, tolerance_mm: f64) -> Option<Self> {
        let mut models: Vec<ModelInput> = self.models.to_vec();
        *models.get_mut(index)? = now;
        let world = World::of(&models, None);
        for s in &self.set.supports {
            if self.owners.get(&s.id).copied().unwrap_or(0) != index {
                continue;
            }
            if let Some(c) = s.contact
                && world.tree.nearest(c.at, tolerance_mm).is_none()
            {
                return None;
            }
        }
        let mut out = self.clone();
        out.models = models.into();
        out.world = Arc::new(Mutex::new(Some(Arc::new(world))));
        Some(out)
    }

    /// One session per model, each holding its model's supports (#197).
    pub fn split_by_model(&self) -> Vec<Self> {
        (0..self.models.len())
            .map(|m| {
                let mut set = self.set.clone();
                set.supports
                    .retain(|s| self.owners.get(&s.id).copied().unwrap_or(0) == m);
                let kept: std::collections::BTreeSet<u32> =
                    set.supports.iter().map(|s| s.id).collect();
                // A brace to another model's support stays with its `a` end,
                // its other end a point.
                let whole = &self.set;
                set.braces = whole
                    .braces
                    .iter()
                    .filter(|b| kept.contains(&b.a))
                    .filter_map(|b| {
                        let mut b = *b;
                        if !kept.contains(&b.b) && b.b_point.is_none() {
                            b.b_point = Some(whole.get(b.b)?.point_at(b.b_at));
                        }
                        Some(b)
                    })
                    .collect();
                let mut one = SupportSession::new(
                    vec![self.models[m].clone()],
                    self.recipe.clone(),
                    set,
                    None,
                );
                one.hand = self.hand.clone();
                one
            })
            .collect()
    }

    /// How far `point` is from the model surface an Add click there holds;
    /// `None` beyond reach.
    pub fn add_distance(&self, point: [f64; 3]) -> Option<f64> {
        self.world()
            .tree
            .nearest(point, CLICK_REACH_MM)
            .map(|n| n.distance)
    }

    /// How far `point` is from the support a Remove click there takes;
    /// `None` beyond reach.
    pub fn remove_distance(&self, point: [f64; 3]) -> Option<f64> {
        self.support_nearest(point, CLICK_REACH_MM)
            .map(|(d, _)| d)
            .into_iter()
            .chain(self.set.braces.iter().filter_map(|b| {
                let (x, y) = self.set.brace_ends(b)?;
                Some(line_distance(&[x, y], point))
            }))
            .filter(|d| *d <= CLICK_REACH_MM)
            .min_by(f64::total_cmp)
    }

    /// Lets go of the models in world space and their tree (#269).
    pub fn put_down(&self) {
        *self.world.lock().expect("not poisoned") = None;
    }

    /// Whether the session holds its models' tree.
    pub fn holds_edit_caches(&self) -> bool {
        self.world.lock().expect("not poisoned").is_some()
    }

    /// Builds the models' tree now.
    pub fn warm(&self) {
        let _ = self.world();
    }

    /// The same as [`Self::warm`]: nothing else is kept for removals.
    pub fn warm_removal(&self) {}

    /// What the session holds on the heap that copies may share, as
    /// (part, address, bytes).
    pub fn memory_parts(&self) -> Vec<(&'static str, usize, usize)> {
        let mut out: Vec<(&'static str, usize, usize)> = self
            .models
            .iter()
            .map(|m| {
                (
                    "model",
                    Arc::as_ptr(&m.geometry) as usize,
                    m.geometry.positions.len() * 12 + m.geometry.triangles.len() * 12,
                )
            })
            .collect();
        if let Some(world) = self.world.lock().expect("not poisoned").as_ref() {
            out.push((
                "tree",
                Arc::as_ptr(&world.tree) as usize,
                world.tree.heap_bytes(),
            ));
        }
        out
    }

    /// Sets the models standing near this session's (#725).
    pub fn set_neighbours(&mut self, others: &[ModelInput]) {
        self.neighbours = others.to_vec().into();
    }

    /// This session with `others` as its neighbours; `None` when they are
    /// the ones it has.
    pub fn with_neighbours(&self, others: &[ModelInput]) -> Option<SupportSession> {
        let same = others.len() == self.neighbours.len()
            && others.iter().zip(self.neighbours.iter()).all(|(a, b)| {
                Arc::ptr_eq(&a.geometry, &b.geometry) && a.turn == b.turn && a.offset == b.offset
            });
        if same {
            return None;
        }
        let mut out = self.clone();
        out.set_neighbours(others);
        Some(out)
    }

    pub fn neighbour_count(&self) -> usize {
        self.neighbours.len()
    }

    /// The neighbours standing near enough to matter: within a support's
    /// reach of the set's models.
    pub(crate) fn obstacles(&self) -> Vec<crate::route::Obstacle> {
        if self.neighbours.is_empty() {
            return Vec::new();
        }
        let reach = crate::route::NEIGHBOUR_REACH_MM;
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for m in self.models.iter() {
            let [a, b] = m.bounds();
            for k in 0..3 {
                lo[k] = lo[k].min(a[k]);
                hi[k] = hi[k].max(b[k]);
            }
        }
        self.neighbours
            .iter()
            .filter(|n| {
                let [a, b] = n.bounds();
                (0..2).all(|k| a[k] <= hi[k] + reach && b[k] >= lo[k] - reach) && a[2] <= hi[2]
            })
            .map(obstacle_of)
            .collect()
    }

    /// The supports too near a neighbour: a point of their line within their
    /// radius and [`crate::route::NEIGHBOUR_CLEARANCE_MM`] of one.
    pub(crate) fn crowding(&self, obstacles: &[crate::route::Obstacle]) -> Vec<u32> {
        if obstacles.is_empty() {
            return Vec::new();
        }
        self.set
            .supports
            .iter()
            .filter(|s| {
                let r = s.profile.shaft_mm / 2.0 + crate::route::NEIGHBOUR_CLEARANCE_MM;
                let line = line_of(s);
                line.windows(2).any(|w| {
                    let len = distance(w[0], w[1]);
                    let n = ((len / 0.25).ceil() as usize).max(1);
                    (0..=n).any(|i| {
                        let t = i as f64 / n as f64;
                        let p = [0, 1, 2].map(|k| w[0][k] + (w[1][k] - w[0][k]) * t);
                        obstacles.iter().any(|o| o.near(p, r))
                    })
                })
            })
            .map(|s| s.id)
            .collect()
    }

    /// The set kept clear of its neighbours (#725): the supports too near
    /// one, and what hangs from them, are taken off and their tips placed
    /// again round it. `None` when none is too near.
    pub(crate) fn settled(&self) -> Option<(Self, Settled)> {
        let obstacles = self.obstacles();
        let crowded = self.crowding(&obstacles);
        if crowded.is_empty() {
            return None;
        }
        let mut out = self.clone();
        let mut all = crowded.clone();
        let mut k = 0;
        while k < all.len() {
            for m in out.set.carried_by(all[k]) {
                if !all.contains(&m) {
                    all.push(m);
                }
            }
            k += 1;
        }
        let contacts: Vec<(crate::model::Contact, crate::model::Profile)> = all
            .iter()
            .filter_map(|id| {
                let s = out.set.get(*id)?;
                Some((s.contact?, s.profile))
            })
            .collect();
        let before = out.set.supports.len();
        out.set.supports.retain(|s| !all.contains(&s.id));
        out.set
            .braces
            .retain(|b| !all.contains(&b.a) && !all.contains(&b.b));
        let taken = before - out.set.supports.len();
        let world = out.world();
        let rules = out.rules();
        let mut placed = 0;
        let mut lost = 0;
        // Highest first, as a run places them.
        let mut contacts = contacts;
        contacts.sort_by(|a, b| b.0.at[2].total_cmp(&a.0.at[2]));
        for (contact, profile) in contacts {
            let mut router =
                crate::route::Router::new(&world.tree, &rules, world.footprint(), &out.set)
                    .with_obstacles(obstacles.clone());
            match router.place(&out.set, &contact, &profile, crate::route::Mode::Auto) {
                Ok(support) => {
                    out.add_routed(support);
                    placed += 1;
                }
                Err(_) => lost += 1,
            }
        }
        Some((
            out,
            Settled {
                crowded: crowded.len(),
                taken,
                placed,
                lost,
            },
        ))
    }

    /// Every support's tip on the model, with its id.
    pub fn tips(&self) -> Vec<(String, [f64; 3])> {
        self.set
            .supports
            .iter()
            .filter_map(|s| s.contact.map(|c| (sid(s.id), c.at)))
            .collect()
    }

    /// Every tip with the outward normal of the surface it touches.
    pub fn tip_contacts(&self) -> Vec<([f64; 3], [f64; 3])> {
        self.set
            .supports
            .iter()
            .filter_map(|s| s.contact.map(|c| (c.at, c.normal)))
            .collect()
    }

    /// Every support with its id and the line it runs along, from its tip
    /// down.
    pub fn support_paths(&self) -> Vec<(String, Vec<[f64; 3]>)> {
        self.set
            .supports
            .iter()
            .map(|s| (sid(s.id), line_of(s)))
            .collect()
    }

    /// Every brace with its id and its two ends.
    pub fn brace_paths(&self) -> Vec<(String, Vec<[f64; 3]>)> {
        self.set
            .braces
            .iter()
            .filter_map(|b| {
                // A brace across to another model's support ends at a point.
                let (a, c) = self.set.brace_ends(b)?;
                Some((format!("b{}", b.id), vec![a, c]))
            })
            .collect()
    }

    /// The support whose tip is nearest `point`, within `reach_mm`.
    pub fn tip_near(&self, point: [f64; 3], reach_mm: f64) -> Option<String> {
        self.set
            .supports
            .iter()
            .filter_map(|s| s.contact.map(|c| (distance(c.at, point), s.id)))
            .filter(|(d, _)| *d <= reach_mm)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| sid(id))
    }

    /// The support whose line passes nearest `point`, and how near.
    fn support_nearest(&self, point: P3, reach: f64) -> Option<(f64, u32)> {
        self.set
            .supports
            .iter()
            .map(|s| (line_distance(&line_of(s), point), s.id))
            .filter(|(d, _)| *d <= reach)
            .min_by(|a, b| a.0.total_cmp(&b.0))
    }

    /// The support nearest `point`, within `reach_mm`: what Select takes.
    pub fn support_near(&self, point: [f64; 3], reach_mm: f64) -> Option<String> {
        self.support_nearest(point, reach_mm).map(|(_, id)| sid(id))
    }

    /// The support whose own shaft passes nearest `point`, within
    /// `reach_mm` of its axis (#377).
    pub fn shaft_near(&self, point: [f64; 3], reach_mm: f64) -> Option<String> {
        self.shaft_nearest(point, reach_mm).map(|(_, id)| id)
    }

    /// [`Self::shaft_near`], with how far its axis passes from `point`.
    pub fn shaft_nearest(&self, point: [f64; 3], reach_mm: f64) -> Option<(f64, String)> {
        self.set
            .supports
            .iter()
            .map(|s| (line_distance(&line_of(s), point), s.id))
            .filter(|(d, _)| *d <= reach_mm)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(d, id)| (d, sid(id)))
    }

    /// Whether others hang from support `id`.
    pub fn carries_others(&self, id: &str) -> bool {
        parse(id).is_some_and(|id| !self.set.carried_by(id).is_empty())
    }

    /// Where support `id` touches the model.
    pub fn tip_point(&self, id: &str) -> Option<[f64; 3]> {
        self.support(id)?.contact.map(|c| c.at)
    }

    pub(crate) fn support(&self, id: &str) -> Option<&Support> {
        self.set.get(parse(id)?)
    }

    /// The numbers support `id` is drawn with.
    pub fn shape_of(&self, id: &str) -> Option<SupportSize> {
        let s = self.support(id)?;
        let name = self
            .recipe
            .settings
            .preset
            .as_ref()
            .and_then(|z| {
                z.rules
                    .sizes
                    .iter()
                    .find(|size| crate::settings::profile_of(size) == s.profile)
                    .map(|size| size.id.clone())
            })
            .unwrap_or_default();
        Some(crate::settings::size_of(&s.profile, &name))
    }

    /// The contact diameter of a tip added without a size: its preset's.
    pub fn tip_diameter_mm(&self) -> f64 {
        let rules = self.rules();
        let i = rules
            .overhang
            .map(|z| z.profile)
            .or_else(|| rules.island_bands.first().map(|b| b.profile))
            .unwrap_or(0);
        rules.profiles[i.min(rules.profiles.len() - 1)]
            .tip
            .diameter_mm
    }

    /// How high the raft and the feet on it reach over the plate, mm: what
    /// the view from under the plate hides (#481).
    pub fn raft_top_mm(&self) -> f64 {
        let top = self.set.raft.top_mm();
        self.set
            .supports
            .iter()
            .filter(|s| s.end == End::Plate)
            .map(|s| top + s.profile.base_thickness_mm + s.profile.join_cone_mm)
            .fold(top, f64::max)
    }

    /// Whether the set stands on one raft for all (#556).
    pub fn stands_on_one_raft(&self) -> bool {
        self.recipe.settings.one_raft
    }

    /// Where the roots stand, moved by `motion`, and how wide: what one
    /// raft for all is drawn under.
    pub fn raft_roots(&self, motion: &sc_mesh_core::transform::AffineTransform3D) -> Vec<RaftRoot> {
        crate::raft::roots([&self.set])
            .into_iter()
            .map(|r| {
                let (m, t) = (motion.linear(), motion.translation());
                let p = [
                    m[0][0] * r.at[0] + m[0][1] * r.at[1] + t[0],
                    m[1][0] * r.at[0] + m[1][1] * r.at[1] + t[1],
                ];
                RaftRoot {
                    x: p[0],
                    y: p[1],
                    r: r.radius,
                }
            })
            .collect()
    }

    /// The raft one raft for all is drawn as.
    pub fn raft(&self) -> crate::model::Raft {
        self.recipe.settings.raft_model()
    }

    /// The supports and their raft as one mesh, as a run hands them back;
    /// `None` when nothing is left.
    pub fn mesh(&self) -> Result<Option<IndexedMesh>, EditError> {
        Ok(self.drawn()?.0)
    }

    /// [`Self::mesh`] without supports `ids` (#728); their feet stay.
    pub fn mesh_without(&self, ids: &[String]) -> Result<Option<IndexedMesh>, EditError> {
        let hidden: Vec<u32> = ids.iter().filter_map(|i| parse(i)).collect();
        let mut builder = Builder::default();
        for s in &self.set.supports {
            if !hidden.contains(&s.id) {
                builder.append(crate::mesh::support(s, self.set.raft.top_mm()));
            }
        }
        for b in &self.set.braces {
            if hidden.contains(&b.a) || hidden.contains(&b.b) {
                continue;
            }
            if let Some((p, q)) = self.set.brace_ends(b) {
                builder.rod(p, q, b.diameter_mm / 2.0);
            }
        }
        if !self.stands_on_one_raft() {
            builder.append(crate::raft::raft(
                &self.set.raft,
                &crate::raft::roots([&self.set]),
            ));
        }
        Ok(named(builder))
    }

    /// [`Self::mesh`], and whether its raft had to be drawn without its
    /// clearance round the models (#467): never.
    pub fn drawn(&self) -> Result<(Option<IndexedMesh>, bool), EditError> {
        let mut builder = self.set.supports_mesh();
        if !self.stands_on_one_raft() {
            builder.append(crate::raft::raft(
                &self.set.raft,
                &crate::raft::roots([&self.set]),
            ));
        }
        Ok((named(builder), false))
    }

    /// The supports `ids` alone, drawn (#377): each one's shaft, tip and
    /// foot, without what hangs from it.
    pub fn own_drawing_of(&self, ids: &[String]) -> Result<IndexedMesh, EditError> {
        self.drawing(ids, false, true)
    }

    /// [`Self::own_drawing_of`] without the feet that stand in the raft.
    pub fn own_drawing_without_feet(&self, ids: &[String]) -> Result<IndexedMesh, EditError> {
        self.drawing(
            ids,
            false,
            self.set.raft.kind == crate::model::RaftKind::Off,
        )
    }

    /// The supports `ids` with what hangs from them.
    pub fn drawing_of(&self, ids: &[String]) -> Result<IndexedMesh, EditError> {
        self.drawing(ids, true, true)
    }

    fn drawing(&self, ids: &[String], hangers: bool, feet: bool) -> Result<IndexedMesh, EditError> {
        let mut wanted: Vec<u32> = ids.iter().filter_map(|i| parse(i)).collect();
        if hangers {
            let mut k = 0;
            while k < wanted.len() {
                let more = self.set.carried_by(wanted[k]);
                for m in more {
                    if !wanted.contains(&m) {
                        wanted.push(m);
                    }
                }
                k += 1;
            }
        }
        let mut builder = Builder::default();
        for id in wanted {
            let Some(s) = self.set.get(id) else { continue };
            if feet {
                builder.append(crate::mesh::support(s, self.set.raft.top_mm()));
            } else {
                let mut bare = s.clone();
                if bare.end == End::Plate {
                    bare.end = End::Hung { from: u32::MAX };
                }
                builder.append(crate::mesh::support(&bare, self.set.raft.top_mm()));
            }
        }
        named(builder).ok_or(EditError::NothingThere)
    }

    /// How far each tip goes past the surface it touches, and whether its
    /// end lies inside the model.
    pub fn tip_depths(&self) -> Vec<(f64, bool)> {
        let world = self.world();
        self.set
            .supports
            .iter()
            .filter_map(|s| {
                let c = s.contact?;
                let sunk = s.profile.tip.diameter_mm / 2.0 + s.profile.penetration_mm;
                let n = crate::vec3::unit(c.normal).unwrap_or([0.0, 0.0, -1.0]);
                let end = crate::vec3::sub(c.at, crate::vec3::scale(n, sunk));
                Some((sunk, world.tree.inside(end)))
            })
            .collect()
    }
}

/// Where a root stands on one raft for all, and how wide it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaftRoot {
    pub x: f64,
    pub y: f64,
    pub r: f64,
}

/// A support's line from its tip down.
pub(crate) fn line_of(s: &Support) -> Vec<P3> {
    let mut line = Vec::with_capacity(s.path.len() + 1);
    if let Some(c) = s.contact {
        line.push(c.at);
    }
    line.extend_from_slice(&s.path);
    line
}

/// How far `p` is from the line `line`.
pub(crate) fn line_distance(line: &[P3], p: P3) -> f64 {
    if line.len() == 1 {
        return distance(line[0], p);
    }
    line.windows(2)
        .map(|w| crate::route::segment_distance(w[0], w[1], p, p))
        .fold(f64::INFINITY, f64::min)
}

/// `builder` as a scene's support mesh; `None` with nothing in it.
pub(crate) fn named(builder: Builder) -> Option<IndexedMesh> {
    if builder.faces.is_empty() {
        return None;
    }
    let vertices: Vec<Vertex> = builder
        .vertices
        .iter()
        .map(|v| {
            let p = v.coords();
            // A rounding error under the plate is on it.
            let z = if p[2] < 0.0 && p[2] > -1e-4 {
                0.0
            } else {
                p[2]
            };
            Vertex::new([p[0], p[1], z])
        })
        .collect();
    let faces = builder.faces;
    Some(IndexedMesh::new(
        Some(MeshMetadata {
            name: Some(SUPPORT_MESH_NAME.to_owned()),
            role: Some(MeshRole::Supports),
            ..Default::default()
        }),
        vertices,
        faces,
    ))
}
