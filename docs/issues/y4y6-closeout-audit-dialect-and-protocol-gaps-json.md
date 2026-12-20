---
id: ISS-y4y6
title: "Closeout-audit dialect and protocol gaps: JSON dot path in UPDATE SET, COPY portal then Sync, decimal generate_series, expression join keys"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-15
closed: 2026-12-20
---

# ISS-y4y6 — Closeout-audit dialect and protocol gaps: JSON dot path in UPDATE SET, COPY portal then Sync, decimal generate_series, expression join keys

## Goal

Review `docs/reviews/2026-12-15-claude.md` finding 12 (P2 items): `UPDATE k SET a = j.a::int`
rejects a JSON dot path the `WHERE` accepts; a `COPY FROM STDIN` portal followed by `Sync`
closes the connection without an ErrorResponse; `generate_series(1.5, 3)` returns no rows; a
join on `x.a = y.a + 1` runs as a nested loop. When it closes, each behaves as PostgreSQL does or
has a recorded decision (MS-0034).

## Outcome

Closed all four items:

1. **JSON dot path in `UPDATE SET` / `ON CONFLICT` / `RETURNING` / `CHECK` (`DIFF-29`):**
   - Updated `check_restrictions` in `crates/rizzdb-sql/src/row_bind.rs` so a column qualifier matching a `DataType::Json` column of the target table passes restriction checking and is rewritten by `SqlBinder::json_dot_path` / `json_dot_path_call`, matching `SELECT`/`WHERE` while still rejecting unknown qualifiers.
   - Verified in `json_dot_path_in_update_set_and_returning`.
2. **Decimal `generate_series(start, stop [, step])` (`DIFF-09`):**
   - Added `DataType::generate_series_type`, `DataType::decimal_scale`, `Value::from_decimal`, and `Value::to_decimal` in `crates/rizzdb-core/src/types.rs` (`ADR-0026`), wired `table_func_columns` (`crates/rizzdb-sql/src/ir.rs`), and implemented decimal stepping in `TableFunc::run` (`crates/rizzdb-exec/src/subquery.rs`) with `Error::InvalidParameterValue` (`SQLSTATE 22023`) on zero step.
   - Verified in `generate_series_is_a_source` and live PostgreSQL 19.0 differential tests in `tests/pg_regress/numeric.sql`.
3. **Hash join for expression equi-join keys (`DIFF-20`):**
   - Replaced bare column-slot `column_eq` extraction in `crates/rizzdb-exec/src/join.rs` with `JoinKey`/`BuildKey`, `expr_eq_leaves`, and `equi_join_pair` so equalities such as `ON x.a = y.a + 1` and `ON LOWER(a.t) = LOWER(b.t)` execute as vectorized hash joins (including swapped first-join and Grace hash-partitioned spill) instead of nested loops.
   - Verified in `expression_equijoin_uses_hash_join` (including a 1,500×1,500 expression join), `hash_join_spills_inner_and_left` (`crates/rizzdb-query/tests/fast/sql/spill.rs`), and live PostgreSQL 19.0 differential tests in `tests/pg_regress/join.sql`.
4. **`COPY FROM STDIN` portal followed by `Sync` (`DIFF-39`):**
   - Already fixed and verified in `ISS-neax` (`crates/rizzdb-server/tests/suite/pgwire_extended.rs:2805` — `COPY` ignores pipelined `Sync` until `CopyDone`/`CopyFail`).

