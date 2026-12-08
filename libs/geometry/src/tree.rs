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
    Edges, V, dot, nearest_on_triangle, ray_crossing, ray_crossing_near_edge, sub,
};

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
        let inv = dir.map(|d| 1.0 / d);
        let mut odd = false;
        let mut stack: Vec<u32> = Vec::with_capacity(64);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if !box_meets_ray(&node.bounds, p, inv, 0.0, f64::INFINITY) {
                continue;
            }
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    if let Some((t, edge)) = ray_crossing_near_edge(p, dir, self.triangle(k))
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
        let mut reach = far;
        let mut stack: Vec<u32> = Vec::with_capacity(64);
        stack.push(0);
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if !box_meets_ray(&node.bounds, origin, inv, near, reach) {
                continue;
            }
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    if let Some((t, front)) = ray_crossing(origin, dir, self.triangle(k), edges)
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
                // The half nearer along the ray first.
                let (a, b) = (i + 1, i + node.at);
                let (da, db) = (
                    box_entry(&self.nodes[a as usize].bounds, origin, inv),
                    box_entry(&self.nodes[b as usize].bounds, origin, inv),
                );
                if da <= db {
                    stack.push(b);
                    stack.push(a);
                } else {
                    stack.push(a);
                    stack.push(b);
                }
            }
        }
    }

    /// The mesh's point nearest `p`, if one lies within `max` of it.
    pub fn nearest(&self, p: V, max: f64) -> Option<Near> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut best: Option<Near> = None;
        let mut reach2 = max * max;
        let mut stack: Vec<(f64, u32)> = vec![(box_distance2(&self.nodes[0].bounds, p), 0)];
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
                        || (dd == reach2 && best.is_some_and(|b| face < b.face))
                        || (dd <= reach2 && best.is_none())
                    {
                        reach2 = dd;
                        best = Some(Near {
                            distance: dd.sqrt(),
                            point: q,
                            face,
                        });
                    }
                }
            } else {
                let (a, b) = (i + 1, i + node.at);
                let da = box_distance2(&self.nodes[a as usize].bounds, p);
                let db = box_distance2(&self.nodes[b as usize].bounds, p);
                // The nearer half is popped first.
                if da <= db {
                    stack.push((db, b));
                    stack.push((da, a));
                } else {
                    stack.push((da, a));
                    stack.push((db, b));
                }
            }
        }
        best
    }

    /// Every triangle within `radius` of `p`, with its distance, in no
    /// particular order.
    pub fn within(&self, p: V, radius: f64, mut visit: impl FnMut(u32, f64)) {
        if self.nodes.is_empty() {
            return;
        }
        let r2 = radius * radius;
        let mut stack = vec![0u32];
        while let Some(i) = stack.pop() {
            let node = self.nodes[i as usize];
            if box_distance2(&node.bounds, p) > r2 {
                continue;
            }
            if node.count > 0 {
                for k in node.at as usize..(node.at + node.count) as usize {
                    let e = sub(nearest_on_triangle(p, self.triangle(k)), p);
                    let dd = dot(e, e);
                    if dd <= r2 {
                        visit(self.faces[k], dd.sqrt());
                    }
                }
            } else {
                stack.push(i + node.at);
                stack.push(i + 1);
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
