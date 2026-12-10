//! A tree of boxes over a mesh's triangles, and the questions asked of it.
//!
//! Built top down: each box splits where the surface-area cost of its two
//! halves is least, tried at a few planes per axis over the triangles'
//! centres. Big boxes build their halves on separate cores. The tree is
//! stored depth first (a box's first half right after it), and every leaf's
//! triangles are copied next to each other in that order, so a query walks
//! memory forwards. The result is the same every run.

use rayon::prelude::*;

use crate::triangle::{
    Edges, V, dot, nearest_on_triangle, ray_crossing_near_edge, ray_crossing_with_len,
    segment_triangle_within, sub,
};

/// Fixed-capacity traversal stack avoiding heap allocations on BVH queries.
struct SmallStack<T: Copy, const N: usize> {
    buf: [T; N],
    len: usize,
    overflow: Vec<T>,
}

impl<T: Copy, const N: usize> SmallStack<T, N> {
    #[inline]
    fn new(zero: T) -> Self {
        Self {
            buf: [zero; N],
            len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, value: T) {
        if self.len < N {
            self.buf[self.len] = value;
            self.len += 1;
        } else {
            self.overflow.push(value);
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<T> {
        if let Some(v) = self.overflow.pop() {
            return Some(v);
        }
        if self.len > 0 {
            self.len -= 1;
            Some(self.buf[self.len])
        } else {
            None
        }
    }
}

/// At most this many triangles in a leaf.
const LEAF: usize = 4;
/// Planes tried per axis.
const PLANES: usize = 12;
/// Boxes with more triangles than this build their halves in parallel.
const PARALLEL_FROM: usize = 8192;

/// A box: `[min x, min y, min z, max x, max y, max z]`.
type Box6 = [f32; 6];

#[derive(Debug, Clone, Copy)]
struct Node {
    bounds: Box6,
    /// A leaf: its first triangle; a box: how many nodes past it its second
    /// half starts (its first half is the next node).
    at: u32,
    /// A leaf: how many triangles; a box: 0.
    count: u32,
}

/// The tree, with its own copy of the triangles.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    nodes: Vec<Node>,
    /// The triangles in leaf order.
    corners: Vec<[[f32; 3]; 3]>,
    /// The mesh's number of each of them.
    faces: Vec<u32>,
}

/// Where a ray crossed the mesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub t: f64,
    pub face: u32,
    /// It met the side the face faces.
    pub front: bool,
}

/// The mesh's point nearest a point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Near {
    pub distance: f64,
    pub point: V,
    pub face: u32,
}

impl Tree {
    /// The tree over the triangles `triangles` of `positions`. Triangles
    /// with a corner out of range or not finite are left out.
    pub fn new(positions: &[[f32; 3]], triangles: &[[u32; 3]]) -> Self {
        let mut items: Vec<Item> = triangles
            .par_iter()
            .enumerate()
            .filter_map(|(face, t)| {
                let corners = [
                    *positions.get(t[0] as usize)?,
                    *positions.get(t[1] as usize)?,
                    *positions.get(t[2] as usize)?,
                ];
                if corners.iter().flatten().any(|v| !v.is_finite()) {
                    return None;
                }
                let mut b = EMPTY;
                for c in &corners {
                    grow(&mut b, *c);
                }
                Some(Item {
                    bounds: b,
                    centre: [
                        (b[0] + b[3]) * 0.5,
                        (b[1] + b[4]) * 0.5,
                        (b[2] + b[5]) * 0.5,
                    ],
                    face: face as u32,
                })
            })
            .collect();
        if items.is_empty() {
            return Self::default();
        }
        let nodes = build(&mut items, 0);
        let (corners, faces): (Vec<[[f32; 3]; 3]>, Vec<u32>) = items
            .par_iter()
            .map(|it| {
                let t = triangles[it.face as usize];
                (t.map(|i| positions[i as usize]), it.face)
            })
            .unzip();
        Self {
            nodes,
            corners,
            faces,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The box round every triangle: `[min x, min y, min z, max x, max y,
    /// max z]`.
    pub fn bounds(&self) -> Option<[f32; 6]> {
        self.nodes.first().map(|n| n.bounds)
    }

    pub fn triangle_count(&self) -> usize {
        self.faces.len()
    }

    /// Memory held on the heap (bytes).
    pub fn heap_bytes(&self) -> usize {
        self.nodes.capacity() * size_of::<Node>()
            + self.corners.capacity() * size_of::<[[f32; 3]; 3]>()
            + self.faces.capacity() * 4
    }

    fn triangle(&self, k: usize) -> [V; 3] {
        self.corners[k].map(|c| c.map(f64::from))
    }

    /// Every crossing of the ray `origin + t·dir` with `t` in `near..=far`,
    /// nearest first (ties by face).
    pub fn hits(&self, origin: V, dir: V, near: f64, far: f64, edges: Edges) -> Vec<Hit> {
        let mut out = Vec::new();
        self.walk_ray(
            origin,
            dir,
            [near, far],
            false,
            |k, t, front| {
                out.push(Hit {
                    t,
                    face: self.faces[k],
                    front,
                });
                far
            },
            edges,
        );
        out.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.face.cmp(&b.face)));
        out
    }

    /// The nearest crossing of the ray with `t` in `near..=far`.
    pub fn first_hit(&self, origin: V, dir: V, near: f64, far: f64, edges: Edges) -> Option<Hit> {
        let mut best: Option<Hit> = None;
        self.walk_ray(
            origin,
            dir,
            [near, far],
            true,
            |k, t, front| {
                let face = self.faces[k];
                if best.is_none_or(|b| t < b.t || (t == b.t && face < b.face)) {
                    best = Some(Hit { t, face, front });
                }
                best.map_or(far, |b| b.t)
            },
            edges,
        );
        best
    }

    /// Whether any front-facing crossing of the ray lies in `near..=far`.
    pub fn any_front_hit(&self, origin: V, dir: V, near: f64, far: f64, edges: Edges) -> bool {
        if self.nodes.is_empty() {
            return false;
        }
        let inv = dir.map(|d| 1.0 / d);
        let dir_len = dot(dir, dir).sqrt();
        let mut stack = SmallStack::<u32, 64>::new(0);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if !box_meets_ray(&node.bounds, origin, inv, near, far) {
                continue;
            }
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    if let Some((t, front)) =
                        ray_crossing_with_len(origin, dir, dir_len, self.triangle(k), edges)
                        && front
                        && t >= near
                        && t <= far
                    {
                        return true;
                    }
                }
            } else {
                stack.push(i + node.at);
                stack.push(i + 1);
            }
        }
        false
    }

    /// How many times the ray from `origin` (t > 0) crosses the mesh.
    pub fn crossings(&self, origin: V, dir: V, edges: Edges) -> usize {
        let mut n = 0;
        self.walk_ray(
            origin,
            dir,
            [0.0, f64::INFINITY],
            false,
            |_, _, _| {
                n += 1;
                f64::INFINITY
            },
            edges,
        );
        n
    }

    /// Whether `p` lies inside a closed mesh: an odd number of crossings
    /// along most of three skewed directions (so a ray grazing an edge on
    /// one does not decide it).
    pub fn inside(&self, p: V) -> bool {
        const DIRS: [V; 3] = [
            // (1, g, g²) over 2g, g the golden ratio, and two turns of it:
            // irrational, so no ray runs along a grid-aligned edge.
            [0.309_017, 0.5, 0.809_017],
            [-0.809_017, 0.309_017, 0.5],
            [0.5, -0.809_017, 0.309_017],
        ];
        // One ray decides unless it grazes an edge or a corner.
        if let Some(odd) = self.clean_parity(p, DIRS[0]) {
            return odd;
        }
        let odd = |d: V| self.crossings(p, d, Edges::Open) % 2 == 1;
        let (a, b) = (odd(DIRS[1]), odd(DIRS[2]));
        if a == b { a } else { odd(DIRS[0]) }
    }

    /// Whether the ray from `p` along `dir` crosses the mesh an odd number of
    /// times, or `None` when a crossing lies on an edge or a corner.
    fn clean_parity(&self, p: V, dir: V) -> Option<bool> {
        if self.nodes.is_empty() {
            return Some(false);
        }
        let inv = dir.map(|d| 1.0 / d);
        let dir_len = dot(dir, dir).sqrt();
        let mut odd = false;
        let mut stack = SmallStack::<u32, 64>::new(0);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if !box_meets_ray(&node.bounds, p, inv, 0.0, f64::INFINITY) {
                continue;
            }
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    if let Some((t, edge)) =
                        ray_crossing_near_edge(p, dir, dir_len, self.triangle(k))
                        && t > 0.0
                    {
                        if edge {
                            return None;
                        }
                        odd = !odd;
                    }
                }
            } else {
                stack.push(i + node.at);
                stack.push(i + 1);
            }
        }
        Some(odd)
    }

    /// Walks the boxes the ray passes through; `found(k, t, front)` is told
    /// each crossing and answers how far the ray still needs to look.
    fn walk_ray(
        &self,
        origin: V,
        dir: V,
        span: [f64; 2],
        ordered: bool,
        mut found: impl FnMut(usize, f64, bool) -> f64,
        edges: Edges,
    ) {
        if self.nodes.is_empty() {
            return;
        }
        let [near, far] = span;
        let inv = dir.map(|d| 1.0 / d);
        let dir_len = dot(dir, dir).sqrt();
        let mut reach = far;
        let mut stack = SmallStack::<u32, 64>::new(0);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if !box_meets_ray(&node.bounds, origin, inv, near, reach) {
                continue;
            }
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    if let Some((t, front)) =
                        ray_crossing_with_len(origin, dir, dir_len, self.triangle(k), edges)
                        && t >= near
                        && t <= reach
                    {
                        reach = found(k, t, front);
                    }
                }
            } else if !ordered {
                stack.push(i + node.at);
                stack.push(i + 1);
            } else {
                // The half nearer along the ray first; skip missed halves.
                let (a, b) = (i + 1, i + node.at);
                let (da, db) = (
                    box_entry(&self.nodes[a as usize].bounds, origin, inv),
                    box_entry(&self.nodes[b as usize].bounds, origin, inv),
                );
                if da <= db {
                    if db <= reach {
                        stack.push(b);
                    }
                    if da <= reach {
                        stack.push(a);
                    }
                } else {
                    if da <= reach {
                        stack.push(a);
                    }
                    if db <= reach {
                        stack.push(b);
                    }
                }
            }
        }
    }

    /// Whether any triangle of the mesh lies within `max` of `p`.
    pub fn any_within(&self, p: V, max: f64) -> bool {
        if self.nodes.is_empty() || max < 0.0 {
            return false;
        }
        let r2 = max * max;
        let root_d2 = box_distance2(&self.nodes[0].bounds, p);
        if root_d2 > r2 {
            return false;
        }
        let mut stack = SmallStack::<u32, 64>::new(0);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    let e = sub(nearest_on_triangle(p, self.triangle(k)), p);
                    if dot(e, e) <= r2 {
                        return true;
                    }
                }
            } else {
                let (a, b) = (i + 1, i + node.at);
                let da = box_distance2(&self.nodes[a as usize].bounds, p);
                let db = box_distance2(&self.nodes[b as usize].bounds, p);
                if da <= db {
                    if db <= r2 {
                        stack.push(b);
                    }
                    if da <= r2 {
                        stack.push(a);
                    }
                } else {
                    if da <= r2 {
                        stack.push(a);
                    }
                    if db <= r2 {
                        stack.push(b);
                    }
                }
            }
        }
        false
    }

    /// Whether any triangle of the mesh lies within `radius` of segment `a..b`.
    pub fn segment_within(&self, a: V, b: V, radius: f64) -> bool {
        if self.nodes.is_empty() || radius < 0.0 {
            return false;
        }
        let ab = sub(b, a);
        let ab_len = dot(ab, ab).sqrt();
        if ab_len <= 1e-12 {
            return self.any_within(a, radius);
        }
        let r2 = radius * radius;
        let inv = ab.map(|d| 1.0 / d);
        let seg_lo = [
            a[0].min(b[0]) - radius,
            a[1].min(b[1]) - radius,
            a[2].min(b[2]) - radius,
        ];
        let seg_hi = [
            a[0].max(b[0]) + radius,
            a[1].max(b[1]) + radius,
            a[2].max(b[2]) + radius,
        ];
        // Where along the segment (0 at `a`) it enters the box grown by
        // `radius`, or `None` when it misses it.
        let meets = |box6: &Box6| -> Option<f64> {
            if f64::from(box6[3]) < seg_lo[0]
                || f64::from(box6[0]) > seg_hi[0]
                || f64::from(box6[4]) < seg_lo[1]
                || f64::from(box6[1]) > seg_hi[1]
                || f64::from(box6[5]) < seg_lo[2]
                || f64::from(box6[2]) > seg_hi[2]
            {
                return None;
            }
            box_meets_expanded_segment(box6, a, inv, radius)
        };
        if meets(&self.nodes[0].bounds).is_none() {
            return false;
        }
        // A triangle whose box misses the segment's grown box is farther
        // than `radius` (the corners are exact in f64; the slack only keeps
        // more).
        let cull_lo = seg_lo.map(|v| v - 1e-6);
        let cull_hi = seg_hi.map(|v| v + 1e-6);
        let mut stack = SmallStack::<u32, 64>::new(0);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    let c = &self.corners[k];
                    let off = (0..3).any(|ax| {
                        let lo = c[0][ax].min(c[1][ax]).min(c[2][ax]);
                        let hi = c[0][ax].max(c[1][ax]).max(c[2][ax]);
                        f64::from(hi) < cull_lo[ax] || f64::from(lo) > cull_hi[ax]
                    });
                    if off {
                        continue;
                    }
                    if segment_triangle_within(a, b, ab, ab_len, self.triangle(k), r2) {
                        return true;
                    }
                }
            } else {
                // The half the segment enters first (nearest `a`) is walked
                // first: a hit near `a` ends the walk soonest.
                let (c0, c1) = (i + 1, i + node.at);
                let t0 = meets(&self.nodes[c0 as usize].bounds);
                let t1 = meets(&self.nodes[c1 as usize].bounds);
                match (t0, t1) {
                    (Some(d0), Some(d1)) => {
                        if d1 < d0 {
                            stack.push(c0);
                            stack.push(c1);
                        } else {
                            stack.push(c1);
                            stack.push(c0);
                        }
                    }
                    (Some(_), None) => stack.push(c0),
                    (None, Some(_)) => stack.push(c1),
                    (None, None) => {}
                }
            }
        }
        false
    }

    /// The mesh's point nearest `p`, if one lies within `max` of it.
    pub fn nearest(&self, p: V, max: f64) -> Option<Near> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut best: Option<(V, u32)> = None;
        let mut reach2 = max * max;
        let root_d2 = box_distance2(&self.nodes[0].bounds, p);
        if root_d2 > reach2 {
            return None;
        }
        let mut stack = SmallStack::<(f64, u32), 64>::new((0.0, 0));
        stack.push((root_d2, 0));
        while let Some((d2, i)) = stack.pop() {
            if d2 > reach2 {
                continue;
            }
            let node = self.nodes[i as usize];
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    let q = nearest_on_triangle(p, self.triangle(k));
                    let e = sub(q, p);
                    let dd = dot(e, e);
                    let face = self.faces[k];
                    if dd < reach2
                        || (dd == reach2 && best.is_some_and(|(_, bf)| face < bf))
                        || (dd <= reach2 && best.is_none())
                    {
                        reach2 = dd;
                        best = Some((q, face));
                    }
                }
            } else {
                let (a, b) = (i + 1, i + node.at);
                let da = box_distance2(&self.nodes[a as usize].bounds, p);
                let db = box_distance2(&self.nodes[b as usize].bounds, p);
                // The nearer half is popped first; prune halves beyond `reach2`.
                if da <= db {
                    if db <= reach2 {
                        stack.push((db, b));
                    }
                    if da <= reach2 {
                        stack.push((da, a));
                    }
                } else {
                    if da <= reach2 {
                        stack.push((da, a));
                    }
                    if db <= reach2 {
                        stack.push((db, b));
                    }
                }
            }
        }
        best.map(|(point, face)| Near {
            distance: reach2.sqrt(),
            point,
            face,
        })
    }

    /// Every triangle within `radius` of `p`, with its distance, in no
    /// particular order.
    pub fn within(&self, p: V, radius: f64, mut visit: impl FnMut(u32, f64)) {
        if self.nodes.is_empty() {
            return;
        }
        let r2 = radius * radius;
        if box_distance2(&self.nodes[0].bounds, p) > r2 {
            return;
        }
        let mut stack = SmallStack::<u32, 64>::new(0);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    let e = sub(nearest_on_triangle(p, self.triangle(k)), p);
                    let dd = dot(e, e);
                    if dd <= r2 {
                        visit(self.faces[k], dd.sqrt());
                    }
                }
            } else {
                let (a, b) = (i + 1, i + node.at);
                if box_distance2(&self.nodes[b as usize].bounds, p) <= r2 {
                    stack.push(b);
                }
                if box_distance2(&self.nodes[a as usize].bounds, p) <= r2 {
                    stack.push(a);
                }
            }
        }
    }
}

const EMPTY: Box6 = [
    f32::INFINITY,
    f32::INFINITY,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NEG_INFINITY,
    f32::NEG_INFINITY,
];

fn grow(b: &mut Box6, p: [f32; 3]) {
    for k in 0..3 {
        b[k] = b[k].min(p[k]);
        b[k + 3] = b[k + 3].max(p[k]);
    }
}

fn join(a: &Box6, b: &Box6) -> Box6 {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].min(b[2]),
        a[3].max(b[3]),
        a[4].max(b[4]),
        a[5].max(b[5]),
    ]
}

fn area(b: &Box6) -> f32 {
    let (x, y, z) = (b[3] - b[0], b[4] - b[1], b[5] - b[2]);
    if x < 0.0 {
        return 0.0;
    }
    2.0 * (x * y + y * z + z * x)
}

fn box_distance2(b: &Box6, p: V) -> f64 {
    let mut d = 0.0;
    for k in 0..3 {
        let lo = f64::from(b[k]);
        let hi = f64::from(b[k + 3]);
        let e = if p[k] < lo {
            lo - p[k]
        } else if p[k] > hi {
            p[k] - hi
        } else {
            0.0
        };
        d += e * e;
    }
    d
}

/// Conservative slab test for a segment `origin + t·dir` (`t in 0..=1`)
/// against `b` expanded by `radius` on all sides: where the segment enters
/// it (in `0..=1`), or `None` when it misses it.
fn box_meets_expanded_segment(b: &Box6, origin: V, inv: V, radius: f64) -> Option<f64> {
    let pad = radius + 1e-6;
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for k in 0..3 {
        let t0 = (f64::from(b[k]) - pad - origin[k]) * inv[k];
        let t1 = (f64::from(b[k + 3]) + pad - origin[k]) * inv[k];
        let (a, z) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
        if a.is_nan() || z.is_nan() {
            continue;
        }
        lo = lo.max(a);
        hi = hi.min(z);
        if lo > hi {
            return None;
        }
    }
    Some(lo)
}

/// The slab test, with a hair of slack so a ray along a box's face still
/// counts.
fn box_meets_ray(b: &Box6, origin: V, inv: V, near: f64, far: f64) -> bool {
    let (mut lo, mut hi) = (near, far);
    for k in 0..3 {
        let t0 = (f64::from(b[k]) - 1e-6 - origin[k]) * inv[k];
        let t1 = (f64::from(b[k + 3]) + 1e-6 - origin[k]) * inv[k];
        let (a, z) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
        // NaN (a zero direction on a face) keeps the box.
        if a.is_nan() || z.is_nan() {
            continue;
        }
        lo = lo.max(a);
        hi = hi.min(z);
        if lo > hi {
            return false;
        }
    }
    true
}

/// Where the ray enters the box (for ordering halves); infinite if never.
fn box_entry(b: &Box6, origin: V, inv: V) -> f64 {
    let mut lo = f64::NEG_INFINITY;
    let mut hi = f64::INFINITY;
    for k in 0..3 {
        let t0 = (f64::from(b[k]) - origin[k]) * inv[k];
        let t1 = (f64::from(b[k + 3]) - origin[k]) * inv[k];
        let (a, z) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
        if a.is_nan() || z.is_nan() {
            continue;
        }
        lo = lo.max(a);
        hi = hi.min(z);
    }
    if lo > hi { f64::INFINITY } else { lo }
}

#[derive(Clone, Copy)]
struct Item {
    bounds: Box6,
    centre: [f32; 3],
    face: u32,
}

/// The nodes of the tree over `items` (reordering them), depth first;
/// `offset` is where `items` starts in the whole list.
fn build(items: &mut [Item], offset: usize) -> Vec<Node> {
    let mut nodes = Vec::with_capacity(items.len() / 2 + 1);
    build_into(items, offset, &mut nodes);
    nodes
}

fn build_into(items: &mut [Item], offset: usize, nodes: &mut Vec<Node>) {
    let n = items.len();
    let (bounds, centres) = if n > PARALLEL_FROM {
        items.par_chunks(16_384).map(bounds_of).reduce(
            || (EMPTY, EMPTY),
            |a, b| (join(&a.0, &b.0), join(&a.1, &b.1)),
        )
    } else {
        bounds_of(items)
    };
    if n <= LEAF {
        nodes.push(Node {
            bounds,
            at: offset as u32,
            count: n as u32,
        });
        return;
    }
    let mid = cut(items, &centres);
    let me = nodes.len();
    nodes.push(Node {
        bounds,
        at: 0,
        count: 0,
    });
    let (a, b) = items.split_at_mut(mid);
    if n > PARALLEL_FROM {
        let (first, second) = rayon::join(|| build(a, offset), || build(b, offset + mid));
        nodes[me].at = (1 + first.len()) as u32;
        nodes.extend(first);
        nodes.extend(second);
    } else {
        build_into(a, offset, nodes);
        nodes[me].at = (nodes.len() - me) as u32;
        build_into(b, offset + mid, nodes);
    }
}

/// The box round `items` and the box round their centres.
fn bounds_of(items: &[Item]) -> (Box6, Box6) {
    let mut centres = EMPTY;
    let mut bounds = EMPTY;
    for it in items {
        bounds = join(&bounds, &it.bounds);
        grow(&mut centres, it.centre);
    }
    (bounds, centres)
}

/// Where to cut `items` (reordering them): the cheapest plane by surface
/// area, or the middle.
fn cut(items: &mut [Item], centres: &Box6) -> usize {
    let n = items.len();
    // The cheapest plane over the three axes: between bin `k - 1` and `k`.
    let mut best: Option<(f32, usize, usize)> = None;
    let bin =
        |c: f32, lo: f32, span: f32| ((((c - lo) / span) * PLANES as f32) as usize).min(PLANES);
    for axis in 0..3 {
        let (lo, hi) = (centres[axis], centres[axis + 3]);
        let span = hi - lo;
        if span.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
            continue;
        }
        let fill = |chunk: &[Item]| {
            let mut bins = [(EMPTY, 0usize); PLANES + 1];
            for it in chunk {
                let k = bin(it.centre[axis], lo, span);
                let slot = &mut bins[k];
                for c in 0..3 {
                    slot.0[c] = slot.0[c].min(it.bounds[c]);
                    slot.0[c + 3] = slot.0[c + 3].max(it.bounds[c + 3]);
                }
                slot.1 += 1;
            }
            bins
        };
        let merge = |mut a: [(Box6, usize); PLANES + 1], b: [(Box6, usize); PLANES + 1]| {
            for k in 0..=PLANES {
                a[k] = (join(&a[k].0, &b[k].0), a[k].1 + b[k].1);
            }
            a
        };
        let bins = if n > PARALLEL_FROM {
            items
                .par_chunks(16_384)
                .map(fill)
                .reduce(|| [(EMPTY, 0usize); PLANES + 1], merge)
        } else {
            fill(items)
        };
        // Costs of every split between bins, from both ends.
        let mut left = [(EMPTY, 0usize); PLANES + 1];
        let mut acc = (EMPTY, 0usize);
        for (k, slot) in left.iter_mut().enumerate() {
            acc = (join(&acc.0, &bins[k].0), acc.1 + bins[k].1);
            *slot = acc;
        }
        let mut acc = (EMPTY, 0usize);
        for k in (1..=PLANES).rev() {
            acc = (join(&acc.0, &bins[k].0), acc.1 + bins[k].1);
            let (lb, ln) = left[k - 1];
            if ln == 0 || acc.1 == 0 {
                continue;
            }
            let cost = area(&lb) * ln as f32 + area(&acc.0) * acc.1 as f32;
            if best.is_none_or(|(c, _, _)| cost < c) {
                best = Some((cost, axis, k));
            }
        }
    }
    match best {
        Some((_, axis, k)) => {
            let (lo, span) = (centres[axis], centres[axis + 3] - centres[axis]);
            let m = partition(items, |it| bin(it.centre[axis], lo, span) < k);
            if m == 0 || m == n { n / 2 } else { m }
        }
        None => n / 2,
    }
}

/// Moves the items for which `keep` holds to the front, in place; returns
/// how many. The same input always gives the same order.
fn partition(items: &mut [Item], keep: impl Fn(&Item) -> bool) -> usize {
    let mut m = 0;
    for i in 0..items.len() {
        if keep(&items[i]) {
            items.swap(i, m);
            m += 1;
        }
    }
    m
}

#[cfg(test)]
mod segment_within_tests {
    use super::*;
    use crate::triangle::{add, scale};

    /// A small fixed-seed generator: the same cases every run.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        fn range(&mut self, lo: f64, hi: f64) -> f64 {
            lo + (hi - lo) * self.next()
        }

        fn point(&mut self, lo: f64, hi: f64) -> V {
            [self.range(lo, hi), self.range(lo, hi), self.range(lo, hi)]
        }
    }

    /// Every triangle, one by one.
    fn brute(tree: &Tree, a: V, b: V, radius: f64) -> bool {
        let ab = sub(b, a);
        let ab_len = dot(ab, ab).sqrt();
        let r2 = radius * radius;
        (0..tree.corners.len())
            .any(|k| segment_triangle_within(a, b, ab, ab_len, tree.triangle(k), r2))
    }

    /// A soup of small triangles, a few long thin ones, and a folded sheet.
    fn soup(rng: &mut Lcg) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let mut positions: Vec<[f32; 3]> = Vec::new();
        let mut triangles = Vec::new();
        let mut push = |p: [V; 3], positions: &mut Vec<[f32; 3]>| {
            let base = positions.len() as u32;
            for c in p {
                positions.push(c.map(|v| v as f32));
            }
            triangles.push([base, base + 1, base + 2]);
        };
        for _ in 0..600 {
            let c = rng.point(-20.0, 20.0);
            let p = [
                add(c, rng.point(-1.5, 1.5)),
                add(c, rng.point(-1.5, 1.5)),
                add(c, rng.point(-1.5, 1.5)),
            ];
            push(p, &mut positions);
        }
        for _ in 0..20 {
            let a = rng.point(-20.0, 20.0);
            let b = rng.point(-20.0, 20.0);
            let p = [a, b, add(a, rng.point(-0.2, 0.2))];
            push(p, &mut positions);
        }
        for i in 0..20 {
            for j in 0..20 {
                let (x, y) = (f64::from(i) - 10.0, f64::from(j) - 10.0);
                let z = |x: f64, y: f64| 25.0 + 0.3 * (x * 0.7).sin() * (y * 0.5).cos();
                let q = [
                    [x, y, z(x, y)],
                    [x + 1.0, y, z(x + 1.0, y)],
                    [x, y + 1.0, z(x, y + 1.0)],
                    [x + 1.0, y + 1.0, z(x + 1.0, y + 1.0)],
                ];
                push([q[0], q[1], q[2]], &mut positions);
                push([q[1], q[3], q[2]], &mut positions);
            }
        }
        (positions, triangles)
    }

    #[test]
    fn a_segment_meets_the_tree_as_it_meets_every_triangle() {
        let mut rng = Lcg(0x5eed_1234_abcd_0001);
        let (positions, triangles) = soup(&mut rng);
        let tree = Tree::new(&positions, &triangles);
        let n = tree.corners.len();
        let (mut hits, mut misses) = (0usize, 0usize);
        let mut check = |a: V, b: V, radius: f64| {
            let want = brute(&tree, a, b, radius);
            assert_eq!(
                tree.segment_within(a, b, radius),
                want,
                "a {a:?} b {b:?} radius {radius}"
            );
            if want {
                hits += 1;
            } else {
                misses += 1;
            }
        };
        for case in 0..6000 {
            let radius = [0.0, 0.05, 0.3, 0.75, 2.0][case % 5];
            let k = (rng.next() * n as f64) as usize % n;
            let tri = tree.triangle(k);
            let (u, v) = (rng.next(), rng.next());
            let (u, v) = if u + v > 1.0 {
                (1.0 - u, 1.0 - v)
            } else {
                (u, v)
            };
            let on = add(
                tri[0],
                add(scale(sub(tri[1], tri[0]), u), scale(sub(tri[2], tri[0]), v)),
            );
            let edge = add(tri[0], scale(sub(tri[1], tri[0]), u));
            let dir = rng.point(-1.0, 1.0);
            let len = rng.range(0.0, 30.0);
            let off = radius * rng.range(0.9, 1.1);
            let side = rng.point(-1.0, 1.0);
            let side_len = dot(side, side).sqrt().max(1e-9);
            let nudge = scale(side, off / side_len);
            match case % 7 {
                // Starts on (or a radius off) the surface.
                0 => check(add(on, nudge), add(on, scale(dir, len)), radius),
                // Ends there.
                1 => check(add(on, scale(dir, len)), add(on, nudge), radius),
                // Passes by mid-segment.
                2 => check(
                    add(add(on, nudge), scale(dir, len)),
                    sub(add(on, nudge), scale(dir, len)),
                    radius,
                ),
                // Grazes an edge.
                3 => check(
                    add(add(edge, nudge), scale(dir, 0.5 * len)),
                    sub(add(edge, nudge), scale(dir, 0.5 * len)),
                    radius,
                ),
                // Crosses a face.
                4 => {
                    let through = scale(dir, len.max(0.1));
                    check(sub(on, through), add(on, through), radius);
                }
                // Anywhere, long.
                5 => check(rng.point(-25.0, 30.0), rng.point(-25.0, 30.0), radius),
                // Far away, or a point.
                _ => {
                    let far = rng.point(60.0, 90.0);
                    if case % 2 == 0 {
                        check(far, add(far, scale(dir, len)), radius);
                    } else {
                        let p = add(on, nudge);
                        check(p, p, radius);
                    }
                }
            }
        }
        assert!(hits > 1000 && misses > 500, "hits {hits} misses {misses}");
    }
}
