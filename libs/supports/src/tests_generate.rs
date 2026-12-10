/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Generating on a box and on real models, with the Miniatures rules.

use crate::generate::generate;
use crate::model::{Profile, ProfileTip, Raft, Role};
use crate::route::Why;
use crate::rules::*;

/// A J3D size: `tip` sets the tip; the rest is shared.
fn j3d(tip: f64) -> Profile {
    Profile {
        tip: ProfileTip {
            diameter_mm: tip,
            length_mm: 2.3,
        },
        penetration_mm: 0.0,
        neck_mm: 0.0,
        shaft_mm: 1.1,
        base_mm: 5.0,
        base_thickness_mm: 0.25,
        join_cone_mm: 0.4,
        foot_tip: Some(ProfileTip {
            diameter_mm: tip,
            length_mm: 2.0,
        }),
    }
}

/// "Miniatures 20~65 mm", Damian's preset.
pub(crate) fn minis() -> Rules {
    // 0 extrasmall, 1 small, 2 medium, 3 large.
    let profiles = vec![j3d(0.18), j3d(0.24), j3d(0.30), j3d(0.40)];
    Rules {
        profiles,
        overhang_deg: 38.0,
        overhang: Some(ZoneRule {
            profile: 1,
            spacing_mm: 1.8,
            min_area_mm2: 0.8,
        }),
        stabilization: Some(ZoneRule {
            profile: 0,
            spacing_mm: 3.8,
            min_area_mm2: 4.0,
        }),
        island_bands: vec![
            IslandBand {
                min_area_mm2: 0.0,
                profile: 1,
                spacing_mm: 0.8,
            },
            IslandBand {
                min_area_mm2: 1.05,
                profile: 2,
                spacing_mm: 2.0,
            },
            IslandBand {
                min_area_mm2: 50.0,
                profile: 3,
                spacing_mm: 2.0,
            },
        ],
        reinforcement: vec![
            Reinforcement {
                min_volume_mm3: 0.1,
                height_mm: 1.5,
                profile: 1,
                spacing_mm: 1.0,
            },
            Reinforcement {
                min_volume_mm3: 10.0,
                height_mm: 1.5,
                profile: 2,
                spacing_mm: 1.8,
            },
            Reinforcement {
                min_volume_mm3: 95.0,
                height_mm: 1.5,
                profile: 3,
                spacing_mm: 2.5,
            },
        ],
        ignore_small_islands: None,
        grid_mm: Some(7.0),
        search_ground_mm: 30.0,
        plate_only: false,
        raft: Raft::default(),
        // "auto support", Damian's bracing.
        bracing: Some(crate::forces::Bracing {
            diameter_mm: 0.7,
            start_mm: 5.0,
            neighbours: 2,
            reach_mm: 14.0,
            lean_deg: 38.0,
            layer_mm: 0.05,
        }),
        layer_mm: 0.05,
        pixel_mm: 0.035,
    }
}

#[test]
fn a_box_s_sections_have_its_area() {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 5.0], [10.0, 4.0, 12.0]);
    let sections = crate::forces::sections(&p, &t, 1.0);
    for s in sections {
        assert!((s.area_mm2 - 40.0).abs() < 1e-9, "{s:?}");
        assert!((s.middle[0] - 5.0).abs() < 1e-9 && (s.middle[1] - 2.0).abs() < 1e-9);
    }
}

#[test]
fn a_floating_box_stands_on_its_supports() {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    // High enough off the plate for 2.0 mm-spaced tips to branch onto pillars
    // within the 38° overhang limit without stacking finer reinforcement bands.
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 10.0], [10.0, 10.0, 17.0]);
    let made = generate(&p, &t, None, &minis(), None, &[], &|| false);
    assert!(made.unplaced.is_empty(), "{:?}", made.unplaced);
    made.set.check().unwrap();
    assert!(made.set.supports.len() > 10);
    let pillars = made
        .set
        .supports
        .iter()
        .filter(|s| made.set.role(s.id) == Some(Role::Pillar))
        .count();
    assert!(pillars > 0, "tips hang from pillars");
    assert!(made.set.mesh().is_sliceable());
}

/// `SC_GEN_STL=<binary STL> [SC_GEN_SCALE=40.7] cargo test … -- --ignored --nocapture`.
#[test]
#[ignore]
fn generate_on_a_real_model() {
    let path = std::env::var("SC_GEN_STL").expect("SC_GEN_STL");
    let scale: f32 = std::env::var("SC_GEN_SCALE").map_or(1.0, |s| s.parse().unwrap());
    let (mut p, t) = crate::tests_surface::read_stl(&path, 0.0);
    for v in &mut p {
        *v = v.map(|c| c * scale);
        v[2] += 5.0;
    }
    let start = std::time::Instant::now();
    let made = generate(&p, &t, None, &minis(), None, &[], &|| false);
    let total = start.elapsed();
    let roles = |r| {
        made.set
            .supports
            .iter()
            .filter(|s| made.set.role(s.id) == Some(r))
            .count()
    };
    let why = |w| made.unplaced.iter().filter(|u| u.why == w).count();
    println!(
        "{} faces, {} islands, {} tips: {} pillars, {} trunks, {} branches, {} on the model; left out {} (blocked {}, low {}, no way {}); {total:?} {:?}",
        t.len(),
        made.islands.len(),
        made.candidates.len(),
        roles(Role::Pillar),
        roles(Role::Trunk),
        roles(Role::Branch),
        roles(Role::OnModel),
        made.unplaced.len(),
        why(Why::TipBlocked),
        why(Why::TooLow),
        why(Why::NoWay),
        made.timings,
    );
    let mut by: std::collections::BTreeMap<String, usize> = Default::default();
    for u in &made.unplaced {
        let origin = match u.contact.origin {
            crate::model::Origin::Island(_) => "island".to_owned(),
            o => format!("{o:?}"),
        };
        *by.entry(format!(
            "{origin} {:?} nz<-0.5:{}",
            u.why,
            u.contact.normal[2] < -0.5
        ))
        .or_default() += 1;
    }
    let mut kept: std::collections::BTreeMap<String, usize> = Default::default();
    for c in &made.candidates {
        let origin = match c.contact.origin {
            crate::model::Origin::Island(_) => "island".to_owned(),
            o => format!("{o:?}"),
        };
        *kept.entry(origin).or_default() += 1;
    }
    println!("candidates by zone {kept:?}");
    let leaning = made
        .islands
        .iter()
        .filter(|i| i.hanging.attached_below)
        .count();
    let mut heights: Vec<f64> = made
        .islands
        .iter()
        .filter(|i| !i.hanging.attached_below)
        .map(|i| i.hanging.rise_mm)
        .collect();
    heights.sort_by(f64::total_cmp);
    let vols: Vec<f64> = made
        .islands
        .iter()
        .filter(|i| !i.hanging.attached_below)
        .map(|i| i.hanging.volume_mm3)
        .collect();
    println!(
        "leaning {leaning}, not leaning {} heights p50 {:?} p90 {:?} vol>0.02 {}",
        heights.len(),
        heights.get(heights.len() / 2),
        heights.get(heights.len() * 9 / 10),
        vols.iter().filter(|v| **v > 0.02).count()
    );
    for limit in [0.0, 0.01, 0.02, 0.045, 0.1, 0.2, 0.5] {
        let n = made
            .islands
            .iter()
            .filter(|i| i.growth_area_mm2 >= limit)
            .count();
        let tall = made
            .islands
            .iter()
            .filter(|i| {
                i.growth_area_mm2 >= limit
                    && (i.hanging.attached_below || i.hanging.rise_mm >= 0.15)
            })
            .count();
        println!("islands grown >= {limit}: {n} ({tall} at least 3 layers tall)");
    }
    println!("left out by zone and why {by:?}");
    // What lies under the tips that found no way.
    let tree = bread_geometry::Tree::new(&p, &t);
    let mut under: std::collections::BTreeMap<&str, usize> = Default::default();
    for u in made.unplaced.iter().filter(|u| u.why == Why::NoWay) {
        let s = [u.contact.at[0], u.contact.at[1], u.contact.at[2] - 2.3];
        let hit = tree.first_hit(
            s,
            [0.0, 0.0, -1.0],
            0.0,
            1000.0,
            bread_geometry::Edges::Closed,
        );
        let model_near = (0..200).any(|i| {
            let z = s[2] - i as f64 * 0.25;
            z > 0.5 && tree.nearest([s[0], s[1], z], 0.75).is_some()
        });
        let k = match hit {
            None if model_near => "nothing below, but the model grazes the shaft",
            None => "nothing below (plate), other supports in the way",
            Some(h) if !h.front => "inside the model",
            Some(h) if h.t < 3.0 => "model below < 3 mm",
            Some(h) if h.t <= 30.0 => "model below 3-30 mm",
            Some(_) => "model below > 30 mm",
        };
        *under.entry(k).or_default() += 1;
    }
    println!("under the ones with no way: {under:?}");
    made.set.check().unwrap();
    let mesh_start = std::time::Instant::now();
    let mesh = made.set.mesh();
    println!(
        "mesh {} faces in {:?}, sliceable {}",
        mesh.faces.len(),
        mesh_start.elapsed(),
        mesh.is_sliceable()
    );
    println!("model faces {}, braces {}", t.len(), made.set.braces.len());
    let widened = made
        .set
        .supports
        .iter()
        .filter(|s| s.profile.shaft_mm > 1.11)
        .count();
    println!("widened {widened}");
    let sections = crate::forces::sections(&p, &t, 1.0);
    let biggest = sections.iter().map(|s| s.area_mm2).fold(0.0, f64::max);
    let mut patterned = made.set.clone();
    patterned.braces.clear();
    let tree = bread_geometry::Tree::new(&p, &t);
    crate::forces::pattern(
        &mut patterned,
        minis().bracing.as_ref().unwrap(),
        0.0,
        &|a, b, r| crate::route::clear_of_model(&tree, a, b, r),
    );
    let c = crate::forces::carried(&made.set, &sections);
    let (worst, over) = (c.worst(), c.overworked());
    let tips_widened = made
        .set
        .supports
        .iter()
        .filter(|s| {
            [0.18, 0.24, 0.30, 0.40]
                .iter()
                .all(|d| (s.profile.tip.diameter_mm - d).abs() > 1e-9)
        })
        .count();
    println!(
        "tips widened {tips_widened}; biggest section {biggest:.0} mm²; pattern {} braces,          kept {}; worst support works {worst:.2}, {over} past 1",
        patterned.braces.len(),
        made.set.braces.len()
    );
    if let Ok(out) = std::env::var("SC_GEN_OUT") {
        write_stl(&out, &p, &t, &mesh);
    }
}

/// The model and its supports as one binary STL, to look at.
fn write_stl(path: &str, p: &[[f32; 3]], t: &[[u32; 3]], mesh: &sc_mesh_core::IndexedMesh) {
    let mut tris: Vec<[[f32; 3]; 3]> = t.iter().map(|f| f.map(|i| p[i as usize])).collect();
    tris.extend(
        mesh.faces
            .iter()
            .map(|f| f.vertices.map(|i| mesh.vertices[usize::from(i)].coords())),
    );
    let mut out = vec![0u8; 80];
    out.extend((tris.len() as u32).to_le_bytes());
    for tri in tris {
        out.extend([0u8; 12]);
        for c in tri {
            for v in c {
                out.extend(v.to_le_bytes());
            }
        }
        out.extend([0u8; 2]);
    }
    std::fs::write(path, out).unwrap();
}

#[test]
fn a_face_buried_in_another_part_takes_no_stick() {
    // A block, a box standing in it (its bottom face 2 mm deep in the
    // block) and a small box inside the block under that face: the gap
    // under the buried face is solid, not a crevice.
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 0.0], [20.0, 20.0, 10.0]);
    crate::tests_surface::boxy(&mut p, &mut t, [5.0, 5.0, 8.0], [15.0, 15.0, 14.0]);
    crate::tests_surface::boxy(&mut p, &mut t, [8.0, 8.0, 2.0], [12.0, 12.0, 4.0]);
    let tree = bread_geometry::Tree::new(&p, &t);
    let rules = minis();
    let set = crate::model::SupportSet::default();
    let mut router = crate::route::Router::new(&tree, &rules, [0.0, 0.0, 20.0, 20.0], &set);
    let contact = crate::model::Contact {
        at: [10.0, 10.0, 8.0],
        normal: [0.0, 0.0, -1.0],
        origin: crate::model::Origin::Overhang,
    };
    let placed = router.place(&set, &contact, &rules.profiles[1], crate::route::Mode::Auto);
    assert!(placed.is_err(), "{placed:?}");
}

#[test]
fn a_tip_over_a_gap_too_short_for_cones_takes_a_plug() {
    // A block, and a box over it 0.3 mm up and as wide: the box's underside
    // has no room for a tip's cone and no way down past the block, so the
    // tip in its middle plugs the gap (#926).
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 0.0], [20.0, 20.0, 10.0]);
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 10.3], [20.0, 20.0, 14.0]);
    let tree = bread_geometry::Tree::new(&p, &t);
    let rules = minis();
    let set = crate::model::SupportSet::default();
    let mut router = crate::route::Router::new(&tree, &rules, [0.0, 0.0, 20.0, 20.0], &set);
    let contact = crate::model::Contact {
        at: [10.0, 10.0, 10.3],
        normal: [0.0, 0.0, -1.0],
        origin: crate::model::Origin::Hand,
    };
    let profile = rules.profiles[1];
    let plug = router
        .place(&set, &contact, &profile, crate::route::Mode::Auto)
        .expect("a plug");
    assert!(
        matches!(plug.end, crate::model::End::Model { .. }),
        "{plug:?}"
    );
    assert_eq!(plug.profile.shaft_mm, profile.tip.diameter_mm);
    let bottom = plug.path.last().unwrap()[2];
    assert!((bottom - 10.0).abs() < 1e-3, "{bottom}");
}
