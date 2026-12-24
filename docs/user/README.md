# RizzDB User Documentation

Everything you need to evaluate, build on, and operate RizzDB.

- **[Quickstart](quickstart.md)** — start a local server, create tables and indexes, and run your
  first transactional, analytical, and full-text queries.
- **[Concepts](concepts.md)** — how RizzDB unifies OLTP, analytics, and search, when it fits your
  workload, and how it compares to alternatives.
- **Guides:**
  - [PostgreSQL Clients & ORMs](guides/postgresql-clients.md) — connecting from `psql`, Python,
    TypeScript, and Rust, plus key behavioral differences to know.
  - [Search, Facets & JSON](guides/search-and-facets.md) — choosing storage layouts, ordered and
    bitmap indexes, BM25 full-text search, and JSON queries.
  - [Operating `rizzdb-server`](guides/operating.md) — authentication, TLS, health probes,
    graceful shutdown, containers, backups, and integrity checks.
  - [Embedded Rust API](guides/embedded-rust.md) — running `rizzdb` in-process for tests and
    single-binary services.
  - [Demo E-Shop Deployment](guides/demo-shop.md) — running and deploying the 1M-product demo app.
- **Reference:**
  - [SQL Reference](reference/sql.md) — data types, DDL, queries, DML, `COPY`, search/facet
    extensions, and maintenance commands.
  - [PostgreSQL Compatibility](reference/postgresql-compatibility.md) — wire protocol, verified
    drivers/ORMs, behavioral differences, unsupported syntax, and `SQLSTATE` codes.
  - [Server CLI & Metrics](reference/server-cli.md) — CLI flags, environment variables, HTTP
    endpoints, and Prometheus metrics.

Looking for engine internals or contributor docs? See [Engine Internals](../internals/README.md).
