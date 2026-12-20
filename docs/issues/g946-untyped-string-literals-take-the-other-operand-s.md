---
id: ISS-g946
title: "Untyped string literals take the other operand's type in comparisons"
status: done
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-14
adrs: [ADR-0062]
closed: 2026-12-20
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

## Outcome

Adopted PostgreSQL's untyped string literal (`unknown`) comparison coercion rule (`ADR-0062`,
amended) and deleted the `pg_catalog`-only OID literal special case:

- Added `DataType::parse_untyped_cmp_literal` in `rizzdb-core/src/types.rs` (preserving natural
  scale for `Decimal` without rounding, and raising `22P02`/`22003` strictly on malformed or
  out-of-range literals).
- Parsed `TEXT '...'` in `rizzdb-sql/src/parser.rs` as an explicit `Cast` to `Text` so explicitly
  typed text literals stay strictly typed alongside `::text` and `TEXT` columns.
- Replaced `SqlBinder::oid_slots`/`coerce_oid_literal`, `CatalogLookup::oid_column`,
  `catalog_oid_column`, and `is_catalog_oid_col` with general bind-time untyped string literal
  coercion in `rizzdb-sql/src/ir.rs` across `Cmp`, `IS [NOT] DISTINCT FROM`, `PG_IN_LIST`,
  `PG_BETWEEN`, `PG_CMP_ANY_LIST`/`PG_CMP_ALL_LIST`, `NULLIF`, simple `CASE operand WHEN`, and
  `InSubquery`.
- Verified with updated unit/SLT tests, live PG 19 differential tests in
  `tests/pg_regress/expressions.sql`, and `scripts/check-closeout.py --pre-push`.

