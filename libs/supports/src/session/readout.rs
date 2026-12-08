/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The set read out for the ones who check it: the review (where each tip
//! enters the model, #800), the lines view, and the frame the supports make
//! for a layer's peel (#243).

use bread_structure::{NECK_KT, Point, SupportGraph};

use crate::model::{End, Support};
use crate::session::SupportSession;
use crate::vec3::{P3, add, distance, scale, sub, unit};

/// What holds a support, as the readout names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceKind {
    /// Its path ends on the plate (or the raft).
    OnPlate,
    /// Its path ends on another support.
    Hanging,
    /// Its tip is set straight on another support: a path of one point.
    TipOnHost,
    /// It stands on the model below.
    OnModel,
    /// It stands on the model below, its path shorter than two tips.
    ShortOnModel,
}

/// A point of a support's line, and how thick the line is there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SupportJoint {
    pub at: [f64; 3],
    pub diameter_mm: f64,
}

/// Where a tip of a support enters the model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SupportContact {
    /// The point on the surface.
    pub surface: [f64; 3],
    /// Unit, from the surface out along the tip.
    pub axis: [f64; 3],
    /// How deep the tip's end lies under the surface.
    pub inserted_mm: f64,
    /// The tip's end, inside the model.
    pub tip: [f64; 3],
    pub tip_radius_mm: f64,
    /// The centre of the tip's ball.
    pub ball: Option<[f64; 3]>,
    /// Where the neck ends, when there is one.
    pub neck: Option<[f64; 3]>,
    /// Where the tip meets its shaft.
    pub socket: [f64; 3],
    pub socket_radius_mm: f64,
}

impl SupportContact {
    /// The point the review names the tip by: its ball, else its end
    /// (#800).
    pub fn named_at(&self) -> [f64; 3] {
        self.ball.unwrap_or(self.tip)
    }
}

/// One support, read out.
#[derive(Debug, Clone, PartialEq)]
pub struct SupportPiece {
    pub id: String,
    pub kind: PieceKind,
    pub line: Vec<SupportJoint>,
    pub contacts: Vec<SupportContact>,
}

/// What a support is, by where its path ends.
fn kind_of(s: &Support) -> PieceKind {
    match s.end {
        End::Plate => PieceKind::OnPlate,
        End::Hung { .. } if s.path.len() == 1 => PieceKind::TipOnHost,
        End::Hung { .. } => PieceKind::Hanging,
        End::Model { .. } if s.path_length() < 2.0 * s.profile.tip.length_mm => {
            PieceKind::ShortOnModel
        }
        End::Model { .. } => PieceKind::OnModel,
    }
}

/// The contact of `s`'s top tip, if it has one.
fn top_contact(s: &Support) -> Option<SupportContact> {
    let c = s.contact?;
    let socket = s.path[0];
    let axis = unit(sub(socket, c.at))
        .or_else(|| unit(c.normal))
        .unwrap_or([0.0, 0.0, -1.0]);
    let p = &s.profile;
    let radius = p.tip.diameter_mm / 2.0;
    let sink = radius + p.penetration_mm;
    Some(SupportContact {
        surface: c.at,
        axis,
        inserted_mm: sink,
        tip: sub(c.at, scale(axis, sink)),
        tip_radius_mm: radius,
        ball: Some(c.at),
        neck: (p.neck_mm > 0.0).then(|| add(c.at, scale(axis, p.neck_mm))),
        socket,
        socket_radius_mm: p.shaft_mm / 2.0,
    })
}

/// The contact of the tip an on-model support stands on, below.
fn foot_contact(s: &Support) -> Option<SupportContact> {
    if !matches!(s.end, End::Model { .. }) || s.path.len() < 2 {
        return None;
    }
    let at = s.path[s.path.len() - 1];
    let before = s.path[s.path.len() - 2];
    let up = unit(sub(before, at)).unwrap_or([0.0, 0.0, 1.0]);
    let p = &s.profile;
    let foot = p.foot_tip();
    let length = foot.length_mm.min(distance(before, at));
    let radius = foot.diameter_mm / 2.0;
    let sink = radius + p.penetration_mm;
    Some(SupportContact {
        surface: at,
        axis: up,
        inserted_mm: sink,
        tip: sub(at, scale(up, sink)),
        tip_radius_mm: radius,
        ball: Some(at),
        neck: None,
        socket: add(at, scale(up, length)),
        socket_radius_mm: p.shaft_mm / 2.0,
    })
}

fn contacts(s: &Support) -> Vec<SupportContact> {
    top_contact(s).into_iter().chain(foot_contact(s)).collect()
}

impl SupportSession {
    /// Every support read out, in the set's order.
    pub fn pieces(&self) -> Vec<SupportPiece> {
        self.set
            .supports
            .iter()
            .map(|s| SupportPiece {
                id: s.id.to_string(),
                kind: kind_of(s),
                line: s
                    .path
                    .iter()
                    .map(|&at| SupportJoint {
                        at,
                        diameter_mm: s.profile.shaft_mm,
                    })
                    .collect(),
                contacts: contacts(s),
            })
            .collect()
    }

    /// The contacts of support `id`.
    pub(crate) fn contacts_of(&self, id: u32) -> Vec<SupportContact> {
        self.set.get(id).map(contacts).unwrap_or_default()
    }

    /// Where every support standing on the model stands.
    pub fn feet_on_model(&self) -> Vec<Point> {
        self.set
            .supports
            .iter()
            .filter(|s| matches!(s.end, End::Model { .. }))
            .filter_map(|s| s.path.last().copied())
            .collect()
    }

    /// The set as a frame for the structure check (#243): every support's
    /// line, with a node wherever something joins it; its tip from the
    /// contact; roots on the plate held; braces between their ends.
    pub fn support_graph(&self) -> SupportGraph {
        let set = &self.set;
        let mut graph = SupportGraph::new();
        // Where each support is joined along its path: by what hangs on it
        // and by its braces' ends.
        let mut joins: std::collections::HashMap<u32, Vec<f64>> = Default::default();
        let mut hang_points: std::collections::HashMap<u32, P3> = Default::default();
        for s in &set.supports {
            if let End::Hung { from } = s.end
                && let Some(host) = set.get(from)
            {
                let last = *s.path.last().expect("a path");
                let (along, _) = host.nearest_along(last);
                joins.entry(from).or_default().push(along);
                hang_points.insert(s.id, host.point_at(along));
            }
        }
        for b in &set.braces {
            joins.entry(b.a).or_default().push(b.a_at);
            if b.b_point.is_none() {
                joins.entry(b.b).or_default().push(b.b_at);
            }
        }
        for s in &set.supports {
            let owner = graph.owner(&s.id.to_string());
            let d = s.profile.shaft_mm;
            let mut along = vec![0.0];
            let mut walked = 0.0;
            for w in s.path.windows(2) {
                walked += distance(w[0], w[1]);
                along.push(walked);
            }
            along.extend(joins.get(&s.id).into_iter().flatten().copied());
            along.sort_by(f64::total_cmp);
            along.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
            let line: Vec<(Point, f64)> = along.iter().map(|&t| (s.point_at(t), d)).collect();
            let nodes = graph.line(&line, owner);
            let last = *nodes.last().expect("a node");
            if let Some(&at) = hang_points.get(&s.id) {
                let host = graph.node(at);
                graph.member(last, host, d, d, 1.0, owner);
            }
            if let Some(c) = s.contact {
                let tip = graph.node(c.at);
                graph.tip_member(tip, nodes[0], s.profile.tip.diameter_mm, d, NECK_KT, owner);
                graph.contact(tip, c.at, owner);
            }
            match s.end {
                End::Plate => graph.fix(last),
                End::Model { .. } => graph.foot(last, *s.path.last().expect("a path"), owner),
                End::Hung { .. } => {}
            }
        }
        for b in &set.braces {
            let Some((p, q)) = set.brace_ends(b) else {
                continue;
            };
            if set.get(b.a).is_none() || set.get(b.b).is_none() {
                continue;
            }
            let owner = graph.owner(&format!("b{}", b.id));
            let (na, nb) = (graph.node(p), graph.node(q));
            graph.member(na, nb, b.diameter_mm, b.diameter_mm, 1.0, owner);
        }
        graph
    }
}
