/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Settings, presets, the run on a scene, saved documents and the readout.

use std::sync::Arc;

use sc_mesh_core::transform::{AffineTransform3D, Transform3D};
use sc_mesh_core::{IndexedMesh, IndexedTriangle, Vertex};
use sc_scene::{LeafPayload, NodeId, Scene};

use crate::model::{Contact, End, Origin, Support, SupportSet};
use crate::preset_data::*;
use crate::scene_run::*;
use crate::session::{
    Drawings, Geometry, ModelInput, PieceKind, Recipe, RestoreError, SUPPORT_DOCUMENT_VERSION,
    SupportSession, is_support_generator,
};
use crate::settings::*;
use crate::vec3::P3;

fn box_mesh(lo: [f32; 3], hi: [f32; 3]) -> IndexedMesh {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, lo, hi);
    IndexedMesh::new(
        None,
        p.into_iter().map(Vertex::new).collect(),
        t.into_iter()
            .map(IndexedTriangle::from_raw_indices)
            .collect(),
    )
}

fn moved(x: f64, y: f64) -> Transform3D {
    Transform3D::Affine(AffineTransform3D::from_translation([x, y, 0.0]))
}

fn leaf(scene: &mut Scene, mesh: Arc<IndexedMesh>, at: Transform3D) -> NodeId {
    let id = scene.add_leaf(None, at, LeafPayload::Mesh(mesh)).unwrap();
    scene.add_root(id).unwrap();
    id
}

/// A slab 10 × 10 × 2 mm floating 10 mm over the plate, at `x, y`.
fn slab_scene(x: f64, y: f64) -> (Scene, NodeId) {
    let mut scene = Scene::new();
    let mesh = Arc::new(box_mesh([-5.0, -5.0, 10.0], [5.0, 5.0, 12.0]));
    let id = leaf(&mut scene, mesh, moved(x, y));
    (scene, id)
}

fn run(scene: &Scene, request: SupportRequest) -> SupportOutcome {
    run_blocking(scene, request).unwrap()
}

#[test]
fn settings_saved_before_read_as_they_were() {
    let old = r#"{"bracing":false,"smoothShafts":true,"raft":"solid","raftThicknessMm":0.8,"raftWall":true}"#;
    let s: SupportSettings = serde_json::from_str(old).unwrap();
    assert!(!s.bracing);
    assert_eq!(s.raft, RaftMode::Solid);
    assert_eq!(s.raft_thickness_mm, 0.8);
    assert_eq!(s.zone_preset(), miniatures());
    // A solid raft stands its supports on a slab twice its thickness.
    assert_eq!(s.raft_top_mm(), Some(1.6));
    // The default goes and comes back.
    let d = SupportSettings::default();
    let back: SupportSettings = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
    assert_eq!(back, d);
}

#[test]
fn keys_no_field_reads_are_passed_over() {
    let old = r#"{"smoothShafts":true,"raftHolesMm":1.5,"raftPads":true,"raftTabs":true,
        "zones":{"bracing":{"diameterMm":0.7,"startMm":5.0,"chain":{"what":["the earlier panel"]}},
                 "rules":{"keepLongIslandBranches":true,"overhang":{"angleDeg":40.0}}}}"#;
    let s: SupportSettings = serde_json::from_str(old).unwrap();
    let written = serde_json::to_string(&s).unwrap();
    assert!(!written.contains("smoothShafts"));
    let p = s.preset.unwrap();
    assert_eq!(p.bracing.chain, StackedBracing::default());
    assert_eq!(p.rules.overhang.angle_deg, 40.0);
    // What a key leaves out of a rule takes the rule's own default.
    assert_eq!(
        p.rules.overhang.spacing_mm,
        OverhangRule::default().spacing_mm
    );
    // Keys the panel no longer has are read past and not written back.
    assert!(!written.contains("raftPads") && !written.contains("raftHolesMm"));
    assert!(!written.contains("keepLongIslandBranches"));
}

#[test]
fn miniatures_rules_are_its_preset() {
    let r = SupportSettings::default().rules(0.05, 0.035);
    assert_eq!(r.profiles.len(), 7);
    assert_eq!(r.overhang_deg, 38.0);
    let o = r.overhang.unwrap();
    assert_eq!(r.profiles[o.profile].tip.diameter_mm, 0.24);
    assert_eq!(o.spacing_mm, 1.8);
    assert_eq!(r.island_bands.len(), 3);
    assert_eq!(r.grid_mm, Some(7.0));
    assert_eq!(r.raft.kind, crate::model::RaftKind::Lines);
    let b = r.bracing.unwrap();
    assert_eq!(b.diameter_mm, 0.7);
    assert_eq!(b.reach_mm, 14.0);
}

#[test]
fn every_shipped_size_is_its_profile() {
    for s in shipped_sizes() {
        assert_eq!(size_of(&profile_of(&s), &s.id), s.clamped());
        assert_eq!(s.clamped(), s, "{}", s.id);
    }
    assert_eq!(smallest_size().id, "extrasmall");
}

#[test]
fn the_presets_that_ship_name_their_sizes_and_keep_their_bounds() {
    for p in [miniatures(), figures(), statues()] {
        let r = &p.rules;
        for size in r
            .first_layer
            .iter()
            .map(|b| &b.size)
            .chain(r.reinforcement.iter().map(|b| &b.size))
            .chain([&r.overhang.size, &r.stabilization.size])
        {
            assert!(r.size_index(size).is_some(), "{size}");
        }
        assert_eq!(p.clamped(), p);
        assert_eq!(p.auto_lift_mm, 5.0);
    }
    let (mut f, s) = (figures(), statues());
    assert_ne!(f, s);
    f.rules.overhang = s.rules.overhang.clone();
    assert_eq!(f, s, "Figures and Statues differ in their overhang alone");
    let ids: Vec<String> = shipped_sizes().into_iter().map(|s| s.id).collect();
    assert_eq!(
        ids,
        [
            "extrasmall",
            "small",
            "medium",
            "large",
            "light",
            "factory-medium",
            "heavy"
        ]
    );
    assert_eq!(bracing_presets().len(), 5);
}

#[test]
fn bounds_keep_a_size_inside_and_take_a_fallback_for_no_number() {
    let s = SupportSize {
        tip_diameter_mm: 0.0,
        tip_length_mm: f64::NAN,
        trunk_diameter_mm: 50.0,
        base_diameter_mm: 1.0,
        ..SupportSize::default()
    }
    .clamped();
    assert_eq!(s.tip_diameter_mm, 0.06);
    assert_eq!(s.tip_length_mm, 2.3);
    assert_eq!(s.trunk_diameter_mm, 10.0);
    assert_eq!(s.base_diameter_mm, 10.0, "never narrower than its shaft");
}

#[test]
fn the_lift_is_never_under_the_auto_lift() {
    assert_eq!(recommended_lift_mm(None), 5.0);
    assert_eq!(recommended_lift_mm(Some(2.0)), 5.0);
    assert_eq!(recommended_lift_mm(Some(8.0)), 8.0);
    assert_eq!(recommended_lift_mm(Some(f64::NAN)), 5.0);
    let s = SupportSettings {
        raft_thickness_mm: 0.8,
        ..SupportSettings::default()
    };
    assert_eq!(s.raft_layers(0.05), 16);
    let off = SupportSettings {
        raft: RaftMode::Off,
        ..SupportSettings::default()
    };
    assert_eq!(off.raft_top_mm(), None);
    assert_eq!(off.raft_layers(0.05), 0);
}

#[test]
fn legacy_names_and_generators_are_read() {
    assert!(is_support_mesh_name("Supports (earlier)"));
    assert!(is_support_mesh_name("Supports"));
    // An earlier document comes back whatever its generator was called; a
    // document of this version only from this engine.
    assert!(is_support_generator(
        "earlier",
        SUPPORT_DOCUMENT_VERSION - 1
    ));
    assert!(is_support_generator(
        "breadslicer",
        SUPPORT_DOCUMENT_VERSION
    ));
    assert!(!is_support_generator(
        "someone-else",
        SUPPORT_DOCUMENT_VERSION
    ));
    assert!(is_any_support_mesh_name("Raft"));
    assert!(is_any_support_mesh_name(IMPORTED_SUPPORTS_NAME));
    assert!(!is_any_support_mesh_name("Wolverine"));
}

#[test]
fn the_overhang_map_reads_as_the_engine() {
    assert!((crate::surface::down_facing_normal_z(38.0) + 38f64.to_radians().sin()).abs() < 1e-12);
    // A square facing down, turned `lean` degrees from a wall.
    let square = |lean: f64| {
        let (s, c) = lean.to_radians().sin_cos();
        // Its normal: (c, 0, -s); two vectors across it.
        let u = [0.0, 10.0, 0.0];
        let v = [s * 10.0, 0.0, c * 10.0];
        let p = |a: f64, b: f64| [0, 1, 2].map(|k| (20.0 + a * u[k] + b * v[k]) as f32);
        let positions = vec![p(0.0, 0.0), p(1.0, 0.0), p(1.0, 1.0), p(0.0, 1.0)];
        (positions, vec![[0u32, 1, 2], [0, 2, 3]])
    };
    for (lean, over) in [(90.0, true), (50.0, true), (30.0, false)] {
        let (p, t) = square(lean);
        let regions = crate::surface::down_facing_regions(&p, &t, 38.0);
        let normal = {
            let [a, b, c] = [p[0], p[1], p[2]].map(|q| q.map(f64::from));
            let (u, v) = (crate::vec3::sub(b, a), crate::vec3::sub(c, a));
            crate::vec3::cross(u, v)
        };
        // Wound to face down.
        let (p, t) = if normal[2] > 0.0 {
            (p, vec![[0u32, 2, 1], [0, 3, 2]])
        } else {
            (p, t)
        };
        let regions = if normal[2] > 0.0 {
            crate::surface::down_facing_regions(&p, &t, 38.0)
        } else {
            regions
        };
        assert_eq!(!regions.is_empty(), over, "a square {lean}° from a wall");
    }
}

#[test]
fn a_document_brings_its_supports_back_on_the_same_models_only() {
    let (mut scene, model) = slab_scene(30.0, 30.0);
    let out = run(&scene, SupportRequest::default());
    let session = &out.sets[0].session;
    assert!(!session.is_empty());
    let bytes = session.to_document().unwrap();
    let back = SupportSession::from_document(&scene, SUPPORT_DOCUMENT_VERSION, &bytes).unwrap();
    assert!(back.same_supports_as(session));
    assert!(back.fits_models_of(&scene));
    assert_eq!(
        SupportSession::from_document(&scene, 5, &bytes).unwrap_err(),
        RestoreError::NewerVersion(5)
    );
    assert_eq!(
        SupportSession::from_document(&scene, 3, &bytes).unwrap_err(),
        RestoreError::EarlierEngine
    );
    scene
        .set_local_transform(model, moved(30.0005, 30.0))
        .unwrap();
    assert!(SupportSession::from_document(&scene, SUPPORT_DOCUMENT_VERSION, &bytes).is_ok());
    scene
        .set_local_transform(model, moved(30.01, 30.0))
        .unwrap();
    assert_eq!(
        SupportSession::from_document(&scene, SUPPORT_DOCUMENT_VERSION, &bytes).unwrap_err(),
        RestoreError::ModelsChanged
    );
}

#[test]
fn copies_restored_together_share_one_drawing() {
    let mut scene = Scene::new();
    let mesh = Arc::new(box_mesh([-5.0, -5.0, 10.0], [5.0, 5.0, 12.0]));
    leaf(&mut scene, mesh.clone(), moved(30.0, 30.0));
    leaf(&mut scene, mesh, moved(80.0, 30.0));
    let out = run(&scene, SupportRequest::default());
    assert!(matches!(
        out.sets[1].drawing,
        SetDrawing::Copy { of: 0, .. }
    ));
    let empty = || {
        let mut m = IndexedMesh::new(None, Vec::new(), Vec::new());
        m.meta = Some(sc_mesh_core::MeshMetadata {
            role: Some(MeshRole::Supports),
            ..Default::default()
        });
        Arc::new(m)
    };
    let a = leaf(&mut scene, empty(), Transform3D::Identity);
    let b = leaf(&mut scene, empty(), moved(50.0, 0.0));
    let mut drawings = Drawings::default();
    for (set, l) in out.sets.iter().zip([a, b]) {
        let bytes = set.session.to_document().unwrap();
        SupportSession::restore_sets_sharing(
            &mut scene,
            l,
            Some(set.model),
            SUPPORT_DOCUMENT_VERSION,
            &bytes,
            &mut drawings,
        )
        .unwrap();
    }
    let (ma, mb) = (
        scene.leaf_mesh_arc(a).unwrap(),
        scene.leaf_mesh_arc(b).unwrap(),
    );
    assert!(Arc::ptr_eq(ma, mb));
}

#[test]
fn copies_share_the_supports_of_the_model_they_copy() {
    let mut scene = Scene::new();
    let mesh = Arc::new(box_mesh([-5.0, -5.0, 10.0], [5.0, 5.0, 12.0]));
    leaf(&mut scene, mesh.clone(), moved(30.0, 30.0));
    let turn = 37f64.to_radians();
    let turned = AffineTransform3D::from_translation([90.0, 40.0, 0.0])
        .compose(&AffineTransform3D::from_rotation_z(turn));
    leaf(&mut scene, mesh.clone(), Transform3D::Affine(turned));
    let scaled = AffineTransform3D::from_translation([30.0, 90.0, 0.0])
        .compose(&AffineTransform3D::from_uniform_scale(1.01));
    leaf(&mut scene, mesh, Transform3D::Affine(scaled));
    let out = run(&scene, SupportRequest::default());
    assert_eq!(out.sets.len(), 3);
    let SetDrawing::Copy { of, turn: t, shift } = out.sets[1].drawing else {
        panic!("the turned one is a copy: {:?}", out.sets[1].drawing);
    };
    assert_eq!(of, 0);
    assert!((t - 0.6458).abs() < 1e-4, "{t}");
    assert!(matches!(out.sets[2].drawing, SetDrawing::Own(_)));
    // The copy's supports are the source's, turned and moved.
    let motion = out.sets[1].drawing.copy_transform().unwrap();
    let paths = |s: &SupportSession| -> Vec<P3> {
        s.set()
            .supports
            .iter()
            .flat_map(|x| x.path.clone())
            .collect()
    };
    let (src, copy) = (paths(&out.sets[0].session), paths(&out.sets[1].session));
    assert_eq!(src.len(), copy.len());
    for (p, q) in src.iter().zip(&copy) {
        let v = motion
            .apply_to_vertex(Vertex::new(p.map(|x| x as f32)))
            .coords();
        assert!(
            (0..3).all(|k| (f64::from(v[k]) - q[k]).abs() < 1e-3),
            "{v:?} {q:?}"
        );
    }
    let _ = shift;
    let own = |s: &ModelSet| match &s.drawing {
        SetDrawing::Own(m) => m.faces().len(),
        _ => 0,
    };
    assert_eq!(out.triangles, own(&out.sets[0]) + own(&out.sets[2]));
    let placed: u64 = out.placed.iter().map(|(_, n)| n).sum();
    let all: usize = out
        .sets
        .iter()
        .map(|s| s.session.set().supports.len())
        .sum();
    assert_eq!(placed as usize, all);
}

#[test]
fn painted_kept_or_grouped_models_are_never_copies() {
    let mut scene = Scene::new();
    let mesh = Arc::new(box_mesh([-5.0, -5.0, 10.0], [5.0, 5.0, 12.0]));
    let a = leaf(&mut scene, mesh.clone(), moved(30.0, 30.0));
    let b = leaf(&mut scene, mesh, moved(80.0, 30.0));
    let painted: Arc<[bool]> = vec![true; 12].into();
    for request in [
        SupportRequest {
            detail: vec![(b, painted)],
            ..SupportRequest::default()
        },
        SupportRequest {
            together: vec![vec![a, b]],
            ..SupportRequest::default()
        },
    ] {
        let out = run(&scene, request);
        assert!(
            out.sets
                .iter()
                .all(|s| !matches!(s.drawing, SetDrawing::Copy { .. }))
        );
    }
}

#[test]
fn a_group_is_made_as_one_structure_on_one_raft() {
    let mut scene = Scene::new();
    let a = leaf(
        &mut scene,
        Arc::new(box_mesh([0.0, 0.0, 30.0], [10.0, 10.0, 32.0])),
        Transform3D::Identity,
    );
    let b = leaf(
        &mut scene,
        Arc::new(box_mesh([13.0, 0.0, 30.0], [23.0, 10.0, 32.0])),
        Transform3D::Identity,
    );
    let out = run(
        &scene,
        SupportRequest {
            together: vec![vec![a, b]],
            ..SupportRequest::default()
        },
    );
    assert_eq!(out.sets.len(), 2);
    assert!(out.sets.iter().all(|s| s.session.stands_on_one_raft()));
    let across = out
        .sets
        .iter()
        .flat_map(|s| &s.session.set().braces)
        .filter(|b| b.b_point.is_some())
        .count();
    assert!(across > 0, "the members are braced to each other");
}

#[test]
fn one_raft_for_all_is_drawn_under_the_sets_that_ask_for_it() {
    let mut scene = Scene::new();
    for x in [0.0, 30.0, 60.0] {
        leaf(
            &mut scene,
            Arc::new(box_mesh([0.0, 0.0, 10.0], [8.0, 8.0, 12.0])),
            moved(x, 0.0),
        );
    }
    let mut sessions: Vec<SupportSession> = run(&scene, SupportRequest::default())
        .sets
        .into_iter()
        .map(|s| s.session)
        .collect();
    let drawn_before: Vec<usize> = sessions
        .iter()
        .map(|s| s.mesh().unwrap().unwrap().faces().len())
        .collect();
    for s in &mut sessions[..2] {
        s.recipe.settings.one_raft = true;
    }
    let id = AffineTransform3D::identity();
    let all = |order: &[usize]| {
        let sets: Vec<(&SupportSession, AffineTransform3D)> =
            order.iter().map(|&i| (&sessions[i], id)).collect();
        plate_raft(&sets).unwrap()
    };
    let raft = all(&[0, 1, 2]);
    assert_eq!(raft.meta().as_ref().unwrap().role, Some(MeshRole::Raft));
    assert_eq!(
        raft.meta().as_ref().unwrap().name.as_deref(),
        Some(PLATE_RAFT_NAME)
    );
    assert_eq!(all(&[2, 1, 0]), raft, "the same raft whatever the order");
    // Under the first two alone.
    let max_x = raft
        .vertices()
        .iter()
        .map(|v| v.coords()[0])
        .fold(f32::MIN, f32::max);
    assert!(max_x < 55.0, "{max_x}");
    for (s, before) in sessions[..2].iter().zip(&drawn_before) {
        assert!(s.mesh().unwrap().unwrap().faces().len() < *before);
    }
}

#[test]
fn a_warm_up_changes_nothing_a_run_makes() {
    let mut scene = Scene::new();
    leaf(
        &mut scene,
        Arc::new(box_mesh([0.0, 0.0, 10.0], [8.0, 8.0, 12.0])),
        moved(20.0, 20.0),
    );
    let warm = start_warm_up(&scene, SupportRequest::default())
        .join()
        .unwrap();
    assert_eq!(warm.models, 1);
    let cold = run(&scene, SupportRequest::default());
    let hot = run(
        &scene,
        SupportRequest {
            warm: Some(warm.cache),
            ..SupportRequest::default()
        },
    );
    assert_eq!(cold.sets[0].session, hot.sets[0].session);
}

/// A slab as a model, for sets made by hand.
fn slab_model() -> ModelInput {
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 10.0], [30.0, 30.0, 12.0]);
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

fn session_of(set: SupportSet) -> SupportSession {
    SupportSession::new(
        vec![slab_model()],
        Recipe {
            layer_height_mm: 0.05,
            pixel_pitch_mm: None,
            settings: SupportSettings::default(),
        },
        set,
        None,
    )
}

#[test]
fn the_readout_names_each_support_by_what_holds_it() {
    let profile = profile_of(&shipped_sizes()[1]);
    let top = 0.5;
    let contact = |x: f64| Contact {
        at: [x, 5.0, 10.0],
        normal: [0.0, 0.0, -1.0],
        origin: Origin::Overhang,
    };
    let mut set = SupportSet::default();
    let mut add = |c: Option<Contact>, path: Vec<P3>, end: End| {
        set.add(Support {
            id: 0,
            contact: c,
            path,
            end,
            profile,
        })
    };
    let pillar = add(
        Some(contact(5.0)),
        vec![[5.0, 5.0, 7.7], [5.0, 5.0, top]],
        End::Plate,
    );
    add(
        Some(contact(5.0)),
        vec![[5.0, 5.0, 7.0]],
        End::Hung { from: pillar },
    );
    add(
        Some(contact(8.0)),
        vec![[8.0, 5.0, 7.7], [5.0, 5.0, 4.0]],
        End::Hung { from: pillar },
    );
    let up = End::Model {
        normal: [0.0, 0.0, 1.0],
    };
    add(
        Some(contact(12.0)),
        vec![[12.0, 5.0, 7.7], [12.0, 5.0, 5.0]],
        up,
    );
    add(
        Some(contact(15.0)),
        vec![[15.0, 5.0, 7.7], [15.0, 5.0, 1.0]],
        up,
    );
    let session = session_of(set);
    let pieces = session.pieces();
    let kinds: Vec<PieceKind> = pieces.iter().map(|p| p.kind).collect();
    assert_eq!(
        kinds,
        [
            PieceKind::OnPlate,
            PieceKind::OnSupport,
            PieceKind::OnSupport,
            PieceKind::OnModel,
            PieceKind::OnModel
        ]
    );
    let tip = pieces[0].contacts[0];
    assert!((tip.inserted_mm - 0.12 - profile.penetration_mm).abs() < 1e-12);
    assert_eq!(tip.ball, Some(tip.surface));
    assert_eq!(tip.named_at(), tip.surface);
    let foot = &pieces[4].contacts;
    assert_eq!(foot.len(), 2);
    assert_eq!(foot[1].surface, [15.0, 5.0, 1.0]);
    assert_eq!(session.feet_on_model().len(), 2);
}

#[test]
fn a_tip_hangs_only_on_a_link_that_prints_and_holds() {
    let rules = SupportSettings::default().rules(0.05, 0.035);
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 30.0], [40.0, 10.0, 32.0]);
    let tree = bread_geometry::Tree::new(&p, &t);
    let mut set = SupportSet {
        raft: rules.raft,
        ..SupportSet::default()
    };
    let profile = rules.profiles[1];
    let top = set.raft.top_mm();
    set.add(Support {
        id: 0,
        contact: Some(Contact {
            at: [5.0, 5.0, 30.0],
            normal: [0.0, 0.0, -1.0],
            origin: Origin::Overhang,
        }),
        path: vec![[5.0, 5.0, 27.7], [5.0, 5.0, top]],
        end: End::Plate,
        profile,
    });
    let mut router = crate::route::Router::new(&tree, &rules, [0.0, 0.0, 40.0, 10.0], &set);
    let at = |x: f64| Contact {
        at: [x, 5.0, 30.0],
        normal: [0.0, 0.0, -1.0],
        origin: Origin::Overhang,
    };
    let near = router
        .place(&set, &at(10.0), &profile, crate::route::Mode::Auto)
        .unwrap();
    if let End::Hung { .. } = near.end {
        let (s, j) = (near.path[0], *near.path.last().unwrap());
        let side = (s[0] - j[0]).hypot(s[1] - j[1]);
        let lean = side.atan2(s[2] - j[2]).to_degrees();
        assert!(lean <= rules.overhang_deg + 1e-6, "{lean}");
    }
    let far = router
        .place(&set, &at(30.0), &profile, crate::route::Mode::Auto)
        .unwrap();
    assert!(!matches!(far.end, End::Hung { .. }), "{far:?}");
    // The reach of a Miniatures overhang tip on a 1.1 mm shaft, 30 mm up:
    // its strength sideways, and never longer than its own trunk.
    let reach = crate::route::hang_reach(&profile, 1.8, 30.0);
    assert!((15.0..25.0).contains(&reach.sideways_mm), "{reach:?}");
    assert!((reach.length_mm - 30.0).abs() < 1e-9, "{reach:?}");
    // A link hung high on a pillar alone is stiffer than a trunk of the
    // whole height; one as long as the trunk is not, nor one on a pillar
    // that ten other tips pull on.
    let d = profile.shaft_mm;
    let own = crate::route::compliance(30.0, d);
    let pillar_at = |z: f64| crate::route::compliance(z, d);
    assert!(crate::route::link_holds(8.0, d, pillar_at(22.0), own));
    assert!(!crate::route::link_holds(30.0, d, pillar_at(5.0), own));
    assert!(!crate::route::link_holds(
        8.0,
        d,
        11.0 * pillar_at(22.0),
        own
    ));
}

#[test]
fn braces_print_on_their_own_and_keep_the_shafts_short_of_buckling() {
    let profile = profile_of(&shipped_sizes()[1]);
    let mut set = SupportSet::default();
    let top = set.raft.top_mm();
    for x in [0.0, 6.0] {
        set.add(Support {
            id: 0,
            contact: Some(Contact {
                at: [x, 0.0, 33.0],
                normal: [0.0, 0.0, -1.0],
                origin: Origin::Overhang,
            }),
            path: vec![[x, 0.0, 30.7], [x, 0.0, top]],
            end: End::Plate,
            profile,
        });
    }
    let bracing = crate::forces::Bracing {
        diameter_mm: 0.7,
        start_mm: 5.0,
        neighbours: 2,
        reach_mm: 14.0,
        lean_deg: 38.0,
        layer_mm: 0.05,
    };
    // A layer of 30 mm² peeling off the two.
    let peel = crate::forces::PEEL_N_PER_MM2 * 30.0;
    let mut braced = set.clone();
    crate::forces::pattern(&mut braced, &bracing, peel, &|_, _, _| true);
    assert!(!braced.braces.is_empty());
    let run = crate::forces::longest_run_mm(profile.shaft_mm, peel / 2.0).min(
        crate::forces::sway_run_mm(profile.shaft_mm, peel / 2.0, bracing.layer_mm),
    );
    // A Miniatures pillar carrying 0.06 N sways a layer about 16 mm up.
    let sway = crate::forces::sway_run_mm(1.1, 0.06, 0.05);
    assert!((14.0..18.0).contains(&sway), "{sway}");
    // From the top of each base and its cone up to where the shafts bend.
    let base = top + profile.base_thickness_mm + profile.join_cone_mm;
    let mut heights: Vec<Vec<f64>> = vec![vec![base, 30.7]; 2];
    for b in &braced.braces {
        let (p, q) = braced.brace_ends(b).unwrap();
        let side = (p[0] - q[0]).hypot(p[1] - q[1]);
        let rise = (q[2] - p[2]).abs();
        assert!(rise > 0.0, "no brace lies flat");
        assert!(side.atan2(rise).to_degrees() <= 38.0 + 1e-9);
        for e in [p, q] {
            heights[usize::from(e[0] > 3.0)].push(e[2]);
        }
    }
    for h in &mut heights {
        h.sort_by(f64::total_cmp);
        assert!(
            h.windows(2).all(|w| w[1] - w[0] <= run + 1e-9),
            "{h:?} {run}"
        );
    }
    let sections = vec![crate::forces::Section {
        z: 31.0,
        area_mm2: 30.0,
        middle: [3.0, 0.0],
    }];
    assert!(
        crate::forces::carried(&braced, &sections).overworked()
            <= crate::forces::carried(&set, &sections).overworked()
    );
}

#[test]
fn an_empty_session_stands_on_its_raft_and_names_no_one_else() {
    let (scene, model) = slab_scene(30.0, 30.0);
    let request = SupportRequest::default();
    let s = empty_session(&scene, model, &request).unwrap().unwrap();
    assert!(s.is_empty());
    assert_eq!(s.set().raft, request.settings.raft_model());
    let mut other_scene = Scene::new();
    let other = other_scene.allocate_unbound_node_id();
    let other = if other == model {
        other_scene.allocate_unbound_node_id()
    } else {
        other
    };
    assert!(empty_session(&scene, other, &request).unwrap().is_none());
    assert!(request.added_tip_diameter_mm() > 0.2);
}

#[test]
fn every_set_is_drawn_once_after_its_neighbours_and_the_scan() {
    let mut scene = Scene::new();
    let mesh = Arc::new(box_mesh([-5.0, -5.0, 10.0], [5.0, 5.0, 12.0]));
    leaf(&mut scene, mesh.clone(), moved(30.0, 30.0));
    let turn = AffineTransform3D::from_translation([60.0, 30.0, 0.0])
        .compose(&AffineTransform3D::from_rotation_z(0.5));
    leaf(&mut scene, mesh.clone(), Transform3D::Affine(turn));
    let scaled = AffineTransform3D::from_translation([30.0, 60.0, 0.0])
        .compose(&AffineTransform3D::from_uniform_scale(1.01));
    leaf(&mut scene, mesh, Transform3D::Affine(scaled));
    let models = scene_model_leaves(&scene, None).unwrap();
    let scanned = std::sync::atomic::AtomicBool::new(false);
    let scan = |sets: &mut [ModelSet]| -> Option<(crate::print_scan::ScanReport, Vec<bool>)> {
        // Nothing is drawn before the scan: a copy only points at its source.
        assert!(
            sets.iter()
                .all(|s| matches!(s.drawing, SetDrawing::Nothing | SetDrawing::Copy { .. })),
            "drawn before the scan"
        );
        scanned.store(true, std::sync::atomic::Ordering::SeqCst);
        Some((Default::default(), vec![false; sets.len()]))
    };
    let out = run_models(
        models,
        &SupportRequest::default(),
        &|| false,
        &|_, _| {},
        Some(&scan as &Scan),
    )
    .unwrap();
    assert!(scanned.into_inner());
    assert!(matches!(out.sets[0].drawing, SetDrawing::Own(_)));
    assert!(matches!(
        out.sets[1].drawing,
        SetDrawing::Copy { of: 0, .. }
    ));
    assert!(matches!(out.sets[2].drawing, SetDrawing::Own(_)));
    let own: usize = out
        .sets
        .iter()
        .map(|s| match &s.drawing {
            SetDrawing::Own(m) => m.faces().len(),
            _ => 0,
        })
        .sum();
    assert_eq!(out.triangles, own);
    assert!(out.timings.entries.iter().any(|e| e.label == "stage:draw"));
}
