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

**Positioning ([docs/positioning.md](docs/positioning.md)):** RizzDB targets cloud applications as
a **single-node-first, PostgreSQL-compatible hosted database server** (`rizzdb-server`) that
replaces multi-database stacks (PostgreSQL + Elasticsearch/Meilisearch + ClickHouse/DuckDB + CDC
glue) with one transactional engine. Its in-process embedded mode (`rizzdb`) serves primarily as a
fast, container-free tool for local testing and experimentation (and an optional zero-hop deployment
mode for self-contained Rust services), rather than a SQLite replacement.

**The transaction commits logical changes; physical storage materializes them**
([ADR-0035](docs/adr/0035-resident-projections-retired.md)):

- **One transactional core:** snapshot isolation with first-committer-wins
  ([ADR-0005](docs/adr/0005-snapshot-isolation-first-committer-wins.md)), a logical WAL with group
  commit ([ADR-0023](docs/adr/0023-group-commit-and-watermarks.md)), and online backup
  ([ADR-0040](docs/adr/0040-online-backup.md)).
- **Per-table authoritative storage:** chosen at table creation (`row` or `column` LSM;
  [ADR-0014](docs/adr/0014-lsm-row-store.md), [ADR-0015](docs/adr/0015-column-primary-tables.md),
  [ADR-0034](docs/adr/0034-column-run-format-v2-and-no-merge-scan.md)). Column-primary runs select
  per-chunk typed encodings (`FOR`, `RLE`, `Delta2`, `FloatXor`, `DICT`, `FSST`, `DICT_FSST`,
  `JsonShredded`) via an Analyze-then-Encode pass, with LZ4/delta entries compression and
  direct-run `bulk_load` + `Executor`-parallel encoding ([ADR-0051](docs/adr/0051-direct-run-bulk-load-and-executor-based-parallel.md)).
  A table is its own authority and is not stored twice.
- **Semi-structured JSON:** validated canonical `JSON` columns with automatic dynamic subcolumn
  shredding (`JsonShredded`), per-subcolumn zone maps, SQL path operators (`->`, `->>`, `col.key`,
  `JSON_TEXT`/`JSON_INT`/`JSON_FLOAT`/`JSON_BOOL`, `CAST`), JSON path bitmap & full-text indexes,
  and disjunctive JSON facets
  ([ADR-0049](docs/adr/0049-json-dynamic-subcolumns-sql-path-expressions-and.md)).
- **Secondary access paths:**
  - **Ordered indexes** (1–16 columns, per-column `ASC`/`DESC`, optional `UNIQUE`) stored as table
    trees with online builds and `ORDER BY ... LIMIT` pushdown
    ([ADR-0029](docs/adr/0029-ordered-secondary-indexes-as-table-trees.md),
    [ADR-0030](docs/adr/0030-online-index-build-and-representation-drops.md)).
  - **Bitmap / facet indexes** (1–16 positions, optional numeric bands, `BANDS (...)`, or dynamic
    JSON paths) for disjunctive faceted counts and bitmap-prefiltered scans; a facet request's range
    on a banded column is answered by its bands
    ([ADR-0008](docs/adr/0008-bitmap-index-candidate-superset.md),
    [ADR-0032](docs/adr/0032-filtered-facet-counts-and-bitmap-selection.md),
    [ADR-0033](docs/adr/0033-multi-column-bitmap-indexes-and-bands.md),
    [ADR-0044](docs/adr/0044-a-facet-request-s-range-answered-by-a-banded.md)).
  - **Persistent full-text indexes** (`CREATE INDEX ... USING FULLTEXT`, over `TEXT` and `JSON`
    columns) backed by lazy disk-backed blocked term dictionaries with per-block Bloom filters,
    roaring bitmaps, exact Block-Max WAND BM25 ranking, plural stemming, Latin diacritics folding
    (including Turkish `İ`/`ı`), non-Latin Unicode tokenization (Cyrillic, Greek, Arabic, and
    whitespace-delimited CJK; dictionary-based unspaced CJK word segmentation is out of scope),
    hyphen folding, automaton-guided typo search, facet-query integration, and SQL `fts_match` /
    `MATCH ... AGAINST` / `bm25()` pushdown
    ([ADR-0046](docs/adr/0046-persistent-full-text-indexes-and-lazy-disk.md),
    [ADR-0052](docs/adr/0052-sql-full-text-search-predicates-and-bm25-ranking.md)).

```sql
CREATE TABLE products (
    id INT PRIMARY KEY,
    name TEXT NOT NULL,
    category_id INT NOT NULL,
    brand TEXT NOT NULL,
    price_cents INT NOT NULL,
    specs JSON NOT NULL
) WITH (storage = 'column');

CREATE INDEX idx_products_cat_price ON products USING ORDERED (category_id ASC, price_cents DESC, id ASC);
CREATE INDEX idx_products_facets    ON products USING BITMAP
    (category_id, brand, price_cents BANDS (2000, 5000, 10000, 20000));
CREATE INDEX idx_products_fts       ON products USING FULLTEXT (name, brand, specs);

SELECT id, name, bm25() AS score
FROM products
WHERE fts_match('oled ultrabook')
ORDER BY bm25() DESC
LIMIT 20;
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
| `rizzdb` | Public embedded facade (`Database`, `Connection`, `PreparedStatement`, `DatabaseMetrics`, `QueryMemoryPool`, `profile`, `bulk_load`; optional default-on `events` feature, zero TLS/server deps, [ADR-0050](docs/adr/0050-minimal-runtime-dependency-surface-and-optional.md)) |
| `rizzdb-server` | Standalone PostgreSQL v3.0 wire protocol server library & `rizzdb-server` binary (Extended Query, optional `tls` via `rustls`, auth, gated `BACKUP TO` and `CHECKPOINT`/`COMPACT`, HTTP `/metrics` endpoint) layered above `rizzdb` ([ADR-0041](docs/adr/0041-foundation-crate-and-index-crate.md), [ADR-0054](docs/adr/0054-sql-checkpoint-and-compact-maintenance.md)) |
| `rizzdb-core` | Core identifiers, schemas, types, values, canonical JSON, encoded keys, columnar batches, query AST, errors, and per-query profiling (`profile` behind `EXPLAIN ANALYZE`) |
| `rizzdb-log` | Durability: `Vfs` / `SimVfs`, logical WAL, manifests, checkpointer, and crash recovery |
| `rizzdb-lsm` | Row-primary and column-primary LSM trees, row groups, typed chunk compression (`FOR`/`RLE`/`Delta2`/`FloatXor`/`DICT`/`FSST`/`DICT_FSST`/`JsonShredded`), LZ4/delta entries, Bloom filters, sharded block cache, flushes, compaction, and columnar scans |
| `rizzdb-base` | Concurrency primitives (`loom` switch, lock ranks, clocks, `RootCell`, commit stream) |
| `rizzdb-index` | Ordered-index encoding, persistent roaring bitmap/facet and JSON-path bitmap indexes, and inverted full-text index |
| `rizzdb-txn` | MVCC engine (`Engine`, `Session`, `Txn`), group-commit pipeline, direct-run `bulk_load`, `Executor` worker pool, background maintenance, DDL, index lifecycle, FTS/JSON-bitmap stores, checkpoints, and online backup |
| `rizzdb-sql` | Pure zero-dependency SQL frontend (`lexer`, `parser`, `describe`, `binder`, `LogicalPlan` IR) depending solely on `rizzdb-core` ([ADR-0041](docs/adr/0041-foundation-crate-and-index-crate.md)) |
| `rizzdb-query` | Optimizer, cost-based planner, streaming operators, vectorized expression evaluation, hash/key-lookup joins, facet/FTS/JSON-subcolumn execution, shared `QueryMemoryPool`, and SQL executor over `rizzdb-sql` |
| `rizzdb-http` | Shared zero-dependency bounded HTTP/1.1 transport crate (`HttpServer`, byte-bounded line/header/body readers, connection cap, keep-alive timeouts, query/percent decoding) used by `rizzdb-events`, `rizzdb-otel`, and `rizzdb-demo-shop` ([ADR-0041](docs/adr/0041-foundation-crate-and-index-crate.md)) |
| `rizzdb-events` | `bitmapist`-style roaring event & cohort analytics crate (striped write locks, lazy bucket cache) and HTTP JSON server |
| `rizzdb-otel` | Self-contained OpenTelemetry observability backend (OTLP/HTTP JSON ingest on column-primary tables, TTL retention) and disk-served Preact Monitoring UI ([ADR-0047](docs/adr/0047-column-primary-opentelemetry-observability-crate.md), [ADR-0048](docs/adr/0048-shared-preact-frontend-compiling-to-embedded.md)) |
| `rizzdb-demo-shop` | Self-contained Demo E-shop over embedded `rizzdb`, `rizzdb-events`, and `rizzdb-otel` with shared Preact Storefront & Admin UI served from `web/dist/` (`--assets-dir` / `RIZZDB_ASSETS_DIR`) |
| `rizzdb-bench` | Experiment, crash-loop, and benchmark harness (`rizzdb-experiment`, `rizzdb-memory`, `rizzdb-sqlbench`) |
| `tests/model`, `tests/seed` | Normative single-threaded MVCC reference model and deterministic test seeds (`RIZZDB_SEED`) |
| `fuzz` | `cargo-fuzz` targets and committed seed corpora (`fuzz/corpus/`) for SQL, `pgwire`, HTTP, and all on-disk storage/index/WAL/manifest decoders |
| `tools/xtask` | Rust source lints (`check-disallowed`) and line counting (`count-lines`) |

## Correctness & Verification

- **Reference model, differentials & SI concurrency checker:** randomized `tests/model` histories
  (including `BulkLoad`, `FtsIndex`, `JsonBitmapIndex`, `JsonShredded`, and dynamic table DDL),
  black-box multi-thread Snapshot Isolation history checks, and SQL queries (`sqllogictest` +
  seed-driven grammar SQLite/`ScanOnlyReader` differentials) checked across `Reference`, `Lsm`, and
  `Column` storage and all access paths.
- **Decoder & wire-protocol fuzzing:** `fuzz/` targets (`sql_frontend`, `pgwire_protocol`,
  `http_request`, `lsm_run`, `fts_decoder`, `jbm_decoder`, `idx_decoder`, `wal_decoder`,
  `manifest_decoder`) with committed seed corpora replayed deterministically in `tests/fast` and
  fuzzed under `--profile release-checked` in `nightly.yml` (`scripts/fuzz-smoke.py`).
- **Deterministic crash loops & `SimVfs` fault injection:** single- and multi-writer
  crash/recover/continue cycles (concurrent group commit + `bulk_load` + DDL + `checkpoint`),
  synced-data bit rot, persistent `ENOSPC`, and create/rename/read/open faults on `SimVfs`, plus
  scheduled 300-run crash campaigns (`crash-campaign.yml`).
- **Concurrency models:** `loom` permutation-counted models across `rizzdb-log`, `rizzdb-index`,
  `rizzdb-lsm`, and `rizzdb-txn` covering WAL durability/retire holds, block/row caches, commit
  pipeline & `bulk_gate`, snapshot registry, online index builds, backup holds, and engine close.
- **Stress & cross-OS configs:** full workspace runs under tiny LSM thresholds
  (`RIZZDB_LSM_TINY=1`), column-primary default (`RIZZDB_STORAGE=column`), `pg-drivers` E2E, and
  `macos-latest` socket/VFS smoke.

Commands and CI gates are documented in [AGENTS.md](AGENTS.md).

## Documentation Map

- **Positioning & competitive landscape:** [docs/positioning.md](docs/positioning.md) (hosted
  server target, embedded DX role, alternatives, differentiation, and PG+extensions evaluation plan)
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
