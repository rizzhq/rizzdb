# RizzDB

**One database for OLTP, analytics, and search — PostgreSQL wire-compatible.**

One transactional engine with per-table row or column storage, built-in BM25 full-text search, and
faceted bitmaps — no Elasticsearch, no ClickHouse, no CDC sync lag.

> **Status: Alpha (pre-1.0).** Suitable for evaluation, local development, testing, and
> non-critical workloads. The on-disk format is not yet frozen, and replication/HA and PITR are
> still ahead of v1.0.
>
> **Live demo:** [demo.rizzdb.com](https://demo.rizzdb.com) — 1M-product e-shop with faceted
> search, analytics, and live monitoring.

## Why RizzDB

Most SaaS, e-commerce, and B2B backends fit on a single modern server — yet teams still end up
operating PostgreSQL for transactions, Elasticsearch for search and facets, ClickHouse or DuckDB
for analytics, and CDC pipelines just to keep them in sync.

- **Zero sync lag:** Transactions, full-text search, faceted counts, and analytical queries read
  the same MVCC snapshot — commit a row and search sees it immediately.
- **One copy of your data:** Pick `row` or `column` storage per table at `CREATE TABLE` with no
  duplicated sidecar stores and no `VACUUM` bloat cliffs.
- **Keep your PostgreSQL tools:** Connect over the PostgreSQL v3.0 wire protocol (`psql`,
  `psycopg`, `pg`, `sqlx`, SQLAlchemy, Drizzle), or embed `rizzdb` in-process in Rust.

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

- **Using RizzDB** ([User Documentation](docs/user/README.md)):
  [Quickstart](docs/user/quickstart.md) · [Concepts](docs/user/concepts.md) ·
  [PostgreSQL Clients](docs/user/guides/postgresql-clients.md) ·
  [Search & Facets](docs/user/guides/search-and-facets.md) ·
  [Operating](docs/user/guides/operating.md) ·
  [Embedded Rust](docs/user/guides/embedded-rust.md) ·
  [SQL Reference](docs/user/reference/sql.md) ·
  [PostgreSQL Compatibility](docs/user/reference/postgresql-compatibility.md)
- **Under the hood & contributing** ([Engine Internals](docs/internals/README.md)):
  [Architecture](docs/internals/architecture.md) ·
  [Testing & Verification](docs/internals/testing.md) ·
  [Contributing](docs/internals/contributing.md) ·
  [Roadmap](docs/project/roadmap.md)

## License

Dual-licensed under [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT) at your option.
