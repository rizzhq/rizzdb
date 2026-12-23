---
id: ISS-567p
title: "Add deterministic ordered-index readiness guard and audit tests for missing wait_index_ready"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-567p — Add deterministic ordered-index readiness guard and audit tests for missing wait_index_ready

## Goal

Audit tests across the workspace that call `create_ordered_index*` (which builds asynchronously) and ensure every test expecting an immediately usable ordered index waits deterministically via `wait_index_ready` (or a new convenience helper such as `create_ordered_index_ready` under test helpers / `Engine`), eliminating CPU-speed-sensitive `NotCovered` flakes on slower CI runners.

## Outcome

- Added [`EngineInner::create_ordered_index_ready`](../../crates/rizzdb-txn/src/ddl.rs) as a deterministic convenience wrapper that creates an ordered index and waits via `wait_index_ready` until `IndexReady` is visible (`visible_ts >= ready_ts`), returning `(IndexId, Timestamp)`.
- Audited all workspace `create_ordered_index*` call sites and updated the three tests that assumed immediate ordered-index readiness without waiting (`chunked_txn::chunked_commit_cancelled_only_table_with_derived_index_does_not_deadlock`, `index::indexes_survive_recovery_as_definitions`, and `verify_scrub::verify_clean_row_and_column_databases_with_all_indexes_and_blobs`) to call `create_ordered_index_ready` (leaving tests that explicitly test in-flight/unready builds or already call `wait_index_ready` / `settle` / `wait_indexes_readable` untouched).
- Verified all 36 tests across `chunked_txn`, `index`, and `verify_scrub` in `rizzdb-txn::fast`.

