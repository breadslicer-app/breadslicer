/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Editing by hand: adding, removing, moving a tip, routing again,
//! reshaping, braces. Every edit routes as a run does ([`Router`]), against
//! the supports placed; on a refusal the session is as it was.

use crate::model::{Brace, Contact, End, Origin, Profile, Support};
use crate::preset_data::{SupportSize, shipped_sizes};
use crate::route::{Mode, Router, Why};
use crate::session::hand::{HandEdit, StoredHow};
use crate::session::{SupportSession, World, line_distance, named, parse, sid};
use crate::settings::profile_of;
use crate::shapes::Builder;
use crate::vec3::{P3, add, distance, length, sub, unit};
use sc_mesh_core::IndexedMesh;

/// How far round a point the surface a tip sits on is read (#491).
pub const COVERED_SURFACE_MM: f64 = 0.4;
/// How much the faces within [`COVERED_SURFACE_MM`] must agree for their
/// mean normal to stand for the surface.
pub const COVERED_AGREEMENT: f64 = 0.25;
/// How far over a point the review plans a tip at its island may start
/// (mm).
const REVIEW_ABOVE_MM: f64 = 0.5;
/// How far under that point the search for it starts (mm): a few layers.
const REVIEW_UNDER_MM: f64 = 0.15;
/// How far `add_tip_among` may fall back to nearest surface when the upward
/// ray misses (mm): tight enough not to snap onto an unrelated side wall.
const REVIEW_FALLBACK_REACH_MM: f64 = 0.35;
/// How many more points `add_tip_among` tries for a tip right under an
/// island once it has one that holds it from beside.
const BESIDE_LOOKS: usize = 6;
/// How far "Add support here", Fix all and an island's tips may move a
/// point to one a support holds (mm).
pub const REVIEW_NUDGE_MM: f64 = 0.3;

/// How far a click may be from the model it adds on (mm).
const ADD_REACH_MM: f64 = 3.0;
/// How far a click may be from a support it removes or picks (mm).
const PICK_REACH_MM: f64 = 2.0;
/// A surface whose normal looks this far up holds no tip from below.
const FACES_UP_Z: f64 = 0.2;

/// Why an edit did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// Nothing to act on within reach of the click.
    NothingThere,
    /// No way to hold that point.
    NoRoute(String),
    /// The supports could not be drawn.
    Tessellation(String),
    /// A forced attach found no support to hang from, or an edit was
    /// refused, for this reason.
    CannotAttach(AddNote),
    /// A brace laid by hand cannot go there, for this reason (#3).
    CannotBrace(HandBraceRefusal),
    /// A tip could be placed, but none tried holds what it was placed for.
    NotHeld,
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditError::NothingThere => write!(f, "nothing within reach of the click"),
            EditError::NoRoute(why) => write!(f, "no way to support that point ({why})"),
            EditError::Tessellation(why) => write!(f, "the supports could not be drawn ({why})"),
            EditError::CannotAttach(why) => write!(f, "no support to hang it from ({why:?})"),
            EditError::CannotBrace(why) => write!(f, "no brace there ({why:?})"),
            EditError::NotHeld => write!(f, "no tip that fits reaches under what it must hold"),
        }
    }
}

/// Why a brace laid by hand cannot go where it was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandBraceRefusal {
    /// Both ends are on the same support.
    SameSupport,
    /// The supports hold different models.
    OtherModel,
    /// An end is on nothing a brace can join.
    NotAShaft,
    /// An end is off its shaft.
    OffShaft,
    /// The supports are too close for a brace.
    TooClose,
    /// Longer than a brace may be.
    TooLong,
    /// A 45° brace from the first end ends off the second support.
    TooFlat,
    /// The brace would cross the model.
    HitsModel,
}

/// The numbers a support placed by hand is drawn with, when they are the
/// person's own.
#[derive(Debug, Clone, PartialEq)]
pub struct HandShape(pub SupportSize);

impl Eq for HandShape {}

impl std::hash::Hash for HandShape {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let s = &self.0;
        s.id.hash(state);
        for v in [
            s.tip_diameter_mm,
            s.tip_length_mm,
            s.penetration_mm,
            s.break_point_mm,
            s.trunk_diameter_mm,
            s.base_diameter_mm,
            s.base_thickness_mm,
            s.join_cone_mm,
            s.base_tip.map_or(-1.0, |t| t.length_mm),
            s.base_tip.map_or(-1.0, |t| t.diameter_mm),
        ] {
            v.to_bits().hash(state);
        }
    }
}

/// How a support is added by hand.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AddOptions {
    /// Hang it from the nearest support it reaches, or place nothing
    /// (Shift+click).
    pub attach: bool,
    /// The size it takes, by id: one of the preset's, else of
    /// [`support_sizes`]. `None` takes the preset's size for a support
    /// placed by hand.
    pub size: Option<String>,
    /// The numbers it is drawn with; goes before `size`.
    pub shape: Option<HandShape>,
}

/// Why a support added by hand does not hang from another, or cannot be
/// placed: what the preview says in one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddNote {
    TooFar,
    NoneBelow,
    TooSteep,
    HitsModel,
    CrossesSupport,
    HostsFull,
    SteepSurface,
    CarriesOthers,
    FacesUp,
    Leans,
    OutOfOrder,
    TipOverShaft,
}

/// What an edit would do, drawn on its own.
#[derive(Debug, Clone)]
pub struct EditPreview {
    /// The pieces the edit adds (or, for a removal, takes away).
    pub mesh: IndexedMesh,
    pub valid: bool,
    /// An addition that hangs from another support.
    pub attached: bool,
    pub note: Option<AddNote>,
    /// For a move: what it takes away from where the support was.
    pub taken: Option<IndexedMesh>,
    /// For a brace laid by hand: why it cannot go there.
    pub brace: Option<HandBraceRefusal>,
}

/// One end of a brace laid by hand: the support, and the point on its axis
/// nearest where the person pointed.
#[derive(Debug, Clone, PartialEq)]
pub struct BraceEnd {
    pub shaft: String,
    pub at: [f64; 3],
}

impl AddNote {
    fn of(why: Why, attach: bool) -> Self {
        match (why, attach) {
            (Why::TipBlocked, _) => AddNote::SteepSurface,
            (Why::TooLow, _) => AddNote::NoneBelow,
            (Why::NoWay, true) => AddNote::TooFar,
            (Why::NoWay, false) => AddNote::HitsModel,
        }
    }
}

fn empty_mesh() -> IndexedMesh {
    IndexedMesh::new(None, Vec::new(), Vec::new())
}

fn drawn(supports: &[&Support], top: f64) -> IndexedMesh {
    let mut b = Builder::default();
    for s in supports {
        b.append(crate::mesh::support(s, top));
    }
    named(b).unwrap_or_else(empty_mesh)
}

impl SupportSession {
    /// The surface normal round `at`, read as a surface (#491).
    pub(crate) fn surface_normal(world: &World, at: P3, face: u32) -> P3 {
        let normal = |f: u32| {
            let t = world.triangles[f as usize];
            let [a, b, c] = t.map(|i| world.positions[i as usize].map(f64::from));
            crate::vec3::cross(sub(b, a), sub(c, a))
        };
        let mut sum = [0.0; 3];
        let mut weight = 0.0;
        world.tree.within(at, COVERED_SURFACE_MM, |f, _| {
            let n = normal(f);
            weight += length(n);
            sum = add(sum, n);
        });
        let own = unit(normal(face)).unwrap_or([0.0, 0.0, -1.0]);
        if weight > 0.0 && length(sum) / weight >= COVERED_AGREEMENT {
            unit(sum).unwrap_or(own)
        } else {
            own
        }
    }

    /// The contact a click at `point` makes, or why it makes none.
    fn contact_at(&self, point: P3) -> Result<Contact, EditError> {
        self.contact_within(point, ADD_REACH_MM)
    }

    fn contact_within(&self, point: P3, reach: f64) -> Result<Contact, EditError> {
        let world = self.world();
        let near = world
            .tree
            .nearest(point, reach)
            .ok_or(EditError::NothingThere)?;
        let normal = Self::surface_normal(&world, near.point, near.face);
        if normal[2] > FACES_UP_Z {
            return Err(EditError::CannotAttach(AddNote::FacesUp));
        }
        Ok(Contact {
            at: near.point,
            normal,
            origin: Origin::Hand,
        })
    }

    /// The contact under what starts over `point`: the surface the ray up
    /// from it meets first, when it meets one facing down within `reach`
    /// (an island the review plans a tip for starts just over its point;
    /// the surface nearest the point may be the model below it).
    fn contact_above(&self, point: P3, reach: f64) -> Option<Contact> {
        let world = self.world();
        // From just under it: the point may lie on the layer the island
        // starts in, inside it; under an island there is air. In a tight
        // channel (< REVIEW_UNDER_MM), `from` may fall inside the lower wall,
        // so skip any backface exit and take the first front-facing hit.
        let from = [point[0], point[1], point[2] - REVIEW_UNDER_MM];
        let hit = world
            .tree
            .hits(
                from,
                [0.0, 0.0, 1.0],
                0.0,
                reach + REVIEW_UNDER_MM,
                bread_geometry::Edges::Closed,
            )
            .into_iter()
            .find(|h| h.front)?;
        let at = [point[0], point[1], from[2] + hit.t];
        let mut normal = Self::surface_normal(&world, at, hit.face);
        if normal[2] > FACES_UP_Z {
            // Read round it the surface looks up; its own face looks down.
            let t = world.triangles[hit.face as usize];
            let [a, b, c] = t.map(|i| world.positions[i as usize].map(f64::from));
            normal = unit(crate::vec3::cross(sub(b, a), sub(c, a)))?;
            if normal[2] > FACES_UP_Z {
                return None;
            }
        }
        Some(Contact {
            at,
            normal,
            origin: Origin::Hand,
        })
    }

    /// The profile a support added as `how` says takes.
    pub(crate) fn hand_profile(&self, how: &AddOptions) -> Profile {
        if let Some(shape) = &how.shape {
            return profile_of(&shape.0);
        }
        let zones = self.recipe.settings.zone_preset();
        if let Some(id) = &how.size {
            if let Some(size) = zones.rules.sizes.iter().find(|s| &s.id == id) {
                return profile_of(size);
            }
            if let Some(size) = shipped_sizes().iter().find(|s| &s.id == id) {
                return profile_of(size);
            }
        }
        let rules = self.rules();
        let i = zones.rules.default_size_index().unwrap_or(0);
        rules.profiles[i.min(rules.profiles.len() - 1)]
    }

    /// Routes `contact` against the set as it stands, leaving out `without`.
    pub(crate) fn route_contact(
        &self,
        contact: &Contact,
        profile: &Profile,
        mode: Mode,
        without: &[u32],
    ) -> Result<Support, Why> {
        let world = self.world();
        let rules = self.rules();
        if without.is_empty() {
            let mut router = Router::new(&world.tree, &rules, world.footprint(), &self.set)
                .by_hand()
                .with_obstacles(self.obstacles());
            router.place(&self.set, contact, profile, mode)
        } else {
            let mut set = self.set.clone();
            set.supports.retain(|s| !without.contains(&s.id));
            let mut router = Router::new(&world.tree, &rules, world.footprint(), &set)
                .by_hand()
                .with_obstacles(self.obstacles());
            router.place(&set, contact, profile, mode)
        }
    }

    /// Adds `support` (routed already) and gives it its model.
    pub(crate) fn add_routed(&mut self, support: Support) -> u32 {
        let owner = match support.end {
            End::Hung { from } => self.owners.get(&from).copied(),
            _ => None,
        };
        let id = self.set.add(support);
        let owner = owner.unwrap_or_else(|| {
            if self.models.len() <= 1 {
                return 0;
            }
            let world = self.world();
            let at = self.set.get(id).and_then(|s| s.contact).map(|c| c.at);
            at.and_then(|at| world.tree.nearest(at, f64::INFINITY))
                .map_or(0, |n| world.model_of(n.face))
        });
        self.owners.insert(id, owner);
        id
    }

    fn mode_of(how: &AddOptions) -> Mode {
        if how.attach { Mode::Hang } else { Mode::Auto }
    }

    /// Adds a support whose tip touches the model at `point`.
    pub fn add_trunk_at(&mut self, point: [f64; 3]) -> Result<(), EditError> {
        self.add_at(point, &AddOptions::default())
    }

    /// [`Self::add_trunk_at`], made as `how` says.
    pub fn add_at(&mut self, point: [f64; 3], how: &AddOptions) -> Result<(), EditError> {
        let contact = self.contact_at(point)?;
        self.add_on(contact, how).map(|_| ())
    }

    fn add_on(&mut self, contact: Contact, how: &AddOptions) -> Result<u32, EditError> {
        let profile = self.hand_profile(how);
        let support = self
            .route_contact(&contact, &profile, Self::mode_of(how), &[])
            .map_err(|why| {
                if how.attach {
                    EditError::CannotAttach(AddNote::of(why, true))
                } else {
                    EditError::NoRoute(format!("{why:?}"))
                }
            })?;
        let id = self.add_routed(support);
        self.hand.push(HandEdit::Added {
            at: contact.at,
            normal: contact.normal,
            how: StoredHow::of(how, &profile),
        });
        Ok(id)
    }

    /// Adds a support touching the model at `tip`, whose surface faces
    /// `normal` there (#699): exactly there when the surface still is.
    pub fn add_contact(
        &mut self,
        tip: [f64; 3],
        normal: [f64; 3],
        how: &AddOptions,
    ) -> Result<(), EditError> {
        let world = self.world();
        let contact = match world.tree.nearest(tip, 0.05) {
            Some(_) => Contact {
                at: tip,
                normal: unit(normal).unwrap_or([0.0, 0.0, -1.0]),
                origin: Origin::Hand,
            },
            None => self.contact_at(tip)?,
        };
        self.add_on(contact, how).map(|_| ())
    }

    /// Adds a support at `point`, or, when nothing holds that very point,
    /// at the nearest point that holds within `reach_mm` on the same
    /// underside. Where its tip landed.
    pub fn add_trunk_near(
        &mut self,
        point: [f64; 3],
        reach_mm: f64,
    ) -> Result<[f64; 3], EditError> {
        let mut first = None;
        for p in near_points(point, reach_mm) {
            match self.contact_at(p) {
                Ok(c) => match self.add_on(c, &AddOptions::default()) {
                    Ok(id) => {
                        return Ok(self.set.get(id).and_then(|s| s.contact).map_or(p, |c| c.at));
                    }
                    Err(e) => {
                        first.get_or_insert(e);
                    }
                },
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
        }
        Err(first.unwrap_or(EditError::NothingThere))
    }

    /// Adds a tip a check asked for at `point`, or on the first of
    /// `others` that works, or near `point` (#437), keeping only one that
    /// `holds` says holds what it was placed for. Last of all each of those
    /// points is tried hanging from the nearest support, as Shift+click
    /// does (#926): a small island with no way of its own down, or whose
    /// own tip the model blocks, is often in reach of a support beside it.
    ///
    /// A tip that holds it from beside its first pixels is kept while a few
    /// more points are tried for one right under them; failing that, it
    /// goes on.
    pub fn add_tip_among(
        &mut self,
        point: [f64; 3],
        others: &[[f64; 3]],
        size: Option<&str>,
        holds: &dyn Fn(&[crate::session::SupportContact]) -> crate::session::Holding,
    ) -> Result<[f64; 3], EditError> {
        use crate::session::Holding;
        let how = AddOptions {
            size: size.map(str::to_owned),
            ..AddOptions::default()
        };
        let hanging = AddOptions {
            attach: true,
            ..how.clone()
        };
        let profile = self.hand_profile(&how);
        let world = self.world();
        let rules = self.rules();
        let mut router = Router::new(&world.tree, &rules, world.footprint(), &self.set)
            .by_hand()
            .with_obstacles(self.obstacles());
        let mut placed_one = false;
        let mut first = None;
        let points: Vec<P3> = std::iter::once(point)
            .chain(others.iter().copied())
            .chain(near_points(point, REVIEW_NUDGE_MM).into_iter().skip(1))
            .collect();
        let tries = points
            .iter()
            .map(|p| (*p, &how))
            .chain(points.iter().map(|p| (*p, &hanging)));
        let mut tried_auto: Vec<P3> = Vec::new();
        let mut tried_hang: Vec<P3> = Vec::new();
        // One that holds from beside, and how many more are tried after it.
        let mut beside: Option<(Support, Contact, AddOptions)> = None;
        let mut after_beside = 0;
        for (p, how) in tries {
            if beside.is_some() {
                if after_beside >= BESIDE_LOOKS {
                    break;
                }
                after_beside += 1;
            }
            let found = self
                .contact_above(p, REVIEW_ABOVE_MM)
                .ok_or(EditError::NothingThere)
                .or_else(|_| self.contact_within(p, REVIEW_FALLBACK_REACH_MM));
            let contact = match found {
                Ok(c) => c,
                Err(e) => {
                    first.get_or_insert(e);
                    continue;
                }
            };
            let seen = if how.attach {
                &mut tried_hang
            } else {
                &mut tried_auto
            };
            if seen.iter().any(|q| distance(*q, contact.at) < 1e-4) {
                continue;
            }
            seen.push(contact.at);
            let mode = Self::mode_of(how);
            match router.place(&self.set, &contact, &profile, mode) {
                Ok(support) => {
                    placed_one = true;
                    let contacts = super::readout::contacts(&support);
                    match holds(&contacts) {
                        Holding::Under => {
                            self.add_routed(support);
                            self.hand.push(HandEdit::Added {
                                at: contact.at,
                                normal: contact.normal,
                                how: StoredHow::of(how, &profile),
                            });
                            return Ok(contact.at);
                        }
                        Holding::Beside if beside.is_none() => {
                            beside = Some((support, contact, how.clone()));
                        }
                        Holding::Beside | Holding::No => {}
                    }
                }
                Err(why) => {
                    let e = if how.attach {
                        EditError::CannotAttach(AddNote::of(why, true))
                    } else {
                        EditError::NoRoute(format!("{why:?}"))
                    };
                    first.get_or_insert(e);
                }
            }
        }
        if let Some((support, contact, how)) = beside {
            self.add_routed(support);
            self.hand.push(HandEdit::Added {
                at: contact.at,
                normal: contact.normal,
                how: StoredHow::of(&how, &profile),
            });
            return Ok(contact.at);
        }
        if placed_one {
            Err(EditError::NotHeld)
        } else {
            Err(first.unwrap_or(EditError::NothingThere))
        }
    }

    /// What adding at `point` would add.
    pub fn preview_add_at(&self, point: [f64; 3]) -> Result<EditPreview, EditError> {
        self.preview_add(point).map(|(p, _)| p)
    }

    /// [`Self::preview_add_at`], with the session the click leaves.
    pub fn preview_add(&self, point: [f64; 3]) -> Result<(EditPreview, Option<Self>), EditError> {
        self.preview_add_with(point, &AddOptions::default())
    }

    /// [`Self::preview_add`], made as `how` says: green when it goes
    /// through; red, straight down, when nothing holds that point.
    pub fn preview_add_with(
        &self,
        point: [f64; 3],
        how: &AddOptions,
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        let contact = match self.contact_at(point) {
            Ok(c) => c,
            Err(EditError::CannotAttach(note)) => {
                return Ok((
                    EditPreview {
                        mesh: empty_mesh(),
                        valid: false,
                        attached: false,
                        note: Some(note),
                        taken: None,
                        brace: None,
                    },
                    None,
                ));
            }
            Err(e) => return Err(e),
        };
        let profile = self.hand_profile(how);
        match self.route_contact(&contact, &profile, Self::mode_of(how), &[]) {
            Ok(support) => {
                let attached = matches!(support.end, End::Hung { .. });
                let mesh = drawn(&[&support], self.set.raft.top_mm());
                let mut after = self.clone();
                let id = after.add_routed(support);
                let _ = id;
                after.hand.push(HandEdit::Added {
                    at: contact.at,
                    normal: contact.normal,
                    how: StoredHow::of(how, &profile),
                });
                Ok((
                    EditPreview {
                        mesh,
                        valid: true,
                        attached,
                        note: None,
                        taken: None,
                        brace: None,
                    },
                    Some(after),
                ))
            }
            Err(why) => Ok((
                EditPreview {
                    mesh: self.straight_drop(&contact, &profile),
                    valid: false,
                    attached: false,
                    note: Some(AddNote::of(why, how.attach)),
                    taken: None,
                    brace: None,
                },
                None,
            )),
        }
    }

    /// A support straight down from `contact` to the plate, drawn: what a
    /// refused click shows.
    fn straight_drop(&self, contact: &Contact, profile: &Profile) -> IndexedMesh {
        let tip_base = add(contact.at, [0.0, 0.0, -profile.tip.length_mm]);
        let top = self.set.raft.top_mm();
        if tip_base[2] <= top {
            return empty_mesh();
        }
        let support = Support {
            id: 0,
            contact: Some(*contact),
            path: vec![tip_base, [tip_base[0], tip_base[1], top]],
            end: End::Plate,
            profile: *profile,
        };
        drawn(&[&support], top)
    }

    /// The ids of `ids` and of everything that hangs from them.
    fn with_hangers(&self, ids: &[u32]) -> Vec<u32> {
        let mut all: Vec<u32> = ids.to_vec();
        let mut k = 0;
        while k < all.len() {
            for m in self.set.carried_by(all[k]) {
                if !all.contains(&m) {
                    all.push(m);
                }
            }
            k += 1;
        }
        all
    }

    /// Removes the supports `all` (and their braces): how many went.
    fn take_off(&mut self, all: &[u32]) -> usize {
        let before = self.set.supports.len();
        self.set.supports.retain(|s| !all.contains(&s.id));
        self.set
            .braces
            .retain(|b| !all.contains(&b.a) && !all.contains(&b.b));
        for id in all {
            self.owners.remove(id);
        }
        before - self.set.supports.len()
    }

    /// Removes the supports `ids` and everything that hangs from them, as
    /// one edit. How many went.
    pub fn remove_tips(&mut self, ids: &[String]) -> Result<usize, EditError> {
        let braces: Vec<u32> = ids.iter().filter_map(|i| brace_id(i)).collect();
        let mut went = 0;
        if !braces.is_empty() {
            let before = self.set.braces.len();
            for b in self.set.braces.iter().filter(|b| braces.contains(&b.id)) {
                let Some((p, q)) = self.set.brace_ends(b) else {
                    continue;
                };
                self.hand.push(HandEdit::Unbraced { a: p, b: q });
            }
            self.set.braces.retain(|b| !braces.contains(&b.id));
            went += before - self.set.braces.len();
        }
        let ids: Vec<u32> = ids.iter().filter_map(|i| parse(i)).collect();
        let all = self.with_hangers(&ids);
        if all.is_empty() {
            return if went > 0 {
                Ok(went)
            } else {
                Err(EditError::NothingThere)
            };
        }
        // The supports asked for: what hangs from them goes with them, and
        // goes again with them when the edit is put back.
        for id in &ids {
            if let Some(c) = self.set.get(*id).and_then(|s| s.contact) {
                self.hand.push(HandEdit::Removed { at: c.at });
            }
        }
        went += self.take_off(&all);
        if went == 0 {
            return Err(EditError::NothingThere);
        }
        Ok(went)
    }

    /// What [`Self::remove_tips`] would take away, drawn.
    pub fn preview_remove_tips(&self, ids: &[String]) -> Result<EditPreview, EditError> {
        let braces: Vec<u32> = ids.iter().filter_map(|i| brace_id(i)).collect();
        let ids: Vec<u32> = ids.iter().filter_map(|i| parse(i)).collect();
        let all = self.with_hangers(&ids);
        let supports: Vec<&Support> = all.iter().filter_map(|id| self.set.get(*id)).collect();
        let mut b = Builder::default();
        for s in &supports {
            b.append(crate::mesh::support(s, self.set.raft.top_mm()));
        }
        for brace in self.set.braces.iter().filter(|x| braces.contains(&x.id)) {
            if let Some((x, y)) = self.set.brace_ends(brace) {
                b.rod(x, y, brace.diameter_mm / 2.0);
            }
        }
        let Some(mesh) = named(b) else {
            return Err(EditError::NothingThere);
        };
        Ok(EditPreview {
            mesh,
            valid: true,
            attached: false,
            note: None,
            taken: None,
            brace: None,
        })
    }

    /// Removes the support nearest `point` and what hangs from it.
    pub fn remove_near(&mut self, point: [f64; 3]) -> Result<usize, EditError> {
        let id = self.removal_at(point).ok_or(EditError::NothingThere)?;
        self.remove_tips(&[id])
    }

    /// What a removal at `point` takes: the support, or the brace, whose
    /// axis passes nearest, past its radius.
    fn removal_at(&self, point: P3) -> Option<String> {
        let support = self.set.supports.iter().map(|s| {
            let d = line_distance(&crate::session::line_of(s), point) - s.profile.shaft_mm / 2.0;
            (d, sid(s.id))
        });
        let brace = self.set.braces.iter().filter_map(|b| {
            let (p, q) = self.set.brace_ends(b)?;
            let line = [p, q];
            Some((
                line_distance(&line, point) - b.diameter_mm / 2.0,
                format!("b{}", b.id),
            ))
        });
        support
            .chain(brace)
            .filter(|(d, _)| *d <= PICK_REACH_MM)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id)| id)
    }

    /// What a removal at `point` would take away, drawn.
    pub fn preview_remove_at(&self, point: [f64; 3]) -> Result<EditPreview, EditError> {
        let id = self.removal_at(point).ok_or(EditError::NothingThere)?;
        self.preview_remove_tips(&[id])
    }

    /// Routes support `id` again on `contact` with `profile`, as `mode` says:
    /// the support it was is replaced. Refused for one others hang from.
    fn replace(
        &mut self,
        id: u32,
        contact: Contact,
        profile: Profile,
        mode: Mode,
    ) -> Result<u32, EditError> {
        if !self.set.carried_by(id).is_empty() {
            return Err(EditError::CannotAttach(AddNote::CarriesOthers));
        }
        let support = self
            .route_contact(&contact, &profile, mode, &[id])
            .map_err(|why| EditError::CannotAttach(AddNote::of(why, mode == Mode::Hang)))?;
        let owner = self.owners.get(&id).copied().unwrap_or(0);
        self.take_off(&[id]);
        let new = self.set.add(support);
        self.owners.insert(new, owner);
        Ok(new)
    }

    /// Draws support `tip` again with the numbers of `shape`, its tip where
    /// it is.
    pub fn reshape(&mut self, tip: &str, shape: &SupportSize) -> Result<(), EditError> {
        let id = parse(tip).ok_or(EditError::NothingThere)?;
        let s = self.set.get(id).ok_or(EditError::NothingThere)?;
        let contact = s.contact.ok_or(EditError::NothingThere)?;
        let profile = profile_of(shape);
        self.replace(id, contact, profile, Mode::Auto)?;
        self.hand.push(HandEdit::Reshaped {
            at: contact.at,
            profile,
        });
        Ok(())
    }

    /// Routes support `tip` again from where its tip is: hung from the
    /// nearest support (`own` false), or on a way of its own.
    pub fn reroute(&mut self, tip: &str, own: bool) -> Result<(), EditError> {
        let id = parse(tip).ok_or(EditError::NothingThere)?;
        let s = self.set.get(id).ok_or(EditError::NothingThere)?;
        let contact = s.contact.ok_or(EditError::NothingThere)?;
        let profile = s.profile;
        let mode = if own { Mode::Own } else { Mode::Hang };
        self.replace(id, contact, profile, mode)?;
        Ok(())
    }

    /// Moves the tip of support `tip` to `to`, the support routed again
    /// behind it.
    pub fn move_tip(&mut self, tip: &str, to: [f64; 3], how: &AddOptions) -> Result<(), EditError> {
        let id = parse(tip).ok_or(EditError::NothingThere)?;
        let s = self.set.get(id).ok_or(EditError::NothingThere)?;
        let from = s.contact.map(|c| c.at);
        let profile = if how.shape.is_some() || how.size.is_some() {
            self.hand_profile(how)
        } else {
            s.profile
        };
        let contact = self.contact_at(to)?;
        self.replace(id, contact, profile, Self::mode_of(how))?;
        if let Some(from) = from {
            self.hand.push(HandEdit::Moved {
                from,
                to: contact.at,
                normal: contact.normal,
                how: StoredHow::of(how, &profile),
            });
        }
        Ok(())
    }

    /// What [`Self::move_tip`] would do, with the session it leaves.
    pub fn preview_move_tip(
        &self,
        tip: &str,
        to: [f64; 3],
        how: &AddOptions,
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        let id = parse(tip).ok_or(EditError::NothingThere)?;
        let old = self.set.get(id).ok_or(EditError::NothingThere)?;
        let taken = Some(drawn(&[old], self.set.raft.top_mm()));
        let mut after = self.clone();
        match after.move_tip(tip, to, how) {
            Ok(()) => {
                let new = after.set.supports.last().expect("just added");
                Ok((
                    EditPreview {
                        mesh: drawn(&[new], self.set.raft.top_mm()),
                        valid: true,
                        attached: matches!(new.end, End::Hung { .. }),
                        note: None,
                        taken,
                        brace: None,
                    },
                    Some(after),
                ))
            }
            Err(EditError::CannotAttach(note)) => {
                let mesh = self
                    .contact_at(to)
                    .map(|c| self.straight_drop(&c, &old.profile))
                    .unwrap_or_else(|_| empty_mesh());
                Ok((
                    EditPreview {
                        mesh,
                        valid: false,
                        attached: false,
                        note: Some(note),
                        taken,
                        brace: None,
                    },
                    None,
                ))
            }
            Err(e) => Err(e),
        }
    }

    /// The end a brace laid by hand takes at `point`: the support whose
    /// shaft runs nearest, and the point of it nearest `point`.
    pub fn brace_end_near(&self, point: [f64; 3]) -> Option<BraceEnd> {
        let (_, id) = self
            .set
            .supports
            .iter()
            .filter(|s| s.path.len() >= 2)
            .map(|s| (line_distance(&s.path, point), s.id))
            .filter(|(d, _)| *d <= PICK_REACH_MM)
            .min_by(|a, b| a.0.total_cmp(&b.0))?;
        let s = self.set.get(id)?;
        let (along, _) = s.nearest_along(point);
        Some(BraceEnd {
            shaft: sid(id),
            at: s.point_at(along),
        })
    }

    /// The brace from `from` to the support at `to`, or why there is none.
    fn brace_between(&self, from: &BraceEnd, to: P3) -> Result<Brace, HandBraceRefusal> {
        let a_id = parse(&from.shaft).ok_or(HandBraceRefusal::NotAShaft)?;
        let a = self.set.get(a_id).ok_or(HandBraceRefusal::NotAShaft)?;
        let b_end = self.brace_end_near(to).ok_or(HandBraceRefusal::NotAShaft)?;
        let b_id = parse(&b_end.shaft).ok_or(HandBraceRefusal::NotAShaft)?;
        if a_id == b_id {
            return Err(HandBraceRefusal::SameSupport);
        }
        if self.owners.get(&a_id) != self.owners.get(&b_id) {
            return Err(HandBraceRefusal::OtherModel);
        }
        let b = self.set.get(b_id).ok_or(HandBraceRefusal::NotAShaft)?;
        let rules = self.rules();
        let diameter = rules.bracing.map_or(0.7, |br| br.diameter_mm);
        let reach = rules.bracing.map_or(14.0, |br| br.reach_mm);
        let (a_at, _) = a.nearest_along(from.at);
        let start = a.point_at(a_at);
        // Farther apart than the pattern braces supports: its reach is
        // sideways.
        let apart = b
            .path
            .iter()
            .map(|q| ((q[0] - start[0]).powi(2) + (q[1] - start[1]).powi(2)).sqrt())
            .fold(f64::INFINITY, f64::min);
        if apart > reach {
            return Err(HandBraceRefusal::TooLong);
        }
        // Along the other support, the point a 45° brace from `start`
        // meets, going the way `to` lies.
        let up = to[2] >= start[2];
        let total = b.path_length();
        let mut best: Option<(f64, f64)> = None;
        let mut s = 0.0;
        while s <= total {
            let q = b.point_at(s);
            let flat = ((q[0] - start[0]).powi(2) + (q[1] - start[1]).powi(2)).sqrt();
            let rise = if up { q[2] - start[2] } else { start[2] - q[2] };
            let off = (rise - flat).abs();
            if rise > 0.0 && best.is_none_or(|(o, _)| off < o) {
                best = Some((off, s));
            }
            s += 0.05;
        }
        let (off, b_at) = best.ok_or(HandBraceRefusal::TooFlat)?;
        if off > 0.3 {
            return Err(HandBraceRefusal::TooFlat);
        }
        let end = b.point_at(b_at);
        let flat = ((end[0] - start[0]).powi(2) + (end[1] - start[1]).powi(2)).sqrt();
        if flat < (a.profile.shaft_mm + b.profile.shaft_mm) / 2.0 {
            return Err(HandBraceRefusal::TooClose);
        }

        let floor = self.set.raft.top_mm() + rules.bracing.map_or(0.0, |br| br.start_mm.min(1.0));
        if start[2] < floor || end[2] < floor {
            return Err(HandBraceRefusal::OffShaft);
        }
        let world = self.world();
        if !crate::route::clear_of_model(&world.tree, start, end, diameter / 2.0) {
            return Err(HandBraceRefusal::HitsModel);
        }
        Ok(Brace {
            id: 0,
            a: a_id,
            a_at,
            b: b_id,
            b_at,
            diameter_mm: diameter,
            b_point: None,
        })
    }

    /// Lays a brace from `from` to the support at `to` (#3).
    pub fn add_brace(&mut self, from: &BraceEnd, to: [f64; 3]) -> Result<(), EditError> {
        let brace = self
            .brace_between(from, to)
            .map_err(EditError::CannotBrace)?;
        let (a, b) = (
            self.set.get(brace.a).expect("found").point_at(brace.a_at),
            self.set.get(brace.b).expect("found").point_at(brace.b_at),
        );
        self.set.add_brace(brace);
        self.hand.push(HandEdit::Braced { a, b });
        Ok(())
    }

    /// What [`Self::add_brace`] would lay, with the session it leaves.
    pub fn preview_brace(
        &self,
        from: &BraceEnd,
        to: [f64; 3],
    ) -> Result<(EditPreview, Option<Self>), EditError> {
        if self.brace_end_near(to).is_none() {
            return Err(EditError::NothingThere);
        }
        match self.brace_between(from, to) {
            Ok(brace) => {
                let mut b = Builder::default();
                let (p, q) = (
                    self.set.get(brace.a).expect("found").point_at(brace.a_at),
                    self.set.get(brace.b).expect("found").point_at(brace.b_at),
                );
                b.rod(p, q, brace.diameter_mm / 2.0);
                let mut after = self.clone();
                after.set.add_brace(brace);
                after.hand.push(HandEdit::Braced { a: p, b: q });
                Ok((
                    EditPreview {
                        mesh: named(b).unwrap_or_else(empty_mesh),
                        valid: true,
                        attached: false,
                        note: None,
                        taken: None,
                        brace: None,
                    },
                    Some(after),
                ))
            }
            Err(why) => {
                let end = self.brace_end_near(to).expect("checked");
                let id = parse(&end.shaft).unwrap_or(u32::MAX);
                let mesh = self
                    .set
                    .get(id)
                    .map_or_else(empty_mesh, |s| drawn(&[s], self.set.raft.top_mm()));
                Ok((
                    EditPreview {
                        mesh,
                        valid: false,
                        attached: false,
                        note: None,
                        taken: None,
                        brace: Some(why),
                    },
                    None,
                ))
            }
        }
    }

    /// The support a first point of the brace tool at `point` takes, drawn,
    /// with the end it gives.
    pub fn preview_brace_end(&self, point: [f64; 3]) -> Result<(EditPreview, BraceEnd), EditError> {
        let end = self.brace_end_near(point).ok_or(EditError::NothingThere)?;
        let id = parse(&end.shaft).ok_or(EditError::NothingThere)?;
        let s = self.set.get(id).ok_or(EditError::NothingThere)?;
        Ok((
            EditPreview {
                mesh: drawn(&[s], self.set.raft.top_mm()),
                valid: true,
                attached: false,
                note: None,
                taken: None,
                brace: None,
            },
            end,
        ))
    }
}

/// The brace a `b<n>` id names.
fn brace_id(id: &str) -> Option<u32> {
    id.strip_prefix('b')?.parse().ok()
}

/// `point`, then points round it within `reach` (rings, a little lower
/// too): where a check's tip may go.
fn near_points(point: P3, reach: f64) -> Vec<P3> {
    let mut out = vec![point];
    if reach <= 0.0 {
        return out;
    }
    let rings = 3;
    for r in 1..=rings {
        let radius = reach * r as f64 / rings as f64;
        let n = 6 * r;
        for k in 0..n {
            let a = k as f64 / n as f64 * std::f64::consts::TAU;
            out.push([
                point[0] + radius * a.cos(),
                point[1] + radius * a.sin(),
                point[2],
            ]);
        }
    }
    out
}
