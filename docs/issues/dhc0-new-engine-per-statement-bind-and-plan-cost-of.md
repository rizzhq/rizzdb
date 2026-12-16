---
id: ISS-dhc0
title: "New engine: per-statement bind and plan cost of unprepared writes"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-b98m]
split-from: ISS-b98m
created: 2026-12-16
adrs: [ADR-0079]
---

# ISS-dhc0 — New engine: per-statement bind and plan cost of unprepared writes

## Goal

The new engine binds and plans every unprepared write from scratch, and for a single-row write
that costs more than the old engine's whole statement. Under callgrind on a devbox, one
`UPDATE items SET qty = qty + 1 WHERE id = <n>` (the `items` suite) spends about 30K
instructions binding and 41K in `prepare_write`, while the old engine's statement, commit
included, is about 150K; the new engine's execution of the write itself is at parity. In
`fts-probe`'s update loop (two text columns of a full-text-indexed table, inside one
transaction) binding is about 94K and planning about 100K per statement against 49K for the
old engine's whole `exec_update`. On the clock this leaves `dml/dml_update_point` about 20–25%
and `dml/dml_insert_row` about 10–16% slower, and `fts/fts_update_docs` up to 2–3 times
slower, under `RIZZDB_ENGINE=new`. When this issue closes, the `engine-ab` suite has every
`dml/*` metric and `fts/fts_update_docs` within 10% on the bench host, without a special case
for any statement or table.

## Behavior

- Measure where binding and planning spend per statement (callgrind on a devbox over
  `rizzdb-sqlbench run` with the `items` `dml.json` statements, and over `fts-probe`), and
  cut the cost for every statement of its kind: per-table work redone each statement (row
  binder scopes, defaults and CHECK expressions parsed from text, target `SELECT` binding and
  planning, copies of bound trees), or reuse of a plan across statements that differ only in
  their literals where binding does not depend on the literal.
- Range writes: the target rows are found again by primary key, one lookup per row, where the
  old engine uses the row ids its scan returns. On the bench host (`engine-ab-8`)
  `dml/dml_delete_range_100` is +25.8% and `dml/dml_update_range_100` +14.4%, though within
  10% on a devbox; take the row ids from the target scan wherever its plan keeps them.
- Keep the old-versus-new write differential at zero differences.

## Tests

- `engine-ab` on the bench host: `dml/*` and `fts/fts_update_docs` within 10%, the A/A half
  within 10% on the same metrics.
- Workspace tests with the differential on, release differentials, pre-push.
