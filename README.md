# RizzDB

**An experimental, single-node-first, PostgreSQL-compatible HTAP + Search database in Rust.**

> **Status: experimental, not production-ready.** There is no stable on-disk format or API (older
> database directories are refused at open). See the [roadmap](docs/roadmap.md) for current status
> and planned work.
>
> **Live demo:** [demo.rizzdb.com](https://demo.rizzdb.com) — 1M-product e-shop running RizzDB +
> event/cohort analytics + live OpenTelemetry monitoring inside a 512 MiB Cloud Run container
> ([deployment notes](docs/deploy-demo-shop.md)).

## Why RizzDB

Most cloud applications (SaaS, e-commerce, B2B platforms) fit comfortably on a single modern server,
yet still end up operating three or four separate systems: **PostgreSQL** for OLTP,
**Elasticsearch / Meilisearch** for search and facets, **ClickHouse / DuckDB** for analytics, and
**CDC / ETL pipelines** to keep them synchronized.

RizzDB replaces that stack with **one transactional engine** built around a single MVCC core:

- **Hosted server first (`rizzdb-server`):** Production target is a hosted database server speaking
  the PostgreSQL v3.0 wire protocol (`psycopg`, `tokio-postgres`, `sqlx`, `psql`, Drizzle,
  SQLAlchemy) with streaming `DataRow` results, `COPY FROM STDIN`, pooler session commands
  (`SET`/`SHOW`/`RESET ALL`/`DISCARD ALL`/`DEALLOCATE`), and virtual `pg_catalog` /
  `information_schema` introspection, competing with PostgreSQL + extensions and multi-database
  stacks without dual storage, CDC lag, or `VACUUM` bloat.
- **In-process embedded mode (`rizzdb`):** Primarily a fast, container-free tool for local testing
  and experiments (and an optional zero-hop deployment mode for self-contained Rust services),
  rather than a SQLite replacement.

See [docs/positioning.md](docs/positioning.md) for the full competitive landscape (including
PostgreSQL + extensions such as ParadeDB / `pg_duckdb`), differentiation, and remaining gaps for
production readiness.

## Architecture & Capabilities

**The transaction commits logical changes; physical storage materializes them**
([ADR-0035](docs/adr/0035-resident-projections-retired.md); full system overview in
[docs/architecture.md](docs/architecture.md)):

- **One MVCC core:** Snapshot isolation with first-committer-wins, logical WAL with group commit,
  `SAVEPOINT` / `RELEASE` / `ROLLBACK TO`, online backup, and strict **snapshot equivalence**
  across every access path — searches, facet counts, and dashboards immediately see committed writes
  with zero replication lag.
- **PostgreSQL core SQL & ORM compatibility:** Exact 128-bit `DECIMAL`/`NUMERIC` arithmetic and
  coercion, `DEFAULT`/`CHECK`/`UNIQUE`/`FOREIGN KEY` (`RESTRICT`/`CASCADE`/`SET NULL`),
  `INSERT ... SELECT`, `INSERT ... ON CONFLICT`, `RETURNING`, `UNION [ALL]`, CTEs, correlated
  subqueries, `COPY FROM STDIN` (`text`/`csv`), and virtual `pg_catalog`/`information_schema`
  introspection ([ADR-0057](docs/adr/0057-virtual-pg-catalog-and-information-schema-views.md))
  verified against live SQLAlchemy, Drizzle, `sqlx`, `psql`, and `psycopg` via
  `scripts/verify-orm-compat.py`.
- **Per-table authoritative storage:** Choose `row` or `column` LSM storage per table at
  `CREATE TABLE`. Column-primary tables use per-chunk typed compression and direct-run bulk loading;
  a table is its own authority and is never stored twice.
- **Built-in search, facets, and JSON:**
  - **Ordered indexes** (`ASC`/`DESC`, `UNIQUE`, online builds, `ORDER BY ... LIMIT` pushdown).
  - **Bitmap / facet indexes** (`USING BITMAP`, numeric `BANDS (...)`, dynamic JSON paths) for
    disjunctive faceted filtering.
  - **Full-text search** (`USING FULLTEXT` over `TEXT` and `JSON`) with disk-backed exact Okapi
    BM25 ranking (per-document term frequencies, title/body field weighting, Block-Max WAND),
    exact phrase search (`"exact phrase"`), typo tolerance, and SQL `fts_match` / `MATCH ...
    AGAINST` / `bm25()`.
  - **Semi-structured `JSON`** with automatic dynamic subcolumn shredding, zone maps, and SQL path
    expressions (`->`, `->>`, `col.key`).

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

## Correctness & Verification

- **Reference model & differentials:** Randomized MVCC reference-model histories, black-box
  multi-thread Snapshot Isolation checks, and template-driven SQL differential testing against
  SQLite across row and column storage (multi-table evolved schemas and wide >4,096-row tables).
- **Deterministic crash & fault simulation:** Single- and multi-writer crash/recover cycles with
  `SimVfs` fault injection (bit rot, `ENOSPC`, sync-survived and I/O errors) and daily / on-demand
  300-run crash campaigns (`crash-campaign.yml`).
- **Fuzzing & concurrency models:** `cargo-fuzz` harnesses (SQL, `pgwire`, HTTP, and all on-disk
  decoders) verified by CI corpus replay plus nightly time-bounded mutation smoke
  (`scripts/fuzz-smoke.py`), `loom` weak-memory concurrency models over WAL, caches, the commit
  pipeline, and index-build state transitions, and `shuttle` deterministic PCT concurrency tests
  directly over production `EngineInner` + `SimVfs`.
- **Memory safety:** Pure safe Rust across the engine (`#![deny(unsafe_code)]`).

## Project Layout

- `crates/rizzdb-server` — Standalone PostgreSQL wire-protocol server (`rizzdb-server`,
  `SCRAM-SHA-256` default auth, optional TLS, bounded connection/memory/timeout defaults,
  `/metrics`; [ADR-0055](docs/adr/0055-server-scram-sha-256-auth-and-safe-default.md)).
- `crates/rizzdb` — Embedded Rust facade (`Database`, `Connection`, `PreparedStatement`,
  `bulk_load`; minimal runtime dependencies, zero experimental/HTTP deps,
  [ADR-0050](docs/adr/0050-minimal-runtime-dependency-surface-and-optional.md)).
- `crates/rizzdb-{core,base,log,lsm,index,txn,sql,query}` — Storage, durability, MVCC, indexes, SQL
  frontend, and vectorized query engine.
- `crates/rizzdb-demo-shop`, `crates/rizzdb-bench`, `web/` — 1M-product demo e-shop (Preact UI) and
  benchmark harness.
- `experimental/rizzdb-{events,otel,http}` — Isolated exploratory crates (roaring-bitmap cohort
  events, OpenTelemetry observability backend, and minimal HTTP/1.1 server) kept outside production
  `rizzdb` / `rizzdb-server` builds and core test matrices ([experimental/README.md](experimental/README.md)).
- `tests/`, `fuzz/`, `tools/xtask` — Reference model, fuzz targets, and workspace lints.

## Documentation

- **Architecture:** [docs/architecture.md](docs/architecture.md)
- **Positioning & alternatives:** [docs/positioning.md](docs/positioning.md)
- **PostgreSQL compatibility & SQL matrix:** [docs/postgresql-compatibility.md](docs/postgresql-compatibility.md)
  ([ADR-0058](docs/adr/0058-layered-sql-dialect-postgresql-compatibility.md))
- **Roadmap, issues & decisions:** [docs/roadmap.md](docs/roadmap.md),
  [docs/issues/](docs/issues/README.md), [docs/adr/](docs/adr/README.md) (history in
  [docs/archive/](docs/archive/))
- **Benchmarks & comparisons:** [docs/experiments/comparison-table.md](docs/experiments/comparison-table.md),
  [docs/experiments/eshop-crossdb-results.md](docs/experiments/eshop-crossdb-results.md),
  [docs/bench-gcp.md](docs/bench-gcp.md)
- **Live demo deployment:** [docs/deploy-demo-shop.md](docs/deploy-demo-shop.md)
- **Development process, testing & commands:** [docs/development-process.md](docs/development-process.md),
  [docs/testing.md](docs/testing.md), [AGENTS.md](AGENTS.md)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
