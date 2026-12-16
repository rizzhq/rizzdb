---
id: ISS-zsh6
title: "Switch to the new engine and delete the old routes and their lints"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-kwcs, ISS-rsr8, ISS-b98m, ISS-k3xb, ISS-f7e6, ISS-91rr, ISS-dhc0, ISS-9nt9, ISS-k3cj, ISS-1rk4, ISS-k5hy]
created: 2026-12-15
adrs: [ADR-0087, ADR-0073, ADR-0076, ADR-0079, ADR-0080]
---

# ISS-zsh6 — Switch to the new engine and delete the old routes and their lints

## Goal

Make the new engine the only one: delete the old execution routes, the thread-local budget and cancel plumbing, and the marker lints that module visibility replaced. Gate: all PostgreSQL, driver and ORM suites green, the four benchmark suites within 10%, and less production code in the SQL and execution crates than before the milestone.

Also deleted with the old routes: `reconcile_result_columns` and `reconcile_sort_keys` (types are final after bind, ADR-0079), and `rizzdb-query`'s place on the `ast-module` lint's allowlist. After that, `rizzdb_sql::ast` stops being `pub`.

## Found while routing to the new engine

Behavior the old engine shows and tests rely on, to keep or to change deliberately at the
switch (seen running the push suite with `RIZZDB_ENGINE=new`):

- `SqlQueryStats` (`rows_fetched`, the physical plan line) and `EXPLAIN ANALYZE` counters are the
  old engine's; tests reading them need the new engine's equivalents.
- The old engine walks an ordered index intersected with JSON-path bitmap candidates for
  `ORDER BY key LIMIT n` under a JSON-path filter (`JsonOrderedTopNScan`); the new engine
  reads the candidates or the index range and sorts. Same rows; decide at the switch
  whether the walk is worth a path of its own.
