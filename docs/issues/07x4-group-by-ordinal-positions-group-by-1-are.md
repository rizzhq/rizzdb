---
id: ISS-07x4
title: "GROUP BY ordinal positions (GROUP BY 1) are rejected"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
---

# ISS-07x4 — GROUP BY ordinal positions (GROUP BY 1) are rejected

## Goal

`GROUP BY` with an output position fails, whether the item is a column or an expression:

```sql
SELECT cat, COUNT(*) FROM docs GROUP BY 1;
-- invalid query: column "cat" must appear in GROUP BY
SELECT cat % 5, COUNT(*) FROM docs GROUP BY 1;
-- invalid query: column "cat" must appear in GROUP BY
```

The binder reads the integer literal as a constant grouping key instead of a reference to the
first output column. PostgreSQL, DuckDB and SQLite all accept output positions in `GROUP BY`
(as `ORDER BY` does here already). The failure is the same at 046e439, so it is not a
regression from MS-0032.

When this issue closes, an integer literal `n` in `GROUP BY` names output column `n` (an error
when out of range), in the one binder, for plain and computed items alike.
