# RizzDB Documentation

RizzDB is currently **Alpha (pre-1.0)**: the transactional engine, PostgreSQL wire protocol, and
SQL/analytics/search stack are continuously verified, while the on-disk format is not yet frozen
and replication/HA, PITR, and server lifecycle operations remain in progress.

Documentation is organized by reader role so you can jump straight to what you need.

---

## 1. Evaluating RizzDB (Architecture & Product Fit)

For engineers and architects assessing whether RizzDB fits their workload:

- **[Project Overview](../README.md)** — core value proposition, quick start, capabilities, and
  verification summary.
- **[Positioning & Competitive Landscape](positioning.md)** — target workloads, hosted vs.
  embedded model, trade-offs against PostgreSQL + extensions / distributed HTAP / specialist
  stores, and remaining gaps to v1.0.
- **[PostgreSQL Compatibility Matrix](postgresql-compatibility.md)** — supported SQL/wire
  capabilities, PCI scorecard, and catalogued behavioural differences against PostgreSQL 19.
- **Selected Benchmarks:**
  - [Standing comparison table](experiments/comparison-table.md) (vs. PostgreSQL, SQLite, DuckDB,
    ClickHouse)
  - [RizzDB vs. PostgreSQL + search/analytics extensions](experiments/pg-extensions-eval.md)
    (ParadeDB, `pg_duckdb`, `pg_mooncake`)
  - [Cross-DB e-shop HTAP results](experiments/eshop-crossdb-results.md)

## 2. Using RizzDB in an Application

For application developers and operators running `rizzdb-server` or embedding `rizzdb` in Rust:

- **[User Guide](user-guide.md)** — starting and configuring `rizzdb-server` (auth, TLS, timeouts,
  memory bounds, `/metrics`, backup, verification), connecting from PostgreSQL drivers and ORMs,
  using `row`/`column` storage and ordered/bitmap/full-text/JSON indexes, and embedding `rizzdb`
  in Rust.
- **[Operating `rizzdb-server`](server.md)** — production CLI configuration, TLS &
  `SCRAM-SHA-256-PLUS`, `/healthz`/`/readyz`/`/metrics` probes, graceful `SIGTERM` drain,
  non-root container image, and GCS/S3 backup & cold restore.
- **[PostgreSQL Compatibility Matrix](postgresql-compatibility.md)** — exact data type, SQL,
  wire-protocol, and `SQLSTATE` reference.
- **[Demo E-Shop Deployment](deploy-demo-shop.md)** — running the 1M-product demo e-shop on
  Google Cloud Run.

## 3. Contributing to the Engine

For storage, query-engine, server, and verification contributors:

- **[Architecture](architecture.md)** — crate layering, data model, MVCC/group commit, row and
  column LSM storage, secondary indexes, on-disk formats, crash recovery, query execution, and
  verification seams.
- **[Testing & Verification Guide](testing.md)** — verification layers, deterministic simulation
  (`SimVfs`/`SimClock`), differentials, resource/type oracles, fuzzing, sanitizers, and commands.
- **[Production Readiness Rubric & Subsystem Health](readiness-rubric.md)** — 13-subsystem
  partition, calibrated 1–10 BARS readiness/health rubric, and deterministic structural telemetry
  (`cargo xtask health`).
- **[Architecture Decision Records (ADRs)](adr/README.md)** — lasting design, format, and
  contract decisions (`ADR-NNNN`).
- **[Reference Databases](references.md)** — local reference DBs used when comparing algorithms
  and performance.
- **[Cloud Benchmark Host](bench-gcp.md)** & **[Experiments Index](experiments/README.md)** —
  dedicated measurement workflow and raw-result archive.
- **[Experimental Crates](../experimental/README.md)** — exploratory crates isolated from
  production builds (`rizzdb-events`, `rizzdb-otel`, `rizzdb-http`, prototypes).

## 4. Roadmap, Process & Records

For maintainers and coding agents coordinating work:

- **[Roadmap](roadmap.md)** — active milestone, upcoming high-level milestones, backlog, and
  completed milestones.
- **[Development Process](development-process.md)** — delegation, checkpoints, record lifecycle,
  measurements, and tooling conventions (see also the [Agent Guide](../AGENTS.md)).
- **Records:** [Milestones](milestones/README.md) (`MS-NNNN`), [Issues](issues/README.md)
  (`ISS-XXXX`), [Independent Reviews](reviews/README.md), and the
  [Suggestion Box](suggestions.md).
- **[Archive](archive/)** — historical plans, phase logs, and superseded documents (not kept up
  to date).
