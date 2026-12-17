---
id: ISS-j5js
title: "Run count-lines in CI and derive its test-file list"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
---

# ISS-j5js — Run count-lines in CI and derive its test-file list

## Goal

`cargo xtask count-lines` keeps a hand-written list of test files under `crates/*/src`
(`TEST_FILES`), and no CI job runs it. It failed silently twice: when
`crates/rizzdb-txn/src/sim_history_tests.rs` was added and when `crates/rizzdb-exec/src/tests.rs`
was created, both found only when a milestone needed the line count. Deleting a listed file
breaks it the same way.

When this closes, the list is derived (for example from file names or `#[cfg(test)]` modules)
and push `ci.yml` runs `count-lines` or its classification check, so a new or deleted test file
cannot break the count unnoticed.

## Outcome

`cargo xtask count-lines` derives the test files under `crates/*/src` instead of listing them:
a file named `*tests.rs` or `*_loom.rs`, under a `tests/` or `loom_*/` directory, or under the
module directory of another test file. These are the names the old check already required, so
the 34 listed files classify exactly as before (same totals). A new or deleted test file no
longer breaks the count. Push `ci.yml` and `scripts/check-closeout.py --pre-push` run
`count-lines` after `check-disallowed`. The classification rule is in `docs/testing.md`.
