---
id: ISS-b98m
title: "Engine slice 4: INSERT, UPDATE and DELETE as plan nodes"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
adrs: [ADR-0079]
closed: 2026-12-16
---

# ISS-b98m — Engine slice 4: INSERT, UPDATE and DELETE as plan nodes

## Goal

DML as plan nodes over a child plan in the new engine, with `RETURNING` as a projection and `ON CONFLICT`, defaults, checks and foreign keys enforced in the node. Gate as slice 1.

## Outcome

`INSERT`, `UPDATE` and `DELETE` are plan nodes of the new engine (`rizzdb_exec::prepare_write`,
`dml.rs`, `fk.rs`) over a child plan of their target rows, writing through the `Writer` trait
the transaction implements:

- `RETURNING` is a projection of the written rows.
- `ON CONFLICT` takes the primary key or a unique index as arbiter, and raises
  `CardinalityViolation` for a row touched twice.
- Defaults, type bounds and `CHECK`s apply in the node.
- Foreign keys: children are checked; parents act by `RESTRICT`, `NO ACTION`, `CASCADE` and
  `SET NULL`, recursively.
- Keyless tables match their rows whole.

`RIZZDB_ENGINE=new` routes covered writes. The write differential runs each covered write on
the new engine in a savepoint, reads the written rows back by key, rolls back, runs the old
engine and compares the counts or `RETURNING` rows, the errors, and the rows read back. Rows
changed by a cascade are not read back; exec tests cover them. Writes reading the statement
time, catalog views or catalog functions stay with the old engine. ADR-0079 is amended.

After the first bench run (`engine-ab-7`), write targets without `RETURNING` read only the
primary key, a point read of key columns only uses the key index, and planning skips copies of
plain `SELECT`s, empty `CHECK` binding and catalog copies.

- Zero old-versus-new differences: MET. 1,656/1,656 workspace tests with the differential on;
  release differentials 356/356 (15,944 compared); pre-push 12/12 (18,851 compared). The
  writes left uncovered are only clock readers.
- No ci/nightly regressions: MET. CI passed on every push of the issue. With `RIZZDB_ENGINE=new`
  forced, 11 workspace tests fail, all asserting old-engine plan shapes or read counters (the
  known class, one fewer than with `SELECT`-only routing).
- Bench within 10% (`engine-ab-8` on the bench host): NOT MET.
  - `dml/dml_update_point` −3.8% and `dml/dml_insert_row` −10.7% are within it.
  - `dml/dml_delete_range_100` +25.8%, `dml/dml_update_range_100` +14.4% and
    `fts/fts_update_docs` +165% are not.
  - Cause (callgrind on a devbox): per-statement binding and planning of unprepared writes,
    each a large share of the old engine's whole statement, plus a key lookup per target row.
    Split to ISS-dhc0 (P1), which ISS-zsh6 now depends on.
  - `oltp/2d` (+16.0%) remains ISS-f7e6's. `fts/pure_bitmap_facets` (+19.8%) is a read the
    issue does not change, in a run whose A/A half moved one metric 16.6%.

