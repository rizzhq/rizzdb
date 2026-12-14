---
id: ISS-g946
title: "Untyped string literals take the other operand's type in comparisons"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
---

# ISS-g946 — Untyped string literals take the other operand's type in comparisons

## Goal

`SELECT id FROM t WHERE id = '5'` fails with "comparison of Int64 with Text". PostgreSQL types
a quoted literal as `unknown` and converts it to the other operand's type (`id = '5'` works,
`id = 'x'` fails with "invalid input syntax for type bigint"). RizzDB emulates that only for
`pg_catalog` queries, by rewriting the parsed statement: `coerce_catalog_oid_literals`
(`rizzdb-query/src/sql/pg_catalog.rs`) turns `'123'` into `123` when the other side is a column
whose name is one of a fixed list of catalog OID columns.

Done when the compatibility review (MS-0034) has decided the rule, and, if it adopts
PostgreSQL's, the binder converts a quoted literal compared with a typed operand (comparisons,
`IN`, `BETWEEN`) to that operand's type, with PostgreSQL's error on a value that does not
parse, and `coerce_catalog_oid_literals` is deleted.
