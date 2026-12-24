#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 SynrgStudio
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Fails when an engine crate reaches the application or a drawing library (#942).

    python scripts/check_engine_boundaries.py

An engine crate is every workspace crate under `libs/`, plus the headless
programs in HEADLESS. It may not depend, directly or through other crates, on
a crate under `apps/` or on a windowing or drawing library. The graph is the
one Cargo resolves, on every platform, dev and build dependencies included,
so it needs no compiler run.
"""

import json
import re
import subprocess
import sys
from collections import deque

HEADLESS = {"sc-slicer-cli", "sc-profiles-converter", "bread-engine-bench"}
# Windows, widgets and drawing. A headless program opens none of these.
GUI = re.compile(
    r"^(slint(-.*)?|i-slint-.*|winit(-.*)?|wgpu(-.*)?|naga|skia-.*|egui(-.*)?|eframe|iced(-.*)?"
    r"|gtk.*|glutin.*|softbuffer|rfd|arboard|muda|tray-icon|tao|wry|tauri(-.*)?)$"
)


def forbidden(package, root):
    """Why a crate may not be reached, or None."""
    if GUI.match(package["name"]):
        return "a windowing or drawing library"
    path = package["manifest_path"].replace("\\", "/")
    if package["source"] is None and path.startswith(f"{root}/apps/"):
        return "part of an application"
    return None


def reached(start, edges):
    """Every package id reachable from `start`, with the way there."""
    way = {start: [start]}
    queue = deque([start])
    while queue:
        here = queue.popleft()
        for there in edges.get(here, ()):
            if there not in way:
                way[there] = way[here] + [there]
                queue.append(there)
    return way


def broken_boundaries(metadata):
    """(engine crates checked, [(crate, why, [names on the way])])."""
    root = metadata["workspace_root"].replace("\\", "/")
    packages = {p["id"]: p for p in metadata["packages"]}
    members = set(metadata["workspace_members"])
    # Another crate's dev dependencies are not built with it, so only a
    # crate's own ones count; `resolve` lists the kinds of each edge.
    normal, own = {}, {}
    for node in metadata["resolve"]["nodes"]:
        for dep in node["deps"]:
            own.setdefault(node["id"], []).append(dep["pkg"])
            if any(kind["kind"] != "dev" for kind in dep["dep_kinds"]):
                normal.setdefault(node["id"], []).append(dep["pkg"])
    engine = [
        i
        for i in members
        if packages[i]["manifest_path"].replace("\\", "/").startswith(f"{root}/libs/")
        or packages[i]["name"] in HEADLESS
    ]
    broken = []
    for crate in sorted(engine, key=lambda i: packages[i]["name"]):
        way = reached(crate, {**normal, crate: own.get(crate, [])})
        for there, path in way.items():
            why = forbidden(packages[there], root) if there != crate else None
            if why:
                # The nearest one says it; the rest come in with it.
                broken.append((packages[crate]["name"], why, [packages[i]["name"] for i in path]))
                break
    return len(engine), broken


def main():
    command = ["cargo", "metadata", "--locked", "--all-features", "--format-version", "1"]
    out = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
    if out.returncode:
        sys.exit(out.stderr)
    checked, broken = broken_boundaries(json.loads(out.stdout))
    for crate, why, path in broken:
        print(f"{crate} reaches {path[-1]}, {why}: {' -> '.join(path)}")
    if not checked:
        sys.exit("no engine crate found: the check itself is broken")
    if broken:
        sys.exit(f"{len(broken)} broken boundaries; see scripts/check_engine_boundaries.py")
    print(f"{checked} engine crates checked: none reaches an application or a drawing library")


if __name__ == "__main__":
    main()
