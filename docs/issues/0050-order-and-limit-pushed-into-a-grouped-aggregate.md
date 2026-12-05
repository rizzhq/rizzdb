---
id: ISS-0050
title: "Order and limit pushed into a grouped aggregate"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: [ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0050 — Order and limit pushed into a grouped aggregate

## Goal

- A grouped aggregate under `Sort` + `Limit` nodes (a CTE) builds every group's output row
  (100k groups, ~50 ms) before ten are kept: push the order and limit into the aggregate.
- General case: a top-N over any grouped aggregate with many groups.
- Measured 2026-12-05 (the comparison's 1M rows column-primary, ms): `SELECT k, COUNT(*),
  SUM(v) … GROUP BY k ORDER BY s DESC, k LIMIT 10` over 100k groups 46; the same through
  `WITH t AS (…) SELECT … FROM t ORDER BY s DESC, k LIMIT 10` 58 to 60. The direct form
  already keeps the first rows inside the aggregate; a CTE or derived table is built whole
  as a table of rows (every group a row of values) and then scanned, ordered and cut.
- When closed: a select that only passes its one CTE or derived table through costs what
  the direct form costs.

## Behavior

- The class: any select whose FROM is its one CTE or a derived table and which only names
  columns of it (or `*`), with or without ORDER BY, LIMIT and OFFSET: no join, WHERE, GROUP
  BY, HAVING, DISTINCT, aggregate or expression of its own. Reporting statements written
  as `WITH totals AS (…) SELECT … FROM totals ORDER BY … LIMIT …` are of this shape; the
  inner select may be anything (an aggregate, a join, a filter, CTEs of its own).
- Such a select runs as the inner select with the outer's order, limit and offset
  (`sql::subquery::pass_through`), so the inner one's own paths apply (an aggregate keeps
  the first rows of its groups, a scan its top-k) and no table of the whole inner result is
  built. The outer's columns are taken of the result by position, under the outer's names.
- Left to the materialization as before (the same result as before): an inner select with
  an ORDER BY, LIMIT or OFFSET of its own; an outer name that is not exactly one column of
  the table; an order key that is not exactly one output column of the outer select, or
  whose inner item states no name (an aggregate without an alias) or shares it; a `*`
  inside unless the outer select is `*` and the CTE has no column list.
- Results: the same rows as before for a statement with a total order. A LIMIT without an
  ORDER BY returns some rows of the inner result, as before, not necessarily the same ones.
  Errors are the same statements' (an unknown name is refused by either path).

## Tests

- `rizzdb-query` `sql::a_select_over_one_cte_or_derived_table_equals_the_rows_by_hand`:
  3000 rows in three inserts, about 212 groups with a NULL key; the groups computed by hand,
  ordered by the sum in both directions and the key, cut by five limits and offsets, against
  eight forms (a CTE and a derived table, `*`, qualified names, a reordered subset under
  aliases with the order by the alias, a CTE's column list over named and unnamed
  aggregates); no order (every group once); an inner select with its own limit and order;
  DISTINCT inside; a filtered plain select inside; an outer filter; five statements with
  names the table does not have (errors). It passes with the pass-through switched off
  (the materialization is the same answer) and fails with an order key mapped to a
  neighbouring column.
- The existing CTE and subquery tests (`phase47_ctes_and_subqueries`, the sqllogictest
  corpus, the reference-model differential) run through the new path where it applies.

## Outcome

Delivered as specified.

Measured 2026-12-05 in the session container (1M rows column-primary, the median of 9
repeats, the lower of two interleaved runs, ms):

| statement over 100k groups | before | after |
|---|---|---|
| `GROUP BY … ORDER BY s DESC, k LIMIT 10`, direct | 48.0 | 44.5 |
| the same through `WITH t AS (…) SELECT … FROM t ORDER BY … LIMIT 10` | 60.3 | 45.7 |
| every group, direct (no limit) | 54.5 | 56.5 |
| the CTE under an outer filter (not a pass-through) | 57.8 | 58.2 |

The direct statements and the filtered one do not take the new path (their differences are
the runs' noise). Left: any other use of a CTE still builds a table of rows (ISS-0121).

**Gates:** pre-push checks (`nextest --profile ci`: 1421 passed). Full checks: `nextest
--workspace` (1634 passed); doc tests; the differentials in release (129 passed); clippy in
release; rustdoc with all features; `RIZZDB_STORAGE=column` (1634 passed);
`RIZZDB_LSM_TINY=1` (1633 passed, the one failure is
`compact_table_rewrites_flushed_runs_into_larger_row_groups`, known as ISS-0080). Not run:
loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features,
shellcheck.
