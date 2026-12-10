/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Where the tips go.
//!
//! Candidates come from every zone, each with its rule's profile and
//! spacing:
//! - islands: points over each island's first layer, a tip's radius in from
//!   its edge (one inside a narrow island, so none is lost), dropped onto
//!   the surface the island starts on. A first layer leaning on what stands
//!   below is a ledge, not an island: the overhang rule holds it;
//! - island reinforcement: points round the flank of an island's body, at
//!   the band's height, for the weight of what grows on it;
//! - overhang and stabilization: points over each region's faces.
//!
//! One selector takes them all, by priority (islands, reinforcement,
//! overhang, stabilization) and from the bottom up: a candidate is kept
//! unless one already kept lies within its spacing. Island points are always
//! kept: an island is a new piece of the print, held by nothing else.
//! Every contact keeps the exact point and face it was found on.

use std::collections::HashMap;

use bread_geometry::{Edges, Tree};
use bread_islands::IslandStart;
use rayon::prelude::*;

use crate::model::{Contact, Origin};
use crate::rules::Rules;
use crate::surface::{Surface, Zone};

/// A tip to place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub contact: Contact,
    pub face: u32,
    pub profile: usize,
    pub spacing_mm: f64,
    /// 0 islands, 1 reinforcement, 2 overhang, 3 stabilization.
    pub priority: u8,
}

/// A cylinder no tip may land in: a drain's channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeepOut {
    pub at: [f64; 3],
    /// Unit, along the channel.
    pub axis: [f64; 3],
    pub radius_mm: f64,
    pub length_mm: f64,
}

impl KeepOut {
    /// The cylinder from `from` to `to`, `radius_mm` wide.
    pub fn between(from: [f64; 3], to: [f64; 3], radius_mm: f64) -> Self {
        let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
        let length_mm = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        let axis = if length_mm > 1e-12 {
            d.map(|v| v / length_mm)
        } else {
            [0.0, 0.0, 1.0]
        };
        KeepOut {
            at: from,
            axis,
            radius_mm,
            length_mm,
        }
    }

    /// Whether `p` lies in the cylinder.
    pub fn holds(&self, p: [f64; 3]) -> bool {
        let d = [p[0] - self.at[0], p[1] - self.at[1], p[2] - self.at[2]];
        let along = d[0] * self.axis[0] + d[1] * self.axis[1] + d[2] * self.axis[2];
        if !(0.0..=self.length_mm).contains(&along) {
            return false;
        }
        let off = [
            d[0] - along * self.axis[0],
            d[1] - along * self.axis[1],
            d[2] - along * self.axis[2],
        ];
        off[0] * off[0] + off[1] * off[1] + off[2] * off[2] <= self.radius_mm * self.radius_mm
    }
}

/// What the tips are placed with besides the surface.
#[derive(Debug)]
pub struct PlaceInput<'a> {
    pub positions: &'a [[f32; 3]],
    pub triangles: &'a [[u32; 3]],
    pub tree: &'a Tree,
    pub surface: &'a Surface,
    pub islands: &'a [IslandStart],
    /// Per face: painted as detail, to keep tips off.
    pub detail: Option<&'a [bool]>,
    pub keep_out: &'a [KeepOut],
}

fn corner(positions: &[[f32; 3]], i: u32) -> [f64; 3] {
    positions[i as usize].map(f64::from)
}

/// The surface over `(x, y)` from `below`, going up within `reach`: the
/// point and its face.
fn surface_above(tree: &Tree, x: f64, y: f64, below: f64, reach: f64) -> Option<([f64; 3], u32)> {
    let hit = tree.first_hit([x, y, below], [0.0, 0.0, 1.0], 0.0, reach, Edges::Closed)?;
    hit.front.then_some(([x, y, below + hit.t], hit.face))
}

/// Every candidate, then the ones the selector keeps, in the order kept.
pub fn place(input: &PlaceInput<'_>, rules: &Rules) -> Vec<Candidate> {
    let mut all = Vec::new();
    island_candidates(input, rules, &mut all);
    zone_candidates(input, rules, &mut all);
    all.retain(|c| !input.keep_out.iter().any(|k| k.holds(c.contact.at)));
    if let Some(detail) = input.detail {
        let thinnest = rules.thinnest();
        all.retain_mut(|c| {
            if !detail.get(c.face as usize).copied().unwrap_or(false) {
                return true;
            }
            // Overhang and stabilization points are many: one on the detail
            // goes. An island's is needed: it takes the thinnest tip.
            c.profile = thinnest;
            c.priority < 2
        });
    }
    select(all)
}

fn island_candidates(input: &PlaceInput<'_>, rules: &Rules, out: &mut Vec<Candidate>) {
    for (n, island) in input.islands.iter().enumerate() {
        // A first layer leaning on what stands below is a ledge of it, an
        // overhang: the overhang rule holds it, by its angle.
        if island.hanging.attached_below {
            continue;
        }
        if let Some((volume, height)) = rules.ignore_small_islands
            && island.hanging.volume_mm3 < volume
            && island.hanging.rise_mm <= height + 1e-4
        {
            continue;
        }
        let Some(band) = rules.island_band(island.first_area_mm2) else {
            continue;
        };
        let profile = rules.profiles[band.profile];
        let radius = profile.tip.diameter_mm / 2.0;
        let points: Vec<[f64; 2]> = if island.footprint.is_empty() {
            vec![[island.anchor[0], island.anchor[1]]]
        } else {
            island.footprint.interior_points(band.spacing_mm, radius)
        };
        let below = island.layer_bottom_mm - rules.layer_mm;
        for [x, y] in points {
            let Some((at, face)) = surface_above(input.tree, x, y, below, 3.0 * rules.layer_mm)
            else {
                continue;
            };
            out.push(Candidate {
                contact: Contact {
                    at,
                    normal: input.surface.normals[face as usize],
                    origin: Origin::Island(n as u32),
                },
                face,
                profile: band.profile,
                spacing_mm: band.spacing_mm,
                priority: 0,
            });
        }
        // Round the flank of what grows on it: pick the highest matching band
        // per distinct height so overlapping bands at the same height (e.g.
        // Miniatures small/medium/large all at 1.5 mm) do not stack together.
        let hanging = &island.hanging;
        let mut chosen_bands: Vec<&crate::rules::Reinforcement> = Vec::new();
        for band in &rules.reinforcement {
            if hanging.volume_mm3 < band.min_volume_mm3 {
                continue;
            }
            if let Some(slot) = chosen_bands
                .iter_mut()
                .find(|prev| (prev.height_mm - band.height_mm).abs() < 1e-6)
            {
                if band.min_volume_mm3 > slot.min_volume_mm3 {
                    *slot = band;
                }
            } else {
                chosen_bands.push(band);
            }
        }
        for band in chosen_bands {
            let Some(section) = hanging.section_at(band.height_mm) else {
                continue;
            };
            let z = island.layer_bottom_mm + band.height_mm;
            let snap_reach = band.spacing_mm.min(0.4);
            for [x, y] in section.boundary_points(band.spacing_mm) {
                let Some(near) = input.tree.nearest([x, y, z], snap_reach) else {
                    continue;
                };
                let normal = input.surface.normals[near.face as usize];
                // A flank looking up holds nothing.
                if normal[2] > 0.5 {
                    continue;
                }
                out.push(Candidate {
                    contact: Contact {
                        at: near.point,
                        normal,
                        origin: Origin::IslandReinforcement,
                    },
                    face: near.face,
                    profile: band.profile,
                    spacing_mm: band.spacing_mm,
                    priority: 1,
                });
            }
        }
    }
}

fn zone_candidates(input: &PlaceInput<'_>, rules: &Rules, out: &mut Vec<Candidate>) {
    for region in &input.surface.regions {
        let (rule, origin, priority) = match region.zone {
            Zone::Overhang => (rules.overhang, Origin::Overhang, 2),
            Zone::Stabilization => (rules.stabilization, Origin::Stabilization, 3),
            Zone::None => continue,
        };
        let Some(rule) = rule else { continue };
        // Points over each face, a few per spacing.
        let step = rule.spacing_mm / 2.0;
        for &f in &region.faces {
            let [a, b, c] = input.triangles[f as usize].map(|i| corner(input.positions, i));
            let area = input.surface.areas[f as usize];
            let n = ((area.sqrt() / step).ceil() as usize).max(1);
            for i in 0..n {
                for j in 0..n - i {
                    let (u, v) = (
                        (i as f64 + 1.0 / 3.0) / n as f64,
                        (j as f64 + 1.0 / 3.0) / n as f64,
                    );
                    let w = 1.0 - u - v;
                    let at = [0, 1, 2].map(|k| a[k] * w + b[k] * u + c[k] * v);
                    out.push(Candidate {
                        contact: Contact {
                            at,
                            normal: input.surface.normals[f as usize],
                            origin,
                        },
                        face: f,
                        profile: rule.profile,
                        spacing_mm: rule.spacing_mm,
                        priority,
                    });
                }
            }
        }
    }
}

/// The selector: by priority, then from the bottom up; a candidate goes
/// when one kept lies within its spacing. Island points always stay.
fn select(mut all: Vec<Candidate>) -> Vec<Candidate> {
    all.par_sort_unstable_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then(a.contact.at[2].total_cmp(&b.contact.at[2]))
            .then(a.contact.at[0].total_cmp(&b.contact.at[0]))
            .then(a.contact.at[1].total_cmp(&b.contact.at[1]))
    });
    let mut cell = all
        .iter()
        .map(|c| c.spacing_mm)
        .fold(f64::INFINITY, f64::min)
        .max(0.5);
    if !cell.is_finite() {
        cell = 0.5;
    }
    let cell_key = |p: [f64; 3], cell: f64| p.map(|v| (v / cell).floor() as i64);
    let mut kept: Vec<Candidate> = Vec::new();
    let mut grid: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    for c in all {
        if c.priority > 0 && c.spacing_mm > cell {
            // Widen the spatial hash when moving to a sparser zone (e.g.
            // stabilization) so every lookup stays a 3x3x3 neighborhood.
            cell = c.spacing_mm;
            grid.clear();
            for (idx, k) in kept.iter().enumerate() {
                grid.entry(cell_key(k.contact.at, cell))
                    .or_default()
                    .push(idx);
            }
        }
        let p = c.contact.at;
        let home = cell_key(p, cell);
        let crowded = c.priority > 0 && {
            let r2 = c.spacing_mm * c.spacing_mm;
            let mut near = false;
            'look: for dx in -1..=1 {
                for dy in -1..=1 {
                    for dz in -1..=1 {
                        for &k in grid
                            .get(&[home[0] + dx, home[1] + dy, home[2] + dz])
                            .into_iter()
                            .flatten()
                        {
                            let q = kept[k].contact.at;
                            let d2 = (p[0] - q[0]).powi(2)
                                + (p[1] - q[1]).powi(2)
                                + (p[2] - q[2]).powi(2);
                            if d2 < r2 {
                                near = true;
                                break 'look;
                            }
                        }
                    }
                }
            }
            near
        };
        if !crowded {
            grid.entry(home).or_default().push(kept.len());
            kept.push(c);
        }
    }
    kept
}
