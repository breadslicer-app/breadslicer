/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The scan at the printer's pixels: once a run has drawn its sets, each
//! model is cut on the layers its printer cures and swept from the plate up,
//! each layer against the one below, as the review sweeps a slice. An island
//! no tip of the model's set holds gets one, routed as a tip asked for by
//! hand, and the sweep runs again, up to [`SCAN_PASSES`] times.
//!
//! The engine finds its islands on the mesh, before any support stands; the
//! printer cures pixels, with the supports drawn. What one sees and the other
//! does not (specks of the mesh that grow to an island in pixels, ledges the
//! mesh holds and the pixels do not, a tip whose cone lands beside what it
//! was placed for) is what this pass catches. The model is cut once: only
//! the tips change between sweeps.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use bread_review::checks::islands;
use bread_review::{
    PlateRegions, ReviewContext, ReviewInput, ReviewLeaf, ReviewOptions, SweepWatch, TipCone,
    TipPlanOptions, plan_tips,
};
use rayon::prelude::*;
use sc_mesh_core::IndexedMesh;
use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_scene::node::LeafPayload;
use sc_scene::{CsgPolicy, NodeId, Scene, SceneError};
use sc_sl1cer::contour::ContourStack;
use sc_sl1cer::profile::SliceProfile;
use sc_sl1cer::{CancelToken as SliceCancel, SliceOutcome, slice_scene_leaves};

use crate::scene_run::ModelSet;
use crate::session::{SupportContact, SupportSession};

/// How many times a model is swept after tips were added to it.
pub const SCAN_PASSES: usize = 3;

/// The profile a scene is cut with; `None`: no scan.
pub type ProfileOf = Arc<dyn Fn(&Scene) -> Option<SliceProfile> + Send + Sync>;

/// What a run needs to cut the scene as the printer will.
#[derive(Clone)]
pub struct PrintScan {
    /// What tells one printer's scan from another's: its printer and resin.
    pub key: String,
    /// The profile a slice of `scene` is cut with; `None`: no scan.
    pub profile: ProfileOf,
    /// The centre of the plate a point of the scene (X, Y mm) stands on: a
    /// plate is cut with its centre at the origin.
    pub plate_origin: Arc<dyn Fn([f64; 2]) -> [f64; 2] + Send + Sync>,
}

impl fmt::Debug for PrintScan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrintScan").field("key", &self.key).finish()
    }
}

/// What the scan of a run found and did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanReport {
    /// Models cut and swept.
    pub models: usize,
    /// Islands no tip held on the first sweep.
    pub islands: usize,
    /// Tips added.
    pub tips_added: usize,
    /// Islands still held by nothing after the last sweep.
    pub left: usize,
}

impl ScanReport {
    fn merge(&mut self, other: ScanReport) {
        self.models += other.models;
        self.islands += other.islands;
        self.tips_added += other.tips_added;
        self.left += other.left;
    }
}

/// Sweeps every set of `sets` at the printer's pixels and adds the tips its
/// islands want. Returns what it did, and which sets it changed; `None`
/// when `stop` asked to stop.
pub(crate) fn hold_islands(
    scene: &Scene,
    sets: &mut [ModelSet],
    scan: &PrintScan,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<(ScanReport, Vec<bool>)> {
    let mut report = ScanReport::default();
    let mut changed = vec![false; sets.len()];
    let Some(profile) = (scan.profile)(scene) else {
        return Some((report, changed));
    };
    let wanted: Vec<NodeId> = sets.iter().map(|s| s.model).collect();
    let meshes = world_meshes(scene, &wanted).unwrap_or_default();
    let done: Vec<(ScanReport, bool)> = sets
        .par_iter_mut()
        .map(|set| {
            let Some(mesh) = meshes.get(&set.model) else {
                return (ScanReport::default(), false);
            };
            scan_set(&mut set.session, mesh, &profile, scan, stop)
        })
        .collect();
    if stop() {
        return None;
    }
    for (i, (r, c)) in done.into_iter().enumerate() {
        report.merge(r);
        changed[i] = c;
    }
    Some((report, changed))
}

/// The meshes of `models` in `scene`, baked in world space.
fn world_meshes(
    scene: &Scene,
    models: &[NodeId],
) -> Result<HashMap<NodeId, Arc<IndexedMesh>>, SceneError> {
    let mut out = HashMap::new();
    scene.for_each_expanded_leaf::<SceneError, _>(CsgPolicy::Refuse, |id, world, mesh| {
        if models.contains(&id)
            && let Ok(baked) = sc_scene::bake_mesh_to_world(mesh, world)
        {
            out.insert(id, Arc::new(baked));
        }
        Ok(())
    })?;
    Ok(out)
}

/// The middle of `mesh`'s footprint, X and Y mm.
fn footprint_middle(mesh: &IndexedMesh) -> Option<[f64; 2]> {
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for v in mesh.vertices() {
        let p = v.coords();
        for k in 0..2 {
            lo[k] = lo[k].min(f64::from(p[k]));
            hi[k] = hi[k].max(f64::from(p[k]));
        }
    }
    lo[0]
        .is_finite()
        .then(|| [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0])
}

/// `mesh` cut on `profile`'s layers, moved by `-origin` first.
fn cut(mesh: &Arc<IndexedMesh>, origin: [f64; 2], profile: &SliceProfile) -> Option<ContourStack> {
    let mut scene = Scene::new();
    let moved = Transform3D::Affine(AffineTransform3D::from_translation([
        -origin[0], -origin[1], 0.0,
    ]));
    let leaf = scene
        .add_leaf(None, moved, LeafPayload::Mesh(Arc::clone(mesh)))
        .ok()?;
    scene.add_root(leaf).ok()?;
    match slice_scene_leaves(&scene, profile, &SliceCancel::new(), &|_| true).ok()? {
        SliceOutcome::Completed(mut leaves) => leaves.pop().map(|l| l.stack().clone()),
        SliceOutcome::Cancelled => None,
    }
}

/// The cones of `contacts`, moved by `-origin`.
fn cones(contacts: &[SupportContact], origin: [f64; 2]) -> Vec<TipCone> {
    let at = |p: [f64; 3]| [p[0] - origin[0], p[1] - origin[1], p[2]];
    contacts
        .iter()
        .flat_map(|c| {
            TipCone::stretches(
                at(c.tip),
                c.ball.map(at),
                c.tip_radius_mm,
                c.neck.map(at),
                at(c.tip_base),
                c.tip_base_radius_mm,
            )
        })
        .collect()
}

/// Every contact of `session`.
fn contacts_of(session: &SupportSession) -> Vec<SupportContact> {
    session
        .pieces()
        .into_iter()
        .flat_map(|piece| piece.contacts)
        .collect()
}

/// Sweeps `session`'s model, `mesh`, and adds the tips its islands want:
/// what it did, and whether it changed the session.
fn scan_set(
    session: &mut SupportSession,
    mesh: &Arc<IndexedMesh>,
    profile: &SliceProfile,
    scan: &PrintScan,
    stop: &(dyn Fn() -> bool + Sync),
) -> (ScanReport, bool) {
    let mut report = ScanReport::default();
    let Some(middle) = footprint_middle(mesh) else {
        return (report, false);
    };
    let origin = (scan.plate_origin)(middle);
    let Some(stack) = cut(mesh, origin, profile) else {
        return (report, false);
    };
    report.models = 1;
    let options = ReviewOptions::default();
    let Ok(base_input) = ReviewInput::from_profile(vec![ReviewLeaf::new(None, &stack)], profile)
    else {
        return (report, false);
    };
    let cancel = SliceCancel::new();
    let watch = SweepWatch {
        cancel: &cancel,
        on_layer: &|_| {
            if stop() {
                cancel.cancel();
            }
        },
    };
    // PlateRegions depends only on the model contours, never on the tips, so
    // sweep it once (solid-only: islands never read air) and reuse across passes.
    let Some(regions) = PlateRegions::sweep_solid(&base_input, &options.sweep, watch) else {
        return (report, false);
    };
    let smallest = crate::preset_data::smallest_size();
    let mut changed = false;
    for pass in 0..=SCAN_PASSES {
        if stop() {
            break;
        }
        let Ok(input) = ReviewInput::from_profile(vec![ReviewLeaf::new(None, &stack)], profile)
        else {
            break;
        };
        let input = input.with_tips(cones(&contacts_of(session), origin));
        let found = islands::run(
            &ReviewContext::new(&input, &regions),
            &options.islands,
            &options.sweep,
        );
        if pass == 0 {
            report.islands = found.islands.len();
        }
        report.left = found.islands.len();
        if found.islands.is_empty() || pass == SCAN_PASSES {
            break;
        }
        let plan = plan_tips(
            &found.islands,
            &TipPlanOptions::for_tip(session.tip_diameter_mm())
                .with_smallest(smallest.tip_diameter_mm),
        );
        let mut added = 0;
        // The island whose first tip found no place: the rest of its tips
        // would not either.
        let mut refused: Option<usize> = None;
        let mut last: Option<usize> = None;
        for tip in plan.tips {
            if refused == Some(tip.island) {
                continue;
            }
            let first = last != Some(tip.island);
            last = Some(tip.island);
            let start = found.islands[tip.island].start.clone();
            let world =
                |p: &bread_review::PlatePoint| [p.x_mm + origin[0], p.y_mm + origin[1], p.z_mm];
            let others: Vec<[f64; 3]> = tip.others.iter().map(world).collect();
            let holds = |contacts: &[SupportContact]| start.held_by(&cones(contacts, origin));
            let size = tip.small.then_some(smallest.id.as_str());
            match session.add_tip_among(world(&tip.at), &others, size, &holds) {
                Ok(_) => added += 1,
                Err(_) if first => refused = Some(tip.island),
                Err(_) => {}
            }
        }
        if added == 0 {
            break;
        }
        report.tips_added += added;
        changed = true;
    }
    (report, changed)
}
