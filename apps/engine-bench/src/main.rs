/*
 * SPDX-FileCopyrightText: 2026 SynrgStudio
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

//! Times the geometry engine, stage by stage, and measures its memory
//! (#943). It calls the engine crates directly: no window, no drawing.
//!
//! ```text
//! cargo bench-engine [--triangles 20000,100000,500000] [--repeat 3] \
//!     [--threads N] [--stages repair,hollow] [--json out.json]
//! ```
//!
//! The model is made by code ([`model`]), so everybody measures the same
//! one. Each stage runs `--repeat` times, and on until [`LEAST_TIMED_MS`] have
//! gone by; the quickest counts. One more run, untimed, counts the memory it
//! takes at its peak. The digest tells two builds' results apart.
//!
//! Timings only compare on one machine: `scripts/engine_bench_compare.py`
//! runs two builds taking turns.

mod memory;
mod model;
mod stages;

use std::process::ExitCode;
use std::time::Instant;

use serde_json::json;

use crate::stages::{Inputs, STAGES};

/// How long a stage is timed at least: a run of a few milliseconds needs many
/// of them before its quickest one settles.
const LEAST_TIMED_MS: f64 = 250.0;

struct Args {
    triangles: Vec<usize>,
    repeat: usize,
    threads: usize,
    stages: Vec<String>,
    json: Option<String>,
}

fn args() -> Result<Args, String> {
    let mut out = Args {
        triangles: vec![20_000, 100_000, 500_000],
        repeat: 3,
        threads: 0,
        stages: STAGES.iter().map(|s| s.name.to_owned()).collect(),
        json: None,
    };
    let mut given = std::env::args().skip(1);
    while let Some(name) = given.next() {
        let value = given.next().ok_or(format!("{name} needs a value"))?;
        let number = |v: &str| v.parse::<usize>().map_err(|_| format!("{name}: {v}?"));
        match name.as_str() {
            "--triangles" => {
                out.triangles = value.split(',').map(number).collect::<Result<_, _>>()?;
            }
            "--repeat" => out.repeat = number(&value)?.max(1),
            "--threads" => out.threads = number(&value)?,
            "--json" => out.json = Some(value),
            "--stages" => {
                out.stages = value.split(',').map(str::to_owned).collect();
                for asked in &out.stages {
                    if !STAGES.iter().any(|s| s.name == asked) {
                        let known: Vec<_> = STAGES.iter().map(|s| s.name).collect();
                        return Err(format!("no stage {asked}; there are {}", known.join(", ")));
                    }
                }
            }
            _ => return Err(format!("unknown option {name}")),
        }
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args = match args() {
        Ok(args) => args,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    if args.threads > 0 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(args.threads)
            .build_global()
            .expect("the thread pool is not started yet");
    }
    let threads = rayon::current_num_threads();
    let mut rows = Vec::new();
    println!("stage\ttriangles\tthreads\tms\tpeak_mb\tdigest");
    for &triangles in &args.triangles {
        let inputs = Inputs::new(triangles);
        for stage in STAGES
            .iter()
            .filter(|s| args.stages.iter().any(|a| a == s.name))
        {
            let run = (stage.prepare)(&inputs);
            let (mut best, mut spent, mut runs) = (f64::INFINITY, 0.0, 0);
            while runs < args.repeat || spent < LEAST_TIMED_MS {
                let start = Instant::now();
                let result = run();
                let ms = start.elapsed().as_secs_f64() * 1e3;
                (best, spent, runs) = (best.min(ms), spent + ms, runs + 1);
                drop(result);
            }
            let (result, peak) = memory::peak_of(&run);
            let peak_mb = peak as f64 / 1e6;
            let digest = format!("{:016x}", result.digest());
            println!(
                "{}\t{}\t{threads}\t{best:.1}\t{peak_mb:.1}\t{digest}",
                stage.name, inputs.triangles
            );
            rows.push(json!({
                "stage": stage.name, "triangles": inputs.triangles, "threads": threads,
                "ms": best, "peak_mb": peak_mb, "digest": digest,
            }));
        }
    }
    if let Some(path) = args.json {
        let text = serde_json::to_string_pretty(&rows).expect("plain rows");
        if let Err(why) = std::fs::write(&path, text) {
            eprintln!("{path}: {why}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
