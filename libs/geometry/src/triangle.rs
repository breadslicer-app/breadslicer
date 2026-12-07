//! One triangle: where a ray crosses it, and its point nearest a point.

pub type V = [f64; 3];

pub(crate) fn sub(a: V, b: V) -> V {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn add(a: V, b: V) -> V {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn scale(a: V, s: f64) -> V {
    [a[0] * s, a[1] * s, a[2] * s]
}

pub(crate) fn dot(a: V, b: V) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross(a: V, b: V) -> V {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// How a ray treats a triangle's edges: `Open` counts a crossing only
/// strictly inside it; `Closed` counts its edges and corners too (so a ray
/// through a shared edge crosses both triangles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edges {
    Open,
    Closed,
}

/// Where the ray `origin + t·dir` crosses triangle `abc`: its `t`, and
/// whether it meets the side the triangle faces (its corners turning
/// counter-clockwise seen from there). `None` when it misses or runs along
/// the triangle's plane.
pub fn ray_crossing(origin: V, dir: V, [a, b, c]: [V; 3], edges: Edges) -> Option<(f64, bool)> {
    let e1 = sub(b, a);
    let e2 = sub(c, a);
    let p = cross(dir, e2);
    let det = dot(e1, p);
    let scale_of = dot(e1, e1).max(dot(e2, e2)) * dot(dir, dir).sqrt();
    if det.abs() <= scale_of * 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let s = sub(origin, a);
    let u = dot(s, p) * inv;
    let q = cross(s, e1);
    let v = dot(dir, q) * inv;
    let inside = match edges {
        Edges::Open => u > 0.0 && v > 0.0 && u + v < 1.0,
        Edges::Closed => {
            let tol = 1e-12;
            u >= -tol && v >= -tol && u + v <= 1.0 + tol
        }
    };
    if !inside {
        return None;
    }
    // det = -dir · (e1 × e2): positive when the ray comes against the
    // normal, onto the side the triangle faces.
    Some((dot(e2, q) * inv, det > 0.0))
}

/// [`ray_crossing`] with closed edges, and whether the crossing lies so
/// near an edge or corner that a ray a hair away could miss it.
pub(crate) fn ray_crossing_near_edge(origin: V, dir: V, [a, b, c]: [V; 3]) -> Option<(f64, bool)> {
    let e1 = sub(b, a);
    let e2 = sub(c, a);
    let p = cross(dir, e2);
    let det = dot(e1, p);
    let scale_of = dot(e1, e1).max(dot(e2, e2)) * dot(dir, dir).sqrt();
    if det.abs() <= scale_of * 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let s = sub(origin, a);
    let u = dot(s, p) * inv;
    let q = cross(s, e1);
    let v = dot(dir, q) * inv;
    let w = 1.0 - u - v;
    let tol = 1e-9;
    if u < -tol || v < -tol || w < -tol {
        return None;
    }
    Some((dot(e2, q) * inv, u.min(v).min(w) <= tol))
}

/// The point of triangle `abc` nearest `p`, found by which of its regions
/// (inside, an edge, a corner) `p` projects into.
pub fn nearest_on_triangle(p: V, [a, b, c]: [V; 3]) -> V {
    let ab = sub(b, a);
    let ac = sub(c, a);
    let ap = sub(p, a);
    let d1 = dot(ab, ap);
    let d2 = dot(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = sub(p, b);
    let d3 = dot(ab, bp);
    let d4 = dot(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return add(a, scale(ab, d1 / (d1 - d3)));
    }
    let cp = sub(p, c);
    let d5 = dot(ab, cp);
    let d6 = dot(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return add(a, scale(ac, d2 / (d2 - d6)));
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return add(b, scale(sub(c, b), w));
    }
    let denom = 1.0 / (va + vb + vc);
    add(a, add(scale(ab, vb * denom), scale(ac, vc * denom)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: [V; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];

    #[test]
    fn a_ray_down_meets_the_triangle_from_its_face() {
        let hit = ray_crossing([0.2, 0.2, 1.0], [0.0, 0.0, -1.0], T, Edges::Open).unwrap();
        assert!((hit.0 - 1.0).abs() < 1e-12);
        assert!(hit.1, "the normal points up, the ray comes down");
        let up = ray_crossing([0.2, 0.2, -1.0], [0.0, 0.0, 1.0], T, Edges::Open).unwrap();
        assert!(!up.1);
    }

    #[test]
    fn an_edge_counts_only_when_closed() {
        let on_edge = [0.5, 0.0, 1.0];
        assert!(ray_crossing(on_edge, [0.0, 0.0, -1.0], T, Edges::Open).is_none());
        assert!(ray_crossing(on_edge, [0.0, 0.0, -1.0], T, Edges::Closed).is_some());
        assert!(ray_crossing([2.0, 2.0, 1.0], [0.0, 0.0, -1.0], T, Edges::Closed).is_none());
    }

    #[test]
    fn nearest_points_fall_in_every_region() {
        let near = |p: V| nearest_on_triangle(p, T);
        let inside = near([0.2, 0.2, 5.0]);
        assert!((inside[0] - 0.2).abs() < 1e-12 && (inside[1] - 0.2).abs() < 1e-12);
        assert_eq!(inside[2], 0.0);
        assert_eq!(near([-1.0, -1.0, 0.0]), [0.0, 0.0, 0.0]);
        assert_eq!(near([2.0, -0.5, 0.0]), [1.0, 0.0, 0.0]);
        assert_eq!(near([0.5, -2.0, 1.0]), [0.5, 0.0, 0.0]);
        let hyp = near([1.0, 1.0, 0.0]);
        assert!((hyp[0] - 0.5).abs() < 1e-12 && (hyp[1] - 0.5).abs() < 1e-12);
    }
}
