# SQL Reference

RizzDB implements a coherent SQL dialect following PostgreSQL conventions (`$1` parameters, `::`
casts, `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`) with non-conflicting extensions
for per-table storage layouts, faceted bitmap indexes, and full-text search.

For wire protocol compatibility, PostgreSQL deltas, `pg_catalog`, and `SQLSTATE` codes, see
[PostgreSQL Compatibility](postgresql-compatibility.md).

**Quick navigation:** [Data Types](#data-types) ·
[Operators & Functions](#operators--functions) ·
[DDL & Schema Objects](#ddl--schema-objects) ·
[Queries & Windows](#queries--windows) ·
[DML & `COPY`](#dml--copy) ·
[Transactions & Locking](#transactions--locking) ·
[RizzDB Extensions](#rizzdb-extensions)

---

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
| Enums | `CREATE TYPE ... AS ENUM` | Definition-ordered labels; `ALTER TYPE` (`ADD VALUE [BEFORE\|AFTER]`, `RENAME VALUE`, `RENAME TO`), `DROP TYPE`, `my_enum[]` |
| Arrays | `T[]` (1D and multi-dimensional over scalar and enum types) | `ARRAY[...]`, `ARRAY(SELECT ...)`, `ANY`/`ALL`, `@>`, `<@`, `unnest` |

---

## Operators & Functions

### Literals, Casts & Logic

| Group | Syntax / Functions |
| --- | --- |
| Casts & typed literals | `::type`, `CAST(expr AS type)`, `DATE '...'`, `TIME '...'`, `INTERVAL '...'`, `UUID '...'` |
| String & numeric literals | Dollar-quoted (`$$...$$`, `$tag$...$tag$`), `E'...'` escapes, radix integers (`0x`, `0o`, `0b`), `_` digit separators |
| Predicates & logic | `IS [NOT] TRUE`/`FALSE`/`UNKNOWN`, `IS [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `BETWEEN [SYMMETRIC \| ASYMMETRIC]`, `IN` |
| Row / tuple constructors | `ROW(...)`, `(a, b)` with `=`, `<>`, `<`, `<=`, `>`, `>=`, `IS [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `BETWEEN`, multi-column `IN`/`NOT IN` |
| Pattern matching | `LIKE`, `ILIKE` (with `ESCAPE`), POSIX regex (`~`, `!~`, `~*`, `!~*`) |
| Conditionals | `CASE ... WHEN ... THEN ... ELSE ... END`, `COALESCE`, `NULLIF`, `GREATEST`, `LEAST` |

### String, Regex & Encoding

| Group | Syntax / Functions |
| --- | --- |
| Concatenation & trimming | `\|\|`, `CONCAT`, `CONCAT_WS`, `TRIM`, `LPAD`, `RPAD`, `REPEAT` |
| Substring & search | `SUBSTRING(... FROM ... FOR ...)`, `LEFT`, `RIGHT`, `STRPOS`, `SPLIT_PART`, `CHARACTER_LENGTH`, `OCTET_LENGTH` |
| Transformation & casing | `LOWER`, `UPPER`, `INITCAP`, `REVERSE`, `REPLACE`, `TRANSLATE`, `ASCII`, `CHR`, `FORMAT` |
| Regular expressions | `REGEXP_REPLACE`, `REGEXP_MATCH`, `REGEXP_MATCHES` (set-returning) |
| Hashing & encoding | `MD5`, `ENCODE` / `DECODE` (`hex`, `base64`, `base64url`, `escape`) |

### Math, Bitwise & Date/Time

| Group | Syntax / Functions |
| --- | --- |
| Arithmetic & math | `+`, `-`, `*`, `/`, `%`, `ABS`, `ROUND`, `FLOOR`, `CEIL`, `SQRT`, `POWER`, `EXP`, `LN`, `TO_CHAR` numeric templates |
| Bitwise (`INT2`/`INT4`/`INT8`) | `&`, `\|`, `#`, `~`, `<<`, `>>` |
| Current time & extraction | `NOW()`, `CURRENT_DATE`, `EXTRACT(...)`, `DATE_TRUNC(...)` |
| Bucketing & construction | `DATE_BIN(...)`, `MAKE_DATE(...)`, `MAKE_TIME(...)`, `MAKE_INTERVAL(...)`, `JUSTIFY_DAYS(...)`, `JUSTIFY_HOURS(...)`, `JUSTIFY_INTERVAL(...)` |
| Time zones & formatting | `AT TIME ZONE`, `SET TIME ZONE` / `SHOW TIME ZONE`, `TO_CHAR`, `TO_DATE`, `TO_TIMESTAMP` |

### JSON & JSONB

| Group | Syntax / Functions |
| --- | --- |
| Access & path operators | `->`, `->>`, `#>`, `#>>` (including negative array indexes), dot-path (`col.key`), `json_extract`, `jsonb_extract_path`, `jsonb_extract_path_text` |
| Containment & existence | `@>`, `<@`, `?`, `?\|`, `?&` |
| Mutation & construction | `\|\|`, `-`, `#-`, `jsonb_set`, `jsonb_strip_nulls`, `jsonb_build_object`, `jsonb_build_array`, `to_jsonb`, `to_json`, `row_to_json` |
| Inspection | `jsonb_typeof`, `jsonb_array_length` |
| Aggregates & set-returning | `jsonb_agg`, `jsonb_object_agg` (with `ORDER BY` and `FILTER`), `jsonb_array_elements[_text]`, `jsonb_object_keys`, `jsonb_each[_text]` (and `json_*` aliases) |

### Arrays, Aggregates & Set-Returning Functions

| Group | Syntax / Functions |
| --- | --- |
| Standard aggregates | `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `BOOL_AND`, `BOOL_OR` (with `FILTER (WHERE ...)`) |
| Statistical & ordered-set | `STDDEV[_SAMP\|_POP]`, `VARIANCE` / `VAR_SAMP` / `VAR_POP`, `PERCENTILE_CONT` / `PERCENTILE_DISC` (`WITHIN GROUP (ORDER BY ...)`, scalar or array fractions) |
| Collection aggregates | `array_agg(... ORDER BY ...)`, `string_agg(... ORDER BY ...)` |
| Array operators & functions | `@>`, `<@`, `array_length`, `array_ndims`, `array_lower`, `array_upper`, `cardinality`, `array_position`, `array_append`, `array_prepend`, `array_cat`, `array_to_string`, `string_to_array` |
| Set-returning functions | `unnest(...)`, `generate_subscripts(...)`, `generate_series(...)`, `regexp_matches(...)` (all support `WITH ORDINALITY`) |

For `pg_catalog`, `information_schema`, and catalog/session/sequence functions, see
[System Tables & Introspection](postgresql-compatibility.md#system-tables--introspection).

---

## DDL & Schema Objects

| Object | Statements | Details |
| --- | --- | --- |
| Tables | `CREATE TABLE [IF NOT EXISTS]`, `CREATE TABLE ... AS SELECT [WITH [NO] DATA]`, `DROP TABLE [IF EXISTS]` | Keyless or single/composite `PRIMARY KEY` (up to 16 columns) |
| Table evolution | `ALTER TABLE [IF EXISTS]` | `ADD`/`DROP`/`RENAME COLUMN`, `RENAME TO`, `ALTER COLUMN` `SET/DROP NOT NULL`/`DEFAULT`/`[SET DATA] TYPE [USING]`, `ADD`/`DROP`/`RENAME`/`VALIDATE CONSTRAINT` (`NOT VALID`), `ADD COLUMN ... SERIAL/IDENTITY` |
| Truncation | `TRUNCATE [TABLE] [ONLY] t1, t2 ...` | Supports `RESTART \| CONTINUE IDENTITY` and `CASCADE \| RESTRICT` |
| Constraints | `PRIMARY KEY`, `NOT NULL`, `UNIQUE`, `DEFAULT`, `CHECK`, `FOREIGN KEY` | Named constraints; FK actions `RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL`, `SET DEFAULT` on `DELETE`/`UPDATE` |
| Schemas & views | `CREATE` / `DROP SCHEMA [RESTRICT \| CASCADE]`, `SET search_path`, `CREATE [OR REPLACE] VIEW`, `DROP VIEW` | Schema-qualified object resolution via `search_path` |
| Sequences & identity | `CREATE` / `ALTER` / `DROP SEQUENCE`, `SERIAL` / `BIGSERIAL` / `SMALLSERIAL`, `GENERATED {ALWAYS \| BY DEFAULT} AS IDENTITY` | `OVERRIDING {SYSTEM \| USER} VALUE`; `nextval`, `currval`, `lastval`, `setval` |
| Comments | `COMMENT ON {TABLE \| COLUMN \| INDEX \| VIEW \| SCHEMA \| TYPE \| CONSTRAINT name ON table} IS {'text' \| NULL}` | Transactional; queryable via `pg_description`, `obj_description`, and `col_description` |

---

## Queries & Windows

| Feature | Syntax / Clauses | Notes |
| --- | --- | --- |
| Joins | `INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `NATURAL` (`ON` / `USING`) | Hash, index nested-loop, and sort/merge plans |
| `LATERAL` | `INNER` / `CROSS` / `LEFT JOIN LATERAL (...)` | Supports derived tables and correlated set-returning functions |
| Grouping & dedup | `GROUP BY`, `HAVING`, `FILTER (WHERE ...)`, `DISTINCT`, `DISTINCT ON (...)` | Enforces `ORDER BY` prefix rule on `DISTINCT ON` |
| Ordering & paging | `ORDER BY ... [ASC\|DESC] [NULLS FIRST\|LAST]`, `LIMIT`/`OFFSET`, `FETCH FIRST\|NEXT [n] ROW[S] {ONLY \| WITH TIES}` | Top-N optimization over ordered indexes |
| CTEs & set ops | `WITH [RECURSIVE]`, `UNION`, `INTERSECT`, `EXCEPT` (`[ALL]`) | Strict type compatibility across branches |
| Subqueries & `VALUES` | Derived tables, `FROM (VALUES ...)`, scalar / `IN` / `EXISTS` / `ANY` / `ALL` | Correlated and uncorrelated |
| Window functions | `OVER`, `PARTITION BY`, `ORDER BY`, `ROWS`/`RANGE`/`GROUPS` frames, named `WINDOW` | `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, plus aggregate windows |
| Prepared statements | `PREPARE name [(type, ...)] AS <stmt>`, `EXECUTE name [(arg, ...)]`, `DEALLOCATE [PREPARE] {name \| ALL}` | Shares per-connection namespace with Extended Query |
| Plans & statistics | `EXPLAIN`, `EXPLAIN ANALYZE`, `ANALYZE [VERBOSE] [table [(col, ...)]]` | `ANALYZE` collects `JSONB` path-level selectivity stats |

---

## DML & `COPY`

| Operation | Syntax | Notes |
| --- | --- | --- |
| Insert | `INSERT INTO tbl ... VALUES` / `DEFAULT VALUES` / `SELECT` | Strict write assignment casts |
| Upsert | `INSERT ... ON CONFLICT [(keys...) [WHERE ...]] DO NOTHING \| DO UPDATE` | Works with PK, `UNIQUE`, and partial/expression unique indexes |
| Update | `UPDATE [ONLY] tbl [AS alias] SET ... [FROM ...]` | Supports multi-column `SET (c1, c2) = [ROW](...)` and `SET (c1, c2) = (SELECT ...)` |
| Delete | `DELETE FROM [ONLY] tbl [AS alias] [USING ...]` | Respects `FOREIGN KEY` actions |
| CTE-driven DML | Leading `WITH [RECURSIVE] ... UPDATE` / `DELETE` | Combine with `RETURNING` |
| Returning | `RETURNING expr, ...` | Supported on `INSERT`, `UPDATE`, and `DELETE` |
| Bulk import | `COPY table [(cols)] FROM STDIN [WITH (FORMAT text\|csv, HEADER ...)]` | Atomic client-streamed load; evaluates defaults and sequences |
| Bulk export | `COPY table \| (SELECT ...) TO STDOUT [WITH (FORMAT text\|csv, HEADER ...)]` | Streaming export with bounded memory |

---

## Transactions & Locking

| Feature | Syntax | Notes |
| --- | --- | --- |
| Transaction control | `BEGIN [READ ONLY \| READ WRITE]`, `START TRANSACTION`, `COMMIT`, `ROLLBACK` | Snapshot Isolation (`repeatable read`) default |
| Session read-only | `SET TRANSACTION [READ ONLY \| READ WRITE]`, `SET default_transaction_read_only` | Read-only mode rejects writes and sequence mutations |
| Savepoints | `SAVEPOINT name`, `RELEASE SAVEPOINT name`, `ROLLBACK TO SAVEPOINT name` | Nested savepoints supported |
| Transactional DDL | DDL inside `BEGIN ... COMMIT` / `ROLLBACK` | Interleaved DDL and DML roll back atomically |
| Row locking | `SELECT ... FOR UPDATE \| FOR NO KEY UPDATE \| FOR SHARE \| FOR KEY SHARE [NOWAIT \| SKIP LOCKED]` | Deadlock detection enabled |

---

## RizzDB Extensions

| Feature | Syntax | Purpose |
| --- | --- | --- |
| Per-table storage | `CREATE TABLE ... WITH (storage = 'row' \| 'column')` | Choose row-primary or column-primary storage per table |
| Ordered index | `CREATE [UNIQUE] INDEX ... [USING ORDERED \| BTREE] (col \| (expr) [ASC\|DESC], ...) [WHERE pred]` | Range/prefix lookups, expression keys, partial indexes, and `ORDER BY ... LIMIT` Top-N |
| Bitmap / facet index | `CREATE INDEX ... USING BITMAP (col, num BANDS (...))` or `USING BITMAP (json_col)` | Disjunctive faceted filters over scalar columns, numeric bands, or dynamic JSON paths |
| Full-text search | `CREATE INDEX ... USING FULLTEXT (col1, col2, ...)`, `fts_match('...')`, `MATCH (...) AGAINST ('...')`, `bm25()` | Disk-backed BM25 ranking, exact phrases, typo fallback |
| Maintenance & backup | `CHECKPOINT`, `COMPACT [TABLE] name`, `VERIFY DATABASE`, `BACKUP TO 'name'` | Explicit flush, compaction, online verification (`--allow-maintenance`), and snapshot backup (requires both `--allow-maintenance` and `--backup-root`) |
