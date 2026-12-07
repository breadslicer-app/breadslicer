// Derived in part from DragonFruit (Open Resin Alliance and contributors,
// AGPL-3.0-or-later, https://github.com/Open-Resin-Alliance/DragonFruit). See this
// crate's NOTICE.

//! A support session as data (#145): what a project file keeps of the
//! supports instead of their mesh, and the session rebuilt from it.
//!
//! The document holds the support state (its own serde shape), the
//! recipe of the pipeline settings, the session's id counter, and a
//! fingerprint of each model it was made on. The models themselves are the
//! scene's: on reopening, [`SupportSession::from_document`] bakes them from
//! the scene again and refuses when they are not there, so the supports are
//! never redrawn against geometry they were not made for.
//!
//! Since #197 a document holds one model's supports, and the scene's other
//! models are no business of it: each saved model is looked for among the
//! scene's by its fingerprint. A version 1 document holds every model's
//! supports in one set; [`SupportSession::restore_sets_into`] splits it
//! into one set per model.

use std::fmt;
use std::sync::Arc;

use bread_support_geom::geom::Vec3;
use bread_support_model::types::SupportState;
use bread_support_pipeline::ModelInput;
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_scene::{LeafPayload, NodeId, NodeKind, Scene};
use serde::{Deserialize, Serialize};

use crate::hand_log::HandLog;
use crate::{SettingsRecipe, SupportSession, scene_model_leaves, scene_models};

/// The generator name a project file stores these documents under.
pub const SUPPORT_GENERATOR: &str = "breadslicer";

/// Whether a project file's support document is this generator's: its name,
/// or the one projects saved before 2026-11-21 carry.
pub fn is_support_generator(name: &str) -> bool {
    name == SUPPORT_GENERATOR || name == "df"
}

/// The document version this build writes; it reads every version up to it.
/// Version 2 (#197): one model's supports per document. Version 3 (#687):
/// the support records hold only what the supports are; what earlier
/// versions also held (interface state, per-support settings codes) is
/// skipped when they are read.
pub const SUPPORT_DOCUMENT_VERSION: u32 = 3;

/// How far a model's bounds may drift through a save and reopen, in mm.
const BOUNDS_TOLERANCE_MM: f32 = 1e-3;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    recipe: SettingsRecipe,
    id_prefix: String,
    next_id: u64,
    /// Whether supports were added or removed by hand. Documents written
    /// before #3 leave it out and tell only additions, by their ids.
    #[serde(default)]
    hand_edited: Option<bool>,
    /// The hand edits as places on the model (#408). Documents written
    /// before it leave it out, as do sets with no hand edits.
    #[serde(default)]
    hand_log: Option<HandLog>,
    models: Vec<ModelPrint>,
    /// The model as the supports were made on it (#801): documents written
    /// before it leave it out.
    #[serde(default)]
    model_stamp: Option<ModelStamp>,
    state: SupportState,
}

/// What a support document remembers of its model as the supports were made
/// on it (#801): another program may repair the model's mesh or move it
/// before the file comes back, and the supports must not be taken for ones
/// still standing on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStamp {
    /// The SHA-384 of the model mesh's geometry, the one a `.bread` names
    /// surface paint by, in hex.
    pub fingerprint: String,
    /// The model leaf's world transform: the row-major 3×3 linear part, then
    /// the translation.
    pub world: [f64; 12],
}

impl ModelStamp {
    /// The stamp of a model showing `mesh`, standing at `world`.
    pub fn of(mesh: &IndexedMesh, world: &Transform3D) -> Self {
        Self::from_parts(Self::fingerprint_of(mesh), world)
    }

    /// The fingerprint a stamp keeps of `mesh`.
    pub fn fingerprint_of(mesh: &IndexedMesh) -> String {
        mesh.geometry_fingerprint()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// The stamp of a model whose mesh has `fingerprint`
    /// ([`Self::fingerprint_of`]), standing at `world`.
    pub fn from_parts(fingerprint: String, world: &Transform3D) -> Self {
        let affine = match world {
            Transform3D::Identity => AffineTransform3D::identity(),
            Transform3D::Affine(a) => *a,
        };
        let l = affine.linear();
        let t = affine.translation();
        ModelStamp {
            fingerprint,
            world: [
                l[0][0], l[0][1], l[0][2], l[1][0], l[1][1], l[1][2], l[2][0], l[2][1], l[2][2],
                t[0], t[1], t[2],
            ],
        }
    }

    /// The world transform the stamp keeps.
    pub fn world(&self) -> Transform3D {
        let w = &self.world;
        Transform3D::Affine(AffineTransform3D::from_linear_and_translation(
            [[w[0], w[1], w[2]], [w[3], w[4], w[5]], [w[6], w[7], w[8]]],
            [w[9], w[10], w[11]],
        ))
    }
}

/// How the model of a reopened set differs from the one its supports were
/// made on (#801), when another program changed it in between.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelChanged {
    /// Its mesh is another one: a repair, say.
    pub mesh: bool,
    /// Where it stood when the supports were made, when it stands otherwise
    /// now in a way that its supports cannot follow (lifted, tilted,
    /// scaled). A move on the plate, which they follow, is not one.
    pub world: Option<Transform3D>,
}

/// The move on the plate that takes a model standing at `from` to `to`: a
/// turn of the angle about the Z axis through the origin, then a shift along
/// X and Y. `None` when the model went otherwise.
fn plane_move(from: &Transform3D, to: &Transform3D) -> Option<(f64, [f64; 2])> {
    let delta = to.compose(&from.inverse().ok()?);
    let (l, t) = match delta {
        Transform3D::Identity => return Some((0.0, [0.0, 0.0])),
        Transform3D::Affine(a) => (*a.linear(), *a.translation()),
    };
    let (c, s) = (l[0][0], l[1][0]);
    let about_z = (l[1][1] - c).abs() <= 1e-9
        && (l[0][1] + s).abs() <= 1e-9
        && (l[2][2] - 1.0).abs() <= 1e-9
        && [l[0][2], l[1][2], l[2][0], l[2][1]]
            .iter()
            .all(|v| v.abs() <= 1e-9)
        && (c * c + s * s - 1.0).abs() <= 1e-9;
    (about_z && t[2].abs() <= SAME_MM).then(|| (s.atan2(c), [t[0], t[1]]))
}

/// A session's [`Document`] as it is written, borrowing what the session
/// holds instead of copying its state.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DocumentView<'a> {
    recipe: &'a SettingsRecipe,
    id_prefix: &'a str,
    next_id: u64,
    hand_edited: bool,
    #[serde(skip_serializing_if = "no_hand_log")]
    hand_log: &'a HandLog,
    models: Vec<ModelPrint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_stamp: Option<&'a ModelStamp>,
    state: &'a SupportState,
}

/// Whether a document leaves the hand log out: it says nothing.
fn no_hand_log(log: &&HandLog) -> bool {
    log.is_empty()
}

/// What tells a model apart: its id in the state, its size and its world
/// bounds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelPrint {
    id: String,
    vertices: usize,
    triangles: usize,
    min: [f32; 3],
    max: [f32; 3],
}

impl ModelPrint {
    pub(crate) fn of(model: &ModelInput) -> Self {
        let position = model.geometry.position.as_deref().unwrap_or_default();
        let (min, max) = model_world_bounds(model);
        ModelPrint {
            id: model.id.clone(),
            vertices: position.len() / 3,
            triangles: model.geometry.index.as_ref().map_or(0, |i| i.len() / 3),
            min,
            max,
        }
    }
}

/// A model's world bounds: its geometry re-centred on its box and placed by
/// its transform, as the pipeline places it.
pub(crate) fn model_world_bounds(model: &ModelInput) -> ([f32; 3], [f32; 3]) {
    let position = model.geometry.position.as_deref().unwrap_or_default();
    {
        // Its world bounds: the geometry re-centred on its box and placed by
        // the model's transform, as the pipeline places it. A model shared
        // by copies carries its turn there (#561), and one moved in the
        // session (#119) its move.
        let c = bread_support_pipeline::bounding_box_center(&model.geometry);
        let m = bread_support_pipeline::model_matrix(&model.transform);
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for v in position.as_chunks::<3>().0 {
            let w = Vec3::new(
                f64::from(v[0]) - c.x,
                f64::from(v[1]) - c.y,
                f64::from(v[2]) - c.z,
            )
            .apply_matrix4(&m);
            for (k, x) in [w.x, w.y, w.z].into_iter().enumerate() {
                min[k] = min[k].min(x);
                max[k] = max[k].max(x);
            }
        }
        (min.map(|v| v as f32), max.map(|v| v as f32))
    }
}

impl ModelPrint {
    /// The same model, whatever its id.
    fn matches(&self, other: &ModelPrint) -> bool {
        let near =
            |a: [f32; 3], b: [f32; 3]| (0..3).all(|k| (a[k] - b[k]).abs() <= BOUNDS_TOLERANCE_MM);
        self.vertices == other.vertices
            && self.triangles == other.triangles
            && near(self.min, other.min)
            && near(self.max, other.max)
    }
}

/// Why a session could not be rebuilt from its document.
#[derive(Debug)]
pub enum RestoreError {
    /// The document was written by a newer build.
    NewerVersion(u32),
    /// The document is not one this build can read.
    Malformed(String),
    /// The scene's models could not be baked.
    Scene(String),
    /// The scene's models are not the ones the supports were made on.
    ModelsChanged,
    /// The supports could not be drawn, or nothing is left of them.
    Mesh(String),
    /// The leaf that shows the supports is not a mesh leaf of the scene.
    Leaf(String),
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NewerVersion(v) => {
                write!(
                    f,
                    "the supports were saved by a newer Breadslicer (version {v})"
                )
            }
            Self::Malformed(why) => write!(f, "the support data is unreadable ({why})"),
            Self::Scene(why) => write!(f, "the models could not be prepared ({why})"),
            Self::ModelsChanged => {
                f.write_str("the models are not the ones the supports were made on")
            }
            Self::Mesh(why) => write!(f, "the supports could not be drawn ({why})"),
            Self::Leaf(why) => write!(f, "the supports have no place in the scene ({why})"),
        }
    }
}

impl std::error::Error for RestoreError {}

/// Where each saved model stands among `models`, each matched by its
/// fingerprint to a model of its own; `None` when one is not there.
fn match_models(saved: &[ModelPrint], models: &[ModelInput]) -> Option<Vec<usize>> {
    let prints: Vec<ModelPrint> = models.iter().map(ModelPrint::of).collect();
    let mut taken = vec![false; prints.len()];
    saved
        .iter()
        .map(|saved| {
            let i = (0..prints.len()).find(|&i| !taken[i] && prints[i].matches(saved))?;
            taken[i] = true;
            Some(i)
        })
        .collect()
}

/// One model's supports rebuilt from a document, drawn into the scene.
#[derive(Debug)]
pub struct RestoredSet {
    /// The leaf that shows them.
    pub leaf: NodeId,
    /// The model they stand on.
    pub model: NodeId,
    pub session: SupportSession,
    /// Set when another program changed the model after the supports were
    /// made (#801), so that they stand where they stood then: they are to
    /// be made again, or kept once every tip still touches the model.
    pub changed: Option<ModelChanged>,
}

impl SupportSession {
    /// Whether the models this session was made on are all still in
    /// `scene` (its support meshes left out), as they were: the check a
    /// reopened document has to pass, so a session that fits can be saved as
    /// data even after edits that left its models alone. Other models in the
    /// scene do not matter.
    pub fn fits_models_of(&self, scene: &Scene) -> bool {
        let Ok(models) = scene_models(scene) else {
            return false;
        };
        match_models(&self.model_prints(), &models).is_some()
    }

    /// The session as a document of [`SUPPORT_DOCUMENT_VERSION`], or
    /// `None` when it cannot be kept as data: its run was given its settings
    /// outright, so there is no recipe to make them again.
    pub fn to_document(&self) -> Option<Vec<u8>> {
        self.to_document_stamped(None)
    }

    /// [`Self::to_document`], remembering the model as the supports were
    /// made on it (#801), so a file another program changed in between is
    /// told apart on reopening.
    pub fn to_document_stamped(&self, stamp: Option<&ModelStamp>) -> Option<Vec<u8>> {
        let mut view = self.document_view()?;
        view.model_stamp = stamp;
        serde_json::to_vec(&view).ok()
    }

    /// What [`Self::to_document`] writes, or `None` when it writes nothing.
    fn document_view(&self) -> Option<DocumentView<'_>> {
        let (_, recipe, id_prefix, next_id) = self.parts();
        Some(DocumentView {
            recipe: recipe?,
            id_prefix,
            next_id,
            hand_edited: self.hand_edited(),
            hand_log: self.hand_log(),
            models: self.model_prints(),
            model_stamp: None,
            state: self.state(),
        })
    }

    /// Whether `other` keeps the same supports as this session, made the
    /// same way on the same models (#287, #304): their documents match but
    /// for the ids, which each run names under a prefix of its own. A
    /// session that cannot be kept as data matches none.
    ///
    /// The verdict is the one comparing the two documents would give once
    /// `other`'s id prefix reads as this one's, without writing them out.
    pub fn same_supports_as(&self, other: &SupportSession) -> bool {
        let (Some(kept), Some(fresh)) = (self.document_view(), other.document_view()) else {
            return false;
        };
        if kept.id_prefix.is_empty() || fresh.id_prefix.is_empty() {
            return false;
        }
        crate::compare::same_except_prefix(&kept, kept.id_prefix, &fresh, fresh.id_prefix)
    }

    /// Rebuilds a session from a document of `version`, on the models of
    /// `scene` (its support meshes left out, as a run leaves them out). The
    /// models the session was saved with must be in the scene; others may
    /// be there too.
    pub fn from_document(scene: &Scene, version: u32, bytes: &[u8]) -> Result<Self, RestoreError> {
        Self::from_document_on_leaves(scene, None, version, bytes).map(|(session, _, _)| session)
    }

    /// [`Self::from_document`], with the leaf of each of the session's
    /// models, in its order, and how its model changed since the supports
    /// were made on it, when another program changed it (#801).
    ///
    /// With `only` a single leaf, the model the file names, and a document
    /// that stamped its model, the model is that leaf whatever it looks like
    /// now: a model moved on the plate takes its supports along, and one
    /// changed otherwise comes back with its supports as they stood and says
    /// so. Without a stamp, the model has to be the one it was.
    fn from_document_on_leaves(
        scene: &Scene,
        only: Option<&[NodeId]>,
        version: u32,
        bytes: &[u8],
    ) -> Result<(Self, Vec<NodeId>, Option<ModelChanged>), RestoreError> {
        if version > SUPPORT_DOCUMENT_VERSION {
            return Err(RestoreError::NewerVersion(version));
        }
        let document: Document =
            serde_json::from_slice(bytes).map_err(|e| RestoreError::Malformed(e.to_string()))?;
        let leaves =
            scene_model_leaves(scene, only).map_err(|e| RestoreError::Scene(e.to_string()))?;
        let scene_models: Vec<ModelInput> = leaves.iter().map(|(_, m)| m.clone()).collect();
        let stamped = match (&document.model_stamp, only, &document.models[..]) {
            (Some(stamp), Some(&[model]), [_]) if scene_models.len() == 1 => {
                Some((stamp.clone(), model))
            }
            _ => None,
        };
        // The move on the plate to take the supports along, and how else the
        // model changed.
        let mut motion = None;
        let mut changed = None;
        let picks = match stamped {
            Some((stamp, model)) => {
                let now = model_stamp_in(scene, model)?;
                let mesh = now.fingerprint != stamp.fingerprint;
                let (from, to) = (stamp.world(), now.world());
                let world = if same_transform(&from, &to) {
                    None
                } else if let Some(along) = plane_move(&from, &to) {
                    motion = Some(along);
                    None
                } else {
                    Some(from)
                };
                if mesh || world.is_some() {
                    changed = Some(ModelChanged { mesh, world });
                }
                vec![0]
            }
            None => {
                match_models(&document.models, &scene_models).ok_or(RestoreError::ModelsChanged)?
            }
        };
        let mut models = Vec::with_capacity(picks.len());
        let mut ids = Vec::with_capacity(picks.len());
        for (pick, saved) in picks.into_iter().zip(&document.models) {
            let (leaf, mut model) = leaves[pick].clone();
            // The state names the models by the ids they had when it was
            // made; a reopened scene numbers its nodes afresh.
            model.id.clone_from(&saved.id);
            models.push(model);
            ids.push(leaf);
        }
        let settings = document.recipe.settings();
        let hand_edited = document
            .hand_edited
            .unwrap_or(document.next_id > crate::session::HAND_IDS_FROM);
        // A set an older build saved with hand edits recorded none of them.
        let hand_log = document.hand_log.unwrap_or(HandLog {
            unrecorded: hand_edited,
            ..HandLog::default()
        });
        let now = models.first().cloned();
        let mut session = SupportSession::restored(
            models,
            settings,
            Some(document.recipe),
            document.state,
            document.id_prefix,
            document.next_id,
            hand_edited,
            hand_log,
        );
        // Moved on the plate since (#801, bread-format#203): the supports,
        // standing where they were made, go along as they do in a move here.
        if let (Some((angle, delta)), Some(now)) = (motion, now) {
            session = session.turned_in_plane(0, now, angle, delta);
        }
        Ok((session, ids, changed))
    }

    /// Rebuilds the supports of a document, as [`Self::from_document`], one
    /// set per model: the first drawn into `leaf`, the scene leaf the file
    /// shows them in (stored with an empty mesh), whichever way the leaf
    /// holds its mesh; the others, from a version 1 document that held every
    /// model's supports, into new root leaves like it. A model the document
    /// placed nothing on gets no set. On error the scene is unchanged.
    ///
    /// With `model`, the leaf the file names as the one the supports stand
    /// on, the document's model is that leaf: its fingerprint only checks
    /// that the model has not changed since.
    pub fn restore_sets_into(
        scene: &mut Scene,
        leaf: NodeId,
        model: Option<NodeId>,
        version: u32,
        bytes: &[u8],
    ) -> Result<Vec<RestoredSet>, RestoreError> {
        Self::restore_sets_sharing(scene, leaf, model, version, bytes, &mut Drawings::default())
    }

    /// [`Self::restore_sets_into`], over the documents of one file in turn
    /// with the same `drawings` (#561): a set that is another one's carried
    /// onto a copy of its model, its leaf placed by that move, shows that
    /// set's mesh instead of a drawing of its own, as it did when saved.
    pub fn restore_sets_sharing(
        scene: &mut Scene,
        leaf: NodeId,
        model: Option<NodeId>,
        version: u32,
        bytes: &[u8],
        drawings: &mut Drawings,
    ) -> Result<Vec<RestoredSet>, RestoreError> {
        let only = model.map(|model| [model]);
        let (session, models, changed) =
            Self::from_document_on_leaves(scene, only.as_ref().map(|m| &m[..]), version, bytes)?;
        let (meta, transform) = match scene.node(leaf) {
            Some(node) => (node.meta.clone(), node.local_transform),
            None => return Err(RestoreError::Leaf("it is not in the scene".to_owned())),
        };
        // A set is drawn where its session stands, in world space. A leaf
        // saved carrying its set on its own transform (the set moved with its
        // model, #560, or shown as another copy's, #561) keeps it: the set is
        // drawn in the leaf's frame.
        let to_leaf = transform
            .inverse()
            .map_err(|e| RestoreError::Leaf(e.to_string()))?;
        let mut drawn = Vec::new();
        for (session, model) in session.split_by_model().into_iter().zip(models) {
            if session.is_empty() {
                continue;
            }
            if let Some(mesh) = drawings.shown_for(&session, &transform) {
                drawn.push((model, session, mesh));
                continue;
            }
            let mesh = session
                .mesh()
                .map_err(|e| RestoreError::Mesh(e.to_string()))?
                .ok_or_else(|| RestoreError::Mesh("no supports left".to_owned()))?;
            let mesh = if transform == Transform3D::Identity {
                Arc::new(mesh)
            } else {
                let mut local = mesh;
                for v in &mut local.vertices {
                    *v = to_leaf.apply_to_vertex(*v);
                }
                Arc::new(local)
            };
            drawings.keep(&session, &transform, &mesh);
            drawn.push((model, session, mesh));
        }
        if drawn.is_empty() {
            return Err(RestoreError::Mesh("no supports left".to_owned()));
        }
        let mut sets = Vec::with_capacity(drawn.len());
        for (k, (model, session, mesh)) in drawn.into_iter().enumerate() {
            let at = if k == 0 {
                swap_leaf_mesh(scene, leaf, mesh)?;
                leaf
            } else {
                add_root_leaf(scene, meta.clone(), transform, mesh)?
            };
            sets.push(RestoredSet {
                leaf: at,
                model,
                session,
                changed,
            });
        }
        Ok(sets)
    }
}

/// The stamp of the model leaf `model` of `scene` as it now stands.
fn model_stamp_in(scene: &Scene, model: NodeId) -> Result<ModelStamp, RestoreError> {
    let mesh = scene
        .leaf_mesh_arc(model)
        .ok_or_else(|| RestoreError::Scene("the model shows no mesh".to_owned()))?;
    let world = scene
        .world_transform_of(model)
        .map_err(|e| RestoreError::Scene(e.to_string()))?;
    Ok(ModelStamp::of(mesh, &world))
}

/// The sets drawn so far while a file is read (#561), each with what tells
/// its supports apart in its model's frame, the transform of the leaf it is
/// drawn in, and the mesh drawn there.
#[derive(Default, Debug)]
pub struct Drawings(Vec<Drawing>);

#[derive(Debug)]
struct Drawing {
    geometry: Arc<bread_support_geom::geom::buffer_geometry::BufferGeometry>,
    model: bread_support_mesh::rafts::crenelated::geometry::model_plate_footprint::ModelTransform,
    shape: (Vec<[f64; 3]>, [usize; 9]),
    leaf: Transform3D,
    mesh: Arc<IndexedMesh>,
}

/// How near two saved numbers have to be to be one: positions and
/// transforms go through the file.
const SAME_MM: f64 = 1e-4;

impl Drawings {
    /// The mesh of a set drawn before that `session` is, carried onto its
    /// copy of the model, when the leaf it goes in (placed by `leaf`) shows
    /// it there: the same supports in the model's frame, and the leaf moved
    /// as the model is.
    fn shown_for(&self, session: &SupportSession, leaf: &Transform3D) -> Option<Arc<IndexedMesh>> {
        let model = session.first_model()?;
        let shape = session.shape_in_model()?;
        self.0.iter().find_map(|d| {
            if !Arc::ptr_eq(&d.geometry, &model.geometry)
                || (d.model.position.z - model.transform.position.z).abs() > SAME_MM
                || d.shape.1 != shape.1
                || !same_points(&d.shape.0, &shape.0)
            {
                return None;
            }
            // The move from the drawn copy to this one.
            let angle = model.transform.rotation.z - d.model.rotation.z;
            let (sin, cos) = angle.sin_cos();
            let from = d.model.position;
            let delta = [
                model.transform.position.x - (cos * from.x - sin * from.y),
                model.transform.position.y - (sin * from.x + cos * from.y),
                0.0,
            ];
            let moved = Transform3D::Affine(
                AffineTransform3D::from_translation(delta)
                    .compose(&AffineTransform3D::from_rotation_z(angle)),
            )
            .compose(&d.leaf);
            same_transform(&moved, leaf).then(|| d.mesh.clone())
        })
    }

    /// Keeps `mesh`, drawn for `session` in a leaf placed by `leaf`.
    fn keep(&mut self, session: &SupportSession, leaf: &Transform3D, mesh: &Arc<IndexedMesh>) {
        let (Some(model), Some(shape)) = (session.first_model(), session.shape_in_model()) else {
            return;
        };
        self.0.push(Drawing {
            geometry: model.geometry.clone(),
            model: model.transform,
            shape,
            leaf: *leaf,
            mesh: mesh.clone(),
        });
    }
}

/// Whether two sets of points are the same, each within [`SAME_MM`] of
/// one of the other: a sorted order is no help, two points a hair apart
/// sort either way.
fn same_points(a: &[[f64; 3]], b: &[[f64; 3]]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut taken = vec![false; b.len()];
    a.iter().all(|p| {
        let near =
            (0..b.len()).find(|&k| !taken[k] && (0..3).all(|c| (p[c] - b[k][c]).abs() <= SAME_MM));
        near.map(|k| taken[k] = true).is_some()
    })
}

/// Whether two transforms place alike, to [`SAME_MM`].
fn same_transform(a: &Transform3D, b: &Transform3D) -> bool {
    let parts = |t: &Transform3D| match t {
        Transform3D::Identity => (
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            [0.0; 3],
        ),
        Transform3D::Affine(a) => (*a.linear(), *a.translation()),
    };
    let ((la, ta), (lb, tb)) = (parts(a), parts(b));
    (0..3).all(|i| {
        (ta[i] - tb[i]).abs() <= SAME_MM && (0..3).all(|j| (la[i][j] - lb[i][j]).abs() <= SAME_MM)
    })
}

/// A new root leaf showing `mesh` through a mesh resource of its own.
fn add_root_leaf(
    scene: &mut Scene,
    meta: Option<sc_scene::SceneMetadata>,
    transform: Transform3D,
    mesh: Arc<IndexedMesh>,
) -> Result<NodeId, RestoreError> {
    let leaf_error = |e: sc_scene::SceneError| RestoreError::Leaf(e.to_string());
    let rid = scene.add_mesh_resource_arc(mesh);
    let id = scene
        .add_leaf(meta, transform, LeafPayload::MeshResource(rid))
        .map_err(leaf_error)?;
    scene.add_root(id).map_err(leaf_error)?;
    Ok(id)
}

impl SupportSession {
    /// Draws the set again into `leaf`, the leaf that shows it, once it was
    /// edited outside an app: a frontend with undo swaps meshes itself.
    pub fn redraw_into(&self, scene: &mut Scene, leaf: NodeId) -> Result<(), RestoreError> {
        let mesh = self
            .mesh()
            .map_err(|e| RestoreError::Mesh(e.to_string()))?
            .ok_or_else(|| RestoreError::Mesh("no supports left".to_owned()))?;
        swap_leaf_mesh(scene, leaf, Arc::new(mesh))
    }
}

/// Puts `mesh` in `leaf`, inline or through its mesh resource.
fn swap_leaf_mesh(
    scene: &mut Scene,
    leaf: NodeId,
    mesh: Arc<IndexedMesh>,
) -> Result<(), RestoreError> {
    let leaf_error = |e: sc_scene::SceneError| RestoreError::Leaf(e.to_string());
    match scene.node(leaf).map(|node| &node.kind) {
        Some(NodeKind::Leaf(LeafPayload::Mesh(before))) => {
            let before = before.clone();
            scene
                .replace_inline_leaf_mesh(leaf, &before, mesh)
                .map_err(leaf_error)
        }
        Some(NodeKind::Leaf(LeafPayload::MeshResource(rid))) => {
            let rid = *rid;
            let before = scene
                .mesh_resource_arc(rid)
                .cloned()
                .ok_or_else(|| RestoreError::Leaf("its mesh is missing".to_owned()))?;
            scene
                .replace_mesh_resource(rid, &before, mesh)
                .map_err(leaf_error)
        }
        _ => Err(RestoreError::Leaf("not a mesh leaf".to_owned())),
    }
}
