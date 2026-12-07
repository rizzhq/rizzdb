# RizzDB

**An experimental single-node storage, transaction, and query engine in Rust, built around one MVCC
core and per-table physical storage.**

> **Status: experimental, not production-ready.** There is no stable on-disk format and no stable
> API (older database directories are refused at open). For what is built, in progress, and planned,
> see the single-source-of-truth [roadmap](docs/roadmap.md).
>
> **Live demo:** [demo.rizzdb.com](https://demo.rizzdb.com) — 1M-product e-shop running embedded
> RizzDB + event/cohort analytics inside a 512 MiB Cloud Run container
> ([deployment notes](docs/deploy-demo-shop.md)).

## Vision & Core Thesis

One database that handles transactional OLTP, columnar analytics, faceted filtering, full-text
search, and event/cohort analytics on **one MVCC transactional core** instead of several
synchronized systems.

**The transaction commits logical changes; physical storage materializes them**
([ADR-0035](docs/adr/0035-resident-projections-retired.md)):

- **One transactional core:** snapshot isolation with first-committer-wins
  ([ADR-0005](docs/adr/0005-snapshot-isolation-first-committer-wins.md)), a logical WAL with group
  commit ([ADR-0023](docs/adr/0023-group-commit-and-watermarks.md)), and online backup
  ([ADR-0040](docs/adr/0040-online-backup.md)).
- **Per-table authoritative storage:** chosen at table creation (`row` or `column` LSM;
  [ADR-0014](docs/adr/0014-lsm-row-store.md), [ADR-0015](docs/adr/0015-column-primary-tables.md),
  [ADR-0034](docs/adr/0034-column-run-format-v2-and-no-merge-scan.md)). A table is its own
  authority and is not stored twice.
- **Secondary access paths:**
  - **Ordered indexes** (1–16 columns, optional `UNIQUE`) stored as table trees with online builds
    and `ORDER BY ... LIMIT` pushdown ([ADR-0029](docs/adr/0029-ordered-secondary-indexes-as-table-trees.md),
    [ADR-0030](docs/adr/0030-online-index-build-and-representation-drops.md)).
  - **Bitmap / facet indexes** (1–16 positions, optional numeric bands, `BANDS (...)`) for
    disjunctive faceted counts and bitmap-prefiltered scans; a facet request's range on a banded
    column is answered by its bands ([ADR-0008](docs/adr/0008-bitmap-index-candidate-superset.md),
    [ADR-0032](docs/adr/0032-filtered-facet-counts-and-bitmap-selection.md),
    [ADR-0033](docs/adr/0033-multi-column-bitmap-indexes-and-bands.md),
    [ADR-0044](docs/adr/0044-a-facet-request-s-range-answered-by-a-banded.md)).
  - **Persistent full-text indexes** (`CREATE FULLTEXT INDEX`) backed by lazy disk-backed blocked
    term dictionaries, roaring bitmaps, BM25 ranking, plural stemming, hyphen folding, typo
    fallback, and facet-query integration
    ([ADR-0046](docs/adr/0046-persistent-full-text-indexes-and-lazy-disk.md)).

```sql
CREATE TABLE products (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    category_id INT NOT NULL,
    brand TEXT NOT NULL,
    price_cents INT NOT NULL
) WITH (storage = 'column');

CREATE INDEX idx_products_cat_price ON products USING ORDERED (category_id, price_cents, id);
CREATE INDEX idx_products_facets    ON products USING BITMAP
    (category_id, brand, price_cents BANDS (2000, 5000, 10000, 20000));
CREATE FULLTEXT INDEX idx_products_fts ON products (name, brand);
```

## Non-Negotiable Invariants

1. **Snapshot equivalence.** Every supported access path returns the same logical result for a
   given snapshot.
2. **Atomic commit publication.** A committed transaction becomes visible as a whole in strict
   commit order.
3. **Durable recovery.** Every reported durable commit survives the declared failure model and
   reconstructs from authoritative storage.
4. **Stable logical identity.** `RowId` never depends on file offset, page address, or column
   position.
5. **Explicit representation coverage.** Derived indexes declare their snapshot coverage and answer
   `NotCovered` outside it.
6. **Safe reclamation.** Compaction and version GC never discard data needed by an active snapshot,
   backup, or index build.
7. **Deterministic index lifecycle.** Index builds and catch-up replay are idempotent and become
   query-visible only at a valid publication boundary.

## Workspace Crates

| Crate | Role |
| --- | --- |
| `rizzdb` | Public embedding facade (`Database`, `Connection`, `PreparedStatement`, `QueryMemoryPool`, `profile`) and standalone PostgreSQL v3.0 wire server (`rizzdb-server`) |
| `rizzdb-core` | Core identifiers, schemas, types, values, encoded keys, columnar batches, errors, and the per-query profile (`profile`: counters and exclusive phase times behind `EXPLAIN ANALYZE`) |
| `rizzdb-log` | Durability: `Vfs` / `SimVfs`, logical WAL, manifests, checkpointer, and crash recovery |
| `rizzdb-lsm` | Row-primary and column-primary LSM trees, row groups, Bloom filters, sharded block cache, flushes, compaction, and columnar scans |
| `rizzdb-base` | Concurrency primitives (`loom` switch, lock ranks, clocks, `RootCell`, commit stream) |
| `rizzdb-index` | Ordered-index encoding, persistent roaring bitmap/facet indexes, and inverted full-text index |
| `rizzdb-txn` | MVCC engine (`Engine`, `Session`, `Txn`), group-commit pipeline, background maintenance, DDL, index lifecycle, FTS store, checkpoints, and online backup |
| `rizzdb-query` | Logical plan IR, optimizer, cost-based planner, streaming operators, hash/key-lookup joins, facet/FTS execution, shared `QueryMemoryPool`, and zero-dependency SQL frontend |
| `rizzdb-events` | `bitmapist`-style roaring event & cohort analytics crate and HTTP JSON server |
| `rizzdb-otel` | Self-contained OpenTelemetry observability backend (OTLP/HTTP JSON ingest on column-primary tables, TTL retention) and Monitoring UI |
| `rizzdb-demo-shop` | Self-contained Demo E-shop over embedded `rizzdb`, `rizzdb-events`, and `rizzdb-otel` |
| `rizzdb-bench` | Experiment, crash-loop, and benchmark harness (`rizzdb-experiment`, `rizzdb-memory`) |
| `tests/model`, `tests/seed` | Normative single-threaded MVCC reference model and deterministic test seeds (`RIZZDB_SEED`) |
| `tools/xtask` | Rust source lints (`check-disallowed`) and line counting (`count-lines`) |

## Correctness & Verification

- **Reference model & differentials:** randomized histories and SQL queries (`sqllogictest` +
  SQLite/model differentials) checked across `Reference`, `Lsm`, and `Column` storage and all
  access paths.
- **Deterministic crash loops:** crash/recover/continue cycles on `SimVfs`.
- **Concurrency models:** `loom` tests for the commit pipeline and concurrent index structures.
- **Stress configs:** full workspace runs under tiny LSM thresholds (`RIZZDB_LSM_TINY=1`) and
  column-primary default (`RIZZDB_STORAGE=column`).

Commands and CI gates are documented in [AGENTS.md](AGENTS.md).

## Documentation Map

- **Roadmap, issues and decisions:** [docs/roadmap.md](docs/roadmap.md) (the milestones),
  [docs/issues/](docs/issues/README.md), [docs/adr/](docs/adr/README.md); history in
  [docs/archive/](docs/archive/)
- **Architecture decisions:** [docs/adr/README.md](docs/adr/README.md)
- **Development process & workflows:** [docs/development-process.md](docs/development-process.md)
  and [AGENTS.md](AGENTS.md)
- **Benchmarks & GCP measurement host:** [docs/experiments/comparison-table.md](docs/experiments/comparison-table.md)
  and [docs/bench-gcp.md](docs/bench-gcp.md)
- **Live demo deployment:** [docs/deploy-demo-shop.md](docs/deploy-demo-shop.md)
- **Historical milestone plans (P0–P3):** [docs/archive/](docs/archive/)

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
