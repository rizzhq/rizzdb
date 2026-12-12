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
| `COPY ... TO STDOUT` / `COPY BINARY` | **Planned** | Not yet implemented |
| Logical / physical PG replication protocol | **Non-goal** | RizzDB uses an internal binary WAL replication protocol (`MS-0025`, `ISS-0021`) |
| Columnar wire / single-RTT Search+Facets API | **Future option** | Additive protocols (e.g., Arrow Flight SQL or HTTP Search API) alongside `pgwire` (`ADR-0058`) |

## 2. Data Types & Expressions

| Capability | Status | Notes |
| --- | --- | --- |
| `INT`/`BIGINT`/`SMALLINT`/`INT2`/`INT4`/`INT8`, `FLOAT`/`DOUBLE PRECISION`, `BOOL`, `TEXT`/`VARCHAR(n)`/`CHAR(n)`, `BYTEA`, `DATE`, `TIMESTAMP`, `JSON`/`JSONB` | **Supported** | Fixed-width `Int64`/`Float64` internals; PG type aliases normalized |
| Exact 128-bit `DECIMAL(p, s)` / `NUMERIC(p, s)` (`+`, `-`, `*`, `/`, `%`, mixed-scale coercion, `AVG(numeric)`) | **Supported** | Up to 38 digits (`1 ≤ p ≤ 38`, `0 ≤ s ≤ p`); PostgreSQL `select_div_scale` division (e.g. `1.00 / 3` keeps 20 fractional digits → `(1.00 / 3) * 30000` rounds to `10000.00`), half-away-from-zero scale rounding on `INSERT`/`UPDATE`/`COPY`/`DEFAULT`/`CAST` (`1.005` into `NUMERIC(18,2)` → `1.01`, `-1.005` → `-1.01`, integer overflow → `22003`), lossless predicates (`WHERE x = 1.005` does not match `1.01`), exact `NUMERIC` return from `AVG(numeric)` (`AVG(9007199254740993.01)` → `9007199254740993.0100`); values exceeding 38 digits raise `22003` ([ADR-0010](adr/0010-p0-data-types.md), [ADR-0026](adr/0026-decimal-date-timestamp-and-one-type-dispatch.md)) |
| `SERIAL` / `BIGSERIAL` / `SMALLSERIAL` type aliases | **Supported** | Mapped to `Int64` (explicit PK values; sequences not yet auto-incrementing) |
| `::` casts, `CAST(...)`, `\|\|`, `%`, `ILIKE`, `LIKE ... ESCAPE`, POSIX regex (`~`, `!~`, `~*`, `!~*`), `COALESCE`, `NULLIF`, `CASE`, `EXTRACT`, `DATE_TRUNC`, `DATE_ADD`/`DATE_SUB`, `NOW`/`CURRENT_DATE` | **Supported** | Differential-tested against SQLite/PostgreSQL |
| JSON operators (`->`, `->>`, `json_extract`, `json_build_object` / `jsonb_build_object`) | **Supported** | Prefer PG `->`/`->>` over 3-part dot paths (`a.b.c` is reserved for `schema.table.column`) |
| Native SQL `ARRAY` types, `array_agg(... ORDER BY ...)`, `unnest`, `generate_subscripts` | **Planned** | Tracked in `ISS-bkqg` (`MS-0023`); catalog array columns currently format as PG text |
| `UUID`, `TIMESTAMPTZ` (timezone-aware), `INTERVAL`, `ENUM`, composite/range/domain types | **Planned / Backlog** | Not yet implemented |

## 3. DDL, Constraints & Transactions

| Capability | Status | Notes |
| --- | --- | --- |
| `CREATE TABLE` / `DROP TABLE` / `ALTER TABLE ADD/DROP COLUMN`, `IF [NOT] EXISTS` | **Supported** | Supports explicit single/composite `PRIMARY KEY` as well as tables without `PRIMARY KEY` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)) |
| `NOT NULL`, `PRIMARY KEY`, `UNIQUE`, column `DEFAULT`, `CHECK` | **Supported** | Persisted in catalog ([ADR-0056](adr/0056-catalog-persistence-for-sql-defaults-and-check.md)); `CREATE TABLE (... UNIQUE ...)` builds empty indexes synchronously |
| `FOREIGN KEY` (`RESTRICT`, `NO ACTION`, `CASCADE`, `SET NULL` on `DELETE`/`UPDATE`) | **Supported** | Enforced atomically under MVCC; SQLite differential-tested |
| `BEGIN` / `COMMIT` / `ROLLBACK`, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` | **Supported** | Snapshot Isolation with first-committer-wins (embedded and pgwire); multi-statement Simple Query batches and Extended Query pipelines run atomically in an implicit transaction up to end-of-query / `Sync` |
| DDL inside explicit `BEGIN ... COMMIT` (pgwire) | **Partial (ORM compat)** | Allowed when no uncommitted DML writes or active savepoints exist (e.g. `BEGIN; CREATE TABLE ...; CREATE INDEX ...; COMMIT;` — drops the read-only snapshot without committing and refreshes it if DDL succeeds; rollback does not undo catalog DDL). Mixed DML + DDL or DDL with active savepoints is rejected with `25001` before committing anything (`ADR-0058`) |
| Tables without `PRIMARY KEY` | **Supported** | Optional `Tree::Keys` ([ADR-0059](adr/0059-tables-without-a-primary-key-via-optional-tree.md)); zero PK-tree overhead, multiset semantics with `RowId`-level MVCC |
| `SELECT ... FOR UPDATE / FOR SHARE`, advisory locks | **Non-goal** | Rejected with `0A000`; engine uses optimistic MVCC Snapshot Isolation |
| `READ COMMITTED` / `SERIALIZABLE` (SSI) isolation modes | **Non-goal / Backlog** | Engine runs Snapshot Isolation (first-committer-wins); SSI is post-v1 (`ISS-0023`) |
| `PL/pgSQL`, stored procedures, SQL triggers, `CREATE EXTENSION` (`.so`), `INHERITS`, `VACUUM`, `ctid` | **Non-goal** | Conflicts with safe-Rust LSM/column core |

## 4. Queries, DML & Introspection

| Capability | Status | Notes |
| --- | --- | --- |
| `SELECT`, `INNER` / `LEFT` / `CROSS` joins, `GROUP BY`, `HAVING`, `ORDER BY` (`NULLS FIRST/LAST`), `DISTINCT`, parameterized/expression `LIMIT`/`OFFSET`, non-recursive `WITH` CTEs | **Supported** | Vectorized execution with ordered/bitmap/FTS pushdown |
| `INSERT ... VALUES` (arbitrary expressions), `INSERT ... SELECT`, `UPDATE`, `DELETE` | **Supported** | — |
| `INSERT ... ON CONFLICT DO NOTHING \| DO UPDATE` (`EXCLUDED.*`, `WHERE`) & `RETURNING` on `INSERT`/`UPDATE`/`DELETE` | **Supported** | Embedded and pgwire |
| `UNION [ALL]`, basic correlated subqueries, `EXISTS`, `VALUES` branches, `generate_series` | **Supported** | Full set ops (`INTERSECT`/`EXCEPT`, parenthesized `UNION`), `RIGHT`/`FULL` joins, general correlated subqueries, `VIEW`, `WITH RECURSIVE`, and window functions (`OVER`) are planned in `MS-0023` (`ISS-xwph`, `ISS-hxbe`, `ISS-tqcm`) |
| Virtual `pg_catalog` & `information_schema` overlay, `::regclass`, `to_regtype`, `to_regclass`, `psql \dt`/`\dn`/`\di`/`\d` | **Supported** | Snapshot-derived, zero storage overhead ([ADR-0057](adr/0057-virtual-pg-catalog-and-information-schema-views.md)) |
| Multiple user schemas (`CREATE SCHEMA`) | **Planned / Backlog** | `public`, `pg_catalog`, and `information_schema` are supported today |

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

## 6. Verified ORM, Client & Live PostgreSQL 16 Compatibility

- **ORM & client harness:** `scripts/verify-orm-compat.py` (verified against release
  `rizzdb-server`: **149 passed, 43 skipped, 0 failed** across unmodified upstream
  `sqlalchemy.testing.suite`, SQLAlchemy 2.x ORM + `inspect()`, Drizzle ORM 0.45, Rust
  `sqlx::PgPool`, `psql 16`, and `psycopg 3.3` + `psycopg_pool`).
- **Live PostgreSQL 16 differential & isolation harness:** `scripts/verify-pg-compat.py` (run in
  `.github/workflows/nightly.yml` job `pg-compat`) launches an isolated temporary PostgreSQL 16
  instance alongside `rizzdb-server` and enforces 0 failures across curated `pg_regress`
  differential (`row` & `column`), `--seed`-reproducible SQLancer TLP + 4-way differential,
  Hermitage + concurrent FK/UNIQUE/`ON CONFLICT`/`SAVEPOINT` isolation, and `pgwire` binary /
  `25P02` / `SQLSTATE` parity.
