# PostgreSQL Compatibility & RizzDB SQL Matrix

RizzDB follows a layered architecture ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)):

- **Layer 0 (Engine core):** PostgreSQL-agnostic MVCC, row/column LSM storage, and indexes.
- **Layer 1 (RizzDB SQL):** One coherent SQL dialect using PostgreSQL conventions (`$1`, `::`,
  `->`/`->>`, `ILIKE`, `ON CONFLICT`, `RETURNING`, `COPY`) plus non-conflicting RizzDB-native
  HTAP and Search extensions.
- **Layer 2 (PostgreSQL adapter):** Default `pgwire` v3.0 protocol (`rizzdb-server`), virtual
  `pg_catalog` / `information_schema` overlay ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)),
  and pooler session commands.

RizzDB is **PostgreSQL-compatible for cloud applications and ORMs, not a PostgreSQL clone.** This
matrix tracks what is supported today, what is planned, and what is intentionally out of scope.

---

## 1. Wire Protocol, Poolers & Drivers

| Capability | Status | Notes |
| --- | --- | --- |
| PostgreSQL v3.0 wire (`Simple` & `Extended` Query, `Parse`/`Bind`/`Describe`/`Execute`/`Sync`, binary & text formats, `CancelRequest`) | **Supported** | Default protocol in `rizzdb-server` |
| Streaming `DataRow` framing (bounded memory) | **Supported** | Streams large result sets without full-result RAM buffering |
| `SCRAM-SHA-256` auth (default) + TLS (`rustls`, optional `require_tls`) | **Supported** | [ADR-0055](adr/0055-server-scram-sha-256-auth-and-safe-default.md) |
| Connection pooler commands (`SET`, `SHOW`, `RESET ALL`, `DISCARD ALL`, `DEALLOCATE`) | **Supported** | Verified with `sqlx::PgPool`, `psycopg_pool`, SQLAlchemy `QueuePool`, `pg.Pool`; unsupported `SET` GUCs are session-level no-ops where required by poolers |
| Async pub/sub (`LISTEN`, `UNLISTEN`, `NOTIFY`) | **Non-goal** | Rejected with `0A000` (`Unsupported`); not implemented in `rizzdb-server` |
| `COPY ... FROM STDIN` (`text` & `csv`) | **Supported** | Verified with `psycopg` v3 `copy()` and `psql \copy` (`6.3–6.4×` faster than 500-row `INSERT` batches); evaluates per-row volatile/sequence defaults |
| `COPY ... TO STDOUT` (`text` & `csv`, table & `COPY (SELECT ...)`) | **Supported** | Streams 64 KiB `CopyData` frames with bounded memory ([ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)); `COPY BINARY` is a non-goal |
| Logical / physical PG replication protocol | **Non-goal** | RizzDB uses an internal binary WAL replication protocol ([MS-0025](milestones/0025-production-durability-ha-and-replication.md), [ISS-0021](issues/0021-primary-follower-replication.md)) |
| Columnar wire / single-RTT Search+Facets API | **Future option** | Additive protocols (e.g., Arrow Flight SQL or HTTP Search API) alongside `pgwire` ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)) |

## 2. Data Types & Expressions

| Capability | Status | Notes |
| --- | --- | --- |
| `SMALLINT`/`INT2`, `INT`/`INTEGER`/`INT4`, `BIGINT`/`INT8`, `REAL`/`FLOAT4`, `DOUBLE PRECISION`/`FLOAT8`, `BOOL` (full PG input literals `'t'/'f'/'y'/'yes'/'n'/'no'/'on'/'off'/'of'/'1'/'0'`), `TEXT`/`VARCHAR(n)`/`CHAR(n)`, `BYTEA`, `DATE`, `TIMESTAMP`, `TIMESTAMPTZ`, `UUID`, `JSON`/`JSONB` | **Supported** | Native `Int16`/`Int32`/`Int64`/`Float32`/`Float64`/`Uuid` (16-byte `PhysicalType::I128`)/`TimestampTz` (UTC-only; non-UTC `SET TIME ZONE` or startup `TimeZone` fails with `0A000`) storage, expression typing, width-preserving arithmetic, and wire OIDs (`21`/`23`/`20`/`700`/`701`/`2950`/`1184`); `gen_random_uuid()`, `pg_typeof`; untyped string literals coerce in comparisons; exact `22003`/`22007`/`22008`/`22P02` SQLSTATEs; `Float -> Int` rounds half-to-even ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)) |
| Exact 128-bit `DECIMAL(p, s)` / `NUMERIC(p, s)` (`+`, `-`, `*`, `/`, `%`, mixed-scale coercion, `AVG(numeric)`, decimal `generate_series`, scientific notation text input) | **Supported** | Up to 38 digits (`1 ≤ p ≤ 38`, `0 ≤ s ≤ p`); one decimal scale per expression: division keeps `max(s1, s2, 16)` fractional digits (`1.00 / 3` is `0.3333333333333333`; PostgreSQL's per-value `select_div_scale` gives 20) and `AVG(numeric(p, s))` the same scale within the input's integer digits; bare `::numeric` of text, floats or JSON has 16 places, half-away-from-zero scale rounding on `INSERT`/`UPDATE`/`COPY`/`DEFAULT`/`CAST`, lossless predicates, exact `NUMERIC` return from `AVG(numeric)`; typed `CASE`/`COALESCE` branches without a common type fail when bound; values exceeding 38 digits raise `22003` ([ADR-0010](adr/0010-p0-data-types.md), [ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `SEQUENCE` (`CREATE`/`ALTER`/`DROP SEQUENCE`), `SERIAL`/`BIGSERIAL`/`SMALLSERIAL`, `GENERATED {ALWAYS \| BY DEFAULT} AS IDENTITY` (`OVERRIDING {SYSTEM \| USER} VALUE`), `nextval`/`currval`/`lastval`/`setval`, `INSERT ... DEFAULT VALUES`, `TRUNCATE ... RESTART/CONTINUE IDENTITY` | **Supported** | Persistent non-transactional sequence state (survives `ROLLBACK` and restart) with per-session `currval`/`lastval` (`55000` before `nextval`, cleared by `DISCARD SEQUENCES`/`DISCARD ALL`) and `428C9` enforcement on `GENERATED ALWAYS` ([ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)) |
| `::` casts, `CAST(...)`, typed literals (`BOOL`/`TEXT`/`DATE`/`TIMESTAMP`/`TIMESTAMPTZ`/`UUID`/`NUMERIC`/`JSON '...'`), dollar-quoted string literals (`$$...$$`, `$tag$...$tag$`), PG 16+ radix literals (`0x`/`0o`/`0b`), `_` digit separators, `E'...'` escape strings, `\|\|`, `%`, `ILIKE`, `LIKE` (default `\` escape & `ESCAPE`), POSIX regex (`~`, `!~`, `~*`, `!~*`, lazy quantifiers, `2201B`), `IS [NOT] TRUE/FALSE/UNKNOWN`, `IS [NOT] DISTINCT FROM`, `COALESCE`, `NULLIF`, `GREATEST`, `LEAST`, `CASE`, `TRIM(... FROM ...)`, `SUBSTRING(... FROM ... FOR ...)`, `CHARACTER_LENGTH`, `OCTET_LENGTH`, `STRPOS`, `LEFT`, `RIGHT`, `REVERSE`, `REPLACE`, `REPEAT`, `CONCAT`/`CONCAT_WS`, `SQRT`/`POWER`/`EXP`/`LN` (`2201E`/`2201F`), `EXTRACT`, `DATE_TRUNC`, `NOW`/`CURRENT_DATE`, `gen_random_uuid`, `pg_typeof` | **Supported** | Live differential-tested against pinned PostgreSQL 19 (`tests/pg_regress/*.sql`) |
| JSON operators (`->`, `->>`, negative array indexing, `json_extract`, `json_build_object` / `jsonb_build_object`, dot paths in `SELECT`/`WHERE`/`UPDATE SET`/`RETURNING`) | **Supported** | Prefer PG `->`/`->>` over 3-part dot paths (`schema.table.col` takes precedence when matching an in-scope relation) |
| Native SQL `ARRAY` types (`T[]`), `ARRAY[...]` / `ARRAY(SELECT ...)`, `ANY`/`ALL`, `array_agg(... ORDER BY ...)`, `string_agg(... ORDER BY ...)`, standalone `unnest(...)` / `generate_subscripts(...)` / `generate_series(...)` table functions | **Supported** | 1D native array columns and expressions with text/binary `pgwire` codecs across all scalar element types including `UUID[]` and `TIMESTAMPTZ[]` ([ADR-0095](adr/0095-native-sql-arrays-ordered-set-aggregates-and-set.md), [ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)); correlated `LATERAL (SELECT ...)` subqueries and column-referencing SRF joins (`FROM t, unnest(t.arr)`) are unsupported |
| `INTERVAL`, `ENUM`, composite/range/domain types | **Planned / Backlog** | Tracked in post-v1 backlog ([ISS-0023](issues/0023-extension-framework-isolation.md)) |

### Unsupported Everyday PostgreSQL Syntax

To avoid surprises when porting existing PostgreSQL applications, the following everyday PostgreSQL
constructs are **not** currently supported and return parse or `0A000` (`feature_not_supported`)
errors:

- **Joins & subqueries:** `JOIN ... USING (...)`, correlated `LATERAL (SELECT ...)` subqueries,
  correlated column-referencing SRF joins (`FROM t, unnest(t.col)`).
- **DML & CTEs:** `UPDATE ... FROM ...`, `DELETE ... USING ...`, updating `PRIMARY KEY` columns,
  writable CTEs (`WITH ... INSERT/UPDATE/DELETE`).
- **Grouping & types:** `ROLLUP`, `CUBE`, `GROUPING SETS`, `INTERVAL`, `ENUM` / domain / range /
  composite types, non-UTC `TimeZone` (`SET TIME ZONE` or startup `TimeZone` other than UTC fails
  with `0A000`).
- **DDL & indexes:** `ALTER TABLE ... RENAME TO`, `ALTER TABLE ... ADD CONSTRAINT`,
  `ALTER TABLE ... ALTER COLUMN`, expression indexes, partial indexes (`WHERE ...`).
- **SQL-level prepared statements & string helpers:** SQL `PREPARE` / `EXECUTE` (protocol-level
  Extended Query `Parse`/`Bind`/`Execute` is supported), `split_part`, `to_char`, `format`,
  `regexp_replace`.

## 3. DDL, Constraints & Transactions

| Capability | Status | Notes |
| --- | --- | --- |
| `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE ADD/DROP/RENAME COLUMN`, `CREATE [OR REPLACE] VIEW` / `DROP VIEW`, `CREATE SCHEMA` / `DROP SCHEMA [RESTRICT \| CASCADE]`, `CREATE`/`ALTER`/`DROP SEQUENCE`, `IF [NOT] EXISTS` | **Supported** | Persisted via WAL/manifest with explicit single/composite `PRIMARY KEY`, `ALTER TABLE ... ADD COLUMN ... NOT NULL` on empty tables (`23502` on non-empty), tables without `PRIMARY KEY` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)), persisted views ([ADR-0093](adr/0093-persisted-sql-views-set-operations-and-recursive.md)), and user namespaces + `search_path` ([ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)) |
| `NOT NULL`, `PRIMARY KEY`, `UNIQUE`, column `DEFAULT`, `CHECK` | **Supported** | Persisted in catalog ([ADR-0056](adr/0056-catalog-persistence-for-sql-defaults-and-check.md)); `CREATE TABLE (... UNIQUE ...)` builds empty indexes synchronously |
| `FOREIGN KEY` (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL` on `DELETE`/`UPDATE`, composite `MATCH SIMPLE`) | **Supported** | Enforced atomically under MVCC (including concurrent parent `UNIQUE`-`UPDATE` vs child `COPY`); live PG 19 & `pg_isolation`-verified |
| `BEGIN` / `COMMIT` / `ROLLBACK`, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` (including quoted case-sensitive names) | **Supported** | Snapshot Isolation with first-committer-wins (embedded and pgwire); multi-statement Simple Query batches and Extended Query pipelines run atomically in an implicit transaction up to end-of-query / `Sync`. Read-write transactions have a default **15-minute snapshot age limit** (`PinPolicy::read_write_limit`), after which GC may reclaim their pin and fail the transaction with `SnapshotTooOld`. |
| Transactional DDL inside explicit `BEGIN ... COMMIT` | **Supported** | Staged catalog overlay with atomic single-frame WAL commit across embedded `Connection` and `pgwire` ([ADR-0060](adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)); supports interleaved DDL + DML, `ROLLBACK`, and `ROLLBACK TO SAVEPOINT`, with FCW conflict detection (`40001`). `CHECKPOINT` and `COMPACT` remain disallowed inside transaction blocks |
| Tables without `PRIMARY KEY` | **Supported** | Optional `Tree::Keys` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)); zero PK-tree overhead, multiset semantics with `RowId`-level MVCC |
| `SELECT ... FOR UPDATE / FOR NO KEY UPDATE / FOR SHARE / FOR KEY SHARE [NOWAIT \| SKIP LOCKED]` | **Supported** | Row locks with waiting, `lock_timeout` / `NOWAIT` (`55P03`), deadlock detection (`40P01`), and Snapshot Isolation conflict detection (`40001`, [ADR-0082](adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)) |
| Advisory locks, `LOCK TABLE` | **Non-goal** | Engine uses optimistic MVCC Snapshot Isolation with row locks only |
| `READ COMMITTED` / `SERIALIZABLE` (SSI) isolation modes | **Non-goal / Backlog** | Engine runs Snapshot Isolation (first-committer-wins; `G0`, `G1a`, `G1b`, `G1c`, `OTV`, `PMP`, `P4`, `G-single`, `G-SIa`, `G-SIb` prevented; `G2-item`/`G2` documented SI boundary until post-v1 SSI [ISS-0023](issues/0023-extension-framework-isolation.md)) |
| `PL/pgSQL`, stored procedures, SQL triggers, `CREATE EXTENSION` (`.so`), `INHERITS`, `VACUUM`, `ctid`, immutable PK `UPDATE` ([ADR-0005](adr/0005-snapshot-isolation-first-committer-wins.md)) | **Non-goal** | Conflicts with safe-Rust LSM/column core |

## 4. Queries, DML & Introspection

| Capability | Status | Notes |
| --- | --- | --- |
| `SELECT`, `INNER` (incl. expression-key hash joins and correlated `ON` subqueries) / `LEFT` / `RIGHT` / `FULL` / `CROSS` / `NATURAL` joins, `GROUP BY`, `HAVING`, `FILTER (WHERE ...)`, `ORDER BY` (`NULLS FIRST/LAST`), `DISTINCT`, parameterized/expression `LIMIT`/`OFFSET`, `WITH [RECURSIVE]` CTEs, standalone `FROM (VALUES ...)` | **Supported** | Vectorized execution with ordered/bitmap/FTS pushdown, Grace hash-join spill, and memory/timeout-bounded `WITH RECURSIVE` ([ADR-0093](adr/0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0095](adr/0095-native-sql-arrays-ordered-set-aggregates-and-set.md)) |
| Window functions (`OVER`, `PARTITION BY`, `ORDER BY`, `ROWS`/`RANGE` frames, named `WINDOW`, `ROW_NUMBER`/`RANK`/`DENSE_RANK`/`LAG`/`LEAD`/`FIRST_VALUE`/`LAST_VALUE`/`NTH_VALUE`, windowed aggregates) | **Supported** | Memory- and timeout-bounded partition evaluation ([ADR-0094](adr/0094-sql-window-functions-and-aggregate-filter.md)) |
| `INSERT ... VALUES` (arbitrary expressions, subqueries, `DEFAULT VALUES`), `INSERT ... SELECT`, `UPDATE` (incl. `SET` subqueries & JSON dot paths), `DELETE` | **Supported** | DQE-verified against PostgreSQL 19 |
| `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE` (`EXCLUDED.*`, `WHERE`, subqueries, `21000`) & `RETURNING` (incl. correlated subqueries & 3-part `schema.table.col`) on `INSERT`/`UPDATE`/`DELETE` | **Supported** | Embedded and pgwire |
| `UNION [ALL]`, `INTERSECT [ALL]`, `EXCEPT [ALL]` (incl. parenthesized branch `ORDER BY`/`LIMIT`/`OFFSET`), persisted `VIEW`s, scalar/`IN`/correlated & uncorrelated `EXISTS` subqueries (`SELECT`/`WHERE`/`HAVING`), derived tables | **Supported** | Verified differentially against live PostgreSQL 19 across `row` and `column` storage ([ADR-0093](adr/0093-persisted-sql-views-set-operations-and-recursive.md)) |
| Virtual `pg_catalog` (incl. `pg_views`, `pg_sequences`, `pg_sequence`) & `information_schema` (incl. `views`) overlay, `::regclass`, `to_regtype`, `to_regclass`, `pg_get_serial_sequence`, `pg_table_is_visible`, `current_schema`, `current_schemas`, `pg_typeof`, `psql \dt`/`\dn`/`\di`/`\d` | **Supported** | Snapshot-derived, zero storage overhead ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0093](adr/0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)) |
| Multiple user schemas (`CREATE SCHEMA` / `DROP SCHEMA` + `SET search_path`) | **Supported** | Persistent namespaces with session `search_path`, schema-qualified DDL/DML/queries, and 3-part `schema.table.col` resolution ([ADR-0096](adr/0096-native-uuid-and-timestamptz-copy-to-stdout.md)) |

## 5. RizzDB-Native SQL Extensions (Layer 1)

These extensions use standard SQL/PG-compatible syntax slots so they coexist seamlessly with
PostgreSQL ORMs on the same database:

| Extension | Syntax | Purpose |
| --- | --- | --- |
| Per-table storage layout | `CREATE TABLE ... WITH (storage = 'column' \| 'row')` | Choose authoritative column-primary or row-primary LSM per table ([ADR-0035](adr/0035-resident-projections-retired.md)) |
| Ordered indexes | `CREATE [UNIQUE] INDEX ... USING ORDERED (col ASC\|DESC, ...)` | Range/equality scans and `ORDER BY ... LIMIT` Top-N pushdown |
| Bitmap / facet indexes | `CREATE INDEX ... USING BITMAP (col, num BANDS (...))` or `CREATE INDEX ... USING BITMAP (json_col)` | Disjunctive roaring-bitmap faceted filtering over scalar columns, numeric bands, or a JSON/JSONB column (indexing all flattened scalar paths) |
| Full-text search | `CREATE INDEX ... USING FULLTEXT (text_col, json_col)`, `fts_match('...')`, `MATCH (...) AGAINST (...)`, `bm25()` | Disk-backed Block-Max WAND search + BM25 ranking ([ADR-0052](adr/0052-sql-full-text-search-predicates-and-bm25-ranking.md)) |
| Online maintenance & backup | `CHECKPOINT`, `COMPACT [TABLE] <table_name>`, `VERIFY DATABASE`, `BACKUP TO '...'` | Explicit durability/compaction/verification/online backup (gated on pgwire by `--allow-maintenance` / `--backup-root`, [ADR-0054](adr/0054-sql-checkpoint-and-compact-maintenance.md)) |

## 6. Verified ORM, Client, Live PostgreSQL 19 & PCI Rubric

- **Wire identity:** `rizzdb-server` advertises `server_version = "19.0 (RizzDB)"` /
  `server_version_num = 190000` (`VERSION()` = `"PostgreSQL 19.0 (RizzDB)"`) with PG 19
  `pg_catalog` reflection columns (`pg_constraint.conenforced`/`conperiod`,
  `pg_publication_rel.prexcept`, `pg_publication.puballsequences`) and PG 19 SQL-standard
  `FOREIGN KEY` SQLSTATEs (`23001` on `RESTRICT`, `23503` on `NO ACTION` and missing parent).
- **ORM & client harness ([`scripts/verify-orm-compat.py`](../scripts/verify-orm-compat.py) `--require-all`, nightly job `orm-compat`):**
  unmodified upstream `sqlalchemy.testing.suite` (50 classes, 416 passed), SQLAlchemy 2.x ORM +
  `inspect()` (12/12 unskipped, including `get_pk_constraint`, `get_unique_constraints`,
  `get_indexes`), Drizzle ORM 0.45, Rust `sqlx::PgPool`, `psql 19`, and `psycopg 3.3` +
  `psycopg_pool`.
- **Live PostgreSQL 19 differential, fuzzing & isolation harness ([`scripts/verify-pg-compat.py`](../scripts/verify-pg-compat.py) `--expect-pg-major 19`, nightly job `pg-compat`):**
  launches an isolated pinned PostgreSQL 19 instance alongside `rizzdb-server` (built with
  `--features type-oracle` in nightly CI, checking strict Python types and wire OIDs) and enforces
  0 failures across **42** adapted `tests/pg_regress/*.sql` files (including `int2`/`int4`/`float4`,
  `scoping`, `views`, `window`, `arrays`, `uuid_timestamptz`, `sequences`, `schemas`, and Tiny
  TPC-H) in `row` & `column`, SQLancer TLP + NoREC + DQE + 3-table
  `JOIN`/`HAVING`/`DISTINCT` 4-way oracles, schema-aware `SQLsmith` AST fuzzer, the
  `negative-diff` error/coercion/DDL-dependency/parser-keyword differential generator, complete
  Kleppmann Hermitage SI suite + multi-threaded Elle black-box SI cycle checker (including
  `DELETE`, `COPY`, and `SIGKILL`+restart) + **10** adapted `tests/pg_isolation/*.spec` concurrent
  specs, and `pgwire` binary / `25P02` / `SQLSTATE` / independent-reader parity.
- **In-tree `sqllogictest` external corpora ([`crates/rizzdb-query/tests/slt/`](../crates/rizzdb-query/tests/slt/)):** includes
  PostgreSQL-dialect SQLite `sqllogictest` (`onlyif`/`skipif postgresql`, `valuesort`,
  `hash-threshold`), Apache DataFusion `pg_compat`, and DuckDB SQLancer/Rigger minimized
  regressions across `Reference`, `Lsm`, and `Column` storage.
- **PostgreSQL Compatibility Index (PCI) Self-Assessment Rubric ([`scripts/pg_pci_scorecard.py`](../scripts/pg_pci_scorecard.py)):**
  a hand-scored **self-assessment rubric** (not an automated PostgreSQL regression pass rate)
  currently scoring **87.1%** across 12 curated feature categories (`50` full, `8` partial, `4`
  unsupported / planned / non-goal out of 62 evaluated items), synced with the machine-checked
  `@skip[non-goal:* | planned:ISS-XXXX]` manifest across the adapted `pg_regress` files and
  `pg_isolation` specs.

---

## 7. Behavioural Difference Catalogue (Supported Features vs. PostgreSQL 19)

Every behavioural difference audited in **supported** features against live PostgreSQL 19.0
([`scripts/verify-pg-compat.py`](../scripts/verify-pg-compat.py) `--expect-pg-major 19` + targeted differential probes). Each entry
carries an explicit `keep` (intentional choice for RizzDB, backed by an ADR) or `close` (resolved
in [MS-0034](milestones/0034-postgresql-compatibility-review-document-every.md) or linked backlog issue) decision and a pinning automated test.

### 7.1 Types & Literals

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-01` | `SELECT s, i, b, f4, f8 FROM t`; `SELECT i + 2147483647` | Native OIDs `21`/`23`/`20`/`700`/`701`; `int4` overflow fails `22003` | Matches PG 19: native `Int16`/`Int32`/`Int64`/`Float32`/`Float64` OIDs & width-preserving checked arithmetic | None (closed) | `close` ([ISS-hn93](issues/hn93-type-integer-expressions-and-aggregates-by-the.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`tests/pg_regress/int2.sql`](../tests/pg_regress/int2.sql), [`int4.sql`](../tests/pg_regress/int4.sql), [`float4.sql`](../tests/pg_regress/float4.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-02` | `SELECT id FROM t WHERE id = '1'`; `DATE '2026-01-01' = '2026-01-01'`; `TRUE = 'true'` | Untyped string literal takes peer type; invalid text fails `22P02` | Matches PG 19: bind-time untyped literal coercion across comparisons, `IN`, `BETWEEN`, `ANY`/`ALL`, `NULLIF`, `CASE` (strict `::text` stays rejected) | None (closed) | `close` ([ISS-g946](issues/g946-untyped-string-literals-take-the-other-operand-s.md), [ADR-0062](adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)); [`tests/pg_regress/expressions.sql`](../tests/pg_regress/expressions.sql) |
| `DIFF-03` | `SELECT 1.00 / 3, 100000.00 / 3`; `SELECT AVG(d) FROM t` (`NUMERIC(10, 2)`) | Per-value `select_div_scale`: 20 digits / 12 digits | Static scale `max(s1, s2, 16)`: 16 fractional digits (`AVG` narrows to `38 - (p - s)`) | Trailing fractional digit count differs on `NUMERIC` division and `AVG(NUMERIC)` | `keep` — single static column scale avoids per-value dynamic scaling ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-04` | `SELECT '1.5'::numeric, '1.50'::numeric`; `SELECT 'NaN'::numeric` | Natural scale `1.5`, `1.50`; arbitrary precision + `NaN`/`Infinity` | Fixed scale 16 (`1.5000000000000000`); max 38 digits, no `NaN`/`Infinity` (`22P02`/`22003`) | Text formatting of bare `::numeric` carries 16 fractional digits; >38-digit decimals error | `keep` — fixed-width 128-bit exact decimal storage without heap varlen numeric ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-05` | `SELECT (-0.0::float8)::text` | `'-0'` | `'0'` (`-0.0` canonicalized to `0.0`) | Signed zero normalized on float output and `::text` | `keep` — canonical zero keeps equality, hashing, index keys, and text output consistent ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs), [`ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-06` | `SELECT 'a'::char(4) = 'a'::char(2), length('xy'::char(4))` | `true`, `2` (`bpchar` OID `1042` ignores trailing spaces) | `false`, `4` (`char(n)` pads on write, stored/compared as `text` OID `25`) | `CHAR(n)` comparisons and `length()` treat padding spaces as significant | `keep` — avoids a second string type whose equality ignores trailing whitespace ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-07` | `SELECT j::text, j = jb FROM t` (`j JSON` with `'{"b":1, "a":2, "a":3}'`) | `json` preserves raw text/duplicates; `json = json` fails `42883` | `json` and `jsonb` share canonical storage (`{"a":3,"b":1}`) and support `=` | `json` canonicalizes key order/duplicates and supports `=` directly | `keep` — one canonical binary/parsed JSON representation avoids repeated raw-text parsing ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-08` | `SELECT ARRAY(SELECT id FROM t ORDER BY id)` | Typed `int4[]` (OID `1007`), decoded as `[1, 2]` | Matches PG 19: returns typed `DataType::Array(Int32)` (OID `1007`) and supports native SQL `ARRAY` columns, text/binary wire codecs, `array_agg`/`string_agg` `ORDER BY`, and `unnest`/`generate_subscripts` | None (closed) | `close` ([ISS-bkqg](issues/bkqg-postgresql-array-agg-order-by-and-unnest.md), [ADR-0095](adr/0095-native-sql-arrays-ordered-set-aggregates-and-set.md)); [`tests/pg_regress/arrays.sql`](../tests/pg_regress/arrays.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs), [`ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-09` | `SELECT * FROM generate_series(1.5, 3)` | Returns `NUMERIC` rows `1.5`, `2.5` (step `0` fails `22023`) | Matches PG 19: returns `Decimal` rows `1.5`, `2.5`; step `0` fails `22023` | None (closed) | `close` ([ISS-y4y6](issues/y4y6-closeout-audit-dialect-and-protocol-gaps-json.md)); [`tests/pg_regress/numeric.sql`](../tests/pg_regress/numeric.sql), [`crates/rizzdb-exec/src/tests.rs`](../crates/rizzdb-exec/src/tests.rs) |
| `DIFF-10` | `SELECT 0x10, 0o77, 0b1010, 1_000_000, E'a\nb'` | `16`, `63`, `10`, `1000000`, `'a\nb'`; invalid radix/junk fails `42601` | Matches PG 19: radix literals, `_` separators, trailing-junk rejection, `E'...'` escape strings | None (closed) | `close` ([ISS-208r](issues/208r-decide-keep-or-close-for-each-catalogued.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`tests/pg_regress/expressions.sql`](../tests/pg_regress/expressions.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |

### 7.2 Expression & Aggregate Result Types, Naming & Planning (`EXPLAIN`)

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-11` | `SELECT SUM(b) FROM t` (`b BIGINT`, total > `i64::MAX`) | Returns `NUMERIC` (OID `1700`), succeeds past `i64::MAX` | Returns `int8` (OID `20`), accumulated in `i128` with checked `22003` past `i64::MAX` | `SUM(BIGINT)` stays fixed-width `int8` instead of `numeric` | `keep` — uniform fixed-width `int8` contract for all integer `SUM` with fast `i128` accumulation ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-12` | `SELECT AVG(i) FROM t` (`i INT` or `BIGINT`) | Returns `NUMERIC` (OID `1700`, `150.0000000000000000`) | Returns `float8` (OID `701`, `150`) | `AVG` of integer columns returns IEEE-754 `float8` (`AVG(NUMERIC)` remains exact `NUMERIC`) | `keep` — avoids slow arbitrary-scale numeric division for integer averages ([ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-13` | `SELECT id, CASE WHEN id = 1 THEN 10 ELSE id END FROM t ORDER BY id` | `CASE` column named `id`; `ORDER BY id` fails `42702` | Matches PG 19: `FigureColname` names `CASE` `id`; `ORDER BY id` fails `42702` | None (closed) | `close` ([ISS-cajm](issues/cajm-case-output-column-takes-its-name-from-the.md)); [`tests/pg_regress/scoping.sql`](../tests/pg_regress/scoping.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-14` | `SELECT 1, SUM(i), COUNT(*), COALESCE(1, 2), CURRENT_DATABASE()` | Column names `?column?`, `sum`, `count`, `coalesce`, `current_database` | Matches PG 19: unified PG `FigureColname` across `DESCRIBE` and execution | None (closed) | `close` ([ISS-cajm](issues/cajm-case-output-column-takes-its-name-from-the.md)); [`crates/rizzdb-query/tests/fast/sql/scope_table.rs`](../crates/rizzdb-query/tests/fast/sql/scope_table.rs) |
| `DIFF-15` | `SELECT * FROM a, a`; `SELECT * FROM a NATURAL JOIN b`; correlated `JOIN ON` subquery | Duplicate `FROM` fails `42712`; duplicate right `NATURAL` fails `42702`; `NATURAL *` common cols first; correlated `JOIN ON` succeeds | Matches PG 19 (`JOIN ... USING` remains an explicit non-goal in [`tests/pg_regress/join.sql`](../tests/pg_regress/join.sql)) | None (closed) | `close` ([ISS-tvpm](issues/tvpm-reject-duplicate-natural-join-columns-and-from.md)); [`tests/pg_regress/scoping.sql`](../tests/pg_regress/scoping.sql), [`crates/rizzdb-query/tests/fast/sql/scope_table.rs`](../crates/rizzdb-query/tests/fast/sql/scope_table.rs) |
| `DIFF-16` | `SELECT id FROM t ORDER BY id LIMIT 1.5` | Succeeds (rounds `1.5` to `2`) | Fails `42804`: `LIMIT expression must evaluate to Int64` | Fractional `LIMIT` expressions rejected | `keep` — requires explicit integer `LIMIT` rather than silently rounding fractional counts ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs), [`ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-17` | `SELECT a, COUNT(*) FROM t GROUP BY 5` / `GROUP BY 0` | Fails `42P10` (`GROUP BY position ... is not in select list`) | Matches PG 19: fails `42P10` (and `42803` for aggregate ordinals) | None (closed) | `close` ([ISS-07x4](issues/07x4-group-by-ordinal-positions-group-by-1-are.md)); [`tests/pg_regress/select_having.sql`](../tests/pg_regress/select_having.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-18` | `INSERT INTO t VALUES (1, (SELECT ...))`; `UPDATE t SET z = (SELECT ...)`; `... RETURNING (SELECT ...)` | Succeeds against pre-statement snapshot (`21000` on >1 row) | Matches PG 19 across `VALUES`, `UPDATE SET`, `ON CONFLICT DO UPDATE`, and `RETURNING` | None (closed) | `close` ([ISS-vper](issues/vper-accept-postgresql-assignment-casts-subqueries-in.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`tests/pg_regress/insert.sql`](../tests/pg_regress/insert.sql), [`update.sql`](../tests/pg_regress/update.sql), [`returning.sql`](../tests/pg_regress/returning.sql), [`ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-19` | `EXPLAIN SELECT a.name, SUM(b.y) FROM a JOIN b ON b.id = a.id GROUP BY a.name` | PG plan format with `Group Key: a.name` and `SUM(b.y)` | RizzDB plan format (intentional per [ADR-0086](adr/0086-explain-text-of-the-new-engine-s-plans.md)) with accurate column labels `group=[name] aggs=[SUM(y)]` | RizzDB plan format is engine-specific; column labels and scalar/expr `EXPLAIN` coverage are accurate | `close` ([ISS-33jz](issues/33jz-plain-explain-rejects-scalar-function-where-and.md), [ISS-8dq7](issues/8dq7-explain-labels-aggregate-columns-over-a-join.md)); [`crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-20` | `SELECT a.id, b.id FROM a JOIN b ON a.x = b.x + 10` | Hash join | Matches PG 19: vectorized hash join (including Grace hash-join spill) over expression equi-join keys | None (closed) | `close` ([ISS-y4y6](issues/y4y6-closeout-audit-dialect-and-protocol-gaps-json.md)); [`tests/pg_regress/join.sql`](../tests/pg_regress/join.sql), [`crates/rizzdb-exec/src/tests.rs`](../crates/rizzdb-exec/src/tests.rs), [`spill.rs`](../crates/rizzdb-query/tests/fast/sql/spill.rs) |

### 7.3 NULL & Comparison Semantics

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-21` | `SELECT 9007199254740993 = 9007199254740992.0::float8` | `true` (promotes `int8` to `float8`, losing precision above $2^{53}$) | `false` (exact `Int64`/`Float64` comparison via `sql_cmp_mixed`) | Strictly more accurate above $2^{53}$; differs only if expecting PG's lossy float8 promotion | `keep` — avoids silent precision loss in mixed integer/float predicates ([ADR-0062](adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-22` | `SELECT 'a' < 'B', 'A' < 'a'` (non-`C` locale DB) | Locale-dependent collation ordering | Always deterministic UTF-8 byte order (matches PG `C` locale) | Non-`C` OS/ICU collations are unsupported | `keep` — deterministic cross-host ordering immune to OS/libc collation upgrades ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-23` | `SELECT id = 'abc'::text FROM t`; `SELECT 1 UNION SELECT 'x'::text` | Fails `42883` / `42804` / `42P10` / `42702` / `42712` / `42803` | Matches PG 19: operator, datatype, column-ref, ambiguity, duplicate-alias, and grouping errors map to standard SQLSTATEs | None (closed) | `close` ([ISS-208r](issues/208r-decide-keep-or-close-for-each-catalogued.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`tests/pg_regress/expressions.sql`](../tests/pg_regress/expressions.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |

### 7.4 Casts & Assignment Casts

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-24` | `INSERT INTO t_int VALUES (1, 1.5)`; `INSERT INTO t_txt VALUES (1, 123)` | Succeeds (assignment cast rounds `1.5 -> 2`, formats `123 -> '123'`) | Fails `42804` (`type mismatch`) | `INSERT`/`UPDATE` rejects implicit lossy numeric-to-int and int-to-text casts; explicit cast required | `keep` — prevents silent rounding and implicit cross-domain stringification on writes ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs), [`ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-25` | `SELECT '_t_a'::regclass`; Describe `SELECT $1::regclass` | OID `2205` (`regclass`), text `'_t_a'`; param OID `2205` | `::regclass` evaluates relation OID (`Int64`, `42P01` if missing) with consistent `Describe` parameter inference (`text`) and execution | Drivers expecting PG `regclass` name formatting receive numeric OID; `Describe` and execution agree | `close` ([ISS-yryk](issues/yryk-infer-parameter-types-in-coalesce-greatest.md)); [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../crates/rizzdb-server/tests/suite/pgwire_extended.rs) |
| `DIFF-26` | `SELECT 'abcdef'::varchar(3)` | Value `'abc'`, OID `1043` (`varchar`) | Value `'abc'`, OID `25` (`text`) | Wire OID is `text` (`25`) instead of `varchar` (`1043`); truncation & write length checks match | `keep` — `VARCHAR(n)` is a length-bounded `Text` column without a duplicate wire type ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |

### 7.5 DDL & Constraints

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-27` | `UPDATE t SET id = 99 WHERE id = 1` (`id` is `PRIMARY KEY`) | Succeeds (deletes + reinserts row) | Fails `0A000` (primary keys are immutable) | Applications cannot mutate PK columns in place | `keep` — LSM primary-key tree identity and secondary index row pointers rely on immutable PKs ([ADR-0005](adr/0005-snapshot-isolation-first-committer-wins.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-28` | `ALTER TABLE empty_t ADD COLUMN nn INT NOT NULL`; same on non-empty table | Succeeds on empty table; fails `23502` on non-empty table | Matches PG 19: succeeds on empty table (with FCW concurrent-insert check), fails `23502` on non-empty table | None (closed) | `close` ([ISS-208r](issues/208r-decide-keep-or-close-for-each-catalogued.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`tests/pg_regress/constraints.sql`](../tests/pg_regress/constraints.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-29` | `UPDATE k SET a = j.a::int WHERE id = 1` (`j JSON`) | `42P01` (PG has no JSON dot path) | Succeeds consistently across `SELECT`, `WHERE`, `UPDATE SET`, `ON CONFLICT`, `RETURNING`, and `CHECK` | None (closed within Layer-1 JSON dot-path dialect) | `close` ([ISS-y4y6](issues/y4y6-closeout-audit-dialect-and-protocol-gaps-json.md)); [`crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`](../crates/rizzdb-query/tests/fast/sql/ddl_dml.rs) |
| `DIFF-30` | `SELECT pg_typeof(i) FROM t` | Returns `regtype` (`'integer'`) | Matches PG 19: returns PostgreSQL `format_type` names (`smallint`, `integer`, `bigint`, `real`, `double precision`, etc.) and strictly evaluates argument | None (closed) | `close` ([ISS-hn93](issues/hn93-type-integer-expressions-and-aggregates-by-the.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`tests/pg_regress/int2.sql`](../tests/pg_regress/int2.sql), [`int4.sql`](../tests/pg_regress/int4.sql), [`float4.sql`](../tests/pg_regress/float4.sql), [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |

### 7.6 Transactions, Isolation & Session GUCs

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-31` | `SHOW transaction_isolation`; `BEGIN ISOLATION LEVEL READ COMMITTED` / `SERIALIZABLE`; `BEGIN READ ONLY` | Defaults to `read committed`; supports `READ COMMITTED`, `REPEATABLE READ`, `SERIALIZABLE`, `READ ONLY` | Defaults to `repeatable read` (Snapshot Isolation); rejects other isolation levels & `READ ONLY` with `0A000` (startup/`SET` enforcement tracked in [ISS-dgmp](issues/dgmp-reject-unsupported-isolation-levels-and-read.md), [MS-0024](milestones/0024-production-hosted-server-ops-and-decoupled-cloud.md)) | Clients explicitly requesting `READ COMMITTED`, `SERIALIZABLE`, or `READ ONLY` get `0A000`; `G2-item`/`G2` write skew is the documented SI boundary | `keep` — single Snapshot Isolation engine without `READ COMMITTED` EvalPlanQual complexity ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md), [ISS-dgmp](issues/dgmp-reject-unsupported-isolation-levels-and-read.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-32` | `SET work_mem = '64MB'`; `SET totally_nonexistent_guc = '1'` | Accepts valid PG GUCs; fails unknown GUCs with `42704` | Pooler allowlist accepted as no-ops; all other GUCs fail with `0A000` | Valid PG tuning GUCs outside the allowlist and bogus GUCs fail with `0A000` | `keep` — avoids carrying PostgreSQL's 350+ GUC registry while keeping poolers working ([ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-33` | Two concurrent `UPDATE`s on the same row | PG `READ COMMITTED` serializes via tuple lock + EvalPlanQual retry | Snapshot Isolation raises `40001` (first-committer-wins) on concurrent write conflict unless locked with `SELECT ... FOR UPDATE` | Apps migrating from PG `READ COMMITTED` must retry `40001` or lock with `FOR UPDATE` | `keep` — Snapshot Isolation first-committer-wins prevents lost updates (`P4`) cleanly ([ADR-0005](adr/0005-snapshot-isolation-first-committer-wins.md), [ADR-0082](adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |

### 7.7 Catalog Introspection (`pg_catalog` / `information_schema`)

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-34` | `SELECT attname, atttypid FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 0` (`SMALLINT`/`INT`/`BIGINT`/`REAL`/`DOUBLE PRECISION`) | `atttypid` = `21`, `23`, `20`, `700`, `701` | Matches PG 19: `pg_attribute.atttypid` reports exact declared type OIDs matching `information_schema.columns` | None (closed) | `close` ([ISS-hn93](issues/hn93-type-integer-expressions-and-aggregates-by-the.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |
| `DIFF-35` | `SELECT relname, relkind FROM pg_class`; `SELECT oid, typname FROM pg_type` | Catalog column OIDs: `name` (`19`), `"char"` (`18`), `oid` (`26`), `int4` (`23`), `varchar` (`1043`) | Core wire OIDs: `text` (`25`), `int8` (`20`), `int4` (`23`), `bool` (`16`) | Values match; binary metadata readers see core OIDs rather than PG-internal `name`/`"char"`/`oid` | `keep` — virtual catalog views emit core engine types without PG-internal system types ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0058](adr/0058-layered-sql-dialect-postgresql-compatibility.md)); [`pg_compat_diffs.rs`](../crates/rizzdb-server/tests/suite/pg_compat_diffs.rs) |

### 7.8 Wire Protocol (`Parse` / `Bind` / `Describe` / `Execute` / `COPY` / Timeouts)

| ID | Minimal Repro | PostgreSQL 19 | RizzDB | Client-Visible Effect | Decision / Ref & Pinning Test |
| --- | --- | --- | --- | --- | --- |
| `DIFF-36` | Extended query: `Parse` + `Bind` + `Execute(0)` + `Execute(0)` + `Sync` | Second `Execute` returns `CommandComplete` (`SELECT 0`) | Matches PG 19: completed portal remains valid until `Close`/`Sync`, returning `SELECT 0` | None (closed) | `close` ([ISS-neax](issues/neax-follow-postgresql-on-extended-protocol-edge.md)); [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../crates/rizzdb-server/tests/suite/pgwire_extended.rs) |
| `DIFF-37` | Extended query: `Parse("s1", "SELECT 1")` then `Parse("s1", "SELECT 2")` | Fails `42P05` (`prepared statement "s1" already exists`) | Matches PG 19: fails `42P05` | None (closed) | `close` ([ISS-neax](issues/neax-follow-postgresql-on-extended-protocol-edge.md)); [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../crates/rizzdb-server/tests/suite/pgwire_extended.rs) |
| `DIFF-38` | Extended query: `Bind` with extra parameters or invalid result format code | Fails `08P01` (`bind message supplies ...`) | Matches PG 19: fails `08P01` | None (closed) | `close` ([ISS-neax](issues/neax-follow-postgresql-on-extended-protocol-edge.md)); [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../crates/rizzdb-server/tests/suite/pgwire_extended.rs) |
| `DIFF-39` | Extended query: `Parse`/`Bind`/`Execute` of `COPY t FROM STDIN` followed by `Sync` before `CopyData`/`CopyDone` | Ignores `Sync` until `CopyDone`/`CopyFail`; completes `COPY` cleanly | Matches PG 19: ignores pipelined `Sync` during `COPY` mode and completes cleanly | None (closed) | `close` ([ISS-neax](issues/neax-follow-postgresql-on-extended-protocol-edge.md), [ISS-y4y6](issues/y4y6-closeout-audit-dialect-and-protocol-gaps-json.md)); [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../crates/rizzdb-server/tests/suite/pgwire_extended.rs) |
| `DIFF-40` | Extended `Parse` + `Describe`: `SELECT 1 UNION ALL SELECT $1`; `COALESCE`/`DATE_TRUNC`/`EXTRACT` params | Infers `$1` from sibling/argument types (`int4` OID `23`, etc.) | Matches PG 19: infers `$1` across `UNION`, `COALESCE`/`GREATEST`/`LEAST`/`NULLIF`, `DATE_TRUNC`/`EXTRACT`/`DATE_PART`, and two-pass `Describe` | None (closed) | `close` ([ISS-yryk](issues/yryk-infer-parameter-types-in-coalesce-greatest.md)); [`crates/rizzdb-server/tests/suite/pgwire_extended.rs`](../crates/rizzdb-server/tests/suite/pgwire_extended.rs) |
| `DIFF-41` | `statement_timeout` or `CancelRequest` firing while streaming `DataRow`s | Sends `ErrorResponse` (`57014`) at frame boundary and keeps connection usable | Matches PG 19: sends `ErrorResponse` (`57014`) + `ReadyForQuery` cleanly on the same session | None (closed) | `close` ([ISS-9qex](issues/9qex-a-statement-timeout-while-streaming-rows-closes.md)); [`crates/rizzdb-server/tests/suite/pgwire_basic.rs`](../crates/rizzdb-server/tests/suite/pgwire_basic.rs) |



