//! How a mesh's triangles hang together, and welding its corners.
//!
//! A slicer can only cut a mesh whose every edge is shared by exactly two
//! triangles running along it in opposite directions; [`edge_defects`]
//! counts the edges that are not. [`edge_pieces`] and [`corner_pieces`]
//! split a mesh into the parts that hold together, and [`weld`] joins
//! corners that lie (almost) on top of each other.

use ahash::AHashMap;
use rayon::prelude::*;

/// The edges and triangles that keep a mesh from being closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EdgeDefects {
    /// Edges only one triangle has: a hole's rim.
    pub open: usize,
    /// Edges three or more triangles share.
    pub crowded: usize,
    /// Edges whose two triangles run along them the same way: one of the
    /// two faces the wrong side.
    pub same_way: usize,
    /// Triangles with the same corner twice.
    pub repeated_corner: usize,
}

impl EdgeDefects {
    /// Whether nothing was found: the mesh is closed and consistently
    /// facing.
    pub fn is_clean(&self) -> bool {
        *self == Self::default()
    }
}

/// An edge by its two corners, the smaller first.
fn edge_key(a: u32, b: u32) -> u64 {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    (u64::from(lo) << 32) | u64::from(hi)
}

fn repeats_a_corner(&[a, b, c]: &[u32; 3]) -> bool {
    a == b || b == c || c == a
}

/// Counts what keeps `triangles` from forming a closed, consistently facing
/// surface. Triangles that repeat a corner count once each and add no edges.
pub fn edge_defects(triangles: &[[u32; 3]]) -> EdgeDefects {
    // Every edge of every triangle, as the edge and which way it runs; after
    // sorting, an edge's uses sit together.
    let mut uses: Vec<(u64, bool)> = triangles
        .par_iter()
        .filter(|t| !repeats_a_corner(t))
        .flat_map_iter(|&[a, b, c]| [(a, b), (b, c), (c, a)].map(|(u, v)| (edge_key(u, v), u < v)))
        .collect();
    uses.par_sort_unstable();
    let mut defects = EdgeDefects {
        repeated_corner: triangles.par_iter().filter(|t| repeats_a_corner(t)).count(),
        ..EdgeDefects::default()
    };
    for edge in uses.chunk_by(|x, y| x.0 == y.0) {
        match edge.len() {
            1 => defects.open += 1,
            2 if edge[0].1 == edge[1].1 => defects.same_way += 1,
            2 => {}
            _ => defects.crowded += 1,
        }
    }
    defects
}

/// Groups of items joined two at a time, each group named by its smallest
/// member.
struct Joined(Vec<u32>);

impl Joined {
    fn new(n: usize) -> Self {
        Self((0..n as u32).collect())
    }

    fn head(&mut self, mut i: u32) -> u32 {
        // Point every step at its grandparent on the way up.
        while self.0[i as usize] != i {
            let parent = self.0[i as usize];
            self.0[i as usize] = self.0[parent as usize];
            i = parent;
        }
        i
    }

    fn join(&mut self, a: u32, b: u32) {
        let (a, b) = (self.head(a), self.head(b));
        if a < b {
            self.0[b as usize] = a;
        } else if b < a {
            self.0[a as usize] = b;
        }
    }

    /// The group of each of `of`, numbered from 0 in the order the groups
    /// first come up, and how many there are.
    fn numbered(&mut self, of: impl Iterator<Item = u32>) -> (Vec<u32>, usize) {
        let mut number = AHashMap::new();
        let labels = of
            .map(|i| {
                let head = self.head(i);
                let next = number.len() as u32;
                *number.entry(head).or_insert(next)
            })
            .collect();
        (labels, number.len())
    }
}

/// The parts of the mesh that hold together through shared edges: a label
/// per triangle, numbered from 0 in the order each part's first triangle
/// comes, and how many parts. Two parts that only touch at a corner stay
/// apart.
pub fn edge_pieces(triangles: &[[u32; 3]]) -> (Vec<u32>, usize) {
    let mut uses: Vec<(u64, u32)> = triangles
        .par_iter()
        .enumerate()
        .flat_map_iter(|(f, &[a, b, c])| {
            [(a, b), (b, c), (c, a)].map(|(u, v)| (edge_key(u, v), f as u32))
        })
        .collect();
    uses.par_sort_unstable();
    let mut joined = Joined::new(triangles.len());
    for edge in uses.chunk_by(|x, y| x.0 == y.0) {
        for other in &edge[1..] {
            joined.join(edge[0].1, other.1);
        }
    }
    joined.numbered(0..triangles.len() as u32)
}

/// The parts of the mesh that hold together through shared corners: a
/// label per triangle, numbered from 0 in the order each part's first
/// triangle comes, and how many parts.
pub fn corner_pieces(corner_count: usize, triangles: &[[u32; 3]]) -> (Vec<u32>, usize) {
    let mut joined = Joined::new(corner_count);
    for &[a, b, c] in triangles {
        joined.join(a, b);
        joined.join(b, c);
    }
    joined.numbered(triangles.iter().map(|t| t[0]))
}

/// Joins the corners of a mesh that lie within `within` of a corner kept
/// before them (the first of each cluster stays, in order), then drops the
/// triangles left with a corner twice or no area, and the corners no
/// triangle uses any more.
pub fn weld(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    within: f32,
) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let within = within.max(0.0);
    // Cells several times the welding distance: a corner only looks into a
    // neighbouring cell when it is that close to its side.
    let cell = (within * 8.0).max(f32::MIN_POSITIVE);
    let cell_of = |p: [f32; 3]| p.map(|v| (v / cell).floor() as i64);
    let mut kept: Vec<[f32; 3]> = Vec::with_capacity(positions.len());
    // The first corner kept in each cell, and the next one kept after it.
    let mut first: AHashMap<[i64; 3], u32> = AHashMap::with_capacity(positions.len());
    let mut after: Vec<u32> = Vec::with_capacity(positions.len());
    let near = |a: [f32; 3], b: [f32; 3]| {
        let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
        d[0] * d[0] + d[1] * d[1] + d[2] * d[2] <= within * within
    };
    let becomes: Vec<u32> = positions
        .iter()
        .map(|&p| {
            let home = cell_of(p);
            // Which neighbours along each axis are within reach.
            let reach = |k: usize| {
                let low = p[k] - home[k] as f32 * cell <= within;
                let high = (home[k] + 1) as f32 * cell - p[k] <= within;
                (if low { -1 } else { 0 })..=(if high { 1 } else { 0 })
            };
            for dz in reach(2) {
                for dy in reach(1) {
                    for dx in reach(0) {
                        let at = [home[0] + dx, home[1] + dy, home[2] + dz];
                        let mut i = first.get(&at).copied().unwrap_or(u32::MAX);
                        while i != u32::MAX {
                            if near(kept[i as usize], p) {
                                return i;
                            }
                            i = after[i as usize];
                        }
                    }
                }
            }
            let i = kept.len() as u32;
            kept.push(p);
            after.push(first.insert(home, i).unwrap_or(u32::MAX));
            i
        })
        .collect();
    let has_area = |t: &[u32; 3]| {
        let [a, b, c] = t.map(|i| kept[i as usize].map(f64::from));
        let (u, v) = (
            [b[0] - a[0], b[1] - a[1], b[2] - a[2]],
            [c[0] - a[0], c[1] - a[1], c[2] - a[2]],
        );
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        n[0] * n[0] + n[1] * n[1] + n[2] * n[2] > 0.0
    };
    let welded: Vec<[u32; 3]> = triangles
        .iter()
        .map(|t| t.map(|i| becomes[i as usize]))
        .filter(|t| !repeats_a_corner(t) && has_area(t))
        .collect();
    without_unused(kept, welded)
}

/// The corners some triangle uses, in their order, and the triangles
/// renumbered to them.
pub fn without_unused(
    positions: Vec<[f32; 3]>,
    mut triangles: Vec<[u32; 3]>,
) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let mut used = vec![false; positions.len()];
    for &i in triangles.iter().flatten() {
        used[i as usize] = true;
    }
    if used.iter().all(|&u| u) {
        return (positions, triangles);
    }
    let mut number = vec![u32::MAX; positions.len()];
    let mut kept = Vec::with_capacity(positions.len());
    for (i, p) in positions.into_iter().enumerate() {
        if used[i] {
            number[i] = kept.len() as u32;
            kept.push(p);
        }
    }
    for i in triangles.iter_mut().flatten() {
        *i = number[*i as usize];
    }
    (kept, triangles)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A closed cube, faces outward.
    fn cube() -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
        let p = (0..8)
            .map(|i| [(i & 1) as f32, ((i >> 1) & 1) as f32, ((i >> 2) & 1) as f32])
            .collect();
        let t = vec![
            [0, 2, 1],
            [1, 2, 3],
            [4, 5, 6],
            [5, 7, 6],
            [0, 1, 4],
            [1, 5, 4],
            [2, 6, 3],
            [3, 6, 7],
            [0, 4, 2],
            [2, 4, 6],
            [1, 3, 5],
            [3, 7, 5],
        ];
        (p, t)
    }

    #[test]
    fn a_cube_is_clean_and_its_faults_are_counted() {
        let (_, t) = cube();
        assert!(edge_defects(&t).is_clean());
        let mut open = t.clone();
        open.pop();
        let d = edge_defects(&open);
        assert_eq!((d.open, d.crowded, d.same_way), (3, 0, 0));
        let mut flipped = t.clone();
        flipped[0] = [0, 1, 2];
        assert_eq!(edge_defects(&flipped).same_way, 3);
        let mut crowded = t.clone();
        crowded.push([0, 2, 7]);
        assert_eq!(edge_defects(&crowded).crowded, 1);
        let mut repeated = t;
        repeated.push([4, 4, 5]);
        assert_eq!(edge_defects(&repeated).repeated_corner, 1);
    }

    #[test]
    fn pieces_hold_by_edges_or_by_corners() {
        let (p, mut t) = cube();
        // A second cube sharing only corner 7 with the first.
        let n = p.len() as u32;
        let shift = |i: u32| if i == 0 { 7 } else { n + i - 1 };
        let second: Vec<[u32; 3]> = cube().1.iter().map(|f| f.map(shift)).collect();
        t.extend(second);
        let (labels, count) = edge_pieces(&t);
        assert_eq!(count, 2);
        assert_eq!(labels[0], 0);
        assert_eq!(labels[12], 1);
        assert_eq!(corner_pieces(n as usize + 7, &t).1, 1);
    }

    #[test]
    fn corners_close_together_become_one_and_slivers_go() {
        let (mut p, t) = cube();
        // Split corner 3 into a copy a hair away, used by half its faces.
        p.push([1.0, 1.0 + 1e-6, 0.0]);
        let mut t2 = t.clone();
        t2[6] = [2, 6, 8];
        t2[7] = [8, 6, 7];
        assert!(!edge_defects(&t2).is_clean());
        let (wp, wt) = weld(&p, &t2, 1e-5);
        assert_eq!(wp.len(), 8);
        assert!(edge_defects(&wt).is_clean());
        // Too far apart to weld.
        let (wp, _) = weld(&p, &t2, 1e-7);
        assert_eq!(wp.len(), 9);
        // A triangle whose corners weld into one goes.
        let mut sliver = t.clone();
        p.push([1.0, 1e-6, 0.0]);
        sliver.push([1, 8, 9]);
        let (_, wt) = weld(&p, &sliver, 1e-5);
        assert_eq!(wt.len(), 12);
    }

    #[test]
    fn welding_across_a_cell_side_still_finds_its_neighbour() {
        // Two corners on either side of a cell border, closer than `within`.
        let within = 0.01;
        let border = within * 8.0;
        let p = vec![
            [border - 0.002, 0.0, 0.0],
            [border + 0.002, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
        ];
        let t = vec![[0, 2, 3], [1, 3, 2]];
        let (wp, _) = weld(&p, &t, within);
        assert_eq!(wp.len(), 3);
    }
}
