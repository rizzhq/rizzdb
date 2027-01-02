# RizzDB

**One database for OLTP, analytics, and search — PostgreSQL wire-compatible.**

One transactional engine with per-table row or column storage, built-in BM25 full-text search, and
faceted bitmaps — no Elasticsearch, no ClickHouse, no CDC sync lag.

**[Documentation](docs/user/README.md)** · **[PostgreSQL Compatibility](docs/user/reference/postgresql-compatibility.md)** · **[Architecture](docs/internals/architecture.md)** · **[ADRs](docs/adr/README.md)** · **[Roadmap](https://github.com/rizzhq/rizzdb/issues/views/MDQ6VmlldzQ3NDkw)**

> **Status: Alpha (pre-1.0).** Suitable for evaluation, local development, testing, and
> non-critical workloads. The on-disk format is not yet frozen, and replication/HA and PITR are
> still ahead of v1.0.
>
> **Live demo:** [demo.rizzdb.com](https://demo.rizzdb.com) — 1M-product e-shop with faceted
> search, analytics, and live monitoring ([run locally](demo/README.md)).

## Why RizzDB

Most SaaS, e-commerce, and B2B backends fit on a single modern server — yet teams still end up
operating PostgreSQL for transactions, Elasticsearch for search and facets, ClickHouse or DuckDB
for analytics, and CDC pipelines just to keep them in sync.

- **Zero sync lag:** Transactions, full-text search, faceted counts, and analytical queries read
  the same MVCC snapshot — commit a row and search sees it immediately.
- **One copy of your data:** Pick `row` or `column` storage per table at `CREATE TABLE` with no
  duplicated sidecar stores and no `VACUUM` bloat cliffs.
- **Keep your PostgreSQL tools:** Connect over the PostgreSQL v3.0 wire protocol (`psql`,
  `psycopg`, `pg`, `pgx`, `sqlx`, SQLAlchemy, Alembic, Drizzle), or embed `rizzdb` in-process in Rust.

## Quick Start

Start a local server and connect with `psql`:

```bash
cargo run --release --bin rizzdb-server -- --data ./data --listen 127.0.0.1:5432
psql "postgres://127.0.0.1:5432/rizzdb"
```

Create a column-stored table with ordered, facet bitmap, and full-text indexes, then query it:

```sql
CREATE TABLE products (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    category_id INT NOT NULL,
    brand TEXT NOT NULL,
    price_cents INT NOT NULL,
    specs JSONB NOT NULL
) WITH (storage = 'column');

CREATE INDEX idx_products_cat_price ON products USING ORDERED (category_id ASC, price_cents DESC, id ASC);
CREATE INDEX idx_products_facets    ON products USING BITMAP (category_id, brand, price_cents BANDS (2000, 5000, 10000));
CREATE INDEX idx_products_fts       ON products USING FULLTEXT (name, brand, specs);

SELECT id, name, bm25() AS score
FROM products
WHERE fts_match('oled ultrabook') AND category_id = 4
ORDER BY bm25() DESC
LIMIT 20;
```

## Documentation

### Using RizzDB

Browse the [User Documentation index](docs/user/README.md) or jump directly to a guide:

- [Quickstart](docs/user/quickstart.md) — build, start `rizzdb-server`, and run your first queries.
- [Concepts & Fit](docs/user/concepts.md) — row vs. column storage, MVCC snapshots, and current alpha scope.
- [Connecting to RizzDB](docs/user/guides/connecting.md) — connecting with `psql`, `psycopg`, `pg`, `pgx`, `sqlx`, SQLAlchemy, Alembic, and Drizzle.
- [Data Modeling](docs/user/guides/data-modeling.md) — storage layouts, ordered/partial/expression/bitmap indexes, BM25 full-text search, and `JSONB`.
- [Operating `rizzdb-server`](docs/user/guides/operating.md) — configuration, TLS, backups, metrics, and offline verification.
- [Embedded Rust API](docs/user/guides/embedded-rust.md) — running RizzDB in-process from Rust.
- [SQL Reference](docs/user/reference/sql.md), [PostgreSQL Compatibility](docs/user/reference/postgresql-compatibility.md), and [Server CLI & Metrics](docs/user/reference/server-cli.md) — syntax, compatibility delta, and CLI flags.

### Engine Internals & Roadmap

- [Architecture](docs/internals/architecture.md) — storage layout, LSM/column runs, MVCC, and query execution ([Engine Internals index](docs/internals/README.md)).
- [Testing & Verification](docs/internals/testing.md) — simulation, crash testing, Loom/Shuttle, Kani, and PostgreSQL differential suites.
- [Architecture Decision Records](docs/adr/README.md) — engine design decisions and trade-offs.
- [Public Roadmap](https://github.com/rizzhq/rizzdb/issues/views/MDQ6VmlldzQ3NDkw) — upcoming milestones, priorities, and live development progress.

## Contributing & Security

We welcome contributions in the form of bug reports, compatibility issues, minimal reproducers, and
feature feedback via [GitHub Issues](https://github.com/rizzhq/rizzdb/issues). We do not currently
accept code contributions (pull requests). See [CONTRIBUTING.md](CONTRIBUTING.md) and
[SECURITY.md](SECURITY.md) for details.

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
