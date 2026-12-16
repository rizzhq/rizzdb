---
id: ISS-91rr
title: "Engine: correlated subqueries the apply does not cover yet"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-rsr8]
created: 2026-12-15
adrs: [ADR-0079]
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
