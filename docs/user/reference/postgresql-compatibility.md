# PostgreSQL Compatibility

RizzDB is **PostgreSQL wire-compatible for cloud applications and ORMs**, not a drop-in clone of
PostgreSQL's internals. `rizzdb-server` identifies as PostgreSQL 19 (`server_version = "19.0
(RizzDB)"`) and exposes transactional `pg_catalog` and `information_schema` views.

## What Is Compatible

Most standard PostgreSQL application SQL works unchanged (see the [SQL Reference](sql.md) for
complete syntax and RizzDB extensions):

| Area | Supported PostgreSQL Surface |
| --- | --- |
| **Wire & clients** | PostgreSQL v3.0 (`Simple` & `Extended` query, text/binary codecs, `CancelRequest`), `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` over TLS, `COPY FROM STDIN` / `COPY TO STDOUT` (`text` & `csv`), SQL `PREPARE`/`EXECUTE`/`DEALLOCATE` (sharing the session prepared-statement namespace with Extended Query), and pooler commands (`SET`, `SHOW`, `RESET ALL`, `DISCARD ALL`). |
| **Data types** | `SMALLINT`/`INT2`, `INT`/`INTEGER`/`INT4`, `BIGINT`/`INT8`, `REAL`/`FLOAT4`, `DOUBLE PRECISION`/`FLOAT8`, `DECIMAL(p, s)`/`NUMERIC(p, s)` (up to 38 digits), `BOOL`, `TEXT`/`VARCHAR(n)`/`CHAR(n)`, `BYTEA`, `DATE`, `TIME`, `TIMESTAMP`, `TIMESTAMPTZ` (session `TimeZone`), `INTERVAL`, `UUID` (`gen_random_uuid()`), `JSON`/`JSONB`, user-defined `ENUM` types (`CREATE TYPE ... AS ENUM`), and native `T[]` arrays (1D and multi-dimensional, including `my_enum[]`). |
| **Syntax & expressions** | `$1` parameters, `::` casts, `CAST(...)`, dollar-quoted strings (`$$...$$`), `E'...'` escapes, `0x`/`0o`/`0b` & `_` literals, `||`, bitwise integer operators (`&`, `|`, `#`, `~`, `<<`, `>>`), `LIKE`/`ILIKE`, POSIX regex (`~`, `~*`, `regexp_replace`, `regexp_match`, `regexp_matches`), string/format/hash/encoding built-ins (`split_part`, `lpad`/`rpad`, `initcap`, `translate`, `ascii`/`chr`, `format`, `md5`, `encode`/`decode`), `JSONB` operators (`->`, `->>`, `#>`, `#>>`, `@>`, `<@`, `?`, `?|`, `?&`, `||`, `-`, `#-`) and `jsonb_*` functions/aggregates/SRFs, array `@>`/`<@`, `enum_first`/`enum_last`/`enum_range`, row constructors (`ROW(...)` and `(a, b)`) with tuple comparisons (`=`, `<>`, `<`, `<=`, `>`, `>=`, `IS [NOT] NULL`, `IS [NOT] DISTINCT FROM`, `BETWEEN [SYMMETRIC]`, and multi-column `IN` / `NOT IN`), `COALESCE`/`NULLIF`/`GREATEST`/`LEAST`/`CASE`, `EXTRACT`/`DATE_TRUNC`/`AT TIME ZONE`/`to_char`/`to_date`/`to_timestamp`, `array_agg`/`string_agg`/`jsonb_agg`/`jsonb_object_agg` (`ORDER BY`), statistical aggregates (`stddev`/`stddev_samp`/`stddev_pop`/`variance`/`var_samp`/`var_pop`), ordered-set aggregates (`percentile_cont`/`percentile_disc` `WITHIN GROUP`), `unnest`/`generate_series`/`generate_subscripts`/`regexp_matches` (`WITH ORDINALITY`). |
| **DDL & constraints** | `CREATE`/`ALTER`/`DROP TABLE`, `CREATE`/`ALTER`/`DROP TYPE ... AS ENUM`, `PRIMARY KEY` (single/composite, or PK-less tables), `NOT NULL`, `UNIQUE`, `DEFAULT`, `CHECK`, `FOREIGN KEY` (`RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL`/`SET DEFAULT`), `CREATE [OR REPLACE] VIEW`, `CREATE SCHEMA` + `search_path`, `SEQUENCE`/`SERIAL`/`GENERATED ... AS IDENTITY`, `TRUNCATE [TABLE] [ONLY] t1, t2 ... [RESTART\|CONTINUE IDENTITY] [CASCADE\|RESTRICT]`, `COMMENT ON` (`TABLE`, `COLUMN`, `INDEX`, `VIEW`, `SCHEMA`, `TYPE`, `CONSTRAINT`). |
| **Queries & DML** | `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS`/`NATURAL` joins (`ON`/`USING`), `DISTINCT` & `DISTINCT ON (...)`, `GROUP BY`/`HAVING`, `FILTER (WHERE ...)`, `LIMIT`/`OFFSET`, `FETCH FIRST`/`NEXT [n] ROW[S] {ONLY \| WITH TIES}`, window functions (`OVER`, `PARTITION BY`, `ORDER BY`, `ROWS`/`RANGE` frames, `WINDOW`), `WITH [RECURSIVE]` CTEs (on `SELECT`, `UPDATE`, and `DELETE`), `UNION`/`INTERSECT`/`EXCEPT`, correlated and `(VALUES ...)` subqueries, `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE`, `UPDATE ... FROM`, `DELETE ... USING`, aliased `UPDATE`/`DELETE`, multi-column `SET (a, b) = (...)`, `RETURNING`, `EXPLAIN [ANALYZE]`, `ANALYZE [table [(col, ...)]]`. |
| **Transactions & locks** | `BEGIN`/`COMMIT`/`ROLLBACK`, `SAVEPOINT`/`RELEASE`/`ROLLBACK TO`, transactional DDL, and `SELECT ... FOR UPDATE / FOR NO KEY UPDATE / FOR SHARE / FOR KEY SHARE [NOWAIT \| SKIP LOCKED]`. |
| **Introspection** | Transactional `pg_catalog` (including `pg_enum` and `pg_description`) & `information_schema` views, `::regclass`, `to_regclass`, `to_regtype`, `pg_typeof`, `format_type`, `current_schema(s)`, `pg_get_serial_sequence`, `obj_description`, `col_description`, and `psql` meta-commands (`\dt`, `\d`, `\di`, `\dn`, `\copy`). |

**Verified clients & ORMs:** `psql`, `psycopg` 3 (+ `psycopg_pool`), SQLAlchemy 2.x (ORM +
`inspect()`), Node `pg` (`pg.Pool`), Drizzle ORM, Rust `sqlx::PgPool`, and `tokio-postgres`.

## Wire Protocol & Pooler Notes

| Capability | Status | Notes |
| --- | --- | --- |
| PostgreSQL v3.0 wire (`Simple` & `Extended`, binary & text, `CancelRequest`) | Supported | Streams large result sets with bounded memory |
| `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` over TLS | Supported | Default auth method; optional `--require-tls` |
| Connection poolers (`SET`, `SHOW`, `RESET ALL`, `DISCARD ALL`, `PREPARE`/`EXECUTE`/`DEALLOCATE`) | Supported | Pooler-required GUCs accepted; unknown GUCs fail with `0A000` |
| `COPY FROM STDIN` / `COPY TO STDOUT` (`text` & `csv`) | Supported | `COPY BINARY` is unsupported |
| Async pub/sub (`LISTEN` / `NOTIFY`) & PG wire replication | Not supported | Rejected with `0A000` |

## Intentional Behavioral Differences vs. PostgreSQL

| Area | PostgreSQL | RizzDB |
| --- | --- | --- |
| Default isolation | `READ COMMITTED` | **Snapshot Isolation** (`repeatable read`) with First-Committer-Wins (`40001` on concurrent row write conflict unless locked with `FOR UPDATE`). `READ COMMITTED` and `SERIALIZABLE` fail with `0A000`; `READ ONLY` transactions are supported (`25006` on writes). |
| Read-write txn age | Unbounded | Default 15-minute pin limit; older read-write transactions may fail with `40001`. |
| `PRIMARY KEY` updates | Allowed | Immutable; updating a PK column fails with `0A000`. |
| Write assignment casts | Implicitly rounds `1.5 -> INT` or formats `123 -> TEXT` | Strict; rejects implicit lossy or cross-domain write casts with `42804`. |
| `LIMIT` expression | Rounds fractional `LIMIT 1.5` | Requires integer `LIMIT` (`42804` otherwise). |
| `NUMERIC` scale | Per-value dynamic scale; arbitrary digits + `NaN`/`Infinity` | Exact 128-bit up to 38 digits (`22003` past 38); no `NaN`/`Infinity` (`22P02`); static expression scale (`max(s1, s2, 16)` on division, 16 places on bare `::numeric`). |
| `SUM(BIGINT)` / `AVG(INT)` | Returns `NUMERIC` | `SUM(BIGINT)` returns `BIGINT` (`22003` on overflow); `AVG(INT)` and `STDDEV`/`VARIANCE` return `DOUBLE PRECISION` (`AVG(NUMERIC)` stays `NUMERIC`). |
| `FLOAT` signed zero | Preserves `-0` | Normalizes `-0.0` to `0.0`. |
| Mixed `BIGINT = FLOAT8` | Promotes `BIGINT` to `FLOAT8` (lossy above $2^{53}$) | Exact comparison without precision loss. |
| `CHAR(n)` & `VARCHAR(n)` | `CHAR(n)` ignores trailing spaces; `VARCHAR` has OID `1043` | `CHAR(n)` treats padding spaces as significant; both report `text` wire OID (`25`). |
| `JSON` vs. `JSONB` | `JSON` preserves raw text and has no `=` operator | `JSON` and `JSONB` share canonical storage and both support `=`. |
| String collation | OS/ICU locale-dependent | Deterministic UTF-8 byte order (matches PostgreSQL `C` locale). |
| `pg_catalog` column OIDs | Uses internal `name`/`"char"`/`oid` types | Emits core wire OIDs (`text`, `int8`, `int4`, `bool`). |
| `EXPLAIN` output | PostgreSQL text plan format | RizzDB plan format. |

## Unsupported Everyday PostgreSQL Syntax

These constructs return parse or `0A000` (`feature_not_supported`) errors:

- **Joins, subqueries & row expressions:** standalone or nested composite row values
  (`SELECT ROW(1, 2)`).
- **DML & CTEs:** writable CTEs (`WITH ... INSERT/UPDATE/DELETE` inside a CTE body), `MERGE`.
- **Grouping & types:** `ROLLUP`, `CUBE`, `GROUPING SETS`, domain/range/composite types.
- **DDL & indexes:** `CREATE TEMP TABLE`, covering `INCLUDE (...)` index columns.
- **Functions:** `json_populate_record` / `json_to_record`, and SQL/JSON `JSON_TABLE` /
  `JSON_QUERY`.
- **SQL & server features:** `PL/pgSQL`, triggers, `CREATE EXTENSION`, advisory locks,
  `LOCK TABLE`, `VACUUM`, `EXPLAIN` for DML statements.

## `SQLSTATE` Error Codes

Every code below is verified against a live `rizzdb-server`:

| SQLSTATE | Meaning / Trigger |
| --- | --- |
| `08P01` | Wire protocol violation (e.g. malformed `Bind` parameters or format codes) |
| `0A000` | Feature not supported (unsupported syntax, immutable PK update, unsupported GUC/isolation) |
| `21000` | Cardinality violation (scalar subquery returned >1 row; duplicate `ON CONFLICT DO UPDATE` target) |
| `22003` | Numeric value out of range (integer or 38-digit `NUMERIC` overflow) |
| `22007` | Invalid datetime format |
| `22008` | Datetime field overflow |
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
| `25P02` | Current transaction is aborted; commands ignored until `ROLLBACK` |
| `26000` | Invalid SQL statement name (unknown prepared statement in `EXECUTE`, `DEALLOCATE`, `Bind`, or `Describe`) |
| `40001` | Serialization failure (First-Committer-Wins write conflict or expired snapshot pin) |
| `40P01` | Deadlock detected between row locks |
| `42601` | SQL syntax error |
| `42702` | Ambiguous column reference |
| `42704` | Undefined object |
| `42712` | Duplicate table alias |
| `42803` | Grouping error (aggregate in `GROUP BY` or ungrouped column) |
| `42804` | Datatype mismatch (strict write casts, non-integer `LIMIT`, incompatible `UNION` types) |
| `42883` | Undefined operator or function |
| `428C9` | Attempt to insert explicit value into `GENERATED ALWAYS AS IDENTITY` without `OVERRIDING SYSTEM VALUE` |
| `42P01` | Undefined table or relation |
| `42P05` | Duplicate prepared statement name |
| `42P10` | Invalid column reference (e.g. out-of-range `GROUP BY` ordinal) |
| `55000` | Object not in prerequisite state (`currval`/`lastval` before `nextval` in session) |
| `55P03` | Lock not available (`SELECT ... FOR UPDATE NOWAIT` or `lock_timeout`) |
| `57014` | Query canceled (`statement_timeout` or `CancelRequest`) |
