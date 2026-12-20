---
id: ISS-bkqg
title: "PostgreSQL array_agg ORDER BY and unnest/generate_subscripts SRFs for ORM reflection"
status: done
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-11
adrs: [ADR-0095]
closed: 2026-12-20
---

# ISS-bkqg — PostgreSQL array_agg ORDER BY and unnest/generate_subscripts SRFs for ORM reflection

## Goal

During real-world SQLAlchemy 2.x verification in `ISS-gfb5`, `inspect(engine)` succeeded on
`get_schema_names()`, `get_table_names()`, `get_columns()`, `get_check_constraints()`, and
`get_foreign_keys()`, while three PostgreSQL dialect reflection methods had to be skipped:

- `get_pk_constraint(table)`
- `get_unique_constraints(table)`
- `get_indexes(table)`

SQLAlchemy's PostgreSQL reflection queries for these three methods rely on:

- Ordered-set / intra-aggregate sorting (`array_agg(expr ORDER BY ...)`),
- PostgreSQL array values and array-returning / set-returning functions `unnest(array)` and
  `generate_subscripts(array, dim)`.

Add support for `array_agg(... ORDER BY ...)` and the `unnest` / `generate_subscripts` SRFs over
PostgreSQL catalog arrays (`pg_index.indkey`, `pg_constraint.conkey`) so all SQLAlchemy
`inspect(engine)` reflection methods pass unskipped against `rizzdb-server` (and re-enable those
three checks in `scripts/verify-orm-compat.py`).

## Outcome

Implemented native SQL `ARRAY` types (`DataType::Array(ArrayElemType)`, WAL tag `12`, text and v3
binary `pgwire` codecs), ordered-set aggregates (`array_agg`/`string_agg` with `ORDER BY`,
`DISTINCT`, and `FILTER`), boolean aggregates (`bool_and`/`every`, `bool_or`), array scalar
functions (`array_length`, `array_lower`, `array_upper`, `array_ndims`, `cardinality`,
`array_to_string`, `string_to_array`, `array_append`, `array_prepend`, `array_cat`,
`array_position`), and set-returning functions (`unnest`, `generate_subscripts`, `generate_series`)
in both `SELECT` target lists (`ProjectSet` lockstep zip) and `FROM` (`WITH ORDINALITY`), closing
`DIFF-08` ([ADR-0095](../adr/0095-native-sql-arrays-ordered-set-aggregates-and-set.md)).

- Updated `pg_catalog` (`pg_index.indkey`/`indclass` 0-based typed arrays, `pg_constraint.conkey`/
  `confkey`, `pg_class.reloptions`, `pg_type` array rows, `pg_attribute.attndims`, and 1-based
  column lookup in `pg_get_indexdef(oid, col_no, pretty)`).
- Re-enabled all 3 previously skipped SQLAlchemy reflection checks (`get_pk_constraint`,
  `get_unique_constraints`, `get_indexes`) in `scripts/verify-orm-compat.py` (`sqlalchemy-orm`
  12/0/0) and added upstream `ArrayTest`, `HasIndexTest`, and `CompositeKeyReflectionTest`
  (`sqlalchemy-upstream` 299/0).
- Added live PostgreSQL 19.0 differential tests in `tests/pg_regress/arrays.sql` (48/0 across row
  and column layouts), updated `tests/pg_regress/aggregates.sql` (94/0), closed `DIFF-08` in
  `docs/postgresql-compatibility.md`, `pg_compat_diffs.rs`, and `ddl_dml.rs`, and added
  `pgwire_native_array_binary_roundtrip_and_wal_reopen` verifying binary wire codecs and WAL reopen.

