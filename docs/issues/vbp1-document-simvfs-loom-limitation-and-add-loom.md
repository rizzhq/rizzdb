---
id: ISS-vbp1
title: "Document SimVfs Loom limitation and add Loom-safe in-memory Vfs test helper"
status: done
priority: P2
milestone: MS-0031
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-vbp1 — Document SimVfs Loom limitation and add Loom-safe in-memory Vfs test helper

## Goal

`SimVfs` uses `std::sync::Mutex`, so calling it from `#[cfg(loom)]` concurrency models mutates
file state outside Loom's causal graph and triggers spurious Store-Load reorderings on adjacent
atomics. Document this constraint in `docs/testing.md` and provide a shared Loom-instrumented
in-memory `Vfs` test helper so new `loom` models do not reinvent ad-hoc mock VFS stubs.

## Outcome

Delivered as specified (local gates: `cargo test -p rizzdb-log --lib mem_vfs`, real Loom run
`RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p rizzdb-log
--release --lib loom_` passing 5/5 in `0.03 s`, `cargo xtask check-disallowed`, and
`scripts/check-closeout.py --pre-push`):

- Added `rizzdb_log::testing::LoomVfs` (`crates/rizzdb-log/src/testing/mem_vfs.rs`, gated behind
  `#[cfg(feature = "testing")]`), a minimal in-memory `Vfs` implementation backed entirely by
  `crate::sync::{Mutex, AtomicU64}` (`loom::sync` under `--cfg loom`, `shuttle::sync` under
  `--cfg shuttle`, `std::sync` otherwise), overriding `open_read` so no `std::sync::Mutex` leaks
  into Loom models.
- Added unit tests covering file CRUD, preallocation, rename, remove, directory locking, and
  `export`, plus two `#[cfg(all(test, loom))]` models (`loom_vfs_publish_then_read_is_causally_visible`
  and `loom_vfs_lock_is_mutually_exclusive`).
- Documented `SimVfs`'s `std::sync::Mutex` limitation under `#[cfg(loom)]` and recommended
  `rizzdb_log::testing::LoomVfs` in `docs/testing.md` (Layer 3 Loom table + Checklist item 8) and
  `crates/rizzdb-log/src/sim.rs`.

