---
id: ISS-9nt9
title: "New engine: raise the errors of statements it does not run"
status: done
priority: P1
milestone: MS-0038
depends: []
split-from: ISS-91rr
created: 2026-12-16
closed: 2026-12-16
---

# ISS-9nt9 — New engine: raise the errors of statements it does not run

## Goal

Statements that the old engine rejects with an error which the new engine meets while planning
come out of `rizzdb_exec::prepare` as `None` ("not covered"), so the old engine still raises
their errors. In the push suite with the differential on there are 9 such statements:

- an aggregate in `WHERE` (`SELECT region FROM sales WHERE COUNT(*) > 1`, also with
  `STRING_AGG`);
- a nested aggregate (`SUM(COUNT(*))`, `SUM(COUNT(qty))`);
- an ungrouped column with no subquery involved (`SELECT name, COUNT(*) FROM items GROUP BY
  id`, also over an empty table);
- an aggregate in `ORDER BY` of a statement that is not grouped
  (`SELECT grp FROM sales ORDER BY SUM(amount) DESC`);
- `BM25()` without arguments over a join.

When the issue closes, `prepare` returns these errors with the old engine's kind and message,
the differential compares them, and no statement of the push suite is left uncovered except
those the differential does not compare (statements reading the clock or the catalog in a
write). Planning keeps its cost on statements that bind cleanly: the checks run where the
planner meets the shape, not as an extra pass over every statement.

## Tests

- Each statement above, prepared on the new engine: the old engine's error kind and message.
- The push suite with the differential on: no uncovered statement other than the excluded
  writes.

## Outcome

`rizzdb_exec::prepare` raises these errors for statements it cannot plan. The check runs only when
planning finds no plan, so a statement that plans pays nothing for it. The checks, in order:

1. A full-text call over a join.
2. A grouping error (`AggregatePlan::from_bound`).
3. An aggregate in `WHERE`.
4. An aggregate nested in another.

Each error keeps the old engine's kind (`InvalidQuery`) and message.

- MET: each statement listed in the goal, prepared on the new engine, raises the old engine's kind
  and message (`statements_the_planner_rejects_raise_their_errors_when_prepared`).
- MET: the workspace tests with the differential on leave 13 statements uncovered. All 13 read the
  clock, or the catalog in a write, which the differential does not compare: `CURRENT_USER` in
  `CHECK` inserts, column defaults, and a `SELECT` of `NOW()`.
- MET: planning cost is unchanged for statements that plan.
- Behaviour change: an aggregate in `WHERE` and a nested aggregate are now rejected when the
  statement is prepared, as PostgreSQL rejects them. The old engine raised them only while
  evaluating a row, so over an empty table it returned no rows. The differential flags that
  case if a test ever runs it; the new engine's answer is the intended one.

Checks: `rizzdb-exec` 49/49, pre-push 12/12 (19055 compared; compat smoke skipped, no
PostgreSQL 19 here), release differentials 356/356 (17224 compared).
