# Positioning & Competitive Landscape

## Core Thesis & Target Position

**RizzDB is one database for OLTP, analytics, and search — PostgreSQL wire-compatible.**

Most cloud applications (SaaS products, e-commerce backends, marketplaces, B2B platforms, internal
tools) do not outgrow a single modern server — yet teams routinely end up operating three or four
separate data systems:

- **PostgreSQL** for transactional OLTP,
- **Elasticsearch / Meilisearch / Typesense** for full-text search and faceted filtering,
- **ClickHouse / DuckDB / BigQuery** for dashboards, cohort analytics, and observability,
- **CDC / Kafka / ETL pipelines** solely to keep those copies synchronized.

RizzDB aims to replace that multi-database stack with **one transactional engine** built around a
single MVCC core and per-table authoritative storage (`row` or `column` LSM), eliminating CDC glue,
dual storage, and cross-system eventual consistency.

## Deployment Model: Hosted Server First, Embedded for DX & Testing

- **Production target — hosted database server (`rizzdb-server`):** Production deployments are
  expected to run RizzDB as a managed or self-hosted server speaking the PostgreSQL v3.0 wire
  protocol (`psycopg`, `tokio-postgres`, `sqlx`, etc.). At this layer, Linux/Unix server focus,
  background maintenance workers, a directory-based storage layout, and a multi-megabyte binary are
  natural trade-offs for multi-writer MVCC concurrency, group commit, columnar analytics, and
  integrated search.
- **Role of in-process embedded mode (`rizzdb`):** Embedding RizzDB directly in a process is
  primarily a developer-experience multiplier — enabling fast, self-contained local tests,
  integration suites, and experiments without spinning up Docker containers — and secondarily an
  optional zero-hop deployment mode for single-binary Rust services (such as `rizzdb-demo-shop`).
- **Explicit non-goals (not a SQLite replacement):** RizzDB does not optimize for SQLite's
  client-side niches: single-file portable archives, multi-process shared file locking, kilobyte
  empty-database overhead, or Windows/mobile/WASM client embedding.

## Market Landscape & Alternatives

The industry approaches the "one database instead of several" problem from four directions. Each
carries structural trade-offs:

| Category | Representative Systems | Core Strength | Structural Trade-offs vs. RizzDB's Bet |
| --- | --- | --- | --- |
| **PostgreSQL + Extensions** *(primary practical competitor)* | ParadeDB (`pg_search`), `pg_duckdb`, `pg_mooncake`, Crunchy `pg_lake`, TimescaleDB, Supabase/Neon | Full PostgreSQL SQL, ORM ecosystem, battle-tested operations | Still built on PG's row-oriented heap (`VACUUM`/bloat, 8 KiB pages). Columnar and search extensions often maintain separate synced copies (Parquet/Iceberg/Tantivy) or split planners and visibility boundaries. |
| **Enterprise / Distributed HTAP** | SingleStore, TiDB + TiFlash, Google Cloud AlloyDB, Oracle HeatWave, SAP HANA | Proven HTAP at large scale; SingleStore & TiDB target mixed OLTP/OLAP | Proprietary/expensive (SingleStore, AlloyDB, HeatWave) or heavy distributed multi-service architectures with dual row+column storage (TiDB + TiFlash). Overkill for single-node cloud apps. |
| **Multi-Model Developer DBs** | SurrealDB, MongoDB Atlas (+ Atlas Search) | Ergonomic all-in-one developer story | SurrealDB uses a custom dialect (`SurrealQL`) over KV storage without a vectorized columnar OLAP engine or PG wire. MongoDB Atlas synchronizes separate `mongod` and `mongot`/Lucene processes under the hood, without SQL or columnar storage. |
| **Single-Discipline Specialists** | SQLite / Turso, DuckDB / MotherDuck, ClickHouse, Meilisearch / Tantivy | Best-in-class inside one workload | SQLite/Turso stay single-writer row B-trees; DuckDB is not a high-concurrency OLTP server; ClickHouse is not an ACID transactional checkout engine; search engines are not primary stores. |

## How RizzDB Differentiates

RizzDB targets the gap between **heavy distributed/proprietary HTAP** and **bolted-on PostgreSQL
extensions**:

1. **One authoritative copy per table (no dual storage, no CDC):** Storage layout (`row` or
   `column` LSM) is chosen per table at `CREATE TABLE`. Operational tables can be column-primary
   directly rather than duplicating rows into a separate columnar replica or Parquet sink
   ([ADR-0035](adr/0035-resident-projections-retired.md)).
2. **Unified MVCC Snapshot Equivalence:** Transactional writes, columnar scans, ordered indexes,
   roaring-bitmap facet indexes, dynamic shredded JSON subcolumns (`JsonShredded`), and Block-Max
   WAND full-text indexes all obey one snapshot boundary. A search, facet count, or revenue rollup
   immediately after commit sees exact transactional state with zero sync lag.
3. **Predictable single-node efficiency:** Safe Rust (`#![deny(unsafe_code)]`), LSM compaction
   without PostgreSQL `VACUUM` bloat cliffs, group-commit WAL, explicit query memory pools, and
   tight RAM footprints (e.g., 1M-product e-shop + live OTel + events running inside a 512 MiB
   Cloud Run container; [deploy-demo-shop.md](deploy-demo-shop.md)).
4. **PostgreSQL wire protocol + in-process Rust API:** Language-agnostic server access in
   production paired with container-free in-process testing and experimentation.

### Existing Measured Evidence (Snapshots, Not Final Verdicts)

- **OLTP & live HTAP over TCP `pgwire` vs. PostgreSQL 16**
  ([eshop-crossdb-results.md](experiments/eshop-crossdb-results.md),
  [perf-audit-2026-12.md](experiments/perf-audit-2026-12.md)): RizzDB outperformed PostgreSQL 16 on
  6 of 7 e-shop scenarios (1.3–1.9× lower p50 on transactional workflows, 1.5× higher 16-client
  hot-SKU checkout throughput, and 3.7× faster live HTAP dashboard queries without ETL).
- **Full-text search & facets** ([perf-audit-2026-12.md](experiments/perf-audit-2026-12.md),
  [MS-0015](milestones/0015-full-text-search-and-facets-at-tantivy-scale.md)): Tens to hundreds of
  times faster than PostgreSQL GIN and SQLite FTS5, and competitive with or faster than Tantivy on
  multi-term BM25 + disjunctive facet counts.
- **Analytic scans & writes** ([engine-comparison.md](experiments/engine-comparison.md),
  [issue-13-results.md](experiments/issue-13-results.md)): Column-primary scans land within
  1.0–2.1× of single-threaded DuckDB (10–250× ahead of SQLite) while multi-writer group commit
  sustains 37k–45k durable single-row commits/s at ~2 ms p99.

## Gaps to Close for Production Positioning

To credibly compete with PostgreSQL (and PostgreSQL + extensions) in real cloud deployments,
RizzDB still needs:

- **PostgreSQL compatibility review ([MS-0034](milestones/0034-postgresql-compatibility-review-document-every.md)):**
  Catalogue and decide every behavioural difference from PostgreSQL in supported SQL, `EXPLAIN`,
  and wire-protocol surfaces (`ISS-mqxj`, `ISS-208r`, `ISS-neax`, `ISS-tvpm`, `ISS-yryk`,
  `ISS-hn93`, `ISS-g946`, `ISS-cajm`).
- **Advanced PostgreSQL SQL ([MS-0023](milestones/0023-advanced-sql-views-set-operations-subqueries-and.md)):**
  `VIEW`, `INTERSECT`/`EXCEPT`, `WITH RECURSIVE` (`ISS-hxbe`), window functions (`ISS-tqcm`),
  `RIGHT`/`FULL` outer joins & general correlated subqueries (`ISS-xwph`), `ARRAY`/`unnest` SRFs
  (`ISS-bkqg`), and sequences (`SERIAL`), `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`, and
  `CREATE SCHEMA` (`ISS-6bgk`).
- **Analytical scaling ([MS-0010](milestones/0010-scaling-on-one-node-and-beyond.md)):**
  Multi-core parallel scans (`ISS-0016`), pipelined multi-way joins & join reordering (`ISS-0019`,
  `ISS-0105`), whole-buffer SIMD `LIKE` / zero-copy high-cardinality text `GROUP BY` (`ISS-0146`),
  and idle row-group regrouping (`ISS-0075`).
- **Hosted server operations & decoupled cloud demo ([MS-0024](milestones/0024-production-hosted-server-ops-and-decoupled-cloud.md)):**
  Kubernetes `/healthz`/`/readyz` probes, graceful `SIGTERM` shutdown, GCS backup/restore
  (`ISS-g798`), and decoupling the cloud demo onto standalone `rizzdb-server` over `pgwire`
  (`ISS-gax7`, `ISS-c30j`).
- **Real-world application benchmarks ([MS-0035](milestones/0035-real-world-application-workloads-analytics-and.md)):**
  End-to-end schema and query validation against reference PostgreSQL + ClickHouse / OpenSearch
  stacks (Plausible, PostHog, Langfuse, Mastodon, ClickBench).
- **Format stability & cloud durability ([MS-0025](milestones/0025-production-durability-ha-and-replication.md)):**
  Stable, versioned on-disk format with upgrade paths (`ISS-t5ag`), primary-follower replication /
  HA (`ISS-0021`), and continuous WAL archiving / point-in-time recovery (`ISS-8ytk`) on top of
  existing online backup.

## Evaluation Agenda: RizzDB vs. PostgreSQL + Extensions

Because **PostgreSQL + extensions** (not vanilla PostgreSQL alone) is the most realistic alternative
a cloud engineering team would adopt today, we benchmarked RizzDB head-to-head against PostgreSQL 16,
**ParadeDB (`pg_search 0.28.0`)**, **`pg_duckdb 1.2.2`**, and **`pg_mooncake 0.3.0`** on a 400k-row
e-shop / SaaS HTAP + Search + JSON workload — see the full results and analysis in
[docs/experiments/pg-extensions-eval.md](experiments/pg-extensions-eval.md) (`ISS-pntd`).

Key dimensions tracked in ongoing evaluations against PostgreSQL + extensions:
  1. **Transactional OLTP latency & throughput** under concurrent writers (hot-SKU checkout,
     updates, inserts) — including write-amplification impact of maintaining search/columnar
     extensions.
  2. **Post-write freshness & consistency:** Latency and correctness of full-text search, facet
     counts, and analytical rollups immediately after committed mutations (exposing any async sync
     lag or snapshot divergence).
  3. **Combined HTAP + Search + JSON query performance:** Live dashboard aggregations, disjunctive
     faceted catalog filtering, BM25 ranking, and semi-structured JSON attribute filters running
     concurrently with writes.
  4. **Footprint & operational simplicity:** Total disk usage (heap + WAL + extension
     indexes/Parquet), peak RAM, vacuum/maintenance pauses, and setup/schema complexity.
