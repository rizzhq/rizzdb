---
id: ISS-c4ve
title: "PostgreSQL pg_catalog and information_schema introspection for ORMs"
status: done
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
adrs: [ADR-0057]
closed: 2026-12-11
---

# ISS-c4ve — PostgreSQL pg_catalog and information_schema introspection for ORMs

## Goal

Mainstream PostgreSQL ORMs, GUI clients, and migration tools (Prisma, Drizzle, SQLAlchemy, Diesel,
`psql \dt`/`\d`) issue introspection queries against `pg_catalog` (`pg_class`, `pg_namespace`,
`pg_attribute`, `pg_type`, `pg_index`, `pg_constraint`) and `information_schema` (`tables`,
`columns`, `table_constraints`). Expose virtual catalog views over RizzDB's live snapshot metadata
and verify E2E compatibility with real ORM/CLI clients over `rizzdb-server`.

## Behavior

- **Core type metadata (`rizzdb-core`, `ADR-0026`):**
  - Add PostgreSQL catalog metadata helpers on `DataType` (`pg_type_name`, `pg_format_type`, `pg_info_schema_type`, `pg_typmod`, `pg_numeric_precision_scale`, `pg_typlen`, `format_pg_type_oid`) and expand `DataType::from_sql_name` for common PostgreSQL aliases (`INT2`/`INT4`/`INT8`/`SMALLINT`/`OID`, `FLOAT4`/`FLOAT8`, `JSONB`, `TIMESTAMPTZ`, `CHAR`/`BPCHAR`/`NAME`/`REGCLASS`/`REGTYPE`/`UUID`).
- **SQL grammar & dialect extensions (`rizzdb-sql`):**
  - Support schema-qualified table names (`public.t`, `pg_catalog.<view>`, `information_schema.<view>`) in `FROM`/`JOIN` and optional `public.` prefix in DDL/DML/`REFERENCES`.
  - Support `pg_catalog.<func>(...)` qualified function calls, zero-arg `CURRENT_USER`/`SESSION_USER`/`CURRENT_SCHEMA`, comma-separated `FROM a, b` cross-joins, `COLLATE [schema.]name` clauses, POSIX regex match operators (`~`, `!~`, `~*`, `!~*`, `OPERATOR(pg_catalog.~)`), `= ANY(ARRAY[...])` / `= ANY(subquery)` / `= ANY($N)`, and standard PostgreSQL type spellings (`VARCHAR(n)`, `CHARACTER VARYING(n)`, `DOUBLE PRECISION`, `TIMESTAMP [WITHOUT|WITH] TIME ZONE`, bare `NUMERIC`, `NUMERIC(p)`, `pg_catalog.<type>`).
- **Virtual catalog overlay & helper functions (`rizzdb-query`, `ADR-0057`):**
  - Add `Reader::live_tables(&self) -> Vec<TableDef>` implemented by `Txn` and delegated by overlays.
  - Implement `CatalogReader<'a, R>` exposing live snapshot-derived virtual tables for `pg_catalog` (`pg_namespace`, `pg_class`, `pg_attribute`, `pg_type`, `pg_index`, `pg_constraint`, `pg_attrdef`, `pg_am`, `pg_collation`, `pg_description`, `pg_tablespace`, `pg_roles`, `pg_user`, `pg_database`, `pg_tables`, `pg_indexes`, `pg_settings`, `pg_inherits`, `pg_rules`, `pg_trigger`, `pg_enum`, `pg_views`, `pg_matviews`, `pg_sequences`) and `information_schema` (`schemata`, `tables`, `columns`, `table_constraints`, `key_column_usage`, `referential_constraints`, `check_constraints`, `views`).
  - Wire `CatalogReader` across `exec_select`, `exec_select_stream`, `exec_explain`, and `PreparedSql::describe` (so Extended Query `Describe` works on catalog queries).
  - Implement catalog scalar functions in `expr_eval.rs`: `version()`, `current_database()`, `current_schema()`, `current_schemas(bool)`, `current_user()`, `session_user()`, `pg_table_is_visible()`, `pg_type_is_visible()`, `pg_get_userbyid()`, `format_type()`, `pg_get_expr()`, `pg_get_constraintdef()`, `pg_get_indexdef()`, `obj_description()`, `col_description()`, `pg_get_serial_sequence()`, `pg_encoding_to_char()`, `current_setting()`, `pg_backend_pid()`, plus POSIX regex matching and `= ANY(...)` array-string matching.

## Tests

- Unit/integration tests in `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` covering `pg_catalog` views (`pg_class`, `pg_namespace`, `pg_attribute`, `pg_type`, `pg_index`, `pg_constraint`, `pg_attrdef`, `pg_tables`, `pg_indexes`), `information_schema` views (`tables`, `columns`, `table_constraints`, `key_column_usage`, `referential_constraints`, `check_constraints`), catalog helper functions (`version()`, `format_type`, `pg_get_expr`, `pg_get_constraintdef`, `pg_get_indexdef`), `public.` schema qualification, regex operators, `ANY(ARRAY[...])`, and Extended Query `PreparedSql::describe`.
- Live `rizzdb-server` pgwire tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs` including real `psql \dt` and `psql \d <table>` (and ORM-style joins across `pg_class`/`pg_attribute`/`pg_constraint`/`information_schema`).

## Outcome

- Added `ADR-0057` (`docs/adr/0057-virtual-pg-catalog-and-information-schema-views.md`) defining the virtual `CatalogReader<'a, R>` overlay, deterministic OID space, and schema qualification rules.
- Extended `rizzdb-core` (`DataType`) with PostgreSQL catalog metadata helpers (`pg_type_name`, `pg_info_schema_type`, `pg_typmod`, `pg_numeric_precision_scale`, `pg_byval`, `pg_storage_code`, `pg_align_code`, `format_pg_type_oid`) and PostgreSQL type aliases (`INT2`/`INT4`/`INT8`/`SMALLINT`/`OID`, `FLOAT4`/`FLOAT8`, `CHAR`/`BPCHAR`/`CHARACTER`/`NAME`/`UUID`, `JSONB`, `TIMESTAMPTZ`, `REGCLASS`/`REGTYPE`/`REGNAMESPACE`/etc.).
- Extended `rizzdb-sql` parser, binder, and `describe` with schema-qualified table/function names (`public.*`, `pg_catalog.*`, `information_schema.*`), comma cross-joins, `UNION [ALL]`, `VALUES (...)` query branches, table-valued functions (`generate_series`, `WITH ORDINALITY`), `COLLATE`, POSIX regex operators (`~`/`!~`/`~*`/`!~*`, `OPERATOR(pg_catalog.~)`), `ILIKE`, `IS [NOT] TRUE/FALSE` (full SQL 3VL), `= ANY(ARRAY[...]|subquery|expr)` / `<> ALL(...)`, `ARRAY[...]` / `ARRAY(SELECT ...)`, `expr[idx]` array subscripts, `::type[]`, and bidirectional `::regclass`.
- Implemented `CatalogReader<'a, R>` in `crates/rizzdb-query/src/sql/pg_catalog.rs` exposing 37 snapshot-derived virtual views across `pg_catalog` and `information_schema`, wired into `exec_select`, `exec_select_stream`, `exec_explain`, and `PreparedSql::describe`; added correlated `ScalarSubquery` and `EXISTS` evaluation, `UNION [ALL]` execution, `generate_series` materialization, and catalog scalar functions (`version()`, `current_database()`, `current_schema()`, `current_schemas()`, `current_user`, `session_user`, `format_type()`, `pg_get_expr()`, `pg_get_constraintdef()`, `pg_get_indexdef()`, `pg_table_is_visible()`, `pg_type_is_visible()`, `pg_get_userbyid()`, `array_to_string()`, `array_upper()`, `pg_relation_is_publishable()`, `pg_partition_ancestors()`, `current_setting()`, `pg_backend_pid()`, `quote_ident()`, `obj_description()`, `col_description()`, `pg_get_serial_sequence()`, `pg_encoding_to_char()`).
- Verified with `scripts/check-closeout.py --fast` (1413/1413 tests green, including new `pg_catalog_and_information_schema_introspection`, `sql_union_correlated_subqueries_regex_and_generate_series`, and live `psql 16` `\dt`/`\dn`/`\di`/`\d users`/`\d orders` E2E test in `pgwire_catalog_and_psql_introspection` with exit 0 and zero stderr).

