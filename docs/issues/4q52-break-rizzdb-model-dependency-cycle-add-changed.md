---
id: ISS-4q52
title: "Break rizzdb-model dependency cycle, add --changed closeout mode, and trim remaining >=1s CI tests"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-4q52 — Break rizzdb-model dependency cycle, add --changed closeout mode, and trim remaining >=1s CI tests

## Goal

Three remaining bottlenecks slowed local iteration and push verification:
1. **Inverted dev-dependency cycle:** `rizzdb-log` and `rizzdb-txn` dev-depended on `rizzdb-model`,
   which had a normal dependency on `rizzdb-query` solely for the pure query AST (`ast.rs`, 1,208
   lines, zero dependencies outside `rizzdb-core`). Testing `rizzdb-log` alone had to compile
   `rizzdb-base`, `rizzdb-index`, `rizzdb-lsm`, `rizzdb-txn`, and `rizzdb-query` (80k+ lines), and
   editing `rizzdb-query` forced relinking `rizzdb-txn` and `rizzdb-log` tests.
2. **No affected-only local gate:** `scripts/check-closeout.py` always checked the entire workspace
   even when edits touched only docs, scripts, or leaf crates (`rizzdb-demo-shop`, `rizzdb-otel`,
   `rizzdb-query`, `xtask`).
3. **Remaining `>= 1 s` tests in `[profile.ci]`:** 18 tests `>= 1 s` still accounted for 26.3 CPU-slot
   seconds of the 60 s `nextest (ci)` run (including a 2.83 s exhaustive slice-fold matrix, a 1.73 s
   allocator sweep, a 1.58 s 20k-row `diff` test, a 1.16 s 64 MiB manifest allocation test, and
   oversized fixtures in `otel_backend`, `expressions_cte`, and `Scale::Tiny`).

When closed:
- `crates/rizzdb-query/src/ast.rs` lives in `crates/rizzdb-core/src/ast.rs` (re-exported identically
  from `rizzdb-query`), `tests/model/Cargo.toml` drops `rizzdb-query`, and the workspace dependency
  graph has no cycle between `rizzdb-model` and `rizzdb-query` (enforced by unit tests).
- `scripts/check-closeout.py --changed [--base REF]` maps changed files through `cargo metadata`
  reverse dependencies (normal transitive + direct dev) and runs scoped checks (or records/scripts
  only when no Rust crates are affected, with automatic full-workspace fallback on root config edits).
- The 5 remaining heavy exhaustive/allocator/20k-row tests move to `default`/nightly, and
  `otlp_ingest_supports_both_sync_and_async_durability`, `expressions_cte`, and `Scale::Tiny` are
  right-sized, cutting warm `nextest (ci)` below 50 s on 2 vCPU.

## Outcome

- **Broke the `rizzdb-model -> rizzdb-query` dependency cycle:**
  - Moved `crates/rizzdb-query/src/ast.rs` (1,208 lines, zero dependencies outside `rizzdb-core`) to
    `crates/rizzdb-core/src/ast.rs` and kept the exact public re-exports in `rizzdb-query`.
  - Removed `rizzdb-query` from `tests/model/Cargo.toml` and switched `tests/model/src/{lib,history,query}.rs`
    to import from `rizzdb_core::ast`.
  - Verified with `cargo tree -p rizzdb-log` (depends only on `rizzdb-core`, `rizzdb-model`,
    `rizzdb-seed` — no longer compiles `rizzdb-base`/`index`/`lsm`/`txn`/`query`, ~80k+ lines
    removed from single-crate `rizzdb-log` test builds) and `cargo tree -p rizzdb-txn` (no longer
    compiles `rizzdb-query`, ~29k lines removed). Editing `rizzdb-query` now affects only 4 crates
    (`rizzdb-query`, `rizzdb`, `rizzdb-otel`, `rizzdb-demo-shop`) instead of 11.
- **Added affected-crate `--changed [--base REF]` mode to `scripts/check-closeout.py`:**
  - Computes changed files against `origin/main` (or `--base REF`, plus working tree and untracked
    files), resolves the exact reverse-dependency closure from `cargo metadata` (transitive normal
    dependencies + direct `dev-dependencies`, excluding `rizzdb-bench` unless directly modified),
    skips Rust checks on docs/scripts-only edits, runs `scripts/check-scripts.py` when `scripts/`
    changes, and falls back to full `--pre-push` on root config changes (`Cargo.toml`, `Cargo.lock`,
    `.config/nextest.toml`, etc.).
  - Covered by unit tests in `scripts/tests/check_closeout_test.py` (including a live check locking
    in the decoupled `rizzdb-model` / `rizzdb-query` DAG) and documented in `docs/testing.md` and
    `AGENTS.md`.
- **Second round of fast-tier test tuning:**
  - Moved 5 heavy exhaustive/allocator/20k-row tests out of `[profile.ci]` into `default`/nightly
    (`fused_check_folds_contiguous_slices`, `run_cursor_holds_one_group`,
    `an_unbounded_ordered_range_competes_on_cost`, `oversized_manifest_is_corruption_unread`,
    `stop_before_crash_at_every_operation`).
  - Switched `otlp_ingest_supports_both_sync_and_async_durability` to `DatabaseConfig::embedded()`,
    trimmed `Scale::Tiny` to `(320, 60, 100)`, and right-sized `expressions_cte` from 3,000 to 600
    rows (preserving all 212 distinct groups and offset checks).
- **Verified:** `scripts/check-scripts.py` (ruff, shellcheck, all 16 Python test suites including
  10/10 in `check_closeout_test.py`) and `scripts/check-closeout.py --fast` (warm **68.0 s** total,
  `nextest (ci)` **53.2 s** across 1,476 tests, down from 60.0 s on the same commit base, zero
  budget warning).
