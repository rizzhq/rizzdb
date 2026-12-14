---
id: ISS-rnen
title: "GROUP BY ordinal over an expression item binds to the item"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
closed: 2026-12-14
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


## Outcome

`rizzdb_sql::grouping::group_by_ordinal` resolves an integer `GROUP BY` key to the select item
at that 1-based position before alias resolution, so the binder groups by the column or
expression the item names. Positions outside the select list (`0`, past the end) fail with
`GROUP BY position N is not in select list`; a position naming an aggregate fails with
`aggregate functions are not allowed in GROUP BY`, as in PostgreSQL. The JSON-facet pushdown's
key matcher uses the same function, so `GROUP BY 1` over `JSON_TEXT` keeps its pushdown.
`tests/fast/sql/aggregates.rs::group_by_an_ordinal_groups_by_the_select_item_it_names` covers a
column, `cat % 5`, `LOWER(title)` at position 2, `JSON_TEXT`, and the three errors. Full tests
1591/1591, pre-push 8/8, differentials pass. No ADR (bug fix).
