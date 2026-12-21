# RizzDB Roadmap

The direction: the milestone the work is on now, the next ones, and later ones. Each milestone
is a record in [milestones/](milestones/README.md) with its goal, its exit criteria and its
protocol; its issues are in [issues/](issues/README.md) (`milestone: MS-NNNN`). This page is
written by hand and changed when the user moves the work to another milestone.

```bash
scripts/records.py milestone list --all             # every milestone and its state
scripts/records.py issue list --milestone active    # the active milestone's issues
scripts/records.py issue next                       # what to work on
```

## Now

- No active milestone — `MS-0023` closed; choose the next milestone from `## Next` below.

## Next

The next milestones run in this order:

1. [MS-0010 — Single-node analytical scaling](milestones/0010-scaling-on-one-node-and-beyond.md):
   parallel morsel execution, packed validity & RLE/DICT filters (`ISS-0016`), pipelined multi-way
   joins & join reordering (`ISS-0019`), whole-buffer SIMD `LIKE` & zero-copy high-card text
   `GROUP BY` (`ISS-0146`), flat join hash tables (`ISS-0105`), join/`DISTINCT` hash bit-mixing
   (`ISS-0115`), `LIMIT` early-stop on PK range scans (`ISS-0k9k`), and idle regrouping of
   insert-only runs (`ISS-0075`).
2. [MS-0024 — Production hosted-server ops and decoupled cloud demo](milestones/0024-production-hosted-server-ops-and-decoupled-cloud.md):
   `/healthz`/`/readyz` probes, graceful `SIGTERM`, production `Dockerfile`, and GCS backup/restore
   (`ISS-g798`), strict isolation-level/read-only rejection across startup & `SET` (`ISS-dgmp`),
   parked index-coverage wait (`ISS-0077`) & debug-build connection stack bounds (`ISS-0x2n`),
   decouple `demo-shop` + OTel onto standalone `rizzdb-server` over `pgwire` (`ISS-gax7`),
   production GCP deployment (`ISS-c30j`), and operational `docs/server.md`.
3. [MS-0035 — Real-world application workloads: analytics and search stacks on one engine](milestones/0035-real-world-application-workloads-analytics-and.md):
   schemas and query shapes of open-source apps that run PostgreSQL + ClickHouse / OpenSearch
   today (Plausible, PostHog, Langfuse, Mastodon) plus ClickBench, measured on RizzDB against the
   reference databases.
4. [MS-0025 — Production durability, HA, and replication](milestones/0025-production-durability-ha-and-replication.md):
   primary-follower streaming WAL replication (`ISS-0021`), continuous WAL archiving, PITR,
   cross-host restore, RPO/RTO & compaction-pressure drills (`ISS-8ytk`), and on-disk format
   stability / versioning contract & cross-version upgrade transitions (`ISS-t5ag`).

## Later

- Post-v1 unattached backlog (`P3`): single-node partitions (`ISS-0020`), vector ANN & geospatial
  index families (`ISS-0022`), serializable snapshot isolation & optional extension API
  (`ISS-0023`; [MS-0011](milestones/0011-extensions.md) dropped as out of v1 scope), larger-than-
  memory / LTO benchmarks (`ISS-0018`), embedded range-scan cache (`ISS-0029`), long `IN` list
  parser & ordered range-stop optimizations (`ISS-0108`, `ISS-p2qz`), and stateful property-test
  pilot (`ISS-hktr`).

## Done

- [MS-0001](milestones/0001-p0-storage-correctness-prototype.md) to
  [MS-0004](milestones/0004-p3-consolidation.md): P0–P3, from the storage prototype to the
  consolidated HTAP engine; [MS-0005](milestones/0005-p4-query-engine-and-server.md) (P4) was
  dropped for this plan. Their plans and decision logs are in [archive/](archive/).
- [MS-0006 — The demo on Cloud Run is fast and robust](milestones/0006-demo-fast-and-robust.md):
  closed on 2026-12-04; four of five criteria met, the cold start missed by one start of 60.
- [MS-0008 — Measured against PostgreSQL, SQLite and DuckDB](milestones/0008-measured-against-postgresql-sqlite-and-duckd.md):
  closed on 2026-12-06; C1–C5 met across scans, serving, writes, 32-writer group commit, and
  mixed loads against DuckDB, SQLite, and ClickHouse (PostgreSQL standing table ISS-0013
  moved to MS-0007).
- [MS-0007 — Real clients over the wire](milestones/0007-real-clients-over-the-wire.md):
  closed on 2026-12-06; E1–E5 met (pgwire Extended Query + TLS/auth/timeouts/backup/metrics
  verified with `psycopg`, `tokio-postgres`, and `sqlx`; `Session::read_at`/`sync`; SQL
  expression aggregates & `IF NOT EXISTS`; and GCE standing comparison table against PG 15.20,
  SQLite 3.46.0, and DuckDB v1.5.6/v1.1.3).
- [MS-0012 — Observability and OTel analytics with Monitoring UI](milestones/0012-observability-and-otel-analytics-with-monitoring.md):
  closed on 2026-12-06; E1–E4 met (`rizzdb-otel` OTLP/HTTP JSON ingest on column-primary tables,
  retention, GCP Monitoring-style UI, and live demo-shop dogfooding at `/monitoring`).
- [MS-0013 — Complete e-shop with administration and cross-DB benchmark](milestones/0013-complete-e-shop-with-administration-and-cross-db.md):
  closed on 2026-12-06; E1–E4 met (complete e-shop storefront + 6-tab `/admin` console over
  live RizzDB tables, verified under hot-SKU contention and Playwright walkthrough, plus 3-way
  cross-DB benchmark against PostgreSQL 16 and SQLite WAL with `results_agree = true`).
- [MS-0017 — Demo polish, engine Top-N lookup join, and Preact UI](milestones/0017-demo-polish-engine-top-n-lookup-join-and-preact.md):
  closed on 2026-12-08; E1–E4 met (streaming Top-N PK lookup join, OTel root-span & Telemetry Dock
  UX, DB-backed FTS suggest & keyset pagination, shared Preact + TypeScript + Vite UI).
- [MS-0014 — Performance quick wins, storage compression and footprint](milestones/0014-performance-quick-wins-storage-compression-and.md):
  closed on 2026-12-08; E1–E5 met on local release builds (1M OLAP disk 3.36× smaller column at
  84.5 MiB and 3.89× smaller row at 98.1 MiB via FSST/RLE/LZ4/prefix compression, `DESC` ordered
  indexes `catalog_filter` 0.30 ms, `MIN`/`MAX` 0.15–0.21 ms, pgwire `IN (50)` 0.65 ms, CTE
  pushdown, and 49× fewer cold cluster `file_reads`; optional GCP closeout run waived).
- [MS-0018 — Cooldown: stability, dependency audit, architecture review, and codebase hygiene](milestones/0018-cooldown-stability-dependency-audit-architecture.md):
  closed on 2026-12-09; E1–E6 met (11/11 issues done: 0 known flakes + 2 P0 safety/budget fixes
  `ISS-q8k5` & `ISS-5j6j`, local `--pre-push` 316.4 s → 131.1 s with 0 slow tests, 88 → 20
  integration test binaries, external crates 130 → 102 with 0 Linux proc-macros and optional
  `tls`/`events` via `ADR-0050`, `ADR-0051` backfilled, ~8.8k LOC pruned, and Tier-1 production
  plus top-3 test monoliths split).
- [MS-0015 — Full-text search and facets at Tantivy scale](milestones/0015-full-text-search-and-facets-at-tantivy-scale.md):
  closed on 2026-12-09; E1–E5 met (4/4 issues done, zero new deps: lazy `.fts` v4 with 1024-bit
  per-block Bloom filters & `Lev1Automaton`, $O(\text{terms})$ incremental updates `0.056 ms/doc`
  (155× faster), exact Block-Max WAND BM25 `0.062 ms` broad / `0.336 ms` FTS+facets beating
  Tantivy, SQL `fts_match`/`MATCH ... AGAINST`/`bm25()` over embedded SQL & pgwire via `ADR-0052`,
  and verified live on 1M-product `rizzdb-demo-shop`).
- [MS-0016 — Observability OTel rollups, ingest and time-series compression](milestones/0016-observability-otel-rollups-ingest-and-time.md):
  closed on 2026-12-09; E1–E4 met (3/3 issues done, zero new deps: SQL-pushed OTel rollups
  cutting Probe D1 `overview` warm p50 from `173.2 ms` to `7.315 ms`, batched direct-engine OTLP
  ingest + zero-alloc FTS commit path reaching `54.2k / 50.0k / 87.6k rec/s`, adaptive WAL
  preallocation cutting fresh small-DB WAL from `32.0 MiB` to `2.00 MiB`, and pure-Rust `Delta2` /
  `FloatXor` + Format-4 key/index delta compression cutting non-WAL density from `138 B/rec` to
  `46.6 B/rec`, verified live on `rizzdb-demo-shop`).
- [MS-0019 — Production hardening: correctness, resource bounds & architecture consolidation](milestones/0019-production-hardening-correctness-resource-bounds.md):
  closed on 2026-12-10; E1–E4 met (11/11 issues done: direct `bulk_load`, `RowCache` SeqCst/loom,
  `JsonShredded`/`JsonBitmap`, `.fts`/`.jbm` under `ManifestV2`, SQL memory/deadline bounds,
  `Database::close` + `pgwire`, FTS recall, unified `LogicalPlan` + `rizzdb-sql`, `rizzdb-server`,
  `rizzdb-http` across 18-crate enforced DAG, WAL `O_RDONLY`, atomic `DROP TABLE` reclamation,
  SHA-pinned CI + non-root Docker, Format-4 header CRC32C, and 100% green hosted `ci.yml` +
  `nightly.yml` + `crash-campaign.yml`).
- [MS-0009 — Verification gaps closed](milestones/0009-verification-gaps-closed.md):
  closed on 2026-12-11; E1–E5 met (8/8 issues done: 0 manual `[profile.ci]` exclusions & `69.8 s`
  warm `--pre-push`, SQL `CHECKPOINT`/`COMPACT` via `ADR-0054`, randomized SQLite + scan-only SQL
  differential & never-panics oracle, 9 fuzz targets with CI corpus replay + scheduled
  `crash-campaign.yml` + `pg-drivers` & `macos-smoke` in `nightly.yml`, 64 MiB manifest / streaming
  WAL / row-group / value-code / `memory_budget` caps + L0 slowdown + durable `IndexFailed` +
  dirty-set shedding, extended `tests/model` + SI concurrency checker + multi-writer crash loop +
  `SimVfs` bit-rot/`ENOSPC`/faults + `55` `loom` models across 4 crates, and 100% green hosted
  `ci.yml`, 7/7 `nightly.yml`, and 300-run `crash-campaign.yml`).
- [MS-0021 — Review P0 fixes, core correctness and server hardening](milestones/0021-review-p0-fixes-core-correctness-and-server.md):
  closed on 2026-12-11; all 6 issues done (`ISS-0zdm` row `GROUP BY` dict-extra & column `LIKE`
  512-row rank panics, `ISS-t4bf` `SimVfs` sync-survived fault & `bulk_load` poisoning/reporting via
  `ADR-0051`, `ISS-rsef` `DROP INDEX` vs. compaction race / missing-WAL / backup WAL CRC,
  `ISS-d3zt` `SCRAM-SHA-256` default auth & safe server defaults via `ADR-0055` + demo admin API
  auth/bounds, `ISS-njcv` exact `DECIMAL` literals / `TxnSavepoint` statement rollback / SQL
  validation / streaming join `statement_timeout`, and `ISS-57jg` push-gate compaction/CRC
  mutation killers, 4,500-row wide SQL differential, `PROPTEST_CASES=256` fix, and doc alignment),
  verified with 7/7 green `nightly.yml` (`48792304922`).
- [MS-0020 — PostgreSQL core SQL, poolers, and ORM compatibility](milestones/0020-postgresql-sql-and-orm-compatibility.md):
  closed on 2026-12-11; E1–E4 met (all 8 issues done: streaming pgwire `DataRow` & pooler commands
  with `sqlx::PgPool`/`psycopg_pool`, `COPY FROM STDIN` `6.33×`/`6.42×` faster than 500-row
  `INSERT` batches, 128-bit `DECIMAL` arithmetic & date/scalar functions, `INSERT ... SELECT` /
  `DEFAULT` / `CHECK` / `SAVEPOINT` via `ADR-0056`, `ON CONFLICT` & `RETURNING`, MVCC `FOREIGN KEY`
  enforcement, virtual `pg_catalog`/`information_schema` overlay via `ADR-0057` & `psql 16`
  introspection, repeatable 6-suite ORM harness `scripts/verify-orm-compat.py` passing 149/0 across
  SQLAlchemy upstream+ORM, Drizzle, `sqlx`, `psql`, and `psycopg`, plus `O_NONBLOCK` streaming and
  synchronous empty-table `UNIQUE` index fixes), verified with 7/7 green `nightly.yml`
  (`48861088559`).
- [MS-0026 — PostgreSQL correctness, isolation, and differential verification](milestones/0026-postgresql-correctness-isolation-and.md):
  closed on 2026-12-12; E1–E4 met (all 11 issues done: 6 P0 SQL integrity & isolation fixes
  `ISS-6y3w` exact `DECIMAL` predicates, `ISS-7yc5` symmetric concurrent `FOREIGN KEY` key-ref
  coordination via `ADR-0017`, `ISS-epex` `TRUNCATE` constraint preservation, `ISS-taen` upsert
  proposed-row validation & `21000` cardinality, `ISS-xymt` atomic `CREATE TABLE` + `UNIQUE`
  publication via WAL v6 / `ADR-0056`, and `ISS-yebh` `CHECK` binding across `RENAME COLUMN`, plus
  5 P1 parity items: 38-digit 128-bit `DECIMAL` via `ADR-0026`, PG `ORDER BY` `NULL` ordering &
  `NULLS FIRST`/`LAST` via `ADR-0029`, `2201B` regex validation & PG scalar operators, `pgwire`
  binary `NUMERIC` codec & `SQLSTATE` alignment, and repeatable live PG 16 suite
  `scripts/verify-pg-compat.py` passing 361/0 locally and in hosted `nightly.yml`), verified with
  8/8 green `nightly.yml` (`48927548369`) and 0 open suggestion-box entries.
- [MS-0027 — Deep PostgreSQL compatibility, upstream regression suites, and transactional correctness](milestones/0027-deep-postgresql-compatibility-upstream.md):
  closed on 2026-12-12; E1–E4 met (all 10 issues done: P0 implicit-txn atomicity `ISS-f3ny` and
  case-sensitive quoted savepoints `ISS-rqyp`, exact `DECIMAL` division/`AVG(numeric)` `ISS-4zqk`,
  mixed-DML/DDL safety `ISS-fdw8`, pinned PG 16 + independent-reader + nightly expanded `orm-compat`
  `ISS-xeye`, 32 adapted `pg_regress` suites incl. Tiny TPC-H + 7 `pg_isolation` specs with 107
  machine-checked `@skip[...]` tags `ISS-2e9h`/`ISS-4erv`, SQLancer NoREC/DQE/JOIN-TLP + `pgwire`
  SQLsmith `ISS-5ada`, complete Hermitage SI + multi-threaded Elle SI cycle checker incl. `SIGKILL`
  `ISS-ygg4`, and external SQLite/DataFusion/DuckDB SLT corpora + repeatable PCI scorecard at
  **81.5%** `ISS-pajv`), verified with 9/9 green `nightly.yml` (`49005508579`: live PG 16.16
  `3,248/0`, ORM `322/0`) and 0 open suggestion-box entries.
- [MS-0022 — Search and HTAP parity vs. PostgreSQL + extensions](milestones/0022-production-hosted-server-demo-on-gcp-kubernetes.md):
  closed on 2026-12-12; E1–E5 met (all 4 issues done: hardened containerized 5-way
  `pg_extensions_bench.py` with confirmed commits, reconciliation, matched container memory, and
  judged search relevance `ISS-4v9c`; `.fts` v5 per-doc TF BM25 + exact phrases via `ADR-0046`
  reaching `1.0000` NDCG@10 / P@10 parity with ParadeDB `ISS-c0mf`; FTS Top-K tie-breaker pushdown
  cutting `fts_broad_bm25` `9.469 -> 0.794 ms` `ISS-t53m`; and `JsonOrderedTopNScan` + column-aware
  FK `Patch` / pre-lock index skip cutting `json_attr_filter` `3.431 -> 0.447 ms`, lifting
  `oltp_checkout_8c` `311.0 -> 553.0 tx/s` (#1 of 5, `p99 24.0 ms`), and `oltp_product_update_1c`
  `p99 21.94 -> 4.04 ms` `ISS-egeb`), verified head-to-head in Docker (`52.4 MiB` peak container
  RAM, `all_agreed=True`, `all_ok=True`) and with 9/9 green `nightly.yml` (`49024112238`).
- [MS-0028 — Architectural hardening, resource bounds, and zero-P0 audit](milestones/0028-architectural-hardening-resource-bounds-and-zero.md):
  closed on 2026-12-13; 4 of 5 exit criteria met, Exit Criterion 3 (zero-P0 4-domain Red-Team pass)
  **not met** and waived by user decision after Round 17 to consolidate structurally in `MS-0029`
  first (50/50 issues done: atomic `CatalogChange::Batch` DDL, synchronous `CREATE UNIQUE INDEX`,
  transactional DDL via `ADR-0060`, linear-time Thompson NFA regex, parser/expression/COPY/server
  bounds, undo-log savepoints, L1 compaction invariants, PG type bounds & structured `ARRAY`, 17
  Red-Team rounds with Domain 4 at 0/0 and Domain 2 at 0 P0 / 1 P1, 17/17 `2026-12-12-claude`
  reproducers passing, 9/9 green `nightly.yml` `49148048245`, and 5 suggestion-box items triaged
  into `ISS-mag3`, `ISS-3a3a`, `ISS-kfde`, `ISS-j2c4`).
- [MS-0030 — Test architecture, deterministic reproduction, and CI consolidation](milestones/0030-test-architecture-deterministic-reproduction-and.md):
  closed on 2026-12-13; all 6/6 exit criteria met (7/7 issues done: structural `.config/nextest.toml`
  filters and deduplicated workflows `ISS-fs8r`, deterministic `RIZZDB_SEED=` reproduction
  `ISS-mag3`, scoped `nightly.yml` storage/LSM jobs `ISS-3a3a`, 0 slow `[profile.ci]` tests
  `ISS-kfde`, radical `check-closeout.py` simplification `1,201 -> 316` lines and faster push
  `ci.yml` `~6m -> 2m51s` `ISS-5xaz`, shared `release-checked` nextest archive and `rizzdb-server`
  binary across 6 `nightly.yml` jobs `ISS-d78s`, and system-first `docs/testing.md` rewrite +
  slimmed `AGENTS.md` `ISS-j2c4`; 10/10 green `nightly.yml` `49169387215`, 2 suggestions triaged).
- [MS-0029 — Structural consolidation: unified SQL IR, sidecar lifecycle, and by-construction bounds](milestones/0029-structural-consolidation-unified-sql-ir-sidecar.md):
  closed on 2026-12-14; 3 of 4 exit criteria met, Exit Criterion 4 (zero-P0 4-domain Red-Team
  audit) **not met** and user-waived with follow-up P0s filed in `ISS-0wfc` & `ISS-4dv9` (16/16
  issues done: `BoundedDecodeSink`/`ExecCtx`/`EnsureCooperative` via `ADR-0064`, unified DDL +
  `CommitFence` via `ADR-0061`, `rizzdb-core::semantics` + `SqlBinder`/`TypeCoercer` via
  `ADR-0062`, `SlotId` IR decorrelation + `SqlPhysicalPlan` optimizer/sanity checker via
  `ADR-0065`, generic `SidecarIndexStore<I>` via `ADR-0063`, 64-bit FTS `Candidates` via
  `ADR-0046`, `rizzdb-sync` rename via `ADR-0041`, 54 audit P0s fixed across 6 rounds with 0 P0s
  in all refactored cores, all 4 release benchmarks within `<= 10%` of `83ca031`, 10/10 green
  `nightly.yml` `49221206034`, and all 8 suggestion-box entries triaged into `MS-0031`).
- [MS-0041 — Memory manager, evictable metadata, out-of-row values, operator spill](milestones/0041-memory-manager-evictable-metadata-out-of-row.md):
  closed on 2026-12-19; all 4/4 exit criteria met (11/11 issues done: unified fixed-share
  `MemoryManager` `ISS-gb38` / `ADR-0088`, evictable run metadata in `BlockCache` `ISS-eb22`,
  out-of-row `.blb` large values `ISS-ysfa` / `ADR-0089`, operator spill for sort/aggregate/
  distinct/Grace hash join `ISS-49xd` + wide-row & probe-headroom hardening `ISS-myfz`/`ISS-jxpv`,
  PK-as-ordered-unique-index consolidation `ISS-mbzj` / `ADR-0090`, `rizzdb-store` extraction with
  test-only reference store `ISS-bxvb` / `ADR-0091`, larger-than-memory nightly oracle `ISS-25bb`,
  and closeout fixes `ISS-tfnm`/`ISS-3mvv`; hosted `ltm-oracle` `50459217041` verified `2,059.75 MiB`
  = `32.18x` the `64 MiB` budget at `80.88 MiB` peak RSS = `1.26x` budget with all 4 spilling
  operators and 0 reopen rebuilds; 0 regressions across all 4 benchmark suites vs `040bf83`; 12/12
  green `nightly.yml` `50459217041`; all 8 suggestions triaged into `ISS-73sa`, `ISS-b2t6`, CI/tooling,
  and `docs/testing.md`).
- [MS-0040 — Derived indexes as manifest-registered segments](milestones/0040-derived-indexes-as-manifest-registered-segments.md):
  closed on 2026-12-18; all 6/6 exit criteria met (5/5 issues done: index-versus-scan crash oracle
  `ISS-11ja`, segmented bitmap `ISS-kjhz`, segmented JSON path bitmap `ISS-kbja`, segmented FTS
  `ISS-wwe3`, and deletion of resident `DerivedWriter`/sidecars/caps `ISS-hxy9` under `ADR-0083`;
  1M -> 10M indexed-row crash recovery `26.5 -> 43.7 ms` with `derived_rebuilt = 0` on GCP
  `50252960435`; `NDCG@10 = 1.0000` / `P@10 = 1.0000` and all `fts/*`, `sql/*`, `eshop/*`, `oltp/*`
  within 10% of `6ee6e78` with FTS queries 12–28% faster; green `crash-campaign.yml` `50256907303`
  and 11/11 green `nightly.yml` `50271024202`; all 6 suggestions triaged and all 4 resulting
  tooling issues `ISS-jq9d`, `ISS-marh`, `ISS-ve2n`, `ISS-e7qs` completed before close).
- [MS-0039 — Commit path: prepared index deltas, chunked transactions, row locks](milestones/0039-commit-path-prepared-index-deltas-chunked.md):
  closed on 2026-12-17; three of five criteria met, criteria 3 (`fts-write` 100 B vs 100 KiB raw
  throughput on 4 vCPUs) and 5 (`dml/dml_delete_range_100` `+10.5%`, `dml/dml_insert_row`
  `+19.0%` deferred until after architecture refactoring) waived by user (5 issues: prepared index
  deltas `ISS-e19y`, chunked WAL + write-set spill `ISS-d87v` / `ADR-0081`, row locks `ISS-rphf` /
  `ADR-0082`, `rizzdb-txn` state-machine reduction `ISS-609p`, and unified `MemoryManager`
  `ISS-yerh` / `ADR-0088` bringing 10M-row `UPDATE` + `INSERT ... SELECT` peak RSS to `158.2 MiB`
  <= `256 MiB` on GCP `50160612897`; green `nightly.yml` `50165346332`; 11 suggestions triaged into
  `ISS-7f0y`, `ISS-rdc6`, `ISS-kfga`, `ISS-htf2`, and `ISS-218m`).
- [MS-0038 — One query engine: plan algebra, optimizer, operator tree](milestones/0038-one-query-engine-plan-algebra-optimizer-operator.md):
  closed on 2026-12-17; six of seven criteria met, the performance criterion by user decision
  (16 issues: every statement runs on `rizzdb-exec`, the old engine, the thread-local budget
  and cancel plumbing, including storage's cancel hook, and `reconcile_*` deleted, the AST
  private; production code 41,075 lines against 47,209; green `nightly.yml` `49995117281`).
  `fts/pure_bitmap_facets` read +16.5% in engine-ab against +23.3% in its own old-versus-old
  half; the user accepted callgrind's equal per-call cost. 39 suggestions triaged into
  `ISS-j5js`, `ISS-t21d`, `ISS-k1f1`, `ISS-0jtj` and `ISS-ta1h`.
- [MS-0037 — Oracles first: type agreement, resource bounds, benchmark baseline, deterministic executor](milestones/0037-oracles-first-type-agreement-resource-bounds.md):
  closed on 2026-12-15; all 4 criteria met (5 issues: the type and value agreement oracle
  ADR-0084, the resource oracle under an allocator cap and a deadline ADR-0085, the seeded
  deterministic executor, push-CI loom/shuttle checks and a PostgreSQL 19/ORM compat smoke,
  `scripts/bench-smoke.py` with the `items` suite in `rizzdb-bench`; each oracle finds its
  MS-0032 audit defects on their parent commits; 8 findings on the engine fixed; green
  `nightly.yml` `49574621886`; 16 suggestions triaged).
- [MS-0032 — Structural convergence: single binder, streaming Txn cursors, one execution pipeline, and central query limits](milestones/0032-structural-convergence-single-binder-streaming.md):
  closed on 2026-12-15; five of six criteria met (32 issues; one binder with the `ast-names`
  lint, `Txn` cursors with the `whole-read` lint, one operator pipeline, `QueryLimits`;
  production code −13.3%; benchmarks within 10% of `046e439`; green `nightly.yml`
  `49512475104`). The zero-P0 audit criterion was not met: 20 audit P0s were fixed, and the
  user closed the milestone without a re-audit of the closing commit.
- [MS-0036 — Target architecture decisions and prototypes](milestones/0036-target-architecture-decisions-and-prototypes.md):
  closed on 2026-12-15; two of three criteria met (6 issues; ADR-0078 push pipelines, ADR-0079
  plan algebra and `rizzdb-exec`, ADR-0080 query context, ADR-0081 chunked transactions,
  ADR-0082 row locks, ADR-0083 index segments with signed deltas; green `nightly.yml`
  `49533969035`). The measurement criterion was not met as written and user-waived: each
  prototype was measured on the workload it touches, not on all four suites.
- [MS-0031 — Developer tooling, CI ergonomics, and static guardrails](milestones/0031-developer-tooling-ci-ergonomics-and-static.md):
  closed on 2026-12-19; all 4 criteria met (7/7 issues done: CI/closeout parity + `--pre-nightly`
  + `release-checked` nightly server `ISS-9ae0`, `--differentials` archive split & `watch-ci.py`
  `--workflow`/`--run-id` `ISS-yrwr`, fast `< 2 s` `WideRows` resource smoke in `--pre-push` &
  push `ci.yml` `ISS-218m`, modularized `tools/xtask/src/lint/` & scoped `ADR-0041` `.cancel`
  lint `ISS-5qah`, enforced ADR closeout check in `records.py` & `ADR-0030` amendment `ISS-dxb5`,
  shared Loom-safe `LoomVfs` helper `ISS-vbp1`, and live PostgreSQL `SQLSTATE` doc-parity test
  `ISS-n68q`; 13/13 green `nightly.yml` `50500894817`; all 3 suggestions resolved in the closing
  commit).
- [MS-0033 — Production-grade verification: deterministic simulation, stateful testing, and continuous fuzzing](milestones/0033-production-grade-verification-deterministic.md):
  closed on 2026-12-20; all 7/7 criteria met (9/9 issues done: whole-engine `SimExecutor` simulator
  `ISS-5twg`, `rizzdb-exec` spill-equivalence & `MemoryManager` differential oracle `ISS-zk20`,
  stateful SQL + config-permutation metamorphic tests `ISS-fv1n`, continuous sharded fuzzing +
  `.blb`/spill/SQL targets `ISS-m21t`, real-FS `SIGKILL` & LazyFS crash validation `ISS-aysw`,
  hostile-environment fault tests `ISS-cc21`, online `verify`/scrub `ISS-spb0` / `ADR-0092`,
  mutation/coverage tooling `ISS-stkb`, and ASan/TSan nightly jobs `ISS-pgq2`; 18/18 green
  `nightly.yml` `50546916568`; all 6 suggestions resolved in the closing commit).
- [MS-0034 — PostgreSQL compatibility review: document every difference and decide whether it is a good choice](milestones/0034-postgresql-compatibility-review-document-every.md):
  closed on 2026-12-20; all 5/5 criteria met (14/14 issues done: 41-entry 8-area behavioural
  difference catalogue `DIFF-01`–`DIFF-41` in `docs/postgresql-compatibility.md` with 23 resolved in
  `MS-0034`, 1 tracked in `ISS-bkqg`/`MS-0023`, and 17 explicit `keep` decisions backed by amended
  `ADR-0026`/`ADR-0058`/`ADR-0062` and existing `ADR-0005`/`ADR-0057`, each pinned by automated
  tests including `pg_compat_diffs.rs`; native `Int16`/`Int32`/`Float32` storage, arithmetic,
  vectorized evaluation, and `pg_typeof`; untyped string literal coercion; radix/escape literals;
  DML subqueries; JSON dot paths in `UPDATE SET`; decimal `generate_series`; expression hash joins;
  `NATURAL JOIN` / `FigureColname` / `EXPLAIN` / extended-protocol / streaming `57014` parity;
  17/17 green `nightly.yml` `50644490996` with `pg-compat` 3,800/0, `orm-compat` 322/51/0, PCI
  81.5%; all 5 suggestions resolved in the closing commit).
- [MS-0023 — Advanced SQL: views, set operations, subqueries, and window functions](milestones/0023-advanced-sql-views-set-operations-subqueries-and.md):
  closed on 2026-12-21; all 6/6 criteria met (5/5 issues done: `RIGHT`/`FULL`/`NATURAL` outer joins
  with spill & correlated scalar/`EXISTS` subqueries `ISS-xwph`; persisted `VIEW`s, `INTERSECT`/
  `EXCEPT`, and memory-coalesced `WITH RECURSIVE` `ISS-hxbe` / `ADR-0093`; window functions
  (`OVER`, `ROWS`/`RANGE`/`GROUPS`, named `WINDOW`) & aggregate `FILTER` `ISS-tqcm` / `ADR-0094`;
  native 1D SQL `ARRAY`s + binary/text `pgwire` codecs, `array_agg`/`string_agg ORDER BY`,
  `unnest`/`generate_subscripts` `LATERAL` SRFs, standalone `VALUES`, closing `DIFF-08` and
  unskipping all 3 SQLAlchemy reflection checks `ISS-bkqg` / `ADR-0095`; and WAL v10 `SEQUENCE`/
  `SERIAL`/`IDENTITY`, `UUID`, `TIMESTAMPTZ`, streaming `COPY TO STDOUT`, and `CREATE SCHEMA` +
  `search_path` `ISS-6bgk` / `ADR-0096`; 17/17 green `nightly.yml` `50682135657`, live PG 19
  `pg-compat` 42 files / 3,831/0, `orm-compat` 50 upstream SQLAlchemy classes / 416 passed +
  `sqlalchemy-orm` 12/0/0, PCI **87.1%**; all 4 suggestions resolved in the closing commit).
