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
   Cloud Run container; [Demo E-shop Deployment](deploy-demo-shop.md)).
4. **PostgreSQL wire protocol + in-process Rust API:** Language-agnostic server access in
   production paired with container-free in-process testing and experimentation.

### Existing Measured Evidence (Snapshots, Not Final Verdicts)

- **OLTP & live HTAP over TCP `pgwire` vs. PostgreSQL 16 (caveated small-scale snapshot)**
  ([Cross-DB E-shop Benchmark](experiments/eshop-crossdb-results.md),
  [Multi-Domain Performance Audit](experiments/perf-audit-2026-12.md)): On an early shared-CI
  snapshot (`2,000` products / `200` ops, with PostgreSQL 16 in Docker and RizzDB native on
  loopback — not a same-container apples-to-apples production benchmark), RizzDB recorded lower
  p50 on 6 of 7 e-shop scenarios and faster live HTAP dashboard queries without ETL. For an
  equal-container (`2g RAM / 2 CPU`) comparison at `400k` rows against PostgreSQL 16 and
  PostgreSQL + extensions, see [RizzDB vs. PostgreSQL + Extensions](experiments/pg-extensions-eval.md).
- **Full-text search & facets** ([Multi-Domain Performance Audit](experiments/perf-audit-2026-12.md),
  [MS-0015](milestones/0015-full-text-search-and-facets-at-tantivy-scale.md)): Tens to hundreds of
  times faster than PostgreSQL GIN and SQLite FTS5, and competitive with or faster than Tantivy on
  multi-term BM25 + disjunctive facet counts.
- **Analytic scans & writes** ([Engine Read Comparison](experiments/engine-comparison.md),
  [GCE Standing Comparison Run](experiments/issue-13-results.md)): Column-primary scans land within
  1.0–2.1× of single-threaded DuckDB (10–250× ahead of SQLite) while multi-writer group commit
  sustains 37k–45k durable single-row commits/s at ~2 ms p99.

## Gaps to Close for Production Positioning

To move from **Alpha (pre-1.0)** to production-ready v1.0 deployments against PostgreSQL (and
PostgreSQL + extensions), RizzDB still needs:

- **Analytical scaling ([MS-0010](milestones/0010-scaling-on-one-node-and-beyond.md)):**
  Multi-core parallel morsel execution, SIMD/packed scan filters, multi-way join reordering, and
  idle row-group regrouping.
- **Hosted server operations & decoupled cloud demo ([MS-0024](milestones/0024-production-hosted-server-ops-and-decoupled-cloud.md)):**
  Kubernetes `/healthz`/`/readyz` probes, graceful `SIGTERM` shutdown, production container image,
  cloud backup/restore integration, and running the cloud demo against standalone `rizzdb-server`
  over `pgwire`.
- **Real-world application benchmarks ([MS-0035](milestones/0035-real-world-application-workloads-analytics-and.md)):**
  End-to-end schema and query validation against reference PostgreSQL + ClickHouse / OpenSearch
  stacks (Plausible, PostHog, Langfuse, Mastodon, ClickBench).
- **Format stability & cloud durability ([MS-0025](milestones/0025-production-durability-ha-and-replication.md)):**
  Frozen, versioned on-disk format with cross-version upgrade paths, primary-follower replication /
  HA, and continuous WAL archiving with point-in-time recovery (PITR) on top of existing online
  backup.

## Evaluation Agenda: RizzDB vs. PostgreSQL + Extensions

Because **PostgreSQL + extensions** (not vanilla PostgreSQL alone) is the most realistic alternative
a cloud engineering team would adopt today, we benchmarked RizzDB head-to-head against PostgreSQL 16,
**ParadeDB (`pg_search 0.28.0`)**, **`pg_duckdb 1.2.2`**, and **`pg_mooncake 0.3.0`** in equal
`2g RAM / 2 CPU` Docker containers on a 400k-row e-shop / SaaS HTAP + Search + JSON workload — see
the full results and methodology caveats (including that its NDCG@10 search relevance check uses a
rule-based synthetic 10-query grader rather than human judgements) in
[RizzDB vs. PostgreSQL + Extensions](experiments/pg-extensions-eval.md) ([ISS-pntd](issues/pntd-benchmark-and-evaluate-rizzdb-vs-postgresql-with.md)).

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
