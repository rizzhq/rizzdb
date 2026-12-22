# RizzDB

**One database for OLTP, analytics, and search — PostgreSQL wire-compatible.**

One MVCC core, per-table row or column storage, built-in BM25 search and faceted bitmaps — no
Elasticsearch, no ClickHouse, no CDC lag.

> **Status: Alpha (pre-1.0).** The transactional core, PostgreSQL wire protocol, and
> SQL/analytics/search stack are continuously verified (deterministic simulation, crash/fault
> testing, live PostgreSQL 19 differentials, and ORM suites), but **the on-disk format is not yet
> frozen** (upgrades may require export/re-import) and **HA/replication, PITR, and server lifecycle
> operations are still in progress**. Suitable for evaluation, local development, testing, and
> non-critical workloads — not yet for mission-critical production. See the
> [Roadmap](docs/roadmap.md) for what remains before v1.0.
>
> **Live demo:** [demo.rizzdb.com](https://demo.rizzdb.com) — 1M-product e-shop with faceted
> search, event/cohort analytics, and live OpenTelemetry monitoring inside a 512 MiB Cloud Run
> container ([deployment notes](docs/deploy-demo-shop.md)).

## Why RizzDB

Most SaaS, e-commerce, and B2B backends fit comfortably on a single modern server — yet teams still
end up running **PostgreSQL** for OLTP, **Elasticsearch / Meilisearch** for search and facets,
**ClickHouse / DuckDB** for analytics, and **CDC / ETL pipelines** just to keep them in sync.

RizzDB collapses that stack into **one transactional engine**:

- **Zero sync lag:** Transactions, BM25 full-text search, faceted counts, and analytical rollups all
  read the same MVCC snapshot — commit a change and search sees it immediately.
- **One copy of your data:** Choose `row` or `column` LSM storage per table instead of duplicating
  data into sidecar search or Parquet stores — with no CDC glue and no `VACUUM` bloat cliffs.
- **Keep your PostgreSQL tools:** Connect to `rizzdb-server` over the PostgreSQL v3.0 wire protocol
  (`psql`, `psycopg`, `tokio-postgres`, `sqlx`, Drizzle, SQLAlchemy), or embed `rizzdb` in-process
  for fast, container-free Rust tests and single-binary services.

See [Positioning & Competitive Landscape](docs/positioning.md) for the competitive landscape, tradeoffs against
PostgreSQL + extensions, and remaining gaps for production readiness.

## Quick Start

Start a local server (persisting to `./data`, or omit `--data` for in-memory) and connect with
`psql`:

```bash
cargo run --release --bin rizzdb-server -- --data ./data --listen 127.0.0.1:5432
psql "postgres://127.0.0.1:5432/rizzdb"
```

Create a column-primary table with ordered, bitmap/facet, and full-text indexes over the same MVCC
snapshot:

```sql
CREATE TABLE products (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    category_id INT NOT NULL,
    brand TEXT NOT NULL,
    price_cents INT NOT NULL,
    specs JSON NOT NULL
) WITH (storage = 'column');

CREATE INDEX idx_products_cat_price ON products USING ORDERED (category_id ASC, price_cents DESC, id ASC);
CREATE INDEX idx_products_facets    ON products USING BITMAP
    (category_id, brand, price_cents BANDS (2000, 5000, 10000, 20000));
CREATE INDEX idx_products_fts       ON products USING FULLTEXT (name, brand, specs);

SELECT id, name, bm25() AS score
FROM products
WHERE fts_match('oled ultrabook')
ORDER BY bm25() DESC
LIMIT 20;
```

## Capabilities

**Transactions commit logical changes; physical storage materializes them** (see the
[Architecture overview](docs/architecture.md) for the full system design):

- **Single MVCC core:** Snapshot isolation with first-committer-wins, logical WAL with group
  commit, transactional DDL, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO`, online backup, default
  15-minute read-write transaction age cap (`PinPolicy::read_write_limit`) to bound MVCC garbage
  collection, and strict **snapshot equivalence** across every access path.
- **Per-table authoritative storage:** Choose `row` or `column` LSM storage per table at
  `CREATE TABLE`. Column-primary tables use typed per-chunk compression, zone maps, and parallel
  direct-run bulk loading; a table is stored once and never duplicated.
- **PostgreSQL SQL & wire compatibility:** Exact 128-bit `DECIMAL`, native `ARRAY`s, `UUID`,
  `TIMESTAMPTZ` (UTC session `TimeZone` only — non-UTC `SET timezone` is rejected with `0A000`),
  `SEQUENCE` / `SERIAL` / `IDENTITY`, constraints (`DEFAULT`, `CHECK`, `UNIQUE`, `FOREIGN KEY`),
  `INSERT ... ON CONFLICT`, `RETURNING`, persisted `VIEW`s, user `SCHEMA`s + `search_path`,
  `UNION`/`INTERSECT`/`EXCEPT`, `WITH RECURSIVE` CTEs, correlated subqueries, window functions
  (`OVER`, `FILTER`), `COPY FROM STDIN` / `COPY TO STDOUT`, pooler session commands, and
  transactional `pg_catalog` / `information_schema` introspection. Everyday PostgreSQL features not
  yet implemented (`INTERVAL`, `ALTER COLUMN TYPE`, `LATERAL`, `GROUPING SETS`/`ROLLUP`/`CUBE`,
  `MERGE`, triggers, PL/pgSQL, partial/expression indexes) are catalogued in the
  [PostgreSQL Compatibility & SQL Matrix](docs/postgresql-compatibility.md).
- **Built-in search, facets, and JSON:**
  - **Ordered indexes** (`ASC`/`DESC`, `UNIQUE`, online background builds, `ORDER BY ... LIMIT`
    pushdown).
  - **Bitmap / facet indexes** (`USING BITMAP` on scalar columns, numeric `BANDS (...)`, or `JSON`
    columns for dynamic JSON-path bitmaps) for disjunctive faceted filtering.
  - **Full-text search** (`USING FULLTEXT` over `TEXT` and `JSON`) with disk-backed Okapi BM25
    ranking, exact phrase search, typo fallback, and SQL `fts_match` / `MATCH ... AGAINST` /
    `bm25()`.
  - **Semi-structured `JSON`** with dynamic subcolumn shredding, zone maps, and SQL path
    expressions (`->`, `->>`, `col.key`).

## Correctness

- **Reference model & differentials:** Randomized MVCC reference-model histories, multi-thread
  Snapshot Isolation checks, and SQL differential testing against PostgreSQL and SQLite across row
  and column storage.
- **Deterministic crash & fault simulation:** Crash/recovery cycles and fault injection (bit rot,
  `ENOSPC`, torn writes, I/O errors) through the injectable `Vfs`, `Clock`, and `Executor` seams.
- **Fuzzing & concurrency models:** `cargo-fuzz` harnesses across SQL, `pgwire`, and all on-disk
  decoders, plus `loom` and `shuttle` concurrency tests over production engine primitives.
- **Online consistency checking & background scrubbing:** Read-only whole-database verification
  (`rizzdb-server verify --data <dir>`, `VERIFY DATABASE` over `pgwire` with
  `--allow-maintenance`, and `Database::verify`) checks manifest, WAL, `.run`, `.seg`, and `.blb`
  checksums plus cross-structure invariants (PK/ordered/bitmap/JSON/FTS indexes and blob references)
  with bounded memory; opt-in rate-limited background scrubbing (`--scrub-interval-secs`,
  `--scrub-bytes-per-sec`, `DatabaseConfig::scrub`) reports latent corruption via logs and
  `rizzdb_scrub_*` metrics.
- **Memory safety:** Pure safe Rust across the engine (`#![deny(unsafe_code)]`).

See the [Testing & Verification Guide](docs/testing.md) for test tiers, commands, and verification suites.

## Project Layout

| Path | Role |
| --- | --- |
| [`crates/rizzdb-server`](crates/rizzdb-server) | Standalone PostgreSQL v3.0 wire-protocol server (`SCRAM-SHA-256`, optional TLS, `/metrics`). |
| [`crates/rizzdb`](crates/rizzdb) | Embedded Rust facade (`Database`, `Connection`, `PreparedStatement`, `bulk_load`). |
| [`crates/rizzdb-core`](crates/rizzdb-core), [`log`](crates/rizzdb-log), [`sync`](crates/rizzdb-sync), [`lsm`](crates/rizzdb-lsm), [`store`](crates/rizzdb-store), [`index`](crates/rizzdb-index), [`txn`](crates/rizzdb-txn), [`sql`](crates/rizzdb-sql), [`query`](crates/rizzdb-query), [`exec`](crates/rizzdb-exec) | Core engine: types, durability, concurrency/sync, LSM formats, table storage authorities, indexes, MVCC, SQL frontend, query entry points, and vectorized execution. |
| [`crates/rizzdb-demo-shop`](crates/rizzdb-demo-shop), [`crates/rizzdb-bench`](crates/rizzdb-bench), [`web/`](web/) | 1M-product demo e-shop (Preact UI) and benchmark harness. |
| [`experimental/rizzdb-events`](experimental/rizzdb-events), [`otel`](experimental/rizzdb-otel), [`http`](experimental/rizzdb-http) | Exploratory cohort-events, OpenTelemetry, and HTTP crates isolated from production builds ([Experimental Crates](experimental/README.md)). |
| [`tests/`](tests/), [`fuzz/`](fuzz/), [`tools/xtask`](tools/xtask) | Reference model, fuzz targets, and workspace lints. |

## Documentation

Full audience-organized index: **[RizzDB Documentation Index](docs/README.md)**.

- **Using RizzDB:** [User Guide](docs/user-guide.md) (server CLI, auth/TLS, indexes/search/JSON,
  backup/verify, embedded Rust API), [PostgreSQL compatibility & SQL matrix](docs/postgresql-compatibility.md),
  and [live demo deployment](docs/deploy-demo-shop.md).
- **Evaluating RizzDB:** [Positioning & alternatives](docs/positioning.md),
  [standing comparison table](docs/experiments/comparison-table.md),
  [PostgreSQL + extensions evaluation](docs/experiments/pg-extensions-eval.md), and
  [e-shop cross-DB benchmark](docs/experiments/eshop-crossdb-results.md).
- **Engine internals & verification:** [Architecture](docs/architecture.md),
  [Testing & verification guide](docs/testing.md), [ADRs](docs/adr/README.md), and
  [cloud benchmark host](docs/bench-gcp.md).
- **Roadmap & process:** [Roadmap](docs/roadmap.md), [Development process](docs/development-process.md),
  [Issues](docs/issues/README.md), and [Agent Guide](AGENTS.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
