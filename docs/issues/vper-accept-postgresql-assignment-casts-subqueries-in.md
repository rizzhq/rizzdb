---
id: ISS-vper
title: "Accept PostgreSQL assignment casts, subqueries in VALUES/SET/RETURNING, and typed ARRAY(SELECT ...)"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
adrs: [ADR-0058]
closed: 2026-12-20
---

# ISS-vper — Accept PostgreSQL assignment casts, subqueries in VALUES/SET/RETURNING, and typed ARRAY(SELECT ...)

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)) (SQL domain). Smaller PostgreSQL-dialect gaps:

- `INSERT` of a numeric literal into an integer column, or an integer into a text column, is
  rejected; PostgreSQL applies an assignment cast.
- Subqueries in `VALUES`, `UPDATE ... SET` and `RETURNING` are rejected.
- `LIMIT 1.5` is rejected (PostgreSQL rounds).
- `ARRAY(SELECT int_col)` is typed as a text array.
- `-0.0::float8` prints `0` (PostgreSQL prints `-0`).

Done when each matches PostgreSQL or is listed as a documented difference.

## Outcome

Resolved all five items per the user-approved MS-0034 dialect decisions and amended `ADR-0058`:

1. **Subqueries in `VALUES`, `UPDATE ... SET`, `ON CONFLICT DO UPDATE`, and `RETURNING` (`DIFF-18`, `close`):**
   - Extended `RowClause`/`RowBinder` (`crates/rizzdb-sql/src/row_bind.rs`, `ir.rs`, `bound.rs`, `describe.rs`) with `subqueries: true` for DML clauses (keeping `subqueries: false` on `CHECK` and `DEFAULT`), propagating `ScopeId`s, outer-column slot remapping, and extended-protocol `Describe` parameter/column inference through subqueries.
   - Added `RowExprPlan` and `RowExprMemos` in `crates/rizzdb-exec/src/subquery.rs` and wired them into `Insert`, `Update`, `Delete`, and `Returning` (`crates/rizzdb-exec/src/dml.rs`), materializing multi-row `VALUES`/`UPDATE` inputs against the pre-statement snapshot so self-referencing subqueries match PostgreSQL snapshot visibility and raise `21000` on >1-row scalar subqueries.
   - Verified with unit tests (`dml_subqueries_in_values_set_conflict_and_returning`) and live PostgreSQL 19.0 differential tests in `tests/pg_regress/{insert.sql, update.sql, returning.sql}` (`verify-pg-compat.py --suite pg-regress`: 3,178/0).
2. **`ARRAY(SELECT int_col)` (`DIFF-08`, `close` tracked in `ISS-bkqg`):**
   - Continues returning PostgreSQL `{...}` text (`OID 25`) until native SQL `ARRAY` types land in `ISS-bkqg`; pinned in `pg_compat_keep_assignment_limit_negzero_and_array_subquery`.
3. **Intentional `keep` decisions (amended `ADR-0058`, pinned in `pg_compat_keep_assignment_limit_negzero_and_array_subquery`):**
   - `DIFF-05`: `-0.0::float8` canonicalizes to `0`.
   - `DIFF-16`: fractional `LIMIT 1.5` is rejected (integer required).
   - `DIFF-24`: implicit lossy numeric-to-integer (`1.5 -> int`) and cross-domain integer-to-text (`123 -> text`) assignment casts are rejected; explicit casts are required.

