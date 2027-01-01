# Concepts & Fit

RizzDB is a single-node transactional database that combines **OLTP**, **columnar analytics**, and
**full-text / faceted search** behind the PostgreSQL wire protocol.

## The Core Idea

Most SaaS, e-commerce, and B2B backends fit comfortably on one modern server — yet teams routinely
run PostgreSQL for transactions, Elasticsearch or Meilisearch for search and facets, ClickHouse or
DuckDB for analytics, and CDC pipelines just to keep those copies synchronized.

RizzDB collapses that stack into one engine built around three properties:

1. **One authoritative copy per table:** At `CREATE TABLE`, you pick `storage = 'row'` (fast point
   lookups and wide-row updates) or `storage = 'column'` (compressed columnar scans, rollups, and
   JSON subcolumn shredding). Tables are never duplicated into separate OLTP and OLAP stores.
2. **One MVCC snapshot everywhere:** Primary-key lookups, columnar scans, ordered indexes,
   roaring-bitmap facet indexes, JSON path filters, and BM25 full-text search all read the exact
   same transaction snapshot. Commit a write and search, facets, and dashboards see it immediately.
3. **Predictable single-node operation:** LSM-based storage avoids PostgreSQL `VACUUM` bloat cliffs,
   explicit memory pools bound query RAM, and group-commit WAL keeps concurrent write latency low.

## Deployment Model

- **Hosted server (`rizzdb-server`) is the primary production target.** Applications connect over
  the PostgreSQL v3.0 wire protocol (`psql`, `psycopg`, `pg`, `pgx`, `sqlx`, SQLAlchemy, Alembic,
  Drizzle) with SCRAM-SHA-256 authentication, TLS, Prometheus metrics, and online backups.
- **In-process embedding (`rizzdb` Rust crate)** is ideal for fast, container-free integration
  tests and optional single-binary Rust services.
- **Explicit non-goals:** RizzDB is not a SQLite replacement (no single-file portable archives,
  multi-process shared file locking, or mobile/WASM embedding) and is not a distributed multi-node
  database.

## How RizzDB Compares to Alternatives

| Alternative | Strength | Trade-off vs. RizzDB |
| --- | --- | --- |
| **PostgreSQL + extensions** *(ParadeDB, `pg_duckdb`, `pg_mooncake`, TimescaleDB)* | Full PostgreSQL dialect, mature operations and ecosystem | Built on PG's row heap (`VACUUM`/bloat); search and columnar extensions often maintain separate synced copies or split planners. |
| **Distributed / Enterprise HTAP** *(SingleStore, TiDB + TiFlash, AlloyDB)* | Horizontal scale and enterprise HA | Proprietary cost or heavy multi-service clusters with dual row+column storage — overkill for single-node apps. |
| **Multi-model developer DBs** *(MongoDB Atlas, SurrealDB)* | All-in-one developer ergonomics | Custom query languages or separate synchronized search processes under the hood without columnar SQL analytics. |
| **Single-discipline specialists** *(SQLite, DuckDB, ClickHouse, Meilisearch)* | Best-in-class in one niche | Still requires combining multiple systems and building CDC sync glue for mixed workloads. |

Reproducible cross-database benchmark scripts (against PostgreSQL 19, DuckDB, and SQLite) are
included in the repository under `scripts/bench/`.

## Current Status & Boundaries (Alpha)

RizzDB is **pre-1.0 Alpha**. Follow the [public roadmap](https://github.com/rizzhq/rizzdb/issues/views/MDQ6VmlldzQ3NDkw)
for current priorities.

| Area | Ready Today | Ahead of v1.0 |
| --- | --- | --- |
| Storage & format | Row and column tables, LSM compaction, crash-safe WAL, offline & background checksum verification | Frozen versioned on-disk format with in-place upgrades |
| Transactions & SQL | ACID Snapshot Isolation, `SELECT ... FOR UPDATE`, transactional DDL, ordered/partial/expression/bitmap/full-text/JSON indexes | Multi-core parallel analytical query execution |
| Ecosystem & security | PostgreSQL v3.0 wire protocol, verified drivers/ORMs, TLS + `SCRAM-SHA-256-PLUS`, `--readonly-user` | Unified single-binary CLI & prebuilt release packages |
| Operations & HA | Kubernetes probes, graceful `SIGTERM` drain, cgroup auto-sizing, Prometheus metrics, online snapshot backups | Primary-follower replication / HA and continuous WAL archiving (PITR) |
