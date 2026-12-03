# Phase 49 — Event & Cohort Analytics (`bitmapist`-style, `E1`)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `E1` ("Event & cohort analytics")

## Goal

Provide high-rate event marking and microsecond-level roaring-bitmap set algebra and retention
cohort analytics (`bitmapist`-style) backed durably by RizzDB tables, plus a repeatable
`rizzdb-bench` workload:
- Complete roaring set-algebra operations on `PBitmap` (`AND`, `OR`, `XOR`, `ANDNOT` plus
  zero-materialization `or_len`, `xor_len`, `andnot_len`)
- Durable, idempotent `EventStore` over `(event, bucket, user_id)` with `mark`, `mark_batch`,
  `unmark`, `EventExpr` algebra (`Event`, `AnyBucket`, `And`, `Or`, `Xor`, `AndNot`), `count`,
  `contains`, `users`, and `cohort` retention tables — exposed on `rizzdb::Database::events`
- Repeatable `rizzdb-experiment events-cohort` benchmark in `rizzdb-bench` (smoke-checked in
  `scripts/check-bench-plain.py`) measuring batched event ingestion, bitmap set-algebra counts,
  and 12×8 retention cohort tables alongside an equivalent SQL cohort query

## Work items

1. **Roaring Set Algebra (`crates/rizzdb-index/src/pbitmap.rs`):**
   - Add `and`, `or`, `xor`, `andnot`, `or_len`, `xor_len`, `andnot_len`, and `PartialEq`/`Eq`
     to `PBitmap` with unit tests across single- and multi-chunk (`> 2^16`) bitmaps.
2. **Durable Event & Cohort Engine (`crates/rizzdb-txn/src/cohort.rs`, `crates/rizzdb/src/lib.rs`):**
   - Implement `UserSet`, `EventExpr`, `CohortQuery`, `CohortRow`, `CohortTable`, and
     `EventStore` backed by a durable `(event, bucket, user_id)` RizzDB table (composite PK
     `(event, bucket, user_id)`), rebuilding bitmaps on reopen.
   - Re-export `events` on `rizzdb` and add `Database::events(&self, table_name: &str)`.
3. **Benchmark Workload (`crates/rizzdb-bench/src/events_cohort.rs`, `src/main.rs`, `scripts/check-bench-plain.py`):**
   - Add `rizzdb-experiment events-cohort` measuring mark throughput, set-algebra popcount
     latencies, 12×8 retention cohort latency, and SQL comparison on the same table.
4. **Tests (`crates/rizzdb-index/src/pbitmap.rs`, `crates/rizzdb/tests/facade_and_server.rs`):**
   - Unit tests for `PBitmap` set algebra and end-to-end tests for `EventStore` (idempotent
     marking, batching, unmarking, `AND`/`OR`/`XOR`/`ANDNOT`/`AnyBucket`, `cohort` matrix,
     SQL interop on the underlying table, and persistence across database reopen).

## Exit criteria

1. All 4 work items implemented (zero `unsafe`, zero new dependencies, ADR 0041 dependency
   direction preserved).
2. Workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`,
   `doc`, `doctest`, `rizzdb-index` & `rizzdb` CI tests, `RIZZDB_STORAGE=column`, and
   `scripts/check-bench-plain.py` including `events-cohort`).
3. Mark `E1` as **Done** in [docs/roadmap.md](../../roadmap.md).

## Outcome

- Shipped all 4 work items with zero `unsafe`, zero new dependencies, and ADR 0041 dependency
  direction intact.
- Release benchmark (`target/bench-plain/release/rizzdb-experiment events-cohort`, `testing: off`,
  20,000 users, 100,370 durable marks, 12×8 retention matrix, LSM storage):
  - `mark_batch`: **27,901 marks/s**
  - `COUNT` p50: **0.13 µs** · `AND` p50: **10.91 µs** · `OR` p50: **10.29 µs** · `XOR` p50: **10.08 µs** · `ANDNOT` p50: **3.57 µs**
  - Full 12×8 (96-cell) retention cohort table: **758.8 µs** p50 (**868.1 µs** p99) vs. **1.10 s** for a single-cell SQL `IN (SELECT ...)` cohort query on the same table (identical count verified).
- Local checks passed: `cargo fmt --all --check`, both `cargo clippy` commands (`-D warnings`),
  `cargo xtask check-disallowed`, `cargo doc --workspace --no-deps`, `cargo test --doc`,
  `rizzdb-index` + `rizzdb` CI tests, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`
  (13/13 commands, `testing: off`). Local checks only; hosted CI not yet observed.
