/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A session as a project saves it (the SUPP document, version 4), and
//! back: what it was made with, the models it stood on (by their counts and
//! their box), its set, who owns each support and what was done by hand.
//!
//! A document of the earlier support engine (versions 1 to 3) is not read
//! as a set: its models, settings and hand edits are, and the supports are
//! made again (#909).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use sc_mesh_core::transform::Transform3D;
use sc_mesh_core::{IndexedMesh, IndexedTriangle, Vertex};
use sc_scene::{LeafPayload, NodeId, NodeKind, Scene};

use crate::model::{Support, SupportSet};
use crate::preset_data::{SupportSize, shipped_sizes, smallest_size};
use crate::scene_run::{SupportRequest, run_blocking, scene_model_leaves};
use crate::session::hand::{HandEdit, KeptEdits, StoredHow};
use crate::session::{ModelInput, Recipe, SupportSession};
use crate::settings::{SupportSettings, profile_of};
use crate::vec3::P3;

/// Who writes the supports of a project.
pub const SUPPORT_GENERATOR: &str = "breadslicer";

/// Whether supports written by `name` in a document of `version` are this
/// engine's to read: its own, or any earlier document (only Breadslicer
/// writes them, under the names it gave its generator then), which is made
/// again from what it recorded.
pub fn is_support_generator(name: &str, version: u32) -> bool {
    name == SUPPORT_GENERATOR || version < SUPPORT_DOCUMENT_VERSION
}

/// The document version this engine writes.
pub const SUPPORT_DOCUMENT_VERSION: u32 = 4;

/// Why saved supports do not come back.
#[derive(Debug, Clone, PartialEq)]
pub enum RestoreError {
    NewerVersion(u32),
    EarlierEngine,
    Malformed(String),
    Scene(String),
    ModelsChanged,
    Mesh(String),
    Leaf(String),
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewerVersion(v) => write!(
                f,
                "the supports were saved by a newer Breadslicer (version {v})"
            ),
            Self::EarlierEngine => {
                write!(f, "the supports were made by the earlier support engine")
            }
            Self::Malformed(why) => write!(f, "the support data is unreadable ({why})"),
            Self::Scene(why) => write!(f, "the models could not be prepared ({why})"),
            Self::ModelsChanged => {
                write!(f, "the models are not the ones the supports were made on")
            }
            Self::Mesh(why) => write!(f, "the supports could not be drawn ({why})"),
            Self::Leaf(why) => write!(f, "the supports have no place in the scene ({why})"),
        }
    }
}

impl std::error::Error for RestoreError {}

/// A set restored into a scene.
#[derive(Debug, Clone)]
pub struct RestoredSet {
    /// The leaf its mesh is in.
    pub leaf: NodeId,
    /// The model it stands on.
    pub model: NodeId,
    pub session: SupportSession,
}

/// Sets made again from the earlier engine's documents.
#[derive(Debug, Clone)]
pub struct RemadeSets {
    pub sets: Vec<RestoredSet>,
    pub kept: KeptEdits,
    /// Hand edits that could not even be tried.
    pub not_kept: usize,
}

/// A model as a document names it: its counts and its world box.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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

    /// Whether `other` is the same model, its box within `tolerance` mm.
    fn matches(&self, other: &ModelPrint, tolerance: f64) -> bool {
        self.vertices == other.vertices
            && self.triangles == other.triangles
            && same_box(self, other, tolerance)
    }
}

fn same_box(a: &ModelPrint, b: &ModelPrint, tolerance: f64) -> bool {
    (0..3).all(|k| {
        (a.min[k] - b.min[k]).abs() <= tolerance && (a.max[k] - b.max[k]).abs() <= tolerance
    })
}

/// How far a saved model's box may be from the scene's and still be it.
/// The box is computed again from f32 positions placed in f64, and the
/// transform goes through the project: f32 rounding at 500 mm is 3e-5 mm,
/// so this leaves a 30× margin, while staying 17× under the finest pixel in
/// the printer library (17 µm): models that differ visibly never match.
const SAME_MODEL_MM: f64 = 1e-3;

/// The same for the earlier engine's documents, which stored f32 boxes of
/// an f32-baked mesh: their drift from our placement reaches a few f32 steps
/// times the transform's terms (about 1e-4 mm at 300 mm); this keeps a 10×
/// margin and stays 8× under the finest pixel.
const SAME_EARLIER_MODEL_MM: f64 = 2e-3;

/// Two drawings whose support lines differ by less than this (mm) are one
/// drawing (#561): copies saved as copies differ in the leaf's frame only
/// by the rounding of an inverted transform (1e-9 mm at plate scale); this
/// is still 170× under the finest pixel.
const SAME_DRAWING_MM: f64 = 1e-4;

/// The document.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    recipe: Recipe,
    models: Vec<ModelPrint>,
    set: SupportSet,
    #[serde(default)]
    owners: Vec<(u32, usize)>,
    #[serde(default)]
    hand: Vec<HandEdit>,
}

/// The drawings already made while one file opens (#561).
#[derive(Debug, Default)]
pub struct Drawings(Vec<(Vec<Vec<P3>>, Arc<IndexedMesh>)>);

fn apply(t: &Transform3D, p: P3) -> P3 {
    match t {
        Transform3D::Identity => p,
        Transform3D::Affine(a) => {
            let (m, o) = (a.linear(), a.translation());
            [0, 1, 2].map(|i| m[i][0] * p[0] + m[i][1] * p[1] + m[i][2] * p[2] + o[i])
        }
    }
}

/// `mesh` (world space) in the frame `inverse` takes the world to.
fn in_frame(mesh: &IndexedMesh, inverse: &Transform3D) -> IndexedMesh {
    let vertices = mesh
        .vertices()
        .iter()
        .map(|v| {
            let p = apply(inverse, v.coords().map(f64::from));
            Vertex::new(p.map(|x| x as f32))
        })
        .collect();
    let flip = inverse.determinant() < 0.0;
    let faces = mesh
        .faces()
        .iter()
        .map(|f| {
            let [a, b, c] = f.vertices.map(u32::from);
            IndexedTriangle::from_raw_indices(if flip { [a, c, b] } else { [a, b, c] })
        })
        .collect();
    IndexedMesh::new(mesh.meta().clone(), vertices, faces)
}

/// A support's line: its contact, then its path.
fn line(s: &Support) -> Vec<P3> {
    s.contact
        .map(|c| c.at)
        .into_iter()
        .chain(s.path.iter().copied())
        .collect()
}

fn same_lines(a: &[Vec<P3>], b: &[Vec<P3>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|(p, q)| (0..3).all(|k| (p[k] - q[k]).abs() <= SAME_DRAWING_MM))
        })
}

/// Puts `mesh` in `leaf`, in place of what it shows.
fn install(scene: &mut Scene, leaf: NodeId, mesh: Arc<IndexedMesh>) -> Result<(), RestoreError> {
    let Some(node) = scene.node(leaf) else {
        return Err(RestoreError::Leaf("not a mesh leaf".to_owned()));
    };
    match &node.kind {
        NodeKind::Leaf(LeafPayload::Mesh(current)) => {
            let current = current.clone();
            scene
                .replace_inline_leaf_mesh(leaf, &current, mesh)
                .map_err(|e| RestoreError::Leaf(e.to_string()))
        }
        NodeKind::Leaf(LeafPayload::MeshResource(rid)) => {
            let rid = *rid;
            let current = scene
                .mesh_resource_arc(rid)
                .cloned()
                .ok_or_else(|| RestoreError::Leaf("its mesh is gone".to_owned()))?;
            scene
                .replace_mesh_resource(rid, &current, mesh)
                .map_err(|e| RestoreError::Leaf(e.to_string()))
        }
        _ => Err(RestoreError::Leaf("not a mesh leaf".to_owned())),
    }
}

/// The inverse of `leaf`'s world transform.
fn leaf_inverse(scene: &Scene, leaf: NodeId) -> Result<Transform3D, RestoreError> {
    let world = scene
        .world_transform_of(leaf)
        .map_err(|e| RestoreError::Leaf(e.to_string()))?;
    world
        .inverse()
        .map_err(|_| RestoreError::Leaf("its transform flattens it".to_owned()))
}

/// The scene's models matched to `prints`, each to the first not taken
/// that `same` says is it; `None` when one is missing.
fn match_models(
    scene_models: &[(NodeId, ModelInput)],
    prints: &[ModelPrint],
    same: impl Fn(&ModelPrint, &ModelPrint) -> bool,
) -> Option<Vec<(NodeId, ModelInput)>> {
    let mut taken = vec![false; scene_models.len()];
    prints
        .iter()
        .map(|print| {
            let k = (0..scene_models.len())
                .find(|&k| !taken[k] && same(print, &ModelPrint::of(&scene_models[k].1)))?;
            taken[k] = true;
            Some(scene_models[k].clone())
        })
        .collect()
}

impl SupportSession {
    /// The session as a project saves it.
    pub fn to_document(&self) -> Option<Vec<u8>> {
        let saved = Saved {
            recipe: self.recipe.clone(),
            models: self.models.iter().map(ModelPrint::of).collect(),
            set: self.set.clone(),
            owners: self.owners.iter().map(|(&id, &m)| (id, m)).collect(),
            hand: self.hand.clone(),
        };
        serde_json::to_vec(&saved).ok()
    }

    /// Whether every model of the session stands in `scene`.
    pub fn fits_models_of(&self, scene: &Scene) -> bool {
        let Ok(models) = scene_model_leaves(scene, None) else {
            return false;
        };
        let prints: Vec<ModelPrint> = self.models.iter().map(ModelPrint::of).collect();
        match_models(&models, &prints, |a, b| a.matches(b, SAME_MODEL_MM)).is_some()
    }

    /// Whether `other` holds the very supports of this session, made the
    /// same way on the same models (#287).
    pub fn same_supports_as(&self, other: &SupportSession) -> bool {
        self.set == other.set
            && self.recipe == other.recipe
            && self.models.len() == other.models.len()
            && self
                .models
                .iter()
                .zip(other.models.iter())
                .all(|(a, b)| ModelPrint::of(a).matches(&ModelPrint::of(b), SAME_MODEL_MM))
    }

    /// The session a document holds, on `scene`'s models.
    pub fn from_document(scene: &Scene, version: u32, bytes: &[u8]) -> Result<Self, RestoreError> {
        Self::read(scene, version, bytes).map(|(s, _)| s)
    }

    fn read(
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
        let saved: Saved =
            serde_json::from_slice(bytes).map_err(|e| RestoreError::Malformed(e.to_string()))?;
        saved
            .set
            .check()
            .map_err(|e| RestoreError::Malformed(e.to_string()))?;
        let scene_models =
            scene_model_leaves(scene, None).map_err(|e| RestoreError::Scene(e.to_string()))?;
        let matched = match_models(&scene_models, &saved.models, |a, b| {
            a.matches(b, SAME_MODEL_MM)
        })
        .ok_or(RestoreError::ModelsChanged)?;
        let nodes = matched.iter().map(|(n, _)| *n).collect();
        let models = matched.into_iter().map(|(_, m)| m).collect();
        let mut session = SupportSession::new(models, saved.recipe, saved.set, None);
        session.owners = saved.owners.into_iter().collect();
        session.own_all();
        session.hand = saved.hand;
        Ok((session, nodes))
    }

    /// The sets a document holds, drawn into `leaf`.
    pub fn restore_sets_into(
        scene: &mut Scene,
        leaf: NodeId,
        model: Option<NodeId>,
        version: u32,
        bytes: &[u8],
    ) -> Result<Vec<RestoredSet>, RestoreError> {
        Self::restore_sets_sharing(scene, leaf, model, version, bytes, &mut Drawings::default())
    }

    /// [`Self::restore_sets_into`], drawing a set once for the copies that
    /// show it (#561).
    pub fn restore_sets_sharing(
        scene: &mut Scene,
        leaf: NodeId,
        model: Option<NodeId>,
        version: u32,
        bytes: &[u8],
        drawings: &mut Drawings,
    ) -> Result<Vec<RestoredSet>, RestoreError> {
        let (session, nodes) = Self::read(scene, version, bytes)?;
        session.draw_into(scene, leaf, Some(drawings))?;
        let model = model
            .or_else(|| nodes.first().copied())
            .ok_or(RestoreError::ModelsChanged)?;
        Ok(vec![RestoredSet {
            leaf,
            model,
            session,
        }])
    }

    /// Draws the session into `leaf` again.
    pub fn redraw_into(&self, scene: &mut Scene, leaf: NodeId) -> Result<(), RestoreError> {
        self.draw_into(scene, leaf, None)
    }

    fn draw_into(
        &self,
        scene: &mut Scene,
        leaf: NodeId,
        drawings: Option<&mut Drawings>,
    ) -> Result<(), RestoreError> {
        match scene.node(leaf).map(|n| &n.kind) {
            Some(NodeKind::Leaf(_)) => {}
            _ => return Err(RestoreError::Leaf("not a mesh leaf".to_owned())),
        }
        let inverse = leaf_inverse(scene, leaf)?;
        let lines: Vec<Vec<P3>> = self
            .set
            .supports
            .iter()
            .map(|s| line(s).into_iter().map(|p| apply(&inverse, p)).collect())
            .collect();
        if let Some(d) = drawings.as_ref()
            && let Some((_, mesh)) = d.0.iter().find(|(l, _)| same_lines(l, &lines))
        {
            return install(scene, leaf, mesh.clone());
        }
        let mesh = self
            .mesh()
            .map_err(|e| RestoreError::Mesh(e.to_string()))?
            .ok_or_else(|| RestoreError::Mesh("no supports left".to_owned()))?;
        let mesh = Arc::new(in_frame(&mesh, &inverse));
        if let Some(d) = drawings {
            d.0.push((lines, mesh.clone()));
        }
        install(scene, leaf, mesh)
    }

    /// Makes again the supports an earlier engine's document described
    /// (#909): on the models it stood on, with its settings, putting back
    /// what was done by hand where it still fits. The first set is drawn
    /// into `leaf`, each further one into a leaf of its own.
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
        let doc: Value =
            serde_json::from_slice(bytes).map_err(|e| RestoreError::Malformed(e.to_string()))?;
        let earlier = Earlier::read(&doc)?;
        let scene_models =
            scene_model_leaves(scene, None).map_err(|e| RestoreError::Scene(e.to_string()))?;
        let mut taken = vec![false; scene_models.len()];
        let mut matched: Vec<(String, NodeId, ModelInput)> = Vec::new();
        for (id, print) in &earlier.models {
            let k = (0..scene_models.len())
                .find(|&k| {
                    !taken[k]
                        && same_box(
                            print,
                            &ModelPrint::of(&scene_models[k].1),
                            SAME_EARLIER_MODEL_MM,
                        )
                })
                .ok_or(RestoreError::ModelsChanged)?;
            taken[k] = true;
            matched.push((id.clone(), scene_models[k].0, scene_models[k].1.clone()));
        }
        let recipe = Recipe {
            layer_height_mm: earlier.layer_height_mm,
            pixel_pitch_mm: earlier.pixel_pitch_mm,
            settings: earlier.settings.clone(),
        };
        // The hand edits, to the model each names.
        let mut not_kept = earlier.routed + usize::from(earlier.unrecorded);
        let mut per_model: Vec<Vec<HandEdit>> = vec![Vec::new(); matched.len()];
        for (model, edit) in earlier.edits(&recipe.settings) {
            let to = if matched.len() == 1 {
                Some(0)
            } else {
                matched.iter().position(|(id, ..)| *id == model)
            };
            match to {
                Some(k) => per_model[k].push(edit),
                None => not_kept += 1,
            }
        }
        let keep_edits = matched
            .iter()
            .zip(per_model)
            .filter(|(_, edits)| !edits.is_empty())
            .map(|((_, node, model), edits)| {
                let mut old = SupportSession::new(
                    vec![model.clone()],
                    recipe.clone(),
                    SupportSet {
                        raft: recipe.settings.raft_model(),
                        ..SupportSet::default()
                    },
                    None,
                );
                old.hand = edits;
                (*node, old)
            })
            .collect();
        let request = SupportRequest {
            layer_height_mm: recipe.layer_height_mm,
            pixel_pitch_mm: recipe.pixel_pitch_mm,
            settings: recipe.settings.clone(),
            models: Some(matched.iter().map(|(_, n, _)| *n).collect()),
            keep_edits,
            ..SupportRequest::default()
        };
        let outcome =
            run_blocking(scene, request).map_err(|e| RestoreError::Scene(e.to_string()))?;
        let mut kept = KeptEdits::default();
        let mut sets = Vec::new();
        let mut first = true;
        for set in outcome.sets {
            if let Some(k) = &set.kept {
                kept.kept += k.kept;
                kept.lost.extend(k.lost.iter().cloned());
                kept.unrecorded |= k.unrecorded;
            }
            let Ok(Some(mesh)) = set.session.mesh() else {
                continue;
            };
            let into = if first {
                set.session.draw_into(scene, leaf, None)?;
                leaf
            } else {
                let new = scene
                    .add_leaf(
                        None,
                        Transform3D::Identity,
                        LeafPayload::Mesh(Arc::new(mesh)),
                    )
                    .map_err(|e| RestoreError::Leaf(e.to_string()))?;
                scene
                    .add_root(new)
                    .map_err(|e| RestoreError::Leaf(e.to_string()))?;
                new
            };
            first = false;
            sets.push(RestoredSet {
                leaf: into,
                model: set.model,
                session: set.session,
            });
        }
        if first {
            let _ = scene.remove_leaf(leaf);
        }
        Ok(RemadeSets {
            sets,
            kept,
            not_kept,
        })
    }
}

/// What this engine reads of an earlier engine's document.
struct Earlier {
    layer_height_mm: f64,
    pixel_pitch_mm: Option<[f64; 2]>,
    settings: SupportSettings,
    /// By the id the document gave each.
    models: Vec<(String, ModelPrint)>,
    log: Option<Value>,
    /// Edits made part by part: counted, never put back.
    routed: usize,
    /// The set was edited by hand, and the log says nothing of it.
    unrecorded: bool,
}

fn point(v: Option<&Value>) -> Option<P3> {
    let a = v?.as_array()?;
    if a.len() != 3 {
        return None;
    }
    let mut p = [0.0; 3];
    for (k, x) in a.iter().enumerate() {
        p[k] = x.as_f64()?;
    }
    Some(p)
}

impl Earlier {
    fn read(doc: &Value) -> Result<Self, RestoreError> {
        let bad = |why: &str| RestoreError::Malformed(why.to_owned());
        let recipe = doc.get("recipe").ok_or_else(|| bad("no recipe"))?;
        let layer_height_mm = recipe
            .get("layerHeightMm")
            .and_then(Value::as_f64)
            .ok_or_else(|| bad("no layer height"))?;
        let pixel_pitch_mm = recipe
            .get("pixelPitchMm")
            .and_then(Value::as_array)
            .and_then(|a| Some([a.first()?.as_f64()?, a.get(1)?.as_f64()?]));
        let settings = recipe
            .get("options")
            .and_then(|o| serde_json::from_value::<SupportSettings>(o.clone()).ok())
            .unwrap_or_default();
        let models = doc
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| bad("no models"))?
            .iter()
            .map(|m| {
                let id = m.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                let min = point(m.get("min")).ok_or_else(|| bad("a model without a box"))?;
                let max = point(m.get("max")).ok_or_else(|| bad("a model without a box"))?;
                Ok((
                    id,
                    ModelPrint {
                        vertices: 0,
                        triangles: 0,
                        min,
                        max,
                    },
                ))
            })
            .collect::<Result<Vec<_>, RestoreError>>()?;
        let log = doc.get("handLog").filter(|l| l.is_object()).cloned();
        let list = |name: &str| -> Vec<Value> {
            log.as_ref()
                .and_then(|l| l.get(name))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let routed = list("routed").len();
        let empty = ["placed", "removed", "braces", "unbraced", "routed"]
            .iter()
            .all(|n| list(n).is_empty());
        let edited = doc
            .get("handEdited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Earlier {
            layer_height_mm,
            pixel_pitch_mm,
            settings,
            models,
            unrecorded: edited && empty,
            log,
            routed,
        })
    }

    /// The edits the log holds that can be put back, with the model each
    /// names.
    fn edits(&self, settings: &SupportSettings) -> Vec<(String, HandEdit)> {
        let Some(log) = &self.log else {
            return Vec::new();
        };
        let list = |name: &str| -> Vec<Value> {
            log.get(name)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let model = |v: &Value| {
            v.get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let preset = settings.zone_preset();
        let mut out = Vec::new();
        for e in list("placed") {
            let Some(tip) = point(e.get("tip")) else {
                continue;
            };
            let normal = point(e.get("normal")).unwrap_or([0.0, 0.0, -1.0]);
            let size = e
                .get("shape")
                .and_then(|s| serde_json::from_value::<SupportSize>(s.clone()).ok())
                .or_else(|| {
                    let id = e.get("size").and_then(Value::as_str)?;
                    preset
                        .rules
                        .sizes
                        .iter()
                        .find(|s| s.id == id)
                        .cloned()
                        .or_else(|| shipped_sizes().into_iter().find(|s| s.id == id))
                })
                .or_else(|| {
                    preset
                        .rules
                        .default_size_index()
                        .map(|i| preset.rules.sizes[i].clone())
                })
                .unwrap_or_else(smallest_size);
            let how = StoredHow {
                attach: e.get("attach").and_then(Value::as_bool).unwrap_or(false),
                profile: profile_of(&size),
            };
            let edit = match point(e.get("movedFrom")) {
                Some(from) => HandEdit::Moved {
                    from,
                    to: tip,
                    normal,
                    how,
                },
                None => HandEdit::Added {
                    at: tip,
                    normal,
                    how,
                },
            };
            out.push((model(&e), edit));
        }
        for e in list("removed") {
            if let Some(at) = point(e.get("tip")) {
                out.push((model(&e), HandEdit::Removed { at }));
            }
        }
        for (name, braced) in [("braces", true), ("unbraced", false)] {
            for e in list(name) {
                let (Some(a), Some(b)) = (point(e.get("from")), point(e.get("to"))) else {
                    continue;
                };
                let edit = if braced {
                    HandEdit::Braced { a, b }
                } else {
                    HandEdit::Unbraced { a, b }
                };
                out.push((model(&e), edit));
            }
        }
        out
    }
}
