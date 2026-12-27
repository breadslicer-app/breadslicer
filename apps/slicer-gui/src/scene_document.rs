/*
 * SPDX-FileCopyrightText: 2026 MyMiniFactory Ltd, 2026 CTRLback SCCL
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Document-level model for the loaded scene.
//!
//! Owns the [`SceneSpatial`] (which in turn owns the [`Scene`]), the source
//! path, the selection, and the undo / redo command stacks. Consumers like the
//! viewport controller and the object-list panel observe the document instead
//! of holding their own copies.
//!
//! Mutation goes through 1 path: [`SceneDocument::apply_edit`]. It accepts a
//! typed [`SceneEdit`] from [`sc_scene_edit`] and routes through
//! [`SceneSpatial::apply_edit`], which keeps spatial caches in sync with the
//! scene state. There is no closure-based mutation entry point: the cache layer
//! would not be able to inspect a closure to decide what to invalidate.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use sc_mesh_core::IndexedMesh;
use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_spatial::{PrimedMesh, SceneSpatial};
use sc_print_primitives::{
    AaLevel, AdaptiveLayers, MaterialId, OutputFormatBinding, PositiveFiniteMm, PrinterId,
};
use sc_project_formats::{
    EmbeddedProfile, FileMetadata, OtherPrograms, PlateSlices, ProjectPayload, ReviewDecision,
};
use sc_scene::Scene;
use sc_scene::node::{LeafAttachment, LeafPayload, NodeKind};
use sc_scene::{
    CarriedTags, MeshResourceId, NodeId, PaintKind, SceneError, SurfaceTags, carry_tags,
};
use sc_scene_edit::SceneFragment;
use sc_sl1cer::contour::ContourLayer;
use sc_sl1cer::profile::LayerSchedule;
use sc_sla_formats::PrinterFileFormat;

pub(crate) use sc_scene_edit::SceneEdit;

use crate::hollow_run::Hollowed;
use crate::mesh_check::MeshCheck;
use crate::print_selection::{PrintDefaults, PrintSelection};
use crate::selection::{Selection, SelectionState};
use crate::slice_result::{LayerValues, SliceParams, SliceResult};
use crate::support_persist::SupportSessions;

#[path = "scene_flags.rs"]
mod flags;
pub(crate) use flags::SceneFlags;

/// An opaque marker of which scene is installed and of its committed-edit
/// state, taken by [`SceneDocument::scene_revision`] and compared by
/// [`SceneDocument::slice_geometry_changed`] to tell whether the geometry
/// changed between 2 moments (producing a slice and a later Slice press). Equal
/// markers prove the committed geometry matches. Paint is no geometry: strokes
/// leave the marker where it was (#183).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SceneRevision {
    /// Which installed scene. 2 freshly loaded scenes both sit at an empty undo
    /// stack, so the edit head alone cannot tell them apart.
    scene: u64,
    /// The newest committed edit that is not only paint.
    top_edit: Option<u64>,
}

impl SceneRevision {
    /// Builds a marker for `top_edit` within an arbitrary installed scene.
    #[cfg(test)]
    pub(crate) fn from_top_edit_id(top_edit: Option<u64>) -> Self {
        Self { scene: 0, top_edit }
    }
}

/// The document state a save was prepared from, rechecked when the write
/// completes. The write runs off the UI thread while the event loop stays live,
/// so all 3 parts can move on in between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SaveStamp {
    /// Which installed scene. 2 freshly loaded scenes both sit at an empty undo
    /// stack, so the edit head alone cannot tell them apart.
    scene: u64,
    /// Committed-edit head, the identity the save point also tracks.
    top_edit: Option<u64>,
    /// Number of project-level changes so far. The print choices never reach
    /// the undo stack.
    project_state: u64,
}

impl SaveStamp {
    /// Whether both were taken from the same installed scene.
    pub(crate) fn same_scene(self, other: Self) -> bool {
        self.scene == other.scene
    }
}

/// What [`SceneDocument::record_project_save_for`] did with a completed write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveRecorded {
    /// The document still held what was written; it now points at the target
    /// and reads clean.
    Clean,
    /// The same scene, moved on while the write ran. The target is recorded,
    /// and the document stays dirty for the changes the file does not contain.
    Drifted,
    /// The document holds a different scene now, so nothing was recorded
    /// against it.
    Replaced,
}

/// Maximum number of entries kept on each of the undo and redo stacks. On
/// overflow the oldest entry (front of the deque) is discarded.
pub(crate) const UNDO_STACK_CAP: usize = 256;

/// The most the meshes the history keeps may take (#269): past it, the
/// oldest steps go, as past [`UNDO_STACK_CAP`] steps. A mesh several steps
/// hold, or the scene shows, counts once.
pub(crate) const HISTORY_BYTE_BUDGET: usize = 2 << 30;

/// The groups before an edit and after it (#475).
type GroupsChange = (Vec<Vec<NodeId>>, Vec<Vec<NodeId>>);

/// What draws a `.bread` thumbnail (#203).
type Thumbnailer = Rc<dyn Fn() -> Option<Vec<u8>>>;

/// Coarse-grained dispatch hint for document listeners.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SceneEvent {
    /// A scene has just been installed (replacing whatever was there).
    /// Selection has been reset to `None` and `source_path` is set.
    Installed,
    /// The scene has been removed; no scene is currently loaded.
    Cleared,
    /// Selection has changed without the scene itself changing.
    SelectionChanged,
    /// The scene's contents were mutated through [`SceneDocument::apply_edit`]
    /// (also the path used internally by `undo` and `redo`) WITHOUT changing
    /// arena membership. Fires for transform-only edits (gizmo drag,
    /// keyboard-driven arrow nudges, etc.).
    Mutated,
    /// A structural mutation landed: a leaf was added or removed, or a mesh
    /// resource was registered or removed. The GPU scene's per-leaf model
    /// buffer and the spatial caches need a re-upload to mirror the new arena
    /// shape, so listeners schedule that on top of the usual redraw.
    Restructured,
    /// The held slice result changed: a run finished, or a reopened project's
    /// revalidated slices landed. The scene itself is untouched; listeners that
    /// mirror slice state to the UI react here.
    SliceChanged,
    /// A model's paint changed (#183): a dab of a stroke, or an undone one.
    /// Nothing made from the geometry is touched, so listeners that mirror it
    /// have nothing to do; the viewport shows the new paint.
    Painted,
    /// The scene's plates changed (#545): how many, or which is active.
    /// Nothing in the scene moved by it; the viewport shows the plates.
    PlatesChanged,
    /// The undo or redo stack changed (push, undo, redo, or install/clear when
    /// the stacks were non-empty).
    UndoStackChanged,
    /// The value of [`SceneDocument::is_dirty`] flipped. Fired only on actual
    /// transitions (a push onto an already-dirty document stays silent), after
    /// the operation's other events.
    DirtyChanged,
}

type Listener = Rc<dyn Fn(SceneEvent)>;

/// A committed entry on the undo/redo stacks: the edit plus the identity the
/// dirty tracking compares against the save point. An entry keeps its id when
/// undo/redo moves it between the stacks, so "the same edit is on top again" is
/// detectable after an undo + redo round trip. Ids are never reused within a
/// document.
#[derive(Clone, Debug)]
struct HistoryEntry {
    id: u64,
    edit: SceneEdit,
    /// The models left waiting for new supports by this edit or one before
    /// it (#153).
    wants: Option<SupportsWanted>,
    /// The edit changes paint and nothing else (#183).
    paint_only: bool,
    /// The entry changes marks the scene does not hold, and nothing else
    /// (#512): its edit is empty, Undo and Redo run the step instead.
    marks: Option<MarksStep>,
    /// The plates' names before the entry and after it (#545): how many and
    /// what they are called. Undo and Redo set them back, with the edit's
    /// model moves.
    plates: Option<(Vec<String>, Vec<String>)>,
    /// The groups of models before the entry and after it (#475): Undo and
    /// Redo set them back.
    groups: Option<GroupsChange>,
    /// The hidden and locked models before the entry and after it (#16).
    flags: Option<(SceneFlags, SceneFlags)>,
}

impl HistoryEntry {
    /// Whether the entry rides on top of the edit before it, as a paint
    /// stroke or a mark does: what that edit left waiting is carried, and a
    /// run completing it completes that edit instead.
    fn rides_on_top(&self) -> bool {
        self.paint_only || self.marks.is_some()
    }
}

/// A step of history that changes marks a project file does not hold (#512):
/// the drains and solid areas placed on a model before it is hollowed. It
/// makes the document no more unsaved and no slice out of date; Undo and
/// Redo run `undo` and `redo`, which put the marks as they were.
#[derive(Clone)]
pub(crate) struct MarksStep {
    pub(crate) label: &'static str,
    pub(crate) undo: Rc<dyn Fn()>,
    pub(crate) redo: Rc<dyn Fn()>,
}

impl std::fmt::Debug for MarksStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarksStep")
            .field("label", &self.label)
            .finish()
    }
}

/// Models whose supports a move in Z, a tilt or a scale took away, and
/// that wait for new ones (#153). The run that makes them completes the edit
/// that left them waiting ([`SceneDocument::paste_fragment_completing`]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SupportsWanted {
    /// Each model, with its world transform as the edit left it: the new
    /// supports are made for that pose, so a model a live move has taken
    /// elsewhere waits for it.
    pub(crate) models: Vec<(NodeId, Transform3D)>,
    /// Whether the supports taken away were edited by hand.
    pub(crate) hand_edits_lost: bool,
}

impl SupportsWanted {
    /// The models waiting.
    pub(crate) fn ids(&self) -> Vec<NodeId> {
        self.models.iter().map(|(id, _)| *id).collect()
    }

    /// Whether every model waiting stands where the edit left it.
    pub(crate) fn stands_in(&self, spatial: &SceneSpatial) -> bool {
        self.models.iter().all(|(id, world)| {
            spatial
                .leaf(*id)
                .is_some_and(|query| query.world_transform() == *world)
        })
    }
}

/// What the document was loaded as: a project or a mesh. It decides whether
/// "Save" may overwrite that file in place (a project) or must go through "Save
/// As".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocumentOrigin {
    PlainMesh,
    Project,
}

/// The names of `count` new plates: "Plate 1" to "Plate `count`" (#545).
pub(crate) fn default_plate_names(count: u32) -> Vec<String> {
    (1..=count).map(|n| format!("Plate {n}")).collect()
}

/// What a project payload holds of its own: the scene's choices, the
/// embedded profile documents, the review decisions and the file's metadata.
type PayloadParts = (
    PrintSelection,
    Vec<EmbeddedProfile>,
    Vec<ReviewDecision>,
    Vec<FileMetadata>,
    OtherPrograms,
);

/// Splits a project payload into the scene's own choices, the embedded
/// profile documents it carries, the review decisions kept with it and the
/// metadata its file had (#607).
fn split_payload(payload: ProjectPayload) -> PayloadParts {
    let ProjectPayload {
        printer,
        resin,
        first_layer_height,
        adaptive_layers,
        output_format,
        embedded,
        review_decisions,
        plates: _,
        plate_names: _,
        hand_placed: _,
        groups: _,
        hidden: _,
        locked: _,
        metadata,
        others,
    } = payload;
    (
        PrintSelection {
            printer,
            resin,
            first_layer_height,
            adaptive_layers,
            output_format,
        },
        embedded,
        review_decisions,
        metadata,
        others,
    )
}

pub(crate) struct SceneDocument {
    spatial: RefCell<Option<SceneSpatial>>,
    /// Filesystem path the loaded scene came from, updated by a successful
    /// "Save As". Used to derive default export/save filenames and as the
    /// "Save" overwrite target. Cleared in lockstep with `spatial`.
    source_path: RefCell<Option<PathBuf>>,
    /// The file each model imported into the scene came from (#732), for
    /// Show in folder. A model not in it came with the scene's own file.
    model_files: RefCell<HashMap<NodeId, PathBuf>>,
    /// Kind of the file at `source_path`: set on install from whether the file
    /// carried project data, and flipped to `Project` by
    /// [`Self::record_project_save_for`].
    origin: Cell<DocumentOrigin>,
    /// The scene's own print choices.
    print_selection: RefCell<PrintSelection>,
    /// Embedded profile documents carried by the source file or by the latest
    /// save. Held opaquely.
    embedded_profiles: RefCell<Vec<EmbeddedProfile>>,
    /// Currently-selected object. Reset to `Selection::None` whenever the scene
    /// is installed or cleared: a new scene has its own object indices, so a
    /// prior selection is no longer meaningful.
    selection: SelectionState,
    /// The meshes of projects added to this scene (`--add`), held weakly:
    /// their models are as the person left them, as an opened project's.
    settled_meshes: RefCell<Vec<std::sync::Weak<IndexedMesh>>>,
    /// Whether models of another project joined this scene since it was
    /// opened or last saved ([`Self::note_projects_joined`]).
    projects_joined: Cell<bool>,
    /// Registered listeners. Cloned out of the cell before dispatch so a
    /// listener can re-enter `subscribe` without re-borrowing.
    listeners: RefCell<Vec<(u64, Listener)>>,
    next_listener_id: Cell<u64>,
    /// Reversible edits the user can roll back via Edit -> Undo. Most recent
    /// edit at the back; capped at `UNDO_STACK_CAP`.
    undo_stack: RefCell<VecDeque<HistoryEntry>>,
    /// Edits that were rolled back by `undo` and can be replayed by `redo`.
    /// Cleared whenever a fresh edit lands via `push_edit`: new history
    /// invalidates the redo trail.
    redo_stack: RefCell<VecDeque<HistoryEntry>>,
    /// An edit being made off the UI thread (a hand click on the supports,
    /// #3), with what drops it: Undo drops that edit instead of undoing the
    /// one before it.
    pending_edit: RefCell<Option<Rc<dyn Fn()>>>,
    /// Id source for [`HistoryEntry`]; the first committed edit gets 1.
    next_edit_id: Cell<u64>,
    /// Dirty-tracking save point: the id of the undo stack's top entry when the
    /// document was last saved, `None` when it was saved (or freshly installed)
    /// with an empty stack. The top matching the save point proves the content
    /// matches the saved state: eviction at the cap only forgets undo ability,
    /// it never mutates the scene, and ids are unique.
    save_point: Cell<Option<u64>>,
    /// Set when the cap evicts an entry from the undo stack; reset whenever a
    /// save point is recorded (save, install, clear). An empty stack matching
    /// an empty-stack save point only proves the content is back at the saved
    /// state when nothing was evicted in between: evicted edits stay applied to
    /// the scene with no way to undo them, so after an eviction the
    /// empty-vs-empty comparison must read dirty.
    evicted_since_save: Cell<bool>,
    /// The newest edit the cap evicted that was more than paint: with no
    /// other left below the strokes, it is still the scene's latest change.
    evicted_head: Cell<Option<u64>>,
    /// Save-dirty contribution from project-level state that does not live on
    /// the undo stack: the scene's own print choices. Set by
    /// [`Self::mark_project_state_unsaved`], OR'd into [`Self::is_dirty`], and
    /// cleared by [`Self::mark_saved`] and on install/clear. This tracks
    /// UNSAVED changes only (the signal that drives Save and the close-prompt);
    /// whether a computed slice still matches the geometry and settings it was
    /// produced from is a separate concern.
    unsaved_project_state: Cell<bool>,
    /// The slice produced for the current scene, held for the session and
    /// consulted by the re-slice decision. Cleared when a scene is installed or
    /// cleared: fresh geometry means the old slices no longer describe it.
    slice_result: RefCell<Option<SliceResult>>,
    /// Whether the held slice exports with the surfaces that face up
    /// smoothed (#814), as Preferences has it.
    z_aa: Cell<bool>,
    /// Set when the undo-stack cap evicts an applied edit since the held slice
    /// result was recorded. Mirrors [`Self::evicted_since_save`] for the slice
    /// point, so the empty-stack comparison in [`Self::slice_geometry_changed`]
    /// cannot under-report a change: an evicted edit stays applied with no way
    /// to undo it.
    evicted_since_slice: Cell<bool>,
    /// Bumped every time a new slice result is stored. The slice-view cap keys
    /// its cached texture on this plus the layer index, so a re-slice
    /// invalidates the cap.
    slice_generation: Cell<u64>,
    /// The printer file the Slice tab exports as, as it shows it: a slice
    /// takes adaptive layers only for one that keeps a height per layer
    /// (#60). Not part of the project; the tab sets it.
    print_format: Cell<Option<PrinterFileFormat>>,
    /// Bumped by every install and clear, so a save prepared against a scene
    /// can tell it is completing against another.
    scene_generation: Cell<u64>,
    /// Bumped by every project-level change, giving those the same comparable
    /// identity committed edits get from their ids.
    project_state_generation: Cell<u64>,
    /// The findings the person chose to ignore (#432): the Review card
    /// keeps these up to date, and a project carries them.
    review_decisions: RefCell<Vec<ReviewDecision>>,
    /// The metadata the project's file had (#607), written back on save.
    file_metadata: RefCell<Vec<FileMetadata>>,
    /// What other programs kept in the project's file (#801), written back
    /// on save about the same nodes.
    file_others: RefCell<OtherPrograms>,
    /// The scene's plates and which is active (#545); a project carries how
    /// many.
    plates: Cell<crate::plates::Plates>,
    /// The size the plates stand by (#547): the printer's, once known.
    plate_volume: Cell<Option<crate::build_volume::BuildVolume>>,
    /// The plates' names, one per plate, in their order (#545): a plate
    /// keeps its name when the plates before it go.
    plate_names: RefCell<Vec<String>>,
    /// The poses each model was given (#554): a model standing on none of
    /// them was placed by hand.
    placements: RefCell<crate::hand_placed::Placements>,
    /// The groups of models (#475): models that are picked, moved and
    /// arranged as one, and stand on one raft. Each holds two or more.
    groups: RefCell<Vec<Vec<NodeId>>>,
    /// The hidden and the locked models (#16).
    flags: RefCell<SceneFlags>,
    /// The editable support sessions, one set per model, shared
    /// with the support driver: a save keeps each set's session in force as
    /// data, and opening a `.bread` puts the rebuilt ones here.
    support_sessions: Rc<RefCell<SupportSessions>>,
    /// Where a model that is moving and its supports stood, so the supports
    /// follow it (#119).
    support_follow: Cell<Option<crate::support_follow::Anchor>>,
    hollows: Rc<RefCell<Vec<Hollowed>>>,
    /// Puts back what a live preview shows (the Orient tool's options,
    /// #182), while one is up.
    live_preview: RefCell<Option<Rc<dyn Fn()>>>,
    /// Draws the scene as a `.bread` thumbnail (#203): installed by the
    /// window's viewport, which holds the renderer.
    thumbnailer: RefCell<Option<Thumbnailer>>,
    /// Whether each stored mesh slices, for the Transform tab's MESH CHECK
    /// card.
    mesh_check: MeshCheck,
    /// What the last edit that changed a painted mesh did to the paint
    /// (#183), until [`Self::take_paint_report`] takes it.
    paint_report: RefCell<Vec<PaintCarried>>,
}

/// The paint of a leaf worked out on the mesh that replaces its own, ahead of
/// the edit, by the worker that made that mesh.
#[derive(Clone, Debug)]
pub(crate) struct CarriedPaint {
    leaf: NodeId,
    kind: PaintKind,
    before: SurfaceTags,
    carried: CarriedTags,
}

/// The paint `scene` left behind on meshes its leaves no longer show, on the
/// meshes they show now: for a worker that swapped them in a copy of the scene.
pub(crate) fn carried_paint(scene: &Scene) -> Vec<CarriedPaint> {
    scene
        .stale_surface_tags()
        .into_iter()
        .filter_map(|(leaf, kind, before)| {
            let mesh = scene.leaf_mesh_arc(leaf)?;
            let carried = carry_tags(&before, mesh);
            Some(CarriedPaint {
                leaf,
                kind,
                before,
                carried,
            })
        })
        .collect()
}

/// What a mesh change did to one model's paint.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PaintCarried {
    pub(crate) leaf: NodeId,
    pub(crate) kind: PaintKind,
    /// The painted area before and on the new mesh, in real mm².
    pub(crate) area_before: f64,
    pub(crate) area_after: f64,
}

/// The edit that swaps the mesh a leaf shows for `after`, whichever way the
/// leaf holds it: inline (an imported model) or through a mesh resource (a
/// pasted fragment, such as the support mesh). `None` when `leaf` holds no
/// mesh. Only `leaf` changes: a resource other leaves show too (pasted
/// copies, Fill bed's, #113) stays theirs, and the leaf comes back, under
/// its id and where it stood, showing `after` inline.
pub(crate) fn leaf_mesh_swap(
    scene: &Scene,
    leaf: NodeId,
    after: Arc<IndexedMesh>,
) -> Option<SceneEdit> {
    let node = scene.node(leaf)?;
    // A set of supports is drawn where its session stands, in world space:
    // a leaf that carried its old mesh along on its transform (#560) goes
    // back to none. Imported supports keep theirs: they are a mesh of their
    // own, moved like a model.
    let drawn_set = sc_geom::supports::is_any_support_mesh(&after)
        && !sc_geom::supports::is_imported_supports(&after);
    if drawn_set && node.local_transform != Transform3D::Identity {
        let swap = leaf_mesh_swap_as_is(scene, leaf, after)?;
        return Some(SceneEdit::Compound(vec![
            swap,
            SceneEdit::SetLocalTransform {
                node_id: leaf,
                before: node.local_transform,
                after: Transform3D::Identity,
            },
        ]));
    }
    leaf_mesh_swap_as_is(scene, leaf, after)
}

/// The edits `edit` makes, a compound's in order, each a copy.
fn flatten_edit(edit: &SceneEdit, out: &mut Vec<SceneEdit>) {
    match edit {
        SceneEdit::Compound(parts) => {
            for part in parts {
                flatten_edit(part, out);
            }
        }
        other => out.push(other.clone()),
    }
}

/// [`leaf_mesh_swap`], the leaf's transform left as it is.
fn leaf_mesh_swap_as_is(scene: &Scene, leaf: NodeId, after: Arc<IndexedMesh>) -> Option<SceneEdit> {
    let node = scene.node(leaf)?;
    match &node.kind {
        NodeKind::Leaf(LeafPayload::Mesh(before)) => Some(SceneEdit::ReplaceLeafMesh {
            node_id: leaf,
            before: before.clone(),
            after,
        }),
        NodeKind::Leaf(LeafPayload::MeshResource(rid))
            if scene.other_leaf_references_resource(*rid, leaf) =>
        {
            let attachment = scene.attachment_of(leaf)?;
            Some(SceneEdit::Compound(vec![
                SceneEdit::RemoveLeaf {
                    node_id: leaf,
                    attachment,
                    payload: LeafPayload::MeshResource(*rid),
                    local_transform: node.local_transform,
                    meta: node.meta.clone(),
                },
                SceneEdit::AddLeaf {
                    node_id: leaf,
                    attachment,
                    payload: LeafPayload::Mesh(after),
                    local_transform: node.local_transform,
                    meta: node.meta.clone(),
                },
            ]))
        }
        NodeKind::Leaf(LeafPayload::MeshResource(rid)) => {
            let rid = *rid;
            Some(SceneEdit::ReplaceMeshResource {
                rid,
                before: scene.mesh_resource_arc(rid)?.clone(),
                after,
            })
        }
        _ => None,
    }
}

impl SceneDocument {
    pub(crate) fn new() -> Rc<Self> {
        Rc::new(Self {
            spatial: RefCell::new(None),
            source_path: RefCell::new(None),
            model_files: RefCell::new(HashMap::new()),
            origin: Cell::new(DocumentOrigin::PlainMesh),
            print_selection: RefCell::new(PrintSelection::default()),
            embedded_profiles: RefCell::new(Vec::new()),
            selection: SelectionState::new(),
            settled_meshes: RefCell::new(Vec::new()),
            projects_joined: Cell::new(false),
            listeners: RefCell::new(Vec::new()),
            next_listener_id: Cell::new(0),
            undo_stack: RefCell::new(VecDeque::new()),
            redo_stack: RefCell::new(VecDeque::new()),
            pending_edit: RefCell::new(None),
            next_edit_id: Cell::new(1),
            save_point: Cell::new(None),
            evicted_since_save: Cell::new(false),
            evicted_head: Cell::new(None),
            unsaved_project_state: Cell::new(false),
            slice_result: RefCell::new(None),
            z_aa: Cell::new(false),
            evicted_since_slice: Cell::new(false),
            slice_generation: Cell::new(0),
            print_format: Cell::new(None),
            scene_generation: Cell::new(0),
            project_state_generation: Cell::new(0),
            review_decisions: RefCell::default(),
            file_metadata: RefCell::default(),
            file_others: RefCell::default(),
            plates: Cell::new(crate::plates::Plates::one()),
            plate_volume: Cell::new(None),
            plate_names: RefCell::new(default_plate_names(1)),
            placements: RefCell::default(),
            groups: RefCell::default(),
            flags: RefCell::default(),
            support_sessions: Rc::default(),
            support_follow: Cell::new(None),
            hollows: Rc::default(),
            live_preview: RefCell::new(None),
            thumbnailer: RefCell::new(None),
            mesh_check: MeshCheck::default(),
            paint_report: RefCell::new(Vec::new()),
        })
    }

    /// Starts (`Some`) or ends (`None`) a live preview: a pose shown on the
    /// scene that no edit has committed, like a gizmo drag that outlasts the
    /// pointer (#182). `restore` puts back what the history has; Undo, Redo
    /// and a save run it first, so neither the history nor a file ever takes
    /// the preview for the scene.
    /// Installs what draws the `.bread` thumbnail (#203).
    pub(crate) fn set_thumbnailer(&self, draw: Rc<dyn Fn() -> Option<Vec<u8>>>) {
        *self.thumbnailer.borrow_mut() = Some(draw);
    }

    /// A PNG of the scene as it is now, for the `.bread` thumbnail (#203);
    /// `None` without a window to draw it, or when it cannot be drawn.
    pub(crate) fn thumbnail(&self) -> Option<Vec<u8>> {
        let draw = self.thumbnailer.borrow().clone()?;
        draw()
    }

    pub(crate) fn set_live_preview(&self, restore: Option<Rc<dyn Fn()>>) {
        *self.live_preview.borrow_mut() = restore;
    }

    /// Whether a live preview is up.
    pub(crate) fn has_live_preview(&self) -> bool {
        self.live_preview.borrow().is_some()
    }

    /// Ends a live preview, putting back what the history has.
    pub(crate) fn end_live_preview(&self) {
        let restore = self.live_preview.borrow_mut().take();
        if let Some(restore) = restore {
            restore();
        }
    }

    /// The editable support sessions (see [`crate::support_persist`]).
    pub(crate) fn support_sessions(&self) -> Rc<RefCell<SupportSessions>> {
        self.support_sessions.clone()
    }

    /// Where a moving model and its supports stood (see
    /// [`crate::support_follow`]).
    pub(crate) fn support_follow(&self) -> &Cell<Option<crate::support_follow::Anchor>> {
        &self.support_follow
    }

    /// The models hollowed in the Hollow tab, each by the hollow mesh it put
    /// on its leaf (#161): kept here, beside the scene, so a `.bread` save
    /// stores them and an open puts them back.
    /// What is known of each stored mesh: whether it slices, and what a
    /// Repair run left on it.
    pub(crate) fn mesh_check(&self) -> &MeshCheck {
        &self.mesh_check
    }

    /// Takes `meshes` as a project's: the models that show them came in as
    /// the person left them (`--add`), and no one asks about them again.
    pub(crate) fn settle_meshes<'a>(&self, meshes: impl IntoIterator<Item = &'a Arc<IndexedMesh>>) {
        let mut settled = self.settled_meshes.borrow_mut();
        settled.retain(|w| w.strong_count() > 0);
        for mesh in meshes {
            if !settled.iter().any(|w| w.as_ptr() == Arc::as_ptr(mesh)) {
                settled.push(Arc::downgrade(mesh));
            }
        }
    }

    /// Whether `mesh` came in as a project's ([`Self::settle_meshes`]).
    pub(crate) fn is_settled(&self, mesh: &Arc<IndexedMesh>) -> bool {
        let ptr = Arc::as_ptr(mesh);
        self.settled_meshes
            .borrow()
            .iter()
            .any(|w| w.as_ptr() == ptr)
    }

    pub(crate) fn hollows(&self) -> Rc<RefCell<Vec<Hollowed>>> {
        self.hollows.clone()
    }

    /// Wraps a [`Scene`] in a fresh (lazy) [`SceneSpatial`] and installs it.
    #[cfg(test)]
    pub(crate) fn install_graph(&self, graph: Scene, source_path: PathBuf) {
        self.install_spatial(SceneSpatial::from_graph(graph), source_path, None);
    }

    /// Installs a scene opened from a project file: like
    /// [`Self::install_graph`] but with the project data the file carried.
    #[cfg(test)]
    pub(crate) fn install_project_graph(
        &self,
        graph: Scene,
        source_path: PathBuf,
        payload: ProjectPayload,
    ) {
        self.install_spatial(SceneSpatial::from_graph(graph), source_path, Some(payload));
    }

    /// Installs a [`SceneSpatial`] (typically pre-primed by the load worker
    /// thread). Resets selection and clears history just like
    /// [`Self::install_graph`]. `project_payload` is the project data the
    /// source file carried, `None` for plain mesh files.
    pub(crate) fn install_spatial(
        &self,
        spatial: SceneSpatial,
        source_path: PathBuf,
        project_payload: Option<ProjectPayload>,
    ) {
        let was_dirty = self.is_dirty();
        self.bump_scene_generation();
        *self.spatial.borrow_mut() = Some(spatial);
        *self.source_path.borrow_mut() = Some(source_path);
        self.projects_joined.set(false);
        self.model_files.borrow_mut().clear();
        let names = project_payload.as_ref().map_or_else(
            || default_plate_names(1),
            |p| {
                if p.plate_names.is_empty() {
                    default_plate_names(p.plates.max(1))
                } else {
                    p.plate_names.clone()
                }
            },
        );
        self.plates
            .set(crate::plates::Plates::new(names.len() as u32, 0));
        *self.plate_names.borrow_mut() = names;
        // Each model is where it was given to stand, but those a project
        // keeps as placed by hand (#554).
        let by_hand: Vec<crate::hand_placed::Pose> = project_payload
            .as_ref()
            .map(|p| {
                p.hand_placed
                    .iter()
                    .map(crate::hand_placed::loaded)
                    .collect()
            })
            .unwrap_or_default();
        self.placements.borrow_mut().clear();
        self.note_first_placements(&by_hand);
        let rows = project_payload
            .as_ref()
            .map(|p| p.groups.clone())
            .unwrap_or_default();
        *self.groups.borrow_mut() = self.groups_of_rows(&rows);
        match project_payload.as_ref() {
            Some(p) => self.load_flag_rows(&p.hidden, &p.locked),
            None => self.clear_flags(),
        }
        let (selection, embedded, decisions, metadata, others) = match project_payload {
            Some(payload) => {
                self.origin.set(DocumentOrigin::Project);
                split_payload(payload)
            }
            None => {
                self.origin.set(DocumentOrigin::PlainMesh);
                Default::default()
            }
        };
        *self.print_selection.borrow_mut() = selection;
        *self.embedded_profiles.borrow_mut() = embedded;
        *self.review_decisions.borrow_mut() = decisions;
        *self.file_metadata.borrow_mut() = metadata;
        *self.file_others.borrow_mut() = others;
        self.selection.set(Selection::None);
        // Object indices in the new scene have no relationship to the outgoing
        // one's, so any pending edits would target the wrong objects on replay.
        let stacks_changed = self.clear_history();
        // A freshly installed scene matches its source by definition.
        self.save_point.set(None);
        self.evicted_since_save.set(false);
        self.evicted_head.set(None);
        self.unsaved_project_state.set(false);
        // A new scene invalidates any slice produced for the old one.
        *self.slice_result.borrow_mut() = None;
        self.evicted_since_slice.set(false);
        self.notify(SceneEvent::Installed);
        if stacks_changed {
            self.notify(SceneEvent::UndoStackChanged);
        }
        self.notify_dirty_change(was_dirty);
    }

    pub(crate) fn clear_scene(&self) {
        *self.live_preview.borrow_mut() = None;
        let was_dirty = self.is_dirty();
        self.bump_scene_generation();
        *self.spatial.borrow_mut() = None;
        *self.source_path.borrow_mut() = None;
        self.projects_joined.set(false);
        self.model_files.borrow_mut().clear();
        self.origin.set(DocumentOrigin::PlainMesh);
        *self.print_selection.borrow_mut() = PrintSelection::default();
        self.embedded_profiles.borrow_mut().clear();
        self.plates.set(crate::plates::Plates::one());
        *self.plate_names.borrow_mut() = default_plate_names(1);
        self.placements.borrow_mut().clear();
        self.groups.borrow_mut().clear();
        self.clear_flags();
        self.selection.set(Selection::None);
        let stacks_changed = self.clear_history();
        self.save_point.set(None);
        self.evicted_since_save.set(false);
        self.evicted_head.set(None);
        self.unsaved_project_state.set(false);
        *self.slice_result.borrow_mut() = None;
        self.evicted_since_slice.set(false);
        self.notify(SceneEvent::Cleared);
        if stacks_changed {
            self.notify(SceneEvent::UndoStackChanged);
        }
        self.notify_dirty_change(was_dirty);
    }

    /// Reports whether the scene or its project-level state differs from the
    /// state it was loaded or last saved in (the save-dirty / unsaved-changes
    /// signal). Scene contents are judged by committed edits only (a
    /// mid-gesture mutation that has not been pushed yet does not count);
    /// project-level state such as the print choices contributes through
    /// [`Self::mark_project_state_unsaved`]. `false` whenever no scene is
    /// loaded.
    ///
    /// Clean means the undo stack's top entry is the one recorded by
    /// [`Self::mark_saved`]. A top entry matching the save point proves the
    /// content matches the saved state regardless of eviction: entry ids are
    /// unique, and eviction only forgets undo ability without mutating the
    /// scene. The empty-vs-empty match is the only exception; it is only
    /// trusted while no eviction has happened since the save point (see
    /// [`Self::evicted_since_save`]). The comparison can over-report dirty (the
    /// save point may sit deeper in the stack or be evicted), never
    /// under-report it.
    pub(crate) fn is_dirty(&self) -> bool {
        if !self.is_loaded() {
            return false;
        }
        if self.unsaved_project_state.get() {
            return true;
        }
        let top = self.top_edit_id();
        if top != self.save_point.get() {
            return true;
        }
        top.is_none() && self.evicted_since_save.get()
    }

    /// Records the current history position as the saved state, so
    /// [`Self::is_dirty`] reads `false` until the next committed change.
    pub(crate) fn mark_saved(&self) {
        let was_dirty = self.is_dirty();
        self.save_point.set(self.top_edit_id());
        self.evicted_since_save.set(false);
        self.unsaved_project_state.set(false);
        self.notify_dirty_change(was_dirty);
    }

    /// Composes the project payload for a save: the scene's own choices, with a
    /// missing printer or resin filled from `defaults`, and the held embedded
    /// profile documents.
    pub(crate) fn compose_project_payload(&self, defaults: &PrintDefaults) -> ProjectPayload {
        let PrintSelection {
            printer,
            resin,
            first_layer_height,
            adaptive_layers,
            output_format,
        } = self
            .print_selection
            .borrow()
            .in_force(defaults)
            .recorded_in_project();
        ProjectPayload {
            printer,
            resin,
            first_layer_height,
            adaptive_layers,
            output_format,
            embedded: self.embedded_profiles.borrow().clone(),
            review_decisions: self.review_decisions.borrow().clone(),
            // One plate is what a project without plates has (#545).
            plates: match self.plates.get().count() {
                1 => 0,
                count => count,
            },
            plate_names: {
                let names = self.plate_names.borrow().clone();
                if names == default_plate_names(1) {
                    Vec::new()
                } else {
                    names
                }
            },
            hand_placed: self.hand_placed_poses(),
            groups: self.group_rows(),
            hidden: self.flag_rows().0,
            locked: self.flag_rows().1,
            metadata: self.file_metadata.borrow().clone(),
            others: self.file_others.borrow().clone(),
        }
    }

    /// The models placed by hand (#554), in the list's order: each stands
    /// where the app did not put it.
    pub(crate) fn hand_placed(&self) -> Vec<NodeId> {
        let placements = self.placements.borrow();
        self.with_scene(|spatial| {
            crate::hand_placed::models(spatial)
                .into_iter()
                .filter(|&leaf| {
                    crate::hand_placed::pose_of(spatial, leaf)
                        .is_some_and(|pose| placements.by_hand(leaf, &pose))
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// Where the models placed by hand stand, as a project keeps them.
    fn hand_placed_poses(&self) -> Vec<[i64; 12]> {
        let by_hand = self.hand_placed();
        self.with_scene(|spatial| {
            by_hand
                .iter()
                .filter_map(|&leaf| crate::hand_placed::pose_of(spatial, leaf))
                .map(|pose| crate::hand_placed::saved(&pose))
                .collect()
        })
        .unwrap_or_default()
    }

    /// `leaves` stand where the app put them (#554): Arrange, or a move of
    /// the plates.
    pub(crate) fn note_placed(&self, leaves: &[NodeId]) {
        let mut placements = self.placements.borrow_mut();
        self.with_scene(|spatial| {
            for &leaf in leaves {
                if let Some(pose) = crate::hand_placed::pose_of(spatial, leaf) {
                    placements.note(leaf, pose);
                }
            }
        });
    }

    /// Runs `move_them`, which moves models as the plates move (#554), and
    /// keeps each model that was not placed by hand as not placed by hand.
    pub(crate) fn keeping_placements<R>(&self, move_them: impl FnOnce() -> R) -> R {
        let by_hand = self.hand_placed();
        let placed: Vec<NodeId> = self
            .with_scene(crate::hand_placed::models)
            .unwrap_or_default()
            .into_iter()
            .filter(|leaf| !by_hand.contains(leaf))
            .collect();
        let out = move_them();
        self.note_placed(&placed);
        out
    }

    /// Each model the app shows for the first time stands where it was given
    /// to; one standing at one of `by_hand` was placed by hand.
    fn note_first_placements(&self, by_hand: &[crate::hand_placed::Pose]) {
        let mut placements = self.placements.borrow_mut();
        self.with_scene(|spatial| {
            for leaf in crate::hand_placed::models(spatial) {
                let Some(pose) = crate::hand_placed::pose_of(spatial, leaf) else {
                    continue;
                };
                let kept = by_hand
                    .iter()
                    .any(|p| p.iter().zip(&pose).all(|(a, b)| (a - b).abs() < 1e-5));
                if kept {
                    placements.mark_by_hand(leaf);
                } else {
                    placements.note_first(leaf, pose);
                }
            }
        });
    }

    /// The scene's plates and which is active (#545).
    pub(crate) fn plates(&self) -> crate::plates::Plates {
        self.plates.get()
    }

    /// The size the plates stand by (#547), as the printer's is set.
    pub(crate) fn set_plate_volume(&self, volume: crate::build_volume::BuildVolume) {
        self.plate_volume.set(Some(volume));
    }

    /// The objects that stand on plate `plate`, of several (#547), in the
    /// list's order. `None` with one plate, or before the plates' size is
    /// known.
    pub(crate) fn plate_leaves(&self, plate: u32) -> Option<Vec<NodeId>> {
        let plates = self.plates.get();
        if plates.count() < 2 {
            return None;
        }
        let volume = self.plate_volume.get()?;
        let sessions = self.support_sessions.clone();
        self.with_scene(|spatial| {
            (0..)
                .map_while(|i| spatial.leaf_id_at_index(i))
                .filter(|&leaf| {
                    crate::plate_layout::plate_holding(spatial, &volume, plates, leaf, &|l| {
                        crate::support_persist::model_of(&sessions, l)
                    }) == Some(plate)
                })
                .collect()
        })
    }

    /// What plate `plate`'s objects are, as a number (#547): which, where
    /// they stand and with what mesh. It changes when anything on the plate
    /// does, and only then. `None` as [`Self::plate_leaves`].
    pub(crate) fn plate_key(&self, plate: u32) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let leaves = self.plate_leaves(plate)?;
        // A model hidden or shown again changes what the plate prints (#16).
        let hidden = self.hidden_leaves();
        self.with_scene(|spatial| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for leaf in leaves {
                leaf.hash(&mut hasher);
                hidden.contains(&leaf).hash(&mut hasher);
                if let Some(query) = spatial.leaf(leaf) {
                    format!("{:?}", query.world_transform()).hash(&mut hasher);
                    (std::ptr::from_ref(query.mesh()) as usize).hash(&mut hasher);
                    (query.mesh().vertices.len(), query.mesh().faces.len()).hash(&mut hasher);
                }
            }
            hasher.finish()
        })
    }

    /// Whether the held slice no longer shows what it was cut from: with
    /// several plates, whether anything on its plate changed (#547); with one,
    /// whether the scene did. `true` with no slice held.
    pub(crate) fn held_slice_changed(&self) -> bool {
        let Some(params) = self.slice_params() else {
            return true;
        };
        match params.plate_key {
            Some(key) => self.plate_key(params.plate) != Some(key),
            None => self.slice_geometry_changed(params.geometry),
        }
    }

    /// The plate a slice is cut for (#547): the active one of several, 0
    /// with one.
    pub(crate) fn slice_plate(&self) -> u32 {
        let plates = self.plates.get();
        if plates.count() > 1 {
            plates.active()
        } else {
            0
        }
    }

    /// Makes plate `index` the active one (#545). Not a step of history:
    /// which plate is active is not part of the project.
    pub(crate) fn set_active_plate(&self, index: u32) {
        let plates = self.plates.get();
        let next = plates.with_active(index);
        if next != plates {
            self.plates.set(next);
            self.notify(SceneEvent::PlatesChanged);
        }
    }

    /// The plates' names, in their order (#545).
    pub(crate) fn plate_names(&self) -> Vec<String> {
        self.plate_names.borrow().clone()
    }

    /// The name a plate added after `names` takes: "Plate N", the first N
    /// from how many there are then, past every name already taken.
    pub(crate) fn new_plate_name(names: &[String]) -> String {
        (names.len() + 1..)
            .map(|n| format!("Plate {n}"))
            .find(|name| !names.contains(name))
            .expect("a free number")
    }

    /// Gives a scene just opened `count` plates (#557), when it has fewer:
    /// the files opened with it took them. Not a step of history: it is how
    /// the scene opened.
    pub(crate) fn open_with_plates(&self, count: u32) {
        let mut names = self.plate_names();
        if count as usize <= names.len() {
            return;
        }
        while (names.len() as u32) < count.min(crate::plates::MAX_PLATES) {
            let name = Self::new_plate_name(&names);
            names.push(name);
        }
        let active = self.plates.get().active();
        self.put_plates(names, active);
    }

    /// Sets the plates to `names`, `active` the active one, and tells the
    /// listeners.
    fn put_plates(&self, names: Vec<String>, active: u32) {
        self.plates
            .set(crate::plates::Plates::new(names.len() as u32, active));
        *self.plate_names.borrow_mut() = names;
        self.notify(SceneEvent::PlatesChanged);
    }

    /// Records `edit`, already applied, with the plates going from `before`
    /// to `after` (#545), by their names, `active` the active one after it:
    /// one entry of history, which Undo takes back whole. The edit moves the
    /// models of the plates that move; it may be empty.
    pub(crate) fn push_plates_edit(
        &self,
        edit: SceneEdit,
        before: Vec<String>,
        after: Vec<String>,
        active: u32,
    ) {
        self.put_plates(after.clone(), active);
        self.push_entry(edit, &[], Some((before, after)), None);
    }

    /// Calls plate `index` `name` (#545), as one step of history. Nothing
    /// happens for a blank name or the one it has.
    pub(crate) fn rename_plate(&self, index: u32, name: &str) {
        let name = name.trim();
        let before = self.plate_names();
        let Some(old) = before.get(index as usize) else {
            return;
        };
        if name.is_empty() || name == old {
            return;
        }
        let mut after = before.clone();
        after[index as usize] = name.to_owned();
        let active = self.plates.get().active();
        self.push_plates_edit(SceneEdit::Compound(Vec::new()), before, after, active);
    }

    /// The findings the person chose to ignore, as a project keeps them
    /// (#432).
    pub(crate) fn review_decisions(&self) -> Vec<ReviewDecision> {
        self.review_decisions.borrow().clone()
    }

    /// Keeps `decisions` with the project: the next save writes them.
    pub(crate) fn set_review_decisions(&self, decisions: Vec<ReviewDecision>) {
        *self.review_decisions.borrow_mut() = decisions;
    }

    /// Keeps `decisions` with the project as a change of the print, which
    /// leaves the project unsaved: an island deleted from it (#462).
    pub(crate) fn change_review_decisions(&self, decisions: Vec<ReviewDecision>) {
        if *self.review_decisions.borrow() == decisions {
            return;
        }
        self.set_review_decisions(decisions);
        self.mark_project_state_unsaved();
    }

    /// Reports whether this document is a project: it was opened from a project
    /// file or has been saved as one.
    pub(crate) fn is_project(&self) -> bool {
        self.is_loaded() && self.origin.get() == DocumentOrigin::Project
    }

    /// Records that models of other projects joined the scene: it is no longer
    /// what the project file it was opened from holds, so Save asks where
    /// instead of writing over that file, until it is saved.
    pub(crate) fn note_projects_joined(&self) {
        self.projects_joined.set(true);
    }

    /// Whether the scene stands for one project file, its own: a project no
    /// other project joined ([`Self::note_projects_joined`]).
    pub(crate) fn owns_its_file(&self) -> bool {
        self.is_project() && !self.projects_joined.get()
    }

    /// Captures the document state a save is being prepared from, to be handed
    /// back to [`Self::record_project_save_for`] on completion.
    pub(crate) fn save_stamp(&self) -> SaveStamp {
        SaveStamp {
            scene: self.scene_generation.get(),
            top_edit: self.top_edit_id(),
            project_state: self.project_state_generation.get(),
        }
    }

    /// Records that the document was written as a project to `target`, against
    /// the state the write was prepared from.
    ///
    /// Only a document still matching `prepared` is marked saved: the file
    /// holds that state and nothing later. A document that moved on keeps its
    /// dirty marker, and one that now holds a different scene is left
    /// untouched, since the file describes neither its contents nor its
    /// identity.
    pub(crate) fn record_project_save_for(
        &self,
        payload: ProjectPayload,
        target: PathBuf,
        prepared: SaveStamp,
    ) -> SaveRecorded {
        let current = self.save_stamp();
        if current.scene != prepared.scene {
            return SaveRecorded::Replaced;
        }
        // The file came from this document, so it is what Save overwrites from
        // here on regardless of what else moved.
        *self.source_path.borrow_mut() = Some(target);
        self.origin.set(DocumentOrigin::Project);
        self.projects_joined.set(false);
        if current != prepared {
            return SaveRecorded::Drifted;
        }
        let (selection, embedded, decisions, metadata, others) = split_payload(payload);
        *self.print_selection.borrow_mut() = selection;
        *self.embedded_profiles.borrow_mut() = embedded;
        *self.review_decisions.borrow_mut() = decisions;
        *self.file_metadata.borrow_mut() = metadata;
        *self.file_others.borrow_mut() = others;
        self.mark_saved();
        SaveRecorded::Clean
    }

    /// Makes the scene stand for `source`, loaded as `origin`, with unsaved
    /// changes: for a scene read from an autosave or from an earlier version
    /// (#18). Save then goes where the scene came from, never to the copy it
    /// was read from, and the scene reads dirty until it is saved.
    pub(crate) fn restore_identity(&self, source: PathBuf, origin: DocumentOrigin) {
        if !self.is_loaded() {
            return;
        }
        *self.source_path.borrow_mut() = Some(source);
        self.origin.set(origin);
        self.mark_project_state_unsaved();
    }

    /// Makes a scene that is not a project stand for `path`, a file imported
    /// into it while it held no model (#650): the file it was opened from has
    /// none left in it, and the title named it still. A project keeps its
    /// file: Save writes there.
    pub(crate) fn stand_for_import(&self, path: PathBuf) {
        if self.is_loaded() && !self.is_project() {
            *self.source_path.borrow_mut() = Some(path);
        }
    }

    /// Returns a copy of the scene's own print choices.
    pub(crate) fn print_selection(&self) -> PrintSelection {
        self.print_selection.borrow().clone()
    }

    /// Sets the scene's own printer-file choice. Marks the document save-dirty
    /// only when the value actually changes. Returns whether it changed.
    pub(crate) fn set_selected_output_format(
        &self,
        output_format: Option<OutputFormatBinding>,
    ) -> bool {
        self.set_selection_field(|selection| &mut selection.output_format, output_format)
    }

    /// Sets the scene's own printer choice. Marks the document save-dirty only
    /// when the value actually changes. Returns whether it changed.
    pub(crate) fn set_selected_printer(&self, printer: Option<PrinterId>) -> bool {
        self.set_selection_field(|selection| &mut selection.printer, printer)
    }

    /// Sets the scene's own resin choice. Marks the document save-dirty only
    /// when the value actually changes. Returns whether it changed.
    pub(crate) fn set_selected_resin(&self, resin: Option<MaterialId>) -> bool {
        self.set_selection_field(|selection| &mut selection.resin, resin)
    }

    /// Sets the scene's own first-layer height. Marks the document save-dirty
    /// only when the value actually changes. Returns whether it changed.
    pub(crate) fn set_selected_adaptive_layers(&self, layers: Option<AdaptiveLayers>) -> bool {
        self.set_selection_field(|selection| &mut selection.adaptive_layers, layers)
    }

    pub(crate) fn set_selected_first_layer_height(&self, height: Option<PositiveFiniteMm>) -> bool {
        self.set_selection_field(|selection| &mut selection.first_layer_height, height)
    }

    /// Writes a field of the print selection, marking the document save-dirty
    /// only when the value actually changes. Returns whether it changed.
    fn set_selection_field<T: PartialEq>(
        &self,
        field: impl FnOnce(&mut PrintSelection) -> &mut Option<T>,
        value: Option<T>,
    ) -> bool {
        let changed = {
            let mut selection = self.print_selection.borrow_mut();
            let slot = field(&mut selection);
            if *slot == value {
                false
            } else {
                *slot = value;
                true
            }
        };
        if changed {
            self.mark_project_state_unsaved();
        }
        changed
    }

    /// Captures the installed scene's identity together with its committed-edit
    /// head, so a later comparison can tell whether the geometry moved on.
    pub(crate) fn scene_revision(&self) -> SceneRevision {
        SceneRevision {
            scene: self.scene_generation.get(),
            top_edit: self.head_edit_id(),
        }
    }

    /// Reports whether the committed geometry changed since `since` was taken.
    /// Installing or clearing a scene in between always counts as a change: the
    /// geometry `since` describes is gone. Within a scene this mirrors
    /// [`Self::is_dirty`]'s comparison: a differing top edit id means changed;
    /// a matching empty stack (`None`) is trusted only while no applied edit
    /// has been evicted since the slice was recorded. Can over-report a change,
    /// never under-report it.
    pub(crate) fn slice_geometry_changed(&self, since: SceneRevision) -> bool {
        let current = self.scene_revision();
        if current != since {
            return true;
        }
        current.top_edit.is_none() && self.evicted_since_slice.get()
    }

    /// Stores the slice produced for the current scene, marking the present
    /// geometry as its baseline (a fresh eviction window). Slice staleness is
    /// tracked separately from the save-dirty signal, so this does not touch
    /// [`Self::is_dirty`]. Returns the slice it replaced: a Fix All run keeps
    /// it to put back on Cancel (#163).
    pub(crate) fn set_slice_result(&self, result: SliceResult) -> Option<SliceResult> {
        let replaced = self.slice_result.borrow_mut().replace(result);
        self.evicted_since_slice.set(false);
        self.slice_generation
            .set(self.slice_generation.get().wrapping_add(1));
        self.notify(SceneEvent::SliceChanged);
        replaced
    }

    /// Makes the held slice export and show its pixels with `level`, the
    /// anti-aliasing in force (#19). The level only changes the raster drawn
    /// from the contours, so the slice stays current; a project reopened, or
    /// a plate's slice brought back, takes the level in force this way.
    pub(crate) fn follow_aa_level(&self, level: AaLevel) {
        if let Some(held) = self.slice_result.borrow_mut().as_mut() {
            held.params.aa_level = level;
        }
    }

    /// Makes the held slice export with the surfaces that face up smoothed
    /// (#814), or not. Like the anti-aliasing level (#19), it only changes
    /// what an export draws, so the slice stays current.
    pub(crate) fn follow_z_aa(&self, on: bool) {
        self.z_aa.set(on);
    }

    /// Whether an export of the held slice smooths the surfaces that face up
    /// (#814).
    pub(crate) fn z_aa(&self) -> bool {
        self.z_aa.get()
    }

    /// Returns the held slice, or `None` when the current scene has not been
    /// sliced. Clones the contours; [`Self::with_slice_layer`] reads a layer in
    /// place.
    pub(crate) fn held_slice(&self) -> Option<SliceResult> {
        self.slice_result.borrow().clone()
    }

    /// Returns the parameters the held slice ran with, or `None` when the
    /// current scene has not been sliced.
    pub(crate) fn slice_params(&self) -> Option<SliceParams> {
        self.slice_result
            .borrow()
            .as_ref()
            .map(|result| result.params.clone())
    }

    /// Returns the values the held slice's layers were cut with, or `None`
    /// when no slice is held or they are unknown.
    pub(crate) fn slice_layer_values(&self) -> Option<LayerValues> {
        self.slice_result
            .borrow()
            .as_ref()
            .and_then(|result| result.layers)
    }

    /// Returns how many layers the held slice has, or `None` when no slice is
    /// held.
    pub(crate) fn slice_layer_count(&self) -> Option<u32> {
        self.slice_result
            .borrow()
            .as_ref()
            .map(|result| result.contours.schedule().total_layers())
    }

    /// Returns the top Z of the held slice's layer at `index`, in mm above the
    /// plate, or `None` when no slice is held or `index` is past the last
    /// layer.
    pub(crate) fn slice_layer_top_z(&self, index: u32) -> Option<f64> {
        self.slice_result.borrow().as_ref().and_then(|result| {
            result
                .contours
                .schedule()
                .iter_slab_tops()
                .nth(index as usize)
        })
    }

    /// Returns a counter that changes every time a slice result is stored, so
    /// callers caching per-slice data can tell a re-slice happened.
    pub(crate) fn slice_generation(&self) -> u64 {
        self.slice_generation.get()
    }

    /// Records the printer file the Slice tab exports as (#60).
    pub(crate) fn set_print_format(&self, format: Option<PrinterFileFormat>) {
        self.print_format.set(format);
    }

    /// The printer file the Slice tab exports as, `None` before it shows one.
    pub(crate) fn print_format(&self) -> Option<PrinterFileFormat> {
        self.print_format.get()
    }

    /// Runs `f` against the held slice's layer at `index`, or returns `None`
    /// when no slice is held or the index is past the last layer. The layer is
    /// borrowed in place, so the cap raster is built without cloning the
    /// contour.
    pub(crate) fn with_slice_layer<R>(
        &self,
        index: u32,
        f: impl FnOnce(&ContourLayer) -> R,
    ) -> Option<R> {
        self.slice_result
            .borrow()
            .as_ref()
            .and_then(|result| result.contours.stack().layers().get(index as usize).map(f))
    }

    /// Packages the held slices for persistence, or returns `None` when writing
    /// them would be wrong (no slice is held, the geometry changed since the
    /// slice ran, or the slice ran under a schedule that no longer matches
    /// `current_schedule`). Printer, resin and anti-aliasing choices do not
    /// count here, because the vector slices do not depend on them.
    pub(crate) fn slices_for_persist(
        &self,
        current_schedule: &LayerSchedule,
    ) -> Option<(PlateSlices, String)> {
        let held = self.slice_result.borrow();
        let held = held.as_ref()?;
        if self.slice_geometry_changed(held.params.geometry) {
            return None;
        }
        let schedule = held.contours.schedule();
        if schedule != current_schedule {
            return None;
        }
        let plate = PlateSlices {
            contours: held.contours.shared_stack(),
            slab_tops: schedule.iter_slab_tops().collect(),
        };
        Some((plate, held.token.clone()))
    }

    fn top_edit_id(&self) -> Option<u64> {
        // Marks are not in the file (#512).
        self.undo_stack
            .borrow()
            .iter()
            .rev()
            .find(|entry| entry.marks.is_none())
            .map(|entry| entry.id)
    }

    /// The newest committed edit that is more than paint: the marker of the
    /// geometry, as [`Self::top_edit_id`] is of everything a file holds.
    fn head_edit_id(&self) -> Option<u64> {
        self.undo_stack
            .borrow()
            .iter()
            .rev()
            .find(|entry| !entry.rides_on_top())
            .map(|entry| entry.id)
            .or(self.evicted_head.get())
    }

    /// Takes `entry`, the oldest, off the stack for good: it stays applied.
    /// The bytes of the meshes the history holds, each once (#269).
    fn history_bytes(&self) -> usize {
        let mut seen: HashSet<*const IndexedMesh> = HashSet::new();
        let mut bytes = 0;
        for entry in self
            .undo_stack
            .borrow()
            .iter()
            .chain(self.redo_stack.borrow().iter())
        {
            edit_meshes(&entry.edit, &mut |mesh| {
                if seen.insert(Arc::as_ptr(mesh)) {
                    bytes += mesh_bytes(mesh);
                }
            });
        }
        bytes
    }

    /// Drops the oldest steps while the history holds more than
    /// [`HISTORY_BYTE_BUDGET`] (#269); the newest step always stays.
    fn trim_history(&self) {
        self.trim_history_to(HISTORY_BYTE_BUDGET);
    }

    fn trim_history_to(&self, budget: usize) {
        while self.undo_stack.borrow().len() > 1 && self.history_bytes() > budget {
            let gone = self.undo_stack.borrow_mut().pop_front();
            if let Some(gone) = gone {
                self.note_evicted(&gone);
            }
        }
    }

    fn note_evicted(&self, entry: &HistoryEntry) {
        if entry.marks.is_some() {
            return;
        }
        self.evicted_since_save.set(true);
        self.evicted_since_slice.set(true);
        if !entry.paint_only {
            self.evicted_head.set(Some(entry.id));
        }
    }

    /// Fires [`SceneEvent::DirtyChanged`] when the dirty value no longer
    /// matches the `was_dirty` snapshot the caller took before mutating.
    fn notify_dirty_change(&self, was_dirty: bool) {
        if self.is_dirty() != was_dirty {
            self.notify(SceneEvent::DirtyChanged);
        }
    }

    /// Records an unsaved change to project-level state that does not live on
    /// the undo stack (the scene's own print choices). Feeds [`Self::is_dirty`]
    /// (the save-dirty / unsaved-changes signal that drives Save and the
    /// close-prompt) and is cleared by [`Self::mark_saved`]. Slice staleness,
    /// whether a computed slice still matches its inputs, is tracked
    /// separately. Fires [`SceneEvent::DirtyChanged`] on an actual clean->dirty
    /// flip.
    fn mark_project_state_unsaved(&self) {
        let was_dirty = self.is_dirty();
        self.unsaved_project_state.set(true);
        self.project_state_generation
            .set(self.project_state_generation.get().wrapping_add(1));
        self.notify_dirty_change(was_dirty);
    }

    fn bump_scene_generation(&self) {
        self.scene_generation
            .set(self.scene_generation.get().wrapping_add(1));
    }

    /// Drops any pending undo/redo entries. Returns whether either stack was
    /// non-empty before the call: callers that fire `UndoStackChanged` only
    /// when an observable change happened use this to gate the notification.
    fn clear_history(&self) -> bool {
        let mut undo = self.undo_stack.borrow_mut();
        let mut redo = self.redo_stack.borrow_mut();
        let had = !undo.is_empty() || !redo.is_empty();
        undo.clear();
        redo.clear();
        had
    }

    pub(crate) fn selection(&self) -> Selection {
        self.selection.current()
    }

    pub(crate) fn set_selection(&self, sel: Selection) {
        // A group's member brings its group (#475); hidden and locked
        // models are never picked (#16).
        let sel = self.without_unpickable(self.with_groups(sel));
        if self.selection.is(&sel) {
            return;
        }
        self.selection.set(sel);
        self.notify(SceneEvent::SelectionChanged);
    }

    /// The groups of models (#475), each with its members still in the
    /// scene, of two or more.
    pub(crate) fn groups(&self) -> Vec<Vec<NodeId>> {
        let present: Vec<NodeId> = self
            .with_scene(|spatial| (0..).map_while(|i| spatial.leaf_id_at_index(i)).collect())
            .unwrap_or_default();
        self.groups
            .borrow()
            .iter()
            .map(|g| {
                g.iter()
                    .copied()
                    .filter(|id| present.contains(id))
                    .collect::<Vec<_>>()
            })
            .filter(|g| g.len() >= 2)
            .collect()
    }

    /// The group `model` belongs to, if any (#475).
    pub(crate) fn group_of(&self, model: NodeId) -> Option<Vec<NodeId>> {
        self.groups().into_iter().find(|g| g.contains(&model))
    }

    /// Groups `models` (#475): two or more models become one group, taking
    /// in whole any group one of them belonged to. Whether a group was made.
    pub(crate) fn group(&self, models: &[NodeId]) -> bool {
        let mut members: Vec<NodeId> = Vec::new();
        let groups = self.groups();
        for &m in models {
            match groups.iter().find(|g| g.contains(&m)) {
                Some(g) => members.extend(g.iter().copied()),
                None => members.push(m),
            }
        }
        members.sort_by_key(|id| self.row_of(*id));
        members.dedup();
        if members.len() < 2 {
            return false;
        }
        let mut kept: Vec<Vec<NodeId>> = groups
            .into_iter()
            .filter(|g| !g.iter().any(|m| members.contains(m)))
            .collect();
        kept.push(members);
        self.push_groups(kept);
        true
    }

    /// Takes `models` out of their groups (#475): each group one of them
    /// belongs to is undone, its members staying where they are. Whether
    /// any was.
    pub(crate) fn ungroup(&self, models: &[NodeId]) -> bool {
        let groups = self.groups();
        let kept: Vec<Vec<NodeId>> = groups
            .iter()
            .filter(|g| !g.iter().any(|m| models.contains(m)))
            .cloned()
            .collect();
        let changed = kept.len() != groups.len();
        if changed {
            self.push_groups(kept);
        }
        changed
    }

    /// Sets the groups to `after`, as one step of history (#475). The
    /// models that joined or left a group and have supports wait for new
    /// ones, made with their group as one structure: the run completes this
    /// step, so Undo takes the groups and the supports back together.
    fn push_groups(&self, after: Vec<Vec<NodeId>>) {
        let before = self.groups.borrow().clone();
        let member = |gs: &[Vec<NodeId>], m: NodeId| gs.iter().position(|g| g.contains(&m));
        let mut moved: Vec<NodeId> = before.iter().chain(&after).flatten().copied().collect();
        moved.sort_unstable();
        moved.dedup();
        // A member whose group is the same as before keeps its supports.
        moved.retain(|&m| {
            let (b, a) = (member(&before, m), member(&after, m));
            match (b, a) {
                (Some(b), Some(a)) => before[b] != after[a],
                _ => true,
            }
        });
        let with_sets: Vec<NodeId> = crate::overhang_tips::shown_sets(self)
            .iter()
            .map(|s| s.model)
            .collect();
        moved.retain(|m| with_sets.contains(m));
        self.put_groups(after.clone());
        self.push_entry(
            SceneEdit::Compound(Vec::new()),
            &moved,
            None,
            Some((before, after)),
        );
    }

    /// Sets the groups to `groups` (#475), as Undo and Redo do.
    fn put_groups(&self, groups: Vec<Vec<NodeId>>) {
        *self.groups.borrow_mut() = groups;
        self.notify(SceneEvent::SelectionChanged);
    }

    /// `sel` with every member of a group one of its leaves is in.
    fn with_groups(&self, sel: Selection) -> Selection {
        if self.groups.borrow().is_empty() {
            return sel;
        }
        let groups = self.groups();
        let mut leaves: Vec<crate::selection::LeafId> = sel.leaves().to_vec();
        for g in &groups {
            if g.iter().any(|m| sel.contains(*m)) {
                for &m in g {
                    if !leaves.iter().any(|l| l.node_id() == m) {
                        leaves.push(crate::selection::LeafId(m));
                    }
                }
            }
        }
        if leaves.len() == sel.len() {
            sel
        } else {
            Selection::of(leaves)
        }
    }

    /// Where `id` stands in the scene's list of leaves.
    fn row_of(&self, id: NodeId) -> usize {
        self.with_scene(|spatial| {
            (0..)
                .map_while(|i| spatial.leaf_id_at_index(i))
                .position(|leaf| leaf == id)
        })
        .flatten()
        .unwrap_or(usize::MAX)
    }

    /// The groups as rows of the scene's list of leaves, for the project.
    fn group_rows(&self) -> Vec<Vec<u32>> {
        self.groups()
            .iter()
            .map(|g| {
                g.iter()
                    .filter_map(|id| u32::try_from(self.row_of(*id)).ok())
                    .collect::<Vec<_>>()
            })
            .filter(|g| g.len() >= 2)
            .collect()
    }

    /// The groups of a project, from its rows.
    fn groups_of_rows(&self, rows: &[Vec<u32>]) -> Vec<Vec<NodeId>> {
        if rows.is_empty() {
            return Vec::new();
        }
        let leaves: Vec<NodeId> = self
            .with_scene(|spatial| (0..).map_while(|i| spatial.leaf_id_at_index(i)).collect())
            .unwrap_or_default();
        rows.iter()
            .map(|g| {
                g.iter()
                    .filter_map(|&r| leaves.get(r as usize).copied())
                    .collect::<Vec<_>>()
            })
            .filter(|g| g.len() >= 2)
            .collect()
    }

    /// Returns the primary selected leaf's stable [`NodeId`], or `None` when
    /// no selection exists. Equivalent to
    /// `self.selection().primary().map(LeafId::node_id)` but cheaper to call
    /// repeatedly.
    pub(crate) fn selection_primary_node_id(&self) -> Option<NodeId> {
        self.selection.primary_node_id()
    }

    /// Every selected leaf's [`NodeId`], in the order they were selected; the
    /// primary is the last.
    pub(crate) fn selection_node_ids(&self) -> Vec<NodeId> {
        self.selection.node_ids()
    }

    /// How many leaves are selected.
    pub(crate) fn selection_len(&self) -> usize {
        self.selection.len()
    }

    /// Whether the leaf `id` is among the selected.
    pub(crate) fn is_selected(&self, id: NodeId) -> bool {
        self.selection.contains(id)
    }

    /// Applies a typed scene edit. The single mutation choke-point on
    /// `SceneDocument`: routes through [`SceneSpatial::apply_edit`] (which
    /// keeps spatial caches in sync) and fires [`SceneEvent::Mutated`] or
    /// [`SceneEvent::Restructured`].
    ///
    /// On [`EditNotApplied`] the scene, the caches, and the selection are
    /// untouched and no event fires.
    ///
    /// Does **not** touch the undo stack: `push_edit` is a separate concern so
    /// live-drag ticks can mutate the scene without flooding the history.
    /// Callers that mean "apply and record" invoke `apply_edit` followed by
    /// `push_edit` at gesture-end.
    ///
    /// A model's transform edit moves its supports along while it is live
    /// ([`crate::support_follow`]).
    pub(crate) fn apply_edit(&self, edit: SceneEdit) -> Result<(), EditNotApplied> {
        let moved = crate::support_follow::moved_leaf(&edit);
        if let Some(leaf) = moved {
            crate::support_follow::anchor(self, leaf);
        }
        self.apply_edit_unfollowed(edit)?;
        if let Some(leaf) = moved {
            crate::support_follow::follow_live(self, leaf);
        }
        Ok(())
    }

    /// [`Self::apply_edit`] without the supports following a moved model: for
    /// Undo and Redo, whose entries already hold the supports' part, and for
    /// the following itself.
    pub(crate) fn apply_edit_unfollowed(&self, edit: SceneEdit) -> Result<(), EditNotApplied> {
        self.apply_edit_unfollowed_primed(edit, &[])
    }

    /// [`Self::apply_edit`] for an edit that adds meshes whose caches a
    /// worker already built (#395): each slot the edit puts one of those
    /// meshes in takes them ([`SceneSpatial::apply_edit_primed`]), so the
    /// first click on it builds nothing on this thread.
    pub(crate) fn apply_edit_primed(
        &self,
        edit: SceneEdit,
        primed: &[PrimedMesh],
    ) -> Result<(), EditNotApplied> {
        let moved = crate::support_follow::moved_leaf(&edit);
        if let Some(leaf) = moved {
            crate::support_follow::anchor(self, leaf);
        }
        self.apply_edit_unfollowed_primed(edit, primed)?;
        if let Some(leaf) = moved {
            crate::support_follow::follow_live(self, leaf);
        }
        Ok(())
    }

    fn apply_edit_unfollowed_primed(
        &self,
        edit: SceneEdit,
        primed: &[PrimedMesh],
    ) -> Result<(), EditNotApplied> {
        let mut slot = self.spatial.borrow_mut();
        let Some(spatial) = slot.as_mut() else {
            return Err(EditNotApplied::NoSceneLoaded);
        };
        // Decide selection-clearing and the post-mutation event kind BEFORE
        // moving the edit into spatial.apply_edit: the typed-edit enum is not
        // `Copy`, and `RemoveLeaf` may be nested under a `Compound` produced by
        // paste-undo, so a plain `match` post-apply is not enough.
        let removed = selected_leaves_removed_by(&edit, &self.selection);
        let event = if edit.is_structural() {
            SceneEvent::Restructured
        } else if edit.is_paint_only() {
            SceneEvent::Painted
        } else {
            SceneEvent::Mutated
        };
        spatial
            .apply_edit_primed(edit, primed)
            .map_err(EditNotApplied::Rejected)?;
        drop(slot);
        // If the edit tombstoned selected leaves, drop them from the selection
        // so observers don't keep pointing at an empty arena slot; the other
        // selected leaves stay selected. Fires SelectionChanged after the
        // mutation event so listeners that recompute on mutation see the
        // updated selection.
        let selection_cleared = if removed.is_empty() {
            false
        } else {
            let kept = self
                .selection
                .current()
                .retained(|id| !removed.contains(&id));
            self.selection.set(kept);
            true
        };
        self.notify(event);
        if selection_cleared {
            self.notify(SceneEvent::SelectionChanged);
        }
        Ok(())
    }

    /// Records a reversible edit on the undo stack. No-op edits (`before ==
    /// after`) are dropped silently so a gesture that began and ended in the
    /// same place doesn't clutter history. A successful push clears the redo
    /// stack: a fresh edit invalidates the previously-rolled-back trail.
    ///
    /// A model moved in X/Y or turned about the vertical axis takes its
    /// supports with it, redrawn in the same entry, also among several models
    /// moved in one edit ([`crate::support_follow::commit`]). A model moved in Z, tilted
    /// or scaled loses them in the entry, and waits for new ones
    /// ([`Self::supports_wanted`]); models the entry before still waited for
    /// wait on.
    ///
    /// Paint left on a mesh the edit replaced goes to the new mesh in the same
    /// entry ([`Self::with_paint_carried`]).
    pub(crate) fn push_edit(&self, edit: SceneEdit) {
        self.push_edit_wanting(edit, &[]);
    }

    /// [`Self::push_edit`], with the models `wanting` also left waiting for
    /// supports made here ([`Self::supports_wanted`]): Replace with
    /// Breadslicer supports removes a model's imported supports in an entry
    /// that its new supports then complete (#259).
    pub(crate) fn push_edit_wanting(&self, edit: SceneEdit, wanting: &[NodeId]) {
        self.push_entry(edit, wanting, None, None);
    }

    /// [`Self::push_edit_wanting`], with the plates it changes (#545): an
    /// entry that changes them is kept with an empty edit too.
    fn push_entry(
        &self,
        edit: SceneEdit,
        wanting: &[NodeId],
        plates: Option<(Vec<String>, Vec<String>)>,
        groups: Option<GroupsChange>,
    ) {
        let mut committed = crate::support_follow::commit(self, edit);
        for model in wanting {
            if !committed.regenerate.contains(model) {
                committed.regenerate.push(*model);
            }
        }
        let (edit, moved) = (committed.edit, committed.moved);
        if edit.is_noop() && plates.is_none() && groups.is_none() {
            return;
        }
        let edit = self.with_paint_carried(edit);
        crate::breadcrumbs::note(&format!("edit: {}", edit_label(&edit)));
        let carried = self
            .undo_stack
            .borrow()
            .back()
            .and_then(|entry| entry.wants.clone());
        let wants = self.wants_after(carried, &committed.regenerate, committed.hand_edits_lost);
        let was_dirty = self.is_dirty();
        let id = self.next_edit_id.get();
        self.next_edit_id.set(id + 1);
        {
            let mut undo = self.undo_stack.borrow_mut();
            if undo.len() == UNDO_STACK_CAP
                && let Some(gone) = undo.pop_front()
            {
                self.note_evicted(&gone);
            }
            // An empty edit that changes the plates or the groups is no
            // paint stroke: what completes it completes it (#475).
            let paint_only = edit.is_paint_only() && plates.is_none() && groups.is_none();
            undo.push_back(HistoryEntry {
                id,
                edit,
                wants,
                paint_only,
                marks: None,
                plates,
                groups,
                flags: None,
            });
        }
        self.redo_stack.borrow_mut().clear();
        self.trim_history();
        for moved in moved {
            // As a hand edit does: the moved set's session is the one that
            // drew it as the scene now stands.
            crate::support_persist::record(
                self,
                &self.support_sessions,
                moved.leaf,
                moved.model,
                moved.session,
            );
        }
        // A model this edit brought in stands where it was given to (#554).
        self.note_first_placements(&[]);
        self.notify(SceneEvent::UndoStackChanged);
        self.notify_dirty_change(was_dirty);
    }

    /// Records `step`, already made, as one entry of history (#512): marks
    /// the scene does not hold, such as the drains placed on a model before
    /// it is hollowed. What the entry before left waiting is carried.
    pub(crate) fn push_marks_step(&self, step: MarksStep) {
        if !self.is_loaded() {
            return;
        }
        crate::breadcrumbs::note(&format!("edit: {}", step.label));
        let wants = self
            .undo_stack
            .borrow()
            .back()
            .and_then(|entry| entry.wants.clone());
        let id = self.next_edit_id.get();
        self.next_edit_id.set(id + 1);
        {
            let mut undo = self.undo_stack.borrow_mut();
            if undo.len() == UNDO_STACK_CAP
                && let Some(gone) = undo.pop_front()
            {
                self.note_evicted(&gone);
            }
            undo.push_back(HistoryEntry {
                id,
                edit: SceneEdit::Compound(Vec::new()),
                wants,
                paint_only: false,
                marks: Some(step),
                plates: None,
                groups: None,
                flags: None,
            });
        }
        self.redo_stack.borrow_mut().clear();
        self.notify(SceneEvent::UndoStackChanged);
    }

    /// `edit`, just applied, with the paint it left behind carried to the
    /// meshes the leaves show now (#183), as one entry: Undo brings the mesh
    /// and the paint back together. Repair, Hollow and whatever else swaps a
    /// painted mesh all pass here, so no paint is lost unseen: what did not
    /// reach the new mesh goes to [`Self::take_paint_report`] and the events.
    fn with_paint_carried(&self, edit: SceneEdit) -> SceneEdit {
        if !edit.is_structural() {
            return edit;
        }
        let stale: Vec<_> = self
            .with_scene(|spatial| {
                let graph = spatial.graph();
                graph
                    .stale_surface_tags()
                    .into_iter()
                    .filter_map(|(leaf, kind, tags)| {
                        let mesh = graph.leaf_mesh_arc(leaf)?.clone();
                        Some((leaf, kind, tags, mesh))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if stale.is_empty() {
            return edit;
        }
        let mut edits = vec![edit];
        for (leaf, kind, tags, mesh) in stale {
            let carried = carry_tags(&tags, &mesh);
            self.note_paint_carried(leaf, kind, &carried);
            let set = SceneEdit::SetSurfaceTags {
                node_id: leaf,
                kind,
                before: Some(tags),
                after: carried.tags,
            };
            if self.apply_edit_unfollowed(set.clone()).is_ok() {
                edits.push(set);
            }
        }
        SceneEdit::Compound(edits)
    }

    /// The edits that put `paint`, worked out by a worker, on the new meshes,
    /// to go in the edit that swaps them. Paint that changed since is left
    /// out: [`Self::with_paint_carried`] takes it as it stands by then.
    pub(crate) fn paint_edits(&self, paint: &[CarriedPaint]) -> Vec<SceneEdit> {
        paint
            .iter()
            .filter(|p| {
                self.with_scene(|spatial| {
                    spatial
                        .graph()
                        .stored_surface_tags(p.leaf, p.kind)
                        .is_some_and(|tags| tags.same_values(&p.before))
                })
                .unwrap_or(false)
            })
            .map(|p| {
                self.note_paint_carried(p.leaf, p.kind, &p.carried);
                SceneEdit::SetSurfaceTags {
                    node_id: p.leaf,
                    kind: p.kind,
                    before: Some(p.before.clone()),
                    after: p.carried.tags.clone(),
                }
            })
            .collect()
    }

    /// Adds what became of `leaf`'s paint to the report, in real mm².
    fn note_paint_carried(&self, leaf: NodeId, kind: PaintKind, carried: &CarriedTags) {
        let scale = self
            .with_scene(|spatial| spatial.leaf(leaf).map(|q| area_scale(&q.world_transform())))
            .flatten()
            .unwrap_or(1.0);
        let (area_before, area_after) = (carried.area_before * scale, carried.area_after * scale);
        crate::breadcrumbs::note(&format!(
            "paint: {area_after:.1} of {area_before:.1} mm2 carried to the new mesh of {kind:?} paint"
        ));
        self.paint_report.borrow_mut().push(PaintCarried {
            leaf,
            kind,
            area_before,
            area_after,
        });
    }

    /// What the last edit that replaced a painted mesh did to its paint; each
    /// report is given once.
    pub(crate) fn take_paint_report(&self) -> Vec<PaintCarried> {
        std::mem::take(&mut *self.paint_report.borrow_mut())
    }

    /// The paint of `kind` on `leaf`, as the scene holds it now: a share of
    /// it, not a copy.
    pub(crate) fn surface_tags(&self, leaf: NodeId, kind: PaintKind) -> Option<SurfaceTags> {
        self.with_scene(|spatial| spatial.graph().surface_tags(leaf, kind).cloned())
            .flatten()
    }

    /// The models waiting for supports once an edit is applied: those the
    /// entry before left waiting and those it took the supports of, each
    /// where the scene now has it. A model the scene no longer holds waits
    /// no more.
    fn wants_after(
        &self,
        carried: Option<SupportsWanted>,
        taken: &[NodeId],
        hand_edits_lost: bool,
    ) -> Option<SupportsWanted> {
        let hand_edits_lost =
            hand_edits_lost || carried.as_ref().is_some_and(|w| w.hand_edits_lost);
        let mut ids = carried.map(|w| w.ids()).unwrap_or_default();
        for id in taken {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        let models: Vec<(NodeId, Transform3D)> = self
            .with_scene(|spatial| {
                ids.iter()
                    .filter_map(|&id| Some((id, spatial.leaf(id)?.world_transform())))
                    .collect()
            })
            .unwrap_or_default();
        (!models.is_empty()).then_some(SupportsWanted {
            models,
            hand_edits_lost,
        })
    }

    /// The models waiting for new supports (#153), and the scene revision
    /// that left them waiting: those of the newest entry, while nothing is
    /// left to redo (an entry with edits after it cannot take new ones in).
    pub(crate) fn supports_wanted(&self) -> Option<(SceneRevision, SupportsWanted)> {
        if !self.redo_stack.borrow().is_empty() {
            return None;
        }
        let wants = self.undo_stack.borrow().back()?.wants.clone()?;
        Some((self.scene_revision(), wants))
    }

    /// Takes `models` off the models waiting for supports, while the scene
    /// is still at `revision`: they got supports, or the person cancelled
    /// the run that would have made them.
    pub(crate) fn settle_supports_wanted(&self, revision: SceneRevision, models: &[NodeId]) {
        if self.scene_revision() != revision {
            return;
        }
        let mut undo = self.undo_stack.borrow_mut();
        // Strokes since then carry what that entry left waiting.
        for entry in undo.iter_mut().rev() {
            if let Some(wants) = &mut entry.wants {
                wants.models.retain(|(id, _)| !models.contains(id));
                if wants.models.is_empty() {
                    entry.wants = None;
                }
            }
            if !entry.rides_on_top() {
                break;
            }
        }
    }

    /// Applies `edit` and adds it to the newest entry, which then undoes
    /// both together, and takes `settled` off the models it left waiting:
    /// the new supports of a model a move in Z, a tilt or a scale took
    /// them from (#153). The entry gets a new id, so the scene revision moves
    /// on (a save or a slice before it no longer matches). Strokes made since
    /// stay entries of their own, on top. Returns `Ok(false)`, applying
    /// nothing, when the scene is no longer at `revision` or something is
    /// left to redo.
    pub(crate) fn complete_last_edit(
        &self,
        revision: SceneRevision,
        edit: SceneEdit,
        settled: &[NodeId],
    ) -> Result<bool, SceneError> {
        if self.scene_revision() != revision || !self.redo_stack.borrow().is_empty() {
            return Ok(false);
        }
        let Some(head) = self
            .undo_stack
            .borrow()
            .iter()
            .rposition(|entry| !entry.rides_on_top())
        else {
            return Ok(false);
        };
        let was_dirty = self.is_dirty();
        match self.apply_edit_unfollowed(edit.clone()) {
            Ok(()) => {}
            Err(EditNotApplied::NoSceneLoaded) => return Ok(false),
            Err(EditNotApplied::Rejected(error)) => return Err(error),
        }
        self.settle_supports_wanted(revision, settled);
        {
            let mut undo = self.undo_stack.borrow_mut();
            let entry = &mut undo[head];
            let first = std::mem::replace(&mut entry.edit, SceneEdit::Compound(Vec::new()));
            entry.edit = SceneEdit::Compound(vec![first, edit]);
            // New ids from the entry up, so neither a slice nor a save point
            // sitting on the strokes above it reads as current.
            for entry in undo.iter_mut().skip(head) {
                let id = self.next_edit_id.get();
                self.next_edit_id.set(id + 1);
                entry.id = id;
            }
        }
        self.notify(SceneEvent::UndoStackChanged);
        self.notify_dirty_change(was_dirty);
        Ok(true)
    }

    /// Allocates a fresh [`NodeId`] and installs a mesh-resource-backed leaf at
    /// it as the last scene root: `allocate`, `AddLeaf` and `push_edit` in 1
    /// call. Returns the new id (`Ok(None)` when no scene is loaded, `Err` when
    /// the scene rejected the edit; either way nothing is recorded).
    ///
    /// The corresponding edit goes onto the undo stack: a subsequent `undo`
    /// pops it as a `RemoveLeaf` and tombstones the leaf.
    #[allow(dead_code)]
    pub(crate) fn add_root_leaf(
        &self,
        mesh: MeshResourceId,
        local_transform: Transform3D,
    ) -> Result<Option<NodeId>, SceneError> {
        let (node_id, position) = {
            let mut slot = self.spatial.borrow_mut();
            let Some(spatial) = slot.as_mut() else {
                return Ok(None);
            };
            let position = spatial.graph().roots().len();
            (spatial.allocate_unbound_node_id(), position)
        };
        let edit = SceneEdit::AddLeaf {
            node_id,
            attachment: LeafAttachment::Root { position },
            payload: LeafPayload::MeshResource(mesh),
            local_transform,
            meta: None,
        };
        match self.apply_edit(edit.clone()) {
            Ok(()) => {
                self.push_edit(edit);
                Ok(Some(node_id))
            }
            Err(EditNotApplied::NoSceneLoaded) => Ok(None),
            Err(EditNotApplied::Rejected(error)) => Err(error),
        }
    }

    /// Reserves a leaf id and a mesh-resource id for each of `count` new
    /// leaves, each to show a mesh of its own, for an edit the caller builds
    /// (Split into bodies). Empty when no scene is loaded.
    pub(crate) fn allocate_leaf_slots(&self, count: usize) -> Vec<(NodeId, MeshResourceId)> {
        let mut slot = self.spatial.borrow_mut();
        let Some(spatial) = slot.as_mut() else {
            return Vec::new();
        };
        (0..count)
            .map(|_| {
                (
                    spatial.allocate_unbound_node_id(),
                    spatial.allocate_unbound_mesh_resource_id(),
                )
            })
            .collect()
    }

    /// Reserves `leaves` leaf ids and `resources` mesh-resource ids, for an
    /// edit the caller builds (Fill bed, #356). Empty when no scene is
    /// loaded.
    pub(crate) fn allocate_ids(
        &self,
        leaves: usize,
        resources: usize,
    ) -> (Vec<NodeId>, Vec<MeshResourceId>) {
        let mut slot = self.spatial.borrow_mut();
        let Some(spatial) = slot.as_mut() else {
            return (Vec::new(), Vec::new());
        };
        (
            (0..leaves)
                .map(|_| spatial.allocate_unbound_node_id())
                .collect(),
            (0..resources)
                .map(|_| spatial.allocate_unbound_mesh_resource_id())
                .collect(),
        )
    }

    /// Deletes every selected leaf, recording the operation as 1 undo entry
    /// however many were selected (#13).
    ///
    /// Works on any leaf the loaders or paste flow can produce:
    /// - inline-mesh and mesh-resource payloads alike;
    /// - root leaves (STL-loaded, paste-installed) and parented leaves
    ///   (OBJ-loaded under their identity-Group root) alike. The leaf's parent
    ///   and position are recorded in the edit so undo restores sibling order.
    ///
    /// Bails with `Ok(false)` (no scene mutation, no undo push) when no scene
    /// is loaded, the selection is `Selection::None`, or no selected node is
    /// a leaf; errs, recording nothing, when the scene rejected the edit.
    ///
    /// When a mesh-resource leaf was the last live reference to its
    /// `MeshResourceId`, the recorded edit also tombstones the resource so the
    /// arena stays in sync with the live-leaf population; with several leaves
    /// sharing a resource, the last of them removed takes it. Each removal is
    /// worked out on a copy of the graph with the ones before it already
    /// gone, so Undo, which reverses them in turn, puts every leaf back in
    /// its place. Inline-mesh leaves carry their own `Arc`, so removal of a
    /// lone inline-mesh leaf never produces a Compound.
    ///
    /// A model goes with its supports: its sets made here (#197) and the
    /// supports its file came with (#259), in the same entry.
    ///
    /// Returns `Ok(true)` on a successful deletion. Selection clearing and the
    /// `Restructured` event are handled by [`Self::apply_edit`].
    pub(crate) fn delete_selected_leaf(&self) -> Result<bool, SceneError> {
        self.delete_leaves(self.with_their_supports(self.selection_node_ids()))
    }

    /// Deletes the supports among the selection (a set made here, or the
    /// supports a file came with), in one entry; the models stay (#516's
    /// follow-up: Delete in the Supports tab).
    pub(crate) fn delete_selected_supports(&self) -> Result<bool, SceneError> {
        let selected = self.selection_node_ids();
        let ids: Vec<NodeId> = self
            .with_scene(|spatial| {
                selected
                    .into_iter()
                    .filter(|&id| {
                        spatial
                            .leaf(id)
                            .is_some_and(|q| sc_geom::supports::is_any_support_mesh(q.mesh()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.delete_leaves(ids)
    }

    /// Deletes the leaves `ids`, each with the resources only it used, in
    /// one entry.
    fn delete_leaves(&self, ids: Vec<NodeId>) -> Result<bool, SceneError> {
        if ids.is_empty() {
            return Ok(false);
        }
        let edits = self.removal_edits(ids);
        let edit = match <[SceneEdit; 1]>::try_from(edits) {
            Ok([edit]) => edit,
            Err(edits) if edits.is_empty() => return Ok(false),
            Err(edits) => SceneEdit::Compound(edits),
        };
        match self.apply_edit(edit.clone()) {
            Ok(()) => {
                self.push_edit(edit);
                Ok(true)
            }
            Err(EditNotApplied::NoSceneLoaded) => Ok(false),
            Err(EditNotApplied::Rejected(error)) => Err(error),
        }
    }

    /// The edits that take the leaves `ids` off, each with the resources
    /// only it used, in order: applied one after another, as a compound
    /// does.
    pub(crate) fn removal_edits(&self, ids: Vec<NodeId>) -> Vec<SceneEdit> {
        if ids.is_empty() {
            return Vec::new();
        }
        self.with_scene(|spatial| {
            if let [id] = ids[..] {
                return SceneEdit::remove_leaf_with_gc(spatial.graph(), id)
                    .into_iter()
                    .collect();
            }
            let mut scratch = spatial.graph().clone();
            let mut edits = Vec::new();
            for id in ids {
                let Some(edit) = SceneEdit::remove_leaf_with_gc(&scratch, id) else {
                    continue;
                };
                if edit.apply_to_scene(&mut scratch).is_ok() {
                    edits.push(edit);
                }
            }
            edits
        })
        .unwrap_or_default()
    }

    /// What stays lit while something is selected (#523): the selection,
    /// the model of each support set among it, and the supports of every
    /// model among both. Empty with nothing selected.
    pub(crate) fn focus_ids(&self) -> Vec<NodeId> {
        let selected = self.selection_node_ids();
        if selected.is_empty() {
            return selected;
        }
        let sessions = self.support_sessions();
        let owners: Vec<NodeId> = self
            .with_scene(|spatial| {
                selected
                    .iter()
                    .filter_map(|&id| {
                        let query = spatial.leaf(id)?;
                        if !sc_geom::supports::is_any_support_mesh(query.mesh())
                            || sc_geom::supports::is_plate_raft(query.mesh())
                        {
                            return None;
                        }
                        crate::support_persist::model_of(&sessions, id)
                            .or_else(|| crate::imported_supports::owner_of(spatial, id, None))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut ids = selected;
        for owner in owners {
            if !ids.contains(&owner) {
                ids.push(owner);
            }
        }
        // A raft for all selected is the raft of every set standing on it:
        // they and their models are lit with it.
        for set in self.sets_on_rafts(&ids) {
            for id in [Some(set), crate::support_persist::model_of(&sessions, set)]
                .into_iter()
                .flatten()
            {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        self.with_their_rafts(self.with_their_supports(ids))
    }

    /// The support sets standing on the rafts for all among `ids` (#556):
    /// those whose footprint on the plate the raft reaches.
    fn sets_on_rafts(&self, ids: &[NodeId]) -> Vec<NodeId> {
        self.with_scene(|spatial| {
            let rafts: Vec<[f32; 4]> = ids
                .iter()
                .filter(|&&id| {
                    spatial
                        .leaf(id)
                        .is_some_and(|q| sc_geom::supports::is_plate_raft(q.mesh()))
                })
                .filter_map(|&id| plate_footprint(spatial, id))
                .collect();
            if rafts.is_empty() {
                return Vec::new();
            }
            (0..)
                .map_while(|i| spatial.leaf_id_at_index(i))
                .filter(|&id| {
                    spatial.leaf(id).is_some_and(|q| {
                        let mesh = q.mesh();
                        sc_geom::supports::is_any_support_mesh(mesh)
                            && !sc_geom::supports::is_plate_raft(mesh)
                            && !sc_geom::supports::is_imported_supports(mesh)
                    })
                })
                .filter(|&id| {
                    plate_footprint(spatial, id)
                        .is_some_and(|s| rafts.iter().any(|r| footprints_meet(r, &s)))
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// `ids`, followed by the one raft for all (#556) under any support set
    /// among them: that raft is no set's own, but it stands under the sets
    /// whose footprint on the plate it reaches.
    pub(crate) fn with_their_rafts(&self, ids: Vec<NodeId>) -> Vec<NodeId> {
        self.with_scene(|spatial| {
            let footprint = |id: NodeId| plate_footprint(spatial, id);
            let sets: Vec<[f32; 4]> = ids
                .iter()
                .filter(|&&id| {
                    spatial.leaf(id).is_some_and(|q| {
                        sc_geom::supports::is_any_support_mesh(q.mesh())
                            && !sc_geom::supports::is_plate_raft(q.mesh())
                    })
                })
                .filter_map(|&id| footprint(id))
                .collect();
            if sets.is_empty() {
                return ids.clone();
            }
            let mut all = ids.clone();
            for raft in (0..).map_while(|i| spatial.leaf_id_at_index(i)) {
                if all.contains(&raft)
                    || !spatial
                        .leaf(raft)
                        .is_some_and(|q| sc_geom::supports::is_plate_raft(q.mesh()))
                {
                    continue;
                }
                let Some(r) = footprint(raft) else {
                    continue;
                };
                if sets.iter().any(|s| footprints_meet(s, &r)) {
                    all.push(raft);
                }
            }
            all
        })
        .unwrap_or(ids)
    }

    /// `ids`, followed by the supports of each model among them that are not
    /// among them already: its support sets and its imported supports.
    pub(crate) fn with_their_supports(&self, ids: Vec<NodeId>) -> Vec<NodeId> {
        let sessions = self.support_sessions();
        self.with_scene(|spatial| {
            let mut all = ids.clone();
            for &id in &ids {
                let Some(query) = spatial.leaf(id) else {
                    continue;
                };
                if sc_geom::supports::is_any_support_mesh(query.mesh()) {
                    continue;
                }
                let sets = crate::support_persist::sets_of_model(spatial, &sessions, id);
                let imported = crate::imported_supports::imported_of(spatial, id, None);
                for rider in sets.into_iter().chain(imported) {
                    if !all.contains(&rider) {
                        all.push(rider);
                    }
                }
            }
            all
        })
        .unwrap_or(ids)
    }

    /// Pastes a [`SceneFragment`] into the current scene as a new root.
    /// `placement_translation` overrides the fragment root's translation
    /// component (the caller's mouse-projection / placement-search result);
    /// rotation + scale carried by the fragment root are preserved.
    ///
    /// Mesh resources in the fragment are deduped against the target scene by
    /// `Arc::as_ptr` identity: a resource that's already registered (same-scene
    /// paste, repeated paste after an AddMeshResource has landed) is reused
    /// without emitting a new edit; otherwise an `AddMeshResource` joins the
    /// compound. The whole paste reaches the undo stack as 1 entry so a single
    /// `Ctrl+Z` reverses the entire gesture.
    ///
    /// Returns the new root leaf's `NodeId`; `Ok(None)` when no scene is loaded
    /// or the fragment carries no mesh-resource leaf roots (the only shape the
    /// current builder produces); `Err`, with nothing recorded and the
    /// selection untouched, when the scene rejected the edit.
    pub(crate) fn paste_fragment(
        &self,
        fragment: &SceneFragment,
        placement_translation: [f64; 3],
    ) -> Result<Option<NodeId>, SceneError> {
        self.paste_fragment_replacing(fragment, placement_translation, &[])
    }

    /// [`Self::paste_fragment`] with the leaves `extra` added after the
    /// pasted one, each at the root with its payload, transform and name, in
    /// the same undo entry: a prepared model's supports pasted with it
    /// (#113). Returns the pasted leaf and the added ones, in order; `None`
    /// as [`Self::paste_fragment`] has it. The pasted leaf is selected.
    pub(crate) fn paste_fragment_with(
        &self,
        fragment: &SceneFragment,
        placement_translation: [f64; 3],
        extra: Vec<(LeafPayload, Transform3D, Option<sc_scene::SceneMetadata>)>,
    ) -> Result<Option<(NodeId, Vec<NodeId>)>, SceneError> {
        let Some((paste, roots)) =
            self.paste_fragment_compound(fragment, Some(placement_translation))
        else {
            return Ok(None);
        };
        let (ids, _) = self.allocate_ids(extra.len(), 0);
        let Some(after) = self.with_scene(|spatial| spatial.graph().roots().len() + roots.len())
        else {
            return Ok(None);
        };
        if ids.len() != extra.len() {
            return Ok(None);
        }
        let mut edits = match paste {
            SceneEdit::Compound(edits) => edits,
            one => vec![one],
        };
        for (k, ((payload, local_transform, meta), &node_id)) in
            extra.into_iter().zip(&ids).enumerate()
        {
            edits.push(SceneEdit::AddLeaf {
                node_id,
                attachment: LeafAttachment::Root {
                    position: after + k,
                },
                payload,
                local_transform,
                meta,
            });
        }
        let edit = SceneEdit::Compound(edits);
        match self.apply_edit(edit.clone()) {
            Ok(()) => {
                self.push_edit(edit);
                self.set_selection(Selection::One(crate::selection::LeafId(roots[0])));
                Ok(Some((roots[0], ids)))
            }
            Err(EditNotApplied::NoSceneLoaded) => Ok(None),
            Err(EditNotApplied::Rejected(error)) => Err(error),
        }
    }

    /// [`Self::paste_fragment`] that also removes the leaves `replaced` (and
    /// the mesh resources only they used), all as 1 undo entry: a fresh
    /// support set taking the old one's place (#152). Ids that are not live
    /// leaves are skipped.
    pub(crate) fn paste_fragment_replacing(
        &self,
        fragment: &SceneFragment,
        placement_translation: [f64; 3],
        replaced: &[NodeId],
    ) -> Result<Option<NodeId>, SceneError> {
        self.paste_fragment_replacing_all(fragment, placement_translation, replaced)
            .map(|roots| roots.first().copied())
    }

    /// [`Self::paste_fragment_replacing`], returning every new root leaf, in
    /// the fragment's order (empty when nothing was pasted): a run's support
    /// sets, one per model (#197). The first is selected.
    pub(crate) fn paste_fragment_replacing_all(
        &self,
        fragment: &SceneFragment,
        placement_translation: [f64; 3],
        replaced: &[NodeId],
    ) -> Result<Vec<NodeId>, SceneError> {
        self.paste_fragment_replacing_all_after(
            None,
            fragment,
            Some(placement_translation),
            replaced,
        )
    }

    /// [`Self::paste_fragment_replacing_all`] after the edit `prior`, when
    /// given, in the same undo entry: the models a Generate press lifted off
    /// the plate (#389) and the supports generated for them, undone together.
    /// `prior` is not applied yet; with an `Err` nothing of it is.
    pub(crate) fn paste_fragment_replacing_all_after(
        &self,
        prior: Option<SceneEdit>,
        fragment: &SceneFragment,
        placement_translation: Option<[f64; 3]>,
        replaced: &[NodeId],
    ) -> Result<Vec<NodeId>, SceneError> {
        let Some((compound, new_roots)) =
            self.replacing_paste(prior, fragment, placement_translation, replaced)?
        else {
            return Ok(Vec::new());
        };
        match self.apply_edit(compound.clone()) {
            Ok(()) => {
                self.push_edit(compound);
                self.set_selection(Selection::One(crate::selection::LeafId(new_roots[0])));
                Ok(new_roots)
            }
            Err(EditNotApplied::NoSceneLoaded) => Ok(Vec::new()),
            Err(EditNotApplied::Rejected(error)) => Err(error),
        }
    }

    /// [`Self::paste_fragment_replacing_all`] at the origin, added to the
    /// newest entry rather than recorded on its own
    /// ([`Self::complete_last_edit`], which `settled` goes to): the new
    /// supports of models a move in Z, a tilt or a scale left waiting
    /// (#153). The selection stays. Returns the new root leaves, or none
    /// when the scene is no longer at `revision`.
    pub(crate) fn paste_fragment_completing(
        &self,
        fragment: &SceneFragment,
        replaced: &[NodeId],
        revision: SceneRevision,
        settled: &[NodeId],
    ) -> Result<Vec<NodeId>, SceneError> {
        if self.scene_revision() != revision {
            return Ok(Vec::new());
        }
        let Some((compound, new_roots)) = self.replacing_paste(None, fragment, None, replaced)?
        else {
            return Ok(Vec::new());
        };
        Ok(if self.complete_last_edit(revision, compound, settled)? {
            new_roots
        } else {
            Vec::new()
        })
    }

    /// The edit that makes `prior` (when given), pastes `fragment` and
    /// removes the leaves `replaced`, unapplied, and the new root leaves;
    /// `None` when no scene is loaded or nothing would be pasted.
    fn replacing_paste(
        &self,
        prior: Option<SceneEdit>,
        fragment: &SceneFragment,
        placement_translation: Option<[f64; 3]>,
        replaced: &[NodeId],
    ) -> Result<Option<(SceneEdit, Vec<NodeId>)>, SceneError> {
        let Some((paste, new_roots)) =
            self.paste_fragment_compound(fragment, placement_translation)
        else {
            return Ok(None);
        };
        let compound = if replaced.is_empty() && prior.is_none() {
            paste
        } else {
            let Some(mut graph) = self.with_scene(|spatial| spatial.graph().clone()) else {
                return Ok(None);
            };
            let mut edits = Vec::new();
            if let Some(prior) = prior {
                prior.apply_to_scene(&mut graph)?;
                edits.push(prior);
            }
            paste.apply_to_scene(&mut graph)?;
            edits.push(paste);
            // Each removal is worked out on the scene the ones before it
            // leave, so a resource two replaced leaves share goes with the
            // last of them.
            for &node_id in replaced {
                if let Some(remove) = SceneEdit::remove_leaf_with_gc(&graph, node_id) {
                    remove.apply_to_scene(&mut graph)?;
                    edits.push(remove);
                }
            }
            if edits.len() == 1 {
                edits.pop().expect("len == 1")
            } else {
                SceneEdit::Compound(edits)
            }
        };
        Ok(Some((compound, new_roots)))
    }

    /// `placement_translation` puts each pasted leaf there; `None` keeps the
    /// fragment's own transforms: support sets drawn where they stand, and a
    /// copy's set shown as another's under its turn and move (#561).
    fn paste_fragment_compound(
        &self,
        fragment: &SceneFragment,
        placement_translation: Option<[f64; 3]>,
    ) -> Option<(SceneEdit, Vec<NodeId>)> {
        let mut slot = self.spatial.borrow_mut();
        let spatial = slot.as_mut()?;
        let frag_scene = fragment.scene();
        let mut rid_map: HashMap<MeshResourceId, MeshResourceId> = HashMap::new();
        let mut edits: Vec<SceneEdit> = Vec::new();

        // Step 1: dedupe fragment's mesh resources against the target scene by
        // Arc pointer identity. Snapshot the rid list first so the immutable
        // mesh_resources_iter borrow on `frag_scene` doesn't fight subsequent
        // mutable spatial calls.
        let frag_rids: Vec<MeshResourceId> = frag_scene
            .mesh_resources_iter()
            .map(|(rid, _)| rid)
            .collect();
        for frag_rid in frag_rids {
            let frag_arc = frag_scene
                .mesh_resource_arc(frag_rid)
                .expect("frag_scene yielded a live rid");
            let target_rid = match spatial.graph().find_mesh_resource_by_arc(frag_arc) {
                Some(existing) => existing,
                None => {
                    let new_rid = spatial.allocate_unbound_mesh_resource_id();
                    edits.push(SceneEdit::AddMeshResource {
                        rid: new_rid,
                        mesh: Arc::clone(frag_arc),
                    });
                    new_rid
                }
            };
            rid_map.insert(frag_rid, target_rid);
        }

        // Step 2: walk the fragment's roots, allocate target node ids, emit
        // AddLeaf for each mesh-resource leaf root.
        let mut new_roots: Vec<NodeId> = Vec::new();
        // The paint a root takes with it, added once every leaf is in.
        let mut paint: Vec<SceneEdit> = Vec::new();
        // Pasted leaves land after the roots already there, one after another,
        // and none of the edits before them adds a root.
        let mut position = spatial.graph().roots().len();
        for &frag_root in frag_scene.roots() {
            let frag_node = frag_scene
                .node(frag_root)
                .expect("frag_scene.roots() yielded a live id");
            let frag_rid = match &frag_node.kind {
                NodeKind::Leaf(LeafPayload::MeshResource(rid)) => *rid,
                NodeKind::Leaf(LeafPayload::Mesh(_))
                | NodeKind::Group { .. }
                | NodeKind::Csg { .. }
                | NodeKind::Reference { .. } => {
                    // The SceneFragment builder only emits mesh-resource leaf
                    // roots; other shapes are skipped.
                    continue;
                }
            };
            let target_rid = rid_map[&frag_rid];
            let target_node_id = spatial.allocate_unbound_node_id();
            new_roots.push(target_node_id);
            let final_xform = match placement_translation {
                Some(at) => substitute_translation(frag_node.local_transform, at),
                None => frag_node.local_transform,
            };
            edits.push(SceneEdit::AddLeaf {
                node_id: target_node_id,
                attachment: LeafAttachment::Root { position },
                payload: LeafPayload::MeshResource(target_rid),
                local_transform: final_xform,
                // The copy keeps its model's name.
                meta: frag_node.meta.clone(),
            });
            for (leaf, kind, tags) in frag_scene.surface_tags_iter() {
                if leaf == frag_root {
                    paint.push(SceneEdit::SetSurfaceTags {
                        node_id: target_node_id,
                        kind,
                        before: None,
                        after: Some(tags.clone()),
                    });
                }
            }
            position += 1;
        }

        if new_roots.is_empty() {
            return None;
        }
        edits.extend(paint);
        let compound = if edits.len() == 1 {
            edits.into_iter().next().expect("len == 1")
        } else {
            SceneEdit::Compound(edits)
        };
        Some((compound, new_roots))
    }

    /// Takes back the newest entry while the scene is still at `revision`,
    /// as Undo would, but leaves nothing to redo: the edit of a Fix All run
    /// that was cancelled (#163) never happened. Returns `Ok(false)`,
    /// changing nothing, when the scene moved on from `revision` or there is
    /// nothing to take back; the scene's rejection otherwise, the stacks left
    /// as they were.
    pub(crate) fn retract_last_edit(&self, revision: SceneRevision) -> Result<bool, SceneError> {
        if self.scene_revision() != revision || self.pending_edit.borrow().is_some() {
            return Ok(false);
        }
        self.end_live_preview();
        let was_dirty = self.is_dirty();
        crate::support_follow::settle(self);
        // A stroke made since sits on top: the entry is no longer the newest.
        let stroked = self
            .undo_stack
            .borrow()
            .back()
            .is_some_and(HistoryEntry::rides_on_top);
        if self.scene_revision() != revision || stroked {
            return Ok(false);
        }
        let Some(entry) = self.undo_stack.borrow_mut().pop_back() else {
            return Ok(false);
        };
        match self.apply_edit_unfollowed(entry.edit.inverse()) {
            Ok(()) => {}
            Err(reason) => {
                self.undo_stack.borrow_mut().push_back(entry);
                return match reason {
                    EditNotApplied::NoSceneLoaded => Ok(false),
                    EditNotApplied::Rejected(error) => Err(error),
                };
            }
        }
        crate::breadcrumbs::note(&format!("edit: retract {}", edit_label(&entry.edit)));
        self.notify(SceneEvent::UndoStackChanged);
        self.notify_dirty_change(was_dirty);
        Ok(true)
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.undo_stack.borrow().is_empty()
    }

    pub(crate) fn can_redo(&self) -> bool {
        !self.redo_stack.borrow().is_empty()
    }

    /// Notes an edit being made off the UI thread, with what drops it
    /// (`None` once it is in, or dropped): Undo meanwhile drops it.
    pub(crate) fn set_pending_edit(&self, drop_it: Option<Rc<dyn Fn()>>) {
        *self.pending_edit.borrow_mut() = drop_it;
    }

    /// Pops the most recent edit, applies its inverse, and moves the entry onto
    /// the redo stack. Returns `Ok(true)` if an edit was applied, `Ok(false)`
    /// if there was nothing to undo (empty stack or no scene loaded), and the
    /// scene's rejection otherwise; on anything but `Ok(true)` the stacks are
    /// left as they were.
    pub(crate) fn undo(&self) -> Result<bool, SceneError> {
        // The edit being made is the last one asked for: Undo drops it.
        let pending = self.pending_edit.borrow_mut().take();
        if let Some(drop_it) = pending {
            drop_it();
            return Ok(true);
        }
        self.end_live_preview();
        let was_dirty = self.is_dirty();
        // Before the pop: it moves the revision a live move is anchored to.
        crate::support_follow::settle(self);
        let Some(entry) = self.undo_stack.borrow_mut().pop_back() else {
            return Ok(false);
        };
        if let Some(step) = &entry.marks {
            let undo = step.undo.clone();
            crate::breadcrumbs::note(&format!("edit: undo {}", step.label));
            self.redo_stack.borrow_mut().push_back(entry);
            undo();
            self.notify(SceneEvent::UndoStackChanged);
            return Ok(true);
        }
        match self.apply_edit_unfollowed(entry.edit.inverse()) {
            Ok(()) => {}
            Err(reason) => {
                // Restore the popped entry so the stack stays consistent with
                // the user's history.
                self.undo_stack.borrow_mut().push_back(entry);
                return match reason {
                    EditNotApplied::NoSceneLoaded => Ok(false),
                    EditNotApplied::Rejected(error) => Err(error),
                };
            }
        }
        crate::breadcrumbs::note(&format!("edit: undo {}", edit_label(&entry.edit)));
        if let Some((before, _)) = &entry.plates {
            self.put_plates(before.clone(), self.plates.get().active());
        }
        if let Some((before, _)) = &entry.groups {
            self.put_groups(before.clone());
        }
        if let Some((before, _)) = &entry.flags {
            self.put_flags(before.clone());
        }
        let mut redo = self.redo_stack.borrow_mut();
        if redo.len() == UNDO_STACK_CAP {
            redo.pop_front();
        }
        redo.push_back(entry);
        drop(redo);
        self.notify(SceneEvent::UndoStackChanged);
        self.notify_dirty_change(was_dirty);
        Ok(true)
    }

    /// Pops the most recent rolled-back edit, applies it forward, and moves the
    /// entry back onto the undo stack. Returns `Ok(true)` if an edit was
    /// applied, `Ok(false)` if there was nothing to redo (empty stack or no
    /// scene loaded), and the scene's rejection otherwise; on anything but
    /// `Ok(true)` the stacks are left as they were.
    pub(crate) fn redo(&self) -> Result<bool, SceneError> {
        self.end_live_preview();
        let was_dirty = self.is_dirty();
        crate::support_follow::settle(self);
        let Some(entry) = self.redo_stack.borrow_mut().pop_back() else {
            return Ok(false);
        };
        if let Some(step) = &entry.marks {
            let redo = step.redo.clone();
            crate::breadcrumbs::note(&format!("edit: redo {}", step.label));
            self.undo_stack.borrow_mut().push_back(entry);
            redo();
            self.notify(SceneEvent::UndoStackChanged);
            return Ok(true);
        }
        match self.apply_edit_unfollowed(entry.edit.clone()) {
            Ok(()) => {}
            Err(reason) => {
                self.redo_stack.borrow_mut().push_back(entry);
                return match reason {
                    EditNotApplied::NoSceneLoaded => Ok(false),
                    EditNotApplied::Rejected(error) => Err(error),
                };
            }
        }
        crate::breadcrumbs::note(&format!("edit: redo {}", edit_label(&entry.edit)));
        if let Some((_, after)) = &entry.plates {
            self.put_plates(after.clone(), self.plates.get().active());
        }
        if let Some((_, after)) = &entry.groups {
            self.put_groups(after.clone());
        }
        if let Some((_, after)) = &entry.flags {
            self.put_flags(after.clone());
        }
        let mut undo = self.undo_stack.borrow_mut();
        if undo.len() == UNDO_STACK_CAP
            && let Some(gone) = undo.pop_front()
        {
            self.note_evicted(&gone);
        }
        undo.push_back(entry);
        drop(undo);
        self.notify(SceneEvent::UndoStackChanged);
        self.notify_dirty_change(was_dirty);
        Ok(true)
    }

    /// Forgets the step Redo would make again (#552): a copy made for a drag
    /// that never moved it is gone for good.
    pub(crate) fn drop_last_redo(&self) {
        self.redo_stack.borrow_mut().pop_back();
        self.notify(SceneEvent::UndoStackChanged);
    }

    /// How many steps of history Undo can take back now.
    pub(crate) fn undo_len(&self) -> usize {
        self.undo_stack.borrow().len()
    }

    /// Joins the `count` newest steps of history into one, which Undo takes
    /// back whole (#551, #552): a duplicate and the move that placed it, or
    /// a plate and the copies made on it. Steps that change marks only are
    /// left as they are.
    pub(crate) fn join_last_steps(&self, count: usize) {
        let mut undo = self.undo_stack.borrow_mut();
        if count < 2 || undo.len() < count {
            return;
        }
        let from = undo.len() - count;
        if undo.iter().skip(from).any(|entry| entry.marks.is_some()) {
            return;
        }
        let tail: Vec<HistoryEntry> = undo.drain(from..).collect();
        let before = tail
            .iter()
            .find_map(|entry| entry.plates.as_ref().map(|(before, _)| before.clone()));
        let after = tail
            .iter()
            .rev()
            .find_map(|entry| entry.plates.as_ref().map(|(_, after)| after.clone()));
        let groups_before = tail
            .iter()
            .find_map(|entry| entry.groups.as_ref().map(|(before, _)| before.clone()));
        let groups_after = tail
            .iter()
            .rev()
            .find_map(|entry| entry.groups.as_ref().map(|(_, after)| after.clone()));
        let flags_before = tail
            .iter()
            .find_map(|entry| entry.flags.as_ref().map(|(before, _)| before.clone()));
        let flags_after = tail
            .iter()
            .rev()
            .find_map(|entry| entry.flags.as_ref().map(|(_, after)| after.clone()));
        let mut edits = Vec::with_capacity(tail.len());
        let mut last = None;
        for entry in tail {
            edits.push(entry.edit);
            last = Some((entry.id, entry.wants));
        }
        let Some((id, wants)) = last else {
            return;
        };
        undo.push_back(HistoryEntry {
            id,
            edit: SceneEdit::Compound(edits),
            wants,
            paint_only: false,
            marks: None,
            plates: before.zip(after),
            groups: groups_before.zip(groups_after),
            flags: flags_before.zip(flags_after),
        });
        drop(undo);
        self.notify(SceneEvent::UndoStackChanged);
    }

    /// Joins the two newest steps, both only moves, into one that takes
    /// each leaf from where the first found it to where the second left it
    /// (#560): Arrange all pressed again with nothing done in between. The
    /// places in the middle are no step of history any more. Steps that do
    /// more than move are joined as they are.
    pub(crate) fn squash_last_two_steps(&self) {
        let before = self.undo_len();
        self.join_last_steps(2);
        if self.undo_len() + 1 != before {
            return;
        }
        let mut undo = self.undo_stack.borrow_mut();
        let Some(last) = undo.back_mut() else {
            return;
        };
        let mut flat = Vec::new();
        flatten_edit(&last.edit, &mut flat);
        if !flat
            .iter()
            .all(|e| matches!(e, SceneEdit::SetLocalTransform { .. }))
        {
            return;
        }
        let mut moves: Vec<SceneEdit> = Vec::new();
        let mut at: HashMap<NodeId, usize> = HashMap::new();
        for e in flat {
            let SceneEdit::SetLocalTransform {
                node_id,
                before,
                after,
            } = e
            else {
                continue;
            };
            match at.get(&node_id) {
                Some(&i) => {
                    if let SceneEdit::SetLocalTransform { after: last, .. } = &mut moves[i] {
                        *last = after;
                    }
                }
                None => {
                    at.insert(node_id, moves.len());
                    moves.push(SceneEdit::SetLocalTransform {
                        node_id,
                        before,
                        after,
                    });
                }
            }
        }
        moves.retain(
            |e| !matches!(e, SceneEdit::SetLocalTransform { before, after, .. } if before == after),
        );
        last.edit = SceneEdit::Compound(moves);
    }

    /// Every local transform a leaf takes in a step of history, Undo's or
    /// Redo's: where a step could put it back (#560).
    pub(crate) fn history_transforms(&self) -> HashMap<NodeId, Vec<Transform3D>> {
        let mut out: HashMap<NodeId, Vec<Transform3D>> = HashMap::new();
        let mut flat = Vec::new();
        for entry in self
            .undo_stack
            .borrow()
            .iter()
            .chain(self.redo_stack.borrow().iter())
        {
            flatten_edit(&entry.edit, &mut flat);
        }
        for e in flat {
            match e {
                SceneEdit::SetLocalTransform {
                    node_id,
                    before,
                    after,
                } => out.entry(node_id).or_default().extend([before, after]),
                SceneEdit::AddLeaf {
                    node_id,
                    local_transform,
                    ..
                }
                | SceneEdit::RemoveLeaf {
                    node_id,
                    local_transform,
                    ..
                } => out.entry(node_id).or_default().push(local_transform),
                _ => {}
            }
        }
        out
    }

    /// Registers a listener. Returns a handle whose `Drop` removes the
    /// listener. Listeners fire in registration order.
    pub(crate) fn subscribe<F>(self: &Rc<Self>, listener: F) -> SceneSubscription
    where
        F: Fn(SceneEvent) + 'static,
    {
        let id = self.next_listener_id.get();
        self.next_listener_id.set(id.wrapping_add(1));
        self.listeners
            .borrow_mut()
            .push((id, Rc::new(listener) as Listener));
        SceneSubscription {
            id,
            document: Rc::downgrade(self),
        }
    }

    fn notify(&self, event: SceneEvent) {
        // Snapshot listeners so a listener body can re-enter `subscribe` /
        // `unsubscribe` without re-borrowing the cell.
        let snapshot: Vec<Listener> = self
            .listeners
            .borrow()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for listener in snapshot {
            listener(event);
        }
    }

    /// Notes the file each of `models`, just imported, came from (#732).
    pub(crate) fn note_model_files(&self, models: impl IntoIterator<Item = (NodeId, PathBuf)>) {
        self.model_files.borrow_mut().extend(models);
    }

    /// The file model `leaf` came from (#732): the one it was imported from,
    /// else the one the scene opened from or was last saved to.
    pub(crate) fn model_file(&self, leaf: NodeId) -> Option<PathBuf> {
        self.model_files
            .borrow()
            .get(&leaf)
            .cloned()
            .or_else(|| self.source_path.borrow().clone())
    }

    /// The file model `leaf` can be read again from (#721): the one it was
    /// imported from, else the model's file the scene opened from. Never a
    /// project: its models came from no file of their own.
    pub(crate) fn reloadable_file(&self, leaf: NodeId) -> Option<PathBuf> {
        if let Some(path) = self.model_files.borrow().get(&leaf) {
            return Some(path.clone());
        }
        if self.is_project() {
            return None;
        }
        let source = self.source_path.borrow().clone()?;
        let model = self
            .with_scene(|spatial| {
                spatial
                    .leaf(leaf)
                    .is_some_and(|q| !sc_geom::supports::is_any_support_mesh(q.mesh()))
            })
            .unwrap_or(false);
        model.then_some(source)
    }

    /// The models that came from `path` (#721), in the scene's order.
    pub(crate) fn models_from_file(&self, path: &Path) -> Vec<NodeId> {
        let leaves: Vec<NodeId> = self
            .with_scene(|spatial| (0..).map_while(|i| spatial.leaf_id_at_index(i)).collect())
            .unwrap_or_default();
        leaves
            .into_iter()
            .filter(|&leaf| self.reloadable_file(leaf).as_deref() == Some(path))
            .collect()
    }

    /// Every file the scene's models can be read again from (#721).
    pub(crate) fn model_file_paths(&self) -> Vec<PathBuf> {
        let leaves: Vec<NodeId> = self
            .with_scene(|spatial| (0..).map_while(|i| spatial.leaf_id_at_index(i)).collect())
            .unwrap_or_default();
        let mut paths: Vec<PathBuf> = Vec::new();
        for leaf in leaves {
            if let Some(path) = self.reloadable_file(leaf)
                && !paths.contains(&path)
            {
                paths.push(path);
            }
        }
        paths
    }

    /// Returns the path the current scene was loaded from. `None` when no scene
    /// is loaded; cloned out so the caller doesn't extend the borrow.
    #[cfg(test)]
    pub(crate) fn source_path(&self) -> Option<PathBuf> {
        self.source_path.borrow().clone()
    }

    /// Runs `f` on the borrowed source path, for callers that need the path
    /// only inside a closure (avoids the clone in `source_path`).
    pub(crate) fn with_source_path<R>(&self, f: impl FnOnce(&Path) -> R) -> Option<R> {
        self.source_path.borrow().as_deref().map(f)
    }

    /// Returns the source file's name with extension (for example
    /// `widget.stl`), used as the window title. `None` when no scene is loaded
    /// or the path has no final component.
    pub(crate) fn source_file_name(&self) -> Option<String> {
        self.with_named_source(|p| {
            p.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.to_owned())
        })
        .flatten()
    }

    /// Whether the scene still stands for the file it came from (#748): a
    /// project always does; a scene of models read from a file does while it
    /// holds a model, and one emptied of them stands for no file (Undo brings
    /// the name back with the models).
    pub(crate) fn stands_for_its_file(&self) -> bool {
        self.is_project()
            || self
                .with_scene(|spatial| {
                    (0..)
                        .map_while(|i| spatial.leaf_id_at_index(i))
                        .any(|leaf| {
                            spatial
                                .leaf(leaf)
                                .is_some_and(|q| !sc_geom::supports::is_any_support_mesh(q.mesh()))
                        })
                })
                .unwrap_or(false)
    }

    /// [`Self::with_source_path`] for what names the scene to the person
    /// (the title, the name an export takes): nothing once the scene no
    /// longer stands for its file ([`Self::stands_for_its_file`]).
    pub(crate) fn with_named_source<R>(&self, f: impl FnOnce(&Path) -> R) -> Option<R> {
        if self.stands_for_its_file() {
            self.with_source_path(f)
        } else {
            None
        }
    }

    /// Runs `f` against the loaded [`SceneSpatial`], if any. Returns `None`
    /// when no scene is installed. Callers must keep the closure short: the
    /// internal borrow is held for its duration. Use `spatial.graph()` for
    /// read-only navigation and `spatial.leaf(id)` for per-leaf queries.
    /// The creator's credit the file states for `node`, or for the file
    /// (#745).
    pub(crate) fn credit_of(&self, node: Option<NodeId>) -> Option<crate::credit::Credit> {
        let metadata = self.file_metadata.borrow();
        if metadata.is_empty() {
            return None;
        }
        self.with_scene(|spatial| crate::credit::Credit::of(&metadata, Some(spatial.graph()), node))
            .flatten()
    }

    pub(crate) fn with_scene<R>(&self, f: impl FnOnce(&SceneSpatial) -> R) -> Option<R> {
        self.spatial.borrow().as_ref().map(f)
    }

    pub(crate) fn is_loaded(&self) -> bool {
        self.spatial.borrow().is_some()
    }
}

/// What an area in a leaf's frame is multiplied by in the world.
fn area_scale(transform: &Transform3D) -> f64 {
    match transform {
        Transform3D::Identity => 1.0,
        Transform3D::Affine(a) => {
            let m = a.linear();
            let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
                - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
                + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
            det.abs().powf(2.0 / 3.0)
        }
    }
}

/// Returns `xform` with its translation component replaced by `translation`,
/// preserving the linear (rotation + scale) part.
fn substitute_translation(xform: Transform3D, translation: [f64; 3]) -> Transform3D {
    match xform {
        Transform3D::Identity => {
            Transform3D::Affine(AffineTransform3D::from_translation(translation))
        }
        Transform3D::Affine(a) => Transform3D::Affine(
            AffineTransform3D::from_linear_and_translation(*a.linear(), translation),
        ),
    }
}

/// Why [`SceneDocument::apply_edit`] did not apply an edit. Either way the
/// scene, the caches, and the selection are untouched.
#[derive(Debug)]
pub(crate) enum EditNotApplied {
    /// No document is loaded: a legal UI state (a shortcut firing with nothing
    /// open) that needs no dialog.
    NoSceneLoaded,
    /// The scene rejected the edit's preconditions. The GUI builds edits
    /// against the live scene, so this indicates a programming bug; callers
    /// surface it and record nothing.
    Rejected(SceneError),
}

/// The selected leaves that applying `edit` would tombstone. Handles the
/// nested case where a `RemoveLeaf` is inside a `Compound` (the shape
/// paste-undo and a several-object Delete produce).
fn selected_leaves_removed_by(edit: &SceneEdit, selection: &SelectionState) -> Vec<NodeId> {
    fn collect(edit: &SceneEdit, selection: &SelectionState, out: &mut Vec<NodeId>) {
        match edit {
            SceneEdit::RemoveLeaf { node_id, .. } => {
                if selection.contains(*node_id) {
                    out.push(*node_id);
                }
            }
            SceneEdit::Compound(edits) => {
                for e in edits {
                    collect(e, selection, out);
                }
            }
            // A leaf put back later in the same edit is still there: a
            // leaf that stops sharing its mesh ([`leaf_mesh_swap`]).
            SceneEdit::AddLeaf { node_id, .. } => out.retain(|id| id != node_id),
            SceneEdit::SetLocalTransform { .. }
            | SceneEdit::AddMeshResource { .. }
            | SceneEdit::RemoveMeshResource { .. }
            | SceneEdit::ReplaceMeshResource { .. }
            | SceneEdit::ReplaceLeafMesh { .. }
            | SceneEdit::PaintSurface { .. }
            | SceneEdit::SetSurfaceTags { .. } => {}
        }
    }
    let mut out = Vec::new();
    if selection.len() > 0 {
        collect(edit, selection, &mut out);
    }
    out
}

/// What `edit` does, in a few words for the events: its kind and how many
/// steps, never what it carries.
fn edit_label(edit: &SceneEdit) -> String {
    match edit {
        SceneEdit::SetLocalTransform { .. } => "transform".to_owned(),
        SceneEdit::AddLeaf { .. } => "add object".to_owned(),
        SceneEdit::RemoveLeaf { .. } => "remove object".to_owned(),
        SceneEdit::AddMeshResource { .. } => "add mesh".to_owned(),
        SceneEdit::RemoveMeshResource { .. } => "remove mesh".to_owned(),
        SceneEdit::ReplaceMeshResource { .. } => "replace mesh".to_owned(),
        SceneEdit::ReplaceLeafMesh { .. } => "replace object mesh".to_owned(),
        SceneEdit::PaintSurface { changes, .. } => {
            format!("paint {} face(s)", changes.face_count())
        }
        SceneEdit::SetSurfaceTags { .. } => "set paint".to_owned(),
        SceneEdit::Compound(edits) => {
            let mut kinds: Vec<String> = edits.iter().map(edit_label).collect();
            kinds.dedup();
            format!("{} step(s): {}", edits.len(), kinds.join(", "))
        }
    }
}

/// RAII handle to a `SceneDocument` subscription. Drop to unsubscribe.
pub(crate) struct SceneSubscription {
    id: u64,
    document: Weak<SceneDocument>,
}

impl Drop for SceneSubscription {
    fn drop(&mut self) {
        if let Some(doc) = self.document.upgrade() {
            doc.listeners.borrow_mut().retain(|(id, _)| *id != self.id);
        }
    }
}

/// Calls `visit` with each mesh `edit` holds (#269).
fn edit_meshes(edit: &SceneEdit, visit: &mut dyn FnMut(&Arc<IndexedMesh>)) {
    match edit {
        SceneEdit::AddLeaf { payload, .. } | SceneEdit::RemoveLeaf { payload, .. } => {
            if let LeafPayload::Mesh(mesh) = payload {
                visit(mesh);
            }
        }
        SceneEdit::AddMeshResource { mesh, .. } | SceneEdit::RemoveMeshResource { mesh, .. } => {
            visit(mesh);
        }
        SceneEdit::ReplaceMeshResource { before, after, .. }
        | SceneEdit::ReplaceLeafMesh { before, after, .. } => {
            visit(before);
            visit(after);
        }
        SceneEdit::Compound(edits) => {
            for edit in edits {
                edit_meshes(edit, visit);
            }
        }
        _ => {}
    }
}

/// What a mesh's vertices and faces take, near enough.
fn mesh_bytes(mesh: &IndexedMesh) -> usize {
    size_of_val(mesh.vertices()) + size_of_val(mesh.faces())
}

/// The box leaf `id` takes on the plate, as [min x, min y, max x, max y].
fn plate_footprint(spatial: &SceneSpatial, id: NodeId) -> Option<[f32; 4]> {
    let query = spatial.leaf(id)?;
    let aabb = query.transformed_aabb(query.world_transform())?;
    let (lo, hi) = (aabb.min().coords(), aabb.max().coords());
    Some([lo[0], lo[1], hi[0], hi[1]])
}

/// Whether two boxes on the plate touch.
fn footprints_meet(a: &[f32; 4], b: &[f32; 4]) -> bool {
    a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3]
}

#[cfg(test)]
mod scene_document_tests {
    use std::sync::Arc;

    use super::*;
    use crate::test_support::scenes::graph_with_one_object;
    use sc_mesh_core::IndexedMesh;
    use sc_mesh_core::transform::AffineTransform3D;
    use sc_mesh_core::transform::Transform3D;
    use sc_scene::{LeafPayload, NodeKind};

    /// Builds a loader-faithful empty graph: a single identity-Group root with
    /// no children, the same shape an empty-file load produces.
    fn empty_graph() -> Scene {
        let mut g = Scene::new();
        let root = g.add_group(None, Transform3D::Identity);
        g.add_root(root).expect("group root");
        g
    }

    fn fixture_path() -> PathBuf {
        PathBuf::from("/tmp/scene_document_fixture.obj")
    }

    fn translation(dx: f64) -> Transform3D {
        Transform3D::Affine(AffineTransform3D::from_translation([dx, 0.0, 0.0]))
    }

    fn obj_transform(doc: &SceneDocument, idx: usize) -> Transform3D {
        doc.with_scene(|spatial| {
            let id = spatial
                .leaf_id_at_index(idx)
                .expect("test fixture leaf exists");
            spatial
                .leaf(id)
                .expect("test fixture leaf is queryable")
                .local_transform()
        })
        .unwrap()
    }

    #[test]
    fn new_constructs_a_document() {
        let _doc: Rc<SceneDocument> = SceneDocument::new();
    }

    #[test]
    fn fresh_document_has_no_scene() {
        let doc = SceneDocument::new();
        assert!(!doc.is_loaded());
        assert!(doc.with_scene(|_| ()).is_none());
        assert!(doc.source_path().is_none());
    }

    #[test]
    fn install_graph_makes_it_observable() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        assert!(doc.is_loaded());
        // The empty scene flattens to a single identity-root Group with no
        // leaves under it.
        assert!(doc.with_scene(|s| s.leaf_id_at_index(0).is_none()).unwrap());
        assert_eq!(doc.source_path(), Some(fixture_path()));
    }

    #[test]
    fn clear_scene_removes_it() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        doc.clear_scene();
        assert!(!doc.is_loaded());
        assert!(doc.with_scene(|_| ()).is_none());
        assert!(doc.source_path().is_none());
    }

    #[test]
    fn install_graph_replaces_a_prior_scene() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), PathBuf::from("/tmp/a.obj"));
        doc.install_graph(empty_graph(), PathBuf::from("/tmp/b.obj"));
        assert!(doc.is_loaded());
        assert_eq!(doc.source_path(), Some(PathBuf::from("/tmp/b.obj")));
    }

    #[test]
    fn install_spatial_uses_the_provided_spatial() {
        let doc = SceneDocument::new();
        doc.install_spatial(
            SceneSpatial::primed_graph(empty_graph()),
            fixture_path(),
            None,
        );
        assert!(doc.is_loaded());
        assert_eq!(doc.source_path(), Some(fixture_path()));
    }

    #[test]
    fn with_source_path_runs_only_when_a_path_is_set() {
        let doc = SceneDocument::new();
        assert!(doc.with_source_path(|_| 0_usize).is_none());
        doc.install_graph(empty_graph(), fixture_path());
        let stem = doc.with_source_path(|p| p.file_stem().unwrap().to_owned());
        assert_eq!(stem.as_deref(), Some("scene_document_fixture".as_ref()));
    }

    #[test]
    fn source_file_name_is_the_basename_with_extension() {
        let doc = SceneDocument::new();
        assert_eq!(doc.source_file_name(), None);
        let mut graph = empty_graph();
        let model = graph
            .add_leaf(
                None,
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(IndexedMesh::new(None, Vec::new(), Vec::new()))),
            )
            .expect("a leaf");
        graph.add_root(model).expect("a root");
        doc.install_graph(graph, fixture_path());
        assert_eq!(
            doc.source_file_name().as_deref(),
            Some("scene_document_fixture.obj")
        );
        // A scene of models with none left stands for no file (#748).
        doc.install_graph(empty_graph(), fixture_path());
        assert_eq!(doc.source_file_name(), None);
    }

    #[test]
    fn source_file_name_follows_a_save_as_relocation() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let stamp = doc.save_stamp();
        doc.record_project_save_for(
            ProjectPayload::default(),
            PathBuf::from("/tmp/project.3mf"),
            stamp,
        );
        assert_eq!(doc.source_file_name().as_deref(), Some("project.3mf"));
    }

    #[test]
    fn fresh_document_has_no_selection() {
        let doc = SceneDocument::new();
        assert_eq!(doc.selection(), Selection::None);
        assert_eq!(doc.selection_primary_node_id(), None);
    }

    /// Picks the [`LeafId`] of the document's first leaf, for tests that need a
    /// real `Selection::One(_)` on a 1-leaf fixture.
    fn first_leaf_id(doc: &SceneDocument) -> crate::selection::LeafId {
        crate::selection::LeafId(
            doc.with_scene(|spatial| spatial.leaf_id_at_index(0))
                .flatten()
                .expect("fixture has at least one leaf"),
        )
    }

    #[test]
    fn set_selection_round_trips() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let leaf = first_leaf_id(&doc);
        doc.set_selection(Selection::One(leaf));
        assert_eq!(doc.selection(), Selection::One(leaf));
        assert_eq!(doc.selection_primary_node_id(), Some(leaf.node_id()));
    }

    #[test]
    fn install_graph_resets_selection() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let leaf = first_leaf_id(&doc);
        doc.set_selection(Selection::One(leaf));
        // Loading another scene drops the prior selection: its NodeId belonged
        // to the previous scene's arena.
        doc.install_graph(graph_with_one_object(), fixture_path());
        assert_eq!(doc.selection(), Selection::None);
    }

    #[test]
    fn clear_scene_resets_selection() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let leaf = first_leaf_id(&doc);
        doc.set_selection(Selection::One(leaf));
        doc.clear_scene();
        assert_eq!(doc.selection(), Selection::None);
    }

    fn capture_events() -> (Rc<RefCell<Vec<SceneEvent>>>, impl Fn(SceneEvent) + 'static) {
        let log: Rc<RefCell<Vec<SceneEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let log_for_listener = log.clone();
        let listener = move |event: SceneEvent| log_for_listener.borrow_mut().push(event);
        (log, listener)
    }

    #[test]
    fn install_clear_round_trip_fires_installed_then_cleared() {
        let doc = SceneDocument::new();
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);

        doc.install_graph(empty_graph(), fixture_path());
        doc.clear_scene();

        assert_eq!(
            *log.borrow(),
            vec![SceneEvent::Installed, SceneEvent::Cleared]
        );
    }

    #[test]
    fn set_selection_only_fires_on_actual_change() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let leaf = first_leaf_id(&doc);
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);

        doc.set_selection(Selection::None); // no change from initial
        doc.set_selection(Selection::One(leaf)); // changes
        doc.set_selection(Selection::One(leaf)); // no change
        doc.set_selection(Selection::None); // changes back

        assert_eq!(
            *log.borrow(),
            vec![SceneEvent::SelectionChanged, SceneEvent::SelectionChanged]
        );
    }

    #[test]
    fn apply_edit_errors_with_no_scene_loaded() {
        let doc = SceneDocument::new();
        // The edit's contents are irrelevant: apply_edit short-circuits before
        // touching the edit when no scene is loaded. A NodeId pulled from a
        // throwaway spatial is the cheapest way to produce a typed instance.
        let some_node_id = SceneSpatial::primed_graph(graph_with_one_object())
            .leaf_id_at_index(0)
            .unwrap();
        let result = doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id: some_node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        assert!(matches!(result, Err(EditNotApplied::NoSceneLoaded)));
    }

    #[test]
    fn apply_edit_rejection_fires_no_events_and_keeps_selection() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let leaf = first_leaf_id(&doc);
        doc.set_selection(Selection::One(leaf));
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);
        // An id whose index lies beyond the loaded arena: the graph mutator
        // rejects it with DanglingNodeId.
        let mut scratch = Scene::new();
        for _ in 0..16 {
            scratch.add_group(None, Transform3D::Identity);
        }
        let bogus = scratch.allocate_unbound_node_id();
        let result = doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id: bogus,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        assert!(matches!(
            result,
            Err(EditNotApplied::Rejected(SceneError::DanglingNodeId { .. }))
        ));
        // The scene did not change, so observers hear nothing and the selection
        // stays where it was.
        assert!(log.borrow().is_empty());
        assert_eq!(doc.selection(), Selection::One(leaf));
    }

    #[test]
    fn undo_rejection_restores_the_entry_and_surfaces_the_error() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        // A poisoned history entry: its inverse (AddLeaf) targets the occupied
        // slot of the live leaf, so undo is rejected.
        let rid = Scene::new().allocate_unbound_mesh_resource_id();
        doc.push_edit(SceneEdit::RemoveLeaf {
            node_id,
            attachment: LeafAttachment::Root { position: 0 },
            payload: LeafPayload::MeshResource(rid),
            local_transform: Transform3D::Identity,
            meta: None,
        });
        assert!(doc.can_undo());
        let err = doc.undo().unwrap_err();
        assert!(matches!(
            err,
            SceneError::NodeSlotOccupied { id } if id == node_id
        ));
        // The entry stays at the top of the undo stack and nothing moved onto
        // the redo stack.
        assert!(doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn apply_edit_fires_mutated_when_a_scene_is_loaded() {
        let doc = SceneDocument::new();
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);

        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let applied = doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        assert!(applied.is_ok());
        // Installed (from install_graph), then Mutated (from apply_edit).
        assert_eq!(
            *log.borrow(),
            vec![SceneEvent::Installed, SceneEvent::Mutated]
        );
    }

    #[test]
    fn apply_edit_writes_after_into_the_scene() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let after = translation(5.0);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        })
        .unwrap();
        assert_eq!(obj_transform(&doc, 0), after);
    }

    #[test]
    fn dropping_subscription_removes_the_listener() {
        let doc = SceneDocument::new();
        let (log, listener) = capture_events();
        {
            let _sub = doc.subscribe(listener);
            doc.install_graph(empty_graph(), fixture_path());
        } // subscription drops here
        doc.clear_scene();

        assert_eq!(*log.borrow(), vec![SceneEvent::Installed]);
    }

    #[test]
    fn fresh_document_has_no_history() {
        let doc = SceneDocument::new();
        assert!(!doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn push_edit_makes_undo_available() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        assert!(doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn push_edit_skips_no_op() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: Transform3D::Identity,
        });
        assert!(!doc.can_undo());
    }

    #[test]
    fn undo_restores_before_and_enables_redo() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        // Simulate a gesture: write `after`, then record the edit.
        let after = translation(5.0);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        })
        .unwrap();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        });

        assert!(doc.undo().unwrap());
        assert_eq!(obj_transform(&doc, 0), Transform3D::Identity);
        assert!(!doc.can_undo());
        assert!(doc.can_redo());
    }

    #[test]
    fn replace_edit_bumps_the_revision_and_undo_restores_arc_identity() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let before = doc
            .with_scene(|s| Arc::clone(s.graph().leaf_mesh_arc(node_id).unwrap()))
            .unwrap();
        let after = Arc::new(IndexedMesh::new(None, Vec::new(), Vec::new()));
        let captured = doc.scene_revision();
        let edit = SceneEdit::ReplaceLeafMesh {
            node_id,
            before: Arc::clone(&before),
            after: Arc::clone(&after),
        };
        doc.apply_edit(edit.clone()).unwrap();
        doc.push_edit(edit);
        // The push moved the revision: a slice captured before this
        // mesh-content replacement must read as stale.
        assert!(doc.slice_geometry_changed(captured));
        assert!(
            doc.with_scene(|s| Arc::ptr_eq(s.graph().leaf_mesh_arc(node_id).unwrap(), &after))
                .unwrap()
        );
        assert!(doc.undo().unwrap());
        assert!(
            doc.with_scene(|s| Arc::ptr_eq(s.graph().leaf_mesh_arc(node_id).unwrap(), &before))
                .unwrap()
        );
    }

    #[test]
    fn redo_replays_after_and_re_enables_undo() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let after = translation(5.0);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        })
        .unwrap();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        });

        doc.undo().unwrap();
        assert!(doc.redo().unwrap());
        assert_eq!(obj_transform(&doc, 0), after);
        assert!(doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn fresh_push_clears_redo_trail() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let a = translation(1.0);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: a,
        })
        .unwrap();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: a,
        });
        doc.undo().unwrap();
        assert!(doc.can_redo());

        // A new branch of history invalidates the redo trail.
        let b = translation(2.0);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: b,
        })
        .unwrap();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: b,
        });
        assert!(doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn undo_and_redo_are_no_ops_when_stacks_are_empty() {
        let doc = SceneDocument::new();
        assert!(!doc.undo().unwrap());
        assert!(!doc.redo().unwrap());
        doc.install_graph(empty_graph(), fixture_path());
        assert!(!doc.undo().unwrap());
        assert!(!doc.redo().unwrap());
    }

    /// #269: past its byte budget the history drops its oldest steps, each
    /// mesh counted once, the newest step kept whatever it takes.
    #[test]
    fn the_history_keeps_to_its_byte_budget() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let mut before = Arc::new(sc_mesh_fixtures::unit_cube_mesh());
        let one = mesh_bytes(&before);
        assert!(one > 0);
        for _ in 0..6 {
            let after = Arc::new((*before).clone());
            doc.push_edit(SceneEdit::ReplaceLeafMesh {
                node_id,
                before: before.clone(),
                after: after.clone(),
            });
            before = after;
        }
        // Six steps hold seven meshes, one shared by each pair of steps.
        assert_eq!(doc.history_bytes(), 7 * one);
        doc.trim_history_to(3 * one);
        assert_eq!(doc.undo_stack.borrow().len(), 2);
        assert!(doc.history_bytes() <= 3 * one);
        doc.trim_history_to(0);
        assert_eq!(doc.undo_stack.borrow().len(), 1);
    }

    #[test]
    fn stack_caps_at_undo_stack_cap() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        // Push UNDO_STACK_CAP + 5 distinct edits; the oldest 5 should be
        // silently dropped by `pop_front`.
        for i in 0..(UNDO_STACK_CAP + 5) {
            let dx = (i + 1) as f64;
            doc.push_edit(SceneEdit::SetLocalTransform {
                node_id,
                before: translation(dx - 1.0),
                after: translation(dx),
            });
        }
        assert_eq!(doc.undo_stack.borrow().len(), UNDO_STACK_CAP);
        // Front of the deque is the oldest surviving entry; with 5 entries
        // dropped it should start at i = 5 (after = 6.0).
        let front = doc
            .undo_stack
            .borrow()
            .front()
            .map(|entry| entry.edit.clone())
            .unwrap();
        let SceneEdit::SetLocalTransform { after, .. } = front else {
            panic!("front entry was not a SetLocalTransform: {front:?}");
        };
        assert_eq!(after, translation(6.0));
    }

    #[test]
    fn install_graph_clears_undo_history() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        assert!(doc.can_undo());
        doc.install_graph(graph_with_one_object(), fixture_path());
        assert!(!doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn clear_scene_clears_undo_history() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        doc.clear_scene();
        assert!(!doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn push_edit_fires_undo_stack_changed() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);

        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        // The first committed edit also flips the document dirty.
        assert_eq!(
            *log.borrow(),
            vec![SceneEvent::UndoStackChanged, SceneEvent::DirtyChanged]
        );
    }

    #[test]
    fn undo_fires_mutated_then_undo_stack_changed() {
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let after = translation(1.0);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        })
        .unwrap();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after,
        });
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);

        doc.undo().unwrap();
        // The undo also drains the never-saved single-entry stack, returning
        // the document to its freshly-installed content, so the dirty flag
        // flips back to clean.
        assert_eq!(
            *log.borrow(),
            vec![
                SceneEvent::Mutated,
                SceneEvent::UndoStackChanged,
                SceneEvent::DirtyChanged,
            ]
        );
    }

    #[test]
    fn install_graph_emits_undo_stack_changed_only_when_history_was_non_empty() {
        let doc = SceneDocument::new();
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);

        // Empty -> empty: only `Installed`.
        doc.install_graph(graph_with_one_object(), fixture_path());
        assert_eq!(*log.borrow(), vec![SceneEvent::Installed]);

        // Push an edit, then install again: the second install must also report
        // the history clear.
        let node_id = first_leaf_id(&doc).node_id();
        doc.push_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        });
        log.borrow_mut().clear();
        doc.install_graph(graph_with_one_object(), fixture_path());
        // The replaced document was dirty; the fresh one is clean, so the
        // install also reports the dirty flip.
        assert_eq!(
            *log.borrow(),
            vec![
                SceneEvent::Installed,
                SceneEvent::UndoStackChanged,
                SceneEvent::DirtyChanged,
            ]
        );
    }

    /// Builds a loader-faithful single-resource graph: an identity-Group root
    /// plus 1 mesh resource pre-registered for paste tests to reference.
    fn graph_with_one_resource() -> (Scene, MeshResourceId) {
        let mut g = empty_graph();
        let rid = g.add_mesh_resource(IndexedMesh::new(None, Vec::new(), Vec::new()));
        (g, rid)
    }

    #[test]
    fn add_root_leaf_with_no_scene_loaded_returns_none() {
        // Build, install, then clear so we have a syntactically valid
        // MeshResourceId left over from a gone scene; the method must still
        // bail.
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        doc.clear_scene();
        assert!(
            doc.add_root_leaf(rid, Transform3D::Identity)
                .unwrap()
                .is_none()
        );
        assert!(!doc.can_undo());
    }

    #[test]
    fn add_root_leaf_installs_the_leaf_and_returns_its_id() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let xform = translation(5.0);
        let id = doc
            .add_root_leaf(rid, xform)
            .unwrap()
            .expect("scene is loaded");
        let observed = doc.with_scene(|s| {
            let node = s.graph().node(id).expect("new node lives");
            (
                node.local_transform,
                matches!(
                    node.kind,
                    NodeKind::Leaf(LeafPayload::MeshResource(r)) if r == rid
                ),
                s.graph().roots().contains(&id),
            )
        });
        assert_eq!(observed, Some((xform, true, true)));
    }

    #[test]
    fn add_root_leaf_records_an_undoable_edit() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        assert!(!doc.can_undo());
        let _ = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .expect("scene is loaded");
        assert!(doc.can_undo());
    }

    #[test]
    fn add_root_leaf_undo_round_trip_restores_scene() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let id = doc
            .add_root_leaf(rid, translation(3.0))
            .unwrap()
            .expect("scene is loaded");
        assert_eq!(doc.with_scene(|s| s.graph().node(id).is_some()), Some(true));
        doc.undo().unwrap();
        assert_eq!(
            doc.with_scene(|s| s.graph().node(id).is_some()),
            Some(false)
        );
        doc.redo().unwrap();
        let kind_ok = doc.with_scene(|s| {
            let node = s.graph().node(id).expect("redo restores the node");
            matches!(node.kind, NodeKind::Leaf(LeafPayload::MeshResource(r)) if r == rid)
        });
        assert_eq!(kind_ok, Some(true));
    }

    #[test]
    fn remove_leaf_clears_selection_when_pointing_at_removed_node() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let id = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        doc.set_selection(Selection::One(crate::selection::LeafId(id)));
        assert_eq!(doc.selection_primary_node_id(), Some(id));
        // Undo the AddLeaf so the inverse RemoveLeaf fires.
        doc.undo().unwrap();
        assert_eq!(
            doc.selection_primary_node_id(),
            None,
            "undo of paste must drop a selection pointing at the gone leaf"
        );
    }

    #[test]
    fn remove_leaf_does_not_clear_selection_pointing_at_other_node() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        // Add 2 roots so removing one leaves the other selectable.
        let kept = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        let to_remove = doc.add_root_leaf(rid, translation(5.0)).unwrap().unwrap();
        doc.set_selection(Selection::One(crate::selection::LeafId(kept)));
        // Apply the RemoveLeaf directly (skip the undo stack so the
        // selection-clear logic is exercised on a non-matching id).
        let edit = SceneEdit::RemoveLeaf {
            node_id: to_remove,
            attachment: LeafAttachment::Root { position: 2 },
            payload: LeafPayload::MeshResource(rid),
            local_transform: translation(5.0),
            meta: None,
        };
        assert!(doc.apply_edit(edit).is_ok());
        assert_eq!(doc.selection_primary_node_id(), Some(kept));
    }

    #[test]
    fn remove_leaf_fires_selection_changed_when_selection_dropped() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let id = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        doc.set_selection(Selection::One(crate::selection::LeafId(id)));
        let events: Rc<RefCell<Vec<SceneEvent>>> = Rc::default();
        let log = events.clone();
        let _sub = doc.subscribe(move |ev| log.borrow_mut().push(ev));
        doc.undo().unwrap();
        assert_eq!(
            *events.borrow(),
            vec![
                SceneEvent::Restructured,
                SceneEvent::SelectionChanged,
                SceneEvent::UndoStackChanged,
                // Undoing the only committed edit returns the document to
                // clean.
                SceneEvent::DirtyChanged,
            ]
        );
    }

    #[test]
    fn delete_selected_leaf_with_no_scene_loaded_returns_false() {
        let doc = SceneDocument::new();
        assert!(!doc.delete_selected_leaf().unwrap());
        assert!(!doc.can_undo());
    }

    #[test]
    fn delete_selected_leaf_with_no_selection_returns_false() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let _ = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        // Selection stays None (add_root_leaf does not auto-select).
        assert_eq!(doc.selection(), Selection::None);
        assert!(!doc.delete_selected_leaf().unwrap());
        // Only the AddLeaf entry from the setup is on the stack.
        let undo_entries_before = doc.undo_stack.borrow().len();
        assert_eq!(undo_entries_before, 1);
    }

    #[test]
    fn delete_selected_leaf_of_a_parented_inline_mesh_leaf_succeeds_and_round_trips() {
        // graph_with_one_object is the OBJ-loader shape: an inline-mesh leaf
        // parented under an identity-Group root. The delete primitive must
        // handle this case, and undo must restore the leaf as a child of the
        // same parent.
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let leaf = first_leaf_id(&doc);
        doc.set_selection(Selection::One(leaf));
        let parent_before = doc
            .with_scene(|s| s.graph().parent_of(leaf.node_id()))
            .flatten();

        assert!(doc.delete_selected_leaf().unwrap());

        let leaf_gone = doc
            .with_scene(|s| s.graph().node(leaf.node_id()).is_none())
            .unwrap();
        assert!(leaf_gone);
        assert_eq!(doc.selection_primary_node_id(), None);
        assert!(doc.can_undo());

        doc.undo().unwrap();

        let restored = doc
            .with_scene(|s| {
                (
                    s.graph().node(leaf.node_id()).is_some(),
                    s.graph().parent_of(leaf.node_id()),
                )
            })
            .unwrap();
        assert_eq!(restored, (true, parent_before));
    }

    #[test]
    fn delete_then_undo_restores_the_leaf_name() {
        let mut g = Scene::new();
        let root = g.add_group(None, Transform3D::Identity);
        g.add_root(root).expect("group root");
        let leaf = g
            .add_leaf(
                Some(sc_scene::SceneMetadata {
                    name: Some("Named".to_string()),
                    comment: None,
                }),
                Transform3D::Identity,
                LeafPayload::Mesh(Arc::new(IndexedMesh::new(None, Vec::new(), Vec::new()))),
            )
            .expect("add leaf");
        g.add_child(root, leaf).expect("attach leaf");
        let doc = SceneDocument::new();
        doc.install_graph(g, fixture_path());
        let leaf = first_leaf_id(&doc);
        doc.set_selection(Selection::One(leaf));

        assert!(doc.delete_selected_leaf().unwrap());
        doc.undo().unwrap();

        let name = doc
            .with_scene(|s| {
                s.graph()
                    .node(leaf.node_id())
                    .and_then(|node| node.meta.as_ref())
                    .and_then(|meta| meta.name.clone())
            })
            .flatten();
        assert_eq!(name.as_deref(), Some("Named"));
    }

    #[test]
    fn delete_selected_leaf_with_shared_rid_emits_plain_remove_leaf() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let kept = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        let to_delete = doc.add_root_leaf(rid, translation(5.0)).unwrap().unwrap();
        doc.set_selection(Selection::One(crate::selection::LeafId(to_delete)));

        assert!(doc.delete_selected_leaf().unwrap());

        let observed = doc
            .with_scene(|s| {
                (
                    s.graph().node(to_delete).is_some(),
                    s.graph().node(kept).is_some(),
                    s.graph().mesh_resources_iter().count(),
                )
            })
            .unwrap();
        assert_eq!(observed, (false, true, 1));
        assert_eq!(doc.selection_primary_node_id(), None);

        // Undo restores only the leaf; the resource was never removed because
        // the sibling kept it live.
        doc.undo().unwrap();
        let observed = doc
            .with_scene(|s| {
                (
                    s.graph().node(to_delete).is_some(),
                    s.graph().mesh_resources_iter().count(),
                )
            })
            .unwrap();
        assert_eq!(observed, (true, 1));
    }

    #[test]
    fn delete_selected_leaf_as_sole_reference_emits_compound_that_gcs_resource() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let id = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        doc.set_selection(Selection::One(crate::selection::LeafId(id)));

        assert!(doc.delete_selected_leaf().unwrap());

        // Leaf gone and resource arena's live-iter count dropped to 0: the
        // Compound also tombstoned the mesh resource.
        let observed = doc
            .with_scene(|s| {
                (
                    s.graph().node(id).is_some(),
                    s.graph().mesh_resources_iter().count(),
                )
            })
            .unwrap();
        assert_eq!(observed, (false, 0));
        assert_eq!(doc.selection_primary_node_id(), None);

        // Undo restores both leaf and resource via the inverse Compound
        // (Compound([AddMeshResource, AddLeaf])).
        doc.undo().unwrap();
        let observed = doc
            .with_scene(|s| {
                let node_back = s.graph().node(id);
                let kind_ok = matches!(
                    node_back.map(|n| &n.kind),
                    Some(NodeKind::Leaf(LeafPayload::MeshResource(r))) if *r == rid
                );
                (
                    node_back.is_some(),
                    kind_ok,
                    s.graph().mesh_resources_iter().count(),
                )
            })
            .unwrap();
        assert_eq!(observed, (true, true, 1));
    }

    #[test]
    fn delete_selected_leaf_fires_restructured_selection_changed_and_undo_stack_changed() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        let id = doc
            .add_root_leaf(rid, Transform3D::Identity)
            .unwrap()
            .unwrap();
        doc.set_selection(Selection::One(crate::selection::LeafId(id)));
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);
        assert!(doc.delete_selected_leaf().unwrap());
        assert_eq!(
            *log.borrow(),
            vec![
                SceneEvent::Restructured,
                SceneEvent::SelectionChanged,
                SceneEvent::UndoStackChanged,
            ]
        );
    }

    fn triangle_arc() -> Arc<IndexedMesh> {
        use sc_mesh_core::primitives::{IndexedTriangle, Vertex};
        Arc::new(IndexedMesh {
            meta: None,
            vertices: vec![
                Vertex::new([0.0, 0.0, 0.0]),
                Vertex::new([1.0, 0.0, 0.0]),
                Vertex::new([0.0, 1.0, 0.0]),
            ],
            faces: vec![IndexedTriangle::from_raw_indices([0, 1, 2])],
        })
    }

    #[test]
    fn paste_fragment_with_no_scene_loaded_returns_none() {
        let doc = SceneDocument::new();
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        assert!(
            doc.paste_fragment(&fragment, [0.0, 0.0, 0.0])
                .unwrap()
                .is_none()
        );
        assert!(!doc.can_undo());
    }

    #[test]
    fn paste_fragment_into_fresh_scene_emits_compound_and_installs_root() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let mesh = triangle_arc();
        let fragment = SceneFragment::from_leaf_snapshot(Arc::clone(&mesh), Transform3D::Identity);
        let new_root = doc
            .paste_fragment(&fragment, [5.0, 0.0, 0.0])
            .unwrap()
            .expect("paste into loaded scene");
        // Both AddMeshResource and AddLeaf landed: the scene has a new root
        // leaf referencing a new resource that shares the same Arc bytes as the
        // clipboard's mesh.
        let observed = doc.with_scene(|s| {
            let node = s.graph().node(new_root).expect("new root lives");
            let NodeKind::Leaf(LeafPayload::MeshResource(rid)) = node.kind else {
                panic!("expected mesh-resource leaf");
            };
            let arc_match = std::ptr::eq(
                Arc::as_ptr(&mesh),
                Arc::as_ptr(s.graph().mesh_resource_arc(rid).unwrap()),
            );
            (
                arc_match,
                s.graph().roots().contains(&new_root),
                node.local_transform,
            )
        });
        let (arc_match, is_root, xform) = observed.unwrap();
        assert!(
            arc_match,
            "target scene must share the Arc with the clipboard"
        );
        assert!(is_root);
        let Transform3D::Affine(a) = xform else {
            panic!("paste must materialise an Affine transform");
        };
        assert_eq!(*a.translation(), [5.0, 0.0, 0.0]);
    }

    #[test]
    fn paste_appends_the_new_root_and_undo_restores_the_root_order() {
        let doc = SceneDocument::new();
        let (graph, rid) = graph_with_one_resource();
        doc.install_graph(graph, fixture_path());
        doc.add_root_leaf(rid, Transform3D::Identity).unwrap();
        doc.add_root_leaf(rid, translation(5.0)).unwrap();
        let roots_before = doc.with_scene(|s| s.graph().roots().to_vec()).unwrap();
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        let new_root = doc
            .paste_fragment(&fragment, [9.0, 0.0, 0.0])
            .unwrap()
            .expect("paste into loaded scene");
        let mut expected = roots_before.clone();
        expected.push(new_root);
        assert_eq!(
            doc.with_scene(|s| s.graph().roots().to_vec()).unwrap(),
            expected
        );
        doc.undo().unwrap();
        assert_eq!(
            doc.with_scene(|s| s.graph().roots().to_vec()).unwrap(),
            roots_before
        );
    }

    #[test]
    fn paste_fragment_into_scene_that_shares_the_arc_skips_add_mesh_resource() {
        // Same-scene paste: register the mesh resource ahead of time (mimicking
        // what a prior paste landed) and confirm a second paste with a fragment
        // built from the same Arc reuses that rid via the
        // find_mesh_resource_by_arc dedup.
        let doc = SceneDocument::new();
        let mesh = triangle_arc();
        let mut graph = empty_graph();
        let existing_rid = graph.add_mesh_resource_arc(Arc::clone(&mesh));
        doc.install_graph(graph, fixture_path());
        let resources_before = doc.with_scene(|s| s.graph().mesh_resources_len()).unwrap();
        let fragment = SceneFragment::from_leaf_snapshot(Arc::clone(&mesh), Transform3D::Identity);
        let new_root = doc
            .paste_fragment(&fragment, [0.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        let (resources_after, leaf_rid) = doc
            .with_scene(|s| {
                let NodeKind::Leaf(LeafPayload::MeshResource(rid)) =
                    s.graph().node(new_root).unwrap().kind
                else {
                    panic!("expected mesh-resource leaf");
                };
                (s.graph().mesh_resources_len(), rid)
            })
            .unwrap();
        assert_eq!(
            resources_after, resources_before,
            "dedupe path must not grow the mesh-resource arena"
        );
        assert_eq!(
            leaf_rid, existing_rid,
            "the pasted leaf must reuse the existing rid"
        );
    }

    #[test]
    fn paste_fragment_records_a_single_undoable_compound() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        assert!(!doc.can_undo());
        let new_root = doc
            .paste_fragment(&fragment, [0.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        assert!(doc.can_undo());
        // 1 undo reverses the entire paste: leaf and resource both tombstoned,
        // no stranded entry left on the stack. Counts use the live-only
        // iterators because the arena Vecs keep their length even when every
        // entry is `None`.
        doc.undo().unwrap();
        let observed = doc.with_scene(|s| {
            (
                s.graph().node(new_root).is_some(),
                s.graph().mesh_resources_iter().count(),
            )
        });
        assert_eq!(observed, Some((false, 0)));
        assert!(!doc.can_undo());
    }

    /// Copies pasted from one fragment share its mesh but are separate
    /// objects: moving one leaves the other where it is, the spatial queries
    /// of each follow its own transform, and every paste and the move are
    /// one undo step each (#353).
    #[test]
    fn pasted_copies_stay_independent_and_each_paste_is_one_undo_step() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        let a = doc
            .paste_fragment(&fragment, [0.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        let b = doc
            .paste_fragment(&fragment, [10.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        let moved = Transform3D::Affine(AffineTransform3D::from_translation([0.0, 20.0, 0.0]));
        let before = doc
            .with_scene(|s| s.graph().node(a).unwrap().local_transform)
            .unwrap();
        let edit = SceneEdit::SetLocalTransform {
            node_id: a,
            before,
            after: moved,
        };
        doc.apply_edit(edit.clone()).unwrap();
        doc.push_edit(edit);
        let min_x_y = |id: NodeId| {
            doc.with_scene(|s| {
                let query = s.leaf(id).unwrap();
                let min = query
                    .transformed_aabb(query.world_transform())
                    .unwrap()
                    .min()
                    .coords();
                (min[0], min[1])
            })
            .unwrap()
        };
        assert_eq!(min_x_y(a), (0.0, 20.0));
        assert_eq!(min_x_y(b), (10.0, 0.0));
        let shared = doc
            .with_scene(|s| {
                let g = s.graph();
                (
                    Arc::ptr_eq(g.leaf_mesh_arc(a).unwrap(), g.leaf_mesh_arc(b).unwrap()),
                    g.mesh_resources_iter().count(),
                )
            })
            .unwrap();
        assert_eq!(shared, (true, 1));

        // The move, then each paste, one step at a time.
        doc.undo().unwrap();
        assert_eq!(min_x_y(a), (0.0, 0.0));
        assert_eq!(min_x_y(b), (10.0, 0.0));
        doc.undo().unwrap();
        assert!(doc.with_scene(|s| s.leaf(b).is_none()).unwrap());
        assert!(doc.with_scene(|s| s.leaf(a).is_some()).unwrap());
        doc.undo().unwrap();
        let left = doc
            .with_scene(|s| (s.leaf(a).is_some(), s.graph().mesh_resources_iter().count()))
            .unwrap();
        assert_eq!(left, (false, 0));
        assert!(!doc.can_undo());
    }

    /// A copy pasted from an inline leaf starts with the spatial caches the
    /// original already built, so the first query on it does not walk the
    /// mesh again (#353).
    #[test]
    fn a_pasted_copy_shares_the_spatial_cache_of_its_original() {
        let doc = SceneDocument::new();
        let mut g = Scene::new();
        let mesh = triangle_arc();
        let original = g
            .add_leaf(
                None,
                Transform3D::Affine(AffineTransform3D::from_translation([3.0, 0.0, -1.5])),
                LeafPayload::Mesh(Arc::clone(&mesh)),
            )
            .unwrap();
        g.add_root(original).unwrap();
        doc.install_graph(g, fixture_path());
        doc.set_selection(Selection::One(crate::selection::LeafId(original)));
        let fragment = crate::clipboard::fragment_from_document_selection(&doc).unwrap();
        let copy = doc
            .paste_fragment(&fragment, [10.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        let shared = doc
            .with_scene(|s| {
                std::ptr::eq(
                    s.leaf(original).unwrap().clusters().unwrap(),
                    s.leaf(copy).unwrap().clusters().unwrap(),
                )
            })
            .unwrap();
        assert!(shared);
    }

    #[test]
    fn paste_fragment_fires_restructured_event() {
        // Paste lands a compound that grows the node + mesh-resource arenas, so
        // the document must signal the structural change so the renderer's
        // GpuScene mirror is re-uploaded. A bare `Mutated` event would skip the
        // upload and the next render would trip the leaf-count assertion in
        // mesh_render::render.
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);
        doc.paste_fragment(&fragment, [0.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        assert!(log.borrow().contains(&SceneEvent::Restructured));
        assert!(!log.borrow().contains(&SceneEvent::Mutated));
    }

    #[test]
    fn set_local_transform_still_fires_mutated_not_restructured() {
        // A non-structural edit (gizmo tick) must keep firing `Mutated` so the
        // upload-owed flag is not flipped on every transform frame, which would
        // burn GPU bandwidth on a hot path that needs none.
        let doc = SceneDocument::new();
        doc.install_graph(graph_with_one_object(), fixture_path());
        let node_id = first_leaf_id(&doc).node_id();
        let (log, listener) = capture_events();
        let _sub = doc.subscribe(listener);
        doc.apply_edit(SceneEdit::SetLocalTransform {
            node_id,
            before: Transform3D::Identity,
            after: translation(1.0),
        })
        .unwrap();
        assert!(log.borrow().contains(&SceneEvent::Mutated));
        assert!(!log.borrow().contains(&SceneEvent::Restructured));
    }

    #[test]
    fn paste_fragment_selects_the_new_root() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        let new_root = doc
            .paste_fragment(&fragment, [0.0, 0.0, 0.0])
            .unwrap()
            .unwrap();
        assert_eq!(doc.selection_primary_node_id(), Some(new_root));
    }

    #[test]
    fn paste_fragment_redo_replays_the_compound() {
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let fragment = SceneFragment::from_leaf_snapshot(triangle_arc(), Transform3D::Identity);
        let new_root = doc
            .paste_fragment(&fragment, [1.0, 2.0, 3.0])
            .unwrap()
            .unwrap();
        doc.undo().unwrap();
        doc.redo().unwrap();
        let observed = doc.with_scene(|s| {
            let node = s.graph().node(new_root).expect("redo restores the leaf");
            (
                matches!(node.kind, NodeKind::Leaf(LeafPayload::MeshResource(_))),
                node.local_transform,
            )
        });
        let (kind_ok, xform) = observed.unwrap();
        assert!(kind_ok);
        let Transform3D::Affine(a) = xform else {
            panic!();
        };
        assert_eq!(*a.translation(), [1.0, 2.0, 3.0]);
    }

    #[test]
    fn substitute_translation_preserves_linear_part() {
        let linear = [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]];
        let original = Transform3D::Affine(AffineTransform3D::from_linear_and_translation(
            linear,
            [9.0, 9.0, 9.0],
        ));
        let updated = substitute_translation(original, [1.0, 2.0, 3.0]);
        let Transform3D::Affine(a) = updated else {
            panic!();
        };
        assert_eq!(*a.linear(), linear);
        assert_eq!(*a.translation(), [1.0, 2.0, 3.0]);
    }

    #[test]
    fn substitute_translation_promotes_identity_to_pure_translation() {
        let updated = substitute_translation(Transform3D::Identity, [4.0, 5.0, 6.0]);
        let Transform3D::Affine(a) = updated else {
            panic!();
        };
        assert_eq!(*a.translation(), [4.0, 5.0, 6.0]);
    }

    #[test]
    fn a_pasted_mesh_is_swapped_through_its_resource_and_undone() {
        // A pasted fragment (how generated supports enter the scene) holds its
        // mesh through a resource, not inline.
        let doc = SceneDocument::new();
        doc.install_graph(empty_graph(), fixture_path());
        let pasted = Arc::new(sc_mesh_fixtures::unit_cube_mesh());
        let fragment = SceneFragment::from_leaf_snapshot(pasted.clone(), Transform3D::Identity);
        doc.paste_fragment(&fragment, [0.0; 3]).unwrap();
        let mesh_of = |doc: &SceneDocument| {
            doc.with_scene(|s| {
                let leaf = s.leaf_id_at_index(0).unwrap();
                (leaf, s.graph().leaf_mesh_arc(leaf).unwrap().clone())
            })
            .unwrap()
        };
        let (leaf, before) = mesh_of(&doc);
        assert!(Arc::ptr_eq(&before, &pasted));
        let after = Arc::new(sc_mesh_fixtures::unit_cube_mesh());
        let swap = doc
            .with_scene(|s| leaf_mesh_swap(s.graph(), leaf, after.clone()))
            .flatten()
            .expect("a resource leaf has a swap");
        assert!(matches!(swap, SceneEdit::ReplaceMeshResource { .. }));
        doc.apply_edit(swap.clone()).unwrap();
        doc.push_edit(swap);
        assert!(Arc::ptr_eq(&mesh_of(&doc).1, &after));
        doc.undo().unwrap();
        assert!(Arc::ptr_eq(&mesh_of(&doc).1, &pasted));
    }
}
