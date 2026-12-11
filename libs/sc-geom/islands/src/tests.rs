/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The scan's behaviour on small hand-made meshes.

use super::*;

/// A mesh built from convex solids, each face wound outward.
#[derive(Default)]
struct Model {
    positions: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
}

impl Model {
    /// Adds a convex solid given by its faces (each a convex polygon); each
    /// face is wound so its normal points away from the solid's centre.
    fn convex(mut self, faces: &[Vec<[f64; 3]>]) -> Self {
        let all: Vec<[f64; 3]> = faces.iter().flatten().copied().collect();
        let n = all.len() as f64;
        let centre = [0, 1, 2].map(|a| all.iter().map(|p| p[a]).sum::<f64>() / n);
        for face in faces {
            let m = face.len() as f64;
            let mid = [0, 1, 2].map(|a| face.iter().map(|p| p[a]).sum::<f64>() / m);
            // Newell's normal of the polygon as listed.
            let mut normal = [0.0; 3];
            for k in 0..face.len() {
                let (p, q) = (face[k], face[(k + 1) % face.len()]);
                normal[0] += (p[1] - q[1]) * (p[2] + q[2]);
                normal[1] += (p[2] - q[2]) * (p[0] + q[0]);
                normal[2] += (p[0] - q[0]) * (p[1] + q[1]);
            }
            let out: f64 = (0..3).map(|a| normal[a] * (mid[a] - centre[a])).sum();
            let mut poly = face.clone();
            if out < 0.0 {
                poly.reverse();
            }
            let base = self.positions.len() as u32;
            for p in &poly {
                self.positions.push(p.map(|v| v as f32));
            }
            for k in 1..poly.len() as u32 - 1 {
                self.triangles.push([base, base + k, base + k + 1]);
            }
        }
        self
    }

    fn cuboid(self, lo: [f64; 3], hi: [f64; 3]) -> Self {
        let p = |x: usize, y: usize, z: usize| {
            [
                if x == 0 { lo[0] } else { hi[0] },
                if y == 0 { lo[1] } else { hi[1] },
                if z == 0 { lo[2] } else { hi[2] },
            ]
        };
        let faces = vec![
            vec![p(0, 0, 0), p(1, 0, 0), p(1, 1, 0), p(0, 1, 0)],
            vec![p(0, 0, 1), p(1, 0, 1), p(1, 1, 1), p(0, 1, 1)],
            vec![p(0, 0, 0), p(1, 0, 0), p(1, 0, 1), p(0, 0, 1)],
            vec![p(0, 1, 0), p(1, 1, 0), p(1, 1, 1), p(0, 1, 1)],
            vec![p(0, 0, 0), p(0, 1, 0), p(0, 1, 1), p(0, 0, 1)],
            vec![p(1, 0, 0), p(1, 1, 0), p(1, 1, 1), p(1, 0, 1)],
        ];
        self.convex(&faces)
    }

    /// A convex polygon in the x–z plane, stretched along y.
    fn prism(self, xz: &[[f64; 2]], y0: f64, y1: f64) -> Self {
        let at = |q: [f64; 2], y: f64| [q[0], y, q[1]];
        let mut faces = vec![
            xz.iter().map(|&q| at(q, y0)).collect::<Vec<_>>(),
            xz.iter().map(|&q| at(q, y1)).collect::<Vec<_>>(),
        ];
        for k in 0..xz.len() {
            let (a, b) = (xz[k], xz[(k + 1) % xz.len()]);
            faces.push(vec![at(a, y0), at(b, y0), at(b, y1), at(a, y1)]);
        }
        self.convex(&faces)
    }

    /// A cone standing on its tip at `apex`, widening to `radius` at
    /// `height` above it.
    fn tip(self, apex: [f64; 3], radius: f64, height: f64) -> Self {
        let sides = 16;
        let ring: Vec<[f64; 3]> = (0..sides)
            .map(|k| {
                let a = std::f64::consts::TAU * k as f64 / sides as f64;
                [
                    apex[0] + radius * a.cos(),
                    apex[1] + radius * a.sin(),
                    apex[2] + height,
                ]
            })
            .collect();
        let mut faces = vec![ring.clone()];
        for k in 0..sides {
            faces.push(vec![apex, ring[k], ring[(k + 1) % sides]]);
        }
        self.convex(&faces)
    }

    /// The same mesh with every triangle wound the other way.
    fn turned_inside_out(mut self) -> Self {
        for t in &mut self.triangles {
            t.swap(1, 2);
        }
        self
    }

    /// Appends `other` to this mesh.
    fn with(mut self, other: Model) -> Self {
        let base = self.positions.len() as u32;
        self.positions.extend(other.positions);
        self.triangles
            .extend(other.triangles.iter().map(|t| t.map(|v| v + base)));
        self
    }

    fn scan_with(&self, settings: &ScanSettings) -> Vec<IslandStart> {
        match scan(
            &self.positions,
            &self.triangles,
            settings,
            &ScanControl::default(),
        ) {
            Ok(found) => found,
            Err(ScanCancelled) => panic!("nothing cancels these scans"),
        }
    }

    fn starts(&self) -> Vec<IslandStart> {
        self.scan_with(&settings())
    }
}

fn settings() -> ScanSettings {
    ScanSettings {
        layer_height_mm: 0.05,
        cell_mm: 0.1,
        hold_distance_mm: 0.1,
        hanging: HangingQuery {
            section_heights_mm: vec![0.5],
            volume_enough_mm3: 1e12,
        },
        ledges: true,
    }
}

fn close(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol
}

fn free(starts: &[IslandStart]) -> Vec<&IslandStart> {
    starts
        .iter()
        .filter(|s| !s.hanging.attached_below)
        .collect()
}

#[test]
fn empty_input_gives_nothing() {
    let none = Model::default();
    assert!(none.starts().is_empty());
    let a_box = Model::default().cuboid([0.0; 3], [1.0; 3]);
    let no_triangles = scan(&a_box.positions, &[], &settings(), &ScanControl::default());
    assert_eq!(no_triangles, Ok(Vec::new()));
    let mut flat = settings();
    flat.layer_height_mm = 0.0;
    assert!(a_box.scan_with(&flat).is_empty());
    let mut blurred = settings();
    blurred.cell_mm = f64::NAN;
    assert!(a_box.scan_with(&blurred).is_empty());
    // Indices past the positions and coordinates that are not numbers are
    // skipped, never a panic.
    let broken = scan(
        &[[0.0, 0.0, 0.0], [1.0, 0.0, 1.0], [f32::NAN, 0.0, 0.0]],
        &[[0, 1, 2], [0, 1, 9]],
        &settings(),
        &ScanControl::default(),
    );
    assert_eq!(broken, Ok(Vec::new()));
}

#[test]
fn a_box_on_its_own_is_one_free_start() {
    let starts = Model::default().cuboid([0.0; 3], [4.0, 4.0, 2.0]).starts();
    assert_eq!(starts.len(), 1);
    let s = &starts[0];
    assert_eq!(s.layer_index, 0);
    assert!(!s.hanging.attached_below);
    assert!(close(s.first_area_mm2, 16.0, 0.5), "{}", s.first_area_mm2);
    assert!(close(s.anchor[0], 2.0, 0.1) && close(s.anchor[1], 2.0, 0.1));
    assert!(close(s.anchor[2], 0.0, 1e-3), "{:?}", s.anchor);
    assert!(close(s.hanging.volume_mm3, 32.0, 1.0));
    assert!(close(s.hanging.rise_mm, 2.0, 0.05), "{}", s.hanging.rise_mm);
    let section = s.hanging.section_at(0.5).expect("the box reaches 0.5 mm");
    assert!(close(section.area_mm2(), 16.0, 0.5));
    assert!(s.growth_area_mm2 >= s.first_area_mm2);
}

fn box_over_box() -> Model {
    Model::default()
        .cuboid([0.0; 3], [4.0, 4.0, 2.0])
        .cuboid([0.0, 0.0, 3.0], [4.0, 4.0, 5.0])
}

#[test]
fn a_box_over_a_box_starts_twice() {
    let starts = box_over_box().starts();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].layer_index, 0);
    let up = &starts[1];
    assert_eq!(up.layer_index, 60);
    assert_eq!(up.layer_bottom_mm, 60.0 * 0.05);
    assert!(close(up.anchor[0], 2.0, 0.06) && close(up.anchor[1], 2.0, 0.06));
    assert!(close(up.anchor[2], 3.0, 1e-3), "{:?}", up.anchor);
    assert!(close(up.first_area_mm2, 16.0, 0.5));
    assert!(!up.hanging.attached_below);
    assert!(close(up.hanging.volume_mm3, 32.0, 1.0));
    assert!(up.hanging.section_at(0.5).is_some_and(|f| !f.is_empty()));
}

#[test]
fn moving_a_model_moves_its_start_and_nothing_else() {
    let base = Model::default().cuboid([0.0; 3], [4.0, 4.0, 2.0]).starts();
    let lifted = Model::default()
        .cuboid([0.0, 0.0, 5.0], [4.0, 4.0, 7.0])
        .starts();
    assert_eq!(lifted.len(), 1);
    assert_eq!(lifted[0].layer_index, 100);
    assert_eq!(lifted[0].layer_bottom_mm, 100.0 * 0.05);
    assert!(close(
        lifted[0].first_area_mm2,
        base[0].first_area_mm2,
        1e-9
    ));
    assert!(close(
        lifted[0].hanging.volume_mm3,
        base[0].hanging.volume_mm3,
        1e-9
    ));

    let (dx, dy) = (13.37, -7.21);
    let moved = Model::default()
        .cuboid([dx, dy, 0.0], [4.0 + dx, 4.0 + dy, 2.0])
        .starts();
    assert_eq!(moved.len(), 1);
    let (a, b) = (&base[0], &moved[0]);
    assert!(close(b.anchor[0] - a.anchor[0], dx, 0.1));
    assert!(close(b.anchor[1] - a.anchor[1], dy, 0.1));
    assert_eq!(a.layer_index, b.layer_index);
    assert!(close(a.first_area_mm2, b.first_area_mm2, 1e-9));
    assert!(close(a.growth_area_mm2, b.growth_area_mm2, 1e-9));
    assert!(close(a.hanging.volume_mm3, b.hanging.volume_mm3, 1e-9));
    let pa = a.footprint.interior_points(1.0, 0.3);
    let pb = b.footprint.interior_points(1.0, 0.3);
    assert_eq!(pa.len(), pb.len());
    for (p, q) in pa.iter().zip(&pb) {
        assert!(close(q[0] - p[0], dx, 0.1) && close(q[1] - p[1], dy, 0.1));
    }
}

#[test]
fn a_flank_widening_within_reach_starts_nowhere() {
    let starts = Model::default()
        .prism(&[[0.0, 0.0], [2.0, 0.0], [4.0, 2.0], [0.0, 2.0]], 0.0, 2.0)
        .starts();
    assert_eq!(starts.len(), 1, "{starts:#?}");
    assert_eq!(starts[0].layer_index, 0);
}

#[test]
fn a_ledge_past_reach_is_an_attached_start() {
    let starts = Model::default()
        .cuboid([0.0; 3], [2.0, 2.0, 2.0])
        .cuboid([0.0, 0.0, 2.0], [4.0, 2.0, 2.5])
        .starts();
    let ledges: Vec<&IslandStart> = starts.iter().filter(|s| s.layer_index == 40).collect();
    assert_eq!(ledges.len(), 1);
    let ledge = ledges[0];
    assert!(ledge.hanging.attached_below);
    assert!(
        close(ledge.first_area_mm2, 3.8, 0.3),
        "{}",
        ledge.first_area_mm2
    );
    for p in ledge.footprint.boundary_points(0.5) {
        assert!(p[0] > 2.05 && p[0] < 4.0, "{p:?}");
    }
}

#[test]
fn a_shallow_underside_is_a_ledge_on_every_layer() {
    let rise = 10f64.to_radians().tan() * 5.0;
    let starts = Model::default()
        .prism(&[[0.0, 0.0], [5.0, rise], [5.0, 2.0], [0.0, 2.0]], 0.0, 2.0)
        .starts();
    assert!(!starts[0].hanging.attached_below);
    assert_eq!(free(&starts).len(), 1);
    let ledges = starts.iter().filter(|s| s.hanging.attached_below).count();
    let underside_layers = (rise / 0.05) as usize;
    assert!(
        ledges + 2 >= underside_layers,
        "{ledges} of {underside_layers}"
    );

    let steep = 60f64.to_radians().tan();
    let starts = Model::default()
        .prism(
            &[[0.0, 0.0], [1.0, steep], [1.0, 2.0], [0.0, 2.0]],
            0.0,
            2.0,
        )
        .starts();
    assert_eq!(starts.len(), 1, "{starts:#?}");
}

#[test]
fn a_block_beside_a_column_hangs_until_the_bridge_joins_them() {
    let starts = Model::default()
        .cuboid([0.0; 3], [0.4, 1.0, 4.0])
        .cuboid([2.0, 0.0, 1.0], [2.6, 1.0, 2.0])
        .cuboid([0.0, 0.0, 2.0], [2.6, 1.0, 2.5])
        .scan_with(&ScanSettings {
            hanging: HangingQuery {
                section_heights_mm: vec![0.5, 1.0],
                volume_enough_mm3: 1e12,
            },
            ..settings()
        });
    let layers: Vec<(i32, bool)> = starts
        .iter()
        .map(|s| (s.layer_index, s.hanging.attached_below))
        .collect();
    assert_eq!(layers, vec![(0, false), (20, false), (40, true)]);
    let block = &starts[1];
    assert!(
        close(block.hanging.rise_mm, 1.0, 1e-9),
        "{}",
        block.hanging.rise_mm
    );
    assert!(close(block.hanging.volume_mm3, 0.6, 0.05));
    let section = block
        .hanging
        .section_at(0.5)
        .expect("the block is 1 mm tall");
    assert!(close(section.area_mm2(), 0.6, 0.05));
    assert!(block.hanging.section_at(1.0).is_none());
}

#[test]
fn a_ring_in_the_air_takes_its_anchor_on_a_bar() {
    let starts = Model::default()
        .cuboid([0.0; 3], [1.0, 1.0, 4.0])
        .cuboid([3.0, 0.0, 2.0], [7.0, 1.0, 2.5])
        .cuboid([3.0, 3.0, 2.0], [7.0, 4.0, 2.5])
        .cuboid([3.0, 1.0, 2.0], [4.0, 3.0, 2.5])
        .cuboid([6.0, 1.0, 2.0], [7.0, 3.0, 2.5])
        .starts();
    let ring: Vec<&IslandStart> = starts.iter().filter(|s| s.layer_index == 40).collect();
    assert_eq!(ring.len(), 1);
    let [x, y, z] = ring[0].anchor;
    assert!(!ring[0].hanging.attached_below);
    let in_hole = x > 4.0 && x < 6.0 && y > 1.0 && y < 3.0;
    assert!(!in_hole && (3.0..=7.0).contains(&x) && (0.0..=4.0).contains(&y));
    assert!(close(z, 2.0, 1e-3), "{z}");
}

#[test]
fn overlapping_parts_read_as_one_solid() {
    let two = Model::default()
        .cuboid([0.0; 3], [3.0, 2.0, 1.0])
        .cuboid([2.0, 0.0, 0.0], [6.0, 2.0, 1.0]);
    let starts = two.starts();
    assert_eq!(starts.len(), 1);
    assert!(close(starts[0].first_area_mm2, 12.0, 0.5));
    let three = two.cuboid([1.0, 0.0, 0.5], [5.0, 2.0, 3.0]);
    assert_eq!(three.starts().len(), 1);
}

#[test]
fn a_mesh_wound_inward_reads_the_same() {
    assert_eq!(
        box_over_box().starts(),
        box_over_box().turned_inside_out().starts()
    );
}

#[test]
fn a_closed_cavity_is_air_and_its_ceiling_a_ledge() {
    let hollow = Model::default().cuboid([0.0; 3], [6.0; 3]).with(
        Model::default()
            .cuboid([1.0; 3], [5.0; 3])
            .turned_inside_out(),
    );
    let starts = hollow.starts();
    let found: Vec<(i32, bool)> = starts
        .iter()
        .map(|s| (s.layer_index, s.hanging.attached_below))
        .collect();
    assert_eq!(found, vec![(0, false), (100, true)]);

    let with_drip = hollow.cuboid([2.8, 2.8, 3.0], [3.2, 3.2, 5.0]);
    let starts = with_drip.starts();
    let found: Vec<(i32, bool)> = starts
        .iter()
        .map(|s| (s.layer_index, s.hanging.attached_below))
        .collect();
    assert_eq!(found, vec![(0, false), (60, false), (100, true)]);
    assert!(close(starts[1].hanging.rise_mm, 2.0, 1e-9));
}

#[test]
fn a_thin_standing_pillar_starts_nowhere() {
    let model = Model::default()
        .cuboid([0.0; 3], [4.0, 4.0, 1.0])
        .cuboid([1.8, 1.8, 1.0], [2.2, 2.2, 6.0]);
    assert_eq!(model.starts().len(), 1);
    let fine = ScanSettings {
        cell_mm: 0.035,
        ..settings()
    };
    assert_eq!(model.scan_with(&fine).len(), 1);
}

#[test]
fn a_thin_hanging_pillar_is_followed_up_to_the_slab() {
    let starts = Model::default()
        .cuboid([0.0; 3], [0.5, 0.5, 5.0])
        .cuboid([0.0, 0.0, 5.0], [4.0, 4.0, 6.0])
        .cuboid([1.75, 1.75, 2.0], [2.25, 2.25, 5.0])
        .starts();
    let drip: Vec<&IslandStart> = free(&starts)
        .into_iter()
        .filter(|s| s.layer_index == 40)
        .collect();
    assert_eq!(drip.len(), 1);
    let d = drip[0];
    assert!(close(d.first_area_mm2, 0.25, 0.1), "{}", d.first_area_mm2);
    assert!(close(d.growth_area_mm2, d.first_area_mm2, 1e-9));
    assert!(
        close(d.hanging.volume_mm3, 0.75, 0.2),
        "{}",
        d.hanging.volume_mm3
    );
    assert!(close(d.hanging.rise_mm, 3.0, 1e-9), "{}", d.hanging.rise_mm);
    assert!(
        starts
            .iter()
            .any(|s| s.layer_index == 100 && s.hanging.attached_below)
    );
}

/// `count` thin cone tips along x, `gap` apart, their apexes on cell
/// centres just over layer 20's bottom.
fn tips(count: usize, gap: f64) -> Model {
    (0..count).fold(Model::default(), |m, k| {
        m.tip([0.65 + gap * k as f64, 0.65, 1.01], 0.15, 0.6)
    })
}

fn total_first(starts: &[IslandStart]) -> f64 {
    starts.iter().map(|s| s.first_area_mm2).sum()
}

#[test]
fn specks_close_together_merge_in_pairs() {
    let single = tips(1, 0.4).starts();
    assert_eq!(single.len(), 1);
    assert!(single[0].growth_area_mm2 < 1.0);
    let starts = tips(10, 0.4).starts();
    assert_eq!(starts.len(), 5);
    for (n, s) in starts.iter().enumerate() {
        assert!(
            close(s.anchor[0], 0.65 + 0.8 * n as f64, 0.06),
            "{:?}",
            s.anchor
        );
        assert!(close(
            s.first_area_mm2,
            2.0 * single[0].first_area_mm2,
            1e-9
        ));
        assert!(close(
            s.growth_area_mm2,
            2.0 * single[0].growth_area_mm2,
            1e-9
        ));
    }
    assert!(close(
        total_first(&starts),
        10.0 * single[0].first_area_mm2,
        1e-9
    ));
    for (i, a) in starts.iter().enumerate() {
        for b in &starts[i + 1..] {
            let d = (a.anchor[0] - b.anchor[0]).hypot(a.anchor[1] - b.anchor[1]);
            assert!(d > 0.5 || (a.layer_index - b.layer_index).abs() > 2);
        }
    }
}

#[test]
fn specks_far_apart_stay_apart() {
    assert_eq!(tips(10, 0.75).starts().len(), 10);
}

#[test]
fn specks_layers_apart_stay_apart() {
    let three = Model::default()
        .tip([0.65, 0.65, 1.01], 0.15, 0.6)
        .tip([1.05, 0.65, 1.16], 0.15, 0.6)
        .starts();
    assert_eq!(three.len(), 2);
    assert_eq!(three[1].layer_index - three[0].layer_index, 3);
    let two = Model::default()
        .tip([0.65, 0.65, 1.01], 0.15, 0.6)
        .tip([1.05, 0.65, 1.11], 0.15, 0.6)
        .starts();
    assert_eq!(two.len(), 1);
}

#[test]
fn specks_never_chain() {
    let wide = |x: f64| Model::default().tip([x, 0.65, 1.01], 0.6, 0.6);
    let thin = |x: f64| Model::default().tip([x, 0.65, 1.01], 0.3, 0.6);
    let a_first = wide(0.65).with(thin(1.05)).with(thin(1.45)).starts();
    assert_eq!(a_first.len(), 2);
    assert!(close(a_first[0].anchor[0], 0.65, 0.06));
    let b_first = thin(0.65).with(wide(1.05)).with(thin(1.45)).starts();
    assert_eq!(b_first.len(), 1);
    assert!(close(b_first[0].anchor[0], 1.05, 0.06));
}

#[test]
fn a_big_start_never_takes_a_speck() {
    let starts = Model::default()
        .cuboid([0.0, 0.0, 1.0], [0.4, 12.5, 1.5])
        .tip([0.65, 6.25, 1.01], 0.3, 0.6)
        .starts();
    assert_eq!(starts.len(), 2);
    assert!(starts.iter().any(|s| s.growth_area_mm2 >= 4.5));
}

#[test]
fn two_models_in_one_mesh_start_apart() {
    let starts = Model::default()
        .cuboid([5.0, 0.0, 3.0], [7.0, 2.0, 4.0])
        .cuboid([0.0; 3], [2.0, 2.0, 1.0])
        .starts();
    assert_eq!(starts.len(), 2);
    assert_eq!((starts[0].layer_index, starts[1].layer_index), (0, 60));
    for s in &starts {
        assert!(!s.hanging.attached_below);
        assert!(close(s.hanging.volume_mm3, 4.0, 0.2));
    }
}

#[test]
fn following_may_stop_once_it_has_enough() {
    let starts = box_over_box().scan_with(&ScanSettings {
        hanging: HangingQuery {
            section_heights_mm: vec![0.5],
            volume_enough_mm3: 1.0,
        },
        ..settings()
    });
    let up = &starts[1];
    assert!(up.hanging.volume_mm3 >= 1.0);
    assert!(up.hanging.section_at(0.5).is_some());
}

fn busy_scene() -> Model {
    tips(10, 0.6)
        .cuboid([0.0; 3], [0.4, 1.0, 4.0])
        .cuboid([2.0, 0.0, 1.0], [2.6, 1.0, 2.0])
        .cuboid([0.0, 0.0, 2.0], [2.6, 1.0, 2.5])
        .prism(
            &[[10.0, 0.0], [15.0, 0.9], [15.0, 2.0], [10.0, 2.0]],
            3.0,
            5.0,
        )
}

#[test]
fn the_answer_does_not_depend_on_threads() {
    let scene = busy_scene();
    let one = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .expect("a one-thread pool");
    let alone_a = one.install(|| scene.starts());
    let alone_b = one.install(|| scene.starts());
    let shared_a = scene.starts();
    let shared_b = scene.starts();
    assert!(!alone_a.is_empty());
    assert_eq!(alone_a, alone_b);
    assert_eq!(alone_a, shared_a);
    assert_eq!(shared_a, shared_b);
    // Also from inside a rayon task, as the generator calls it.
    let (inside, _) = rayon::join(|| scene.starts(), || ());
    assert_eq!(inside, shared_a);
}

#[test]
fn cancelling_stops_the_scan_quickly() {
    let model = Model::default().cuboid([0.0; 3], [100.0, 100.0, 100.0]);
    let fine = ScanSettings {
        layer_height_mm: 0.01,
        cell_mm: 0.005,
        ..settings()
    };
    let begun = std::time::Instant::now();
    let after = std::time::Duration::from_millis(10);
    let cancel = move || begun.elapsed() > after;
    let control = ScanControl {
        cancel: Some(&cancel),
        progress: None,
    };
    let answer = scan(&model.positions, &model.triangles, &fine, &control);
    let late = begun.elapsed().saturating_sub(after);
    assert_eq!(answer, Err(ScanCancelled));
    assert!(late < std::time::Duration::from_millis(100), "{late:?}");
}

#[test]
fn progress_climbs_to_one_in_few_calls() {
    let seen = std::sync::Mutex::new(Vec::new());
    let tell = |f: f32| seen.lock().expect("not poisoned").push(f);
    let control = ScanControl {
        cancel: None,
        progress: Some(&tell),
    };
    let scene = busy_scene();
    let found = scan(&scene.positions, &scene.triangles, &settings(), &control);
    assert!(found.is_ok());
    let seen = seen.into_inner().expect("not poisoned");
    assert!(!seen.is_empty() && seen.len() <= 101, "{}", seen.len());
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(seen.last(), Some(&1.0));
}

/// Scan time per file, for comparing against another build: set
/// `BREAD_ISLANDS_TIMING_STL` to STL paths separated by `;`. Optional:
/// `BREAD_ISLANDS_TIMING_LAYER_MM` (0.05), `BREAD_ISLANDS_TIMING_CELL_MM`
/// (0.035), `BREAD_ISLANDS_TIMING_HOLD_MM` (0.05 × tan 38°),
/// `BREAD_ISLANDS_TIMING_SCALE` (1, multiplies every coordinate),
/// `BREAD_ISLANDS_TIMING_LIFT_MM` (unset: the model is left where it is;
/// set: its lowest point is put at that height),
/// `BREAD_ISLANDS_TIMING_RUNS` (3; the fastest is printed).
#[test]
#[ignore = "reads models named in BREAD_ISLANDS_TIMING_STL"]
fn scan_timing() {
    let var = |name: &str, default: f64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let layer = var("BREAD_ISLANDS_TIMING_LAYER_MM", 0.05);
    let settings = ScanSettings {
        layer_height_mm: layer,
        cell_mm: var("BREAD_ISLANDS_TIMING_CELL_MM", 0.035),
        hold_distance_mm: var(
            "BREAD_ISLANDS_TIMING_HOLD_MM",
            layer * 38f64.to_radians().tan(),
        ),
        hanging: HangingQuery {
            section_heights_mm: vec![1.5],
            volume_enough_mm3: 1.0,
        },
        ledges: true,
    };
    let scale = var("BREAD_ISLANDS_TIMING_SCALE", 1.0) as f32;
    let lift = std::env::var("BREAD_ISLANDS_TIMING_LIFT_MM")
        .ok()
        .and_then(|v| v.parse::<f32>().ok());
    let runs = var("BREAD_ISLANDS_TIMING_RUNS", 3.0).max(1.0) as usize;
    let paths = std::env::var("BREAD_ISLANDS_TIMING_STL").unwrap_or_default();
    for path in paths.split(';').filter(|p| !p.trim().is_empty()) {
        let Some((mut positions, triangles)) = read_stl(path.trim()) else {
            println!("{path}: not a readable STL");
            continue;
        };
        for p in &mut positions {
            *p = p.map(|v| v * scale);
        }
        if let Some(lift) = lift {
            let low = positions.iter().map(|p| p[2]).fold(f32::INFINITY, f32::min);
            for p in &mut positions {
                p[2] += lift - low;
            }
        }
        let mut best = std::time::Duration::MAX;
        let mut found = Vec::new();
        for _ in 0..runs {
            let begun = std::time::Instant::now();
            found = scan(&positions, &triangles, &settings, &ScanControl::default())
                .unwrap_or_default();
            best = best.min(begun.elapsed());
        }
        let loose = found.iter().filter(|s| !s.hanging.attached_below).count();
        println!(
            "{path}: {} triangles, {} starts ({loose} free), {:.3} s",
            triangles.len(),
            found.len(),
            best.as_secs_f64()
        );
    }
}

/// Positions and triangles.
type Soup = (Vec<[f32; 3]>, Vec<[u32; 3]>);

/// Reads a binary or text STL, one vertex per triangle corner.
fn read_stl(path: &str) -> Option<Soup> {
    let bytes = std::fs::read(path).ok()?;
    let mut positions = Vec::new();
    if bytes.len() >= 84 {
        let count = u32::from_le_bytes(bytes[80..84].try_into().ok()?) as usize;
        if 84 + count * 50 == bytes.len() {
            for t in 0..count {
                let at = 84 + t * 50 + 12;
                for v in 0..3 {
                    let mut p = [0f32; 3];
                    for (a, c) in p.iter_mut().enumerate() {
                        let o = at + v * 12 + a * 4;
                        *c = f32::from_le_bytes(bytes[o..o + 4].try_into().ok()?);
                    }
                    positions.push(p);
                }
            }
        }
    }
    if positions.is_empty() {
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if words.next() == Some("vertex") {
                let v: Vec<f32> = words.filter_map(|w| w.parse().ok()).collect();
                if v.len() == 3 {
                    positions.push([v[0], v[1], v[2]]);
                }
            }
        }
    }
    let triangles = (0..positions.len() as u32 / 3)
        .map(|t| [3 * t, 3 * t + 1, 3 * t + 2])
        .collect();
    Some((positions, triangles))
}

#[test]
fn leaving_ledges_out_keeps_the_free_starts_as_they_were() {
    // A ledge (layer 40) under a box hanging free over it.
    let model = Model::default()
        .cuboid([0.0; 3], [2.0, 2.0, 2.0])
        .cuboid([0.0, 0.0, 2.0], [4.0, 2.0, 2.5])
        .cuboid([0.0, 0.0, 3.5], [4.0, 2.0, 4.5]);
    let all = model.scan_with(&settings());
    assert!(all.iter().any(|s| s.hanging.attached_below));
    let free = model.scan_with(&ScanSettings {
        ledges: false,
        ..settings()
    });
    let kept: Vec<_> = all
        .into_iter()
        .filter(|s| !s.hanging.attached_below)
        .collect();
    assert!(!kept.is_empty());
    assert_eq!(free, kept);
}
