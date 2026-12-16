---
id: ISS-p2qz
title: "An ordered read of an IN list sorted by the listed column stops across its ranges"
status: planned
priority: P3
depends: []
created: 2026-12-16
---

# ISS-p2qz — An ordered read of an IN list sorted by the listed column stops across its ranges

## Goal

`SELECT … WHERE dim IN (2, 5, 8) ORDER BY dim DESC, ts DESC LIMIT 5` over an ordered index on
`(dim, ts)` reads up to five entries from each of the three ranges (15 rows fetched) and merges
them, although the sort key's leading column is the `IN` column: reading the ranges in that
column's order and stopping after five rows in all fetches at most five
(`tests/fast/sql/ordered_index.rs`, `leading_in_list_on_ordered_index_sql_and_cost_rule`, q2).
When it closes, an ordered `IN` read whose sort leads with the listed column reads its ranges in
the sort's order and stops once the limit is met, and the test's bound is 5 rows again.
