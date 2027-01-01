# RizzDB User Documentation

Everything you need to evaluate, build on, and operate RizzDB.

## Start Here

| Document | What You'll Learn |
| --- | --- |
| **[Quickstart](quickstart.md)** | Start a local server, create row/column tables and indexes, and run transactional, analytical, and full-text queries. |
| **[Concepts & Fit](concepts.md)** | How RizzDB unifies OLTP, analytics, and search, when it fits your workload, and how it compares to alternatives. |

## Guides

| Guide | Topics |
| --- | --- |
| **[Connecting to RizzDB](guides/connecting.md)** | Connection URIs, TLS/SCRAM, `psql`, Python, TypeScript, Go, and Rust drivers/ORMs, pooling, transactions, and `COPY`. |
| **[Data Modeling](guides/data-modeling.md)** | Choosing `row` vs. `column` storage, ordered/partial/expression indexes, bitmap facets, BM25 full-text search, and `JSONB`. |
| **[Operating `rizzdb-server`](guides/operating.md)** | Authentication, TLS, `--readonly-user`, health probes, graceful shutdown, containers/`deploy/`, backups, and integrity verification. |
| **[Embedded Rust API](guides/embedded-rust.md)** | Running `rizzdb` in-process for integration tests and single-binary Rust services. |
| **[Demo E-Shop Deployment](guides/demo-shop.md)** | Seeding datasets and running or deploying the 1M-product demo application. |

## Reference

| Reference | Scope |
| --- | --- |
| **[SQL Reference](reference/sql.md)** | Supported data types, operators, built-in functions, DDL, queries, DML, `COPY`, transactions, and RizzDB extensions. |
| **[PostgreSQL Compatibility](reference/postgresql-compatibility.md)** | Wire protocol, verified drivers/ORMs, unsupported/partial PG delta, behavioral differences, `pg_catalog`, and `SQLSTATE` codes. |
| **[Server CLI & Metrics](reference/server-cli.md)** | Subcommands, grouped CLI flags, environment variables, HTTP endpoints, and Prometheus metric families. |

---

Looking for engine internals or contributor docs? See [Engine Internals](../internals/README.md).
