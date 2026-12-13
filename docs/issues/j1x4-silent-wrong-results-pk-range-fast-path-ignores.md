---
id: ISS-j1x4
title: "Silent wrong results: PK-range fast path ignores ORDER BY alias, correlated subquery captures inner column, UNION dedups before type unification"
status: done
priority: P1
milestone: MS-0028
depends: []
created: 2026-12-12
closed: 2026-12-13
---

# ISS-j1x4 — Silent wrong results: PK-range fast path ignores ORDER BY alias, correlated subquery captures inner column, UNION dedups before type unification

## Goal

Finding 7 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Four confirmed shapes return wrong rows without an error (PostgreSQL 16
results in brackets); reproducer `docs/reviews/2026-12-12-claude/audit2.sql` via `sql_diff.py`:

- **PK-range fast path vs output alias** (`analyze_pk_range`, `crates/rizzdb-query/src/sql/mod.rs`):
  with `t(id PK, v)` = (1,30),(2,20),(3,10), `SELECT v AS id FROM t WHERE id >= 1 ORDER BY id LIMIT 1`
  returns 30 [10]; with `AND id < 3 ... LIMIT 1 OFFSET 1` it returns 20 [30]. The fast path orders by
  the key column although `ORDER BY id` names the output alias.
- **Correlated subquery column capture** (`crates/rizzdb-query/src/sql/subquery.rs`): with `co(id)` = (5),
  `SELECT (SELECT count(*) FROM (SELECT 1 AS id) d WHERE id = 1) FROM co` returns 0 [1]; the inner
  derived-table column `id` is replaced by the outer row's `id`.
- **UNION dedup before type unification:** `SELECT 1 UNION SELECT 1.0` and
  `SELECT 1.0 UNION SELECT 1.00` return two identical rows [one].

A fourth, found by the same probe: **`bytea` hex literals are stored as their text.**
`INSERT INTO t (b) VALUES ('\xdead00ff'::bytea)` stores the 10 bytes `\xdead00ff` instead of
the 4 bytes `de ad 00 ff` (`octet_length` 10 [4]); the same value sent as a bound parameter is
stored correctly, so literal and parameter writes of one value do not compare equal.

When this closes, all four match PostgreSQL and each has a regression case in the differential
suites (`tests/pg_regress` or SLT) on row and column storage.

## Outcome

Fixed all four silent wrong-result shapes structurally across `rizzdb-core`, `rizzdb-sql`, and
`rizzdb-query`:

- **PK-range fast path & qualified `ORDER BY` alias resolution:** Updated `analyze_pk_range`
  (`crates/rizzdb-query/src/sql/mod.rs`) to decline the PK-order fast path whenever an unqualified
  `ORDER BY` column matches an output alias (unless it uniquely aliases the PK column itself). Also
  fixed `crates/rizzdb-sql/src/binder.rs` so explicitly aliased `SELECT` items carry `qual = None`
  in `output_meta`, preventing qualified `ORDER BY t.id` from being shadowed by `v AS id`.
- **Correlated subquery inner scope resolution:** Added `select_output_column_names` and threaded
  `VirtualReader` through `inner_scope_tables`, `expr_refs_outer`, `select_refs_outer`,
  `subst_outer_in_expr`, and `subst_outer_in_select` (`crates/rizzdb-query/src/sql/subquery.rs`) so
  inner derived tables (`FROM (SELECT ...) d`) and local CTEs accurately shadow outer columns of
  the same name across nested subqueries and `UNION` branches.
- **`UNION` / `DISTINCT` / `ORDER BY` type unification & scale-invariant `Decimal` equivalence:**
  Added `Decimal::canonical_key()`, `Value::sql_order_cmp()`, `Value::sql_set_eq()`, and
  `Value::sql_set_hash()` inside `crates/rizzdb-core/src/types.rs` (`ADR-0026` single dispatch
  point), routed `Order::cmp_values`, `apply_distinct_and_offset`, and `exec_union_in_virtual`
  through them, and updated `exec_union_in_virtual` to compute the unified schema and coerce every
  branch before left-to-right `UNION` deduplication.
- **PostgreSQL `bytea` hex & escape literal decoding:** Added `DataType::parse_pg_bytea`
  (`crates/rizzdb-core/src/types.rs`) handling `\x<hex>` and escape (`\\`, `\OOO`, raw bytes)
  formats with strict `22P02` rejection on invalid syntax, and wired it into `CAST(... AS bytea)`,
  `parse_assignment_value`, `decode_pg_text_oid`, and `parse_pg_text_param`.

Added unit tests in `crates/rizzdb-core/src/types.rs`, row+column integration tests in
`crates/rizzdb-query/tests/fast/sql/expressions_cte.rs`, and differential regression cases in
`tests/pg_regress/{select,subselect,union,expressions}.sql`. Verified with
`scripts/check-closeout.py --pre-push`, `cargo doc --workspace --no-deps`, and
`scripts/tests/verify_pg_compat_test.py`.

