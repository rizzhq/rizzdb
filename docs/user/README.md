# RizzDB User Documentation

Everything you need to evaluate, build on, and operate RizzDB.

- **[Quickstart](quickstart.md)** — start a local server, create tables and indexes, and run your
  first transactional, analytical, and full-text queries.
- **[Concepts & Fit](concepts.md)** — how RizzDB unifies OLTP, analytics, and search, when it fits your
  workload, and how it compares to alternatives.
- **Guides:**
  - [Connecting to RizzDB](guides/connecting.md) — connection strings, TLS, `psql`, Python,
    TypeScript, Go, and Rust drivers/ORMs, pooling, transactions, and `COPY`.
  - [Data Modeling](guides/data-modeling.md) — choosing `row` vs. `column` storage, ordered,
    partial, expression, and bitmap facet indexes, BM25 full-text search, and `JSONB`.
  - [Operating `rizzdb-server`](guides/operating.md) — authentication, TLS, health probes,
    graceful shutdown, containers, backups, and integrity checks.
  - [Embedded Rust API](guides/embedded-rust.md) — running `rizzdb` in-process for tests and
    single-binary services.
  - [Demo E-Shop Deployment](guides/demo-shop.md) — running and deploying the 1M-product demo app.
- **Reference:**
  - [SQL Reference](reference/sql.md) — supported data types, expressions, DDL, queries, DML, `COPY`,
    transactions, and RizzDB-native extensions.
  - [PostgreSQL Compatibility](reference/postgresql-compatibility.md) — wire protocol, verified
    drivers/ORMs, unsupported/partial PG features, behavioral differences, `pg_catalog`, and
    `SQLSTATE` codes.
  - [Server CLI & Metrics](reference/server-cli.md) — CLI flags, environment variables, HTTP
    endpoints, and Prometheus metrics.

Looking for engine internals or contributor docs? See [Engine Internals](../internals/README.md).
