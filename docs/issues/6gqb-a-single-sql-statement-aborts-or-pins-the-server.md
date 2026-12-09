---
id: ISS-6gqb
title: "A single SQL statement aborts or pins the server: IN-subquery stack overflow, parameter-number allocation, unmetered operators, type-mismatch panics, no statement deadline"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
closed: 2026-12-09
---

# ISS-6gqb — A single SQL statement aborts or pins the server: IN-subquery stack overflow, parameter-number allocation, unmetered operators, type-mismatch panics, no statement deadline

## Goal

Eliminate every single-statement process abort, connection-thread panic, unbounded allocation,
and uninterruptible CPU pin reported by Fable ([findings C1–C5, E1](../reviews/2026-12-09-fable.md))
and Carbon ([findings D8.1–D8.3, D9](../reviews/2026-12-09-carbon.md)):

- **C1 / Carbon D8.2:** Compile `v IN (SELECT ...)` into a hash set / semi-join instead of a
  left-deep `SqlExpr::Or` chain (which overflows the thread stack at ~15k–20k rows), and still
  bind/type-check the LHS expression when the subquery returns 0 rows.
- **C2 / Carbon D8.1:** Cap `$N` parameter indices (`<= 32,767`) during lexing/parsing so
  `SELECT $2000000000` returns a clean error instead of aborting on allocation failure.
- **C3 / Carbon D9 (`QueryMemoryPool` & `Txn::writes` enforcement):**
  - Unify `join.rs` onto `QueryMemoryPool` (remove hardcoded 64 MiB split-brain) and charge
    probe/cross-join output incrementally before allocating M×N vectors.
  - Wire unmetered operators (`fts_pushdown.rs`, `expr_eval.rs` fallback agg & `JsonSubcolPlan`,
    `PkRangeFastPath`) into `QueryMemoryPool`, and add per-stage release/refund accounting so
    multi-stage queries with small live working sets do not falsely fail.
  - Bound `Txn::writes` early (before acquiring `CommitSection`, fixing E1) and implement
    metadata-level `TRUNCATE TABLE` so truncating a large table does not buffer 1M tombstones and
    fail with `TransactionTooLarge`.
- **C4 / Carbon D8.3:** Check `same_type` before `Value::sql_cmp` in `expr_eval.rs` (`NULLIF`,
  `CASE`, `COALESCE`, fallback `MIN`/`MAX`/`ORDER BY`); contain session panics via `catch_unwind`
  and decrement `connections_active` reliably on unwind.
- **C5 / Carbon D9:** Thread a cooperative statement deadline and client-disconnect cancellation
  token through execution loops, and replace $O(N^2)$ `Vec::contains` in fallback `SELECT DISTINCT`
  with hashed deduplication.

When this closes: no statement text, parameter index, or join/distinct/truncate shape can abort
the process, panic a session thread, bypass `QueryMemoryPool`, or run indefinitely without a
deadline; deterministic fast/suite regression tests cover every case above.

## Outcome

- **Parameter-index cap (`crates/rizzdb-query/src/sql/lexer.rs`):** Capped `$N` positional parameters at `32,767` during lexing so malformed placeholders like `$2000000000` return `Error::InvalidQuery` without allocating.
- **Stack-safe hashed `IN (SELECT ...)` & LHS validation (`parser.rs`, `subquery.rs`, `binder.rs`, `expr_eval.rs`, `vec_expr.rs`, `fts_pushdown.rs`, `json_pushdown.rs`, `describe.rs`, `sql/mod.rs`):** Replaced the left-deep `SqlExpr::Or` chain with a deduplicated $O(1)$-lookup `SqlExpr::InSet(Arc<InValueSet>)` metered under `QueryMemoryPool`, binding column `InSet` directly to `BoundExpr::InList` and preserving/validating the LHS expression even when the subquery returns 0 rows.
- **Type-mismatch safety & panic containment (`expr_eval.rs`, `server/mod.rs`, `server/protocol.rs`):** Added `safe_sql_cmp` (checking `DataType::comparable` and widening mixed-scale `Decimal`s before `Value::sql_cmp`) across `Cmp`, simple `CASE`, `NULLIF`, `MIN`/`MAX`, and `ORDER BY`; wrapped per-statement wire handlers in `catch_unwind` returning PostgreSQL SQLSTATE `XX000`; guarded `connections_active` decrement in an RAII `ActiveConnGuard`.
- **Unified `QueryMemoryPool`, per-stage refunding & unmetered operators (`budget.rs`, `join.rs`, `join/stream.rs`, `fts_pushdown.rs`, `expr_eval.rs`, `sql/mod.rs`):** Added `budget::release` and RAII `BudgetGuard` for transient stage buffers (join build tables, sort inputs, virtual CTE tables, FTS batches, fallback agg groups); unified `join.rs` and `join/stream.rs` onto `QueryMemoryPool` (removing the 64 MiB split-brain when metered) with incremental M×N probe/cross-join output charging; metered `fts_pushdown.rs`, `expr_eval.rs` fallback agg/`DISTINCT`/`JsonSubcolPlan`, and `PkRangeFastPath`.
- **Early `Txn::writes` bound & metadata-level `TRUNCATE TABLE` (`txn/mod.rs`, `txn/write.rs`, `ddl.rs`, `sql/mod.rs`):** Tracked conservative WAL payload bytes in `Txn::writes_bytes` to return `Error::TransactionTooLarge` immediately on mutation before entering `CommitSection`; implemented metadata-level atomic `Engine::truncate_table` (single `CommitSection`, single WAL sync, preserving MVCC snapshots and all 4 index kinds in $O(1)$ row work).
- **Cooperative statement deadlines, cancellation & $O(N)$ `DISTINCT` (`error.rs`, `budget.rs`, `expr_eval.rs`, `rizzdb/src/lib.rs`, `server/{mod,protocol,wire}.rs`):** Added `Error::QueryCancelled` (SQLSTATE `57014`), `with_query_control`/`with_query_control_hook`, `DatabaseConfig::statement_timeout`, `ServerConfig::statement_timeout`, PostgreSQL `CancelRequest` routing, and non-blocking `TcpStream::peek` disconnect checks across execution loops; replaced $O(N^2)$ `Vec::contains` in fallback `SELECT DISTINCT` with $O(N)$ `HashSet` deduplication.
- **Verification:** Added fast/suite regression tests covering all items above; `scripts/check-closeout.py --changed` and `cargo doc --workspace --no-deps` pass cleanly.

