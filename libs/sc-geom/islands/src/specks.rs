/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Tiny starts close together become one.
//!
//! A textured surface (hair, scales, cloth) starts as many specks that one
//! support holds together. Small starts are visited from the largest growth
//! down; each joins the nearest small start already kept within reach, or is
//! kept itself. Only kept starts take others, so specks never chain into a
//! single island over a whole face.

use std::collections::HashMap;

/// Growth under which a start counts as a speck (mm²).
pub(crate) const SPECK_GROWTH_MM2: f64 = 1.0;

/// Plan distance within which a speck joins a kept one (mm). Farther, a
/// tip on the kept one no longer holds the speck: it gets its own.
pub(crate) const JOIN_REACH_MM: f64 = 0.5;

/// Layers apart within which a speck joins a kept one.
pub(crate) const JOIN_LAYERS: i64 = 2;

/// What the merge reads of a start.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Speck {
    pub(crate) layer: i64,
    pub(crate) plan: [f64; 2],
    pub(crate) growth_mm2: f64,
    /// Starts join only starts of their own kind: a free start must never
    /// vanish into a ledge, which the caller leaves to its overhang rule.
    pub(crate) attached: bool,
}

/// For each start (given in output order), the start it joined, if any.
pub(crate) fn join_specks(starts: &[Speck]) -> Vec<Option<usize>> {
    let mut joined = vec![None; starts.len()];
    let mut order: Vec<usize> = (0..starts.len())
        .filter(|&n| starts[n].growth_mm2 < SPECK_GROWTH_MM2)
        .collect();
    order.sort_by(|&a, &b| {
        starts[b]
            .growth_mm2
            .total_cmp(&starts[a].growth_mm2)
            .then(a.cmp(&b))
    });
    let bucket = |p: [f64; 2]| {
        (
            (p[0] / JOIN_REACH_MM).floor() as i64,
            (p[1] / JOIN_REACH_MM).floor() as i64,
        )
    };
    let mut kept: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for n in order {
        let s = starts[n];
        let (bx, by) = bucket(s.plan);
        let mut best: Option<(f64, usize)> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                let Some(list) = kept.get(&(bx + dx, by + dy)) else {
                    continue;
                };
                for &k in list {
                    let o = starts[k];
                    if o.attached != s.attached || (o.layer - s.layer).abs() > JOIN_LAYERS {
                        continue;
                    }
                    let d = (o.plan[0] - s.plan[0]).hypot(o.plan[1] - s.plan[1]);
                    if d > JOIN_REACH_MM {
                        continue;
                    }
                    let better = match best {
                        None => true,
                        Some((bd, bk)) => d < bd || (d == bd && k < bk),
                    };
                    if better {
                        best = Some((d, k));
                    }
                }
            }
        }
        match best {
            Some((_, k)) => joined[n] = Some(k),
            None => kept.entry((bx, by)).or_default().push(n),
        }
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speck(x: f64, growth: f64) -> Speck {
        Speck {
            layer: 10,
            plan: [x, 0.0],
            growth_mm2: growth,
            attached: false,
        }
    }

    #[test]
    fn only_kept_starts_take_others() {
        // A largest: B joins A, C is too far from A and stays.
        let j = join_specks(&[speck(0.0, 0.5), speck(0.4, 0.2), speck(0.8, 0.2)]);
        assert_eq!(j, vec![None, Some(0), None]);
        // B largest: A and C both join B.
        let j = join_specks(&[speck(0.0, 0.2), speck(0.4, 0.5), speck(0.8, 0.2)]);
        assert_eq!(j, vec![Some(1), None, Some(1)]);
    }

    #[test]
    fn large_starts_and_other_kinds_stay_apart() {
        let mut ledge = speck(0.15, 0.2);
        ledge.attached = true;
        let j = join_specks(&[speck(0.0, 5.0), speck(0.25, 0.2), ledge]);
        assert_eq!(j, vec![None, None, None]);
    }
}
