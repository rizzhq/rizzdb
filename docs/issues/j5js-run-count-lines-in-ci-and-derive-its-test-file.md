---
id: ISS-j5js
title: "Run count-lines in CI and derive its test-file list"
status: planned
priority: P2
depends: []
created: 2026-12-17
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
