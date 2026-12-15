---
id: ISS-jazp
title: "Type and value agreement oracle at the result boundary"
status: done
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-15
adrs: [ADR-0026, ADR-0062, ADR-0084]
closed: 2026-12-15
---

# ISS-jazp — Type and value agreement oracle at the result boundary

## Goal

A statement's declared column type and the values it returns can disagree (decimal scale, `COALESCE`/`CASE` branches, portals after DDL), and nothing checks it mechanically. Add a check, active in every differential, SLT and fuzz run, that each value leaving a statement has the type its description declared, and fix or file what it finds in the current engine.

## Behavior

- `rizzdb_core::result::check_type_agreement(declared, result)` (with its halves
  `check_declared_columns` and `check_batch_agreement`) is the oracle's check: the result has
  the declared columns (names and full `DataType`, decimal precision and scale included), and
  every value of every batch is NULL or admitted by its column's type (`DataType::admits`).
- In builds with `rizzdb-query`'s `testing` feature (every test of the workspace that runs SQL:
  unit, SLT, differentials in debug and release, the adversarial fuzz), every statement that
  returns rows through `rizzdb-query` (`execute_sql`, `execute_sql_in_txn`, `execute_sql_query`,
  `PreparedSql::{query, execute, execute_in_txn, stream_query}`) is described on the same
  snapshot before it runs, and its result (or each streamed batch) is checked against that
  description; a disagreement panics with the SQL (or statement) and the first differing column
  or value. Production builds compile none of it.
- `Column::push` checks that the value is admitted by the column's type in builds with
  `debug_assertions` or `rizzdb-core`'s `type-oracle` feature (enabled by `rizzdb-query`'s
  `testing`), so a value carrying another scale or type is caught where it enters a column, in
  release differentials too.
- The SQL differential harness generates typed-expression statements: decimal arithmetic across
  scales (`+ - * /`, `ROUND`), aggregates over products and quotients, `CASE` / `COALESCE` /
  `GREATEST` / `LEAST` / `NULLIF` mixing untyped literals with typed branches, and casts
  (`NUMERIC`, `NUMERIC(p, s)`, `FLOAT8`, `TEXT`).
- Findings in the current engine are fixed (one decimal scale per expression, ADR-0026; branch
  types that cannot be matched fail when bound, ADR-0062).

## Tests

- Unit: `check_type_agreement` reports a differing column type, a differing decimal scale, a
  value outside its precision, and accepts an agreeing result.
- Every SQL test of the workspace runs under the oracle; the typed-expression generator runs in
  the `sql_oracle` differential and its fast smoke.
- On the parent commits of the `ISS-8jzr` and `ISS-a7xc` fixes the oracle reports a
  disagreement (recorded in the outcome with the commands).
- Regression tests for each fixed finding (AVG scale, bare `::numeric`, mixed-scale branches,
  incompatible branch types, `NULLIF` with an untyped literal).


## Outcome

Delivered as specified (ADR-0084).

- **Oracle.** `check_type_agreement` (with `check_declared_columns` and `check_batch_agreement`)
  checks a result against its description. Under `rizzdb-query`'s `testing` feature every
  statement that returns rows through `execute_sql`, `execute_sql_in_txn`, `execute_sql_query`
  or `PreparedSql::{query, execute, execute_in_txn, stream_query}` is described on the same
  snapshot, as execution binds it (a `SELECT`'s parameters substituted as literals), and its
  result or each streamed batch checked; `Column::push` checks `admits` in release builds too
  (`rizzdb-core`'s `type-oracle`). Every SQL test, SLT, differential (debug and release,
  `nightly.yml` `differentials`) and fuzz run is under it. The `sql_oracle` differential
  generates typed-expression statements for it (decimal arithmetic across scales, aggregates of
  products and quotients, `ROUND`, casts, untyped literals beside typed branches).
- **Found on the parent commits of the named fixes** (exit criterion 2), with the oracle ported
  onto each (`git apply` of this change's `rizzdb-core` / `rizzdb-query` oracle parts):
  - `ISS-8jzr` (parent `9afae87` of the fix `2be412a`): `cargo nextest run -p rizzdb-query --profile ci` fails 9 tests, e.g.
    `SELECT 0.1 + 0.2 = 0.3, 1.25 * 2.40` (described `Decimal(18, 2)`, returned scale 4) and
    `SELECT 1.00 / 3, …` (described scale 2, returned 20).
  - `ISS-a7xc` (parent `57f4614` of the fix `b51d1f8`): each statement of its regression test (`coalesce('2', 1)`,
    `coalesce(NULL, '2.5', 1.5)`, `CASE WHEN 1 = 1 THEN '7' ELSE 1 END`, `coalesce(a, '9')`)
    disagrees (described `Int64`, returned `Text`).
- **Found and fixed on the current engine** (exit criterion 3; ADR-0026 and ADR-0062 amended):
  - `AVG(Decimal)` took PostgreSQL's per-value scale and harmonized a column to the largest
    one of its batch, so its type depended on the data and its description (the input scale)
    disagreed: it now has one scale, `max(s, 16)` within the input's integer digits.
  - Bare `::numeric` kept each value's natural scale under a `Decimal(38, 0)` description:
    `SUM(t::numeric)` read units at the wrong scale (debug: `Column::push` panic) and
    `GROUP BY t::numeric` panicked. A decimal now keeps its type, an integer is scale 0, and
    text / float / JSON / parameters get 16 places.
  - Decimal `CASE` / `COALESCE` / `GREATEST` / `LEAST` branches of another scale are cast to the
    common type.
  - Quotients: `arith_result` narrowed the scale by the operands' precisions while values kept
    16 places; quotients now have `max(s1, s2, 16)` places on both paths (TPC-H Q14 keeps
    `24.2057488653555219`), and a quotient past 10^22 overflows.
  - Typed branches without a common type (`CASE … 1.5::float8 ELSE UPPER('42')`,
    `COALESCE('abc', 123, true)`) were described `int8` and returned text; they fail when bound,
    as in PostgreSQL.
  - `NULLIF(decimal, '2.125')` failed ("comparison of Decimal with Text"); the untyped literal
    takes the other operand's type.
- Regression test `typed_expressions_return_values_of_their_described_type`; changed
  expectations follow the ADR amendments (AVG and `::numeric` scales, `NumericOverflow` for a
  38-digit rescale, binding errors for mixed types). `tests/pg_regress/numeric.sql` compares
  `AVG` after `round(…, 8)` (`@skip[non-goal:fixed-avg-scale]`), and the pgwire decimal check in
  `scripts/verify-pg-compat.py` compares `AVG` by value.

Gate: `scripts/check-closeout.py --pre-push`; release `[profile.differentials]` for
`rizzdb-query` (13 runs, about 100 fresh seeds, clean) and `scripts/check-closeout.py
--differentials`; `scripts/verify-pg-compat.py` against a local PostgreSQL 16 (all suites pass
except 8 `pg_regress` checks that fail identically on the parent commit: FK RESTRICT SQLSTATE
and `LEFT`/`RIGHT(…, INT_MIN)`, PostgreSQL 16 vs 19 behavior). Not a concurrency change: no
independent review.
