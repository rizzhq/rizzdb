---
id: ISS-9nt9
title: "New engine: raise the errors of statements it does not run"
status: planned
priority: P1
milestone: MS-0038
depends: []
split-from: ISS-91rr
created: 2026-12-16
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
