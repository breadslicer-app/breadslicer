/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Editing a support by its parts (#377): its trunk across the plate, its
//! elbows, the hang point it hangs from, the support it hangs from, the widths of
//! its parts. A support is a path, so each of these is a change to the
//! path, the end or the profile; the path is then checked as a run checks
//! one.

use crate::model::{End, Support};
use crate::preset_data::SupportSize;
use crate::route::{Mode, Router};
use crate::session::edit::{AddNote, AddOptions, EditError, EditPreview};
use crate::session::{SupportSession, named, parse, sid};
use crate::shapes::Builder;
use crate::vec3::{P3, distance, sub, unit};

/// The parts of a placed support, world mm (#377).
#[derive(Clone, Debug, PartialEq)]
pub struct SupportParts {
    /// Where its tip touches the model.
    pub tip: [f64; 3],
    /// Where its shaft meets the tip's cone.
    pub tip_base: [f64; 3],
    /// Its elbows, from the bottom up, by id.
    pub elbows: Vec<(String, [f64; 3])>,
    /// Where it stands on the plate, for one that does.
    pub foot: Option<[f64; 3]>,
    /// The bottom of its shaft: its foot, or the hang point it hangs from.
    pub anchor: [f64; 3],
    pub tip_mm: f64,
    pub trunk_mm: Option<f64>,
    pub foot_mm: Option<f64>,
}

/// New widths for a support's parts; `None` keeps that part's.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PartSizes {
    pub tip_mm: Option<f64>,
    pub trunk_mm: Option<f64>,
    pub foot_mm: Option<f64>,
}

/// A support of an imported set to make editable (#261).
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedPlan {
    /// Where its tip touches the model.
    pub at: [f64; 3],
    /// The numbers it is drawn with; `None` takes the preset's.
    pub shape: Option<SupportSize>,
    /// The route it took: its foot across the plate and its elbows from the
    /// bottom up; `None` for one routed as Add routes it.
    pub route: Option<([f64; 2], Vec<[f64; 3]>)>,
}

/// A span below a tip leans at most this far from straight down
/// (degrees): what a support placed by hand may.
const MAX_LEAN_DEG: f64 = 45.0;

fn elbow_id(k: usize) -> String {
    format!("e{k}")
}

impl SupportSession {
    fn by_id(&self, id: &str) -> Result<(u32, &Support), EditError> {
        let n = parse(id).ok_or(EditError::NothingThere)?;
        Ok((n, self.set.get(n).ok_or(EditError::NothingThere)?))
    }

    /// The parts of support `id`.
    pub fn parts_of(&self, id: &str) -> Option<SupportParts> {
        let (_, s) = self.by_id(id).ok()?;
        let tip = s.contact.map_or(s.path[0], |c| c.at);
        let n = s.path.len();
        // From the bottom up: the path's inner points, last first.
        let elbows = (1..n.saturating_sub(1))
            .rev()
            .map(|k| (elbow_id(k), s.path[k]))
            .collect();
        let plate = s.end == End::Plate;
        Some(SupportParts {
            tip,
            tip_base: s.path[0],
            elbows,
            foot: plate.then(|| *s.path.last().expect("a path")),
            anchor: *s.path.last().expect("a path"),
            tip_mm: s.profile.tip.diameter_mm,
            trunk_mm: (n >= 2).then_some(s.profile.shaft_mm),
            foot_mm: plate.then_some(s.profile.base_mm),
        })
    }

    /// Whether support `id` stands on the plate.
    pub fn is_trunk(&self, id: &str) -> bool {
        self.by_id(id).is_ok_and(|(_, s)| s.end == End::Plate)
    }

    /// The supports hung from support `id`, each with the hang point it hangs
    /// from, from the bottom up.
    pub fn hung_from(&self, id: &str) -> Vec<(String, [f64; 3])> {
        let Some(n) = parse(id) else {
            return Vec::new();
        };
        let mut out: Vec<(String, [f64; 3])> = self
            .set
            .supports
            .iter()
            .filter(|s| s.end == End::Hung { from: n })
            .map(|s| (sid(s.id), *s.path.last().expect("a path")))
            .collect();
        out.sort_by(|a, b| a.1[2].total_cmp(&b.1[2]));
        out
    }

    /// The hang point support `id` hangs from, and the way its host runs there,
    /// up; `None` for one on a way of its own.
    pub fn hang_point_of(&self, id: &str) -> Option<([f64; 3], [f64; 3])> {
        let (_, s) = self.by_id(id).ok()?;
        let End::Hung { from } = s.end else {
            return None;
        };
        let host = self.set.get(from)?;
        let hang_point = *s.path.last()?;
        let (along, _) = host.nearest_along(hang_point);
        let above = host.point_at((along - 0.5).max(0.0));
        let below = host.point_at(along + 0.5);
        Some((
            hang_point,
            unit(sub(above, below)).unwrap_or([0.0, 0.0, 1.0]),
        ))
    }

    /// The elbow of support `id` nearest `point`, within `reach_mm`.
    pub fn elbow_near(&self, id: &str, point: [f64; 3], reach_mm: f64) -> Option<String> {
        let (_, s) = self.by_id(id).ok()?;
        (1..s.path.len().saturating_sub(1))
            .map(|k| (distance(s.path[k], point), k))
            .filter(|(d, _)| *d <= reach_mm)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, k)| elbow_id(k))
    }

    /// Whether the path `path` of support `id` (with its end) is one a
    /// support may take: no span below the tip leaning past
    /// [`MAX_LEAN_DEG`], each clear of the model and of other supports.
    fn check_path(&self, id: u32, path: &[P3], end: End, shaft: f64) -> Result<(), EditError> {
        let world = self.world();
        let rules = self.rules();
        let mut set = self.set.clone();
        set.supports.retain(|s| s.id != id);
        let router = Router::new(&world.tree, &rules, world.footprint(), &set)
            .by_hand()
            .with_obstacles(self.obstacles());
        let mut except: Vec<u32> = self.set.carried_by(id);
        except.push(id);
        if let End::Hung { from } = end {
            except.push(from);
            except.extend(self.set.carried_by(from));
        }
        let max = MAX_LEAN_DEG.to_radians().tan() + 1e-6;
        for w in path.windows(2) {
            let flat = ((w[1][0] - w[0][0]).powi(2) + (w[1][1] - w[0][1]).powi(2)).sqrt();
            let drop = w[0][2] - w[1][2];
            if drop <= 0.0 {
                return Err(EditError::CannotAttach(AddNote::OutOfOrder));
            }
            if flat > drop * max {
                return Err(EditError::CannotAttach(AddNote::Leans));
            }
            if !router.is_clear(w[0], w[1], shaft / 2.0, &except) {
                return Err(EditError::CannotAttach(AddNote::HitsModel));
            }
        }
        Ok(())
    }

    /// Gives support `id` the path `path` (and `end`), after checking it.
    fn set_path(&mut self, id: u32, path: Vec<P3>, end: End) -> Result<(), EditError> {
        let shaft = self
            .set
            .get(id)
            .ok_or(EditError::NothingThere)?
            .profile
            .shaft_mm;
        self.check_path(id, &path, end, shaft)?;
        let s = self
            .set
            .supports
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or(EditError::NothingThere)?;
        let (contact, profile) = (s.contact, s.profile);
        s.path = path;
        s.end = end;
        if let Some(c) = contact {
            self.hand
                .push(crate::session::hand::HandEdit::Reshaped { at: c.at, profile });
        }
        // What hung from it hangs on the new path: its hang points follow.
        let hangers = self.set.carried_by(id);
        for h in hangers {
            let host = self.set.get(id).expect("kept").clone();
            if let Some(hs) = self.set.supports.iter_mut().find(|s| s.id == h)
                && hs.path.len() >= 2
            {
                let last = hs.path.len() - 1;
                let (along, _) = host.nearest_along(hs.path[last]);
                hs.path[last] = host.point_at(along);
            }
        }
        Ok(())
    }

    /// Moves the trunk of support `id` across the plate by `delta`, its
    /// foot and elbows with it; its tip stays.
    pub fn move_trunk(&mut self, id: &str, delta: [f64; 2]) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        if s.end != End::Plate {
            return Err(EditError::NothingThere);
        }
        let mut path = s.path.clone();
        for p in path.iter_mut().skip(1) {
            p[0] += delta[0];
            p[1] += delta[1];
        }
        if path.len() == 2 {
            // A straight trunk takes a bend: 45° from its tip's base over to
            // where it now stands, then straight down.
            let tip_base = path[0];
            let flat = delta[0].hypot(delta[1]);
            if flat > 1e-9 {
                let bend = [
                    tip_base[0] + delta[0],
                    tip_base[1] + delta[1],
                    tip_base[2] - flat - 1e-3,
                ];
                path.insert(1, bend);
            }
        }
        self.set_path(n, path, End::Plate)
    }

    /// What [`Self::move_trunk`] would do, with the session it leaves.
    pub fn preview_move_trunk(
        &self,
        id: &str,
        delta: [f64; 2],
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        self.preview_of(id, |s| s.move_trunk(id, delta))
    }

    /// Moves the shaft of support `id` by `delta`, its tip where it is: a
    /// trunk across the plate; a branch by its body, the hang point it hangs from
    /// staying.
    pub fn move_shaft(&mut self, id: &str, delta: [f64; 3]) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        match s.end {
            End::Plate => self.move_trunk(id, [delta[0], delta[1]]),
            end => {
                let mut path = s.path.clone();
                let last = path.len() - 1;
                if last < 1 {
                    return Err(EditError::NothingThere);
                }
                if last == 1 {
                    let mid = [
                        (path[0][0] + path[1][0]) / 2.0,
                        (path[0][1] + path[1][1]) / 2.0,
                        (path[0][2] + path[1][2]) / 2.0,
                    ];
                    path.insert(1, mid);
                }
                let last = path.len() - 1;
                for p in &mut path[1..last] {
                    for (k, v) in p.iter_mut().enumerate() {
                        *v += delta[k];
                    }
                }
                self.set_path(n, path, end)
            }
        }
    }

    /// What [`Self::move_shaft`] would do.
    pub fn preview_move_shaft(
        &self,
        id: &str,
        delta: [f64; 3],
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        self.preview_of(id, |s| s.move_shaft(id, delta))
    }

    /// Slides the hang point support `id` hangs from along its host to height
    /// `z`, its tip where it is.
    pub fn slide_hang_point(&mut self, id: &str, z: f64) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        let End::Hung { from } = s.end else {
            return Err(EditError::NothingThere);
        };
        let host = self.set.get(from).ok_or(EditError::NothingThere)?;
        // The point of the host at height `z`.
        let total = host.path_length();
        let mut best: Option<(f64, P3)> = None;
        let mut t = 0.0;
        while t <= total {
            let q = host.point_at(t);
            let off = (q[2] - z).abs();
            if best.is_none_or(|(o, _)| off < o) {
                best = Some((off, q));
            }
            t += 0.05;
        }
        let (_, hang_point) = best.ok_or(EditError::NothingThere)?;
        let mut path = s.path.clone();
        let last = path.len() - 1;
        path[last] = hang_point;
        self.set_path(n, path, End::Hung { from })
    }

    /// What [`Self::slide_hang_point`] would do.
    pub fn preview_slide_hang_point(
        &self,
        id: &str,
        z: f64,
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        self.preview_of(id, |s| s.slide_hang_point(id, z))
    }

    /// Moves elbow `elbow` of support `id` to `to`.
    pub fn move_elbow(&mut self, id: &str, elbow: &str, to: [f64; 3]) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        let k: usize = elbow
            .strip_prefix('e')
            .and_then(|k| k.parse().ok())
            .ok_or(EditError::NothingThere)?;
        if k == 0 || k + 1 >= s.path.len() {
            return Err(EditError::NothingThere);
        }
        let mut path = s.path.clone();
        path[k] = to;
        let end = s.end;
        self.set_path(n, path, end)
    }

    /// What [`Self::move_elbow`] would do.
    pub fn preview_move_elbow(
        &self,
        id: &str,
        elbow: &str,
        to: [f64; 3],
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        self.preview_of(id, |s| s.move_elbow(id, elbow, to))
    }

    /// Joins support `id` onto support `host` (#377): its tip stays, it
    /// hangs from `host`. What hung from it is routed again.
    pub fn join_onto(&mut self, id: &str, host: &str) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        let (h, host_s) = self.by_id(host)?;
        if n == h {
            return Err(EditError::NothingThere);
        }
        let tip_base = s.path[0];
        // The point of the host a 45° span from the tip's base reaches nearest.
        let total = host_s.path_length();
        let mut best: Option<(f64, P3)> = None;
        let mut t = 0.0;
        while t <= total {
            let q = host_s.point_at(t);
            let flat = ((q[0] - tip_base[0]).powi(2) + (q[1] - tip_base[1]).powi(2)).sqrt();
            let drop = tip_base[2] - q[2];
            if drop >= flat {
                let span = distance(tip_base, q);
                if best.is_none_or(|(d, _)| span < d) {
                    best = Some((span, q));
                }
            }
            t += 0.25;
        }
        let (_, hang_point) = best.ok_or(EditError::CannotAttach(AddNote::TooSteep))?;
        let hangers = self.set.carried_by(n);
        let before = self.clone();
        let result = self.set_path(n, vec![tip_base, hang_point], End::Hung { from: h });
        if let Err(e) = result {
            *self = before;
            return Err(e);
        }
        // What hung from it finds its way again.
        for hanger in hangers {
            let Some(hs) = self.set.get(hanger).cloned() else {
                continue;
            };
            let Some(contact) = hs.contact else { continue };
            let routed = self
                .route_contact(&contact, &hs.profile, Mode::Auto, &[hanger])
                .map_err(|why| EditError::NoRoute(format!("{why:?}")));
            match routed {
                Ok(support) => {
                    if let Some(slot) = self.set.supports.iter_mut().find(|s| s.id == hanger) {
                        slot.path = support.path;
                        slot.end = support.end;
                    }
                }
                Err(e) => {
                    *self = before;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Gives the parts of support `id` the widths `sizes` names.
    pub fn resize_parts(&mut self, id: &str, sizes: PartSizes) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        let mut profile = s.profile;
        if let Some(tip) = sizes.tip_mm {
            profile.tip.diameter_mm = tip;
        }
        if let Some(trunk) = sizes.trunk_mm {
            profile.shaft_mm = trunk;
        }
        if let Some(foot) = sizes.foot_mm {
            profile.base_mm = foot;
        }
        if profile.tip.diameter_mm >= profile.shaft_mm {
            return Err(EditError::CannotAttach(AddNote::TipOverShaft));
        }
        let (path, end) = (s.path.clone(), s.end);
        self.check_path(n, &path, end, profile.shaft_mm)
            .map_err(|_| EditError::CannotAttach(AddNote::HitsModel))?;
        let s = self
            .set
            .supports
            .iter_mut()
            .find(|s| s.id == n)
            .expect("found");
        s.profile = profile;
        if let Some(c) = s.contact {
            self.hand
                .push(crate::session::hand::HandEdit::Reshaped { at: c.at, profile });
        }
        Ok(())
    }

    /// Whether support `id` is a bar between 2 parts of the model: it
    /// stands on the model, a tip at each end.
    pub fn is_bar(&self, id: &str) -> bool {
        self.by_id(id)
            .is_ok_and(|(_, s)| matches!(s.end, End::Model { .. }))
    }

    /// The width of bar `id`'s tips: the narrower of its two.
    pub fn bar_tip_mm(&self, id: &str) -> Option<f64> {
        let (_, s) = self.by_id(id).ok()?;
        matches!(s.end, End::Model { .. }).then(|| {
            s.profile
                .tip
                .diameter_mm
                .min(s.profile.foot_tip().diameter_mm)
        })
    }

    /// Makes bar `id` `factor` times as wide: its tips and its shaft.
    pub fn widen_bar(&mut self, id: &str, factor: f64) -> Result<(), EditError> {
        let (_, s) = self.by_id(id)?;
        if !matches!(s.end, End::Model { .. }) {
            return Err(EditError::NothingThere);
        }
        let mut profile = s.profile;
        profile.tip.diameter_mm *= factor;
        profile.shaft_mm *= factor;
        let mut foot = profile.foot_tip();
        foot.diameter_mm *= factor;
        profile.foot_tip = Some(foot);
        self.resize_parts(
            id,
            PartSizes {
                tip_mm: Some(profile.tip.diameter_mm),
                trunk_mm: Some(profile.shaft_mm),
                foot_mm: None,
            },
        )?;
        if let Some(s) = self.set.supports.iter_mut().find(|s| sid(s.id) == id) {
            s.profile.foot_tip = profile.foot_tip;
        }
        Ok(())
    }

    /// Gives the trunk of support `id` the route of `foot` and `elbows`
    /// (from the bottom up), its tip where it is (#261).
    pub fn set_route(
        &mut self,
        id: &str,
        foot: [f64; 2],
        elbows: &[[f64; 3]],
    ) -> Result<(), EditError> {
        let (n, s) = self.by_id(id)?;
        let top = self.set.raft.top_mm();
        let floor = top + s.profile.base_thickness_mm + s.profile.join_cone_mm;
        let mut path = vec![s.path[0]];
        path.extend(elbows.iter().rev().filter(|e| e[2] > floor).copied());
        path.push([foot[0], foot[1], top]);
        self.set_path(n, path, End::Plate)
    }

    /// Adds a support of an imported set (#261): at its contact, drawn
    /// with its numbers, on its route where that is one a support may
    /// take; else as Add routes it. Whether the route was kept.
    pub fn add_imported(&mut self, plan: &ImportedPlan) -> Result<bool, EditError> {
        let how = AddOptions {
            shape: plan.shape.clone().map(crate::session::HandShape),
            ..AddOptions::default()
        };
        self.add_at(plan.at, &how)?;
        let Some((foot, elbows)) = &plan.route else {
            return Ok(false);
        };
        let id = sid(self.set.supports.last().expect("just added").id);
        let before = self.clone();
        match self.set_route(&id, *foot, elbows) {
            Ok(()) => Ok(true),
            Err(_) => {
                *self = before;
                Ok(false)
            }
        }
    }

    /// The preview of an edit `edit` of support `id`: the support where it
    /// goes (green, with what it leaves in `taken`), or red where it was.
    fn preview_of(
        &self,
        id: &str,
        edit: impl FnOnce(&mut Self) -> Result<(), EditError>,
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        let (n, old) = self.by_id(id)?;
        let top = self.set.raft.top_mm();
        let draw = |s: &Support| {
            let mut b = Builder::default();
            b.append(crate::mesh::support(s, top));
            named(b).unwrap_or_else(|| sc_mesh_core::IndexedMesh::new(None, Vec::new(), Vec::new()))
        };
        let taken = Some(draw(old));
        let mut after = self.clone();
        match edit(&mut after) {
            Ok(()) => {
                let new = after.set.get(n).expect("kept");
                Ok((
                    EditPreview {
                        mesh: draw(new),
                        valid: true,
                        attached: matches!(new.end, End::Hung { .. }),
                        note: None,
                        taken,
                        brace: None,
                    },
                    Some(after),
                ))
            }
            Err(EditError::CannotAttach(note)) => Ok((
                EditPreview {
                    mesh: draw(old),
                    valid: false,
                    attached: false,
                    note: Some(note),
                    taken,
                    brace: None,
                },
                None,
            )),
            Err(e) => Err(e),
        }
    }
}
