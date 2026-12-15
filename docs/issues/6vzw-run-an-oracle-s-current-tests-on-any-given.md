---
id: ISS-6vzw
title: "Run an oracle's current tests on any given commit in one command"
status: done
priority: P1
milestone: MS-0038
depends: []
created: 2026-12-15
closed: 2026-12-15
---

# ISS-6vzw — Run an oracle's current tests on any given commit in one command

## Goal

Showing that an oracle finds a defect on the commit before its fix and not on the fix (the
MS-0037 exit criterion 2, and the check every MS-0038 fix will want) took a hand-made port per
oracle and commit: a saved diff applied with `git apply --3way` and its conflicts resolved for
the type oracle, copied `peak.rs` and `tests/resource/main.rs` for the resource oracle, a git
worktree, and a separate `CARGO_TARGET_DIR` (two worktrees at different commits sharing one
target directory produced a bogus "method not found" compile error). About 10 minutes of setup
per commit, and one run was invalidated by changing the shared worktree while it built.

When this closes, one command (a script under `scripts/`) takes an oracle (`type` or
`resource`), one or more commits and optional seeds; for each commit it makes a worktree with
its own target directory, ports the oracle's current files onto it, builds, runs the oracle,
and prints the findings per commit, so "found on the parent, gone on the fix" is a one-line
check. A commit the port cannot apply to is reported, not guessed.

## Behavior

`scripts/oracle-at.py {type|resource} COMMIT... [--seeds N...] [--filter EXPR] [--oracle-rev REV]`:

- per commit, a detached worktree `~/.cache/rizzdb-oracle-at/wt-<sha12>` (reset and cleaned
  when reused) and its own `CARGO_TARGET_DIR` `target-<sha12>`;
- the port: when the commit lacks the oracle's marker file, the diff of the oracle's introducing
  commit on its wiring paths, applied with `git apply --3way`; then the oracle's own files copied
  from `--oracle-rev` (default `HEAD`). A wiring that does not apply reports the commit as
  `port failed` with the unapplied files; nothing is resolved by hand or guessed;
- `cargo nextest run --no-run` (a failure reports `build failed`), then one run per seed with
  `RIZZDB_SEED`, each logged under `logs/`;
- findings parsed from the logs (type: `type/value agreement:` with its `SQL:`; resource:
  `<Class> case <n>:` with its reproduction and SQL), deduplicated; the report lists them per
  commit and, between consecutive commits, how many are gone, new and on both.
- Exit 0 when every commit ran, 1 otherwise.

## Tests

- `scripts/tests/oracle_at_test.py` (toy repository): the wiring applies to an older commit and
  current files replace the oracle's; a commit with the oracle gets only the files; a conflicting
  wiring raises `PortError`; findings keep continuation lines and deduplicate; the report compares
  consecutive commits.
- End to end: the resource oracle on `c9c654b` (parent of the `ISS-05x7` fix) and `112a1e6`
  (the fix), seed 2, reproduces the MS-0037 figures; the type oracle finds a reintroduced `AVG`
  scale defect on a throwaway commit and nothing on its parent.

## Outcome

`scripts/oracle-at.py` runs the `type` or `resource` oracle on any commits in one command, as
specified above; `docs/testing.md` lists it. Measured end to end:

- Resource, seed 2: `c9c654b` (parent of the `ISS-05x7` fix) 24 findings, `112a1e6` (the fix)
  20, "4 gone, 0 new, 20 on both", the MS-0037 figures; both ported from the current oracle
  with no manual step (two release builds, about 25 minutes on this 4-vCPU devbox).
- Type: `HEAD` 0 findings; a throwaway commit whose row-path `LENGTH` returns text, 4 findings
  ("described Int64, returned Text"), "0 gone, 4 new".
- The type oracle's wiring does not apply to commits before the `sql/mod.rs` refactor that
  preceded it (for example `9afae87`, the `ISS-8jzr` parent MS-0037 ported by hand): the
  script reports `port failed` with the conflicting file there. Every MS-0038 commit carries
  the oracle, so it only copies its current files.
- A `--filter` that matches no test is reported ("no test matched") instead of reading as a
  clean run.

Also fixed: `cargo xtask count-lines` failed on `main` (a test file missing from its list),
found when recording the MS-0038 activation baseline.
