/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The session: made on a slab, edited by hand.

use std::sync::Arc;

use crate::model::SupportSet;
use crate::session::{AddOptions, Geometry, ModelInput, Recipe, SupportSession};
use crate::settings::SupportSettings;

/// A slab from `lo` to `hi` as a model.
fn slab(lo: [f32; 3], hi: [f32; 3]) -> ModelInput {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, lo, hi);
    ModelInput {
        id: "slab".to_owned(),
        geometry: Arc::new(Geometry {
            positions: p,
            triangles: t,
        }),
        turn: 0.0,
        offset: [0.0; 3],
    }
}

fn empty(model: ModelInput) -> SupportSession {
    let options = SupportSettings::default();
    let raft = options.raft_model();
    SupportSession::new(
        vec![model],
        Recipe {
            layer_height_mm: 0.05,
            pixel_pitch_mm: Some([0.035, 0.035]),
            settings: options,
        },
        SupportSet {
            raft,
            ..SupportSet::default()
        },
        None,
    )
}

#[test]
fn a_click_on_an_underside_adds_a_support_that_holds_it() {
    let mut session = empty(slab([10.0, 20.0, 9.0], [30.0, 30.0, 10.0]));
    session
        .add_at([20.3, 25.2, 9.0], &AddOptions::default())
        .expect("a support");
    let s = &session.set().supports[0];
    assert!((s.contact.unwrap().at[2] - 9.0).abs() < 1e-6, "{s:?}");
    assert!(session.hand_edited());
    // A second one next to it hangs from it, or stands on its own.
    session
        .add_at([22.0, 25.2, 9.0], &AddOptions::default())
        .expect("another");
    assert_eq!(session.set().supports.len(), 2);
}

#[test]
fn a_click_among_supports_of_a_run_adds_one() {
    let model = slab([10.0, 20.0, 9.0], [30.0, 30.0, 11.0]);
    let mut options = SupportSettings {
        raft: crate::settings::RaftMode::Solid,
        ..SupportSettings::default()
    };
    if let Some(z) = options.preset.as_mut() {
        z.grid_mm = None;
    }
    let recipe = Recipe {
        layer_height_mm: 0.05,
        pixel_pitch_mm: Some([0.035, 0.035]),
        settings: options,
    };
    let positions = model.world_positions();
    let made = crate::generate::generate(
        &positions,
        &model.geometry.triangles,
        None,
        &recipe.rules(),
        None,
        &[],
        &|| false,
    );
    let mut session = SupportSession::new(vec![model], recipe, made.set, Some(made.tree));
    let before = session.set().supports.len();
    let mut refused = Vec::new();
    for x in 0..20 {
        let p = [10.5 + x as f64, 25.2, 9.0];
        if let Err(e) = session.add_at(p, &AddOptions::default()) {
            refused.push((p, e));
        }
    }
    assert!(refused.len() < 5, "{before} supports; refused {refused:?}");
}

#[test]
fn a_tip_near_the_plate_takes_a_shorter_cone() {
    // A cube of 0.6 mm floating 4.3 mm over the plate: a whole tip would end
    // under its base.
    let mut session = empty(slab([3.0, 0.0, 2.3], [3.6, 0.6, 2.9]));
    session
        .add_at([3.3, 0.3, 2.3], &AddOptions::default())
        .expect("a support");
    let s = &session.set().supports[0];
    assert!(s.profile.tip.length_mm < 2.3, "{s:?}");
    assert!(session.set().check().is_ok());
}

#[test]
fn the_frame_finds_every_tip_by_where_the_review_names_it() {
    use bread_structure::{BodyLoad, CheckOptions, Material, check_layer};
    let model = slab([0.0, 0.0, 25.0], [30.0, 30.0, 28.0]);
    let recipe = Recipe {
        layer_height_mm: 0.05,
        pixel_pitch_mm: None,
        settings: SupportSettings::default(),
    };
    let positions = model.world_positions();
    let made = crate::generate::generate(
        &positions,
        &model.geometry.triangles,
        None,
        &recipe.rules(),
        None,
        &[],
        &|| false,
    );
    let session = SupportSession::new(vec![model], recipe, made.set, Some(made.tree));
    let tips: Vec<[f64; 3]> = session
        .pieces()
        .into_iter()
        .flat_map(|p| p.contacts)
        .map(|c| c.named_at())
        // The tips the layer reaches: the ones round the slab's flank stand
        // over it.
        .filter(|t| t[2] <= 25.5)
        .collect();
    let graph = session.support_graph();
    let check = check_layer(
        std::slice::from_ref(&graph),
        25.0,
        &[BodyLoad {
            force_n: 5.0,
            at: [15.0, 15.0, 25.0],
            held: false,
            tips: tips.clone(),
            feet: Vec::new(),
        }],
        &CheckOptions {
            material: Material::GREEN_RESIN,
            strength_mpa: 8.0,
            lateral_share: 0.05,
            directions: 8,
        },
    )
    .unwrap();
    assert_eq!(check.tips_missed, 0);
    assert_eq!(check.tips_found, tips.len());
    assert_eq!(check.bodies_unheld, 0);
}

#[test]
#[ignore = "prints what a slab gets"]
fn slab_trunks() {
    let model = slab([10.0, 20.0, 9.0], [30.0, 30.0, 11.0]);
    let mut options = SupportSettings {
        raft: crate::settings::RaftMode::Solid,
        ..SupportSettings::default()
    };
    if let Some(z) = options.preset.as_mut() {
        z.grid_mm = None;
    }
    let recipe = Recipe {
        layer_height_mm: 0.05,
        pixel_pitch_mm: Some([0.035, 0.035]),
        settings: options,
    };
    let positions = model.world_positions();
    let made = crate::generate::generate(
        &positions,
        &model.geometry.triangles,
        None,
        &recipe.rules(),
        None,
        &[],
        &|| false,
    );
    let feet: Vec<[f64; 3]> = made
        .set
        .supports
        .iter()
        .filter(|s| s.end == crate::model::End::Plate)
        .map(|s| *s.path.last().unwrap())
        .collect();
    println!(
        "{} supports, {} on the plate, {} braces",
        made.set.supports.len(),
        feet.len(),
        made.set.braces.len()
    );
    for f in &feet {
        println!("  {:.2} {:.2}", f[0], f[1]);
    }
}

#[test]
#[ignore = "prints why braces between a slab's trunks go or not"]
fn slab_braces() {
    let model = slab([10.0, 20.0, 25.0], [30.0, 30.0, 27.0]);
    let mut options = SupportSettings {
        raft: crate::settings::RaftMode::Solid,
        ..SupportSettings::default()
    };
    if let Some(z) = options.preset.as_mut() {
        z.grid_mm = None;
        z.bracing = crate::preset_data::bracing_presets()
            .into_iter()
            .find(|(n, _)| *n == "default")
            .unwrap()
            .1;
    }
    let recipe = Recipe {
        layer_height_mm: 0.05,
        pixel_pitch_mm: Some([0.035, 0.035]),
        settings: options,
    };
    let positions = model.world_positions();
    let made = crate::generate::generate(
        &positions,
        &model.geometry.triangles,
        None,
        &recipe.rules(),
        None,
        &[],
        &|| false,
    );
    let session = SupportSession::new(vec![model], recipe, made.set, Some(made.tree));
    let trunks: Vec<_> = session
        .set()
        .supports
        .iter()
        .filter(|s| s.end == crate::model::End::Plate)
        .collect();
    println!(
        "{} trunks, {} braces",
        trunks.len(),
        session.set().braces.len()
    );
    let at = |s: &crate::model::Support, z: f64| {
        let total = s.path_length();
        let mut t = 0.0;
        while t <= total {
            let p = s.point_at(t);
            if (p[2] - z).abs() < 0.05 {
                return Some(p);
            }
            t += 0.02;
        }
        None
    };
    for a in &trunks {
        for b in &trunks {
            let (p, q) = (a.path.last().unwrap(), b.path.last().unwrap());
            let d = (p[0] - q[0]).hypot(p[1] - q[1]);
            if a.id == b.id || !(3.0..=14.0).contains(&d) {
                continue;
            }
            let (Some(f), Some(t)) = (at(a, 2.0), at(b, 2.0)) else {
                println!("{} {} no point at 2", a.id, b.id);
                continue;
            };
            let end = session.brace_end_near(f);
            let r = end
                .as_ref()
                .map(|e| session.preview_brace(e, t).map(|(p, _)| (p.valid, p.brace)));
            println!(
                "{} {} d {d:.1}: end {:?} -> {:?}",
                a.id,
                b.id,
                end.map(|e| e.shaft),
                r
            );
        }
    }
}

#[test]
fn a_set_moved_in_the_plane_draws_the_same_shifted() {
    let model = slab([10.0, 20.0, 9.0], [30.0, 30.0, 11.0]);
    let recipe = Recipe {
        layer_height_mm: 0.05,
        pixel_pitch_mm: Some([0.035, 0.035]),
        settings: SupportSettings::default(),
    };
    let positions = model.world_positions();
    let made = crate::generate::generate(
        &positions,
        &model.geometry.triangles,
        None,
        &recipe.rules(),
        None,
        &[],
        &|| false,
    );
    let session = SupportSession::new(vec![model], recipe, made.set, Some(made.tree));
    let moved = session.moved_in_plane(0, [37.0, 5.0]);
    let a = session.mesh().unwrap().unwrap();
    let b = moved.mesh().unwrap().unwrap();
    assert_eq!(a.faces().len(), b.faces().len());
    let worst = a
        .vertices()
        .iter()
        .zip(b.vertices())
        .map(|(p, q)| {
            let (p, q) = (p.coords(), q.coords());
            ((q[0] - p[0] - 37.0).abs())
                .max((q[1] - p[1] - 5.0).abs())
                .max((q[2] - p[2]).abs())
        })
        .fold(0.0f32, f32::max);
    assert!(worst < 1e-3, "{worst}");
}
