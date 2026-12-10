/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! What a set of supports looks like, as closed solids the slicer takes as
//! they are.
//!
//! - The tip turns from a ball of its diameter, centred on the contact (sunk
//!   by the penetration), through its neck and its cone to the shaft at the
//!   tip's base.
//! - The shaft is a rod along each span of the path, with a ball at each
//!   bend so a bend has no notch.
//! - On the plate, the support stands on its base disk and the cone that
//!   joins the disk to the shaft; on a raft, on a 45° cone alone (the pad or
//!   the slab is its base). On the model, it ends in its foot tip, a
//!   tip upside down. Hung, its last span ends on the axis of the support it
//!   hangs from, inside it.
//! - A brace is a rod between 2 points on 2 paths, its ends inside both.

use rayon::prelude::*;
use sc_mesh_core::IndexedMesh;

use crate::model::{End, Support, SupportSet};
use crate::raft;
use crate::shapes::{Builder, Cap};
use crate::vec3::{P3, add, distance, scale, sub, unit};

const UP: P3 = [0.0, 0.0, 1.0];

impl SupportSet {
    /// The supports, their braces and their raft, as one mesh.
    pub fn mesh(&self) -> IndexedMesh {
        let mut all = self.supports_mesh();
        all.append(raft::raft(&self.raft, &raft::roots([self])));
        IndexedMesh::new(None, all.vertices, all.faces)
    }

    /// The supports and their braces, without the raft (for the one raft
    /// for all, drawn from every set of a plate).
    pub fn supports_mesh(&self) -> Builder {
        let by_id: std::collections::HashMap<u32, &Support> =
            self.supports.iter().map(|s| (s.id, s)).collect();
        let pieces: Vec<Builder> = self
            .supports
            .par_iter()
            .map(|s| support(s, self.raft.top_mm()))
            .chain(self.braces.par_iter().map(|b| {
                let mut out = Builder::default();
                if let Some(a) = by_id.get(&b.a)
                    && let Some(q) = b
                        .b_point
                        .or_else(|| by_id.get(&b.b).map(|s| s.point_at(b.b_at)))
                {
                    out.rod(a.point_at(b.a_at), q, b.diameter_mm / 2.0);
                }
                out
            }))
            .collect();
        let total_v: usize = pieces.iter().map(|p| p.vertices.len()).sum();
        let total_f: usize = pieces.iter().map(|p| p.faces.len()).sum();
        let mut all = Builder {
            vertices: Vec::with_capacity(total_v),
            faces: Vec::with_capacity(total_f),
        };
        for piece in pieces {
            all.append(piece);
        }
        all
    }
}

/// One support's solids; the raft's top is at `top`.
pub fn support(s: &Support, top: f64) -> Builder {
    let mut out = Builder::default();
    let p = &s.profile;
    let shaft = p.shaft_mm / 2.0;
    let mut path = s.path.clone();
    if let Some(contact) = s.contact {
        let tip_base = path[0];
        let axis = unit(sub(tip_base, contact.at))
            .or_else(|| unit(contact.normal))
            .unwrap_or(UP);
        tip(
            &mut out,
            contact.at,
            axis,
            distance(contact.at, tip_base),
            p.tip.diameter_mm / 2.0,
            p.neck_mm,
            p.penetration_mm,
            shaft,
        );
    }
    // On the model, the shaft stops where the foot tip starts.
    if let End::Model { .. } = s.end
        && path.len() >= 2
    {
        let foot = p.foot_tip();
        let at = *path.last().expect("not empty");
        let above = path[path.len() - 2];
        let up = unit(sub(above, at)).unwrap_or(UP);
        let length = foot.length_mm.min(distance(above, at));
        tip(
            &mut out,
            at,
            up,
            length,
            foot.diameter_mm / 2.0,
            0.0,
            p.penetration_mm,
            shaft,
        );
        let last = path.len() - 1;
        path[last] = add(at, scale(up, length));
    }
    for w in path.windows(2) {
        out.rod(w[0], w[1], shaft);
    }
    // A ball at every bend, and where the tip meets the shaft; the lower
    // end needs none (a base, a foot tip, or the inside of another support).
    for &q in &path[..path.len() - 1] {
        out.ball(q, shaft);
    }
    if s.end == End::Plate && top > 0.0 {
        // On a raft, the pad or the slab is the base: a cone at 45° joins
        // it to the shaft.
        let at = *path.last().expect("not empty");
        out.lathe(
            [at[0], at[1], top],
            UP,
            &[
                (0.0, shaft + raft::RAFT_CONE_MM),
                (raft::RAFT_CONE_MM, shaft),
            ],
            Cap::Flat,
            Cap::Flat,
        );
    } else if s.end == End::Plate {
        let at = *path.last().expect("not empty");
        let floor = [at[0], at[1], top];
        out.lathe(
            floor,
            UP,
            &[
                (0.0, p.base_mm / 2.0),
                (p.base_thickness_mm, p.base_mm / 2.0),
            ],
            Cap::Flat,
            Cap::Flat,
        );
        if p.join_cone_mm > 0.0 {
            out.lathe(
                add(floor, scale(UP, p.base_thickness_mm)),
                UP,
                &[(0.0, shaft + p.join_cone_mm), (p.join_cone_mm, shaft)],
                Cap::Flat,
                Cap::Flat,
            );
        }
    }
    out
}

/// A tip from the surface point `at` along `axis` (pointing away from the
/// model) for `length`: a ball of radius `radius` centred `sunk` into the
/// model, a neck of that radius, and a cone to the shaft's radius.
#[allow(clippy::too_many_arguments)]
fn tip(
    out: &mut Builder,
    at: P3,
    axis: P3,
    length: f64,
    radius: f64,
    neck: f64,
    sunk: f64,
    shaft: f64,
) {
    let origin = sub(at, scale(axis, sunk));
    let end = length + sunk;
    let mut rings = vec![(0.0, radius)];
    let neck_end = sunk + neck;
    if neck > 0.0 && neck_end < end {
        rings.push((neck_end, radius));
    }
    if end > rings.last().expect("not empty").0 {
        rings.push((end, shaft));
    }
    out.lathe(origin, axis, &rings, Cap::Round, Cap::Flat);
}
