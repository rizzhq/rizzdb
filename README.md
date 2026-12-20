# RizzDB

**One database for OLTP, analytics, and search — PostgreSQL wire-compatible.**

One MVCC core, per-table row or column storage, built-in BM25 search and faceted bitmaps — no
Elasticsearch, no ClickHouse, no CDC lag.

> **Status: experimental, not production-ready.** There is no stable on-disk format or API yet
> (older database directories are refused at open). See [docs/roadmap.md](docs/roadmap.md) for
> current status and planned work.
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

See [docs/positioning.md](docs/positioning.md) for the competitive landscape, tradeoffs against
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

**Transactions commit logical changes; physical storage materializes them** (see
[docs/architecture.md](docs/architecture.md) for the full system overview):

- **Single MVCC core:** Snapshot isolation with first-committer-wins, logical WAL with group
  commit, transactional DDL, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO`, online backup, and strict
  **snapshot equivalence** across every access path.
- **Per-table authoritative storage:** Choose `row` or `column` LSM storage per table at
  `CREATE TABLE`. Column-primary tables use typed per-chunk compression, zone maps, and parallel
  direct-run bulk loading; a table is stored once and never duplicated.
- **PostgreSQL SQL & wire compatibility:** Exact 128-bit `DECIMAL`, native `ARRAY`s, `UUID`,
  `TIMESTAMPTZ`, `SEQUENCE` / `SERIAL` / `IDENTITY`, constraints (`DEFAULT`, `CHECK`, `UNIQUE`,
  `FOREIGN KEY`), `INSERT ... ON CONFLICT`, `RETURNING`, persisted `VIEW`s, user `SCHEMA`s +
  `search_path`, `UNION`/`INTERSECT`/`EXCEPT`, `WITH RECURSIVE` CTEs, correlated subqueries,
  window functions (`OVER`, `FILTER`), `COPY FROM STDIN` / `COPY TO STDOUT`, pooler session
  commands, and transactional `pg_catalog` / `information_schema` introspection
  ([docs/postgresql-compatibility.md](docs/postgresql-compatibility.md)).
- **Built-in search, facets, and JSON:**
  - **Ordered indexes** (`ASC`/`DESC`, `UNIQUE`, online background builds, `ORDER BY ... LIMIT`
    pushdown).
  - **Bitmap / facet indexes** (`USING BITMAP`, numeric `BANDS (...)`, dynamic JSON paths) for
    disjunctive faceted filtering.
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

See [docs/testing.md](docs/testing.md) for test tiers, commands, and verification suites.

## Project Layout

| Path | Role |
| --- | --- |
| `crates/rizzdb-server` | Standalone PostgreSQL v3.0 wire-protocol server (`SCRAM-SHA-256`, optional TLS, `/metrics`). |
| `crates/rizzdb` | Embedded Rust facade (`Database`, `Connection`, `PreparedStatement`, `bulk_load`). |
| `crates/rizzdb-{core,log,sync,lsm,store,index,txn,sql,query,exec}` | Core engine: types, durability, concurrency/sync, LSM formats, table storage authorities, indexes, MVCC, SQL frontend, query entry points, and vectorized execution. |
| `crates/rizzdb-demo-shop`, `crates/rizzdb-bench`, `web/` | 1M-product demo e-shop (Preact UI) and benchmark harness. |
| `experimental/rizzdb-{events,otel,http}` | Exploratory cohort-events, OpenTelemetry, and HTTP crates isolated from production builds ([experimental/README.md](experimental/README.md)). |
| `tests/`, `fuzz/`, `tools/xtask` | Reference model, fuzz targets, and workspace lints. |

## Documentation

- **Architecture:** [docs/architecture.md](docs/architecture.md)
- **Positioning & alternatives:** [docs/positioning.md](docs/positioning.md)
- **PostgreSQL compatibility & SQL matrix:** [docs/postgresql-compatibility.md](docs/postgresql-compatibility.md)
- **Roadmap, issues & decisions:** [docs/roadmap.md](docs/roadmap.md),
  [docs/issues/](docs/issues/README.md), [docs/adr/](docs/adr/README.md) (history in
  [docs/archive/](docs/archive/))
- **Benchmarks & comparisons:** [docs/experiments/comparison-table.md](docs/experiments/comparison-table.md),
  [docs/experiments/eshop-crossdb-results.md](docs/experiments/eshop-crossdb-results.md),
  [docs/bench-gcp.md](docs/bench-gcp.md)
- **Live demo deployment:** [docs/deploy-demo-shop.md](docs/deploy-demo-shop.md)
- **Development process & testing:** [docs/development-process.md](docs/development-process.md),
  [docs/testing.md](docs/testing.md), [AGENTS.md](AGENTS.md)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
