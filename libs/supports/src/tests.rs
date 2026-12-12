/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A cube 20 mm across, its underside 5 mm over the plate, held by supports
//! put by hand: a pillar, a trunk, a branch hung from the pillar, a support
//! standing on the model, and a brace.

use sc_mesh_core::IndexedMesh;

use crate::model::*;
use crate::raft::{Root, triangulation_edges};
use crate::shapes::{Builder, SIDES};
use crate::vec3::P3;

fn small() -> Profile {
    Profile {
        tip: ProfileTip {
            diameter_mm: 0.24,
            length_mm: 2.3,
        },
        penetration_mm: 0.0,
        neck_mm: 0.0,
        shaft_mm: 1.1,
        base_mm: 1.7,
        base_thickness_mm: 0.25,
        join_cone_mm: 0.4,
        foot_tip: None,
    }
}

const DOWN: P3 = [0.0, 0.0, -1.0];

fn under(x: f64, y: f64) -> Contact {
    Contact {
        at: [x, y, 5.0],
        normal: DOWN,
        origin: Origin::Overhang,
    }
}

fn support(contact: Contact, path: Vec<P3>, end: End) -> Support {
    Support {
        id: 0,
        contact: Some(contact),
        path,
        end,
        profile: small(),
    }
}

/// The set the tests share, and its pillar's and trunk's ids.
fn cube_set() -> (SupportSet, u32, u32) {
    let mut set = SupportSet::default();
    let top = set.raft.top_mm();
    let pillar = set.add(support(
        under(-5.0, -5.0),
        vec![[-5.0, -5.0, 2.7], [-5.0, -5.0, top]],
        End::Plate,
    ));
    let trunk = set.add(support(
        under(5.0, 5.0),
        vec![[5.0, 5.0, 2.7], [5.0, 5.0, top]],
        End::Plate,
    ));
    // 45° down to the pillar's axis.
    set.add(support(
        under(-4.0, -5.0),
        vec![[-4.0, -5.0, 2.7], [-5.0, -5.0, 1.7]],
        End::Hung { from: pillar },
    ));
    set.add(support(
        under(2.0, -5.0),
        vec![[2.0, -5.0, 2.7], [2.0, -5.0, 1.0]],
        End::Model {
            normal: [0.0, 0.0, 1.0],
        },
    ));
    set.add_brace(Brace {
        id: 0,
        a: pillar,
        a_at: 1.0,
        b: trunk,
        b_at: 1.0,
        diameter_mm: 0.7,
        b_point: None,
    });
    (set, pillar, trunk)
}

/// The volume a mesh encloses, positive when its faces are wound outward.
fn volume(mesh: &IndexedMesh) -> f64 {
    let v = |i: u32| mesh.vertices[i as usize].coords().map(f64::from);
    mesh.faces
        .iter()
        .map(|f| {
            let [a, b, c] = f.vertices.map(|i| v(u32::from(i)));
            (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                + a[2] * (b[0] * c[1] - b[1] * c[0]))
                / 6.0
        })
        .sum()
}

fn mesh_of(b: Builder) -> IndexedMesh {
    IndexedMesh::new(None, b.vertices, b.faces)
}

#[test]
fn a_rod_is_closed_wound_outward_and_as_big_as_its_polygon() {
    let mut b = Builder::default();
    b.rod([1.0, 2.0, 3.0], [4.0, 6.0, 3.0], 0.5);
    let mesh = mesh_of(b);
    assert!(mesh.is_sliceable());
    let n = SIDES as f64;
    let polygon = 0.5 * n * 0.25 * (std::f64::consts::TAU / n).sin();
    assert!(
        (volume(&mesh) - polygon * 5.0).abs() < 1e-4,
        "{}",
        volume(&mesh)
    );
}

#[test]
fn a_ball_and_a_slab_are_closed_and_wound_outward() {
    let mut b = Builder::default();
    b.ball([0.0, 0.0, 0.0], 1.0);
    let ball = mesh_of(b);
    assert!(ball.is_sliceable());
    let v = volume(&ball);
    assert!(v > 3.0 && v < 4.19, "{v}");

    let mut b = Builder::default();
    let square = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
    let hole = vec![[3.0, 3.0], [3.0, 7.0], [7.0, 7.0], [7.0, 3.0]];
    b.slab(&square, &[hole], 0.0, 0.5);
    let slab = mesh_of(b);
    assert!(slab.is_sliceable());
    assert!((volume(&slab) - (100.0 - 16.0) * 0.5).abs() < 1e-6);
}

#[test]
fn each_support_s_role_is_read_from_its_path() {
    let (set, pillar, trunk) = cube_set();
    set.check().unwrap();
    assert_eq!(set.role(pillar), Some(Role::Pillar));
    assert_eq!(set.role(trunk), Some(Role::Trunk));
    assert_eq!(set.role(2), Some(Role::Branch));
    assert_eq!(set.role(3), Some(Role::OnModel));
    assert_eq!(set.carried_by(pillar), vec![2]);
}

#[test]
fn the_set_slices_as_it_is_and_its_tips_sink_their_radius() {
    let (set, ..) = cube_set();
    let mesh = set.mesh();
    assert!(mesh.is_sliceable(), "every piece closed");
    assert!(volume(&mesh) > 0.0);
    let zs: Vec<f64> = mesh
        .vertices
        .iter()
        .map(|v| f64::from(v.coords()[2]))
        .collect();
    let top = zs.iter().cloned().fold(f64::MIN, f64::max);
    let bottom = zs.iter().cloned().fold(f64::MAX, f64::min);
    // The ball of a 0.24 mm tip is centred on the underside at 5 mm.
    assert!((top - 5.12).abs() < 1e-4, "{top}");
    assert!(bottom.abs() < 1e-6, "the raft lies on the plate: {bottom}");
}

#[test]
fn a_lines_raft_joins_its_bases_by_their_triangulation() {
    // A square and its centre: the 4 sides and the 4 spokes, no diagonal
    // across the middle.
    let points = [
        [0.0, 0.0],
        [10.0, 0.0],
        [10.0, 10.0],
        [0.0, 10.0],
        [5.0, 5.0],
    ];
    assert_eq!(
        triangulation_edges(&points),
        vec![
            (0, 1),
            (0, 3),
            (0, 4),
            (1, 2),
            (1, 4),
            (2, 3),
            (2, 4),
            (3, 4)
        ]
    );
    // A 7 mm grid of 3 by 3: 12 sides and one diagonal in each of 4 cells.
    let grid: Vec<[f64; 2]> = (0..9)
        .map(|k| [7.0 * (k % 3) as f64, 7.0 * (k / 3) as f64])
        .collect();
    let edges = triangulation_edges(&grid);
    assert_eq!(edges.len(), 16, "{edges:?}");
    let long = edges
        .iter()
        .filter(|&&(a, b)| (grid[a][0] - grid[b][0]).hypot(grid[a][1] - grid[b][1]) > 7.5)
        .count();
    assert_eq!(long, 4);
    // In a line, the chain along it; on one spot, nothing.
    assert_eq!(
        triangulation_edges(&[[0.0, 0.0], [8.0, 0.0], [4.0, 0.0]]),
        vec![(0, 2), (1, 2)]
    );
    assert!(triangulation_edges(&[[1.0, 1.0], [1.0, 1.0]]).is_empty());
}

#[test]
fn a_lines_raft_is_pads_and_beams_its_height() {
    let roots: Vec<Root> = [[0.0, 0.0], [7.0, 0.0], [0.0, 7.0]]
        .map(|at| Root { at, radius: 1.0 })
        .to_vec();
    let mesh = mesh_of(crate::raft::raft(&Raft::default(), &roots));
    assert!(mesh.is_sliceable());
    let points: Vec<[f64; 3]> = mesh
        .vertices
        .iter()
        .map(|v| v.coords().map(f64::from))
        .collect();
    assert!(
        points
            .iter()
            .all(|p| p[2].abs() < 1e-6 || (p[2] - 0.5).abs() < 1e-6)
    );
    // A pad reaches its radius; a beam is a shaft wide.
    let pad = points
        .iter()
        .filter(|p| p[0] < -0.1 && p[1].abs() < 1.5)
        .map(|p| p[0].hypot(p[1]))
        .fold(0.0, f64::max);
    assert!((pad - 1.0).abs() < 1e-4, "{pad}");
    let beam = points
        .iter()
        .filter(|p| p[0] > 1.5 && p[0] < 6.0 && p[1].abs() < 1.0)
        .map(|p| p[1].abs())
        .fold(0.0, f64::max);
    assert!(beam <= 0.55 + 1e-4, "{beam}");
}

#[test]
fn a_solid_raft_s_rim_leans_out_over_the_plate() {
    let roots: Vec<Root> = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [5.0, 4.0]]
        .map(|at| Root { at, radius: 1.0 })
        .to_vec();
    let raft = Raft {
        kind: RaftKind::Solid,
        thickness_mm: 0.5,
        margin_mm: 0.0,
        line_width_mm: 1.1,
    };
    let mesh = mesh_of(crate::raft::raft(&raft, &roots));
    assert!(mesh.is_sliceable(), "one closed solid");
    assert!(volume(&mesh) > 0.0, "wound outward");
    let points: Vec<[f64; 3]> = mesh
        .vertices
        .iter()
        .map(|v| v.coords().map(f64::from))
        .collect();
    // Out from the corner at (0, 0): on the plate and on the slab's top the
    // raft reaches 1 mm, at the rim's top 2 and 3 mm (both faces lean out).
    let reach = |z: f64| {
        let mut d: Vec<f64> = points
            .iter()
            .filter(|p| (p[2] - z).abs() < 1e-4 && p[0] < -0.01 && p[1] < -0.01)
            .map(|p| p[0].hypot(p[1]))
            .collect();
        d.sort_by(f64::total_cmp);
        d.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
        d
    };
    let near = |d: Vec<f64>, want: &[f64]| {
        d.len() == want.len() && d.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-3)
    };
    assert!(near(reach(0.0), &[1.0]), "{:?}", reach(0.0));
    assert!(near(reach(1.0), &[1.0]), "{:?}", reach(1.0));
    assert!(near(reach(2.0), &[2.0, 3.0]), "{:?}", reach(2.0));
}

/// The solid raft under a 20 mm square of roots, radius 1, slab 1 mm, with
/// `extra` roots inside, and its points.
fn square_solid_raft(extra: &[[f64; 2]]) -> (IndexedMesh, Vec<[f64; 3]>) {
    let mut at = vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]];
    at.extend_from_slice(extra);
    let roots: Vec<Root> = at.into_iter().map(|at| Root { at, radius: 1.0 }).collect();
    let raft = Raft {
        kind: RaftKind::Solid,
        thickness_mm: 0.5,
        margin_mm: 0.0,
        line_width_mm: 1.1,
    };
    let mesh = mesh_of(crate::raft::raft(&raft, &roots));
    let points = mesh
        .vertices
        .iter()
        .map(|v| v.coords().map(f64::from))
        .collect();
    (mesh, points)
}

/// Along the front edge (y = -1, x from 0 to `length`), where the solid
/// raft's cut chamfers the slab: the x of each point on the plate 0.5 mm in.
fn front_cut(points: &[[f64; 3]], length: f64) -> Vec<f64> {
    let mut x: Vec<f64> = points
        .iter()
        .filter(|p| p[2].abs() < 1e-4 && (p[1] + 0.5).abs() < 1e-4 && p[0] > 0.0 && p[0] < length)
        .map(|p| p[0])
        .collect();
    x.sort_by(f64::total_cmp);
    x.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
    x
}

#[test]
fn a_solid_raft_s_straight_edges_are_cut_for_a_scraper() {
    let (mesh, points) = square_solid_raft(&[]);
    assert!(mesh.is_sliceable(), "one closed solid");
    assert!(volume(&mesh) > 0.0, "wound outward");
    // A 3 mm cut in the middle of the front edge: on the plate the chamfer
    // starts 0.5 mm in, at the slab's top 2 mm in.
    let near = |p: [f64; 3]| {
        points
            .iter()
            .any(|q| (0..3).all(|k| (q[k] - p[k]).abs() < 1e-4))
    };
    for x in [8.5, 11.5] {
        assert!(near([x, -0.5, 0.0]), "chamfer foot at {x}");
        assert!(near([x, 1.0, 1.0]), "chamfer top at {x}");
    }
    assert_eq!(front_cut(&points, 20.0), vec![8.5, 11.5]);
    // Inside the cut nothing rises above the slab: no point of the rim.
    assert!(
        !points
            .iter()
            .any(|p| p[0] > 8.5 + 1e-4 && p[0] < 11.5 - 1e-4 && p[1] < 0.0 && p[2] > 1e-4)
    );
    // Edges too short for a cut stay whole.
    let whole = {
        let roots: Vec<Root> = [[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0]]
            .map(|at| Root { at, radius: 1.0 })
            .to_vec();
        let raft = Raft {
            kind: RaftKind::Solid,
            thickness_mm: 0.5,
            margin_mm: 0.0,
            line_width_mm: 1.1,
        };
        mesh_of(crate::raft::raft(&raft, &roots))
    };
    assert!(whole.is_sliceable(), "one closed solid");
    let whole_points: Vec<[f64; 3]> = whole
        .vertices
        .iter()
        .map(|v| v.coords().map(f64::from))
        .collect();
    assert!(front_cut(&whole_points, 2.0).is_empty());
}

#[test]
fn a_solid_raft_s_cut_keeps_off_the_pads() {
    // A pad 2 mm in from the front edge's middle: the cut moves aside.
    let (mesh, points) = square_solid_raft(&[[10.0, 1.0]]);
    assert!(mesh.is_sliceable(), "one closed solid");
    let cut = front_cut(&points, 20.0);
    assert_eq!(cut.len(), 2, "{cut:?}");
    // Its 0..2 mm deep strip keeps 1.1 mm from the pad's centre.
    assert!(cut[0] >= 11.1 - 1e-6 || cut[1] <= 8.9 + 1e-6, "{cut:?}");
    assert!((cut[1] - cut[0] - 3.0).abs() < 1e-6, "{cut:?}");
}

#[test]
fn a_mixed_raft_is_a_solid_edge_round_lines() {
    let roots: Vec<Root> = [
        [0.0, 0.0],
        [20.0, 0.0],
        [20.0, 20.0],
        [0.0, 20.0],
        [10.0, 10.0],
    ]
    .map(|at| Root { at, radius: 1.0 })
    .to_vec();
    let raft = |kind| Raft {
        kind,
        thickness_mm: 0.5,
        margin_mm: 0.0,
        line_width_mm: 1.1,
    };
    let mixed = mesh_of(crate::raft::raft(&raft(RaftKind::Mixed), &roots));
    let solid = mesh_of(crate::raft::raft(&raft(RaftKind::Solid), &roots));
    assert!(mixed.is_sliceable(), "closed solids");
    assert_eq!(
        raft(RaftKind::Mixed).top_mm(),
        1.0,
        "as high as a solid raft"
    );
    // How many faces lie over a spot of the plate, seen from above.
    let over = |mesh: &IndexedMesh, x: f64, y: f64| {
        mesh.faces()
            .iter()
            .filter(|f| {
                let p = f
                    .vertices
                    .map(|v| mesh.vertices[u32::from(v) as usize].coords());
                let side = |a: [f32; 3], b: [f32; 3]| {
                    (f64::from(b[0]) - f64::from(a[0])) * (y - f64::from(a[1]))
                        - (f64::from(b[1]) - f64::from(a[1])) * (x - f64::from(a[0]))
                };
                let s = [side(p[0], p[1]), side(p[1], p[2]), side(p[2], p[0])];
                s.iter().all(|&v| v > 0.0) || s.iter().all(|&v| v < 0.0)
            })
            .count()
    };
    // Between two beams, inside the band: open on the mixed raft, slab on
    // the solid one.
    assert_eq!(over(&mixed, 6.0, 10.0), 0, "open between the lines");
    assert!(over(&solid, 6.0, 10.0) >= 2, "the solid raft's slab");
    // The band along the edge, and a beam, are there.
    assert!(over(&mixed, 1.5, 10.0) >= 2, "the band round the edge");
    assert!(over(&mixed, 5.0, 5.0) >= 2, "a beam to the middle base");
    // The cuts are the solid raft's (the corner pads also reach y = -0.5).
    let points: Vec<[f64; 3]> = mixed
        .vertices
        .iter()
        .map(|v| v.coords().map(f64::from))
        .collect();
    let cut: Vec<f64> = front_cut(&points, 20.0)
        .into_iter()
        .filter(|x| (2.0..18.0).contains(x))
        .collect();
    assert_eq!(cut, vec![8.5, 11.5]);
}

#[test]
fn a_wrong_set_is_told_apart() {
    let (set, pillar, _) = cube_set();
    let mut off = set.clone();
    off.supports[1].path[1][2] = 0.2;
    assert_eq!(off.check(), Err(SetError::OffThePlate(1)));

    let mut outside = set.clone();
    outside.supports[2].path[1] = [-3.0, -5.0, 1.7];
    assert_eq!(outside.check(), Err(SetError::HungOutside(2)));

    let mut looped = set.clone();
    looped.supports[0].end = End::Hung { from: 2 };
    looped.supports[0].path[1] = [-5.0, -5.0, 1.7];
    assert_eq!(looped.check(), Err(SetError::HangsInALoop(pillar)));

    let mut nothing = set.clone();
    nothing.braces[0].b = 99;
    assert_eq!(nothing.check(), Err(SetError::BraceToNothing(0)));

    let mut bad = set;
    bad.supports[0].profile.shaft_mm = f64::NAN;
    assert_eq!(bad.check(), Err(SetError::BadSize(pillar)));
}

#[test]
fn a_set_comes_back_from_its_document() {
    let (set, ..) = cube_set();
    let back = SupportSet::from_document(&set.to_document()).unwrap();
    assert_eq!(back, set);
    let older = br#"{"version":3,"set":{}}"#;
    assert!(matches!(
        SupportSet::from_document(older),
        Err(crate::document::DocumentError::Version(3))
    ));
}

/// The members of a group are tied by the pair of pillars nearest between
/// them, once: the pattern braces each pillar to its nearest, its own
/// member's, and leaves the members apart.
#[test]
fn a_group_s_members_are_tied_by_their_nearest_pillars_once() {
    let mut set = SupportSet::default();
    let top = set.raft.top_mm();
    // Two members of two pillars 1 mm apart, the members 6 mm apart.
    let mut owner = std::collections::HashMap::new();
    for (k, x) in [0.0, 1.0, 7.0, 8.0].into_iter().enumerate() {
        let id = set.add(support(
            under(x, 0.0),
            vec![[x, 0.0, 2.7], [x, 0.0, 20.0], [x, 0.0, top]],
            End::Plate,
        ));
        owner.insert(id, k / 2);
    }
    let bracing = crate::forces::Bracing {
        diameter_mm: 0.7,
        start_mm: 1.0,
        neighbours: 1,
        reach_mm: 14.0,
        lean_deg: 38.0,
        layer_mm: 0.05,
    };
    let clear = |_: P3, _: P3, _: f64| true;
    let across = |set: &SupportSet| {
        set.braces
            .iter()
            .filter(|b| owner[&b.a] != owner[&b.b])
            .count()
    };
    let mut patterned = set.clone();
    crate::forces::pattern(&mut patterned, &bracing, 0.0, &clear);
    assert!(!patterned.braces.is_empty());
    assert_eq!(across(&patterned), 0, "the pattern keeps to each member");
    let member = |id: u32| owner[&id];
    crate::forces::tie_members(&mut patterned, &bracing, 0.0, &member, &clear);
    let tied = across(&patterned);
    assert!(tied > 0, "the members are tied");
    // Between 1.0 and 7.0, the nearest pair across, and no other.
    assert!(
        patterned
            .braces
            .iter()
            .filter(|b| owner[&b.a] != owner[&b.b])
            .all(|b| {
                let xs = [
                    set.get(b.a).unwrap().path[0][0],
                    set.get(b.b).unwrap().path[0][0],
                ];
                xs.contains(&1.0) && xs.contains(&7.0)
            })
    );
    // Tied again, nothing more: they are one already.
    crate::forces::tie_members(&mut patterned, &bracing, 0.0, &member, &clear);
    assert_eq!(across(&patterned), tied);
}

#[test]
fn a_short_support_from_the_model_to_the_model_is_a_thin_rod() {
    let bar = |bottom_z: f64| Support {
        id: 0,
        contact: Some(Contact {
            at: [0.0, 0.0, 6.0],
            normal: [0.0, 0.0, -1.0],
            origin: Origin::Overhang,
        }),
        path: vec![[0.0, 0.0, 3.7], [0.0, 0.0, bottom_z]],
        end: End::Model {
            normal: [0.0, 0.0, 1.0],
        },
        profile: small(),
    };
    // 4 mm from contact to contact: shorter than its two tips and twice
    // its shaft (2.3 + 2.3 + 2.2 mm).
    let mini = crate::route::mini_if_short(bar(2.0));
    let p = mini.profile;
    assert!((p.foot_tip().diameter_mm - 0.24).abs() < 1e-12);
    assert!((p.tip.diameter_mm - 0.24).abs() < 1e-12);
    assert!(p.shaft_mm < 0.3, "{p:?}");
    assert!(p.tip.diameter_mm < p.shaft_mm);
    assert_eq!(mini.path, bar(2.0).path);
    // 10 mm long: a support of its own size.
    assert_eq!(crate::route::mini_if_short(bar(-4.0)), bar(-4.0));
    // On the plate: never a mini support.
    let mut trunk = bar(2.0);
    trunk.end = End::Plate;
    assert_eq!(crate::route::mini_if_short(trunk.clone()), trunk);
    assert!(crate::route::is_mini(&mini));
    assert!(!crate::route::is_mini(&bar(2.0)), "as wide as its preset");
}

#[test]
fn a_mini_support_is_never_longer_than_its_longest() {
    // A heavy size: its two tips and twice its shaft add up to 14 mm, but
    // a mini support is a stick of 5 mm at most.
    let heavy = Profile {
        tip: ProfileTip {
            diameter_mm: 1.0,
            length_mm: 4.0,
        },
        shaft_mm: 3.0,
        ..small()
    };
    let bar = |length: f64| Support {
        id: 0,
        contact: Some(Contact {
            at: [0.0, 0.0, 20.0],
            normal: [0.0, 0.0, -1.0],
            origin: Origin::Overhang,
        }),
        path: vec![[0.0, 0.0, 19.0], [0.0, 0.0, 20.0 - length]],
        end: End::Model {
            normal: [0.0, 0.0, 1.0],
        },
        profile: heavy,
    };
    let short = crate::route::mini_if_short(bar(4.5));
    assert!(crate::route::is_mini(&short));
    assert!(short.profile.shaft_mm < 1.2, "{:?}", short.profile);
    for length in [5.5, 9.0, 13.0] {
        assert_eq!(
            crate::route::mini_if_short(bar(length)),
            bar(length),
            "{length}"
        );
    }
}

#[test]
fn nothing_hangs_from_a_mini_support() {
    let rules = crate::settings::SupportSettings::default().rules(0.05, 0.035);
    let (mut p, mut t) = (Vec::new(), Vec::new());
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 30.0], [40.0, 10.0, 32.0]);
    crate::tests_surface::boxy(&mut p, &mut t, [0.0, 0.0, 20.0], [40.0, 10.0, 26.0]);
    let tree = bread_geometry::Tree::new(&p, &t);
    let mut set = SupportSet {
        raft: rules.raft,
        ..SupportSet::default()
    };
    let profile = rules.profiles[1];
    let mini = crate::route::mini_if_short(Support {
        id: 0,
        contact: Some(Contact {
            at: [5.0, 5.0, 30.0],
            normal: [0.0, 0.0, -1.0],
            origin: Origin::Overhang,
        }),
        path: vec![[5.0, 5.0, 29.0], [5.0, 5.0, 26.0]],
        end: End::Model {
            normal: [0.0, 0.0, 1.0],
        },
        profile,
    });
    assert!(crate::route::is_mini(&mini));
    let id = set.add(mini);
    let mut router = crate::route::Router::new(&tree, &rules, [0.0, 0.0, 40.0, 10.0], &set);
    for x in [5.5, 6.0, 7.0] {
        let contact = Contact {
            at: [x, 5.0, 30.0],
            normal: [0.0, 0.0, -1.0],
            origin: Origin::Overhang,
        };
        for mode in [crate::route::Mode::Auto, crate::route::Mode::Hang] {
            if let Ok(s) = router.place(&set, &contact, &profile, mode) {
                assert_ne!(s.end, End::Hung { from: id }, "{x} {mode:?}: {s:?}");
            }
        }
    }
}

/// The distance from `p` to the segment from `a` to `b`.
fn to_segment(p: P3, a: P3, b: P3) -> f64 {
    let d = crate::vec3::sub(b, a);
    let t = (crate::vec3::dot(crate::vec3::sub(p, a), d) / crate::vec3::dot(d, d)).clamp(0.0, 1.0);
    crate::vec3::distance(p, crate::vec3::add(a, crate::vec3::scale(d, t)))
}

#[test]
fn a_bent_support_is_one_closed_tube_inside_its_rods_and_balls() {
    // A tip straight down, a span at 45° and a drop to the plate: 2 bends.
    let s = support(
        under(0.0, 0.0),
        vec![[0.0, 0.0, 2.7], [1.5, 0.0, 1.2], [1.5, 0.0, 0.0]],
        End::Plate,
    );
    let drawn = crate::mesh::support(&s, 0.0);
    // Rods and balls drew it in 528 triangles, 240 of them in the 2 balls.
    assert!(drawn.faces.len() < 400, "{}", drawn.faces.len());
    let mesh = mesh_of(drawn);
    assert!(mesh.is_sliceable());
    assert!(volume(&mesh) > 0.0);
    // Above its base, every point lies within the shaft's radius of the
    // spine (the rounded bends just over it), so whatever cleared the rods
    // clears the tube.
    let spine = [
        [0.0, 0.0, 5.0],
        [0.0, 0.0, 2.7],
        [1.5, 0.0, 1.2],
        [1.5, 0.0, 0.0],
    ];
    let radius = small().shaft_mm / 2.0;
    for v in mesh.vertices() {
        let c = v.coords();
        let p = [f64::from(c[0]), f64::from(c[1]), f64::from(c[2])];
        if p[2] < 0.7 {
            continue;
        }
        let near = spine
            .windows(2)
            .map(|w| to_segment(p, w[0], w[1]))
            .fold(f64::MAX, f64::min);
        assert!(
            near <= radius * 1.012 + 1e-5,
            "{p:?} is {near} from the spine"
        );
    }
}

#[test]
fn a_bend_too_tight_for_its_spans_keeps_its_ball() {
    // A span of 0.2 mm, square to both its neighbours: no room for the arcs.
    let s = support(
        under(0.0, 0.0),
        vec![[0.0, 0.0, 2.7], [0.2, 0.0, 2.7], [0.2, 0.0, 0.0]],
        End::Plate,
    );
    let mesh = mesh_of(crate::mesh::support(&s, 0.0));
    assert!(mesh.is_sliceable());
    assert!(volume(&mesh) > 0.0);
    // Each knot has its ball: a ball's top pole sits its radius over it.
    let radius = small().shaft_mm / 2.0;
    for knot in [[0.0, 0.0, 2.7], [0.2, 0.0, 2.7]] {
        let pole = [knot[0], knot[1], knot[2] + radius];
        assert!(
            mesh.vertices().iter().any(|v| {
                let c = v.coords();
                crate::vec3::distance([f64::from(c[0]), f64::from(c[1]), f64::from(c[2])], pole)
                    < 1e-4
            }),
            "no ball at {knot:?}"
        );
    }
}

#[test]
fn a_support_on_the_model_ends_in_its_foot_tip_in_the_same_tube() {
    let mut s = support(
        under(0.0, 0.0),
        vec![[0.0, 0.0, 2.7], [1.0, 0.0, 1.7], [1.0, 0.0, -3.0]],
        End::Model {
            normal: [0.0, 0.0, 1.0],
        },
    );
    s.profile.penetration_mm = 0.1;
    let drawn = crate::mesh::support(&s, 0.0);
    let mesh = mesh_of(drawn);
    assert!(mesh.is_sliceable());
    assert!(volume(&mesh) > 0.0);
    // Its lowest point is the bottom of the foot tip's ball, sunk into the
    // model.
    let lowest = mesh
        .vertices()
        .iter()
        .map(|v| f64::from(v.coords()[2]))
        .fold(f64::MAX, f64::min);
    let foot = s.profile.foot_tip().diameter_mm / 2.0;
    assert!((lowest - (-3.0 - 0.1 - foot)).abs() < 1e-4, "{lowest}");
}

#[test]
fn a_tip_keeps_its_cone_and_stands_on_a_neck_as_wide_as_its_ball() {
    let size = &crate::preset_data::shipped_sizes()[1];
    let profile = crate::settings::profile_of(size);
    let neck = crate::settings::TIP_NECK_MM;
    assert!((profile.tip.length_mm - size.clamped().tip_length_mm - neck).abs() < 1e-12);
    let length = profile.tip.length_mm;
    let mut s = support(
        under(0.0, 0.0),
        vec![[0.0, 0.0, 5.0 - length], [0.0, 0.0, 0.0]],
        End::Plate,
    );
    s.profile = profile;
    let mesh = mesh_of(crate::mesh::support(&s, 0.0));
    assert!(mesh.is_sliceable());
    let radius = profile.tip.diameter_mm / 2.0;
    let shaft = profile.shaft_mm / 2.0;
    let widest_at = |from: f64, to: f64| {
        mesh.vertices()
            .iter()
            .map(|v| v.coords())
            .filter(|c| (from..=to).contains(&f64::from(c[2])))
            .map(|c| f64::from(c[0]).hypot(f64::from(c[1])))
            .fold(0.0, f64::max)
    };
    // The last stretch before the model is as wide as the ball.
    let neck_widest = widest_at(5.0 - neck - 1e-4, 5.0 - 1e-4);
    assert!((neck_widest - radius).abs() < 1e-3, "{neck_widest} {radius}");
    // The cone starts past it and ends where it always did, at the shaft.
    let cone_end = widest_at(5.0 - length - 1e-4, 5.0 - length + 1e-4);
    assert!((cone_end - shaft).abs() < 1e-3, "{cone_end} {shaft}");
}
