---
id: MS-0045
title: "Core engine rewrite cuts: unified .seg store, streaming CTE/window executor, native arrays, and memory/FD bounds"
status: planned
created: 2026-12-23
---

# MS-0045 — Core engine rewrite cuts: unified .seg store, streaming CTE/window executor, native arrays, and memory/FD bounds

## Goal

Raise every non-server core engine subsystem in [`docs/readiness-rubric.md`](../readiness-rubric.md)
above the v1 production-readiness bar (`Readiness >= 7.0`, zero core oracle blind spots, sharp
reduction in `Det-Struct` duplication) by **deleting and rewriting** the three structurally broken
engine areas identified by the 4-domain architecture audit and `cargo xtask health` baseline,
plus closing the remaining targeted transactional/session hardening gaps (server runtime,
`protocol.rs`, graceful shutdown, and embedded facade parity are folded into [MS-0024](0024-production-hosted-server-ops-and-decoupled-cloud.md)):

1. **Rewrite Cut 1 — Native `Array(T)` & `Timestamptz` values + lock-free `MemorySlot` (`core`):**
   - Replace `Value::Text("{...}")` storage for `DataType::Array(T)` with a typed/canonical
     order-preserving representation supporting element-wise SQL comparison (`<`, `=`, `ORDER BY`,
     `GROUP BY`, `DISTINCT`, `JOIN`, and `USING ORDERED` indexes), isolate `int2vector`/`oidvector`
     whitespace fallback from SQL array literals, and give `Timestamptz` a distinct `Value` variant
     so `+00` formatting never leaks across `&Value` formatters.
   - Replace `MemorySlot::set`'s swap-then-saturating-`sub_bytes` race with signed/delta atomic
     accounting (plus a concurrent/Loom test), align `MemoryShares` to a real total budget, and
     meter `read_blob` / `ReadOnlyOverlayVfs` allocations against `MemoryManager`.
2. **Rewrite Cut 2 — Unified `SegmentedIndexStore<F>` & FD-bounded `.seg` lifecycle (`seg-orch` + `txn-core`):**
   - Delete the three copy-pasted `.seg` orchestration stores (`bitmap_segments.rs`,
     `json_bitmap.rs`, `fts.rs` — 46.1% intra-duplication, `Det-Struct 0.8/10`) and their 3×
     duplicated `recovery.rs` / `txn/ddl.rs` paths; replace them with one generic
     `SegmentedIndexStore<F: SegmentFamily>` backed by a shared bounded `SegmentFiles` FD pool
     (matching `RunFiles`), unified `ResidentMeta` accounting, tiered base-build spill compaction,
     `close.enter()` gating, a retryable post-commit build state machine (parallel to `build.rs`),
     and a unified Step 5b `ENOSPC` fallback across all three families (plus `BitmapSnapshot::covers`
     and dropped-column-table `scrub_step` fixes).
   - Harden `txn-core` concurrency and spill integrity: wait on `wait_chunked_publish_done()` in
     `EngineInner::await_visible` (eliminating 100% busy-spin behind chunked commits), replace
     `RowLockTable`'s global 80-shard stop-the-world deadlock scan, route `Txn::lock_row` through
     `sequence_section()` + `assigned_ts` with `SkipLocked` cleanup, add CRC-32C framing to chunked
     spill files (`SpillRun`, `KeySpillRun`, `IdSpillBuffer`, `RowSpillBuffer`, `IndexSpillFile`),
     and bound spilled-txn auxiliary state (`TxnIndexes`, `key_refs`, `delete_preimages`,
     subscription batches).
3. **Rewrite Cut 3 — Streaming/spilling CTE, Subquery, `Window` & Set-op execution + transactional GUCs & unified FK/DML (`exec-subq`, `exec-core`, `query`, `wire-copy`):**
   - Delete `crates/rizzdb-exec/src/subquery.rs`, `crates/rizzdb-exec/src/window.rs`,
     `open_set_op_rows`, dead `crates/rizzdb-sql/src/decorrelate.rs`, and duplicate
     `rizzdb-query/src/sql/{fk,dml}.rs`.
   - Rewrite non-recursive CTEs as bounded DAG/spilled-spool plan nodes (eliminating the $2^{28}$
     clone OOM bomb) with bind-time schema-qualified view references; rewrite `WithRecursive`,
     `WithSubqueries`, `CorrelatedJoin`, `Window` (partition-streaming/spilling over `RunSorter`,
     sharing batch projection with `project_set`), and `INTERSECT`/`EXCEPT` as `BatchStream`
     operators that own their `Reservation` for the lifetime of the iterator; disable memoization
     for volatile correlated subqueries (`nextval`/`random`); fix `SortedAggIter`
     `STRING_AGG(DISTINCT)` spill dedup; and consolidate FK/`CompiledTableConstraints` into one
     shared module.
   - Make `SqlSession` GUCs (`search_path`, `lock_timeout`) transactional across `ROLLBACK`,
     aborted transactions, and `ROLLBACK TO SAVEPOINT` (plus `SET LOCAL` and list-aware quoting),
     fix `COPY public.<table>` schema-qualification stripping, and add an RAII rollback guard to
     `with_stmt_savepoint`.
4. **Close all core oracle blind spots:**
   - Extend SQLancer/PG19 differentials to `ARRAY`, `UUID`, `TIMESTAMPTZ`, `Window`, `WITH
     RECURSIVE`, `INTERSECT`/`EXCEPT`, `RIGHT`/`FULL` joins, volatile correlated subqueries, and
     multi-CTE DAGs; extend `spill_oracle_harness` to `Window`, `WithRecursive`, `CorrelatedJoin`,
     `RIGHT`/`FULL`/`CROSS` joins, `STRING_AGG(DISTINCT)`, and live reservation retention; add
     concurrent `MemorySlot` tests, `.seg` FD-cap tests, 3-family `ENOSPC` crash tests, and
     chunked-publish committer interleaving tests in Shuttle/Loom.

Target structural baseline movement (`cargo xtask health`):
- `seg-orch`: `Det-Struct` `0.8` → `>= 6.5`, intra duplication `46.1%` → `< 15%`, oracle gaps `3` → `0`.
- `exec-subq`: `Det-Struct` `4.3` → `>= 7.0`, oracle gaps `3` → `0`, BARS `Readiness` `3.5` → `>= 7.5`.
- All 12 non-server core subsystems at BARS `Readiness >= 7.0` with `0` core oracle gaps.

Full issue breakdown, exit criteria, ADRs, and execution protocol are finalized with the user at
activation.

