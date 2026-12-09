/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! A cube 20 mm across, its underside 5 mm over the plate, held by supports
//! put by hand: a pillar, a trunk, a branch hung from the pillar, a support
//! standing on the model, and a brace.

use sc_mesh_core::IndexedMesh;

use crate::model::*;
use crate::raft::{Root, shortest_tree};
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
fn a_lines_raft_joins_its_bases_by_the_shortest_tree() {
    let roots: Vec<Root> = [[0.0, 0.0], [10.0, 0.0], [10.0, 1.0], [0.0, 30.0]]
        .map(|at| Root { at, radius: 1.0 })
        .to_vec();
    let mut tree = shortest_tree(&roots);
    tree.sort();
    assert_eq!(tree, vec![(0, 1), (0, 3), (1, 2)]);
}

#[test]
fn a_lines_raft_s_beams_open_into_ribs_and_its_pads_slope_out() {
    let roots: Vec<Root> = [[0.0, 0.0], [10.0, 0.0]]
        .map(|at| Root { at, radius: 2.5 })
        .to_vec();
    let raft = Raft {
        kind: RaftKind::Lines,
        thickness_mm: 0.5,
        margin_mm: 1.0,
        line_width_mm: 1.0,
    };
    let mesh = mesh_of(crate::raft::raft(&raft, &roots));
    assert!(mesh.is_sliceable(), "every step closed");
    let points: Vec<[f64; 3]> = mesh
        .vertices
        .iter()
        .map(|v| v.coords().map(f64::from))
        .collect();
    let reach = |z: f64| {
        points
            .iter()
            .filter(|p| (p[2] - z).abs() < 1e-4 && p[0] < 0.0)
            .map(|p| p[0].hypot(p[1]))
            .fold(0.0, f64::max)
    };
    // The pad's outer edge slopes at 45°: wider by the raft's height on the
    // plate, about its base's own size on top.
    assert!(reach(0.0) > 2.9 && reach(0.0) < 3.0, "{}", reach(0.0));
    assert!(reach(0.5) > 2.5 && reach(0.5) < 2.55, "{}", reach(0.5));
    // Just past the pad the beam is wider than a line: the rib.
    let rib = points
        .iter()
        .filter(|p| (p[2] - 0.5).abs() < 1e-4 && p[0] > 2.2 && p[0] < 4.0 && p[0].hypot(p[1]) > 2.6)
        .map(|p| p[1].abs())
        .fold(0.0, f64::max);
    assert!(rib > 0.6, "{rib}");
}

#[test]
fn a_solid_raft_is_one_slab_round_close_bases() {
    let (mut set, ..) = cube_set();
    set.raft.kind = RaftKind::Solid;
    set.raft.margin_mm = 8.0;
    let mesh = set.mesh();
    assert!(mesh.is_sliceable());
    // The 2 bases, 14 mm apart, grown by 8 mm, overlap: the raft's area is
    // less than 2 whole disks.
    let raft = crate::raft::raft(&set.raft, &crate::raft::roots([&set]));
    let raft = mesh_of(raft);
    let area = volume(&raft) / set.raft.thickness_mm;
    let disk = std::f64::consts::PI * (0.85f64 + 8.0).powi(2);
    assert!(area < 2.0 * disk * 0.99 && area > disk, "{area}");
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
}
