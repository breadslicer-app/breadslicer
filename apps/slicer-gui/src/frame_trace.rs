/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! What each frame of the window costs (#936), for the layer step harness:
//! with `BREADSLICER_FRAME_TRACE` naming a file, every frame writes one line
//! there: when it started, the layer on show, the time the 3D view took to
//! draw, the time the rest of the window took, and the time since the frame
//! before. Off, it costs a lookup per frame.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::Write as _;
use std::time::Instant;

/// The file the frames are written to, when set.
const TRACE_ENV: &str = "BREADSLICER_FRAME_TRACE";

struct Trace {
    file: File,
    origin: Instant,
    last: Option<Instant>,
}

thread_local! {
    static TRACE: RefCell<Option<Trace>> = RefCell::new(
        std::env::var_os(TRACE_ENV)
            .and_then(|path| File::create(path).ok())
            .map(|file| Trace { file, origin: Instant::now(), last: None }),
    );
    static FRAME: Cell<Option<(Instant, Option<Instant>, i32)>> = const { Cell::new(None) };
}

fn on() -> bool {
    TRACE.with_borrow(Option::is_some)
}

/// A frame starts, with layer `layer` on show.
pub(crate) fn frame_starting(layer: i32) {
    if on() {
        FRAME.set(Some((Instant::now(), None, layer)));
    }
}

/// The 3D view of the frame is drawn.
pub(crate) fn view_drawn() {
    if let Some((start, _, layer)) = FRAME.get() {
        FRAME.set(Some((start, Some(Instant::now()), layer)));
    }
}

/// The frame is presented: its line is written.
pub(crate) fn frame_presented() {
    let Some((start, drawn, layer)) = FRAME.take() else {
        return;
    };
    let now = Instant::now();
    TRACE.with_borrow_mut(|trace| {
        let Some(trace) = trace.as_mut() else {
            return;
        };
        let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1e3;
        let drawn = drawn.unwrap_or(start);
        let since = trace.last.map_or(0.0, |last| ms(last, start));
        let _ = writeln!(
            trace.file,
            "{:.1}\t{layer}\t{:.2}\t{:.2}\t{since:.1}",
            ms(trace.origin, start),
            ms(start, drawn),
            ms(drawn, now),
        );
        trace.last = Some(start);
    });
}
