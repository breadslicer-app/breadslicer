/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! The little vector arithmetic the engine needs, on `[f64; 3]`.

pub(crate) type P3 = [f64; 3];

pub(crate) fn add(a: P3, b: P3) -> P3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(crate) fn sub(a: P3, b: P3) -> P3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(crate) fn scale(a: P3, k: f64) -> P3 {
    [a[0] * k, a[1] * k, a[2] * k]
}

pub(crate) fn dot(a: P3, b: P3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn cross(a: P3, b: P3) -> P3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(crate) fn length(a: P3) -> f64 {
    dot(a, a).sqrt()
}

pub(crate) fn distance(a: P3, b: P3) -> f64 {
    length(sub(a, b))
}

/// `a` of length 1, or `None` for a vector too short to have a direction.
pub(crate) fn unit(a: P3) -> Option<P3> {
    let l = length(a);
    (l > 1e-12).then(|| scale(a, 1.0 / l))
}

/// 2 unit vectors at right angles to unit `a` and to each other, `u × v = a`.
pub(crate) fn frame(a: P3) -> (P3, P3) {
    // The world axis least along `a`, so the cross product is well defined.
    // Compared rounded, so a direction that only rounding moved (a set
    // carried across the plate) keeps its helper and draws the same rings.
    let m = a.map(|c| (c.abs() * 1e9).round());
    let helper = if m[0] <= m[1] && m[0] <= m[2] {
        [1.0, 0.0, 0.0]
    } else if m[1] <= m[2] {
        [0.0, 1.0, 0.0]
    } else {
        [0.0, 0.0, 1.0]
    };
    let u = unit(cross(helper, a)).expect("helper is never along a");
    let v = cross(a, u);
    (u, v)
}
