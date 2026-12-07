// Derived from DragonFruit (Open Resin Alliance and contributors, AGPL-3.0-or-later,
// https://github.com/Open-Resin-Alliance/DragonFruit):
// `src/supports/Rafts/Crenelated/geometry/generateUnionedLineRaftMesh.ts`. See this
// crate's NOTICE.

//! A line raft: its beams (with a round joint at every root they reach) and
//! an optional rim, unioned into one outline and raised, sloped by the
//! chamfer; and which beams a model standing on the plate leaves room for.

use std::collections::HashMap;

use super::polygon_set_2d::{
    PolygonWithHoles, polygon_set_contains, polygon_set_to_shapes, ring_to_polygon,
    segment_distance_mm, union_polygon_sets,
};
use super::raft_body::inset_convex_polygon;
use super::raft_meshes::generate_chamfered_base_from_polygons;
use crate::rafts::crenelated::geometry::polygon_set_2d::PolygonError;
use bread_support_geom::geom::Vector2;
use bread_support_geom::geom::buffer_geometry::BufferGeometry;
use bread_support_geom::geom::extrude_geometry::{ExtrudeOptions, extrude_geometry};
use bread_support_geom::geom::math_utils::js_max;

/// How many sides the round joint at each end of a beam has.
const JOINT_SIDES: usize = 24;

/// A beam from `a` to `b` as a rectangle `width_mm` wide that ends at
/// them: the round joints there close it (#518).
fn build_beam_ring(a: Vector2, b: Vector2, width_mm: f64) -> Vec<Vector2> {
    let half = (width_mm / 2.0).max(0.001);
    let along = b.sub(a);
    let length = along.length();
    if !length.is_finite() || length < 1e-6 {
        return Vec::new();
    }
    let side = Vector2::new(-along.y / length, along.x / length);
    vec![
        a.add_scaled_vector(side, half),
        b.add_scaled_vector(side, half),
        b.add_scaled_vector(side, -half),
        a.add_scaled_vector(side, -half),
    ]
}

/// A disk as wide as a beam round `at`, turning the way a beam ring does.
fn build_joint_ring(at: Vector2, width_mm: f64) -> Vec<Vector2> {
    let r = js_max(0.001, width_mm / 2.0);
    (0..JOINT_SIDES)
        .map(|k| {
            let a = -std::f64::consts::TAU * k as f64 / JOINT_SIDES as f64;
            Vector2::new(at.x + r * a.cos(), at.y + r * a.sin())
        })
        .collect()
}

/// The beams a model's clearance leaves room for: neither end nor the
/// middle inside it, and no part closer than half a beam to its outline.
pub fn filter_line_raft_edges(
    edges: &[(Vector2, Vector2)],
    clearance: Option<&[PolygonWithHoles]>,
    beam_width_mm: f64,
) -> Vec<(Vector2, Vector2)> {
    let Some(clearance) = clearance.filter(|c| !c.is_empty()) else {
        return edges.to_vec();
    };
    let half = beam_width_mm.max(0.0) / 2.0;
    let sides: Vec<(Vector2, Vector2)> = clearance
        .iter()
        .flat_map(|p| std::iter::once(&p.outer).chain(&p.holes))
        .flat_map(|ring| (0..ring.len()).map(move |i| (ring[i], ring[(i + 1) % ring.len()])))
        .collect();
    edges
        .iter()
        .copied()
        .filter(|&(a, b)| {
            let middle = ((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
            let inside = [(a.x, a.y), (b.x, b.y), middle]
                .iter()
                .any(|&(x, y)| polygon_set_contains(clearance, x, y));
            !inside
                && sides.iter().all(|(c, d)| {
                    segment_distance_mm(a.x, a.y, b.x, b.y, c.x, c.y, d.x, d.y) > half
                })
        })
        .collect()
}

/// A point this close to a cap's edge lies on it, mm.
const ON_EDGE_MM: f64 = 1e-5;

/// SoulCrafted: splits the flat faces (the caps) of `g` where a point of the
/// mesh lies on one of their outer edges (an edge no other cap face holds). Beams on one line (a grid lays them so)
/// leave holes in the union with sides on that line, and earcut runs one cap
/// edge past their corners while the walls stop there: a T in the mesh, open
/// edges the slicer refuses. A split face becomes a fan about its centre, so
/// every edge on the line meets one of the walls'. The geometry comes out
/// without an index, uvs or groups; only its positions are read.
fn split_at_t_junctions(g: &mut BufferGeometry) {
    let Some(position) = g.position.take() else {
        return;
    };
    let corners: Vec<[f32; 3]> = match &g.index {
        Some(index) => index
            .iter()
            .map(|&i| {
                let i = i as usize * 3;
                [position[i], position[i + 1], position[i + 2]]
            })
            .collect(),
        None => position
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| [p[0], p[1], p[2]])
            .collect(),
    };
    // Every point once, by cell and by height.
    let cell = |v: f64| (v / CELL_MM).floor() as i64;
    const CELL_MM: f64 = 1.0;
    let mut grid: HashMap<(i64, i64, u32), Vec<[f32; 3]>> = HashMap::new();
    for p in &corners {
        let points = grid
            .entry((cell(f64::from(p[0])), cell(f64::from(p[1])), p[2].to_bits()))
            .or_default();
        if !points.contains(p) {
            points.push(*p);
        }
    }
    // How many flat faces hold each edge: one shared by two lies inside a
    // cap, and splitting it on one side only would open it.
    let key = |a: [f32; 3], b: [f32; 3]| {
        let (a, b) = (a.map(f32::to_bits), b.map(f32::to_bits));
        if a <= b { (a, b) } else { (b, a) }
    };
    let mut cap_edges: HashMap<([u32; 3], [u32; 3]), u32> = HashMap::new();
    for t in corners.as_chunks::<3>().0 {
        let [a, b, c] = *t;
        if a[2] == b[2] && b[2] == c[2] {
            for (p, q) in [(a, b), (b, c), (c, a)] {
                *cap_edges.entry(key(p, q)).or_default() += 1;
            }
        }
    }
    let on_edge = |a: [f32; 3], b: [f32; 3], own: [f32; 3]| -> Vec<(f64, [f32; 3])> {
        if cap_edges.get(&key(a, b)).is_some_and(|&n| n > 1) {
            return Vec::new();
        }
        let (ax, ay) = (f64::from(a[0]), f64::from(a[1]));
        let (dx, dy) = (f64::from(b[0]) - ax, f64::from(b[1]) - ay);
        let len2 = dx * dx + dy * dy;
        if len2 <= 0.0 {
            return Vec::new();
        }
        let len = len2.sqrt();
        let mut found = Vec::new();
        let (x0, x1) = (cell(ax.min(ax + dx)), cell(ax.max(ax + dx)));
        let (y0, y1) = (cell(ay.min(ay + dy)), cell(ay.max(ay + dy)));
        for cx in x0..=x1 {
            for cy in y0..=y1 {
                let Some(points) = grid.get(&(cx, cy, a[2].to_bits())) else {
                    continue;
                };
                for p in points {
                    // The face's own third corner never splits it: on a
                    // sliver it lies almost on the edge across.
                    if *p == a || *p == b || *p == own {
                        continue;
                    }
                    let (px, py) = (f64::from(p[0]) - ax, f64::from(p[1]) - ay);
                    let t = (px * dx + py * dy) / len2;
                    if t > 0.0 && t < 1.0 && (px * dy - py * dx).abs() / len <= ON_EDGE_MM {
                        found.push((t, *p));
                    }
                }
            }
        }
        found.sort_by(|x, y| x.0.total_cmp(&y.0));
        found
    };
    let mut out: Vec<f32> = Vec::with_capacity(position.len());
    for t in corners.as_chunks::<3>().0 {
        let [a, b, c] = *t;
        let flat = a[2] == b[2] && b[2] == c[2];
        let mut rims: Vec<Vec<(f64, [f32; 3])>> = if flat {
            vec![on_edge(a, b, c), on_edge(b, c, a), on_edge(c, a, b)]
        } else {
            Vec::new()
        };
        // A point lies on one edge only: on a sliver two edges nearly
        // overlap, and the same point is found on both (#435).
        let mut seen: Vec<[f32; 3]> = Vec::new();
        for rim in &mut rims {
            rim.retain(|(_, p)| {
                let new = !seen.contains(p);
                seen.push(*p);
                new
            });
        }
        if rims.iter().all(Vec::is_empty) {
            for p in [a, b, c] {
                out.extend_from_slice(&p);
            }
            continue;
        }
        let corners = [a, b, c];
        let busy: Vec<usize> = (0..3).filter(|&k| !rims[k].is_empty()).collect();
        if let [edge] = busy[..] {
            // Points on one edge: a fan about the corner across from it,
            // which stands off their line (a fan about the centre of a
            // sliver may fall on them).
            let opposite = corners[(edge + 2) % 3];
            let mut line = vec![corners[edge]];
            line.extend(rims[edge].iter().map(|&(_, p)| p));
            line.push(corners[(edge + 1) % 3]);
            for w in line.windows(2) {
                for p in [opposite, w[0], w[1]] {
                    out.extend_from_slice(&p);
                }
            }
            continue;
        }
        let mut ring = Vec::new();
        for (corner, rim) in corners.into_iter().zip(&rims) {
            ring.push(corner);
            ring.extend(rim.iter().map(|&(_, p)| p));
        }
        let centre = [0, 1, 2].map(|k| (a[k] + b[k] + c[k]) / 3.0);
        for k in 0..ring.len() {
            for p in [centre, ring[k], ring[(k + 1) % ring.len()]] {
                out.extend_from_slice(&p);
            }
        }
    }
    g.position = Some(out);
    g.index = None;
    g.normal = None;
    g.uv = None;
    g.groups.clear();
}

/// The line raft over `edges`: beams `width_mm` wide (with their joints)
/// and the rim inside `border_profile`, unioned and raised `height_mm`;
/// sloped by `chamfer_angle_deg` when it is under 90°.
pub fn generate_unioned_line_raft_mesh(
    edges: &[(Vector2, Vector2)],
    width_mm: f64,
    height_mm: f64,
    border_profile: Option<&[Vector2]>,
    chamfer_angle_deg: Option<f64>,
) -> Result<BufferGeometry, PolygonError> {
    let width = js_max(0.001, width_mm);
    let height = js_max(0.001, height_mm);
    let mut subjects: Vec<PolygonWithHoles> = Vec::new();
    let mut joints: Vec<Vector2> = Vec::new();
    for &(a, b) in edges {
        let ring = build_beam_ring(a, b, width);
        if ring.len() >= 3 {
            subjects.push(ring_to_polygon(ring));
            for end in [a, b] {
                if !joints.iter().any(|j| j.sub(end).length() < 1e-6) {
                    joints.push(end);
                }
            }
        }
    }
    for at in joints {
        subjects.push(ring_to_polygon(build_joint_ring(at, width)));
    }
    if let Some(border) = border_profile.filter(|b| b.len() >= 3) {
        let inner = inset_convex_polygon(border, width);
        if inner.len() >= 3 {
            subjects.push(PolygonWithHoles {
                outer: border.to_vec(),
                holes: vec![inner],
            });
        }
    }
    if subjects.is_empty() {
        return Ok(BufferGeometry::default());
    }
    let mut polys = union_polygon_sets(&subjects)?;
    if polys.is_empty() {
        return Ok(BufferGeometry::default());
    }
    let extrude = |polys: &[PolygonWithHoles]| {
        let mut g = extrude_geometry(
            &polygon_set_to_shapes(polys),
            ExtrudeOptions {
                depth: height,
                steps: 1,
            },
        );
        split_at_t_junctions(&mut g);
        g.compute_vertex_normals();
        g
    };
    let use_chamfer = chamfer_angle_deg.is_some_and(|a| a.is_finite() && a < 89.999);
    let Some(angle) = chamfer_angle_deg.filter(|_| use_chamfer) else {
        return Ok(extrude(&polys));
    };
    // `generateChamferedBaseFromPolygons` hands the set to earcut, which may
    // trim its rings in place before the fallback extrusion reads them.
    let mut chamfered = generate_chamfered_base_from_polygons(&mut polys, height, angle);
    if chamfered.vertex_count() > 0 {
        split_at_t_junctions(&mut chamfered);
        chamfered.compute_vertex_normals();
        return Ok(chamfered);
    }
    Ok(extrude(&polys))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #518: where beams meet, nothing sticks out past half a line's width
    /// from them: the joints are round, not the beams' square ends.
    #[test]
    fn beams_meet_in_round_joints_with_no_corners_out() {
        let n = |x: f64, y: f64| Vector2::new(x, y);
        // Three beams meeting at the origin at uneven angles, and a fourth
        // from one of their far ends.
        let edges = [
            (n(0.0, 0.0), n(10.0, 0.0)),
            (n(0.0, 0.0), n(-4.0, 9.0)),
            (n(0.0, 0.0), n(-7.0, -6.0)),
            (n(10.0, 0.0), n(14.0, 8.0)),
        ];
        let width = 1.5;
        let mesh = generate_unioned_line_raft_mesh(&edges, width, 0.6, None, None).unwrap();
        let points = mesh.position.as_ref().expect("a mesh");
        assert!(!points.is_empty());
        let seg = |p: Vector2, a: Vector2, b: Vector2| {
            let d = b.sub(a);
            let t =
                (((p.x - a.x) * d.x + (p.y - a.y) * d.y) / (d.x * d.x + d.y * d.y)).clamp(0.0, 1.0);
            (p.x - a.x - d.x * t).hypot(p.y - a.y - d.y * t)
        };
        let mut farthest: f64 = 0.0;
        for p in points.as_chunks::<3>().0 {
            let at = n(f64::from(p[0]), f64::from(p[1]));
            let near = edges
                .iter()
                .map(|&(a, b)| seg(at, a, b))
                .fold(f64::MAX, f64::min);
            farthest = farthest.max(near);
        }
        assert!(farthest <= width / 2.0 + 1e-3, "{farthest}");
    }

    /// Edges of `points` (three floats per corner) used by one face only,
    /// with corners told apart by their position.
    fn open_edges(points: &[f32]) -> usize {
        let key = |p: &[f32; 3]| p.map(f32::to_bits);
        let mut count: HashMap<([u32; 3], [u32; 3]), i32> = HashMap::new();
        for t in points.as_chunks::<9>().0 {
            let corners = [[t[0], t[1], t[2]], [t[3], t[4], t[5]], [t[6], t[7], t[8]]];
            for k in 0..3 {
                let (a, b) = (key(&corners[k]), key(&corners[(k + 1) % 3]));
                *count.entry((a.min(b), a.max(b))).or_default() += 1;
            }
        }
        count.values().filter(|&&n| n == 1).count()
    }

    /// #530: beams on a 7 mm grid with diagonals leave holes whose sides lie
    /// on the same line; the raft still closes, so the slicer takes it.
    #[test]
    fn beams_on_one_line_still_make_a_closed_raft() {
        let n = |x: f64, y: f64| Vector2::new(x, y);
        let mut edges = Vec::new();
        for i in 0..4 {
            for j in 0..3 {
                let (x, y) = (7.0 * f64::from(i), 7.0 * f64::from(j));
                if i < 3 {
                    edges.push((n(x, y), n(x + 7.0, y)));
                }
                if j < 2 {
                    edges.push((n(x, y), n(x, y + 7.0)));
                }
                if i < 3 && j < 2 && (i + j) % 2 == 0 {
                    edges.push((n(x, y), n(x + 7.0, y + 7.0)));
                }
            }
        }
        for chamfer in [None, Some(45.0)] {
            let mesh = generate_unioned_line_raft_mesh(&edges, 1.5, 0.6, None, chamfer).unwrap();
            let points = mesh.position.as_ref().expect("a mesh");
            assert!(!points.is_empty());
            assert_eq!(open_edges(points), 0, "chamfer {chamfer:?}");
        }
    }
}
