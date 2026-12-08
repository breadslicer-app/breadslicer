/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A session as it is saved in a project (the `SUPP` chunk of a `.bread`),
//! version 4: the options it was made with, what tells its models apart,
//! its set, and what was done by hand. Points and numbers, no mesh: the
//! supports are drawn again when the project opens.

use std::fmt;
use std::sync::Arc;

use sc_mesh_core::IndexedMesh;
use sc_scene::{LeafPayload, NodeId, NodeKind, Scene};
use serde::{Deserialize, Serialize};

use crate::model::SupportSet;
use crate::presets::SupportSize;
use crate::run::scene_model_leaves;
use crate::session::hand::HandEdit;
use crate::session::{ModelInput, Recipe, SupportSession};
use crate::vec3::P3;

/// The generator a project stores these documents under.
pub const SUPPORT_GENERATOR: &str = "breadslicer";

/// Whether a project's support document is this generator's: its name, or
/// the one projects saved before 2026-11-21 carry.
pub fn is_support_generator(name: &str) -> bool {
    name == SUPPORT_GENERATOR || name == "df"
}

/// The version this build writes. Versions 1 to 3 were the earlier engine's:
/// they open as [`RestoreError::EarlierEngine`], and their models get
/// supports made again.
pub const SUPPORT_DOCUMENT_VERSION: u32 = 4;

/// How near the box of a model has to be to the one saved (mm).
const BOUNDS_TOLERANCE_MM: f64 = 1e-3;

/// What tells a model apart: its counts and its box in world space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelPrint {
    vertices: usize,
    triangles: usize,
    min: [f64; 3],
    max: [f64; 3],
}

impl ModelPrint {
    fn of(model: &ModelInput) -> Self {
        let [min, max] = model.bounds();
        ModelPrint {
            vertices: model.geometry.positions.len(),
            triangles: model.geometry.triangles.len(),
            min,
            max,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        let near =
            |a: [f64; 3], b: [f64; 3]| (0..3).all(|k| (a[k] - b[k]).abs() <= BOUNDS_TOLERANCE_MM);
        self.vertices == other.vertices
            && self.triangles == other.triangles
            && near(self.min, other.min)
            && near(self.max, other.max)
    }
}

/// The saved session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    recipe: Recipe,
    models: Vec<ModelPrint>,
    set: SupportSet,
    /// Per support, the model its tip touches.
    owners: Vec<(u32, usize)>,
    #[serde(default)]
    hand: Vec<HandEdit>,
}

/// Why a session could not be rebuilt from its document.
#[derive(Debug)]
pub enum RestoreError {
    /// Written by a newer build.
    NewerVersion(u32),
    /// Made by the earlier engine (versions 1 to 3): its model gets
    /// supports made again.
    EarlierEngine,
    /// Not a document this build reads.
    Malformed(String),
    /// The scene's models could not be read.
    Scene(String),
    /// The scene's models are not the ones the supports were made on.
    ModelsChanged,
    /// The supports could not be drawn.
    Mesh(String),
    /// The leaf that shows the supports is not a mesh leaf of the scene.
    Leaf(String),
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NewerVersion(v) => write!(
                f,
                "the supports were saved by a newer Breadslicer (version {v})"
            ),
            Self::EarlierEngine => {
                f.write_str("the supports were made by the earlier support engine")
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

/// One model's supports rebuilt from a document, drawn into the scene.
#[derive(Debug)]
pub struct RestoredSet {
    /// The leaf that shows them.
    pub leaf: NodeId,
    /// The model they stand on.
    pub model: NodeId,
    pub session: SupportSession,
}

/// The sets drawn so far while a file is read (#561): each with its set in
/// the frame of the leaf it is drawn in, and the mesh drawn there. A copy
/// whose set stands in its leaf as an earlier one does shows that mesh.
#[derive(Default, Debug)]
pub struct Drawings(Vec<(Vec<P3>, Arc<IndexedMesh>)>);

/// How near two saved points have to be to be one (mm).
const SAME_MM: f64 = 1e-4;

/// Where each saved model stands among `models`; `None` when one is not
/// there.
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

impl SupportSession {
    /// Whether the models this session was made on are all in `scene`, as
    /// they were.
    pub fn fits_models_of(&self, scene: &Scene) -> bool {
        let Ok(leaves) = scene_model_leaves(scene, None) else {
            return false;
        };
        let models: Vec<ModelInput> = leaves.into_iter().map(|(_, m)| m).collect();
        let saved: Vec<ModelPrint> = self.models.iter().map(ModelPrint::of).collect();
        match_models(&saved, &models).is_some()
    }

    fn document(&self) -> Document {
        Document {
            recipe: self.recipe.clone(),
            models: self.models.iter().map(ModelPrint::of).collect(),
            set: self.set.clone(),
            owners: self.owners.iter().map(|(&k, &v)| (k, v)).collect(),
            hand: self.hand.clone(),
        }
    }

    /// The session as a document of [`SUPPORT_DOCUMENT_VERSION`].
    pub fn to_document(&self) -> Option<Vec<u8>> {
        serde_json::to_vec(&self.document()).ok()
    }

    /// Whether `other` keeps the same supports, made the same way on the
    /// same models (#287).
    pub fn same_supports_as(&self, other: &SupportSession) -> bool {
        self.set == other.set
            && self.recipe == other.recipe
            && self.models.len() == other.models.len()
            && self
                .models
                .iter()
                .zip(other.models.iter())
                .all(|(a, b)| ModelPrint::of(a).matches(&ModelPrint::of(b)))
    }

    /// Rebuilds a session from a document of `version`, on the models of
    /// `scene`.
    pub fn from_document(scene: &Scene, version: u32, bytes: &[u8]) -> Result<Self, RestoreError> {
        Ok(Self::with_leaves(scene, version, bytes)?.0)
    }

    fn with_leaves(
        scene: &Scene,
        version: u32,
        bytes: &[u8],
    ) -> Result<(Self, Vec<NodeId>), RestoreError> {
        if version > SUPPORT_DOCUMENT_VERSION {
            return Err(RestoreError::NewerVersion(version));
        }
        if version < SUPPORT_DOCUMENT_VERSION {
            return Err(RestoreError::EarlierEngine);
        }
        let doc: Document =
            serde_json::from_slice(bytes).map_err(|e| RestoreError::Malformed(e.to_string()))?;
        doc.set
            .check()
            .map_err(|e| RestoreError::Malformed(e.to_string()))?;
        let leaves =
            scene_model_leaves(scene, None).map_err(|e| RestoreError::Scene(e.to_string()))?;
        let models: Vec<ModelInput> = leaves.iter().map(|(_, m)| m.clone()).collect();
        let found = match_models(&doc.models, &models).ok_or(RestoreError::ModelsChanged)?;
        let mut session = SupportSession::new(
            found.iter().map(|&i| models[i].clone()).collect(),
            doc.recipe,
            doc.set,
            None,
        );
        session.owners = doc.owners.into_iter().collect();
        session.hand = doc.hand;
        Ok((session, found.iter().map(|&i| leaves[i].0).collect()))
    }

    /// Rebuilds the supports of a document, drawn into `leaf`, the leaf the
    /// file shows them in.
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
    /// with the same `drawings` (#561).
    pub fn restore_sets_sharing(
        scene: &mut Scene,
        leaf: NodeId,
        model: Option<NodeId>,
        version: u32,
        bytes: &[u8],
        drawings: &mut Drawings,
    ) -> Result<Vec<RestoredSet>, RestoreError> {
        let (session, leaves) = Self::with_leaves(scene, version, bytes)?;
        let model = model
            .or_else(|| leaves.first().copied())
            .ok_or(RestoreError::ModelsChanged)?;
        session.draw_into(scene, leaf, Some(drawings))?;
        Ok(vec![RestoredSet {
            leaf,
            model,
            session,
        }])
    }

    /// Draws the set again into `leaf`, the leaf that shows it.
    pub fn redraw_into(&self, scene: &mut Scene, leaf: NodeId) -> Result<(), RestoreError> {
        self.draw_into(scene, leaf, None)
    }

    /// Draws the set into `leaf`, in the leaf's own frame: the set is in
    /// world space, the leaf where its transform puts it.
    fn draw_into(
        &self,
        scene: &mut Scene,
        leaf: NodeId,
        drawings: Option<&mut Drawings>,
    ) -> Result<(), RestoreError> {
        use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
        let leaf_error = |e: sc_scene::SceneError| RestoreError::Leaf(e.to_string());
        let to_local = match scene.world_transform_of(leaf).map_err(leaf_error)? {
            Transform3D::Identity => None,
            Transform3D::Affine(a) => Some(
                a.inverse()
                    .map_err(|_| RestoreError::Leaf("its transform flattens it".to_owned()))?,
            ),
        };
        let local = |p: P3| match &to_local {
            None => p,
            Some(a) => {
                let (m, t) = (a.linear(), a.translation());
                [0, 1, 2].map(|k| m[k][0] * p[0] + m[k][1] * p[1] + m[k][2] * p[2] + t[k])
            }
        };
        // What tells the set apart in the leaf's frame.
        let shape: Vec<P3> = self
            .set
            .supports
            .iter()
            .flat_map(|s| crate::session::line_of(s).into_iter().map(local))
            .collect();
        let found = drawings.as_ref().and_then(|d| {
            d.0.iter().find_map(|(other, mesh)| {
                (other.len() == shape.len()
                    && other
                        .iter()
                        .zip(&shape)
                        .all(|(a, b)| (0..3).all(|k| (a[k] - b[k]).abs() <= SAME_MM)))
                .then(|| mesh.clone())
            })
        });
        let mesh = match found {
            Some(mesh) => mesh,
            None => {
                let world = self
                    .mesh()
                    .map_err(|e| RestoreError::Mesh(e.to_string()))?
                    .ok_or_else(|| RestoreError::Mesh("no supports left".to_owned()))?;
                let mesh = match &to_local {
                    None => world,
                    Some(a) => {
                        let to: &AffineTransform3D = a;
                        IndexedMesh::new(
                            world.meta().clone(),
                            world
                                .vertices()
                                .iter()
                                .map(|v| to.apply_to_vertex(*v))
                                .collect(),
                            world.faces().to_vec(),
                        )
                    }
                };
                let mesh = Arc::new(mesh);
                if let Some(d) = drawings {
                    d.0.push((shape, mesh.clone()));
                }
                mesh
            }
        };
        swap_leaf_mesh(scene, leaf, mesh)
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

/// What a support document of the earlier engine (versions 1 to 3) says
/// that a set made again can use: the options it was made with, the models
/// it stood on, and what was done by hand. Read from the data the earlier
/// engine wrote; nothing of its set is kept (#909): the supports are made
/// again.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EarlierDocument {
    recipe: EarlierRecipe,
    models: Vec<EarlierModel>,
    /// Whether anything was done by hand, in documents that kept no log.
    #[serde(default)]
    hand_edited: Option<bool>,
    #[serde(default)]
    hand_log: Option<EarlierHandLog>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EarlierRecipe {
    layer_height_mm: f64,
    #[serde(default)]
    pixel_pitch_mm: Option<[f64; 2]>,
    /// The options, read as far as they are this build's.
    #[serde(default)]
    options: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct EarlierModel {
    #[serde(default)]
    id: String,
    min: [f64; 3],
    max: [f64; 3],
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EarlierHandLog {
    #[serde(default)]
    placed: Vec<EarlierPlaced>,
    #[serde(default)]
    removed: Vec<EarlierAt>,
    #[serde(default)]
    braces: Vec<EarlierBrace>,
    #[serde(default)]
    unbraced: Vec<EarlierBrace>,
    /// Supports edited part by part: not put back (the parts are the
    /// earlier engine's).
    #[serde(default)]
    routed: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EarlierPlaced {
    #[serde(default)]
    model: String,
    tip: P3,
    normal: P3,
    #[serde(default)]
    attach: bool,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    shape: Option<serde_json::Value>,
    #[serde(default)]
    moved_from: Option<P3>,
}

#[derive(Debug, Deserialize)]
struct EarlierAt {
    #[serde(default)]
    model: String,
    tip: P3,
}

#[derive(Debug, Deserialize)]
struct EarlierBrace {
    #[serde(default)]
    model: String,
    from: P3,
    to: P3,
}

/// A set of the earlier engine, made again (#909): what it holds and how
/// much of what was done by hand came along.
#[derive(Debug)]
pub struct RemadeSets {
    pub sets: Vec<RestoredSet>,
    /// Hand edits put back, and the ones that could not be.
    pub kept: crate::session::KeptEdits,
    /// Hand edits the earlier document told of but did not keep where:
    /// edits part by part, or a document older than the log.
    pub not_kept: usize,
}

impl SupportSession {
    /// Makes again the supports of a document of the earlier engine
    /// (`version` below [`SUPPORT_DOCUMENT_VERSION`]), on the models of
    /// `scene` it stood on, with its options, and puts back what was done
    /// by hand where it still fits. The first model's set is drawn into
    /// `leaf`, the leaf the file shows the supports in; any other model's
    /// into a leaf of its own, added. Blocks while the supports are made.
    pub fn remake_earlier_into(
        scene: &mut Scene,
        leaf: NodeId,
        version: u32,
        bytes: &[u8],
    ) -> Result<RemadeSets, RestoreError> {
        if version >= SUPPORT_DOCUMENT_VERSION {
            return Err(RestoreError::Malformed(format!(
                "version {version} is not the earlier engine's"
            )));
        }
        let doc: EarlierDocument =
            serde_json::from_slice(bytes).map_err(|e| RestoreError::Malformed(e.to_string()))?;
        let options: crate::options::SupportOptions =
            serde_json::from_value(doc.recipe.options.clone()).unwrap_or_default();
        let recipe = Recipe {
            layer_height_mm: doc.recipe.layer_height_mm,
            pixel_pitch_mm: doc.recipe.pixel_pitch_mm,
            options: options.clone(),
        };
        // The models, by their box: the earlier engine counted vertices
        // its own way.
        let leaves =
            scene_model_leaves(scene, None).map_err(|e| RestoreError::Scene(e.to_string()))?;
        let mut taken = vec![false; leaves.len()];
        let mut found: Vec<(String, usize)> = Vec::new();
        for saved in &doc.models {
            let near =
                |a: [f64; 3], b: [f64; 3]| (0..3).all(|k| (a[k] - b[k]).abs() <= EARLIER_BOUNDS_MM);
            let i = (0..leaves.len())
                .find(|&i| {
                    let [min, max] = leaves[i].1.bounds();
                    !taken[i] && near(min, saved.min) && near(max, saved.max)
                })
                .ok_or(RestoreError::ModelsChanged)?;
            taken[i] = true;
            found.push((saved.id.clone(), i));
        }
        let index_of = |model: &str| match found.as_slice() {
            [(_, i)] => Some(*i),
            _ => found.iter().find(|(id, _)| id == model).map(|(_, i)| *i),
        };
        // What was done by hand, by model.
        let log = doc.hand_log.unwrap_or_default();
        let hand_size = |size: &Option<String>, shape: &Option<serde_json::Value>| {
            let size = shape
                .as_ref()
                .and_then(|v| serde_json::from_value::<SupportSize>(v.clone()).ok())
                .or_else(|| {
                    let name = size.as_deref()?;
                    let zones = options.zones.as_ref();
                    zones
                        .and_then(|z| z.rules.sizes.iter().find(|s| s.id == name).cloned())
                        .or_else(|| {
                            crate::presets::support_sizes()
                                .into_iter()
                                .find(|s| s.id == name)
                        })
                })
                .or_else(|| {
                    let zones = options.zones.as_ref()?;
                    let i = zones.rules.default_size_index()?;
                    Some(zones.rules.sizes[i].clone())
                })
                .unwrap_or_else(crate::presets::smallest_size);
            crate::options::profile_of(&size)
        };
        let mut hand: Vec<(usize, HandEdit)> = Vec::new();
        let mut not_kept = log.routed.len();
        let mut put = |model: &str, edit: HandEdit| match index_of(model) {
            Some(i) => hand.push((i, edit)),
            None => not_kept += 1,
        };
        for p in &log.placed {
            let how = crate::session::hand::StoredHow {
                attach: p.attach,
                profile: hand_size(&p.size, &p.shape),
            };
            let edit = match p.moved_from {
                Some(from) => HandEdit::Moved {
                    from,
                    to: p.tip,
                    normal: p.normal,
                    how,
                },
                None => HandEdit::Added {
                    at: p.tip,
                    normal: p.normal,
                    how,
                },
            };
            put(&p.model, edit);
        }
        for r in &log.removed {
            put(&r.model, HandEdit::Removed { at: r.tip });
        }
        for b in &log.braces {
            put(&b.model, HandEdit::Braced { a: b.from, b: b.to });
        }
        for b in &log.unbraced {
            put(&b.model, HandEdit::Unbraced { a: b.from, b: b.to });
        }
        if hand.is_empty() && log.routed.is_empty() && doc.hand_edited == Some(true) {
            // Edited by hand before the log: what, it did not say.
            not_kept += 1;
        }
        // Made again, model by model, each with its hand edits to keep.
        let models: Vec<NodeId> = found.iter().map(|&(_, i)| leaves[i].0).collect();
        let keep_edits = found
            .iter()
            .filter_map(|&(_, i)| {
                let edits: Vec<HandEdit> = hand
                    .iter()
                    .filter(|(m, _)| *m == i)
                    .map(|(_, e)| e.clone())
                    .collect();
                if edits.is_empty() {
                    return None;
                }
                let mut carrier = SupportSession::new(
                    vec![leaves[i].1.clone()],
                    recipe.clone(),
                    SupportSet::default(),
                    None,
                );
                carrier.hand = edits;
                Some((leaves[i].0, carrier))
            })
            .collect();
        let request = crate::run::SupportRequest {
            layer_height_mm: recipe.layer_height_mm,
            pixel_pitch_mm: recipe.pixel_pitch_mm,
            options,
            models: Some(models),
            keep_edits,
            ..Default::default()
        };
        let outcome = crate::run::start_supports(scene, request)
            .map_err(|e| RestoreError::Scene(e.to_string()))?
            .join()
            .map_err(|e| RestoreError::Mesh(e.to_string()))?;
        let mut remade = RemadeSets {
            sets: Vec::new(),
            kept: crate::session::KeptEdits::default(),
            not_kept,
        };
        let mut first = Some(leaf);
        for made in outcome.sets {
            if let Some(kept) = &made.kept {
                remade.kept.kept += kept.kept;
                remade.kept.lost.extend(kept.lost.iter().cloned());
            }
            if made.session.is_empty() {
                continue;
            }
            let into = match first.take() {
                Some(leaf) => {
                    made.session.draw_into(scene, leaf, None)?;
                    leaf
                }
                // Another model's: a leaf of its own, in world space.
                None => {
                    let mesh = made
                        .session
                        .mesh()
                        .map_err(|e| RestoreError::Mesh(e.to_string()))?
                        .ok_or_else(|| RestoreError::Mesh("no supports left".to_owned()))?;
                    let new = scene
                        .add_leaf(
                            None,
                            sc_mesh_core::transform::Transform3D::Identity,
                            LeafPayload::Mesh(Arc::new(mesh)),
                        )
                        .map_err(|e| RestoreError::Leaf(e.to_string()))?;
                    scene
                        .add_root(new)
                        .map_err(|e| RestoreError::Leaf(e.to_string()))?;
                    new
                }
            };
            remade.sets.push(RestoredSet {
                leaf: into,
                model: made.model,
                session: made.session,
            });
        }
        if let Some(unused) = first {
            // Nothing to stand: the file's empty leaf goes.
            let _ = scene.remove_leaf(unused);
        }
        Ok(remade)
    }
}

/// How near the box of a model has to be to the one the earlier engine
/// saved (mm): it kept it in single precision.
const EARLIER_BOUNDS_MM: f64 = 2e-3;
