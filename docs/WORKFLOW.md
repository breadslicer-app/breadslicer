# How we work: ideas, issues and micro-PRs

Since 2026-10-26 the working tracker is the **issues of [breadslicer-app/breadslicer](https://github.com/breadslicer-app/breadslicer/issues)**:
- [`ROADMAP.md`](ROADMAP.md) holds the current direction decisions;
- issues are named `BS-<number>: title`.

## New ideas

1. Damian drops ideas into a list, just as they come: in an issue labelled `idea`, or in a file.
2. The list gets sorted:
   - duplicates are merged into existing issues;
   - big ideas are split into small parts;
   - each one gets its "what" and its "when is it done".
3. Each one is filed as an issue with its area (`area: …`) and state (`state: backlog`), and its dependencies are linked ("Depends on #n").
4. Anything that is Damian's call (priority, design, visible behavior) gets asked, never made up.

## Micro-PRs

- **Size:** a PR resolves one issue or one small part of one. Ten small PRs are better than one giant one.
- **Branches:** `dev` holds the work in progress; `main` holds what was released. A task branch,
  `issue/<n>-<slug>` (for example `issue/3-support-without-prism`), starts from `dev` and its PR goes
  back into `dev`. At a release, `dev` goes into `main` in one PR and the version tag is put on `main`.
- **Two channels:** a release is built from `main` and installs as Breadslicer; a dev build is built
  from `dev` with `BREADSLICER_VERSION=X.Y.Z-dev.N`, installs as Breadslicer Dev beside it and is
  published as a GitHub pre-release. Each one's updater offers only versions of its own channel.
- **PR content:** what changed and why; how it was tested (which tests ran; what still needs testing by hand); and `Closes #n`, or `Part of #n` if it covers one part.
- **Merge:** Damian does it. GitHub runs the engine's checks on every PR (`.github/workflows/engine.yml`):
  its crates keep clear of the application, their tests pass on Windows and Linux, and its timings
  against the base branch show in the run's summary. The application's own tests run on the
  developer's machine, so the PR still states which ones ran.
- **The same checks by hand:** `python scripts/check_engine_boundaries.py`,
  `cargo test-engine --profile quick-release` and `cargo bench-engine`.
- **Repository rules that still apply:**
  - nothing is printed or published without authorization;
  - every new build goes in its own folder;
  - data protections are never weakened.

## Labels

- **`area: …`:** supports, hollow, slicing, editor, etc.
- **`state: …`:** `in progress`, `todo`, `backlog`, `triage`, `paused`.
- **`roadmap`:** part of the overall plan.
- **`idea`:** ideas not sorted yet.
- **`microPR`:** small and ready to pick up.
