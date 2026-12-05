/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Split into bodies and Keep only this body (#257), in the Edit menu.
//!
//! Split into bodies turns the selected model into one object per body
//! ([`sc_mesh_core::shells::Bodies`]): a cavity stays with the body around
//! it, and the fragments go together into one object, so nothing is lost.
//! Each object keeps the model's transform and the body's vertices exactly
//! as they were, so nothing moves and the slice is the same. The model
//! goes and the bodies come in one undo entry, where the model stood in the
//! object list.
//!
//! Keep only this body removes the other bodies of the same split, and the
//! supports Breadslicer made for them, in one undo entry. The splits are
//! remembered while the scene is open.
//!
//! - Supports Breadslicer made for the whole model stay as they are: they
//!   still hold every body, so the print is the same. They no longer belong
//!   to one model, so they cannot be edited by hand any more; the person is
//!   told so.
//! - A model hollowed here is not split when it has more than one body: its
//!   hollow and drains belong to the whole model, and a drain added to a
//!   body would hollow it again. The person is told to split before
//!   hollowing.
//! - Generated supports are never split.
//!
//! The lasso in Prepare (#815) splits the selected models by a loop drawn
//! on screen: the bodies wholly inside it, as the camera sees them, go
//! together to an object of their own, and the rest stays as the model, in
//! one undo entry. A body the loop crosses stays. The same rules hold for
//! supports and hollows.
//!
//! The lines tool (#817) looks straight down on the plate: the lines drawn
//! across it cut the plate into zones ([`crate::split_lines::Zones`]), and
//! the bodies of the selected models (with none selected, of every model on
//! the active plate) go to the zone the middle of their footprint stands
//! in, one object per zone. The lines wait while they are drawn, with how
//! many objects they would leave shown; Split (or Enter) applies them all
//! together, in one undo entry.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sc_geom::hollow::bread_hollow_engine::solid::PreparedLasso;
use sc_geom::hollow::bread_hollow_engine::{LassoRegion, Vec3};
use sc_geom::supports::is_any_support_mesh;
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::primitives::FaceIndex;
use sc_mesh_core::shells::{Bodies, BodyKind};
use sc_mesh_core::transform::Transform3D;
use sc_scene::node::{LeafAttachment, LeafPayload, NodeKind, SceneMetadata};
use sc_scene::{MeshResourceId, NodeId, PaintKind, Scene, SurfaceTags, carry_tags};
use sc_scene_edit::SceneEdit;
use slint::ComponentHandle;

use crate::MainWindow;
use crate::error_dialog::{DialogManager, ErrorTexts, InfoTexts};
use crate::i18n::ctr;
use crate::scene_document::{EditNotApplied, SceneDocument, SceneEvent, SceneSubscription};
use crate::selection::{LeafId, Selection};
use crate::split_lines::{Zones, line_groups};
use crate::support_persist::{model_of, sets_of_model, support_leaves};
use crate::viewport::ViewportController;
use crate::workspace_section::allows_layout_tools;

/// How long a split or a keep says what it did in the status bar.
const STATUS_NOTICE_DURATION: Duration = Duration::from_secs(6);

/// The edit that replaces the leaf `leaf` of `graph` with one leaf per
/// body, in `bodies`' order, where `leaf` stood: each with its mesh as a
/// resource of its own, the leaf's transform and the given metadata, at the
/// ids `slots` reserved, and the leaf's paint on the body it lies on. `None`
/// when `leaf` is not a leaf of `graph` or the counts differ.
pub(crate) fn split_edit(
    graph: &Scene,
    leaf: NodeId,
    bodies: Vec<(IndexedMesh, Option<SceneMetadata>)>,
    slots: &[(NodeId, MeshResourceId)],
) -> Option<SceneEdit> {
    if bodies.len() != slots.len() {
        return None;
    }
    let local_transform = graph.node(leaf)?.local_transform;
    let attachment = graph.attachment_of(leaf)?;
    let remove = SceneEdit::remove_leaf_with_gc(graph, leaf)?;
    let paint: Vec<(PaintKind, SurfaceTags)> = graph
        .surface_tags_iter()
        .filter(|(id, _, _)| *id == leaf)
        .map(|(_, kind, tags)| (kind, tags.clone()))
        .collect();
    let mut edits = vec![remove];
    let mut carried = Vec::new();
    for (k, ((mesh, meta), &(node_id, rid))) in bodies.into_iter().zip(slots).enumerate() {
        let mesh = Arc::new(mesh);
        for (kind, tags) in &paint {
            if let Some(tags) = carry_tags(tags, &mesh).tags {
                carried.push(SceneEdit::SetSurfaceTags {
                    node_id,
                    kind: *kind,
                    before: None,
                    after: Some(tags),
                });
            }
        }
        edits.push(SceneEdit::AddMeshResource { rid, mesh });
        edits.push(SceneEdit::AddLeaf {
            node_id,
            attachment: shifted(attachment, k),
            payload: LeafPayload::MeshResource(rid),
            local_transform,
            meta,
        });
    }
    edits.extend(carried);
    Some(SceneEdit::Compound(edits))
}

/// `attachment`, `by` places further along its parent's children.
fn shifted(attachment: LeafAttachment, by: usize) -> LeafAttachment {
    match attachment {
        LeafAttachment::Root { position } => LeafAttachment::Root {
            position: position + by,
        },
        LeafAttachment::Parent { parent, position } => LeafAttachment::Parent {
            parent,
            position: position + by,
        },
    }
}

/// The edit that removes the leaves `leaves` of `graph`, and the mesh
/// resources only they use, as 1 entry; `None` when none of them is a leaf.
pub(crate) fn removal_edit(graph: &Scene, leaves: &[NodeId]) -> Option<SceneEdit> {
    let mut graph = graph.clone();
    let mut edits = Vec::new();
    // Each removal is worked out on the scene the ones before it leave, so
    // a resource two of them share goes with the last.
    for &leaf in leaves {
        if let Some(remove) = SceneEdit::remove_leaf_with_gc(&graph, leaf)
            && remove.apply_to_scene(&mut graph).is_ok()
        {
            edits.push(remove);
        }
    }
    (!edits.is_empty()).then_some(SceneEdit::Compound(edits))
}

/// The name a leaf shows in the object list, without the `(2)` the list
/// adds to repeats: its own, its mesh's, or none.
pub(crate) fn leaf_name(graph: &Scene, leaf: NodeId) -> Option<String> {
    let node = graph.node(leaf)?;
    if let Some(name) = node.meta.as_ref().and_then(|m| m.name.clone()) {
        return Some(name);
    }
    let NodeKind::Leaf(payload) = &node.kind else {
        return None;
    };
    let mesh = match payload {
        LeafPayload::Mesh(mesh) => Some(mesh.as_ref()),
        LeafPayload::MeshResource(rid) => graph.mesh_resource(*rid),
    }?;
    mesh.meta().as_ref().and_then(|m| m.name.clone())
}

/// Which bodies of `mesh` (`bodies`), standing at `world`, the lasso
/// `lasso` holds whole: group 1 for those, 0 for the rest, and how many it
/// crosses, holding part of them.
pub(crate) fn lasso_groups(
    mesh: &IndexedMesh,
    bodies: &Bodies,
    world: &Transform3D,
    lasso: &PreparedLasso,
) -> (Vec<usize>, usize) {
    let inside: Vec<bool> = mesh
        .vertices()
        .iter()
        .map(|&v| {
            let [x, y, z] = world.apply_to_vertex(v).coords();
            lasso.contains(Vec3::new(x, y, z))
        })
        .collect();
    let count = bodies.count();
    let mut all_in = vec![true; count];
    let mut any_in = vec![false; count];
    for (f, face) in mesh.faces().iter().enumerate() {
        let body = bodies.of(FaceIndex::from(f)) as usize;
        for v in face.vertices {
            let held = inside.get(v.get() as usize).copied().unwrap_or(false);
            all_in[body] &= held;
            any_in[body] |= held;
        }
    }
    let groups = all_in.iter().map(|&whole| usize::from(whole)).collect();
    let crossed = all_in
        .iter()
        .zip(&any_in)
        .filter(|&(&whole, &some)| some && !whole)
        .count();
    (groups, crossed)
}

/// The pieces a model splits into, each with the metadata it takes.
type Parts = Vec<(IndexedMesh, Option<SceneMetadata>)>;

/// A model to split, and its pieces.
type SplitPlan = (NodeId, Parts);

/// A model the lines look at: its leaf, what it is, where it stands, and
/// its footprint's corners in world X/Y.
type LineSource = (NodeId, Source, Transform3D, [f32; 2], [f32; 2]);

/// What the lines drawn would split (#817).
struct LinesPlan {
    /// Each model split, with its pieces (empty when they were not made).
    plans: Vec<SplitPlan>,
    /// The models the lines leave whole.
    untouched: Vec<NodeId>,
    /// How many bodies a line crosses.
    crossed: usize,
    /// Whether a model would split but was hollowed as a whole.
    hollowed: bool,
    /// Breadslicer support sets on the models split.
    supports: usize,
    /// How many objects the models looked at make after the split.
    objects: usize,
}

/// The model to split, as the scene has it.
struct Source {
    mesh: Arc<IndexedMesh>,
    meta: Option<SceneMetadata>,
    name: Option<String>,
    /// Breadslicer support sets made for it.
    supports: usize,
}

pub(crate) struct SplitBodies {
    ui: slint::Weak<MainWindow>,
    document: Rc<SceneDocument>,
    dialogs: Rc<DialogManager>,
    ctrl: Rc<ViewportController>,
    /// The leaves each split made, while the scene is open.
    splits: RefCell<Vec<Vec<NodeId>>>,
    /// The bodies of the meshes the lines tool looked at last, so a line
    /// drawn after another does not find them again (#817).
    bodies: RefCell<Vec<(std::sync::Weak<IndexedMesh>, Rc<Bodies>)>>,
    status_timer: slint::Timer,
    subscription: RefCell<Option<SceneSubscription>>,
}

impl SplitBodies {
    /// Wires the Edit menu's Split into bodies and Keep only this body, and
    /// returns the driver, which the caller keeps alive for the window's
    /// lifetime.
    pub(crate) fn install(
        ui: &MainWindow,
        document: Rc<SceneDocument>,
        dialogs: Rc<DialogManager>,
        ctrl: Rc<ViewportController>,
    ) -> Rc<Self> {
        let run = Rc::new(Self {
            ui: ui.as_weak(),
            document,
            dialogs,
            ctrl,
            splits: RefCell::new(Vec::new()),
            bodies: RefCell::new(Vec::new()),
            status_timer: slint::Timer::default(),
            subscription: RefCell::new(None),
        });
        {
            let run = run.clone();
            ui.on_split_bodies_requested(move || run.split());
        }
        {
            let run = run.clone();
            ui.on_keep_only_body_requested(move || run.keep_only());
        }
        {
            let weak = Rc::downgrade(&run);
            run.ctrl.set_split_lasso_handler(Rc::new(move |region| {
                if let Some(run) = weak.upgrade() {
                    run.lasso_split(region);
                }
            }));
        }
        {
            let weak = Rc::downgrade(&run);
            run.ctrl.set_split_lines_handler(Rc::new(move |lines| {
                if let Some(run) = weak.upgrade() {
                    run.lines_preview(lines);
                }
            }));
        }
        {
            let weak = Rc::downgrade(&run);
            ui.on_split_lines_apply(move || {
                if let Some(run) = weak.upgrade() {
                    run.lines_apply();
                }
            });
        }
        {
            let weak = Rc::downgrade(&run);
            ui.on_split_lines_drop_last(move || {
                if let Some(run) = weak.upgrade() {
                    run.ctrl.drop_last_line();
                }
            });
        }
        {
            let weak = Rc::downgrade(&run);
            ui.on_split_lines_drop_all(move || {
                if let Some(run) = weak.upgrade() {
                    run.ctrl.drop_lines();
                }
            });
        }
        let weak = Rc::downgrade(&run);
        let subscription = run.document.subscribe(move |event| {
            if let Some(run) = weak.upgrade() {
                run.on_scene_event(event);
            }
        });
        *run.subscription.borrow_mut() = Some(subscription);
        run
    }

    fn on_scene_event(&self, event: SceneEvent) {
        match event {
            SceneEvent::Installed | SceneEvent::Cleared => {
                self.splits.borrow_mut().clear();
                self.refresh();
            }
            SceneEvent::SelectionChanged | SceneEvent::Restructured => self.refresh(),
            _ => {}
        }
    }

    /// Mirrors whether Keep only this body applies to the selection.
    fn refresh(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let can = self
                .document
                .selection_primary_node_id()
                .is_some_and(|leaf| !self.other_bodies(leaf).is_empty());
            ui.set_can_keep_only_body(can);
        }
    }

    /// The other bodies of the split `leaf` came from that the scene still
    /// holds; none when `leaf` came from no split.
    fn other_bodies(&self, leaf: NodeId) -> Vec<NodeId> {
        let splits = self.splits.borrow();
        let Some(split) = splits.iter().rev().find(|s| s.contains(&leaf)) else {
            return Vec::new();
        };
        self.document
            .with_scene(|spatial| {
                let graph = spatial.graph();
                split
                    .iter()
                    .copied()
                    .filter(|&id| id != leaf && graph.leaf_mesh_arc(id).is_some())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether the window lets the layout be edited now: a scene is open in
    /// the Transform tab, nothing is loading or being repaired, and no move
    /// is under way.
    fn allowed(&self, ui: &MainWindow) -> bool {
        !ui.get_loading()
            && !ui.get_repairing_in_progress()
            && allows_layout_tools(ui.get_workspace_section())
            && !self.ctrl.is_mid_gesture()
    }

    fn split(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.allowed(&ui) {
            return;
        }
        let Some(leaf) = self.document.selection_primary_node_id() else {
            return;
        };
        let started = Instant::now();
        let sessions = self.document.support_sessions();
        let Some(source) = self
            .document
            .with_scene(|spatial| {
                let graph = spatial.graph();
                Some(Source {
                    mesh: graph.leaf_mesh_arc(leaf)?.clone(),
                    meta: graph.node(leaf)?.meta.clone(),
                    name: leaf_name(graph, leaf),
                    supports: sets_of_model(spatial, &sessions, leaf).len(),
                })
            })
            .flatten()
        else {
            return;
        };
        if is_any_support_mesh(&source.mesh) {
            self.dialogs.show_info(|| InfoTexts {
                heading: ctr!("SplitBodies", "Split into bodies"),
                message: ctr!(
                    "SplitBodies",
                    "Supports are not split into bodies. Select a model to split it."
                ),
                details: Default::default(),
            });
            return;
        }
        let bodies = Bodies::of_mesh(&source.mesh);
        if bodies.count() < 2 {
            self.dialogs.show_info(|| InfoTexts {
                heading: ctr!("SplitBodies", "Split into bodies"),
                message: ctr!(
                    "SplitBodies",
                    "This object is a single body, so there is nothing to split."
                ),
                details: Default::default(),
            });
            return;
        }
        let hollowed = self
            .document
            .hollows()
            .borrow()
            .iter()
            .any(|h| Arc::ptr_eq(&h.hollow, &source.mesh));
        if hollowed {
            self.dialogs.show_info(|| InfoTexts {
                heading: ctr!("SplitBodies", "Split into bodies"),
                message: ctr!(
                    "SplitBodies",
                    "This object was hollowed as a whole, so it is not split: its hollow and drains belong to the whole object. Undo the hollow, split the object, and hollow the bodies you keep."
                ),
                details: Default::default(),
            });
            return;
        }
        let fragments_name = ctr!(
            "SplitBodies",
            "{} fragments",
            source
                .name
                .clone()
                .unwrap_or_else(|| ctr!("SplitBodies", "Object").to_string())
        )
        .to_string();
        let parts: Parts = bodies
            .meshes(&source.mesh)
            .into_iter()
            .zip(bodies.bodies())
            .map(|(mesh, body)| {
                let meta = match body.kind {
                    BodyKind::Solid => source.meta.clone(),
                    BodyKind::Fragments => Some(SceneMetadata {
                        name: Some(fragments_name.clone()),
                        comment: source.meta.as_ref().and_then(|m| m.comment.clone()),
                    }),
                };
                (mesh, meta)
            })
            .collect();
        let count = parts.len();
        let slots = self.document.allocate_leaf_slots(count);
        let Some(edit) = self
            .document
            .with_scene(|spatial| split_edit(spatial.graph(), leaf, parts, &slots))
            .flatten()
        else {
            return;
        };
        match self.document.apply_edit(edit.clone()) {
            Ok(()) => {
                self.document.push_edit(edit);
                let leaves: Vec<NodeId> = slots.iter().map(|&(id, _)| id).collect();
                self.document
                    .set_selection(Selection::One(LeafId(leaves[0])));
                self.splits.borrow_mut().push(leaves);
                self.refresh();
                crate::breadcrumbs::note(&format!(
                    "split into {count} bodies in {:.0} ms",
                    started.elapsed().as_secs_f64() * 1e3
                ));
                self.show_status(ctr!(
                    "SplitBodies",
                    "Split into 1 object.",
                    "Split into {n} objects.",
                    count
                ));
                if source.supports > 0 {
                    self.dialogs.show_info(|| InfoTexts {
                        heading: ctr!("SplitBodies", "Split into bodies"),
                        message: ctr!(
                            "SplitBodies",
                            "The supports of this object stay as they were, so the print does not change. They no longer belong to one model, so they cannot be edited by hand: generate supports for the bodies you keep to replace them."
                        ),
                        details: Default::default(),
                    });
                }
            }
            Err(EditNotApplied::NoSceneLoaded) => {}
            Err(EditNotApplied::Rejected(error)) => self.show_rejected(error.to_string()),
        }
    }

    /// The lasso in Prepare closed (#815): the selected models' bodies
    /// wholly inside `region` go to an object of their own.
    fn lasso_split(&self, region: LassoRegion) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.allowed(&ui) {
            return;
        }
        let Some(lasso) = region.prepared() else {
            return;
        };
        let started = Instant::now();
        let leaves = self.document.selection_node_ids();
        let sessions = self.document.support_sessions();
        let sources: Vec<(NodeId, Source, Transform3D)> = self
            .document
            .with_scene(|spatial| {
                let graph = spatial.graph();
                leaves
                    .iter()
                    .filter_map(|&leaf| {
                        let mesh = graph.leaf_mesh_arc(leaf)?.clone();
                        if is_any_support_mesh(&mesh) {
                            return None;
                        }
                        let world = graph.world_transform_of(leaf).ok()?;
                        let source = Source {
                            meta: graph.node(leaf)?.meta.clone(),
                            name: leaf_name(graph, leaf),
                            supports: sets_of_model(spatial, &sessions, leaf).len(),
                            mesh,
                        };
                        Some((leaf, source, world))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if sources.is_empty() {
            self.show_status(ctr!(
                "SplitBodies",
                "Select the model whose parts the lasso should split."
            ));
            return;
        }
        let hollows: Vec<Arc<IndexedMesh>> = self
            .document
            .hollows()
            .borrow()
            .iter()
            .map(|h| h.hollow.clone())
            .collect();
        let mut plans = Vec::new();
        let mut crossed = 0;
        let mut hollowed = false;
        let mut supports = 0;
        for (leaf, source, world) in sources {
            let bodies = Bodies::of_mesh(&source.mesh);
            let (groups, crosses) = lasso_groups(&source.mesh, &bodies, &world, &lasso);
            crossed += crosses;
            let taken = groups.iter().filter(|&&g| g == 1).count();
            if taken == 0 || taken == groups.len() {
                continue;
            }
            if hollows.iter().any(|h| Arc::ptr_eq(h, &source.mesh)) {
                hollowed = true;
                continue;
            }
            supports += source.supports;
            let meshes = bodies.grouped_meshes(&source.mesh, &groups, 2);
            let parts: Parts = meshes
                .into_iter()
                .map(|mesh| (mesh, source.meta.clone()))
                .collect();
            plans.push((leaf, parts));
        }
        if plans.is_empty() {
            let text = if hollowed {
                ctr!(
                    "SplitBodies",
                    "This object was hollowed as a whole, so it is not split: undo the hollow, split the object, and hollow the parts you keep."
                )
            } else if crossed > 0 {
                ctr!(
                    "SplitBodies",
                    "Nothing was split: the loop crosses 1 part and holds none whole.",
                    "Nothing was split: the loop crosses {n} parts and holds none whole.",
                    crossed
                )
            } else {
                ctr!(
                    "SplitBodies",
                    "Nothing was split: the loop holds none of the parts of the selected model, or all of them."
                )
            };
            self.show_status(text);
            return;
        }
        let Some(made) = self.apply_splits(plans) else {
            return;
        };
        let taken: Vec<LeafId> = made.iter().map(|parts| LeafId(parts[1])).collect();
        let count = taken.len();
        self.document.set_selection(Selection::of(taken));
        self.refresh();
        ui.set_split_lasso_tool(false);
        crate::breadcrumbs::note(&format!(
            "lasso split {count} objects in {:.0} ms, {crossed} parts crossed",
            started.elapsed().as_secs_f64() * 1e3
        ));
        let text = if crossed > 0 {
            ctr!(
                "SplitBodies",
                "Split what the loop holds into its own object. 1 part the loop crosses stayed.",
                "Split what the loop holds into its own object. {n} parts the loop crosses stayed.",
                crossed
            )
        } else {
            ctr!(
                "SplitBodies",
                "Split what the loop holds into its own object."
            )
        };
        self.show_status(text);
        self.tell_supports_stay(supports);
    }

    /// Replaces each model of `plans` with its parts, in one undo entry,
    /// and remembers the splits. The leaves each split made, in order;
    /// `None` when nothing could be applied (and the person was told).
    fn apply_splits(&self, plans: Vec<SplitPlan>) -> Option<Vec<Vec<NodeId>>> {
        let sizes: Vec<usize> = plans.iter().map(|(_, parts)| parts.len()).collect();
        let slots = self.document.allocate_leaf_slots(sizes.iter().sum());
        let mut chunks = Vec::with_capacity(sizes.len());
        let mut at = 0;
        for &size in &sizes {
            chunks.push(&slots[at..at + size]);
            at += size;
        }
        let edit = self
            .document
            .with_scene(|spatial| {
                // Each split is worked out on the scene the ones before it
                // leave, so their places in the list stay right.
                let mut graph = spatial.graph().clone();
                let mut edits = Vec::new();
                for ((leaf, parts), slots) in plans.into_iter().zip(&chunks) {
                    let edit = split_edit(&graph, leaf, parts, slots)?;
                    edit.apply_to_scene(&mut graph).ok()?;
                    edits.push(edit);
                }
                Some(SceneEdit::Compound(edits))
            })
            .flatten()?;
        match self.document.apply_edit(edit.clone()) {
            Ok(()) => {
                self.document.push_edit(edit);
                let made: Vec<Vec<NodeId>> = chunks
                    .iter()
                    .map(|chunk| chunk.iter().map(|(id, _)| *id).collect())
                    .collect();
                self.splits.borrow_mut().extend(made.iter().cloned());
                self.refresh();
                Some(made)
            }
            Err(EditNotApplied::NoSceneLoaded) => None,
            Err(EditNotApplied::Rejected(error)) => {
                self.show_rejected(error.to_string());
                None
            }
        }
    }

    /// After a split that left Breadslicer supports on their models: says
    /// they stay as they were.
    fn tell_supports_stay(&self, supports: usize) {
        if supports > 0 {
            self.dialogs.show_info(|| InfoTexts {
                heading: ctr!("SplitBodies", "Split into bodies"),
                message: ctr!(
                    "SplitBodies",
                    "The supports of this object stay as they were, so the print does not change. They no longer belong to one model, so they cannot be edited by hand: generate supports for the bodies you keep to replace them."
                ),
                details: Default::default(),
            });
        }
    }

    /// The bodies of `mesh`, found once while the mesh lives.
    fn bodies_of(&self, mesh: &Arc<IndexedMesh>) -> Rc<Bodies> {
        let mut cache = self.bodies.borrow_mut();
        cache.retain(|(m, _)| m.strong_count() > 0);
        let found = cache
            .iter()
            .find(|(m, _)| m.upgrade().is_some_and(|m| Arc::ptr_eq(&m, mesh)))
            .map(|(_, bodies)| bodies.clone());
        if let Some(bodies) = found {
            return bodies;
        }
        let bodies = Rc::new(Bodies::of_mesh(mesh));
        cache.push((Arc::downgrade(mesh), bodies.clone()));
        bodies
    }

    /// The lines drawn and not applied changed (#817): the tool says how
    /// many there are and how many objects they would leave.
    fn lines_preview(&self, lines: &[Vec<[f32; 2]>]) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.set_split_lines_count(lines.len() as i32);
        let note = if lines.is_empty() {
            ctr!(
                "SplitBodies",
                "Draw the lines between the parts: they split together when you press Split."
            )
            .to_string()
        } else {
            match self.plan_lines(lines, false) {
                Ok(plan) if !plan.plans.is_empty() => ctr!(
                    "SplitBodies",
                    "1 object will be left.",
                    "{n} objects will be left.",
                    plan.objects
                )
                .to_string(),
                Ok(_) => ctr!(
                    "SplitBodies",
                    "These lines split nothing yet: every part stands on the same side."
                )
                .to_string(),
                Err(text) => text,
            }
        };
        ui.set_split_lines_note(note.into());
    }

    /// Split (or Enter) with the lines tool (#817): every line drawn splits
    /// the models together, in one undo entry, and the tool is put away.
    fn lines_apply(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.allowed(&ui) {
            return;
        }
        let lines = self.ctrl.take_lines();
        if lines.is_empty() {
            return;
        }
        ui.set_split_lines_tool(false);
        self.lines_split(&lines);
    }

    /// What the lines `lines` drawn across the plate would split (#817):
    /// the bodies of the selected models, or of every model on the active
    /// plate with none selected, go to the zones the lines cut the plate
    /// into. The meshes of the pieces are made only when `make` holds. The
    /// line that says why nothing can be split, as the error.
    fn plan_lines(&self, lines: &[Vec<[f32; 2]>], make: bool) -> Result<LinesPlan, String> {
        let selected = self.document.selection_node_ids();
        let volume = self.ctrl.build_volume();
        let plates = self.document.plates();
        let sessions = self.document.support_sessions();
        let sources: Vec<LineSource> = self
            .document
            .with_scene(|spatial| {
                let graph = spatial.graph();
                let leaves: Vec<NodeId> = if selected.is_empty() {
                    (0..)
                        .map_while(|i| spatial.leaf_id_at_index(i))
                        .filter(|&leaf| {
                            crate::plate_layout::plate_of_leaf(spatial, &volume, plates, leaf)
                                == Some(plates.active())
                        })
                        .collect()
                } else {
                    selected.clone()
                };
                leaves
                    .into_iter()
                    .filter_map(|leaf| {
                        let mesh = graph.leaf_mesh_arc(leaf)?.clone();
                        if is_any_support_mesh(&mesh) {
                            return None;
                        }
                        let world = graph.world_transform_of(leaf).ok()?;
                        let query = spatial.leaf(leaf)?;
                        let aabb = query.transformed_aabb(query.world_transform())?;
                        let (lo, hi) = (aabb.min().coords(), aabb.max().coords());
                        let source = Source {
                            meta: graph.node(leaf)?.meta.clone(),
                            name: leaf_name(graph, leaf),
                            supports: sets_of_model(spatial, &sessions, leaf).len(),
                            mesh,
                        };
                        Some((leaf, source, world, [lo[0], lo[1]], [hi[0], hi[1]]))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if sources.is_empty() {
            return Err(ctr!(
                "SplitBodies",
                "There is no model on this plate for the lines to split."
            )
            .to_string());
        }
        // The zones cover the active plate and every model to split, with
        // room around.
        let at = crate::plates::offset(&volume, plates.active());
        let (plate_lo, plate_hi) = (volume.envelope_min_mm() + at, volume.envelope_max_mm() + at);
        let mut lo = [plate_lo.x, plate_lo.y];
        let mut hi = [plate_hi.x, plate_hi.y];
        for (_, _, _, a, b) in &sources {
            lo = [lo[0].min(a[0]), lo[1].min(a[1])];
            hi = [hi[0].max(b[0]), hi[1].max(b[1])];
        }
        let margin = 5.0;
        let Some(zones) = Zones::of_strokes(
            lines,
            [lo[0] - margin, lo[1] - margin],
            [hi[0] + margin, hi[1] + margin],
        ) else {
            return Err(ctr!(
                "SplitBodies",
                "These lines are too short to split anything."
            )
            .to_string());
        };
        let hollows: Vec<Arc<IndexedMesh>> = self
            .document
            .hollows()
            .borrow()
            .iter()
            .map(|h| h.hollow.clone())
            .collect();
        let mut plan = LinesPlan {
            plans: Vec::new(),
            untouched: Vec::new(),
            crossed: 0,
            hollowed: false,
            supports: 0,
            objects: 0,
        };
        for (leaf, source, world, _, _) in sources {
            let bodies = self.bodies_of(&source.mesh);
            let (groups, count, crosses) = line_groups(&source.mesh, &bodies, &world, &zones);
            if count < 2 {
                plan.untouched.push(leaf);
                plan.objects += 1;
                continue;
            }
            if hollows.iter().any(|h| Arc::ptr_eq(h, &source.mesh)) {
                plan.hollowed = true;
                plan.untouched.push(leaf);
                plan.objects += 1;
                continue;
            }
            plan.crossed += crosses;
            plan.supports += source.supports;
            plan.objects += count;
            let parts: Parts = if make {
                bodies
                    .grouped_meshes(&source.mesh, &groups, count)
                    .into_iter()
                    .map(|mesh| (mesh, source.meta.clone()))
                    .collect()
            } else {
                Vec::new()
            };
            plan.plans.push((leaf, parts));
        }
        Ok(plan)
    }

    /// The lines `lines` drawn with the lines tool split the models they
    /// cut, together, in one undo entry (#817).
    fn lines_split(&self, lines: &[Vec<[f32; 2]>]) {
        let started = Instant::now();
        let selected = self.document.selection_node_ids();
        let plan = match self.plan_lines(lines, true) {
            Ok(plan) => plan,
            Err(text) => {
                self.show_status(text.into());
                return;
            }
        };
        if plan.plans.is_empty() {
            let text = if plan.hollowed {
                ctr!(
                    "SplitBodies",
                    "This object was hollowed as a whole, so it is not split: undo the hollow, split the object, and hollow the parts you keep."
                )
            } else {
                ctr!(
                    "SplitBodies",
                    "Nothing was split: every part stands on the same side of the lines."
                )
            };
            self.show_status(text);
            return;
        }
        let Some(made) = self.apply_splits(plan.plans) else {
            return;
        };
        let count: usize = made.iter().map(Vec::len).sum();
        if !selected.is_empty() {
            // What was selected stays selected: the pieces in place of the
            // models split.
            let mut keep: Vec<LeafId> = plan
                .untouched
                .into_iter()
                .filter(|leaf| selected.contains(leaf))
                .map(LeafId)
                .collect();
            keep.extend(made.iter().flatten().map(|&id| LeafId(id)));
            self.document.set_selection(Selection::of(keep));
            self.refresh();
        }
        crate::breadcrumbs::note(&format!(
            "{} lines split into {count} objects in {:.0} ms, {} parts crossed",
            lines.len(),
            started.elapsed().as_secs_f64() * 1e3,
            plan.crossed
        ));
        let text = if plan.crossed > 0 {
            ctr!(
                "SplitBodies",
                "Split into 1 object. Parts a line crosses went to the side their middle is on.",
                "Split into {n} objects. Parts a line crosses went to the side their middle is on.",
                count
            )
        } else {
            ctr!(
                "SplitBodies",
                "Split into 1 object.",
                "Split into {n} objects.",
                count
            )
        };
        self.show_status(text);
        self.tell_supports_stay(plan.supports);
    }

    fn keep_only(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if !self.allowed(&ui) {
            return;
        }
        let Some(leaf) = self.document.selection_primary_node_id() else {
            return;
        };
        let others = self.other_bodies(leaf);
        if others.is_empty() {
            return;
        }
        let sessions = self.document.support_sessions();
        let Some(edit) = self
            .document
            .with_scene(|spatial| {
                // The support sets made for the bodies that go, found in one
                // pass: a split can leave hundreds of bodies.
                let mut leaves = others.clone();
                leaves.extend(support_leaves(spatial).map(|(id, _)| id).filter(|&id| {
                    model_of(&sessions, id).is_some_and(|model| others.contains(&model))
                }));
                removal_edit(spatial.graph(), &leaves)
            })
            .flatten()
        else {
            return;
        };
        match self.document.apply_edit(edit.clone()) {
            Ok(()) => {
                self.document.push_edit(edit);
                self.refresh();
                self.show_status(ctr!(
                    "SplitBodies",
                    "Kept this body and removed 1 other.",
                    "Kept this body and removed {n} others.",
                    others.len()
                ));
            }
            Err(EditNotApplied::NoSceneLoaded) => {}
            Err(EditNotApplied::Rejected(error)) => self.show_rejected(error.to_string()),
        }
    }

    fn show_rejected(&self, details: String) {
        self.dialogs.show_error(move || ErrorTexts {
            heading: ctr!("ErrorDialog", "Edit failed"),
            context: None,
            message: ctr!(
                "ErrorDialog",
                "The scene rejected the last edit; nothing was changed."
            ),
            details: details.clone().into(),
        });
    }

    /// Shows `text` in the status bar in place of its hint for a few
    /// seconds; a newer note restarts the time.
    fn show_status(&self, text: slint::SharedString) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        ui.set_status_notice(text);
        let ui_weak = self.ui.clone();
        self.status_timer.start(
            slint::TimerMode::SingleShot,
            STATUS_NOTICE_DURATION,
            move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_status_notice(Default::default());
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use sc_mesh_core::primitives::{IndexedTriangle, Vertex};
    use sc_mesh_core::transform::{AffineTransform3D, Transform3D};

    use super::*;

    /// 2 boxes apart, as one mesh: 12 faces each.
    fn two_boxes() -> IndexedMesh {
        let mut vertices = Vec::new();
        let mut faces = Vec::new();
        for (min, size) in [([0.0f32; 3], 10.0f32), ([20.0, 0.0, 0.0], 5.0)] {
            let base = vertices.len() as u32;
            for k in 0..8u32 {
                let pick =
                    |bit: u32, axis: usize| min[axis] + if k & bit != 0 { size } else { 0.0 };
                vertices.push(Vertex::new([pick(1, 0), pick(2, 1), pick(4, 2)]));
            }
            for [a, b, c] in [
                [0, 2, 1],
                [1, 2, 3],
                [4, 5, 6],
                [5, 7, 6],
                [0, 1, 4],
                [1, 5, 4],
                [2, 6, 3],
                [3, 6, 7],
                [0, 4, 2],
                [2, 4, 6],
                [1, 3, 5],
                [3, 7, 5],
            ] {
                faces.push(IndexedTriangle::from_raw_indices([
                    a + base,
                    b + base,
                    c + base,
                ]));
            }
        }
        IndexedMesh::new(None, vertices, faces)
    }

    /// A scene with a root leaf before and after the model, and the model
    /// moved, as a mesh resource.
    fn scene() -> (Scene, NodeId) {
        let mut graph = Scene::new();
        let lone = |graph: &mut Scene| {
            let rid = graph.add_mesh_resource(IndexedMesh::new(None, Vec::new(), Vec::new()));
            let id = graph
                .add_leaf(None, Transform3D::Identity, LeafPayload::MeshResource(rid))
                .expect("leaf");
            graph.add_root(id).expect("root");
        };
        lone(&mut graph);
        let rid = graph.add_mesh_resource(two_boxes());
        let model = graph
            .add_leaf(
                Some(SceneMetadata {
                    name: Some("Mini".to_owned()),
                    comment: None,
                }),
                Transform3D::Affine(AffineTransform3D::from_translation([3.0, 4.0, 5.0])),
                LeafPayload::MeshResource(rid),
            )
            .expect("leaf");
        graph.add_root(model).expect("root");
        lone(&mut graph);
        (graph, model)
    }

    fn split(graph: &mut Scene, model: NodeId) -> (SceneEdit, Vec<NodeId>) {
        let mesh = graph.leaf_mesh_arc(model).expect("model").clone();
        let bodies = Bodies::of_mesh(&mesh);
        let parts: Vec<_> = bodies
            .meshes(&mesh)
            .into_iter()
            .map(|m| (m, graph.node(model).and_then(|n| n.meta.clone())))
            .collect();
        let slots: Vec<_> = (0..parts.len())
            .map(|_| {
                (
                    graph.allocate_unbound_node_id(),
                    graph.allocate_unbound_mesh_resource_id(),
                )
            })
            .collect();
        let edit = split_edit(graph, model, parts, &slots).expect("edit");
        (edit, slots.iter().map(|&(id, _)| id).collect())
    }

    #[test]
    fn a_split_puts_each_body_where_the_model_stood_and_undoes_exactly() {
        let (mut graph, model) = scene();
        let (edit, leaves) = split(&mut graph, model);
        let before = graph.clone();
        edit.apply_to_scene(&mut graph).expect("applies");
        assert_eq!(leaves.len(), 2);
        assert!(graph.node(model).is_none());
        // In the model's place among the roots, the bigger body first.
        assert_eq!(graph.roots()[1..3], leaves[..]);
        assert_eq!(graph.roots().len(), 4);
        for &leaf in &leaves {
            let node = graph.node(leaf).expect("leaf");
            assert_eq!(
                node.local_transform,
                before.node(model).expect("model").local_transform
            );
            assert_eq!(
                node.meta.as_ref().and_then(|m| m.name.as_deref()),
                Some("Mini")
            );
        }
        let faces: Vec<usize> = leaves
            .iter()
            .map(|&l| graph.leaf_mesh_arc(l).expect("mesh").faces().len())
            .collect();
        assert_eq!(faces, [12, 12]);
        assert_eq!(
            graph.leaf_mesh_arc(leaves[0]).expect("mesh").vertices()[7].coords(),
            [10.0, 10.0, 10.0]
        );

        let after = graph.clone();
        edit.inverse().apply_to_scene(&mut graph).expect("undoes");
        assert_eq!(graph, before);
        edit.apply_to_scene(&mut graph).expect("redoes");
        assert_eq!(graph, after);
    }

    #[test]
    fn a_split_of_a_parented_leaf_stays_under_its_parent() {
        let mut graph = Scene::new();
        let group = graph.add_group(None, Transform3D::Identity);
        graph.add_root(group).expect("root");
        let rid = graph.add_mesh_resource(two_boxes());
        let model = graph
            .add_leaf(None, Transform3D::Identity, LeafPayload::MeshResource(rid))
            .expect("leaf");
        graph.add_child(group, model).expect("child");
        let (edit, leaves) = split(&mut graph, model);
        let before = graph.clone();
        edit.apply_to_scene(&mut graph).expect("applies");
        for (k, &leaf) in leaves.iter().enumerate() {
            assert_eq!(
                graph.attachment_of(leaf),
                Some(LeafAttachment::Parent {
                    parent: group,
                    position: k
                })
            );
        }
        edit.inverse().apply_to_scene(&mut graph).expect("undoes");
        assert_eq!(graph, before);
    }

    /// A loop drawn looking straight down, around the square from `lo` to
    /// `hi` in X and Y.
    fn loop_from_above(lo: [f32; 2], hi: [f32; 2]) -> PreparedLasso {
        LassoRegion {
            perspective: false,
            origin: [0.0, 0.0, 100.0],
            u: [1.0, 0.0, 0.0],
            v: [0.0, 1.0, 0.0],
            w: [0.0, 0.0, -1.0],
            polygon: vec![
                [lo[0], lo[1]],
                [hi[0], lo[1]],
                [hi[0], hi[1]],
                [lo[0], hi[1]],
            ],
            depth: None,
        }
        .prepared()
        .expect("a loop")
    }

    #[test]
    fn a_line_between_the_bodies_splits_them_where_they_stand() {
        let (graph, model) = scene();
        let mesh = graph.leaf_mesh_arc(model).expect("model").clone();
        let bodies = Bodies::of_mesh(&mesh);
        let world = graph.world_transform_of(model).expect("world");
        let area = ([-20.0, -20.0], [60.0, 40.0]);
        // The model stands 3 mm along X: the big box spans 3 to 13, the
        // small one 23 to 28. A short line between them still splits.
        let between = Zones::of_stroke(&[[18.0, 2.0], [18.0, 8.0]], area.0, area.1).expect("zones");
        let (groups, count, crossed) = line_groups(&mesh, &bodies, &world, &between);
        assert_eq!((groups, count, crossed), (vec![0, 1], 2, 0));
        // Through the small box, off its middle: it goes with the side of
        // its middle, and is told as crossed.
        let through =
            Zones::of_stroke(&[[24.0, -5.0], [24.0, 15.0]], area.0, area.1).expect("zones");
        let (groups, count, crossed) = line_groups(&mesh, &bodies, &world, &through);
        assert_eq!((groups, count, crossed), (vec![0, 1], 2, 1));
        // Past both: one group, nothing to split.
        let past = Zones::of_stroke(&[[40.0, -5.0], [40.0, 15.0]], area.0, area.1).expect("zones");
        let (_, count, _) = line_groups(&mesh, &bodies, &world, &past);
        assert_eq!(count, 1);
    }

    #[test]
    fn a_lasso_takes_the_bodies_it_holds_whole_where_they_stand() {
        let (mut graph, model) = scene();
        let mesh = graph.leaf_mesh_arc(model).expect("model").clone();
        let bodies = Bodies::of_mesh(&mesh);
        let world = graph.world_transform_of(model).expect("world");
        // The model stands 3 mm along X: the small box spans 23 to 28.
        let (groups, crossed) = lasso_groups(
            &mesh,
            &bodies,
            &world,
            &loop_from_above([22.0, 0.0], [30.0, 12.0]),
        );
        assert_eq!((groups.clone(), crossed), (vec![0, 1], 0));
        // Where the model was before the move, the loop cuts the small box.
        let (cut, crossed) = lasso_groups(
            &mesh,
            &bodies,
            &world,
            &loop_from_above([19.0, 0.0], [24.0, 12.0]),
        );
        assert_eq!((cut, crossed), (vec![0, 0], 1));

        let parts: Vec<_> = bodies
            .grouped_meshes(&mesh, &groups, 2)
            .into_iter()
            .map(|m| (m, None))
            .collect();
        let slots: Vec<_> = (0..2)
            .map(|_| {
                (
                    graph.allocate_unbound_node_id(),
                    graph.allocate_unbound_mesh_resource_id(),
                )
            })
            .collect();
        let edit = split_edit(&graph, model, parts, &slots).expect("edit");
        let before = graph.clone();
        edit.apply_to_scene(&mut graph).expect("applies");
        let faces: Vec<usize> = slots
            .iter()
            .map(|&(leaf, _)| graph.leaf_mesh_arc(leaf).expect("mesh").faces().len())
            .collect();
        assert_eq!(faces, [12, 12]);
        assert_eq!(
            graph.leaf_mesh_arc(slots[1].0).expect("mesh").vertices()[0].coords(),
            [20.0, 0.0, 0.0]
        );
        edit.inverse().apply_to_scene(&mut graph).expect("undoes");
        assert_eq!(graph, before);
    }

    #[test]
    fn keeping_one_body_removes_the_others_and_their_meshes() {
        let (mut graph, model) = scene();
        let (edit, leaves) = split(&mut graph, model);
        edit.apply_to_scene(&mut graph).expect("applies");
        let before = graph.clone();
        let keep = removal_edit(&graph, &leaves[1..]).expect("edit");
        keep.apply_to_scene(&mut graph).expect("applies");
        assert!(graph.leaf_mesh_arc(leaves[0]).is_some());
        assert!(graph.node(leaves[1]).is_none());
        assert_eq!(graph.mesh_resources_iter().count(), 3);
        keep.inverse().apply_to_scene(&mut graph).expect("undoes");
        assert_eq!(graph, before);
    }
}
