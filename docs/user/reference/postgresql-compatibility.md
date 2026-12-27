# PostgreSQL Compatibility

RizzDB is **PostgreSQL wire-compatible for cloud applications and ORMs**, not a drop-in clone of
PostgreSQL's internals. `rizzdb-server` identifies as PostgreSQL 19 (`server_version = "19.0
(RizzDB)"`) and exposes transactional `pg_catalog` and `information_schema` views.

## What Is Compatible

Most standard PostgreSQL application SQL works unchanged (see the [SQL Reference](sql.md) for
complete syntax and RizzDB extensions):

| Area | Supported PostgreSQL Surface |
| --- | --- |
| **Wire & clients** | PostgreSQL v3.0 (`Simple` & `Extended` query, text/binary codecs, `CancelRequest`), `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` over TLS, `COPY FROM STDIN` / `COPY TO STDOUT` (`text` & `csv`), pooler commands (`SET`, `SHOW`, `RESET ALL`, `DISCARD ALL`, `DEALLOCATE`). |
| **Data types** | `SMALLINT`/`INT2`, `INT`/`INTEGER`/`INT4`, `BIGINT`/`INT8`, `REAL`/`FLOAT4`, `DOUBLE PRECISION`/`FLOAT8`, `DECIMAL(p, s)`/`NUMERIC(p, s)` (up to 38 digits), `BOOL`, `TEXT`/`VARCHAR(n)`/`CHAR(n)`, `BYTEA`, `DATE`, `TIMESTAMP`, `TIMESTAMPTZ` (UTC), `UUID` (`gen_random_uuid()`), `JSON`/`JSONB`, and native `T[]` arrays (1D and multi-dimensional). |
| **Syntax & expressions** | `$1` parameters, `::` casts, `CAST(...)`, dollar-quoted strings (`$$...$$`), `E'...'` escapes, `0x`/`0o`/`0b` & `_` literals, `||`, `LIKE`/`ILIKE`, POSIX regex (`~`, `~*`), `JSON` `->`/`->>`, `IS [NOT] DISTINCT FROM`, `COALESCE`/`NULLIF`/`GREATEST`/`LEAST`/`CASE`, `EXTRACT`/`DATE_TRUNC`, `array_agg`/`string_agg` (`ORDER BY`), `unnest`/`generate_series`/`generate_subscripts`. |
| **DDL & constraints** | `CREATE`/`ALTER`/`DROP TABLE`, `PRIMARY KEY` (single/composite, or PK-less tables), `NOT NULL`, `UNIQUE`, `DEFAULT`, `CHECK`, `FOREIGN KEY` (`RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL`), `CREATE [OR REPLACE] VIEW`, `CREATE SCHEMA` + `search_path`, `SEQUENCE`/`SERIAL`/`GENERATED ... AS IDENTITY`, `TRUNCATE ... RESTART/CONTINUE IDENTITY`. |
| **Queries & DML** | `INNER`/`LEFT`/`RIGHT`/`FULL`/`CROSS`/`NATURAL` joins, `GROUP BY`/`HAVING`, `FILTER (WHERE ...)`, window functions (`OVER`, `PARTITION BY`, `ORDER BY`, `ROWS`/`RANGE` frames, `WINDOW`), `WITH [RECURSIVE]` CTEs, `UNION`/`INTERSECT`/`EXCEPT`, correlated subqueries, `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE`, `RETURNING`, `EXPLAIN [ANALYZE]`. |
| **Transactions & locks** | `BEGIN`/`COMMIT`/`ROLLBACK`, `SAVEPOINT`/`RELEASE`/`ROLLBACK TO`, transactional DDL, and `SELECT ... FOR UPDATE / FOR NO KEY UPDATE / FOR SHARE / FOR KEY SHARE [NOWAIT \| SKIP LOCKED]`. |
| **Introspection** | Transactional `pg_catalog` & `information_schema` views, `::regclass`, `to_regclass`, `to_regtype`, `pg_typeof`, `current_schema(s)`, `pg_get_serial_sequence`, and `psql` meta-commands (`\dt`, `\d`, `\di`, `\dn`, `\copy`). |

**Verified clients & ORMs:** `psql`, `psycopg` 3 (+ `psycopg_pool`), SQLAlchemy 2.x (ORM +
`inspect()`), Node `pg` (`pg.Pool`), Drizzle ORM, Rust `sqlx::PgPool`, and `tokio-postgres`.

## Wire Protocol & Pooler Notes

| Capability | Status | Notes |
| --- | --- | --- |
| PostgreSQL v3.0 wire (`Simple` & `Extended`, binary & text, `CancelRequest`) | Supported | Streams large result sets with bounded memory |
| `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS` over TLS | Supported | Default auth method; optional `--require-tls` |
| Connection poolers (`SET`, `SHOW`, `RESET ALL`, `DISCARD ALL`, `DEALLOCATE`) | Supported | Pooler-required GUCs accepted; unknown GUCs fail with `0A000` |
| `COPY FROM STDIN` / `COPY TO STDOUT` (`text` & `csv`) | Supported | `COPY BINARY` is unsupported |
| Async pub/sub (`LISTEN` / `NOTIFY`) & PG wire replication | Not supported | Rejected with `0A000` |

## Intentional Behavioral Differences vs. PostgreSQL

| Area | PostgreSQL | RizzDB |
| --- | --- | --- |
| Default isolation | `READ COMMITTED` | **Snapshot Isolation** (`repeatable read`) with First-Committer-Wins (`40001` on concurrent row write conflict unless locked with `FOR UPDATE`). `READ COMMITTED`, `SERIALIZABLE`, and `READ ONLY` fail with `0A000`. |
| Read-write txn age | Unbounded | Default 15-minute pin limit; older read-write transactions may fail with `40001`. |
| `TimeZone` | Any IANA timezone | Strictly **UTC**; non-UTC `SET TIME ZONE` or startup `TimeZone` fails with `0A000`. |
| `PRIMARY KEY` updates | Allowed | Immutable; updating a PK column fails with `0A000`. |
| Write assignment casts | Implicitly rounds `1.5 -> INT` or formats `123 -> TEXT` | Strict; rejects implicit lossy or cross-domain write casts with `42804`. |
| `LIMIT` expression | Rounds fractional `LIMIT 1.5` | Requires integer `LIMIT` (`42804` otherwise). |
| `NUMERIC` scale | Per-value dynamic scale; arbitrary digits + `NaN`/`Infinity` | Exact 128-bit up to 38 digits (`22003` past 38); no `NaN`/`Infinity` (`22P02`); static expression scale (`max(s1, s2, 16)` on division, 16 places on bare `::numeric`). |
| `SUM(BIGINT)` / `AVG(INT)` | Returns `NUMERIC` | `SUM(BIGINT)` returns `BIGINT` (`22003` on overflow); `AVG(INT)` returns `DOUBLE PRECISION` (`AVG(NUMERIC)` stays `NUMERIC`). |
| `FLOAT` signed zero | Preserves `-0` | Normalizes `-0.0` to `0.0`. |
| Mixed `BIGINT = FLOAT8` | Promotes `BIGINT` to `FLOAT8` (lossy above $2^{53}$) | Exact comparison without precision loss. |
| `CHAR(n)` & `VARCHAR(n)` | `CHAR(n)` ignores trailing spaces; `VARCHAR` has OID `1043` | `CHAR(n)` treats padding spaces as significant; both report `text` wire OID (`25`). |
| `JSON` vs. `JSONB` | `JSON` preserves raw text and has no `=` operator | `JSON` and `JSONB` share canonical storage and both support `=`. |
| String collation | OS/ICU locale-dependent | Deterministic UTF-8 byte order (matches PostgreSQL `C` locale). |
| `pg_catalog` column OIDs | Uses internal `name`/`"char"`/`oid` types | Emits core wire OIDs (`text`, `int8`, `int4`, `bool`). |
| `EXPLAIN` output | PostgreSQL text plan format | RizzDB plan format. |

## Unsupported Everyday PostgreSQL Syntax

These constructs return parse or `0A000` (`feature_not_supported`) errors:

- **Joins, subqueries & row expressions:** `JOIN ... USING (...)`, correlated `LATERAL (SELECT ...)`,
  column-referencing SRF joins (`FROM t, unnest(t.arr)`), row constructors (`(a, b) > (c, d)`),
  `DISTINCT ON (...)`, `FETCH FIRST ... WITH TIES`.
- **DML & CTEs:** `UPDATE ... FROM`, `DELETE ... USING`, `DELETE FROM tbl [AS] alias`,
  multi-column `SET (a, b) = (...)`, writable CTEs (`WITH ... INSERT/UPDATE/DELETE`), `MERGE`.
- **Grouping & types:** `ROLLUP`, `CUBE`, `GROUPING SETS`, `INTERVAL` (and date/timestamp interval
  arithmetic), `AT TIME ZONE`, `TIME`, `ENUM`, domain/range/composite types.
- **DDL & indexes:** `ALTER TABLE ... RENAME TO`, `ALTER TABLE ... ADD/DROP CONSTRAINT`,
  `ALTER TABLE ... ALTER COLUMN`, `ALTER TABLE ADD COLUMN ... SERIAL/IDENTITY`,
  `CREATE TABLE ... AS SELECT`, `CREATE TEMP TABLE`, partial indexes (`WHERE ...`), expression
  indexes, `TRUNCATE ... CASCADE`, `ON DELETE/UPDATE SET DEFAULT`, `COMMENT ON`.
- **JSON & functions:** `JSONB` operators beyond `->`/`->>` (`#>`, `#>>`, `@>`, `<@`, `?`, `?|`,
  `?&`, `||`, `-`, `#-`) and `jsonb_*` functions (`jsonb_typeof`, `jsonb_array_length`,
  `jsonb_array_elements`, `jsonb_each`, `jsonb_object_keys`, `jsonb_set`, `jsonb_agg`, `to_jsonb`),
  `split_part`, `to_char`, `to_date`, `to_timestamp`, `format`, `regexp_replace`, `regexp_match`,
  `lpad`/`rpad`, `percentile_cont`/`percentile_disc` (`WITHIN GROUP`), bitwise operators.
- **SQL & server features:** SQL `PREPARE`/`EXECUTE` (protocol-level Extended Query is supported),
  `PL/pgSQL`, triggers, `CREATE EXTENSION`, advisory locks, `LOCK TABLE`, `VACUUM`, `EXPLAIN` for
  DML statements.

## `SQLSTATE` Error Codes

Every code below is verified against a live `rizzdb-server`:

| SQLSTATE | Meaning / Trigger |
| --- | --- |
| `08P01` | Wire protocol violation (e.g. malformed `Bind` parameters or format codes) |
| `0A000` | Feature not supported (unsupported syntax, non-UTC timezone, immutable PK update, unsupported GUC/isolation) |
| `21000` | Cardinality violation (scalar subquery returned >1 row; duplicate `ON CONFLICT DO UPDATE` target) |
| `22003` | Numeric value out of range (integer or 38-digit `NUMERIC` overflow) |
| `22007` | Invalid datetime format |
| `22008` | Datetime field overflow |
| `2201B` | Invalid regular expression |
| `2201E` | Invalid argument for logarithm (`LN`) |
| `2201F` | Invalid argument for power (`POWER` / `SQRT`) |
| `22023` | Invalid parameter value (e.g. `generate_series` step `0`) |
| `22P02` | Invalid text representation (malformed number, UUID, JSON, or boolean literal) |
| `23001` | Foreign key `RESTRICT` violation |
| `23502` | `NOT NULL` constraint violation |
| `23503` | Foreign key violation (`NO ACTION` or missing parent) |
| `25P02` | Current transaction is aborted; commands ignored until `ROLLBACK` |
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
