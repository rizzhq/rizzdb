---
id: ISS-6vzw
title: "Run an oracle's current tests on any given commit in one command"
status: planned
priority: P1
milestone: MS-0038
depends: []
created: 2026-12-15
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
