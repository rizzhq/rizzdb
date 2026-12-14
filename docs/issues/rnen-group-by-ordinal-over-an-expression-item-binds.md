---
id: ISS-rnen
title: "GROUP BY ordinal over an expression item binds to the item"
status: planned
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
---

# ISS-rnen — GROUP BY ordinal over an expression item binds to the item

## Goal

`GROUP BY 1` (an output-column ordinal) is not supported: the binder groups by the constant
`1`. `SELECT cat % 5, COUNT(*) FROM items GROUP BY 1` therefore fails with `column "cat" must
appear in GROUP BY`; so do `GROUP BY 1` over a plain column, `LOWER(title)` or
`JSON_TEXT(meta, '$.tag')`. PostgreSQL groups by the item. The failure is present since at
least `046e439`. Grouping by the expression itself or by its alias works.

When this issue closes, an integer literal in `GROUP BY` names the select item at that position
(1-based) in the binder's grouping rules, for column and expression items alike. An ordinal
outside the select list is an error, as in PostgreSQL. A regression test covers a column, an
expression and a JSON item, and an out-of-range ordinal.

