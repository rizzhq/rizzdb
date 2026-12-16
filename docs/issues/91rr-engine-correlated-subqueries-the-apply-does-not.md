---
id: ISS-91rr
title: "Engine: correlated subqueries the apply does not cover yet"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-rsr8]
created: 2026-12-15
adrs: [ADR-0079]
closed: 2026-12-16
---

# ISS-91rr — Engine: correlated subqueries the apply does not cover yet

## Goal

The new engine applies correlated subqueries once per distinct outer value (ADR-0079), but
four shapes still prepare to `None` and run on the old engine, which ISS-zsh6 deletes. In the
push suite (`RIZZDB_ENGINE_DIFF=on`) they are about 40 statements:

- A correlated subquery under `CASE`, `AND` or `OR`: it must run only for the rows where its
  branch is taken (`CASE WHEN p.id = 1 THEN (SELECT c.x FROM children c WHERE c.pid = p.id)
  ELSE -1 END` errors on other rows when it runs for them).
- An aggregate of outer columns inside a subquery (`SELECT (SELECT SUM(a_outer.v) FROM
  b_inner) FROM a_outer`): an aggregate of the outer statement, which then returns one row.
- A correlated subquery inside an aggregate's argument
  (`STRING_AGG(DISTINCT (SELECT u.name FROM u WHERE u.id = t.u_id), ',')`).
- A correlated `IN` outside a `WHERE` conjunct (`SELECT a.k IN (SELECT ...) FROM t a`).

When the issue closes, each shape is a plan of the new engine with zero old-versus-new
differences, and the binder errors the old engine raises for these shapes (an ungrouped outer
column read by a subquery of a grouped statement) are raised the same way.

## Outcome

The four shapes are plans of the new engine (ADR-0079 amended):

- MET — a correlated subquery under `CASE`, `AND` or `OR` is applied with a guard and runs only
  where its branch is taken (a subquery erroring for untaken rows never runs for them).
- MET — an aggregate of outer columns only in a subquery raises the old engine's
  `Unsupported` from one shared rule (`rizzdb_exec::check_outer_aggregates`, which the old
  engine now calls); a mixed aggregate (inner and outer columns) is applied with the outer
  values as parameters.
- MET — a correlated subquery inside an aggregate's argument is pulled below the aggregation.
- MET — a correlated `[NOT] IN` outside a `WHERE` conjunct is applied with `IN`'s
  three-valued rules.
- MET — binder errors: an ungrouped outer column read by a subquery of a grouped statement
  raises the grouping error at prepare, as the old engine does.
- Also covered, found while tallying: correlated `UNION` arms (derived tables of their own),
  `WITH` items read from a nested statement (outer depths shifted), and table functions with
  outer arguments in a join or under `EXISTS` (no semi-join for those).
- MET — zero differences: workspace 1660/1660 with the differential on; pre-push 12/12 (18957
  compared); release differentials 356/356 (15944 compared); CI green for b1643de. The workspace's uncovered
  statements fell from 90 to 20, none correlated: 9 error-only statements (ISS-9nt9, now a
  dependency of ISS-zsh6) and writes or reads the differential does not compare (clock or
  catalog reads).
