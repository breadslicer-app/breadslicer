/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: Apache-2.0
 */

use super::*;

/// A mesh made of closed shells, each added on its own vertices.
#[derive(Default)]
struct Builder {
    vertices: Vec<Vertex>,
    faces: Vec<IndexedTriangle>,
}

impl Builder {
    fn vertex(&mut self, p: [f64; 3]) -> u32 {
        self.vertices
            .push(Vertex::new([p[0] as f32, p[1] as f32, p[2] as f32]));
        (self.vertices.len() - 1) as u32
    }

    fn face(&mut self, f: [u32; 3]) {
        self.faces.push(IndexedTriangle::from_raw_indices(f));
    }

    /// A box, facing outward.
    fn cuboid(&mut self, min: [f64; 3], max: [f64; 3]) -> &mut Self {
        let [x0, y0, z0] = min;
        let [x1, y1, z1] = max;
        let c = [
            [x0, y0, z0],
            [x1, y0, z0],
            [x1, y1, z0],
            [x0, y1, z0],
            [x0, y0, z1],
            [x1, y0, z1],
            [x1, y1, z1],
            [x0, y1, z1],
        ]
        .map(|p| self.vertex(p));
        for [a, b, d] in [
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [1, 2, 6],
            [1, 6, 5],
            [2, 3, 7],
            [2, 7, 6],
            [3, 0, 4],
            [3, 4, 7],
        ] {
            self.face([c[a], c[b], c[d]]);
        }
        self
    }

    /// A closed frustum standing on `[x, y]` from `z0` (radius `r0`) to `z1`
    /// (radius `r1`), with `n` sides.
    fn frustum(
        &mut self,
        [x, y]: [f64; 2],
        [z0, z1]: [f64; 2],
        [r0, r1]: [f64; 2],
        n: usize,
    ) -> &mut Self {
        let ring = |b: &mut Self, z: f64, r: f64| -> Vec<u32> {
            (0..n)
                .map(|i| {
                    let a = std::f64::consts::TAU * i as f64 / n as f64;
                    b.vertex([x + r * a.cos(), y + r * a.sin(), z])
                })
                .collect()
        };
        let bottom = ring(self, z0, r0);
        let top = ring(self, z1, r1);
        let cb = self.vertex([x, y, z0]);
        let ct = self.vertex([x, y, z1]);
        for i in 0..n {
            let j = (i + 1) % n;
            self.face([bottom[i], bottom[j], top[j]]);
            self.face([bottom[i], top[j], top[i]]);
            self.face([cb, bottom[j], bottom[i]]);
            self.face([ct, top[i], top[j]]);
        }
        self
    }

    /// A UV sphere with `slices` around and `stacks` from pole to pole.
    fn sphere(&mut self, c: [f64; 3], r: f64, slices: usize, stacks: usize) -> &mut Self {
        let south = self.vertex([c[0], c[1], c[2] - r]);
        let north = self.vertex([c[0], c[1], c[2] + r]);
        let rings: Vec<Vec<u32>> = (1..stacks)
            .map(|k| {
                let polar = std::f64::consts::PI * k as f64 / stacks as f64;
                let (z, rr) = (-r * polar.cos(), r * polar.sin());
                (0..slices)
                    .map(|i| {
                        let a = std::f64::consts::TAU * i as f64 / slices as f64;
                        self.vertex([c[0] + rr * a.cos(), c[1] + rr * a.sin(), c[2] + z])
                    })
                    .collect()
            })
            .collect();
        for i in 0..slices {
            let j = (i + 1) % slices;
            self.face([south, rings[0][j], rings[0][i]]);
            let last = rings.len() - 1;
            self.face([north, rings[last][i], rings[last][j]]);
            for k in 0..last {
                let (lo, hi) = (&rings[k], &rings[k + 1]);
                self.face([lo[i], lo[j], hi[j]]);
                self.face([lo[i], hi[j], hi[i]]);
            }
        }
        self
    }

    /// A closed frustum along any axis, from `a` (radius `r0`) to `b`
    /// (radius `r1`), with `n` sides.
    fn tube(&mut self, a: [f64; 3], b: [f64; 3], [r0, r1]: [f64; 2], n: usize) -> &mut Self {
        let axis = sub(b, a);
        let l = norm(axis);
        let w = scale(axis, 1.0 / l);
        let other = if w[2].abs() < 0.9 {
            [0.0, 0.0, 1.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let u = cross(w, other);
        let u = scale(u, 1.0 / norm(u));
        let v = cross(w, u);
        let ring = |bd: &mut Self, c: [f64; 3], r: f64| -> Vec<u32> {
            (0..n)
                .map(|i| {
                    let t = std::f64::consts::TAU * i as f64 / n as f64;
                    bd.vertex(add(c, add(scale(u, r * t.cos()), scale(v, r * t.sin()))))
                })
                .collect()
        };
        let bottom = ring(self, a, r0);
        let top = ring(self, b, r1);
        let cb = self.vertex(a);
        let ct = self.vertex(b);
        for i in 0..n {
            let j = (i + 1) % n;
            self.face([bottom[i], bottom[j], top[j]]);
            self.face([bottom[i], top[j], top[i]]);
            self.face([cb, bottom[j], bottom[i]]);
            self.face([ct, top[i], top[j]]);
        }
        self
    }

    fn mesh(&self) -> IndexedMesh {
        IndexedMesh::new(None, self.vertices.clone(), self.faces.clone())
    }
}

/// Six supports, each a shaft standing on the raft and a contact cone
/// under the model.
const SUPPORT_SPOTS: [[f64; 2]; 6] = [
    [-7.0, -7.0],
    [0.0, -7.0],
    [7.0, -7.0],
    [-7.0, 7.0],
    [0.0, 7.0],
    [7.0, 7.0],
];

/// A pre-supported file as makers export them: a box of a model on six
/// supports over a raft, a horn on top and a blade sticking out of its
/// side, every piece a closed shell of its own.
fn presupported() -> (IndexedMesh, usize) {
    let mut b = Builder::default();
    b.cuboid([-10.0, -10.0, 5.0], [10.0, 10.0, 25.0]);
    b.frustum([0.0, 0.0], [25.0, 30.0], [1.5, 0.2], 12);
    b.cuboid([10.0, -4.0, 10.0], [10.4, 4.0, 22.0]);
    let model_faces = b.faces.len();
    b.cuboid([-15.0, -15.0, 0.0], [15.0, 15.0, 1.0]);
    for [x, y] in SUPPORT_SPOTS {
        b.frustum([x, y], [1.0, 4.2], [0.5, 0.5], 8);
        b.frustum([x, y], [4.2, 5.0], [0.5, 0.15], 8);
    }
    (b.mesh(), model_faces)
}

#[test]
fn the_eigenvectors_of_a_symmetric_matrix_come_ascending() {
    let m = [[4.0, 1.0, 0.0], [1.0, 3.0, 0.0], [0.0, 0.0, 1.0]];
    let (values, vectors) = symmetric_eigen(m);
    assert!(values[0] <= values[1] && values[1] <= values[2]);
    assert!((values[0] - 1.0).abs() < 1e-9);
    for (k, value) in values.iter().enumerate() {
        let v = column(&vectors, k);
        let mv = m.map(|row| dot(row, v));
        for (a, b) in mv.iter().zip(v) {
            assert!((a - value * b).abs() < 1e-9, "{k}: {mv:?} {v:?}");
        }
    }
}

#[test]
fn pieces_fit_as_the_primitives_they_are() {
    let kind = |b: &Builder| {
        let points: Vec<V3> = b.vertices.iter().map(point).collect();
        revolution_fit(&points, false)
            .as_ref()
            .and_then(primitive_kind)
    };
    let mut b = Builder::default();
    b.frustum([0.0, 0.0], [0.0, 4.0], [0.5, 0.5], 8);
    assert_eq!(kind(&b), Some(Primitive::Cylinder));
    let mut b = Builder::default();
    b.frustum([3.0, 1.0], [2.0, 2.8], [0.5, 0.15], 8);
    assert_eq!(
        kind(&b),
        Some(Primitive::Cone),
        "a short wide cone, about its short axis"
    );
    let mut b = Builder::default();
    b.sphere([1.0, 2.0, 3.0], 0.6, 8, 6);
    assert_eq!(kind(&b), Some(Primitive::Sphere));
    let mut b = Builder::default();
    b.frustum([0.0, 0.0], [0.0, 0.3], [4.0, 4.0], 16);
    assert_eq!(kind(&b), Some(Primitive::Disc));
    let mut b = Builder::default();
    b.cuboid([0.0, 0.0, 0.0], [3.0, 2.0, 1.0]);
    assert_eq!(kind(&b), None, "a box's corners are no rings");
}

/// A `.crumb` stores every vertex on a grid of 2^-7 mm. A slanted shaft's
/// rings land up to half a step off their plane: they are found where their
/// points are, not cut in two by fixed slots along the axis.
#[test]
fn a_shaft_stored_on_a_coarse_grid_still_fits_as_a_shaft() {
    let mut b = Builder::default();
    b.tube(
        [0.3137, 0.1, 1.00685],
        [1.4137, 0.90411, 4.0137],
        [0.4, 0.4],
        8,
    );
    let mesh = b.mesh();
    assert!(!on_coarse_grid(&mesh));
    let snapped: Vec<Vertex> = mesh
        .vertices()
        .iter()
        .map(|v| Vertex::new(v.coords().map(|c| (c * 128.0).round() / 128.0)))
        .collect();
    let snapped = IndexedMesh::new(None, snapped, mesh.faces().to_vec());
    assert!(on_coarse_grid(&snapped));
    let points: Vec<V3> = snapped.vertices().iter().map(point).collect();
    let fit = |on_grid| {
        revolution_fit(&points, on_grid)
            .as_ref()
            .and_then(primitive_kind)
    };
    assert_eq!(fit(true), Some(Primitive::Cylinder));
    assert_eq!(fit(false), None, "fixed slots cut its rings in two");
}

#[test]
fn a_presupported_file_comes_apart_into_its_model_and_its_supports() {
    let (mesh, model_faces) = presupported();
    let found = find_supports(&mesh).expect("supports found");
    assert_eq!(
        found.model.faces().len(),
        model_faces,
        "the box, its horn and its blade"
    );
    assert_eq!(
        found.supports.faces().len(),
        mesh.faces().len() - model_faces
    );
    assert_eq!(found.support_shells, 2 * SUPPORT_SPOTS.len());
    assert!(found.raft);
    assert_eq!(found.model_shells, 3);
    assert!(is_imported_supports(&found.supports));
    assert!(!is_imported_supports(&found.model));
    // Nothing moves: every vertex of each half is one of the file's.
    for half in [&found.model, &found.supports] {
        for v in half.vertices() {
            assert!(mesh.vertices().contains(v));
        }
    }
    let shells = FaceShells::of_mesh(&found.supports);
    assert_eq!(shells.count() as usize, 2 * SUPPORT_SPOTS.len() + 1);
}

/// #261: every support's contact cone gives its tip where it touches the
/// model, how wide, and that the support leaves it downward; the horn on
/// top, a cone narrowing up too but no support, is not in the supports.
#[test]
fn the_tips_of_imported_supports_are_read_off_their_cones() {
    let (mesh, _) = presupported();
    let found = find_supports(&mesh).expect("supports found");
    let tips = support_tips(&found.supports);
    assert_eq!(tips.len(), SUPPORT_SPOTS.len(), "{tips:?}");
    for tip in &tips {
        let spot = SUPPORT_SPOTS
            .iter()
            .find(|s| (s[0] - tip.contact[0]).abs() < 0.05 && (s[1] - tip.contact[1]).abs() < 0.05)
            .unwrap_or_else(|| panic!("a tip off every spot: {tip:?}"));
        assert!((tip.contact[2] - 5.0).abs() < 0.05, "{spot:?}: {tip:?}");
        assert!((tip.diameter_mm - 0.3).abs() < 0.05, "{tip:?}");
        assert!(tip.away[2] < -0.99, "down its cone: {tip:?}");
    }
}

#[test]
fn a_support_standing_on_the_model_and_a_lone_ball_come_off_with_the_supports() {
    let (mut b, mut model_faces) = {
        let (mesh, faces) = presupported();
        let b = Builder {
            vertices: mesh.vertices().to_vec(),
            faces: mesh.faces().to_vec(),
        };
        (b, faces)
    };
    let before = b.faces.len();
    // An arm over a ledge, both parts of the figure, and an eye on its front.
    b.cuboid([10.0, -2.0, 20.0], [18.0, 2.0, 24.0]);
    b.cuboid([10.0, -4.0, 10.0], [16.0, 4.0, 12.0]);
    b.sphere([0.0, -10.0, 20.0], 0.5, 8, 6);
    model_faces += b.faces.len() - before;
    // A shaft standing on the ledge with its tip under the arm, a shell
    // apart from it, and the ball of a support left alone in the air.
    b.frustum([14.0, 0.0], [12.0, 19.2], [0.5, 0.5], 8);
    b.frustum([14.0, 0.0], [19.2, 20.0], [0.5, 0.15], 8);
    b.sphere([-14.0, 0.0, 15.0], 0.5, 8, 6);
    let mesh = b.mesh();
    let found = find_supports(&mesh).expect("supports found");
    assert_eq!(
        found.model.faces().len(),
        model_faces,
        "the figure, its arm, its ledge and its eye"
    );
    assert_eq!(found.support_shells, 2 * SUPPORT_SPOTS.len() + 3);
}

#[test]
fn a_lone_cone_on_the_model_stays_with_it() {
    // A fang under the figure's chin: a cone touching the model, no shaft.
    let (mesh, model_faces) = presupported();
    let mut b = Builder {
        vertices: mesh.vertices().to_vec(),
        faces: mesh.faces().to_vec(),
    };
    let before = b.faces.len();
    b.cuboid([10.0, -4.0, 10.0], [16.0, 4.0, 12.0]);
    b.frustum([14.0, 0.0], [12.0, 13.0], [0.8, 0.4], 12);
    let found = find_supports(&b.mesh()).expect("supports found");
    assert_eq!(
        found.model.faces().len(),
        model_faces + b.faces.len() - before
    );
}

#[test]
fn a_model_without_supports_is_left_alone() {
    // Twelve letters standing on the plate: many shells, no supports.
    let mut b = Builder::default();
    for k in 0..12 {
        let x = k as f64 * 7.0;
        b.cuboid([x, 0.0, 0.0], [x + 5.0, 5.0, 3.0]);
    }
    assert!(find_supports(&b.mesh()).is_none());
    // A model in a few pieces is not even read.
    let mut b = Builder::default();
    b.cuboid([0.0, 0.0, 0.0], [20.0, 20.0, 20.0]);
    b.frustum([10.0, 10.0], [20.0, 25.0], [1.0, 0.2], 12);
    assert!(find_supports(&b.mesh()).is_none());
}

#[test]
fn supports_that_stand_on_nothing_but_the_model_stay_with_it() {
    // The same model with its supports lifted off the raft: nothing reaches
    // the base, so nothing comes off.
    let mut b = Builder::default();
    b.cuboid([-10.0, -10.0, 5.0], [10.0, 10.0, 25.0]);
    b.cuboid([-15.0, -15.0, 0.0], [15.0, 15.0, 1.0]);
    for [x, y] in SUPPORT_SPOTS {
        b.frustum([x, y], [25.5, 28.0], [0.5, 0.5], 8);
    }
    b.cuboid([30.0, 0.0, 0.0], [31.0, 1.0, 1.0]);
    let found = find_supports(&b.mesh());
    assert!(found.is_none(), "{:?}", found.map(|f| f.support_shells));
}

#[test]
fn supports_fused_into_the_model_are_told_by_the_pillars_above_its_base() {
    let mut b = Builder::default();
    b.cuboid([-15.0, -15.0, 0.0], [15.0, 15.0, 1.0]);
    for i in 0..5 {
        for j in 0..5 {
            let (x, y) = (-10.0 + 5.0 * i as f64, -10.0 + 5.0 * j as f64);
            b.frustum([x, y], [1.0, 8.0], [0.5, 0.5], 8);
        }
    }
    b.cuboid([-12.0, -12.0, 8.0], [12.0, 12.0, 20.0]);
    assert!(fused_supports(&b.mesh()));
    let mut b = Builder::default();
    b.cuboid([-15.0, -15.0, 0.0], [15.0, 15.0, 4.0]);
    b.sphere([0.0, 0.0, 14.0], 10.0, 24, 16);
    assert!(!fused_supports(&b.mesh()));
}

/// #261: a support followed from its tip down: the bend at its joint ball,
/// its widths, and its foot on the raft; one hung from its shaft has no foot
/// of its own.
#[test]
fn imported_supports_are_followed_from_their_tips_down() {
    let mut b = Builder::default();
    b.cuboid([-15.0, -15.0, 0.0], [15.0, 15.0, 1.0]);
    // Foot, shaft up to a ball, a shaft leaning to the tip's cone.
    b.frustum([0.0, 0.0], [1.0, 1.3], [1.2, 1.2], 16);
    b.frustum([0.0, 0.0], [1.3, 6.0], [0.4, 0.4], 12);
    b.sphere([0.0, 0.0, 6.0], 0.45, 12, 8);
    b.tube([0.0, 0.0, 6.0], [2.0, 0.0, 8.0], [0.4, 0.4], 12);
    b.tube([2.0, 0.0, 8.0], [2.0, 0.0, 10.0], [0.4, 0.15], 12);
    // A second tip whose shaft ends in the first one's.
    b.tube([0.0, 0.0, 3.0], [-2.0, 0.0, 6.0], [0.3, 0.3], 12);
    b.tube([-2.0, 0.0, 6.0], [-2.0, 0.0, 8.0], [0.3, 0.12], 12);
    let routes = support_routes(&b.mesh());
    assert_eq!(routes.len(), 2, "{routes:#?}");
    let first = routes
        .iter()
        .find(|r| (r.tip.contact[0] - 2.0).abs() < 0.05)
        .expect("the first tip");
    assert!((first.tip.contact[2] - 10.0).abs() < 0.05, "{first:?}");
    assert!((first.tip.diameter_mm - 0.3).abs() < 0.05, "{first:?}");
    assert!((first.tip_length_mm - 2.0).abs() < 0.05, "{first:?}");
    assert!((first.shaft_mm.unwrap() - 0.8).abs() < 0.05, "{first:?}");
    assert_eq!(first.elbows.len(), 1, "{first:?}");
    let elbow = first.elbows[0];
    assert!(norm(sub(elbow, [0.0, 0.0, 6.0])) < 0.1, "{first:?}");
    let (foot, width) = first.foot.expect("it stands on the raft");
    assert!(foot[0].abs() < 0.05 && foot[1].abs() < 0.05, "{first:?}");
    assert!(foot[2] < 1.5, "{first:?}");
    assert!((width - 2.4).abs() < 0.1, "{first:?}");
    let second = routes
        .iter()
        .find(|r| (r.tip.contact[0] + 2.0).abs() < 0.05)
        .expect("the second tip");
    assert!(second.foot.is_none(), "it hangs: {second:?}");
}
