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
use crate::run::scene_model_leaves;
use crate::session::hand::HandEdit;
use crate::session::{ModelInput, Recipe, SupportSession};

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

/// The sets drawn so far while a file is read (#561). Every set is drawn on
/// its own: kept for the callers that pass it along.
#[derive(Default, Debug)]
pub struct Drawings;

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
        let (session, leaves) = Self::with_leaves(scene, version, bytes)?;
        let model = model
            .or_else(|| leaves.first().copied())
            .ok_or(RestoreError::ModelsChanged)?;
        session.redraw_into(scene, leaf)?;
        Ok(vec![RestoredSet {
            leaf,
            model,
            session,
        }])
    }

    /// [`Self::restore_sets_into`], over the documents of one file in turn.
    pub fn restore_sets_sharing(
        scene: &mut Scene,
        leaf: NodeId,
        model: Option<NodeId>,
        version: u32,
        bytes: &[u8],
        _drawings: &mut Drawings,
    ) -> Result<Vec<RestoredSet>, RestoreError> {
        Self::restore_sets_into(scene, leaf, model, version, bytes)
    }

    /// Draws the set again into `leaf`, the leaf that shows it.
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
