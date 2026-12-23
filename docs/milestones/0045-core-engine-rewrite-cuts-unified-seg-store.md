---
id: MS-0045
title: "Core engine rewrite cuts: unified .seg store, streaming CTE/window executor, native arrays, and memory/FD bounds"
status: active
created: 2026-12-23
activated: 2026-12-23
---

# MS-0045 — Core engine rewrite cuts: unified `.seg` store, streaming CTE/window executor, native arrays, and memory/FD bounds

## Goal

Raise every non-server core engine subsystem in [`docs/readiness-rubric.md`](../readiness-rubric.md)
above the v1 production-readiness bar (`Readiness >= 7.0`, zero core oracle blind spots, sharp
reduction in `Det-Struct` duplication) by **deleting and rewriting** the three structurally broken
engine areas identified by the 4-domain architecture audit and `cargo xtask health` baseline,
grounded in verified reference designs in [`docs/references.md`](../references.md) (server runtime,
`protocol.rs`, graceful shutdown, and embedded facade parity live in
[MS-0024](0024-production-hosted-server-ops-and-decoupled-cloud.md)):

1. **Rewrite Cut 1 — Native `Array(T)` & `Timestamptz` values + drift-free `MemoryManager` (`core`):**
   - **Separate compact binary storage from order-preserving index keys** (PG `ArrayType` in
     `refs/postgres/src/include/utils/array.h` + `refs/arrow-rs/arrow-row/src/list.rs`): replace
     `Value::Text("{...}")` for `DataType::Array(T)` with a contiguous binary `ArrayVal(Arc<[u8]>)`
     (`Value::Array`, `ColumnVec::Array`, `BlobKind::Array`, keeping `size_of::<Value>() == 24` and
     zero-copy out-of-row `.blb` storage), paired with a dedicated prefix-free `key.rs` encoder
     (`0x01` non-null elem, `0x02` null elem, `0x00` end-of-elements, followed by `(ndim, dims,
     lbounds)` tie-breaker *after* `0x00`, invertible via `!b` for `DESC`).
   - **Exact PG array semantics** (`refs/postgres/src/backend/utils/adt/arrayfuncs.c`): inner `NULL`
     sorts **LAST** (`NULL > non-NULL`, never reusing `Value::Ord` / Cockroach NULLs-first),
     `Decimal::cmp_mixed` / `Decimal::canonical_key()` for mixed-scale `NUMERIC[]` (`{1.0} = {1.00}`),
     exclude `Array(Json)` from `is_orderable()`, and hard-split `int2vector`/`oidvector`
     whitespace parsing (OID 22/30 only, 0-based, 1D, no NULLs) out of `parse_pg_array`.
   - **Distinct `Value::Timestamptz(TimestampMicros)`** keeping `PhysicalType::I64` (zero changes
     to `ColumnVec`/`colblock.rs`/`key.rs`, fixing all `&Value` formatter leaks; cross-temporal
     `sql_set_eq`/`sql_set_hash` + WAL codec tag).
   - **Drift-free `MemoryManager` & hard global cap** (DuckDB `refs/duckdb/src/storage/buffer/buffer_pool.cpp`
     + DataFusion `memory_pool/`): store `used[COUNT]` and `total_used` as signed `AtomicI64`
     clamped to `>= 0` only on read (eliminating `MemorySlot::set` swap-then-saturating-sub drift;
     add delta methods on `MemorySlot` + Loom/concurrent test), partition `MemoryShares::from_budget`
     to `<= 100%` (amending `ADR-0088`), enforce `total_used <= total_budget` in
     `try_claim_bounded`, and meter `read_blob` / `ReadOnlyOverlayVfs`.
2. **Rewrite Cut 2 — Unified `SegmentedIndexStore<F>`, single `FilePool`, & `txn-core` concurrency (`seg-orch` + `txn-core`):**
   - **One unified bounded FD pool (`FilePool` in `rizzdb-log`)** shared across both `.run` and
     `.seg` files (Pebble `refs/pebble/file_cache.go` + RocksDB `refs/rocksdb/db/table_cache.cc`
     pattern — not two separate pools), replacing `RunFiles`'s O(N) scan with O(1) sharded
     LRU/CLOCK-Pro + singleflight reopen, evicting OS FDs while keeping `SegmentMeta` in
     `ResidentMeta`.
   - **Delete the 3× copy-pasted `.seg` stores** (`bitmap_segments.rs`, `json_bitmap.rs`, `fts.rs`
     — 46.1% intra-duplication, `Det-Struct 0.8/10`) and their 3× duplicated `recovery.rs` /
     `txn/ddl.rs` paths; replace with `SegmentedIndexStore<F: SegmentFamily>` + object-safe
     `dyn DerivedIndexStore` (Tantivy `SegmentPlugin`/`SegmentManager` split) featuring tiered
     base-build spill compaction, `close.enter()` gating + chunk-boundary close checks, retryable
     post-commit build state machine (releasing `SnapshotPin` & buffered deltas during backoff;
     spilling concurrent `> S` deltas during active scans into staged temp `.seg` files; `st.dropped`
     before manifest `Remove`), unified Step 5b `ENOSPC` fallback across all 3 families for both
     delta flushes and base-rebuild-on-reopen, and `BitmapSnapshot::covers` / dropped-column-table
     `scrub_step` fixes.
   - **Scalable `txn-core` concurrency & spill integrity:**
     - Wait on `wait_chunked_publish_done()` in `EngineInner::await_visible` and leader-drain newly
       publishable ordinary commits at the end of `publish_chunked_unlocked` before `notify_all()`
       (Pebble `refs/pebble/commit.go` pattern).
     - Replace `RowLockTable`'s 80-shard stop-the-world deadlock scan with a **lazy-registered
       `WaitGraph`** (`shard < wait_graph`, 1-bit `in_wait_graph` flag) triggered after
       `deadlock_timeout` on the `Clock` seam (`Duration::ZERO` under `#[cfg(loom)]` — zero
       background threads, zero multi-shard locks, 100% Loom/Shuttle/`SimClock` deterministic).
     - Route `Txn::lock_row` through `sequence_section()` + `assigned_ts` with `SkipLocked` cleanup;
       replace `ConflictTable::find_chunked_conflict`'s full `rows`/`keys` scan with a
       `self.by_ts.iter().rev().take_while(|(ts, _)| *ts > read_ts)` suffix scan; add CRC-32C
       framing to chunked spill files (`SpillRun`, `KeySpillRun`, `IdSpillBuffer`, `RowSpillBuffer`,
       `IndexSpillFile`); and bound spilled-txn auxiliary state (`TxnIndexes`, `key_refs`,
       `delete_preimages`, subscription batches).
3. **Rewrite Cut 3 — Streaming/spilling CTE, Subquery, `Window` & Set-ops + PG `GucStack` & unified FK/DML (`exec-subq`, `exec-core`, `query`, `wire-copy`):**
   - Delete `crates/rizzdb-exec/src/subquery.rs`, `crates/rizzdb-exec/src/window.rs`,
     `open_set_op_rows`, dead `crates/rizzdb-sql/src/decorrelate.rs`, and duplicate
     `rizzdb-query/src/sql/{fk,dml}.rs`.
   - **Bounded CTE DAG & spool** (PG `subselect.c`/`nodeCtescan.c`, DuckDB `cte_inlining.cpp`,
     Cockroach `optbuilder/with.go`): bind CTEs as a DAG, inline by move only when `ref_count == 1
     && !recursive && !volatile` (never inlining volatile CTEs; cap total expanded nodes under
     `NOT MATERIALIZED`), and back materialized CTEs with a shared spillable `SpillFile` spool.
   - **Partition-streaming & single-partition spilling `Window`** (PG `nodeWindowAgg.c` +
     `tuplestore_trim` + DuckDB `physical_window.cpp`): sort externally via `RunSorter`, back each
     partition with a spillable partition spool + prefix trimming for monotonic frames, add $O(m)$
     sliding evaluation (invertible retract for `COUNT`/`SUM`/`AVG`, monotonic deque for `MIN`/`MAX`),
     and share batch projection helpers with `project_set`.
   - **Strict RAII `Reservation`-owning `BatchStream`s & spilling set-ops** (DataFusion
     `MemoryReservation` in `memory_pool/mod.rs` + PG `nodeSetOp.c`): every streaming operator
     (`CteScan`, `WithRecursive`, `WithSubqueries`, `Apply`, `CorrelatedLeftJoin`, `Window`,
     `SetOp`) owns its `Reservation` for the lifetime of the iterator; route `UNION` distinct
     through `SpilledDistinctIter` and `INTERSECT [ALL]`/`EXCEPT [ALL]` through `RunSorter` +
     $O(1)$-RAM sorted merge matching `SqlSetKey`; unify recursive `is_volatile` across
     `TypedExpr`/`BoundSelect` to guard memoization/inlining/hoisting; fix `SortedAggIter`
     `STRING_AGG(DISTINCT)` spill dedup; qualify tables, nested views, AND sequence literals at
     `CREATE VIEW` bind time; and consolidate FK/`CompiledTableConstraints` into one shared module.
   - **PostgreSQL 4-state transactional `GucStack`** (`refs/postgres/src/backend/utils/misc/guc.c:2042-2446`):
     implement per-GUC `SET`/`LOCAL`/`SET_LOCAL` stack (`prior` + `masked` slots, `RELEASE SAVEPOINT`
     merge rules, transactional `RESET`/`RESET ALL`, immediate rollback on error-abort, `25P01`
     warning for `SET LOCAL` outside txn, `ReportChangedGUCOptions` `ParameterStatus` sync on
     rollback/`SET LOCAL` commit, list-aware quoting), fix `COPY public.<table>` qualification
     stripping, and add an RAII rollback guard to `with_stmt_savepoint`.
4. **Close all core oracle blind spots:**
   - Extend SQLancer/PG19 differentials to `ARRAY` (comparisons, inner NULLs, mixed-scale
     `NUMERIC[]`, `USING ORDERED`), `UUID`, `TIMESTAMPTZ`, `Window`, `WITH RECURSIVE`,
     `INTERSECT`/`EXCEPT`, `RIGHT`/`FULL` joins, volatile correlated subqueries, and multi-CTE DAGs;
     extend `spill_oracle_harness` to `Window` (including single huge partition), `WithRecursive`,
     `CorrelatedJoin`, `RIGHT`/`FULL`/`CROSS` joins, `UNION`/`INTERSECT`/`EXCEPT`,
     `STRING_AGG(DISTINCT)`, and live reservation retention; add concurrent `MemorySlot` Loom/stress
     tests, unified `FilePool` `.run`+`.seg` FD-cap tests, 3-family `ENOSPC` crash tests (delta +
     base rebuild), and chunked-publish committer interleaving tests in Shuttle/Loom.

Target structural baseline movement (`cargo xtask health`):
- `seg-orch`: `Det-Struct` `0.8` → `>= 6.5`, intra duplication `46.1%` → `< 15%`, oracle gaps `3` → `0`.
- `exec-subq`: `Det-Struct` `4.3` → `>= 7.0`, oracle gaps `3` → `0`, BARS `Readiness` `3.5` → `>= 7.5`.
- All 12 non-server core subsystems at BARS `Readiness >= 7.0` with `0` core oracle gaps.

## Exit criteria

1. **All 8 rewrite & hardening issues closed:** `ISS-6tzv`, `ISS-qma1`, `ISS-ra8m`, `ISS-y2gr`,
   `ISS-4tk4`, `ISS-3bhe`, `ISS-ha3f`, and `ISS-kgwn` are closed (`status: done`) with lasting
   structural implementations and accompanying ADRs (and `ADR-0088` amendment) where formats,
   contracts, or subsystem architectures change.
2. **Deterministic structural health targets met (`cargo xtask health`):**
   - `seg-orch`: `Det-Struct >= 6.5` (baseline `0.8`), intra duplication `< 15%` (baseline `46.1%`),
     oracle gaps `0` (baseline `3`).
   - `exec-subq`: `Det-Struct >= 7.0` (baseline `4.3`), oracle gaps `0` (baseline `3`).
   - `core`: oracle gaps `0` (baseline `1`).
   - Total core (non-`server-ops`) oracle gaps: `0` (baseline `7` across `core`, `seg-orch`,
     `exec-subq`).
3. **All 12 non-server core subsystems reach v1 production readiness (`Readiness >= 7.0`):**
   Re-evaluated in [`docs/readiness-rubric.md`](../readiness-rubric.md) at milestone close with
   zero open structural P0/P1 defects in core storage, transactions, derived indexes, SQL/executor,
   or `GucStack`/COPY.
4. **Full verification green:** Local `scripts/check-closeout.py --pre-push` (including live
   PostgreSQL 19 `compat-smoke` with zero skips), `--pre-nightly`, `--differentials`, and hosted
   `nightly.yml` pass 100% of jobs on the milestone-closing commit.
5. **SQL- and server-visible behavior verified over `pgwire`:** Native `ARRAY`/`TIMESTAMPTZ`
   ordering & codecs, `GucStack` transactional semantics (`SET`/`SET LOCAL`/`SAVEPOINT`/`RESET`/
   `ParameterStatus`), `COPY public.<table>`, and streaming CTE/`Window`/`INTERSECT`/`EXCEPT`
   queries are verified against `rizzdb-server` over `pgwire`.

## Protocol

- Execute the 8 issues sequentially in one continuous run (`ISS-6tzv` → `ISS-qma1` → `ISS-ra8m` →
  `ISS-y2gr` → `ISS-4tk4` → `ISS-3bhe` → `ISS-ha3f` → `ISS-kgwn`), committing and pushing each
  directly to `main`, starting `scripts/watch-ci.py` in the background after each push.
- Gate every code push with `scripts/check-closeout.py --pre-push && git push origin HEAD:main`
  (and `scripts/check-scripts.py` whenever `scripts/` changes).
- Run fresh-agent concurrency/durability review on issues touching concurrency, durability, or
  recovery (`ISS-6tzv`, `ISS-ra8m`, `ISS-y2gr`, `ISS-4tk4`).
- Log any unexpected process, tooling, test, or CI friction immediately via
  `scripts/records.py suggest ISS-XXXX "..."`.
- At milestone closeout, run `cargo xtask health`, `--pre-nightly`, `--differentials`, and hosted
  `nightly.yml` on the closing commit, record `before → after` structural deltas and updated BARS
  scores in [`docs/readiness-rubric.md`](../readiness-rubric.md), move `MS-0045` to `in-review`,
  and wait for user sign-off.

## Scope

- **In scope:** All 12 non-server core subsystems (`sync`, `log`, `storage`, `index-fmt`, `core`,
  `txn-core`, `seg-orch`, `sql`, `exec-core`, `exec-subq`, `query`, `wire-copy`).
- **Out of scope:** `server-ops` (`rizzdb-server` runtime, `protocol.rs`, graceful `SIGTERM`
  shutdown, `CancelRequest` fast-path, streaming portals, embedded `rizzdb` facade parity) lives in
  [MS-0024](0024-production-hosted-server-ops-and-decoupled-cloud.md). New analytical scaling
  (`MS-0010`), native vectors (`MS-0043`), and replication (`MS-0025`) remain deferred until core
  readiness is met.
