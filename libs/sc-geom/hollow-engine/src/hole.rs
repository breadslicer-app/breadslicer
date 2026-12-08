//! A convex solid cut out of a closed mesh, exactly: the mesh with the hole
//! ([`subtract`], `A − C`) or what the hole takes out ([`intersect`],
//! `A ∩ C`). Drains are cut with it, and their plugs are made with it.
//!
//! The cutter `C` is a frustum over a polygon: planes facing out, corners and
//! edges. Only the triangles of `A` whose box meets the cutter's are looked
//! at. Each is clipped against the planes, one after another; what lies
//! inside every plane is the triangle's part in the hole, and the rest of the
//! triangle, a polygon maybe with that part as a hole in it, is triangulated
//! again. Every point the cut makes is known by a name (a mesh corner, an
//! edge of the mesh crossing a plane, a triangle crossing an edge of the
//! cutter, a corner of the cutter) and its place is worked out from that
//! name alone, so two triangles that share a point share it exactly and the
//! result is closed by construction. The hole's walls are the parts of the
//! cutter's faces inside `A`, bounded by where the triangles meet the faces
//! and by the parts of the cutter's edges inside `A`, which the crossings
//! along each edge tell.
//!
//! When rounding still spoils a cut, the cutter is turned about its axis by
//! a fraction of a side and grown by a hair, and the cut tried again.

use std::collections::HashMap;
use std::sync::OnceLock;

use rayon::prelude::*;

use crate::mesh::{IndexedMesh, Vec3};
use crate::surface::Surface;
use crate::topology::{EdgeDefects, edge_defects};

type P3 = [f64; 3];

fn sub(a: P3, b: P3) -> P3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add(a: P3, b: P3) -> P3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale(a: P3, s: f64) -> P3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn dot(a: P3, b: P3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: P3, b: P3) -> P3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unit(a: P3) -> P3 {
    scale(a, 1.0 / dot(a, a).sqrt())
}

fn wide(v: Vec3) -> P3 {
    [v.x as f64, v.y as f64, v.z as f64]
}

fn narrow(p: P3) -> Vec3 {
    Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32)
}

/// How many times a cut is tried, the cutter a little different each time.
const TRIES: usize = 8;

/// A plane facing out of the cutter: `normal · p = offset` on it.
#[derive(Debug, Clone, Copy)]
struct Plane {
    normal: P3,
    offset: f64,
}

impl Plane {
    fn through(a: P3, b: P3, c: P3) -> Self {
        let normal = unit(cross(sub(b, a), sub(c, a)));
        Self {
            normal,
            offset: dot(normal, a),
        }
    }

    fn height(&self, p: P3) -> f64 {
        dot(self.normal, p) - self.offset
    }
}

/// How a cutter was laid out, kept to lay it out again a little turned.
#[derive(Debug, Clone, Copy)]
struct Layout {
    origin: Vec3,
    axis: Vec3,
    radius: [f32; 2],
    taper: f32,
    length: f32,
    sides: usize,
    phase: f64,
}

/// A convex solid to cut with: a frustum over a polygon.
#[derive(Debug, Clone)]
pub struct Cutter {
    layout: Layout,
    planes: Vec<Plane>,
    corners: Vec<P3>,
    /// Each plane's corners, counter-clockwise seen from outside.
    faces: Vec<Vec<usize>>,
    /// Each edge: its corners and the two planes it lies on, the lower first.
    edges: Vec<([usize; 2], [usize; 2])>,
    low: P3,
    high: P3,
}

impl Cutter {
    /// A prism with `sides` sides round an ellipse of radii `radius_x` and
    /// `radius_y`, from `origin` along `axis` for `length`, its first corner
    /// turned `phase` radians from the ellipse's `x` axis.
    pub fn prism(
        origin: Vec3,
        axis: Vec3,
        radius_x: f32,
        radius_y: f32,
        length: f32,
        sides: usize,
        phase: f64,
    ) -> Self {
        Self::frustum(
            origin,
            axis,
            [radius_x, radius_y],
            1.0,
            length,
            sides,
            phase,
        )
    }

    /// [`Cutter::prism`] whose far end is `taper` times as wide as its near
    /// end: a cone's frustum.
    pub fn frustum(
        origin: Vec3,
        axis: Vec3,
        radius: [f32; 2],
        taper: f32,
        length: f32,
        sides: usize,
        phase: f64,
    ) -> Self {
        Self::laid_out(Layout {
            origin,
            axis,
            radius,
            taper,
            length,
            sides: sides.max(3),
            phase,
        })
    }

    fn laid_out(layout: Layout) -> Self {
        let axis = layout
            .axis
            .normalized()
            .unwrap_or(Vec3::new(0.0, 0.0, -1.0));
        let (u, v) = axis.frame();
        let (u, v, axis) = (wide(u), wide(v), wide(axis));
        let n = layout.sides;
        let start = wide(layout.origin);
        let end = add(start, scale(axis, layout.length as f64));
        let ring = |centre: P3, s: f64| -> Vec<P3> {
            (0..n)
                .map(|i| {
                    let a = layout.phase + std::f64::consts::TAU * i as f64 / n as f64;
                    let x = layout.radius[0] as f64 * s * a.cos();
                    let y = layout.radius[1] as f64 * s * a.sin();
                    add(centre, add(scale(u, x), scale(v, y)))
                })
                .collect()
        };
        // Corners 0..n round the near end, n..2n round the far end; (u, v,
        // axis) turn the right way, so the rings go counter-clockwise seen
        // from the far end.
        let mut corners = ring(start, 1.0);
        corners.extend(ring(end, layout.taper.max(1e-3) as f64));
        let mut faces: Vec<Vec<usize>> = (0..n)
            .map(|i| {
                let j = (i + 1) % n;
                vec![i, j, n + j, n + i]
            })
            .collect();
        faces.push((0..n).rev().collect());
        faces.push((n..2 * n).collect());
        let planes = faces
            .iter()
            .map(|f| Plane::through(corners[f[0]], corners[f[1]], corners[f[2]]))
            .collect();
        // Each edge once, with the two faces that hold it.
        let mut held: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        for (k, f) in faces.iter().enumerate() {
            for i in 0..f.len() {
                let (a, b) = (f[i], f[(i + 1) % f.len()]);
                held.entry((a.min(b), a.max(b))).or_default().push(k);
            }
        }
        let mut edges: Vec<([usize; 2], [usize; 2])> = held
            .into_iter()
            .map(|((a, b), ks)| ([a, b], [ks[0].min(ks[1]), ks[0].max(ks[1])]))
            .collect();
        edges.sort_unstable();
        let mut low = [f64::INFINITY; 3];
        let mut high = [f64::NEG_INFINITY; 3];
        for c in &corners {
            for k in 0..3 {
                low[k] = low[k].min(c[k]);
                high[k] = high[k].max(c[k]);
            }
        }
        Self {
            layout,
            planes,
            corners,
            faces,
            edges,
            low,
            high,
        }
    }

    /// The same cutter turned about its axis by a part of a side and grown by
    /// a hair, for try `n` (0 is itself).
    fn varied(&self, n: usize) -> Self {
        if n == 0 {
            return self.clone();
        }
        let mut layout = self.layout;
        let step = std::f64::consts::TAU / layout.sides as f64;
        // Parts of a side that do not repeat: multiples of the golden ratio.
        let turn = (n as f64 * 0.618_033_988_75).fract();
        layout.phase += step * (0.05 + 0.4 * turn);
        let grow = 1.0 + 2e-5 * n as f32;
        layout.radius = layout.radius.map(|r| r * grow);
        Self::laid_out(layout)
    }

    /// The cutter as a closed mesh, faces outward.
    pub fn to_mesh(&self) -> IndexedMesh {
        let positions = self.corners.iter().map(|&c| narrow(c)).collect();
        let mut triangles = Vec::new();
        for f in &self.faces {
            for i in 1..f.len() - 1 {
                triangles.push([f[0], f[i], f[i + 1]].map(|c| c as u32));
            }
        }
        IndexedMesh::new(positions, triangles)
    }

    /// Whether some of the triangle `abc` lies inside the cutter: something
    /// of it is left once it is clipped by every plane.
    #[cfg(test)]
    pub(crate) fn reaches(&self, abc: [Vec3; 3]) -> bool {
        let mut ring: Vec<P3> = abc.iter().map(|&p| wide(p)).collect();
        for plane in &self.planes {
            let mut next = Vec::with_capacity(ring.len() + 1);
            for i in 0..ring.len() {
                let (p, q) = (ring[i], ring[(i + 1) % ring.len()]);
                let (hp, hq) = (plane.height(p), plane.height(q));
                if hp < 0.0 {
                    next.push(p);
                }
                if (hp < 0.0) != (hq < 0.0) {
                    next.push(add(p, scale(sub(q, p), hp / (hp - hq))));
                }
            }
            ring = next;
            if ring.len() < 3 {
                return false;
            }
        }
        true
    }

    /// Whether `p` lies inside the cutter.
    pub(crate) fn contains(&self, p: Vec3) -> bool {
        self.holds(wide(p))
    }

    /// Whether `p` lies inside every plane.
    fn holds(&self, p: P3) -> bool {
        self.planes.iter().all(|pl| pl.height(p) < 0.0)
    }

    /// The box round the cutter grown by `by`.
    fn reach(&self, by: f64) -> (P3, P3) {
        (self.low.map(|v| v - by), self.high.map(|v| v + by))
    }
}

/// Why a cut failed.
#[derive(Debug, Clone, PartialEq)]
pub enum CutError {
    /// The mesh to cut is not closed and consistently facing.
    NotClosed(EdgeDefects),
    /// No try came out closed.
    Unsettled(&'static str),
}

impl std::fmt::Display for CutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CutError::NotClosed(d) => write!(f, "the mesh to cut is not closed ({d:?})"),
            CutError::Unsettled(why) => write!(f, "the cut did not come out closed: {why}"),
        }
    }
}

impl std::error::Error for CutError {}

/// `mesh`, closed and consistently facing, with `cutter` cut out of it.
pub fn subtract(mesh: &IndexedMesh, cutter: &Cutter) -> Result<IndexedMesh, CutError> {
    tries(mesh, cutter, Keep::Outside)
}

/// The part of `mesh`, closed and consistently facing, inside `cutter`,
/// closed by the hole's walls facing out: what [`subtract`] takes away.
/// Empty when the cutter reaches nothing of it.
pub fn intersect(mesh: &IndexedMesh, cutter: &Cutter) -> Result<IndexedMesh, CutError> {
    tries(mesh, cutter, Keep::Inside)
}

/// [`subtract`] after checking that `mesh` is closed, for a mesh not known
/// to be.
pub fn subtract_checked(mesh: &IndexedMesh, cutter: &Cutter) -> Result<IndexedMesh, CutError> {
    let defects = edge_defects(mesh);
    if !defects.is_clean() {
        return Err(CutError::NotClosed(defects));
    }
    subtract(mesh, cutter)
}

/// [`intersect`] after checking that `mesh` is closed.
pub fn intersect_checked(mesh: &IndexedMesh, cutter: &Cutter) -> Result<IndexedMesh, CutError> {
    let defects = edge_defects(mesh);
    if !defects.is_clean() {
        return Err(CutError::NotClosed(defects));
    }
    intersect(mesh, cutter)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// The mesh with the hole.
    Outside,
    /// What the hole takes out.
    Inside,
}

fn tries(mesh: &IndexedMesh, cutter: &Cutter, keep: Keep) -> Result<IndexedMesh, CutError> {
    let whole = OnceLock::new();
    let mut why = "no try";
    for n in 0..TRIES {
        let c = cutter.varied(n);
        match Cut::new(mesh, &c, &whole).run(keep) {
            Ok(out) => return Ok(out),
            Err(reason) => why = reason,
        }
    }
    Err(CutError::Unsettled(why))
}

/// A point the cut works with, by what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Name {
    /// A corner of the mesh.
    Mesh(u32),
    /// Where the mesh's edge between two corners (the lower first) crosses a
    /// plane of the cutter.
    OnEdge(u32, u32, u16),
    /// Where a triangle of the mesh meets the edge of the cutter on two
    /// planes (the lower first).
    InTriangle(u32, u16, u16),
    /// A corner of the cutter.
    Corner(u16),
}

/// What a side of a clipped polygon lies along.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Along {
    /// The mesh's edge between two corners, the lower first.
    Edge(u32, u32),
    /// A plane of the cutter.
    Plane(u16),
}

/// One triangle's share of a cut.
#[derive(Debug, Default)]
struct Piece {
    /// The part inside the cutter, counter-clockwise like the triangle.
    inside: Vec<Name>,
    /// How the rest of the triangle is cut into triangles, if it is cut.
    outside: Vec<[Name; 3]>,
}

struct Cut<'a> {
    mesh: &'a IndexedMesh,
    cutter: &'a Cutter,
    /// The whole mesh's surface, built only to tell whether a corner of the
    /// cutter lies inside when no crossing tells.
    whole: &'a OnceLock<Surface>,
    /// The cutter's edge on two planes.
    edge_of: HashMap<(u16, u16), usize>,
}

impl<'a> Cut<'a> {
    fn new(mesh: &'a IndexedMesh, cutter: &'a Cutter, whole: &'a OnceLock<Surface>) -> Self {
        let edge_of = cutter
            .edges
            .iter()
            .enumerate()
            .map(|(e, (_, [j, k]))| ((*j as u16, *k as u16), e))
            .collect();
        Self {
            mesh,
            cutter,
            whole,
            edge_of,
        }
    }

    fn corner(&self, v: u32) -> P3 {
        wide(self.mesh.positions[v as usize])
    }

    fn triangle(&self, t: u32) -> [P3; 3] {
        self.mesh.triangles[t as usize].map(|v| self.corner(v))
    }

    /// Where a named point lies.
    fn place(&self, name: Name) -> P3 {
        match name {
            Name::Mesh(v) => self.corner(v),
            Name::OnEdge(a, b, k) => {
                let plane = &self.cutter.planes[k as usize];
                let (pa, pb) = (self.corner(a), self.corner(b));
                let (ha, hb) = (plane.height(pa), plane.height(pb));
                let t = (ha / (ha - hb)).clamp(0.0, 1.0);
                add(pa, scale(sub(pb, pa), t))
            }
            Name::InTriangle(t, j, k) => {
                let [a, b, c] = self.triangle(t);
                let n = cross(sub(b, a), sub(c, a));
                let (pj, pk) = (
                    self.cutter.planes[j as usize],
                    self.cutter.planes[k as usize],
                );
                meet3([
                    (n, dot(n, a)),
                    (pj.normal, pj.offset),
                    (pk.normal, pk.offset),
                ])
                .unwrap_or(a)
            }
            Name::Corner(c) => self.cutter.corners[c as usize],
        }
    }

    /// How far above plane `k` a named point lies: 0 for a point on it by
    /// name.
    fn height(&self, name: Name, k: u16) -> f64 {
        let on = match name {
            Name::OnEdge(_, _, m) => m == k,
            Name::InTriangle(_, i, j) => i == k || j == k,
            Name::Corner(c) => self.cutter.faces[k as usize].contains(&(c as usize)),
            Name::Mesh(_) => false,
        };
        if on {
            0.0
        } else {
            self.cutter.planes[k as usize].height(self.place(name))
        }
    }

    /// The triangle `t`'s part inside the cutter, and whether it changes
    /// anything.
    fn clip(&self, t: u32) -> Result<Piece, &'static str> {
        let [a, b, c] = self.mesh.triangles[t as usize];
        let mut ring: Vec<(Name, Along)> = [(a, b), (b, c), (c, a)]
            .map(|(u, v)| (Name::Mesh(u), Along::Edge(u.min(v), u.max(v))))
            .to_vec();
        for k in 0..self.cutter.planes.len() as u16 {
            let h: Vec<f64> = ring.iter().map(|(n, _)| self.height(*n, k)).collect();
            if h.iter().all(|&v| v <= 0.0) {
                continue;
            }
            let mut next = Vec::with_capacity(ring.len() + 2);
            for i in 0..ring.len() {
                let (p, along) = ring[i];
                let (hp, hq) = (h[i], h[(i + 1) % ring.len()]);
                let (p_in, q_in) = (hp <= 0.0, hq <= 0.0);
                if p_in {
                    if q_in {
                        next.push((p, along));
                    } else if hp == 0.0 {
                        // On the plane already: the side out leaves along it.
                        next.push((p, Along::Plane(k)));
                    } else {
                        next.push((p, along));
                        next.push((self.crossing(t, along, k)?, Along::Plane(k)));
                    }
                } else if q_in && hq < 0.0 {
                    next.push((self.crossing(t, along, k)?, along));
                }
            }
            ring = next;
            if ring.len() < 3 {
                return Ok(Piece::default());
            }
        }
        let names: Vec<Name> = ring.iter().map(|(n, _)| *n).collect();
        let swallowed =
            names.len() == 3 && [a, b, c].iter().all(|v| names.contains(&Name::Mesh(*v)));
        let mut piece = Piece {
            inside: names,
            outside: Vec::new(),
        };
        if !swallowed {
            piece.outside = self.rest(t, &ring)?;
        }
        Ok(piece)
    }

    /// The point where a side lying `along` something crosses plane `k`.
    fn crossing(&self, t: u32, along: Along, k: u16) -> Result<Name, &'static str> {
        match along {
            Along::Edge(a, b) => Ok(Name::OnEdge(a, b, k)),
            Along::Plane(j) if j != k => Ok(Name::InTriangle(t, j.min(k), j.max(k))),
            Along::Plane(_) => Err("a side along a plane crosses it"),
        }
    }

    /// The triangle `t` less its part `inside`, in triangles.
    fn rest(&self, t: u32, inside: &[(Name, Along)]) -> Result<Vec<[Name; 3]>, &'static str> {
        let [a, b, c] = self.mesh.triangles[t as usize];
        let held: Vec<Name> = inside.iter().map(|(n, _)| *n).collect();
        let mut sides: Vec<(Name, Name)> = Vec::new();
        // The triangle's sides, cut where the part inside touches them; a
        // stretch between two points of the part is the part's.
        for (u, v) in [(a, b), (b, c), (c, a)] {
            let (lo, hi) = (u.min(v), u.max(v));
            let mut on: Vec<(f64, Name)> = held
                .iter()
                .filter_map(|&n| match n {
                    Name::OnEdge(x, y, _) if (x, y) == (lo, hi) => Some(n),
                    _ => None,
                })
                .map(|n| {
                    let (pu, pv) = (self.corner(u), self.corner(v));
                    let d = sub(pv, pu);
                    (dot(sub(self.place(n), pu), d) / dot(d, d), n)
                })
                .collect();
            on.sort_by(|x, y| x.0.total_cmp(&y.0));
            let mut stops = vec![Name::Mesh(u)];
            stops.extend(on.into_iter().map(|(_, n)| n));
            stops.push(Name::Mesh(v));
            for w in stops.windows(2) {
                if !(held.contains(&w[0]) && held.contains(&w[1])) {
                    sides.push((w[0], w[1]));
                }
            }
        }
        // The part's sides across the triangle, the other way round.
        for i in 0..inside.len() {
            if let (p, Along::Plane(_)) = inside[i] {
                let q = inside[(i + 1) % inside.len()].0;
                sides.push((q, p));
            }
        }
        let [pa, pb, pc] = self.triangle(t);
        let normal = cross(sub(pb, pa), sub(pc, pa));
        fill(&sides, normal, |n| self.place(n))
    }

    fn run(&self, keep: Keep) -> Result<IndexedMesh, &'static str> {
        let (low, high) = self.cutter.reach(1e-6);
        let touching: Vec<u32> = (0..self.mesh.triangles.len() as u32)
            .into_par_iter()
            .filter(|&t| {
                let p = self.triangle(t);
                (0..3).all(|k| {
                    let lo = p[0][k].min(p[1][k]).min(p[2][k]);
                    let hi = p[0][k].max(p[1][k]).max(p[2][k]);
                    lo <= high[k] && hi >= low[k]
                })
            })
            .collect();
        let pieces: Vec<Piece> = touching
            .par_iter()
            .map(|&t| self.clip(t))
            .collect::<Result<_, _>>()?;
        let walls = self.walls(&touching, &pieces)?;
        self.assemble(keep, &touching, &pieces, &walls)
    }

    /// The parts of the cutter's faces inside the mesh, each counter-
    /// clockwise seen from outside the cutter, in triangles.
    fn walls(&self, touching: &[u32], pieces: &[Piece]) -> Result<Vec<[Name; 3]>, &'static str> {
        let planes = self.cutter.planes.len();
        let mut sides: Vec<Vec<(Name, Name)>> = vec![Vec::new(); planes];
        // Where a triangle's part ends on a face: the face goes on from
        // there, the other way.
        let mut crossings: Vec<Vec<(f64, bool, Name)>> = vec![Vec::new(); self.cutter.edges.len()];
        for (piece, &t) in pieces.iter().zip(touching) {
            let ring = &piece.inside;
            for i in 0..ring.len() {
                let (p, q) = (ring[i], ring[(i + 1) % ring.len()]);
                if let Some(k) = self.common_plane(p, q) {
                    sides[k as usize].push((q, p));
                }
                if let Name::InTriangle(_, j, k) = p {
                    let e = *self
                        .edge_of
                        .get(&(j, k))
                        .ok_or("a triangle meets planes with no edge between them")?;
                    let [c0, c1] = self.cutter.edges[e].0;
                    let (p0, p1) = (self.cutter.corners[c0], self.cutter.corners[c1]);
                    let along = sub(p1, p0);
                    let [a, b, c] = self.triangle(t);
                    let normal = cross(sub(b, a), sub(c, a));
                    let at = dot(sub(self.place(p), p0), along) / dot(along, along);
                    // Going against the triangle's normal enters the mesh.
                    crossings[e].push((at, dot(along, normal) < 0.0, p));
                }
            }
        }
        // Which parts of each edge of the cutter lie inside the mesh: the
        // crossings tell the corners at the ends of an edge they lie on.
        let mut corner_inside: Vec<Option<bool>> = vec![None; self.cutter.corners.len()];
        let settle = |c: usize, inside: bool, known: &mut Vec<Option<bool>>| match known[c] {
            Some(was) if was != inside => Err("a corner of the cutter reads both in and out"),
            _ => {
                known[c] = Some(inside);
                Ok(())
            }
        };
        for (e, list) in crossings.iter_mut().enumerate() {
            list.sort_by(|x, y| x.0.total_cmp(&y.0));
            if list.windows(2).any(|w| w[0].1 == w[1].1) {
                return Err("an edge of the cutter enters the mesh twice running");
            }
            if let (Some(first), Some(last)) = (list.first(), list.last()) {
                let [c0, c1] = self.cutter.edges[e].0;
                settle(c0, !first.1, &mut corner_inside)?;
                settle(c1, last.1, &mut corner_inside)?;
            }
        }
        // An edge no crossing reaches lies wholly in or out, as its corners.
        loop {
            let mut changed = false;
            for (e, ([c0, c1], _)) in self.cutter.edges.iter().enumerate() {
                if !crossings[e].is_empty() {
                    continue;
                }
                match (corner_inside[*c0], corner_inside[*c1]) {
                    (Some(s), None) => {
                        settle(*c1, s, &mut corner_inside)?;
                        changed = true;
                    }
                    (None, Some(s)) => {
                        settle(*c0, s, &mut corner_inside)?;
                        changed = true;
                    }
                    (Some(x), Some(y)) if x != y => {
                        return Err("an edge of the cutter changes side without a crossing");
                    }
                    _ => {}
                }
            }
            if changed {
                continue;
            }
            match corner_inside.iter().position(Option::is_none) {
                Some(c) => {
                    let whole = self.whole.get_or_init(|| Surface::new(self.mesh));
                    corner_inside[c] = Some(whole.contains(narrow(self.cutter.corners[c])));
                }
                None => break,
            }
        }
        for (e, ([c0, c1], [j, k])) in self.cutter.edges.iter().enumerate() {
            // The edge's stops in order, and whether each stretch is inside.
            let mut stops = vec![(Name::Corner(*c0 as u16), corner_inside[*c0].unwrap())];
            stops.extend(crossings[e].iter().map(|&(_, enters, n)| (n, enters)));
            stops.push((Name::Corner(*c1 as u16), false));
            for w in stops.windows(2) {
                if !w[0].1 {
                    continue;
                }
                // Each face runs along its edges in its own order.
                for &f in [*j, *k].iter() {
                    let face = &self.cutter.faces[f];
                    let i = face.iter().position(|&x| x == *c0).unwrap();
                    let forward = face[(i + 1) % face.len()] == *c1;
                    let (from, to) = if forward {
                        (w[0].0, w[1].0)
                    } else {
                        (w[1].0, w[0].0)
                    };
                    sides[f].push((from, to));
                }
            }
        }
        let mut out = Vec::new();
        for (k, list) in sides.iter().enumerate() {
            if list.is_empty() {
                continue;
            }
            out.extend(fill(list, self.cutter.planes[k].normal, |n| self.place(n))?);
        }
        Ok(out)
    }

    /// The plane two named points both lie on by name, if any.
    fn common_plane(&self, p: Name, q: Name) -> Option<u16> {
        let planes_of = |n: Name| -> Vec<u16> {
            match n {
                Name::OnEdge(_, _, k) => vec![k],
                Name::InTriangle(_, j, k) => vec![j, k],
                Name::Corner(c) => (0..self.cutter.faces.len() as u16)
                    .filter(|&k| self.cutter.faces[k as usize].contains(&(c as usize)))
                    .collect(),
                Name::Mesh(_) => Vec::new(),
            }
        };
        let (a, b) = (planes_of(p), planes_of(q));
        a.into_iter().find(|k| b.contains(k))
    }

    fn assemble(
        &self,
        keep: Keep,
        touching: &[u32],
        pieces: &[Piece],
        walls: &[[Name; 3]],
    ) -> Result<IndexedMesh, &'static str> {
        let mesh = self.mesh;
        let mut positions: Vec<Vec3> = match keep {
            Keep::Outside => mesh.positions.clone(),
            Keep::Inside => Vec::new(),
        };
        let mut number: HashMap<Name, u32> = HashMap::new();
        let mut index = |n: Name, positions: &mut Vec<Vec3>| -> u32 {
            if let (Keep::Outside, Name::Mesh(v)) = (keep, n) {
                return v;
            }
            *number.entry(n).or_insert_with(|| {
                positions.push(narrow(self.place(n)));
                positions.len() as u32 - 1
            })
        };
        let mut fresh: Vec<[u32; 3]> = Vec::new();
        let mut replaced = vec![false; mesh.triangles.len()];
        for (piece, &t) in pieces.iter().zip(touching) {
            if piece.inside.is_empty() {
                continue;
            }
            replaced[t as usize] = true;
            match keep {
                Keep::Outside => {
                    for tri in &piece.outside {
                        fresh.push(tri.map(|n| index(n, &mut positions)));
                    }
                }
                Keep::Inside => {
                    let ring = &piece.inside;
                    for i in 1..ring.len() - 1 {
                        fresh.push(
                            [ring[0], ring[i], ring[i + 1]].map(|n| index(n, &mut positions)),
                        );
                    }
                }
            }
        }
        if keep == Keep::Outside {
            // No piece of the rest folds back over the hole.
            let folded = fresh.iter().any(|t| {
                let [a, b, c] = t.map(|i| wide(positions[i as usize]));
                self.cutter.holds(scale(add(add(a, b), c), 1.0 / 3.0))
            });
            if folded {
                return Err("a new triangle lies in the hole");
            }
        }
        for tri in walls {
            let [a, b, c] = tri.map(|n| index(n, &mut positions));
            fresh.push(match keep {
                Keep::Outside => [a, c, b],
                Keep::Inside => [a, b, c],
            });
        }
        if fresh.iter().any(|&[a, b, c]| {
            let [pa, pb, pc] = [a, b, c].map(|i| positions[i as usize]);
            pa == pb || pb == pc || pc == pa
        }) {
            return Err("a new triangle is too small to keep");
        }
        let closed = match keep {
            Keep::Outside => closes(mesh, &replaced, &fresh),
            Keep::Inside => {
                edge_defects(&IndexedMesh::new(positions.clone(), fresh.clone())).is_clean()
            }
        };
        if !closed {
            return Err("the cut is not closed");
        }
        let mut out = match keep {
            Keep::Outside => {
                let mut kept: Vec<[u32; 3]> = mesh
                    .triangles
                    .iter()
                    .zip(&replaced)
                    .filter(|(_, r)| !**r)
                    .map(|(t, _)| *t)
                    .collect();
                kept.extend(fresh);
                IndexedMesh::new(positions, kept)
            }
            Keep::Inside => IndexedMesh::new(positions, fresh),
        };
        out.drop_unused_corners();
        Ok(out)
    }
}

/// Whether replacing the `replaced` triangles of the closed `mesh` by
/// `fresh` leaves it closed. Only the edges of those triangles can change:
/// each must end with one use each way, or none.
fn closes(mesh: &IndexedMesh, replaced: &[bool], fresh: &[[u32; 3]]) -> bool {
    // Uses of each directed edge by the fresh triangles and by the replaced.
    let mut uses: HashMap<(u32, u32), (i32, i32)> = HashMap::new();
    for (t, tri) in mesh.triangles.iter().enumerate() {
        if replaced[t] {
            for i in 0..3 {
                uses.entry((tri[i], tri[(i + 1) % 3])).or_default().1 += 1;
            }
        }
    }
    for tri in fresh {
        for i in 0..3 {
            uses.entry((tri[i], tri[(i + 1) % 3])).or_default().0 += 1;
        }
    }
    let of = |d: (u32, u32)| uses.get(&d).copied().unwrap_or((0, 0));
    uses.keys().all(|&(u, v)| {
        let (there, back) = (of((u, v)), of((v, u)));
        // An edge of a replaced triangle is an edge of the mesh: it had one
        // use each way, and keeps those the replaced triangles did not have.
        let kept = i32::from(there.1 + back.1 > 0);
        let (there, back) = (there.0 + kept - there.1, back.0 + kept - back.1);
        there == back && (there == 0 || there == 1)
    })
}

/// The point on three planes `n · p = d`, if they meet in one.
fn meet3(planes: [(P3, f64); 3]) -> Option<P3> {
    let [(n0, d0), (n1, d1), (n2, d2)] = planes;
    let det = dot(n0, cross(n1, n2));
    if det.abs() < 1e-18 {
        return None;
    }
    let p = add(
        add(scale(cross(n1, n2), d0), scale(cross(n2, n0), d1)),
        scale(cross(n0, n1), d2),
    );
    Some(scale(p, 1.0 / det))
}

/// The region the directed sides bound, on a plane facing `normal`, in
/// triangles counter-clockwise about `normal`: the sides join into loops,
/// those going round counter-clockwise are outlines and the others holes,
/// each in the outline that holds it.
fn fill(
    sides: &[(Name, Name)],
    normal: P3,
    place: impl Fn(Name) -> P3,
) -> Result<Vec<[Name; 3]>, &'static str> {
    let mut next: HashMap<Name, Name> = HashMap::with_capacity(sides.len());
    for &(a, b) in sides {
        if a == b {
            continue;
        }
        if next.insert(a, b).is_some() {
            return Err("two sides leave one point");
        }
    }
    // Seen flat, along the normal's largest part, turned to keep the sense.
    let axis = (0..3)
        .max_by(|&i, &j| normal[i].abs().total_cmp(&normal[j].abs()))
        .unwrap();
    let (x, y) = ((axis + 1) % 3, (axis + 2) % 3);
    let flip = normal[axis] < 0.0;
    let flat = |n: Name| -> [f64; 2] {
        let p = place(n);
        if flip { [p[y], p[x]] } else { [p[x], p[y]] }
    };
    let mut starts: Vec<Name> = next.keys().copied().collect();
    starts.sort_unstable();
    let mut seen: HashMap<Name, ()> = HashMap::new();
    let mut loops: Vec<Vec<Name>> = Vec::new();
    for s in starts {
        if seen.contains_key(&s) {
            continue;
        }
        let mut ring = vec![s];
        seen.insert(s, ());
        let mut at = s;
        loop {
            let to = *next.get(&at).ok_or("a loop does not close")?;
            if to == s {
                break;
            }
            if seen.insert(to, ()).is_some() {
                return Err("loops run into each other");
            }
            ring.push(to);
            at = to;
        }
        if ring.len() >= 3 {
            loops.push(ring);
        }
    }
    let area = |ring: &[Name]| -> f64 {
        (0..ring.len())
            .map(|i| {
                let (a, b) = (flat(ring[i]), flat(ring[(i + 1) % ring.len()]));
                a[0] * b[1] - a[1] * b[0]
            })
            .sum::<f64>()
            * 0.5
    };
    let (outlines, holes): (Vec<Vec<Name>>, Vec<Vec<Name>>) =
        loops.into_iter().partition(|r| area(r) > 0.0);
    let inside = |p: [f64; 2], ring: &[Name]| -> bool {
        let mut odd = false;
        for i in 0..ring.len() {
            let (a, b) = (flat(ring[i]), flat(ring[(i + 1) % ring.len()]));
            if (a[1] > p[1]) != (b[1] > p[1])
                && p[0] < a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0])
            {
                odd = !odd;
            }
        }
        odd
    };
    let mut groups: Vec<(Vec<Name>, Vec<Vec<Name>>)> =
        outlines.into_iter().map(|o| (o, Vec::new())).collect();
    for hole in holes {
        let p = flat(hole[0]);
        // The smallest outline round the hole.
        let home = groups
            .iter()
            .enumerate()
            .filter(|(_, (o, _))| inside(p, o))
            .min_by(|a, b| area(&a.1.0).total_cmp(&area(&b.1.0)))
            .map(|(i, _)| i)
            .ok_or("a hole with no outline round it")?;
        groups[home].1.push(hole);
    }
    let mut out = Vec::new();
    for (outline, holes) in groups {
        let ring = bridged(outline, holes, &flat)?;
        let at: Vec<[f64; 2]> = ring.iter().map(|&n| flat(n)).collect();
        for [a, b, c] in clip_ears(&at)? {
            out.push([ring[a], ring[b], ring[c]]);
        }
    }
    Ok(out)
}

/// Twice the signed area of `abc`: positive when it turns counter-clockwise.
fn turn(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// Whether segments `ab` and `cd` cross or touch, other than at an end they
/// share.
fn segments_meet(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> bool {
    if a == c || a == d || b == c || b == d {
        return false;
    }
    let (d1, d2) = (turn(a, b, c), turn(a, b, d));
    let (d3, d4) = (turn(c, d, a), turn(c, d, b));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    let on = |p: [f64; 2], q: [f64; 2], r: [f64; 2]| {
        turn(p, q, r) == 0.0
            && r[0] >= p[0].min(q[0])
            && r[0] <= p[0].max(q[0])
            && r[1] >= p[1].min(q[1])
            && r[1] <= p[1].max(q[1])
    };
    on(a, b, c) || on(a, b, d) || on(c, d, a) || on(c, d, b)
}

/// The outline with each hole joined to it by a cut there and back, so the
/// region is one ring. A hole joins at its corner furthest along `x`, to the
/// nearest corner it can see.
fn bridged(
    outline: Vec<Name>,
    mut holes: Vec<Vec<Name>>,
    flat: &impl Fn(Name) -> [f64; 2],
) -> Result<Vec<Name>, &'static str> {
    let far = |h: &Vec<Name>| {
        h.iter()
            .map(|&n| flat(n)[0])
            .fold(f64::NEG_INFINITY, f64::max)
    };
    holes.sort_by(|a, b| far(b).total_cmp(&far(a)));
    let mut ring = outline;
    for (index, hole) in holes.iter().enumerate() {
        let start = (0..hole.len())
            .max_by(|&i, &j| flat(hole[i])[0].total_cmp(&flat(hole[j])[0]))
            .unwrap();
        let h = flat(hole[start]);
        // Every side that might block the cut: the ring's and every hole's.
        let mut sides: Vec<([f64; 2], [f64; 2])> = Vec::new();
        for loop_ in std::iter::once(&ring).chain(holes[index..].iter()) {
            for i in 0..loop_.len() {
                sides.push((flat(loop_[i]), flat(loop_[(i + 1) % loop_.len()])));
            }
        }
        let mut order: Vec<usize> = (0..ring.len()).collect();
        let distance = |i: usize| {
            let p = flat(ring[i]);
            (p[0] - h[0]).powi(2) + (p[1] - h[1]).powi(2)
        };
        order.sort_by(|&a, &b| distance(a).total_cmp(&distance(b)));
        let to = order
            .into_iter()
            .find(|&i| {
                let m = flat(ring[i]);
                m != h && !sides.iter().any(|&(p, q)| segments_meet(h, m, p, q))
            })
            .ok_or("a hole sees nothing of its outline")?;
        let mut joined = Vec::with_capacity(ring.len() + hole.len() + 2);
        joined.extend_from_slice(&ring[..=to]);
        for k in 0..=hole.len() {
            joined.push(hole[(start + k) % hole.len()]);
        }
        joined.extend_from_slice(&ring[to..]);
        ring = joined;
    }
    Ok(ring)
}

/// The counter-clockwise ring `at` cut into triangles by clipping ears: a
/// corner that turns left and holds no other corner of the ring is cut off,
/// the least thin first. Every corner is kept; corners in a line are used up
/// on the way. A spike of no width (the ring going out and back along one
/// line, where the mesh folds onto itself) is cut off as a flat triangle.
fn clip_ears(at: &[[f64; 2]]) -> Result<Vec<[usize; 3]>, &'static str> {
    let mut left: Vec<usize> = (0..at.len()).collect();
    let mut out = Vec::with_capacity(at.len().saturating_sub(2));
    let inside = |p: [f64; 2], a: [f64; 2], b: [f64; 2], c: [f64; 2]| {
        turn(a, b, p) >= 0.0 && turn(b, c, p) >= 0.0 && turn(c, a, p) >= 0.0
    };
    let size = |a: [f64; 2], b: [f64; 2], c: [f64; 2]| {
        [(a, b), (b, c), (c, a)]
            .iter()
            .map(|(p, q)| (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2))
            .fold(0.0, f64::max)
            .max(f64::MIN_POSITIVE)
    };
    // How flat a triangle (twice its area over its longest side squared)
    // may be and still count as flat: the folds a mesh can have.
    const FLAT: f64 = 1e-4;
    while left.len() > 3 {
        let n = left.len();
        let corners = |i: usize| (left[(i + n - 1) % n], left[i], left[(i + 1) % n]);
        let clear = |i: usize| {
            let (a, b, c) = corners(i);
            let (pa, pb, pc) = (at[a], at[b], at[c]);
            left.iter().all(|&k| {
                let p = at[k];
                k == a
                    || k == b
                    || k == c
                    || p == pa
                    || p == pb
                    || p == pc
                    || !inside(p, pa, pb, pc)
            })
        };
        let thinness = |i: usize| {
            let (a, b, c) = corners(i);
            turn(at[a], at[b], at[c]) / size(at[a], at[b], at[c])
        };
        let ear = (0..n)
            .filter(|&i| thinness(i) > 0.0 && clear(i))
            .max_by(|&i, &j| thinness(i).total_cmp(&thinness(j)))
            .or_else(|| {
                // A spike: flat, and the ring turning straight back at it.
                (0..n).find(|&i| {
                    let (a, b, c) = corners(i);
                    let (pa, pb, pc) = (at[a], at[b], at[c]);
                    let back =
                        (pb[0] - pa[0]) * (pc[0] - pb[0]) + (pb[1] - pa[1]) * (pc[1] - pb[1]);
                    thinness(i).abs() <= FLAT && back < 0.0
                })
            })
            .or_else(|| {
                // A fold: the flattest corner that holds nothing.
                (0..n)
                    .filter(|&i| thinness(i) > -FLAT && clear(i))
                    .max_by(|&i, &j| thinness(i).total_cmp(&thinness(j)))
            });
        let i = ear.ok_or("no corner to cut off")?;
        let (a, b, c) = corners(i);
        out.push([a, b, c]);
        left.remove(i);
    }
    if left.len() == 3 {
        let (a, b, c) = (at[left[0]], at[left[1]], at[left[2]]);
        if turn(a, b, c) / size(a, b, c) < -FLAT {
            return Err("the last corner does not turn");
        }
        out.push([left[0], left[1], left[2]]);
    }
    Ok(out)
}

#[cfg(test)]
#[path = "hole_tests.rs"]
mod tests;
