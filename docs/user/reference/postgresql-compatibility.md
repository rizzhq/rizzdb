# PostgreSQL Compatibility

RizzDB implements the PostgreSQL v3.0 wire protocol (`server_version = "19.0 (RizzDB)"`) for cloud
applications, ORMs, schema migrations, and mixed OLTP, analytics, and search workloads — rather than
replicating PostgreSQL's heap and buffer-pool internals. See the [SQL Reference](sql.md) for full
SQL syntax and RizzDB extensions, and [PostgreSQL Clients & ORMs](../guides/postgresql-clients.md)
for connection examples.

**Quick navigation:** [Ecosystem & Clients](#ecosystem--clients) ·
[Core SQL Compatibility](#core-sql-compatibility) ·
[Behavioral Differences & Porting Guide](#behavioral-differences--porting-guide) ·
[System Tables & Introspection](#system-tables--introspection) ·
[SQLSTATE Error Codes](#sqlstate-error-codes)

---

## Ecosystem & Clients

### Wire Protocol & Session Capabilities

| Capability | Status | Notes |
| --- | --- | --- |
| PostgreSQL v3.0 wire (`Simple` & `Extended` query, text & binary codecs, `CancelRequest`) | Supported | Streams large result sets with bounded memory |
| Authentication & TLS (`SCRAM-SHA-256`, `SCRAM-SHA-256-PLUS`) | Supported | Optional `--require-tls`; see [Operating rizzdb-server](../guides/operating.md) |
| Bulk `COPY FROM STDIN` / `COPY TO STDOUT` (`text` & `csv`) | Supported | `COPY BINARY`, `COPY ... PROGRAM`, and server-side file paths are Unsupported (`0A000`) |
| SQL prepared statements (`PREPARE`, `EXECUTE`, `DEALLOCATE [ALL]`) | Supported | Shares per-connection namespace and memory budget with Extended Query (`26000` / `42P05`) |
| Pooler & session parameters (`SET`, `SHOW`, `RESET [ALL]`, `DISCARD ALL`) | Supported | Supports `TimeZone`, `search_path`, `application_name`, `statement_timeout`, `lock_timeout`, `default_transaction_read_only`, `transaction_read_only`, `default_table_access_method` (read-only `'heap'` via `SHOW`/`current_setting`/`pg_settings`), `client_encoding` (`UTF8`), `DateStyle`, `IntervalStyle`, `extra_float_digits`, `client_min_messages`, `bytea_output`, `standard_conforming_strings` (`on`); unsupported `SET` fails with `0A000`, unknown `SHOW` with `42704` |
| Async pub/sub (`LISTEN` / `NOTIFY` / `UNLISTEN`) | Unsupported | Rejected with `0A000` |
| Wire replication & two-phase commit (`PREPARE TRANSACTION`) | Unsupported | Rejected with `0A000` |

### Verified Drivers, ORMs & Tools

| Ecosystem | Client / Tool | Verified Version | Verified Capabilities |
| --- | --- | --- | --- |
| CLI | `psql` | `19.x` | `\dt`, `\d`, `\di`, `\dn`, `\copy` (`text`/`csv`), `SAVEPOINT`, transactions |
| Python | `psycopg` + `psycopg_pool` | `3.3` (`>= 3.2`) | TLS (`verify-full`), `SCRAM-SHA-256`, Extended Query, binary/text codecs, `copy()`, `TypeInfo`, pool reset (`RESET ALL` / `DISCARD ALL`) |
| Python ORM & Migrations | SQLAlchemy + Alembic | `2.1` / `1.20` | Declarative ORM, `inspect()` reflection (tables, FKs, views, enums, partial/expression indexes, comments), `ON CONFLICT`, `RETURNING`, nested `SAVEPOINT`s, autogenerate & upgrade/downgrade migrations |
| Go | `pgx/v5` | `v5.7` | Extended binary & simple text codecs (`INTERVAL`, `TIME`, `TIMESTAMPTZ` non-UTC, `JSONB`, `ENUM`, arrays), `LoadType` `pg_type` introspection, prepared cache, `pgxpool`, `BEGIN READ ONLY`, `PgConn().CopyFrom` (`text`/`csv`) |
| TypeScript / Node.js | `pg` (`pg.Pool`) + Drizzle ORM | `8.x` / `0.x` | Parameterized queries, joins, upserts, `RETURNING`, nested `SAVEPOINT`s, foreign keys, `NUMERIC`/`DATE`/`JSON`, catalog introspection |
| Rust | `sqlx` (`PgPool`) & `tokio-postgres` | `0.8` / `0.7` | Binary Extended Query, TLS + auth, streaming `fetch()`, `LIMIT`/`OFFSET` params, `ON CONFLICT`, `RETURNING`, `SAVEPOINT`s |

### PostgreSQL Extensions & Built-in Equivalents

`CREATE EXTENSION` and native PostgreSQL C (`.so`) extensions are unsupported (`0A000`) because
RizzDB does not expose PostgreSQL's heap, buffer-pool, or SPI C ABI. Instead, common search,
faceted filtering, JSON, and analytical capabilities are built directly into the transactional
engine on one MVCC snapshot:

| PostgreSQL Extension Use Case | RizzDB Built-in Equivalent | Notes |
| --- | --- | --- |
| Full-text search (`pg_trgm`, BM25 extensions) | `CREATE INDEX ... USING FULLTEXT (...)`, `fts_match()`, `bm25()` | Transactional BM25 ranking, phrases, and typo fallback; see [Search, Facets & JSON](../guides/search-and-facets.md) |
| Faceted / multi-attribute filtering (`roaringbitmap`, `GIN` multi-filter) | `CREATE INDEX ... USING BITMAP (col, num BANDS (...))` & `USING BITMAP (json_col)` | MVCC-consistent facet counts and disjunctive filters |
| Columnar analytics (`pg_duckdb`, columnar extensions) | `CREATE TABLE ... WITH (storage = 'column')` | Per-table columnar storage on the same snapshot with zero CDC sync lag; see [Concepts & Fit](../concepts.md) |
| UUID & basic hashing (`uuid-ossp`, `pgcrypto` basics) | Native `UUID` + `gen_random_uuid()`, `md5()`, `encode()`/`decode()` | Built-in functions; no extension install required |
| JSONB path selectivity | `ANALYZE` path-level `JSONB` statistics + `USING BITMAP (json_col)` | Cost-based join ordering and access-path selection over nested JSON keys |

---

## Core SQL Compatibility

Status legend: **Supported** (matches PostgreSQL semantics, subject to documented behavioral
differences below) · **Partial** (core subset supported; limitations noted) · **Unsupported**
(rejected with parse or `0A000` error).

### Data Types

| Feature | Status | Notes / Alternative |
| --- | --- | --- |
| Integers (`SMALLINT`/`INT2`, `INTEGER`/`INT4`, `BIGINT`/`INT8`) | Supported | Checked arithmetic (`22003` on overflow), bitwise `&`, `\|`, `#`, `~`, `<<`, `>>`, radix (`0x`/`0o`/`0b`) and `_` literals |
| Floating point (`REAL`/`FLOAT4`, `DOUBLE PRECISION`/`FLOAT8`) | Supported | IEEE 754; `-0.0` normalized to `0.0` |
| Exact decimals (`NUMERIC(p, s)` / `DECIMAL(p, s)`) | Partial | Exact 128-bit up to 38 digits (`22003` beyond); no `NaN`/`Infinity` (`22P02`); static division scale `max(s1, s2, 16)` |
| Text & binary (`TEXT`, `VARCHAR(n)`, `CHAR(n)`, `BYTEA`) | Partial | `CHAR(n)` treats trailing spaces as significant; `CHAR(n)` and `VARCHAR(n)` report `text` wire OID (`25`) |
| `BOOLEAN` & `UUID` | Supported | Native 16-byte `UUID` with `gen_random_uuid()` |
| Temporal (`DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ`, `INTERVAL`) | Supported | Full IANA `TimeZone` (DST-aware `TIMESTAMPTZ + INTERVAL`), `AT TIME ZONE`, `date_bin`, `make_date`, `generate_series` |
| `JSON` & `JSONB` | Supported | Canonical binary JSON representation; full operators (`->`, `->>`, `#>`, `#>>`, `@>`, `<@`, `?`, `?\|`, `?&`, `\|\|`, `-`, `#-`) and `jsonb_*` functions, aggregates, and SRFs |
| User-defined `ENUM` (`CREATE`/`ALTER`/`DROP TYPE ... AS ENUM`) | Supported | `ADD VALUE [BEFORE\|AFTER]`, `RENAME VALUE/TO`, definition-order sorting, `enum[]`, `enum_first`/`enum_last`/`enum_range` |
| Native arrays (`T[]`, 1D and multi-dimensional) | Supported | Indexing, slices, `@>`/`<@`, `unnest`, `array_agg`, `generate_subscripts`, including `enum[]` |
| Composite, domain, range, `TIMETZ`, geometric, network, `TSVECTOR` | Unsupported | Use `JSONB`, `CHECK` constraints, `TIMESTAMPTZ`, or `USING FULLTEXT` |

### Queries, Joins & Expressions

| Feature | Status | Notes / Alternative |
| --- | --- | --- |
| Joins (`INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `NATURAL`, `ON`, `USING`) | Supported | Hash, index nested-loop, and merge/sort-backed plans |
| `LATERAL` derived tables & correlated SRFs (`WITH ORDINALITY`) | Supported | `INNER`/`CROSS`/`LEFT` (`RIGHT`/`FULL` lateral refs rejected `42P10`; `LATERAL <base_table>` rejected `42601`) |
| Row constructors (`ROW(...)`, `(a, b)`) & tuple comparisons | Partial | `=`, `<>`, `<`/`<=`/`>`/`>=` (NULL short-circuiting), `IS [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `BETWEEN`, multi-col `IN`/`NOT IN`; standalone `SELECT ROW(1, 2)` and nested `ROW(ROW(...))` Unsupported (`0A000`) |
| `DISTINCT` & `DISTINCT ON (...)` | Supported | Enforces PostgreSQL `ORDER BY` prefix rule (`42P10`) |
| `LIMIT`/`OFFSET` & `FETCH FIRST`/`NEXT [n] ROW[S] {ONLY \| WITH TIES}` | Supported | Requires integer `LIMIT` (`42804`); `WITH TIES` requires `ORDER BY` (`42601`) |
| `WITH [RECURSIVE]` CTEs | Partial | Supported on `SELECT`, `UPDATE`, and `DELETE`; writable CTEs (`WITH ... INSERT/UPDATE/DELETE` inside CTE) Unsupported |
| Subqueries & `(VALUES ...)` | Supported | Correlated & uncorrelated scalar, `EXISTS`, `IN`/`NOT IN`, `= ANY`/`<> ALL`, derived tables |
| Set operations (`UNION`, `INTERSECT`, `EXCEPT` `[ALL]`) | Supported | Strict type compatibility (`42804`) |
| Aggregates & window functions | Partial | `FILTER (WHERE ...)`, `OVER`/`WINDOW` (`ROWS`/`RANGE`/`GROUPS`), `array_agg`/`string_agg`/`jsonb_agg`/`jsonb_object_agg`, `stddev*`/`var*`, `percentile_cont`/`percentile_disc` `WITHIN GROUP`; `GROUPING SETS`/`ROLLUP`/`CUBE` Unsupported |
| Operators & built-in functions | Supported | `$1` params, `::`/`CAST`, `$$...$$`, `E'...'`, `LIKE`/`ILIKE`, POSIX regex (`~`, `~*`, `regexp_replace`, `regexp_match[es]`), `split_part`, `lpad`/`rpad`, `initcap`, `translate`, `ascii`/`chr`, `format`, `md5`, `encode`/`decode`, `to_char`, `to_date`, `to_timestamp` |
| SQL/JSON (`JSON_TABLE`, `JSON_QUERY`, `json_populate_record`) | Unsupported | Use `jsonb_array_elements` / `jsonb_each` with `LATERAL` |

### DML (Writes & Upserts)

| Feature | Status | Notes / Alternative |
| --- | --- | --- |
| `INSERT` (single, multi-row, `INSERT ... SELECT`, `DEFAULT VALUES`) | Supported | Strict write assignment casts (`42804`) |
| `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE` | Supported | Supports PK, `UNIQUE`, and partial/expression unique index arbiters (`WHERE` predicate); duplicate row in one command fails with `21000` |
| `UPDATE` (`FROM`, table aliases, multi-column `SET (a, b) = (...)`) | Partial | PostgreSQL first-match-wins join update semantics; mutating `PRIMARY KEY` columns is Unsupported (`0A000`) |
| `DELETE` (table aliases, `DELETE ... USING`) | Supported | Respects `FOREIGN KEY` actions |
| `RETURNING` | Supported | Works on `INSERT`, `UPDATE`, and `DELETE` (including multi-table `FROM`/`USING`) |
| `MERGE` | Unsupported | Use `INSERT ... ON CONFLICT DO UPDATE` or transactional `UPDATE`/`DELETE`/`INSERT` |
| Auto-updatable views | Unsupported | Write directly to underlying base tables |

### DDL, Constraints & Indexes

| Feature | Status | Notes / Alternative |
| --- | --- | --- |
| `CREATE TABLE`, `CREATE TABLE ... AS SELECT [WITH [NO] DATA]`, `DROP TABLE` | Supported | Single/composite `PRIMARY KEY` or keyless tables; optional `WITH (storage = 'column')` |
| `ALTER TABLE` | Supported | `ADD`/`DROP`/`RENAME COLUMN`, `RENAME TO`, `ALTER COLUMN` `SET/DROP NOT NULL`/`DEFAULT`/`TYPE [USING]`, `ADD`/`DROP`/`RENAME`/`VALIDATE CONSTRAINT` (`NOT VALID`), `ADD COLUMN ... SERIAL/IDENTITY` |
| `TRUNCATE` | Supported | Multi-table `TRUNCATE [TABLE] [ONLY] t1, t2 ... [RESTART\|CONTINUE IDENTITY] [CASCADE\|RESTRICT]` (`RESTRICT` on referenced table returns `0A000`) |
| Constraints (`PRIMARY KEY`, `UNIQUE`, `NOT NULL`, `DEFAULT`, `CHECK`, `FOREIGN KEY`) | Partial | Named constraints and all five FK actions (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL`, `SET DEFAULT`); `DEFERRABLE` and `EXCLUDE` Unsupported |
| Ordered, partial & expression indexes | Partial | `CREATE [UNIQUE] INDEX ... (col \| (expr) [ASC\|DESC]) [WHERE pred]`, `DROP INDEX [IF EXISTS] [schema.]name`; immutability enforced (`42P17`); covering `INCLUDE (...)` Unsupported |
| Schemas, views, sequences & identity columns | Supported | `CREATE`/`DROP SCHEMA`, `search_path`, `CREATE [OR REPLACE] VIEW`, `SEQUENCE`, `SERIAL`, `GENERATED {ALWAYS \| BY DEFAULT} AS IDENTITY` |
| `COMMENT ON` | Supported | Transactional comments on `TABLE`, `COLUMN` (tables & views), `INDEX`, `VIEW`, `SCHEMA`, `TYPE`, `CONSTRAINT` |
| `CREATE TEMP TABLE`, `INHERITS`, `PARTITION BY`, `MATERIALIZED VIEW` | Unsupported | Use regular tables/views or application-scoped schemas |
| `EXPLAIN [ANALYZE]` & `ANALYZE [table [(col, ...)]]` | Partial | `EXPLAIN` emits RizzDB's native plan format; `EXPLAIN` for DML is Unsupported |

### Transactions, Concurrency & Server Features

| Feature | Status | Notes / Alternative |
| --- | --- | --- |
| `BEGIN`/`COMMIT`/`ROLLBACK`, `SAVEPOINT`/`RELEASE`/`ROLLBACK TO`, transactional DDL | Supported | Full MVCC atomicity including DDL rollback |
| Isolation levels & `READ ONLY` transactions | Partial | Snapshot Isolation (`repeatable read`) default; `BEGIN READ ONLY` / `SET TRANSACTION READ ONLY` (`25006` on writes & sequence mutations); `READ COMMITTED` and `SERIALIZABLE` fail with `0A000` |
| Row locks (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`) | Supported | Supports `NOWAIT` (`55P03`) and `SKIP LOCKED`; deadlock detection emits `40P01` |
| `PL/pgSQL`, triggers, rules, SQL cursors, advisory locks, `LOCK TABLE`, `VACUUM` | Unsupported | Implement procedural logic in application code; storage compaction is automatic |

---

## Behavioral Differences & Porting Guide

### Isolation, Locking & Transaction Lifetimes

| Topic | PostgreSQL | RizzDB |
| --- | --- | --- |
| Default isolation | `READ COMMITTED` | **Snapshot Isolation** (`repeatable read`) with First-Committer-Wins (`40001` on concurrent write conflict) |
| Unsupported isolation levels | `READ COMMITTED`, `SERIALIZABLE` supported | Rejected with `0A000` |
| Read-write transaction age | Unbounded | Default 15-minute pin limit; older read-write transactions may fail with `40001` |

**Porting tips:**
- Lock hot rows with `SELECT ... FOR UPDATE` or add a retry loop on `SQLSTATE 40001`:

```sql
-- Serialize concurrent updates to the same account under Snapshot Isolation:
BEGIN;
SELECT balance FROM accounts WHERE id = $1 FOR UPDATE;
UPDATE accounts SET balance = balance - $2 WHERE id = $1;
COMMIT;
```

- Run long analytical queries in `BEGIN READ ONLY` so they never hold a read-write pin.

### Types, Casts & Numeric Semantics

| Topic | PostgreSQL | RizzDB |
| --- | --- | --- |
| Write assignment casts | Implicitly rounds `1.5 -> INT` or formats `123 -> TEXT` | Strict; rejects implicit lossy or cross-domain write casts with `42804` |
| `LIMIT` expression | Rounds fractional `LIMIT 1.5` | Requires integer `LIMIT` (`42804` otherwise) |
| `NUMERIC` scale & precision | Dynamic per-value scale; arbitrary digits + `NaN`/`Infinity` | Exact 128-bit up to 38 digits (`22003` past 38); no `NaN`/`Infinity` (`22P02`); static division scale `max(s1, s2, 16)` and scale 16 on bare `::numeric` |
| `SUM(BIGINT)` / `AVG(INT)` / `EXTRACT` | Returns `NUMERIC` | `SUM(BIGINT)` returns `BIGINT` (`22003` on overflow); `AVG(INT)`, `STDDEV`, `VARIANCE`, and `EXTRACT` return `DOUBLE PRECISION` (`AVG(NUMERIC)` stays `NUMERIC`) |
| `FLOAT` signed zero & `BIGINT = FLOAT8` | Preserves `-0`; promotes `BIGINT` to `FLOAT8` (lossy above $2^{53}$) | Normalizes `-0.0` to `0.0`; compares `BIGINT = FLOAT8` exactly without precision loss |

**Porting tips:**

```sql
-- Explicit cast on lossy writes and explicit scale on NUMERIC division:
INSERT INTO items (qty) VALUES (ROUND(1.5)::INT);
SELECT (1.00 / 3)::NUMERIC(10, 4);

-- Cast to NUMERIC when summing large BIGINT columns that may exceed 64-bit signed range:
SELECT SUM(amount_cents::NUMERIC) FROM ledger;
```

### Strings, Collation & JSON

| Topic | PostgreSQL | RizzDB |
| --- | --- | --- |
| String collation | OS/ICU locale-dependent | Deterministic UTF-8 byte order (matches PostgreSQL `C` locale) |
| `CHAR(n)` & `VARCHAR(n)` | `CHAR(n)` ignores trailing spaces; `VARCHAR` has OID `1043` | `CHAR(n)` treats trailing spaces as significant; both report `text` wire OID (`25`) |
| `JSON` vs. `JSONB` | `JSON` preserves raw text and lacks `=` | `JSON` and `JSONB` share canonical storage (sorted keys, last duplicate key wins, exact decimal numbers) and both support `=` |

### Schema, Primary Keys, Drivers & Session Parameters

| Topic | PostgreSQL | RizzDB |
| --- | --- | --- |
| `PRIMARY KEY` updates | Allowed in place | Immutable (`0A000`) |
| Session GUCs | Hundreds of server parameters | Explicit allowlist (`0A000` on unsupported `SET` such as `SET work_mem = '64MB'`, `42704` on unknown `SHOW`) |
| Bulk `COPY` format | `text`, `csv`, and `binary` | `text` and `csv` (`COPY BINARY` returns `0A000`) |
| `EXPLAIN` output | PostgreSQL text plan format | RizzDB native plan format |

**Porting tips:**
- **Updating a primary key:** delete and re-insert inside one transaction:

```sql
BEGIN;
DELETE FROM items WHERE id = 1;
INSERT INTO items (id, label) VALUES (2, 'moved');
COMMIT;
```

- **Alembic migrations:** configure `version_table_pk=False` in `env.py` so Alembic's `alembic_version`
  table is keyless and updates `version_num` without mutating a primary key:

```python
context.configure(connection=connection, target_metadata=target_metadata, version_table_pk=False)
```

- **Go `pgx/v5` bulk load:** use `conn.PgConn().CopyFrom(ctx, reader, "COPY tbl FROM STDIN WITH (FORMAT csv)")`
  instead of `conn.CopyFrom(...)` (which sends PostgreSQL binary `COPY` format).

---

## System Tables & Introspection

Virtual `pg_catalog` and `information_schema` views reflect the active MVCC snapshot transactionally
and emit core wire OIDs (`text`, `int8`, `int4`, `bool`, arrays) rather than PostgreSQL-internal
`name`/`"char"`/`oid` types while preserving ORM reflection values.

### `pg_catalog` & `information_schema` Coverage

| Schema | View / Table | Coverage | Notes |
| --- | --- | --- | --- |
| `pg_catalog` | `pg_namespace`, `pg_class`, `pg_attribute` | Live snapshot | Schemas, tables, views, indexes, sequences, columns (`attidentity`, `atthasdef`, `attisdropped`) |
| `pg_catalog` | `pg_type`, `pg_enum` | Live snapshot | Built-in types, arrays, and dynamic user-defined `ENUM` types & sort order |
| `pg_catalog` | `pg_index`, `pg_indexes` | Live snapshot | Primary & secondary indexes including expression/partial metadata (`indkey`, `indoption`, `indexprs`, `indpred`) |
| `pg_catalog` | `pg_constraint`, `pg_attrdef` | Live snapshot | PK, `UNIQUE`, `CHECK`, `FOREIGN KEY` (`convalidated`, `'d'` for `SET DEFAULT`), and column defaults; excludes partial/expression indexes |
| `pg_catalog` | `pg_description` | Live snapshot | Transactional `COMMENT ON` entries (`classoid` + `objsubid`) for tables, columns, indexes, views, schemas, types, and constraints |
| `pg_catalog` | `pg_tables`, `pg_views`, `pg_sequences`, `pg_sequence`, `pg_settings` | Live snapshot | High-level relation, sequence, and active session setting views (`TimeZone`, `transaction_read_only`, `default_table_access_method`) |
| `pg_catalog` | `pg_am`, `pg_collation`, `pg_tablespace`, `pg_roles` (`pg_authid`), `pg_user`, `pg_database` | Static metadata | Server defaults (`heap`/`btree`, `UTF8`, `C.UTF-8`, `rizzdb` database/role) |
| `pg_catalog` | `pg_inherits`, `pg_rules`, `pg_trigger`, `pg_matviews`, `pg_policy`, `pg_statistic_ext`, `pg_publication`, `pg_publication_rel`, `pg_publication_namespace`, `pg_opclass` | Empty stub | Present with PostgreSQL-compatible column schemas so ORM/tool reflection queries succeed cleanly |
| `information_schema` | `schemata`, `tables`, `columns`, `table_constraints`, `key_column_usage`, `referential_constraints`, `check_constraints`, `views` | Live snapshot | Standard ANSI/PostgreSQL metadata views over live objects |

### Introspection, Session & Sequence Functions

| Category | Supported Functions |
| --- | --- |
| Catalog & definitions | `::regclass`, `::regtype`, `to_regclass`, `to_regnamespace`, `to_regtype`, `pg_typeof`, `format_type`, `pg_get_expr`, `pg_get_constraintdef`, `pg_get_indexdef`, `pg_get_viewdef`, `pg_get_serial_sequence`, `pg_table_is_visible`, `pg_partition_ancestors`, `obj_description`, `col_description` |
| Session & server | `version`, `current_database`, `current_schema`, `current_schemas`, `current_setting`, `pg_backend_pid` |
| Sequences & enums | `nextval`, `currval`, `lastval`, `setval`, `enum_first`, `enum_last`, `enum_range` |

---

## `SQLSTATE` Error Codes

Every code below is verified against a live `rizzdb-server`:

| SQLSTATE | Meaning / Trigger |
| --- | --- |
| `08P01` | Wire protocol violation (e.g. malformed `Bind` parameters or format codes) |
| `0A000` | Feature not supported (unsupported syntax, immutable PK update, unsupported GUC/isolation, `COPY BINARY`) |
| `21000` | Cardinality violation (scalar subquery returned >1 row; duplicate `ON CONFLICT DO UPDATE` target) |
| `22003` | Numeric value out of range (integer or 38-digit `NUMERIC` overflow) |
| `22007` | Invalid datetime format |
| `22008` | Datetime field overflow |
| `22012` | Division by zero |
| `2201B` | Invalid regular expression |
| `2201E` | Invalid argument for logarithm (`LN`) |
| `2201F` | Invalid argument for power (`POWER` / `SQRT`) |
| `2201W` | Invalid row count in `LIMIT` / `FETCH` clause (negative count or `NULL` with `WITH TIES`) |
| `2201X` | Invalid row count in `OFFSET` clause (negative offset) |
| `22023` | Invalid parameter value (e.g. unrecognized `TimeZone`, `generate_series` step `0`) |
| `22P02` | Invalid text representation (malformed number, UUID, JSON, or boolean literal) |
| `23001` | Foreign key `RESTRICT` violation |
| `23502` | `NOT NULL` constraint violation |
| `23503` | Foreign key violation (`NO ACTION` or missing parent) |
| `23505` | Unique or primary key constraint violation |
| `23514` | `CHECK` constraint violation |
| `25006` | Read-only SQL transaction (write or sequence mutation inside `BEGIN READ ONLY`) |
| `25P02` | Current transaction is aborted; commands ignored until `ROLLBACK` |
| `26000` | Invalid SQL statement name (unknown prepared statement in `EXECUTE`, `DEALLOCATE`, `Bind`, or `Describe`) |
| `2BP01` | Dependent objects still exist (`DROP ... RESTRICT` or column in use) |
| `40001` | Serialization failure (First-Committer-Wins write conflict or expired snapshot pin) |
| `40P01` | Deadlock detected between row locks |
| `42601` | SQL syntax error |
| `42702` | Ambiguous column reference |
| `42703` | Undefined column |
| `42704` | Undefined object |
| `42712` | Duplicate table alias |
| `42803` | Grouping error (aggregate in `GROUP BY` or ungrouped column) |
| `42804` | Datatype mismatch (strict write casts, non-integer `LIMIT`, incompatible `UNION` types) |
| `42883` | Undefined operator or function |
| `428C9` | Attempt to insert explicit value into `GENERATED ALWAYS AS IDENTITY` without `OVERRIDING SYSTEM VALUE` |
| `42P01` | Undefined table or relation |
| `42P05` | Duplicate prepared statement name |
| `42P10` | Invalid column reference (e.g. out-of-range `GROUP BY` ordinal or `DISTINCT ON` prefix mismatch) |
| `42P17` | Invalid object definition (non-immutable function or expression in partial/expression index) |
| `55000` | Object not in prerequisite state (`currval`/`lastval` before `nextval` in session) |
| `55P03` | Lock not available (`SELECT ... FOR UPDATE NOWAIT` or `lock_timeout`) |
| `57014` | Query canceled (`statement_timeout` or `CancelRequest`) |
