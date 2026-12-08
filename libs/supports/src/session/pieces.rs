/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The supports as data for what reads them: the review (where each tip
//! touches the model, the line each support runs along) and the frame
//! check (#243).

use bread_structure::{NECK_KT, Point, SupportGraph};

use crate::model::{End, Support};
use crate::session::{SupportSession, sid};
use crate::vec3::{add, distance, scale, sub, unit};

/// What a [`SupportPiece`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SupportPieceKind {
    /// On the plate.
    Trunk,
    /// Hung from another support.
    Branch,
    /// A tip on its own.
    Leaf,
    /// From the model to the model, a short one.
    Twig,
    /// From the model to the model.
    Stick,
    /// On the model, a stub.
    Stump,
}

/// A point of a support's line and its diameter there (world mm).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SupportJoint {
    pub at: [f64; 3],
    pub diameter_mm: f64,
}

/// Where a support touches the model, as it is drawn (world mm).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SupportContact {
    /// The point of the surface it was placed on.
    pub surface: [f64; 3],
    /// From the contact out, along the tip.
    pub axis: [f64; 3],
    /// How far its end sinks into the model past the surface.
    pub inserted_mm: f64,
    /// Where its end is.
    pub tip: [f64; 3],
    pub tip_radius_mm: f64,
    /// The centre of its round end.
    pub ball: Option<[f64; 3]>,
    /// The top of its neck, with one.
    pub neck: Option<[f64; 3]>,
    /// Where it meets the shaft.
    pub socket: [f64; 3],
    pub socket_radius_mm: f64,
}

impl SupportContact {
    /// The point the review knows this tip by (#800): the centre of its
    /// round end.
    pub fn named_at(&self) -> [f64; 3] {
        self.ball.unwrap_or(self.tip)
    }
}

/// One support as data.
#[derive(Clone, Debug, PartialEq)]
pub struct SupportPiece {
    pub id: String,
    pub kind: SupportPieceKind,
    /// From its tip's socket down.
    pub line: Vec<SupportJoint>,
    pub contacts: Vec<SupportContact>,
}

/// The tip from the surface point `at` along `axis` to `socket`.
fn contact(
    at: [f64; 3],
    axis: [f64; 3],
    socket: [f64; 3],
    radius: f64,
    neck: f64,
    sunk_past: f64,
    shaft: f64,
) -> SupportContact {
    let sunk = radius + sunk_past;
    SupportContact {
        surface: at,
        axis,
        inserted_mm: sunk,
        tip: sub(at, scale(axis, sunk)),
        tip_radius_mm: radius,
        ball: Some(at),
        neck: (neck > 0.0).then(|| add(at, scale(axis, neck))),
        socket,
        socket_radius_mm: shaft / 2.0,
    }
}

impl SupportSession {
    /// Where support `id` touches the model: its tip, and its foot tip
    /// when it stands on the model.
    pub(crate) fn contacts_of(&self, id: u32) -> Vec<SupportContact> {
        self.set.get(id).map_or_else(Vec::new, contacts)
    }

    /// Every support as data: its line and where it touches the model.
    pub fn pieces(&self) -> Vec<SupportPiece> {
        self.set
            .supports
            .iter()
            .map(|s| SupportPiece {
                id: sid(s.id),
                kind: kind(s),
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

    /// Where supports stand on the model instead of the plate (#244).
    pub fn feet_on_model(&self) -> Vec<Point> {
        self.set
            .supports
            .iter()
            .filter(|s| matches!(s.end, End::Model { .. }))
            .map(|s| *s.path.last().expect("a path"))
            .collect()
    }

    /// The supports as a frame of beams (#243): each support's line, its
    /// tip a beam with the neck's concentration, braces between their ends.
    /// Feet on the plate are fixed; a foot on the model is tied to the body
    /// it stands on when checked.
    pub fn support_graph(&self) -> SupportGraph {
        let mut graph = SupportGraph::new();
        // Where each support is joined along its path: hangers' knots and
        // braces' ends, so its line has a node there.
        let mut joins: std::collections::HashMap<u32, Vec<f64>> = Default::default();
        for s in &self.set.supports {
            if let End::Hung { from } = s.end
                && let Some(host) = self.set.get(from)
            {
                let (at, _) = host.nearest_along(*s.path.last().expect("a path"));
                joins.entry(from).or_default().push(at);
            }
        }
        for b in &self.set.braces {
            joins.entry(b.a).or_default().push(b.a_at);
            joins.entry(b.b).or_default().push(b.b_at);
        }
        for s in &self.set.supports {
            let owner = graph.owner(&sid(s.id));
            let d = s.profile.shaft_mm;
            let mut along: Vec<f64> = vec![0.0];
            let mut walked = 0.0;
            for w in s.path.windows(2) {
                walked += distance(w[0], w[1]);
                along.push(walked);
            }
            along.extend(joins.get(&s.id).into_iter().flatten().copied());
            along.sort_by(f64::total_cmp);
            along.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
            let line: Vec<(Point, f64)> = along.iter().map(|&t| (s.point_at(t), d)).collect();
            let mut made = graph.line(&line, owner);
            if let End::Hung { from } = s.end
                && let Some(host) = self.set.get(from)
            {
                // Its end meets the host's axis where it hangs.
                let knot = *s.path.last().expect("a path");
                let (at, _) = host.nearest_along(knot);
                let on = graph.node(host.point_at(at));
                if let Some(&last) = made.last()
                    && last != on
                {
                    graph.member(last, on, d, d, 1.0, owner);
                    made.push(on);
                }
            }
            if let Some(c) = s.contact
                && let Some(&socket) = made.first()
            {
                let tip = graph.node(c.at);
                graph.tip_member(tip, socket, s.profile.tip.diameter_mm, d, NECK_KT, owner);
                graph.contact(tip, c.at, owner);
            }
            let last = *made.last().expect("a node");
            match s.end {
                End::Plate => graph.fix(last),
                End::Model { .. } => graph.foot(last, *s.path.last().expect("a path"), owner),
                End::Hung { .. } => {}
            }
        }
        for b in &self.set.braces {
            let (Some(a), Some(c)) = (self.set.get(b.a), self.set.get(b.b)) else {
                continue;
            };
            let owner = graph.owner(&format!("b{}", b.id));
            let (na, nb) = (
                graph.node(a.point_at(b.a_at)),
                graph.node(c.point_at(b.b_at)),
            );
            graph.member(na, nb, b.diameter_mm, b.diameter_mm, 1.0, owner);
        }
        graph
    }
}

fn kind(s: &Support) -> SupportPieceKind {
    match s.end {
        End::Plate => SupportPieceKind::Trunk,
        End::Hung { .. } if s.path.len() <= 1 => SupportPieceKind::Leaf,
        End::Hung { .. } => SupportPieceKind::Branch,
        End::Model { .. } if s.path_length() < 2.0 * s.profile.tip.length_mm => {
            SupportPieceKind::Twig
        }
        End::Model { .. } => SupportPieceKind::Stick,
    }
}

fn contacts(s: &Support) -> Vec<SupportContact> {
    let p = &s.profile;
    let mut out = Vec::new();
    if let Some(c) = s.contact {
        let socket = s.path[0];
        let axis = unit(sub(socket, c.at))
            .or_else(|| unit(c.normal))
            .unwrap_or([0.0, 0.0, -1.0]);
        out.push(contact(
            c.at,
            axis,
            socket,
            p.tip.diameter_mm / 2.0,
            p.neck_mm,
            p.penetration_mm,
            p.shaft_mm,
        ));
    }
    if let End::Model { .. } = s.end
        && s.path.len() >= 2
    {
        let foot = p.foot_tip();
        let at = *s.path.last().expect("a path");
        let above = s.path[s.path.len() - 2];
        let up = unit(sub(above, at)).unwrap_or([0.0, 0.0, 1.0]);
        let length = foot.length_mm.min(distance(above, at));
        out.push(contact(
            at,
            up,
            add(at, scale(up, length)),
            foot.diameter_mm / 2.0,
            0.0,
            p.penetration_mm,
            p.shaft_mm,
        ));
    }
    out
}
