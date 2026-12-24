#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 SynrgStudio
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Compares the engine timings of two builds on this machine (#943).

    python scripts/engine_bench_compare.py --head new/bread-engine-bench \\
        [--base old/bread-engine-bench] [--rounds 3] [--out report.md] \\
        [-- --triangles 20000,100000]

The builds take turns, round after round, so whatever else the machine does
falls on both; the quickest run of each counts. Then each runs once on a
single thread. Without `--base` it reports the one build. It informs and never
fails on a timing: shared machines are noisy. What follows `--` goes to the
programs.
"""

import argparse
import json
import os
import subprocess
import sys
import tempfile

# Differences under these are the machine's noise.
SLOWER = 1.15
HUNGRIER = 1.10
LEAST_MS = 3.0


def run(program, extra, threads=0):
    """The rows of one run, by stage and triangle count."""
    handle, path = tempfile.mkstemp(suffix=".json")
    os.close(handle)
    try:
        command = [program, *extra, "--json", path, "--threads", str(threads)]
        subprocess.run(command, check=True, stdout=subprocess.DEVNULL)
        with open(path, encoding="utf-8") as text:
            return {(r["stage"], r["triangles"]): r for r in json.load(text)}
    finally:
        os.remove(path)


def merge(best, rows):
    """Keeps the quickest time and the least peak of each row."""
    for key, row in rows.items():
        known = best.setdefault(key, {**row, "digests": set()})
        known["ms"] = min(known["ms"], row["ms"])
        known["peak_mb"] = min(known["peak_mb"], row["peak_mb"])
        known["digests"].add(row["digest"])


def measure(programs, extra, rounds):
    """name -> rows, each with `ms_one`, its time on one thread."""
    best = {name: {} for name in programs}
    for turn in range(rounds):
        order = list(programs.items())
        for name, program in order if turn % 2 == 0 else reversed(order):
            merge(best[name], run(program, extra))
    for name, program in programs.items():
        for key, row in run(program, extra, threads=1).items():
            best[name][key]["ms_one"] = row["ms"]
            best[name][key]["digests"].add(row["digest"])
    return best


def verdict(old, new):
    """What to look at in a row, or ''."""
    notes = []
    if old["digests"] != new["digests"]:
        notes.append("**result changed**")
    if max(old["ms"], new["ms"]) >= LEAST_MS:
        if new["ms"] > old["ms"] * SLOWER:
            notes.append("**slower**")
        elif old["ms"] > new["ms"] * SLOWER:
            notes.append("faster")
    if new["peak_mb"] > old["peak_mb"] * HUNGRIER:
        notes.append("**more memory**")
    return ", ".join(notes)


def report(best):
    """The Markdown table of the builds measured."""
    head, base = best["head"], best.get("base")
    lines = ["## Engine timings", ""]
    if base is None:
        lines += ["No build to compare with: this one alone.", ""]
        lines += ["| Stage | Triangles | Time, ms | On 1 thread, ms | Peak, MB |", "|---|--:|--:|--:|--:|"]
    else:
        lines += [
            "Base branch → this branch, taking turns on the same machine; the quickest run counts.",
            "",
            "| Stage | Triangles | Time, ms | On 1 thread, ms | Peak, MB | |",
            "|---|--:|--:|--:|--:|---|",
        ]
    for key, new in head.items():
        old = base.get(key) if base else None
        cell = lambda field: f"{old[field]:.1f} → {new[field]:.1f}" if old else f"{new[field]:.1f}"
        row = [key[0], f"{key[1]:,}", cell("ms"), cell("ms_one"), cell("peak_mb")]
        if base is not None:
            row.append(verdict(old, new) if old else "new")
        lines.append("| " + " | ".join(row) + " |")
    unsteady = sorted({k[0] for rows in best.values() for k, r in rows.items() if len(r["digests"]) > 1})
    if unsteady:
        lines += ["", f"Not the same result on every run: {', '.join(unsteady)}."]
    lines += ["", f"{next(iter(head.values()))['threads']} threads."]
    return "\n".join(lines) + "\n"


def main():
    asked = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    asked.add_argument("--head", required=True)
    asked.add_argument("--base")
    asked.add_argument("--rounds", type=int, default=3)
    asked.add_argument("--out")
    asked.add_argument("extra", nargs="*")
    args = asked.parse_args()
    programs = {"base": args.base, "head": args.head} if args.base else {"head": args.head}
    text = report(measure(programs, args.extra, max(args.rounds, 1)))
    if args.out:
        with open(args.out, "w", encoding="utf-8") as out:
            out.write(text)
    sys.stdout.reconfigure(encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
