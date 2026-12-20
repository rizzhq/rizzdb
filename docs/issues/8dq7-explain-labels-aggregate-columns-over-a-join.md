---
id: ISS-8dq7
title: "EXPLAIN labels aggregate columns over a join from the wrong input"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-17
closed: 2026-12-20
---

# ISS-8dq7 — EXPLAIN labels aggregate columns over a join from the wrong input

## Goal

On the bench `items` table, `EXPLAIN SELECT a.cat, sum(b.price) FROM items a JOIN items b ON
b.id = a.qty GROUP BY a.cat` prints `HashAggregate group=[id] aggs=[SUM(cat)]`: the group key
is `a.cat` and the sum is over `b.price`. The query's rows are right (checked against a Python
computation of the same data); without a join the labels are right
(`HashAggregate group=[cat] aggs=[COUNT(*), SUM(price)]`). The labels seem to resolve the
aggregate's input positions against the wrong column list.

When this closes, the plan text above names `cat` and `price`, and a test covers aggregate
labels over a join. The `explain_join_group` plan of `scripts/bench-smoke.py`'s SQL suite changes
with the fix.

## Outcome

Fixed `EXPLAIN` aggregate/projection column labeling over `Source::Join`:

- Added `Join::output_slot_name(i)` in `crates/rizzdb-exec/src/join.rs` mapping projected join
  output slot `i` through `self.read` before looking up the owning leaf column name (keeping
  `Join::slot_name` for internal pre-projection join predicates).
- Updated `Select::slot_name` (`crates/rizzdb-exec/src/select.rs`) to resolve `Source::Join` slots
  via `output_slot_name`.
- Added regression test `explain_aggregate_over_join_labels_columns_from_joined_inputs` in
  `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` asserting `HashAggregate group=[cat] aggs=[SUM(price)]`.
- Gate: `scripts/check-closeout.py --pre-push` (including `bench-smoke` and `compat-smoke`).
