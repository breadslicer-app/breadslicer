/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The supports of one model.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::vec3::{P3, add, distance, dot, length, scale, sub};

/// The shape of a tip: its diameter where it meets the surface, and how long
/// its cone is, from there to the shaft.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileTip {
    pub diameter_mm: f64,
    pub length_mm: f64,
}

/// What a support is made of, as a support size of a preset states it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    /// The tip at the top. It ends in a ball of its own diameter, centred on
    /// the contact, so it always sinks its radius into the model.
    pub tip: ProfileTip,
    /// How much deeper the tip sinks, past its radius.
    pub penetration_mm: f64,
    /// A neck of the tip's diameter between the ball and the cone, where
    /// the support breaks off; 0 for none.
    pub neck_mm: f64,
    /// The shaft's diameter.
    pub shaft_mm: f64,
    /// The disk a support standing on the plate stands on.
    pub base_mm: f64,
    pub base_thickness_mm: f64,
    /// The height of the cone from the base disk up to the shaft, at 45°;
    /// 0 for none.
    pub join_cone_mm: f64,
    /// The tip a support standing on the model ends in, below; `None` ends it
    /// in the top tip's shape.
    pub foot_tip: Option<ProfileTip>,
}

impl Profile {
    /// The tip a support standing on the model ends in.
    pub fn foot_tip(&self) -> ProfileTip {
        self.foot_tip.unwrap_or(self.tip)
    }
}

/// Why a contact is where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Origin {
    /// The first layer of an island, by its number in the scan.
    Island(u32),
    Overhang,
    Stabilization,
    /// Around an island, for the weight of what grows on it.
    IslandReinforcement,
    /// Put by hand.
    Hand,
}

/// Where a tip meets the model.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    /// The point on the surface; the tip's ball is centred on it.
    pub at: P3,
    /// The surface's outward normal there.
    pub normal: P3,
    pub origin: Origin,
}

/// What holds a support's path at its lower end.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "on")]
pub enum End {
    /// The plate, or the raft on it: the path ends on its top, and the
    /// support stands on its base disk.
    Plate,
    /// The model below: the path ends at the surface point, where the foot
    /// tip's ball is centred.
    Model { normal: P3 },
    /// Another support: the path ends on that one's path.
    Hung { from: u32 },
}

/// One support: a path from its tip's base down to what holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Support {
    pub id: u32,
    /// Its tip's contact. A pillar may have none: it carries others.
    pub contact: Option<Contact>,
    /// From the top down: the tip's base when there is a contact (the tip
    /// runs from the contact to it), then each bend, then the lower end.
    pub path: Vec<P3>,
    pub end: End,
    pub profile: Profile,
}

impl Support {
    /// The length of the path.
    pub fn path_length(&self) -> f64 {
        self.path.windows(2).map(|w| distance(w[0], w[1])).sum()
    }

    /// The point `s` along the path from its top, clamped to the path.
    pub fn point_at(&self, s: f64) -> P3 {
        let mut left = s.max(0.0);
        for w in self.path.windows(2) {
            let span = distance(w[0], w[1]);
            if left <= span && span > 0.0 {
                return add(w[0], scale(sub(w[1], w[0]), left / span));
            }
            left -= span;
        }
        *self.path.last().expect("a support has a path")
    }

    /// How far along the path the point of it nearest `p` lies, and how far
    /// `p` is from it.
    pub fn nearest_along(&self, p: P3) -> (f64, f64) {
        let mut best = (0.0, f64::INFINITY);
        let mut walked = 0.0;
        if self.path.len() == 1 {
            return (0.0, distance(self.path[0], p));
        }
        for w in self.path.windows(2) {
            let d = sub(w[1], w[0]);
            let span = length(d);
            let t = if span > 0.0 {
                (dot(sub(p, w[0]), d) / (span * span)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let q = add(w[0], scale(d, t));
            let off = distance(p, q);
            if off < best.1 {
                best = (walked + t * span, off);
            }
            walked += span;
        }
        best
    }
}

/// A brace between 2 supports, each end a point along one's path.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Brace {
    /// Its id, from the set's numbering of supports and braces.
    #[serde(default)]
    pub id: u32,
    pub a: u32,
    pub a_at: f64,
    pub b: u32,
    pub b_at: f64,
    pub diameter_mm: f64,
    /// Where its `b` end is, when that support is another set's: a brace
    /// between 2 models of a group, kept with its `a` end's set (#475).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b_point: Option<P3>,
}

/// What lies under the supports that stand on the plate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RaftKind {
    Off,
    /// One slab round every base.
    Solid,
    /// Beams from base to base, with a pad under each.
    Lines,
    /// The solid raft's edge, rim and cuts with a band of slab inside it,
    /// and the lines raft's beams and pads within.
    Mixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Raft {
    pub kind: RaftKind,
    pub thickness_mm: f64,
    /// How far a solid raft reaches past the pads round its bases.
    pub margin_mm: f64,
    /// The width of a lines raft's beams.
    pub line_width_mm: f64,
}

impl Default for Raft {
    fn default() -> Self {
        Raft {
            kind: RaftKind::Lines,
            thickness_mm: 0.5,
            margin_mm: 0.0,
            line_width_mm: 1.1,
        }
    }
}

impl Raft {
    /// Where the supports stand: the raft's top, or the plate. A solid
    /// raft's slab is twice the thickness a lines raft has (its rim rises as
    /// much again); a mixed raft stands as high as a solid one.
    pub fn top_mm(&self) -> f64 {
        match self.kind {
            RaftKind::Off => 0.0,
            RaftKind::Lines => self.thickness_mm,
            RaftKind::Solid | RaftKind::Mixed => 2.0 * self.thickness_mm,
        }
    }
}

/// What a support does, read from where its path ends and who hangs from
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// On the plate, carrying others.
    Pillar,
    /// On the plate, alone.
    Trunk,
    /// Hung from another support.
    Branch,
    /// Standing on the model.
    OnModel,
}

/// The supports of one model, their braces and their raft.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportSet {
    pub supports: Vec<Support>,
    pub braces: Vec<Brace>,
    pub raft: Raft,
    /// The id the next support takes: ids are never reused in a set.
    pub next_id: u32,
}

/// What makes a set wrong.
#[derive(Debug, Clone, PartialEq)]
pub enum SetError {
    EmptyPath(u32),
    /// 2 supports share an id.
    SameId(u32),
    /// A support hangs from one the set does not have, or from itself.
    HungFromNothing(u32),
    /// Supports that hang from each other round in a loop.
    HangsInALoop(u32),
    /// A support's lower end is not inside the one it hangs from.
    HungOutside(u32),
    /// A support on the plate does not end on the raft's top.
    OffThePlate(u32),
    /// A brace names a support the set does not have.
    BraceToNothing(usize),
    /// A number that is not a positive finite size.
    BadSize(u32),
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath(id) => write!(f, "support {id} has no path"),
            Self::SameId(id) => write!(f, "2 supports are numbered {id}"),
            Self::HungFromNothing(id) => write!(f, "support {id} hangs from nothing"),
            Self::HangsInALoop(id) => write!(f, "support {id} hangs in a loop"),
            Self::HungOutside(id) => write!(f, "support {id} ends outside what it hangs from"),
            Self::OffThePlate(id) => write!(f, "support {id} does not end on the plate"),
            Self::BraceToNothing(i) => write!(f, "brace {i} joins a support that is not there"),
            Self::BadSize(id) => write!(f, "support {id} has a size that is not a size"),
        }
    }
}

impl std::error::Error for SetError {}

/// How close a plate end must be to the raft's top.
const ON_PLATE_MM: f64 = 1e-6;

impl SupportSet {
    pub fn get(&self, id: u32) -> Option<&Support> {
        self.supports.iter().find(|s| s.id == id)
    }

    /// Adds `support` under a fresh id, which it returns.
    pub fn add(&mut self, mut support: Support) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        support.id = id;
        self.supports.push(support);
        id
    }

    /// Where `brace`'s ends are.
    pub fn brace_ends(&self, brace: &Brace) -> Option<(P3, P3)> {
        let a = self.get(brace.a)?.point_at(brace.a_at);
        let b = match brace.b_point {
            Some(p) => p,
            None => self.get(brace.b)?.point_at(brace.b_at),
        };
        Some((a, b))
    }

    /// Adds `brace` under a fresh id, which it returns.
    pub fn add_brace(&mut self, mut brace: Brace) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        brace.id = id;
        self.braces.push(brace);
        id
    }

    /// The ids of the supports that hang from `id`.
    pub fn carried_by(&self, id: u32) -> Vec<u32> {
        self.supports
            .iter()
            .filter(|s| s.end == End::Hung { from: id })
            .map(|s| s.id)
            .collect()
    }

    pub fn role(&self, id: u32) -> Option<Role> {
        let support = self.get(id)?;
        Some(match support.end {
            End::Plate
                if self
                    .supports
                    .iter()
                    .any(|s| s.end == End::Hung { from: id }) =>
            {
                Role::Pillar
            }
            End::Plate => Role::Trunk,
            End::Hung { .. } => Role::Branch,
            End::Model { .. } => Role::OnModel,
        })
    }

    /// Checks everything [`SetError`] names.
    pub fn check(&self) -> Result<(), SetError> {
        let mut ids = BTreeSet::new();
        let by_id: BTreeMap<u32, &Support> = self.supports.iter().map(|s| (s.id, s)).collect();
        for s in &self.supports {
            if !ids.insert(s.id) {
                return Err(SetError::SameId(s.id));
            }
            if s.path.is_empty() {
                return Err(SetError::EmptyPath(s.id));
            }
            let p = &s.profile;
            let sizes = [p.tip.diameter_mm, p.tip.length_mm, p.shaft_mm, p.base_mm];
            let others = [
                p.penetration_mm,
                p.neck_mm,
                p.base_thickness_mm,
                p.join_cone_mm,
            ];
            let foot = p
                .foot_tip
                .map_or([1.0, 1.0], |t| [t.diameter_mm, t.length_mm]);
            if sizes
                .iter()
                .chain(&foot)
                .any(|v| !(v.is_finite() && *v > 0.0))
                || others.iter().any(|v| !(v.is_finite() && *v >= 0.0))
                || s.path.iter().flatten().any(|v| !v.is_finite())
            {
                return Err(SetError::BadSize(s.id));
            }
            match s.end {
                End::Plate => {
                    let z = s.path.last().expect("not empty")[2];
                    if (z - self.raft.top_mm()).abs() > ON_PLATE_MM {
                        return Err(SetError::OffThePlate(s.id));
                    }
                }
                End::Hung { from } => {
                    let Some(host) = by_id.get(&from).filter(|_| from != s.id) else {
                        return Err(SetError::HungFromNothing(s.id));
                    };
                    let (_, off) = host.nearest_along(*s.path.last().expect("not empty"));
                    if off > host.profile.shaft_mm / 2.0 {
                        return Err(SetError::HungOutside(s.id));
                    }
                }
                End::Model { .. } => {}
            }
        }
        // Hanging never comes back round.
        for s in &self.supports {
            let mut seen = BTreeSet::from([s.id]);
            let mut at = s;
            while let End::Hung { from } = at.end {
                if !seen.insert(from) {
                    return Err(SetError::HangsInALoop(s.id));
                }
                at = by_id[&from];
            }
        }
        for (i, brace) in self.braces.iter().enumerate() {
            if !(by_id.contains_key(&brace.a)
                && (by_id.contains_key(&brace.b) || brace.b_point.is_some()))
            {
                return Err(SetError::BraceToNothing(i));
            }
        }
        Ok(())
    }
}
