/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Supports kept as data, one set per model (#145, #197).
//!
//! Each model's supports and raft are a leaf of their own. The document holds
//! the editable support sessions ([`SupportSessions`]): every drawing of a
//! set, by a run, a hand edit or a move, with the mesh it put in the set's
//! leaf and the model as it stood. The session in force for a set is the one
//! that drew the mesh its leaf shows, while its model still stands as it was
//! then: Undo and Redo put an older mesh back and land on its session, and an
//! edit of another set, or of anything else, leaves it in force.
//!
//! A save stores the session in force for each support leaf as a
//! [`SupportDocument`], and the leaf goes into the file without its mesh. On
//! opening, the load worker rebuilds the sessions from the documents and
//! draws their meshes into those leaves (a file saved with every model's
//! supports in one set is split into one set per model), and hands the sets
//! back, so the supports reopen editable. A set that cannot be rebuilt drops
//! its empty leaf, and the scene opens without it.

use std::cell::RefCell;
use std::sync::Arc;

use sc_geom::supports::{
    RestoredSet, SUPPORT_DOCUMENT_VERSION, SUPPORT_GENERATOR, SupportSession, is_support_mesh,
};
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::transform::Transform3D;
use sc_mesh_spatial::SceneSpatial;
use sc_print_glue::SupportOwners;
use sc_project_formats::SupportDocument;
use sc_scene::{NodeId, Scene};

use crate::review::SupportSet;
use crate::scene_document::SceneDocument;

/// One drawing of a model's supports: the session that made the mesh a
/// support leaf shows, and the model as it stood then.
#[derive(Clone, Debug)]
pub(crate) struct DrawnSet {
    /// The leaf that shows the supports.
    pub(crate) leaf: NodeId,
    /// The model they stand on.
    pub(crate) model: NodeId,
    pub(crate) session: Arc<SupportSession>,
    /// The mesh the session drew into the leaf.
    mesh: Arc<IndexedMesh>,
    /// The model's mesh and world transform then.
    model_mesh: Arc<IndexedMesh>,
    pub(crate) model_world: Transform3D,
    /// Where the leaf stood in the world when the session was recorded: the
    /// session's points are world points then. A set carried along on its
    /// leaf's transform (#560) records its session moved with the leaf, so
    /// the leaf's move since then is what still has to be applied.
    pub(crate) leaf_world: Transform3D,
    /// Not in the scene yet: its first tip makes it (#444), and `leaf` is
    /// the model's until then.
    pub(crate) unborn: bool,
}

/// Every drawing of the scene's support sets, oldest first.
pub(crate) type SupportSessions = Vec<DrawnSet>;

/// What the drawings hold in memory, by part (#561): each part's bytes
/// counted once per drawing and once per address (what is really held).
#[cfg(test)]
pub(crate) fn memory_report(sessions: &SupportSessions) -> String {
    use std::collections::{BTreeMap, HashMap};
    let mut all: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
    let mut seen: HashMap<(&'static str, usize), usize> = HashMap::new();
    let mut note = |part: &'static str, at: usize, bytes: usize| {
        let entry = all.entry(part).or_default();
        entry.0 += bytes;
        if seen.insert((part, at), bytes).is_none() {
            entry.1 += bytes;
        }
    };
    let mesh_bytes = |m: &IndexedMesh| m.vertices().len() * 12 + m.faces().len() * 12;
    let mut sdfs = 0;
    for drawn in sessions {
        for (part, at, bytes) in drawn.session.memory_parts() {
            if part == "sdf" {
                sdfs += bytes;
            } else {
                note(part, at, bytes);
            }
        }
        note(
            "support mesh",
            Arc::as_ptr(&drawn.mesh) as usize,
            mesh_bytes(&drawn.mesh),
        );
        note(
            "scene model mesh",
            Arc::as_ptr(&drawn.model_mesh) as usize,
            mesh_bytes(&drawn.model_mesh),
        );
    }
    let mut out = format!("{} drawings, {sdfs} distance fields;", sessions.len());
    for (part, (each, held)) in all {
        out.push_str(&format!(
            " {part} {:.0} MB ({:.0} MB held)",
            each as f64 / 1e6,
            held as f64 / 1e6
        ));
    }
    out
}

/// The model `model` as the drawing of a set records it: its mesh and
/// world transform.
pub(crate) fn model_state(
    spatial: &SceneSpatial,
    model: NodeId,
) -> Option<(Arc<IndexedMesh>, Transform3D)> {
    let mesh = spatial.graph().leaf_mesh_arc(model)?.clone();
    Some((mesh, spatial.leaf(model)?.world_transform()))
}

impl DrawnSet {
    /// The set of `model` its first tip is about to make (#444), holding
    /// `session`.
    pub(crate) fn unborn(
        spatial: &SceneSpatial,
        model: NodeId,
        session: SupportSession,
    ) -> Option<Self> {
        let (model_mesh, model_world) = model_state(spatial, model)?;
        Some(Self {
            leaf: model,
            model,
            session: Arc::new(session),
            mesh: model_mesh.clone(),
            model_mesh,
            model_world,
            leaf_world: Transform3D::Identity,
            unborn: true,
        })
    }

    /// Whether this drawing is the one the scene of `spatial` shows: the
    /// leaf holds its mesh and the model stands as it did.
    fn shown_in(&self, spatial: &SceneSpatial) -> bool {
        spatial
            .graph()
            .leaf_mesh_arc(self.leaf)
            .is_some_and(|mesh| Arc::ptr_eq(mesh, &self.mesh))
            && model_state(spatial, self.model).is_some_and(|(mesh, world)| {
                Arc::ptr_eq(&mesh, &self.model_mesh) && world == self.model_world
            })
    }
}

/// Records `session` as the drawing of the support leaf `leaf`, on `model`,
/// as the scene of `doc` now stands: call it once the edit that put the
/// session's mesh in the leaf is applied. Drawings whose mesh nothing shows
/// or remembers any more (not the scene, not Undo or Redo) are dropped.
pub(crate) fn record(
    doc: &SceneDocument,
    sessions: &RefCell<SupportSessions>,
    leaf: NodeId,
    model: NodeId,
    session: Arc<SupportSession>,
) {
    let drawn = doc
        .with_scene(|spatial| {
            let mesh = spatial.graph().leaf_mesh_arc(leaf)?.clone();
            let (model_mesh, model_world) = model_state(spatial, model)?;
            let leaf_world = spatial.leaf(leaf)?.world_transform();
            Some(DrawnSet {
                leaf,
                model,
                session,
                mesh,
                model_mesh,
                model_world,
                leaf_world,
                unborn: false,
            })
        })
        .flatten();
    let mut sessions = sessions.borrow_mut();
    // Only this list holds such a mesh: no edit can bring it back.
    sessions.retain(|d| Arc::strong_count(&d.mesh) > 1);
    sessions.extend(drawn);
    // A set carried along on its leaf's transform keeps its mesh (#560), so
    // the scene holds the mesh of every drawing it had on the way: past the
    // steps Undo keeps, none of them can come back.
    let mut seen: std::collections::HashMap<NodeId, usize> = std::collections::HashMap::new();
    let mut keep = vec![true; sessions.len()];
    for (k, d) in sessions.iter().enumerate().rev() {
        let n = seen.entry(d.leaf).or_insert(0);
        *n += 1;
        keep[k] = *n <= crate::scene_document::UNDO_STACK_CAP + 1;
    }
    let mut k = 0;
    sessions.retain(|_| {
        k += 1;
        keep[k - 1]
    });
}

/// Lets go of the drawings no step of history can bring back (#560): one
/// whose model no step puts where it stood when it was drawn, and that is
/// not the one in force. Arrange all pressed again joins its steps, and the
/// drawings of the places in the middle go.
pub(crate) fn forget_unreachable(doc: &SceneDocument, sessions: &RefCell<SupportSessions>) {
    let poses = doc.history_transforms();
    let near = |a: &Transform3D, b: &Transform3D| {
        let (a, b) = (affine_of(a), affine_of(b));
        a.linear()
            .iter()
            .flatten()
            .zip(b.linear().iter().flatten())
            .chain(a.translation().iter().zip(b.translation()))
            .all(|(x, y)| (x - y).abs() <= 1e-9)
    };
    doc.with_scene(|spatial| {
        let mut sessions = sessions.borrow_mut();
        // A drawing the one in force repeats, the same mesh with its model
        // where it stands, is that one: only the newest is kept.
        let shown: Vec<usize> = (0..sessions.len())
            .filter(|&k| sessions[k].shown_in(spatial))
            .collect();
        let repeats = |k: usize, d: &DrawnSet| {
            shown.iter().any(|&s| {
                s != k
                    && sessions[s].leaf == d.leaf
                    && Arc::ptr_eq(&sessions[s].mesh, &d.mesh)
                    && near(&sessions[s].model_world, &d.model_world)
            })
        };
        let keep: Vec<bool> = sessions
            .iter()
            .enumerate()
            .map(|(k, d)| {
                if d.unborn || shown.contains(&k) {
                    return true;
                }
                if repeats(k, d) {
                    return false;
                }
                // A model the scene no longer holds may come back as it was.
                let Some(query) = spatial.leaf(d.model) else {
                    return true;
                };
                let parent = query.parent_world();
                near(&query.world_transform(), &d.model_world)
                    || poses.get(&d.model).is_some_and(|ts| {
                        ts.iter().any(|t| near(&parent.compose(t), &d.model_world))
                    })
            })
            .collect();
        let mut k = 0;
        sessions.retain(|_| {
            k += 1;
            keep[k - 1]
        });
    });
}

fn affine_of(t: &Transform3D) -> sc_mesh_core::transform::AffineTransform3D {
    match t {
        Transform3D::Identity => sc_mesh_core::transform::AffineTransform3D::identity(),
        Transform3D::Affine(a) => *a,
    }
}

/// The drawing in force for the support leaf `leaf`: the one whose mesh the
/// leaf shows, while its model stands as it did. `None` when the leaf shows
/// supports no session drew, or its model moved on (a rotation, a scale, a
/// hollow).
pub(crate) fn in_force(
    spatial: &SceneSpatial,
    sessions: &RefCell<SupportSessions>,
    leaf: NodeId,
) -> Option<DrawnSet> {
    sessions
        .borrow()
        .iter()
        .rev()
        .find(|d| d.leaf == leaf && d.shown_in(spatial))
        .cloned()
}

/// The drawing of the support leaf `leaf` that was in force while its model
/// stood at `model_world`, which a live move has since left: the leaf shows
/// its mesh and the model its mesh.
pub(crate) fn in_force_at(
    spatial: &SceneSpatial,
    sessions: &RefCell<SupportSessions>,
    leaf: NodeId,
    model_world: &Transform3D,
) -> Option<DrawnSet> {
    let shown = spatial.graph().leaf_mesh_arc(leaf)?;
    sessions
        .borrow()
        .iter()
        .rev()
        .find(|d| {
            d.leaf == leaf
                && Arc::ptr_eq(shown, &d.mesh)
                && d.model_world == *model_world
                && spatial
                    .graph()
                    .leaf_mesh_arc(d.model)
                    .is_some_and(|mesh| Arc::ptr_eq(mesh, &d.model_mesh))
        })
        .cloned()
}

/// Why the latest drawing of a support set is no longer in force (#408).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StaleWhy {
    /// The model's mesh is another one now: a repair or a hollow.
    ModelMesh,
    /// The supports' own mesh is another one now: a repair.
    SupportsMesh,
    /// The model stands elsewhere.
    ModelPose,
}

impl DrawnSet {
    /// Why this drawing is not the one the scene of `spatial` shows; `None`
    /// when it is, or its model is gone.
    pub(crate) fn stale_why(&self, spatial: &SceneSpatial) -> Option<StaleWhy> {
        let (mesh, world) = model_state(spatial, self.model)?;
        if !Arc::ptr_eq(&mesh, &self.model_mesh) {
            return Some(StaleWhy::ModelMesh);
        }
        let shows = spatial
            .graph()
            .leaf_mesh_arc(self.leaf)
            .is_some_and(|shown| Arc::ptr_eq(shown, &self.mesh));
        if !shows {
            return Some(StaleWhy::SupportsMesh);
        }
        (world != self.model_world).then_some(StaleWhy::ModelPose)
    }
}

/// The latest drawing of the support leaf `leaf`, in force or not: for a
/// set out of date, the session it was last edited in (#408).
pub(crate) fn latest_drawing(
    sessions: &RefCell<SupportSessions>,
    leaf: NodeId,
) -> Option<DrawnSet> {
    sessions
        .borrow()
        .iter()
        .rev()
        .find(|d| d.leaf == leaf)
        .cloned()
}

/// The drawing of the support leaf `leaf` that the scene of `spatial`
/// shows: the latest one whose mesh the leaf holds. Several drawings share
/// a mesh when a set is carried along on its leaf's transform (#560); each
/// records where the leaf stood, so any of them places the set right. The
/// latest drawing when none matches.
pub(crate) fn shown_drawing(
    sessions: &RefCell<SupportSessions>,
    spatial: &SceneSpatial,
    leaf: NodeId,
) -> Option<DrawnSet> {
    let shown = spatial.graph().leaf_mesh_arc(leaf)?;
    let sessions = sessions.borrow();
    let mine = || sessions.iter().rev().filter(|d| d.leaf == leaf);
    mine()
        .find(|d| Arc::ptr_eq(&d.mesh, shown))
        .or_else(|| mine().next())
        .cloned()
}

/// The model the support leaf `leaf` belongs to, whether or not its
/// session is still in force; `None` for supports no session drew.
pub(crate) fn model_of(sessions: &RefCell<SupportSessions>, leaf: NodeId) -> Option<NodeId> {
    sessions
        .borrow()
        .iter()
        .rev()
        .find(|d| d.leaf == leaf)
        .map(|d| d.model)
}

/// The support leaves of the scene that belong to `model`.
pub(crate) fn sets_of_model(
    spatial: &SceneSpatial,
    sessions: &RefCell<SupportSessions>,
    model: NodeId,
) -> Vec<NodeId> {
    support_leaves(spatial)
        .map(|(id, _)| id)
        .filter(|&id| model_of(sessions, id) == Some(model))
        .collect()
}

/// Every support set of the scene in force, in row order.
pub(crate) fn sets_in_force(
    spatial: &SceneSpatial,
    sessions: &RefCell<SupportSessions>,
) -> Vec<DrawnSet> {
    support_leaves(spatial)
        .filter_map(|(id, _)| in_force(spatial, sessions, id))
        .collect()
}

/// Every support leaf of the scene with the model it stands on, when a
/// session drew it, for the slice's scale compensation (#227).
pub(crate) fn support_owners(
    spatial: &SceneSpatial,
    sessions: &RefCell<SupportSessions>,
) -> SupportOwners {
    support_leaves(spatial)
        .map(|(id, _)| (id, model_of(sessions, id)))
        .collect()
}

/// What the review reads of the supports in force (#432): each leaf a
/// session drew, and where its supports touch the model. The one raft for
/// all of a plate (#556) comes along with no contacts and no tip: supports,
/// never a model in its own raft (#606).
pub(crate) fn review_sets(
    spatial: &SceneSpatial,
    sessions: &RefCell<SupportSessions>,
) -> Vec<SupportSet> {
    let rafts = (0..)
        .map_while(|i| spatial.leaf_id_at_index(i))
        .filter(|&id| {
            spatial
                .graph()
                .leaf_mesh_arc(id)
                .is_some_and(|mesh| sc_geom::supports::is_plate_raft(mesh))
        })
        .map(|leaf| SupportSet {
            leaf,
            tip_diameter_mm: 0.0,
            contacts: Vec::new(),
            feet: Vec::new(),
            geometry: false,
        });
    // Supports that came with an imported model (#754): read by their
    // geometry, no model in the raft.
    let imported = (0..)
        .map_while(|i| spatial.leaf_id_at_index(i))
        .filter(|&id| {
            spatial
                .graph()
                .leaf_mesh_arc(id)
                .is_some_and(|mesh| sc_geom::supports::is_imported_supports(mesh))
        })
        .map(|leaf| SupportSet {
            leaf,
            tip_diameter_mm: 0.0,
            contacts: Vec::new(),
            feet: Vec::new(),
            geometry: true,
        });
    sets_in_force(spatial, sessions)
        .into_iter()
        .map(|drawn| SupportSet {
            leaf: drawn.leaf,
            tip_diameter_mm: drawn.session.tip_diameter_mm(),
            contacts: drawn
                .session
                .pieces()
                .into_iter()
                .flat_map(|piece| piece.contacts)
                .collect(),
            feet: drawn.session.feet_on_model(),
            geometry: false,
        })
        .chain(rafts)
        .chain(imported)
        .collect()
}

/// How high the rafts of the scene's support sets reach, mm: the highest raft
/// top of their latest drawings, so a set a move has left behind still counts.
/// 0 without a raft. What the view from under the plate hides (#481).
pub(crate) fn raft_top_mm(spatial: &SceneSpatial, sessions: &RefCell<SupportSessions>) -> f32 {
    support_leaves(spatial)
        .filter_map(|(id, _)| latest_drawing(sessions, id))
        .map(|drawn| drawn.session.raft_top_mm())
        .fold(0.0, f64::max) as f32
}

/// The scene's first support leaf, in row order, and its mesh.
pub(crate) fn support_leaf(spatial: &SceneSpatial) -> Option<(NodeId, Arc<IndexedMesh>)> {
    support_leaves(spatial).next()
}

/// Every leaf of the scene that shows a support mesh, in row order.
pub(crate) fn support_leaves(
    spatial: &SceneSpatial,
) -> impl Iterator<Item = (NodeId, Arc<IndexedMesh>)> + '_ {
    (0..)
        .map_while(|i| spatial.leaf_id_at_index(i))
        .filter_map(|id| {
            let mesh = spatial.graph().leaf_mesh_arc(id)?;
            is_support_mesh(mesh).then(|| (id, mesh.clone()))
        })
}

/// Why a `.bread` save keeps some of a scene's supports as a mesh, which
/// reopens as supports that cannot be edited by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SupportsAsMesh {
    /// No session made these supports for their model as it now is: they
    /// came in as a mesh, or the model changed since they were generated.
    NoSession,
    /// The session was run with settings given outright, which cannot be
    /// made again.
    NoRecipe,
}

/// What a `.bread` save keeps of a scene's supports.
#[derive(Debug, Default)]
pub(crate) struct SupportsToSave {
    /// The supports kept as data, one document per set.
    pub(crate) documents: Vec<SupportDocument>,
    /// Set when the scene shows supports that go into the file as a mesh:
    /// why, for the first such set.
    pub(crate) as_mesh: Option<SupportsAsMesh>,
}

/// The supports to save as data with the scene of `spatial`: a session for
/// each support leaf. The session in force is taken; when edits since leave
/// none in force, the latest drawing of the leaf whose session still fits
/// its model and drew the mesh the leaf shows is. Sets with no such session
/// go in as a mesh, and [`SupportsToSave::as_mesh`] says why.
pub(crate) fn support_documents(doc: &SceneDocument, spatial: &SceneSpatial) -> SupportsToSave {
    let sessions = doc.support_sessions();
    let mut kept = SupportsToSave::default();
    for (leaf, leaf_mesh) in support_leaves(spatial) {
        let drawing = match in_force(spatial, &sessions, leaf) {
            Some(drawn) => Some((drawn.model, drawn.session)),
            None => sessions
                .borrow()
                .iter()
                .rev()
                .filter(|d| d.leaf == leaf)
                .map(|d| (d.model, d.session.clone()))
                .find(|(_, session)| drew(session, spatial, &leaf_mesh)),
        };
        let (model, document) = match drawing.map(|(model, s)| (model, s.to_document())) {
            Some((model, Some(document))) => (model, document),
            missing => {
                let why = match missing {
                    None => SupportsAsMesh::NoSession,
                    Some(_) => SupportsAsMesh::NoRecipe,
                };
                kept.as_mesh.get_or_insert(why);
                continue;
            }
        };
        kept.documents.push(SupportDocument {
            model: Some(model),
            leaf,
            generator: SUPPORT_GENERATOR.to_owned(),
            version: SUPPORT_DOCUMENT_VERSION,
            document,
        });
    }
    kept
}

/// Whether `session` fits its models in `spatial` and draws the mesh the
/// support leaf shows (the same size, as a reopened file would redraw it).
fn drew(session: &SupportSession, spatial: &SceneSpatial, shown: &IndexedMesh) -> bool {
    session.fits_models_of(spatial.graph())
        && session.mesh().ok().flatten().is_some_and(|mesh| {
            mesh.vertices().len() == shown.vertices().len()
                && mesh.faces().len() == shown.faces().len()
        })
}

/// Makes `sets`, a reopened file's rebuilt supports, the editable sessions
/// of the scene `doc` has just installed, drawn into its baseline. Without
/// sets, no session is in force.
/// Counts the times the sets were put down, so a warming begun before
/// cannot leave them warm after (#269).
static PUT_DOWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Every distinct session the drawings hold.
fn distinct_sessions(sessions: &RefCell<SupportSessions>) -> Vec<Arc<SupportSession>> {
    let mut seen: Vec<Arc<SupportSession>> = Vec::new();
    for drawn in sessions.borrow().iter() {
        if !seen.iter().any(|s| Arc::ptr_eq(s, &drawn.session)) {
            seen.push(drawn.session.clone());
        }
    }
    seen
}

/// Lets every drawing's session go of its BVHs and distance fields, outside
/// the Supports tab (#269): editing is all that needs them.
pub(crate) fn put_down_all(sessions: &RefCell<SupportSessions>) {
    PUT_DOWN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dropped: Vec<_> = distinct_sessions(sessions)
        .into_iter()
        .filter_map(|session| session.take_edit_caches())
        .collect();
    if !dropped.is_empty() {
        let _ = std::thread::Builder::new()
            .name("support-drop".into())
            .spawn(move || drop(dropped));
    }
}

/// Builds the BVHs of the sets in force again on a thread of its own, on
/// entering the Supports tab (#269), so the first hand edit is quick. A put
/// down while it runs wins.
pub(crate) fn warm_in_background(doc: &SceneDocument, sessions: &RefCell<SupportSessions>) {
    let in_force: Vec<Arc<SupportSession>> = doc
        .with_scene(|spatial| {
            let leaves: Vec<NodeId> = sessions.borrow().iter().map(|d| d.leaf).collect();
            let mut in_force_now: Vec<Arc<SupportSession>> = Vec::new();
            for leaf in leaves {
                if let Some(drawn) = in_force(spatial, sessions, leaf)
                    && !in_force_now.iter().any(|s| Arc::ptr_eq(s, &drawn.session))
                {
                    in_force_now.push(drawn.session);
                }
            }
            in_force_now
        })
        .unwrap_or_default();
    if in_force.is_empty() {
        return;
    }
    let epoch = PUT_DOWN.load(std::sync::atomic::Ordering::SeqCst);
    let started = std::thread::Builder::new()
        .name("support-warm".into())
        .spawn(move || {
            for session in in_force {
                if PUT_DOWN.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                    return;
                }
                session.warm();
                if PUT_DOWN.load(std::sync::atomic::Ordering::SeqCst) != epoch {
                    session.put_down();
                    return;
                }
            }
        });
    if let Err(err) = started {
        eprintln!("The supports were not made ready for editing: {err}");
    }
}

pub(crate) fn install_sets(doc: &SceneDocument, sets: Vec<RestoredSet>) {
    let sessions = doc.support_sessions();
    sessions.borrow_mut().clear();
    for set in sets {
        record(doc, &sessions, set.leaf, set.model, Arc::new(set.session));
    }
}

/// What rebuilding a file's supports produced.
#[derive(Debug, Default)]
pub(crate) struct RestoredSupports {
    /// The rebuilt sets, their meshes already in the scene.
    pub(crate) sets: Vec<RestoredSet>,
    /// Why some supports could not be rebuilt, one line each. Their leaves
    /// were removed from the scene.
    pub(crate) failures: Vec<String>,
    /// Supports of the earlier engine, made again (#909): how many sets,
    /// and the hand edits that did not come along.
    pub(crate) remade: usize,
    pub(crate) hand_edits_lost: usize,
}

/// Rebuilds the supports `documents` describe on `scene`, off the UI thread:
/// each support document becomes the editable sets of its models, their
/// meshes in place of the empty mesh of its leaf (and new leaves for a file
/// that kept every model's supports in one). A document that cannot be
/// rebuilt (a newer or unknown generator, models that changed, a
/// tessellation that fails) removes its leaf and is reported.
pub(crate) fn restore_supports(
    scene: &mut Scene,
    documents: Vec<SupportDocument>,
) -> RestoredSupports {
    let mut restored = RestoredSupports::default();
    // Copies whose sets were shown as one set's mesh come back so (#561).
    let mut drawings = sc_geom::supports::Drawings::default();
    for document in documents {
        if document.version < SUPPORT_DOCUMENT_VERSION
            && sc_geom::supports::is_support_generator(&document.generator, document.version)
        {
            match remake(scene, &document) {
                Ok(made) => {
                    restored.remade += made.sets.len();
                    restored.hand_edits_lost += made.kept.lost.len() + made.not_kept;
                    restored.sets.extend(made.sets);
                }
                Err(why) => {
                    let _ = scene.remove_leaf(document.leaf);
                    restored.failures.push(why);
                }
            }
            continue;
        }
        match rebuild(scene, &document, &mut drawings) {
            Ok(sets) => restored.sets.extend(sets),
            Err(why) => {
                let _ = scene.remove_leaf(document.leaf);
                restored.failures.push(why);
            }
        }
    }
    restored
}

/// Supports of the earlier engine, made again with this one on the models
/// they stood on, with their options and what was done by hand (#909).
fn remake(
    scene: &mut Scene,
    document: &SupportDocument,
) -> Result<sc_geom::supports::RemadeSets, String> {
    // The support engine on saved input: a panic in it is
    // supports that could not be made again, not a failed open.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        SupportSession::remake_earlier_into(
            scene,
            document.leaf,
            document.version,
            &document.document,
        )
    }))
    .map_err(|_| "the support engine failed while making them again".to_owned())?
    .map_err(|e| e.to_string())
}

fn rebuild(
    scene: &mut Scene,
    document: &SupportDocument,
    drawings: &mut sc_geom::supports::Drawings,
) -> Result<Vec<RestoredSet>, String> {
    if !sc_geom::supports::is_support_generator(&document.generator, document.version) {
        return Err(format!(
            "the supports were made by an unknown generator, \"{}\"",
            document.generator
        ));
    }
    // The support engine on saved input: a panic in it is
    // supports that could not be rebuilt, not a failed open.
    let sets = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        SupportSession::restore_sets_sharing(
            scene,
            document.leaf,
            document.model,
            document.version,
            &document.document,
            drawings,
        )
    }))
    .map_err(|_| "the support engine failed while rebuilding them".to_owned())?
    .map_err(|e| e.to_string())?;
    // Built when the Supports tab opens (#269), not here: outside it the
    // sets hold no BVH or distance field.
    Ok(sets)
}
