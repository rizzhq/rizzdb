# SQL Reference

RizzDB implements a coherent SQL dialect following PostgreSQL conventions (`$1` parameters, `::`
casts, `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`) with non-conflicting extensions
for per-table storage layouts, faceted bitmap indexes, and full-text search.

For wire protocol compatibility and differences from PostgreSQL, see
[PostgreSQL Compatibility](postgresql-compatibility.md).

## Data Types

| Category | Types | Notes |
| --- | --- | --- |
| Integers | `SMALLINT` (`INT2`), `INT` (`INTEGER`, `INT4`), `BIGINT` (`INT8`) | Width-preserving checked arithmetic |
| Floating point | `REAL` (`FLOAT4`), `DOUBLE PRECISION` (`FLOAT8`) | Signed zero `-0.0` normalized to `0.0` |
| Exact decimal | `DECIMAL(p, s)` / `NUMERIC(p, s)` | Exact 128-bit up to 38 digits (`1 ≤ p ≤ 38`, `0 ≤ s ≤ p`) |
| Boolean | `BOOL` / `BOOLEAN` | Accepts `'t'`/`'f'`, `'yes'`/`'no'`, `'on'`/`'off'`, `'1'`/`'0'` |
| Text & binary | `TEXT`, `VARCHAR(n)`, `CHAR(n)`, `BYTEA` | UTF-8 text; values up to 1 GiB |
| Date & time | `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL` | Microsecond precision; `TIMESTAMPTZ` respects session `TimeZone` (IANA names, fixed offsets, `AT TIME ZONE`) |
| Identifiers | `UUID` | Native 16-byte RFC 4122; `gen_random_uuid()` |
| Semi-structured | `JSON`, `JSONB` | Canonical normalized storage; supports `=`, `->`, `->>`, `#>`, `#>>`, `@>`, `<@`, `?`, `?\|`, `?&`, `\|\|`, `-`, `#-` |
| Enums | User-defined `ENUM` (`CREATE TYPE ... AS ENUM`) | Definition-ordered labels; supports `ALTER TYPE` (`ADD VALUE [BEFORE\|AFTER]`, `RENAME VALUE`, `RENAME TO`), `DROP TYPE`, and `my_enum[]` arrays |
| Arrays | `T[]` (native 1D and multi-dimensional arrays over scalar and enum types) | `ARRAY[...]`, `ARRAY(SELECT ...)`, `ANY`/`ALL`, `@>`, `<@`, `unnest` |

## Expressions & Built-in Functions

- **Literals & casts:** `::type`, `CAST(expr AS type)`, typed literals (`DATE '...'`, `TIME '...'`,
  `INTERVAL '...'`, `UUID '...'`, etc.), dollar-quoted strings (`$$...$$`, `$tag$...$tag$`),
  `E'...'` escapes, radix integer literals (`0x`, `0o`, `0b`), and `_` digit separators.
- **Comparison & logic:** `IS [NOT] TRUE/FALSE/UNKNOWN`, `IS [NOT] DISTINCT FROM`, `BETWEEN [SYMMETRIC | ASYMMETRIC]`,
  `IN`, row constructors (`ROW(...)` and `(a, b)`) with tuple comparisons (`=`, `<>`, `<`, `<=`, `>`, `>=`,
  `IS [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `BETWEEN`, and multi-column `IN` / `NOT IN` lists and subqueries),
  `LIKE` / `ILIKE` (with `ESCAPE`), POSIX regex (`~`, `!~`, `~*`, `!~*`), `CASE`,
  `COALESCE`, `NULLIF`, `GREATEST`, `LEAST`.
- **String, regex & encoding:** `||`, `TRIM`, `SUBSTRING(... FROM ... FOR ...)`, `CHARACTER_LENGTH`,
  `OCTET_LENGTH`, `STRPOS`, `LEFT`, `RIGHT`, `REVERSE`, `REPLACE`, `REPEAT`, `CONCAT`, `CONCAT_WS`,
  `LOWER`, `UPPER`, `SPLIT_PART`, `LPAD`, `RPAD`, `INITCAP`, `TRANSLATE`, `ASCII`, `CHR`, `FORMAT`,
  `MD5`, `ENCODE` / `DECODE` (`hex`, `base64`, `base64url`, `escape`), `REGEXP_REPLACE`,
  `REGEXP_MATCH`, and set-returning `REGEXP_MATCHES`.
- **Math & bitwise:** `+`, `-`, `*`, `/`, `%`, bitwise `&`, `|`, `#`, `~`, `<<`, `>>` on
  `SMALLINT`/`INTEGER`/`BIGINT`, `ABS`, `ROUND`, `FLOOR`, `CEIL`, `SQRT`, `POWER`, `EXP`, `LN`,
  and `TO_CHAR` numeric templates.
- **Date & time:** `NOW()`, `CURRENT_DATE`, `EXTRACT(...)`, `DATE_TRUNC(...)`, `DATE_BIN(...)`,
  `MAKE_DATE(...)`, `AT TIME ZONE`, `SET TIME ZONE` / `SHOW TIME ZONE`, `TO_CHAR`, `TO_DATE`,
  `TO_TIMESTAMP`.
- **JSON / JSONB:** `->`, `->>`, `#>`, `#>>` (including negative array indexes), `@>`, `<@`,
  `?`, `?|`, `?&`, `||`, `-`, `#-`, `json_extract`, `jsonb_extract_path` / `jsonb_extract_path_text`,
  `jsonb_typeof`, `jsonb_array_length`, `jsonb_set`, `jsonb_strip_nulls`, `jsonb_build_object` /
  `jsonb_build_array`, `to_jsonb` / `to_json` / `row_to_json`, `jsonb_agg` / `jsonb_object_agg`
  (with `ORDER BY` and `FILTER`), `jsonb_array_elements` / `jsonb_array_elements_text`,
  `jsonb_object_keys`, `jsonb_each` / `jsonb_each_text` (and `json_*` aliases), plus dot-path
  expressions (`col.key`).
- **Aggregates, arrays & set-returning functions:** `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `BOOL_AND`,
  `BOOL_OR`, `STDDEV` / `STDDEV_SAMP`, `STDDEV_POP`, `VARIANCE` / `VAR_SAMP`, `VAR_POP`,
  `PERCENTILE_CONT` / `PERCENTILE_DISC` (`WITHIN GROUP (ORDER BY ...)` with scalar or array
  fractions), `array_agg(... ORDER BY ...)`, `string_agg(... ORDER BY ...)`, `@>`, `<@`,
  `array_length`, `array_ndims`, `array_lower`, `array_upper`, `cardinality`, `array_position`,
  `array_append`/`array_prepend`/`array_cat`, `array_to_string`, `string_to_array`, standalone
  `unnest(...)`, `generate_subscripts(...)`, `generate_series(...)`, and `regexp_matches(...)`
  (including `WITH ORDINALITY`).
- **Introspection:** For `pg_catalog`, `information_schema`, and PostgreSQL catalog/session/sequence
  functions, see [System Tables & Introspection](postgresql-compatibility.md#system-tables--introspection).

## DDL & Constraints

- **Tables:** `CREATE TABLE [IF NOT EXISTS]`, `CREATE TABLE [IF NOT EXISTS] ... AS SELECT ... [WITH [NO] DATA]`,
  `DROP TABLE [IF EXISTS]`, `ALTER TABLE [IF EXISTS]` (`ADD`/`DROP`/`RENAME COLUMN`, `RENAME TO`,
  `ALTER COLUMN SET/DROP NOT NULL`, `SET/DROP DEFAULT`, `[SET DATA] TYPE ... [USING ...]`,
  `ADD`/`DROP`/`RENAME`/`VALIDATE CONSTRAINT` including `NOT VALID`, and `ADD COLUMN ... SERIAL/IDENTITY`),
  `TRUNCATE [TABLE] [ONLY] t1, t2 ... [RESTART | CONTINUE IDENTITY] [CASCADE | RESTRICT]`. Tables
  with or without a `PRIMARY KEY` (single or composite, up to 16 columns) are supported.
- **Constraints:** `PRIMARY KEY`, `NOT NULL`, `UNIQUE`, `DEFAULT`, `CHECK`, `FOREIGN KEY`
  (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL`, `SET DEFAULT` on `DELETE`/`UPDATE`).
- **Comments:** `COMMENT ON {TABLE | COLUMN | INDEX | VIEW | SCHEMA | TYPE | CONSTRAINT name ON table}
  IS {'text' | NULL}` persisted transactionally and queryable via `pg_description`,
  `obj_description`, and `col_description`.
- **Schemas, views & sequences:** `CREATE` / `DROP SCHEMA [RESTRICT | CASCADE]` with
  `SET search_path`, `CREATE [OR REPLACE] VIEW` / `DROP VIEW`, `CREATE` / `ALTER` / `DROP SEQUENCE`,
  `SERIAL`/`BIGSERIAL`/`SMALLSERIAL`, `GENERATED {ALWAYS | BY DEFAULT} AS IDENTITY`
  (`OVERRIDING {SYSTEM | USER} VALUE`), `nextval`/`currval`/`lastval`/`setval`.

## Queries, DML & `COPY`

- **Queries:** `SELECT`, `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS`/`NATURAL` joins (`ON`/`USING`),
  `LATERAL` derived tables and correlated set-returning functions (`INNER`/`CROSS`/`LEFT`),
  `GROUP BY`, `HAVING`, `FILTER (WHERE ...)`, `ORDER BY` (`ASC`/`DESC`, `NULLS FIRST`/`LAST`),
  `DISTINCT`, `DISTINCT ON (...)`, `LIMIT`/`OFFSET`, `FETCH FIRST`/`NEXT [n] ROW[S] {ONLY | WITH TIES}`,
  `WITH [RECURSIVE]` CTEs, `UNION`/`INTERSECT`/`EXCEPT` (`[ALL]`),
  derived tables, scalar/`IN`/`EXISTS`/`ANY`/`ALL` correlated and `(VALUES ...)` subqueries,
  `FROM (VALUES ...)`, and window functions (`OVER`, `PARTITION BY`, `ORDER BY`,
  `ROWS`/`RANGE`/`GROUPS` frames, named `WINDOW`, `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`,
  `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`).
- **Prepared statements:** `PREPARE name [(type, ...)] AS <stmt>`, `EXECUTE name [(arg, ...)]`,
  and `DEALLOCATE [PREPARE] {name | ALL}` over PostgreSQL wire sessions (sharing the per-connection
  prepared-statement namespace with the Extended Query protocol).
- **DML:** `INSERT ... VALUES` / `DEFAULT VALUES` / `SELECT`, `INSERT ... ON CONFLICT [(keys...) [WHERE ...]] DO NOTHING |
  DO UPDATE`, `UPDATE [ONLY] tbl [AS alias] SET ... [FROM ...]` (including multi-column
  `SET (c1, c2) = [ROW](...)` and `SET (c1, c2) = (SELECT ...)`), `DELETE FROM [ONLY] tbl [AS alias]
  [USING ...]`, leading `WITH [RECURSIVE] ... UPDATE/DELETE`, and `RETURNING` on
  `INSERT`/`UPDATE`/`DELETE`.
- **Bulk transfer:** `COPY table [(cols)] FROM STDIN [WITH (FORMAT text|csv, HEADER ...)]` and
  `COPY table | (SELECT ...) TO STDOUT [WITH (FORMAT text|csv, HEADER ...)]`.
- **Query plans & statistics:** `EXPLAIN`, `EXPLAIN ANALYZE`, and
  `ANALYZE [VERBOSE] [table [(col, ...)]]` (collects `JSONB` path-level selectivity statistics).

## Transactions & Locking

- `BEGIN [READ ONLY | READ WRITE]`, `START TRANSACTION`, `SET TRANSACTION [READ ONLY | READ WRITE]`,
  `SET default_transaction_read_only`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE SAVEPOINT`,
  `ROLLBACK TO SAVEPOINT`.
- Transactional DDL (including interleaved DDL and DML inside `BEGIN ... COMMIT`).
- Row locking: `SELECT ... FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE [NOWAIT |
  SKIP LOCKED]`.

## RizzDB-Native Extensions

| Feature | Syntax | Purpose |
| --- | --- | --- |
| Per-table storage | `CREATE TABLE ... WITH (storage = 'row' \| 'column')` | Choose row-primary or column-primary storage per table |
| Ordered index | `CREATE [UNIQUE] INDEX ... [USING ORDERED \| BTREE] (col \| (expr) [ASC\|DESC], ...) [WHERE pred]` | Range/prefix lookups, expression keys, partial indexes, and `ORDER BY ... LIMIT` Top-N |
| Bitmap / facet index | `CREATE INDEX ... USING BITMAP (col, num BANDS (...))` or `USING BITMAP (json_col)` | Disjunctive faceted filters over scalar columns, numeric bands, or dynamic JSON paths |
| Full-text search | `CREATE INDEX ... USING FULLTEXT (col1, col2, ...)`, `fts_match('...')`, `MATCH (...) AGAINST ('...')`, `bm25()` | Disk-backed BM25 ranking, exact phrases, typo fallback |
| Maintenance & backup | `CHECKPOINT`, `COMPACT [TABLE] name`, `VERIFY DATABASE`, `BACKUP TO 'name'` | Explicit flush, compaction, online verification (`--allow-maintenance`), and snapshot backup (requires both `--allow-maintenance` and `--backup-root`) |
