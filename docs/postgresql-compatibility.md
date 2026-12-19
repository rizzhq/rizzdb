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
| `COPY ... FROM STDIN` (`text` & `csv`) | **Supported** | Verified with `psycopg` v3 `copy()` and `psql \copy` (`6.3–6.4×` faster than 500-row `INSERT` batches) |
| `COPY ... TO STDOUT` / `COPY BINARY` | **Planned** | `COPY TO STDOUT` tracked in `ISS-6bgk` (`MS-0023`); `COPY BINARY` is a non-goal |
| Logical / physical PG replication protocol | **Non-goal** | RizzDB uses an internal binary WAL replication protocol (`MS-0025`, `ISS-0021`) |
| Columnar wire / single-RTT Search+Facets API | **Future option** | Additive protocols (e.g., Arrow Flight SQL or HTTP Search API) alongside `pgwire` (`ADR-0058`) |

## 2. Data Types & Expressions

| Capability | Status | Notes |
| --- | --- | --- |
| `INT`/`BIGINT`/`SMALLINT`/`INT2`/`INT4`/`INT8`, `FLOAT8`, `BOOL` (full PG input literals `'t'/'f'/'y'/'yes'/'n'/'no'/'on'/'off'/'of'/'1'/'0'`), `TEXT`/`VARCHAR(n)`/`CHAR(n)`, `BYTEA`, `DATE`, `TIMESTAMP`, `JSON`/`JSONB` | **Supported** | Fixed-width `Int64`/`Float64` internals; PG type aliases normalized; exact `22003`/`22007`/`22008`/`22P02` SQLSTATEs; `Float64 -> Int64` rounds half-to-even |
| Exact 128-bit `DECIMAL(p, s)` / `NUMERIC(p, s)` (`+`, `-`, `*`, `/`, `%`, mixed-scale coercion, `AVG(numeric)`, scientific notation text input) | **Supported** | Up to 38 digits (`1 ≤ p ≤ 38`, `0 ≤ s ≤ p`); one decimal scale per expression: division keeps `max(s1, s2, 16)` fractional digits (`1.00 / 3` is `0.3333333333333333`; PostgreSQL's per-value `select_div_scale` gives 20) and `AVG(numeric(p, s))` the same scale within the input's integer digits; bare `::numeric` of text, floats or JSON has 16 places, half-away-from-zero scale rounding on `INSERT`/`UPDATE`/`COPY`/`DEFAULT`/`CAST`, lossless predicates, exact `NUMERIC` return from `AVG(numeric)`; typed `CASE`/`COALESCE` branches without a common type fail when bound; values exceeding 38 digits raise `22003` ([ADR-0010](adr/0010-p0-data-types.md), [ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `SERIAL` / `BIGSERIAL` / `SMALLSERIAL` type aliases | **Partial** | Mapped to `Int64` (explicit PK values; auto-incrementing sequences tracked in `ISS-6bgk`) |
| `::` casts, `CAST(...)`, typed literals (`BOOL`/`TEXT`/`DATE`/`TIMESTAMP`/`NUMERIC`/`JSON '...'`), `\|\|`, `%`, `ILIKE`, `LIKE` (default `\` escape & `ESCAPE`), POSIX regex (`~`, `!~`, `~*`, `!~*`, lazy quantifiers, `2201B`), `IS [NOT] TRUE/FALSE/UNKNOWN`, `IS [NOT] DISTINCT FROM`, `COALESCE`, `NULLIF`, `GREATEST`, `LEAST`, `CASE`, `TRIM(... FROM ...)`, `SUBSTRING(... FROM ... FOR ...)`, `CHARACTER_LENGTH`, `OCTET_LENGTH`, `STRPOS`, `LEFT`, `RIGHT`, `REVERSE`, `REPLACE`, `REPEAT`, `CONCAT`/`CONCAT_WS`, `SQRT`/`POWER`/`EXP`/`LN` (`2201E`/`2201F`), `EXTRACT`, `DATE_TRUNC`, `NOW`/`CURRENT_DATE` | **Supported** | Live differential-tested against pinned PostgreSQL 19 (`tests/pg_regress/*.sql`) |
| JSON operators (`->`, `->>`, negative array indexing, `json_extract`, `json_build_object` / `jsonb_build_object`) | **Supported** | Prefer PG `->`/`->>` over 3-part dot paths (`a.b.c` is reserved for `schema.table.column`) |
| Native SQL `ARRAY` types, `array_agg(... ORDER BY ...)`, `unnest`, `generate_subscripts` | **Planned** | Tracked in `ISS-bkqg` (`MS-0023`); catalog array columns currently format as PG text |
| `UUID`, `TIMESTAMPTZ` (timezone-aware), `INTERVAL`, `ENUM`, composite/range/domain types | **Planned / Backlog** | `UUID` & `TIMESTAMPTZ` tracked in `ISS-6bgk` (`MS-0023`) |

## 3. DDL, Constraints & Transactions

| Capability | Status | Notes |
| --- | --- | --- |
| `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE ADD/DROP/RENAME COLUMN`, `IF [NOT] EXISTS` | **Supported** | Supports explicit single/composite `PRIMARY KEY` (automatically `NOT NULL`) as well as tables without `PRIMARY KEY` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)) |
| `NOT NULL`, `PRIMARY KEY`, `UNIQUE`, column `DEFAULT`, `CHECK` | **Supported** | Persisted in catalog ([ADR-0056](adr/0056-catalog-persistence-for-sql-defaults-and-check.md)); `CREATE TABLE (... UNIQUE ...)` builds empty indexes synchronously |
| `FOREIGN KEY` (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL` on `DELETE`/`UPDATE`, composite `MATCH SIMPLE`) | **Supported** | Enforced atomically under MVCC (including concurrent parent `UNIQUE`-`UPDATE` vs child `COPY`); live PG 19 & `pg_isolation`-verified |
| `BEGIN` / `COMMIT` / `ROLLBACK`, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` (including quoted case-sensitive names) | **Supported** | Snapshot Isolation with first-committer-wins (embedded and pgwire); multi-statement Simple Query batches and Extended Query pipelines run atomically in an implicit transaction up to end-of-query / `Sync` |
| Transactional DDL inside explicit `BEGIN ... COMMIT` | **Supported** | Staged catalog overlay with atomic single-frame WAL commit across embedded `Connection` and `pgwire` ([ADR-0060](adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)); supports interleaved DDL + DML, `ROLLBACK`, and `ROLLBACK TO SAVEPOINT`, with FCW conflict detection (`40001`). `CHECKPOINT` and `COMPACT` remain disallowed inside transaction blocks |
| Tables without `PRIMARY KEY` | **Supported** | Optional `Tree::Keys` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)); zero PK-tree overhead, multiset semantics with `RowId`-level MVCC |
| `SELECT ... FOR UPDATE / FOR NO KEY UPDATE / FOR SHARE / FOR KEY SHARE [NOWAIT \| SKIP LOCKED]` | **Supported** | Row locks with waiting, `lock_timeout` / `NOWAIT` (`55P03`), deadlock detection (`40P01`), and Snapshot Isolation conflict detection (`40001`, [ADR-0082](adr/0082-row-locks-in-a-lock-table-of-the-transaction.md)) |
| Advisory locks, `LOCK TABLE` | **Non-goal** | Engine uses optimistic MVCC Snapshot Isolation with row locks only |
| `READ COMMITTED` / `SERIALIZABLE` (SSI) isolation modes | **Non-goal / Backlog** | Engine runs Snapshot Isolation (first-committer-wins; `G0`, `G1a`, `G1b`, `G1c`, `OTV`, `PMP`, `P4`, `G-single`, `G-SIa`, `G-SIb` prevented; `G2-item`/`G2` documented SI boundary until post-v1 SSI `ISS-0023`) |
| `PL/pgSQL`, stored procedures, SQL triggers, `CREATE EXTENSION` (`.so`), `INHERITS`, `VACUUM`, `ctid`, immutable PK `UPDATE` (`ADR-0005`) | **Non-goal** | Conflicts with safe-Rust LSM/column core |

## 4. Queries, DML & Introspection

| Capability | Status | Notes |
| --- | --- | --- |
| `SELECT`, `INNER` (incl. complex `ON` expressions) / `LEFT` / `CROSS` joins, `GROUP BY`, `HAVING`, `ORDER BY` (`NULLS FIRST/LAST`), `DISTINCT`, parameterized/expression `LIMIT`/`OFFSET`, non-recursive `WITH` CTEs | **Supported** | Vectorized execution with ordered/bitmap/FTS pushdown |
| `INSERT ... VALUES` (arbitrary expressions), `INSERT ... SELECT`, `UPDATE`, `DELETE` | **Supported** | DQE-verified against PostgreSQL 19 |
| `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE` (`EXCLUDED.*`, `WHERE`, `21000`) & `RETURNING` on `INSERT`/`UPDATE`/`DELETE` | **Supported** | Embedded and pgwire |
| `UNION [ALL]`, scalar/IN/uncorrelated `EXISTS` subqueries, derived tables | **Supported** | `INTERSECT`/`EXCEPT`, `RIGHT`/`FULL` joins, general correlated subqueries, `VIEW`, `WITH RECURSIVE`, and window functions (`OVER`) are planned in `MS-0023` (`ISS-xwph`, `ISS-hxbe`, `ISS-tqcm`) |
| Virtual `pg_catalog` & `information_schema` overlay, `::regclass`, `to_regtype`, `to_regclass`, `psql \dt`/`\dn`/`\di`/`\d` | **Supported** | Snapshot-derived, zero storage overhead ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)) |
| Multiple user schemas (`CREATE SCHEMA`) | **Planned / Backlog** | `public`, `pg_catalog`, and `information_schema` supported today; `CREATE SCHEMA` tracked in `ISS-6bgk` |

## 5. RizzDB-Native SQL Extensions (Layer 1)

These extensions use standard SQL/PG-compatible syntax slots so they coexist seamlessly with
PostgreSQL ORMs on the same database:

| Extension | Syntax | Purpose |
| --- | --- | --- |
| Per-table storage layout | `CREATE TABLE ... WITH (storage = 'column' \| 'row')` | Choose authoritative column-primary or row-primary LSM per table ([ADR-0035](adr/0035-resident-projections-retired.md)) |
| Ordered indexes | `CREATE [UNIQUE] INDEX ... USING ORDERED (col ASC\|DESC, ...)` | Range/equality scans and `ORDER BY ... LIMIT` Top-N pushdown |
| Bitmap / facet indexes | `CREATE INDEX ... USING BITMAP (col, num BANDS (...), json_col.path)` | Disjunctive roaring-bitmap faceted filtering |
| Full-text search | `CREATE INDEX ... USING FULLTEXT (text_col, json_col)`, `fts_match('...')`, `MATCH (...) AGAINST (...)`, `bm25()` | Disk-backed Block-Max WAND search + BM25 ranking ([ADR-0052](adr/0052-sql-full-text-search-predicates-and-bm25-ranking.md)) |
| Online maintenance & backup | `CHECKPOINT`, `COMPACT`, `BACKUP TO '...'` | Explicit durability/compaction/online backup (gated on pgwire by `--allow-maintenance`, [ADR-0054](adr/0054-sql-checkpoint-and-compact-maintenance.md)) |

## 6. Verified ORM, Client, Live PostgreSQL 19 & PCI Scorecard

- **Wire identity:** `rizzdb-server` advertises `server_version = "19.0 (RizzDB)"` /
  `server_version_num = 190000` (`VERSION()` = `"PostgreSQL 19.0 (RizzDB)"`) with PG 19
  `pg_catalog` reflection columns (`pg_constraint.conenforced`/`conperiod`,
  `pg_publication_rel.prexcept`, `pg_publication.puballsequences`) and PG 19 SQL-standard
  `FOREIGN KEY` SQLSTATEs (`23001` on `RESTRICT`, `23503` on `NO ACTION` and missing parent).
- **ORM & client harness (`scripts/verify-orm-compat.py --require-all`, nightly job `orm-compat`):**
  **322 passed, 0 failed** across 32 unmodified upstream `sqlalchemy.testing.suite` classes (284
  passed), SQLAlchemy 2.x ORM + `inspect()`, Drizzle ORM 0.45, Rust `sqlx::PgPool`, `psql 19`,
  and `psycopg 3.3` + `psycopg_pool`.
- **Live PostgreSQL 19 differential, fuzzing & isolation harness (`scripts/verify-pg-compat.py --expect-pg-major 19`, nightly job `pg-compat`):**
  launches an isolated pinned PostgreSQL 19 instance alongside `rizzdb-server` and enforces 0
  failures across **32** adapted `tests/pg_regress/*.sql` files (including Tiny TPC-H) in `row` &
  `column`, SQLancer TLP + NoREC + DQE + 3-table `JOIN`/`HAVING`/`DISTINCT` 4-way oracles,
  schema-aware `SQLsmith` AST fuzzer over `pgwire`, complete Kleppmann Hermitage SI suite +
  multi-threaded Elle black-box SI cycle checker (including `SIGKILL`+restart) + **7** adapted
  `tests/pg_isolation/*.spec` concurrent specs, and `pgwire` binary / `25P02` / `SQLSTATE` /
  independent-reader parity.
- **In-tree `sqllogictest` external corpora (`crates/rizzdb-query/tests/slt/`):** includes
  PostgreSQL-dialect SQLite `sqllogictest` (`onlyif`/`skipif postgresql`, `valuesort`,
  `hash-threshold`), Apache DataFusion `pg_compat`, and DuckDB SQLancer/Rigger minimized
  regressions across `Reference`, `Lsm`, and `Column` storage.
- **PostgreSQL Compatibility Index (PCI) Scorecard (`scripts/pg_pci_scorecard.py`):** **81.5%**
  across 12 categories (`49` full, `3` partial, `10` unsupported / planned / non-goal out of 62
  evaluated items), synced with the machine-checked `@skip[non-goal:* | planned:ISS-XXXX]`
  manifest (**107** structured annotations across 32 `pg_regress` files and 7 `pg_isolation`
  specs: `76` `non-goal:*`, `31` `planned:ISS-XXXX`, 0 untagged).

