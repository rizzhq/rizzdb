---
id: ISS-8dq7
title: "EXPLAIN labels aggregate columns over a join from the wrong input"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-17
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
