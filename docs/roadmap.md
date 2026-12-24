# RizzDB Roadmap

Direction of the project: the active milestone, high-level upcoming milestones, unscheduled
backlog, and completed milestones. Each milestone has a record in
[Milestones](milestones/README.md) (`MS-NNNN`); issues live in [Issues](issues/README.md)
(`ISS-XXXX`). Planned milestones stay high-level (attaching issues before activation is optional;
full issue breakdown, exit criteria, and protocol are finalized when a milestone activates).

```bash
scripts/records.py milestone list --all             # every milestone and its state
scripts/records.py issue list --milestone active    # the active milestone's issues
scripts/records.py issue next                       # what to work on
```

## Now

No active milestone — all 13/13 core subsystems are at v1 production readiness (`Readiness >= 7.0`
in [readiness-rubric.md](readiness-rubric.md)). Ready to activate the next milestone from `## Next`.

## Next

Upcoming milestones in priority order (high-level scope; refined at activation — no new feature
milestones activate while core subsystems in [readiness-rubric.md](readiness-rubric.md) remain
below v1 readiness, excluding `experimental/`):

1. **[MS-0046 — Demo-driven engine performance: real workloads to synthetic benchmarks](milestones/0046-demo-driven-engine-performance-real-workloads-to.md):**
   Profile real slow queries from the 1M+ e-shop workload (`EXPLAIN ANALYZE` + reference DB
   baselines vs. PostgreSQL/DuckDB), distill bottlenecks into deterministic synthetic benchmarks in
   `rizzdb-bench`, and ship general-purpose engine optimizations (including bounded Top-N heap +
   spill headroom `ISS-8kbr` and parallel bulk-load/index build toward 10M products `ISS-xsxs`).
2. **[MS-0010 — Single-node analytical scaling](milestones/0010-scaling-on-one-node-and-beyond.md):**
   Multi-core parallel morsel execution, packed validity and compressed scan filters, pipelined
   multi-way join reordering, SIMD `LIKE`, zero-copy high-cardinality text `GROUP BY`, flat join
   hash tables, PK `LIMIT` early-stop, and idle regrouping of insert-only runs.
3. **[MS-0043 — Native vector type and hybrid search](milestones/0043-native-vector-type-and-hybrid-search.md):**
   Native `VECTOR(N)` type with `pgvector`-compatible distance operators, MVCC-consistent
   manifest-registered vector index segments, and single-query hybrid search (BM25 + vector +
   facets via RRF/weighted fusion) ahead of the v1.0 format freeze.
4. **[MS-0035 — Real-world application workloads: analytics and search stacks on one engine](milestones/0035-real-world-application-workloads-analytics-and.md):**
   Schemas and query shapes from real open-source stacks that run PostgreSQL + ClickHouse /
   OpenSearch today (Plausible, PostHog, Langfuse, Mastodon) plus ClickBench, measured head-to-head
   against the reference databases.
5. **[MS-0025 — Production durability, HA, and replication](milestones/0025-production-durability-ha-and-replication.md):**
   Frozen versioned on-disk format with forward-compatible post-v1 hooks (extensible
   index/encoding tags, storage tier metadata, self-describing logical WAL) and cross-version
   upgrade paths, instant Copy-on-Write local database cloning/branching (`ISS-2zwe`),
   primary-follower streaming WAL replication, continuous WAL archiving, PITR, and cross-host
   restore drills.

## Later

Unscheduled post-v1 backlog (`P3`): single-node table partitioning ([ISS-0020](issues/0020-single-node-partitions.md)), geospatial and advanced vector ANN index families ([ISS-0022](issues/0022-future-index-families.md)), serializable snapshot isolation (SSI) and optional
extension framework ([ISS-0023](issues/0023-extension-framework-isolation.md)), larger-than-memory / LTO benchmarks ([ISS-0018](issues/0018-query-scale-benchmarks-build-tuning.md)), embedded
range-scan cache ([ISS-0029](issues/0029-pk-clustered-range-scan-cache-large-memtable.md)), long `IN`-list parser/range optimizations ([ISS-0108](issues/0108-a-statement-with-a-very-long-list-of-values.md), [ISS-p2qz](issues/p2qz-an-ordered-read-of-an-in-list-sorted-by-the.md)),
and stateful property-test pilot ([ISS-hktr](issues/hktr-pilot-hegel-for-stateful-property-tests-against.md)).

## Done

Each milestone record holds its full exit-criterion verdicts, measurements, and retrospective.
Early foundation plans ([MS-0001](milestones/0001-p0-storage-correctness-prototype.md)–[MS-0005](milestones/0005-p4-query-engine-and-server.md), P0–P4) live in the [historical archive](archive/).

| Milestone | Closed | Highlights |
| --- | --- | --- |
| [MS-0045](milestones/0045-core-engine-rewrite-cuts-unified-seg-store.md) | 2026-12-23 | Core engine rewrite cuts: drift-free signed `MemoryManager` + `ADR-0088` 37.5% cache share + `DecodeError`, native binary `Array(T)` & `Timestamptz` ([ADR-0104](adr/0104-native-binary-array-and-timestamptz-values-with.md)), unified `FilePool` ([ADR-0106](adr/0106-unified-bounded-file-descriptor-pool-in-rizzdb.md)), unified `SegmentedIndexStore<F>` ([ADR-0107](adr/0107-unified-segmented-index-store-and-derived-index.md), `seg-orch` `Det-Struct` `0.8` → `6.8`, intra dup `46.1%` → `14.4%`), chunked-publish wait/drain + lazy `WaitGraph` + CRC spill framing ([ADR-0082](adr/0082-row-level-locking-and-deadlock-detection.md)), modular streaming/spilling `exec-subq` ([ADR-0108](adr/0108-modular-streaming-and-spilling-cte-subquery.md), `Det-Struct` `3.8` → `8.0`), PG 4-state `GucStack` + unified FK/DML ([ADR-0109](adr/0109-postgresql-4-state-transactional-guc-stack.md)), and zero non-`server-ops` core oracle gaps (all 12 non-server core subsystems `Readiness >= 7.5`, 16/16 `nightly.yml` green). |
| [MS-0024](milestones/0024-production-hosted-server-ops-and-decoupled-cloud.md) | 2026-12-24 | Production `rizzdb-server` runtime & `protocol/` rewrite (`SIGTERM` event-driven reactor, cancellable maintenance, `CancelRequest` fast-path, pre-derived `SCRAM-SHA-256-PLUS` [ADR-0108](adr/0108-scram-sha-256-plus-and-pre-derived-salted-verifier.md), streaming `max_rows > 0` portals [ADR-0109](adr/0109-streaming-extended-query-portal-execution-over.md), fatal-on-panic teardown [ADR-0107](adr/0107-event-driven-server-reactor-and-fatal-panic-teardown.md), strict isolation/read-only enforcement, `/healthz`/`/readyz`, GCS/S3 backup & restore [ADR-0110](adr/0110-object-store-backup-and-restore-for-rizzdb-server.md), production container + `deploy/k8s/` manifests, and live decoupled `demo.rizzdb.com` on Cloud Run + Always Free `e2-micro` VM with 1M-product catalog over `pgwire`; all 13/13 core subsystems `Readiness >= 7.0`, 16/16 `nightly.yml` green). |
| [MS-0044](milestones/0044-structural-robustness-unified-spilled-overlay.md) | 2026-12-23 | Unified `WriteOverlay` ([ADR-0102](adr/0102-unified-transaction-write-overlay-for-spilled-read-your-writes.md)) + Pebble-style spill oracle & atomic `Txn::delete`, Step 5a/5b recovery ordering + WAL-end/blob/quarantine/`verify`/lock hardening + `wait_index_ready` visibility fix, hostile binary `ARRAY`/OID/UTF-8/`NUMERIC[]`/Extended Query DDL hardening, per-`Engine` SQL caches ([ADR-0103](adr/0103-engine-scoped-sql-plan-and-write-template-caches.md)), staged DDL truncation + schema-first `search_path` across SELECT/DML/DDL/`COPY` + qualified views + `GENERATED ALWAYS`, and `EXISTS`+SRF / single-eval volatile aggregates / typed `ARRAY_POSITION` / metered sorted `FOR UPDATE` (0 remaining P0/P1 in blind post-fix re-audit, 16/16 `nightly.yml` green). |
| [MS-0042](milestones/0042-structural-hardening-chunked-commits-session.md) | 2026-12-22 | True [ADR-0081](adr/0081-large-transactions-are-wal-chunks-with-a-commit.md) direct L0 chunked publish & recovery, unified commit validation + symmetric FK conflicts, chunk-aware WAL retention & backup, redesigned `RowLockTable` + unified `SqlSession` ([ADR-0097](adr/0097-unified-sqlsession-state-machine-in-rizzdb-query.md)), native `Value::Uuid` + 3-tier coercion ([ADR-0098](adr/0098-native-uuid-values-3-tier-sql-coercion-and.md)), ID-based catalog dependency graph ([ADR-0099](adr/0099-id-based-catalog-dependency-graph-view-expansion.md)), atomic pgwire framing ([ADR-0100](adr/0100-atomic-pgwire-framing-poison-on-partial-write.md)), read-only offline `verify` ([ADR-0101](adr/0101-read-only-offline-verify-via-copy-on-write-vfs.md)) + release `overflow-checks = true`, upgraded `SimVfs`/Vortex/PG19 oracles, and doc truthfulness. |
| [MS-0023](milestones/0023-advanced-sql-views-set-operations-subqueries-and.md) | 2026-12-21 | `RIGHT`/`FULL` outer joins, correlated subqueries, persisted `VIEW`s, `INTERSECT`/`EXCEPT`, `WITH RECURSIVE`, window functions + `FILTER`, native `ARRAY`s + SRFs (`DIFF-08`), `SEQUENCE`/`SERIAL`/`IDENTITY`, `UUID`, `TIMESTAMPTZ`, `COPY TO STDOUT`, `CREATE SCHEMA` (PCI **87.1%**, 50 SQLAlchemy upstream classes). |
| [MS-0034](milestones/0034-postgresql-compatibility-review-document-every.md) | 2026-12-20 | 41-entry PostgreSQL 19 behavioural difference catalogue (`DIFF-01`–`DIFF-41`), native `Int16`/`Int32`/`Float32`, untyped literal coercion, DML subqueries, expression hash joins, extended-protocol & `FigureColname` parity. |
| [MS-0033](milestones/0033-production-grade-verification-deterministic.md) | 2026-12-20 | Whole-engine `SimExecutor` simulator, spill-equivalence & `MemoryManager` oracle, stateful shrinking + metamorphic suites, continuous sharded fuzzing, real-FS `SIGKILL` & LazyFS crash tests, online `VERIFY` + scrub, ASan/TSan nightly jobs. |
| [MS-0031](milestones/0031-developer-tooling-ci-ergonomics-and-static.md) | 2026-12-19 | Local/CI closeout parity, fast resource smoke in push CI, modular `xtask` lints, ADR closeout check, `LoomVfs`, live `SQLSTATE` doc-parity test. |
| [MS-0041](milestones/0041-memory-manager-evictable-metadata-out-of-row.md) | 2026-12-19 | Unified `MemoryManager`, evictable run metadata, out-of-row `.blb` blobs (up to 1 GiB), operator spill (sort/aggregate/distinct/Grace join), PK-as-ordered-unique-index, `rizzdb-store`, LTM oracle (32× RAM). |
| [MS-0040](milestones/0040-derived-indexes-as-manifest-registered-segments.md) | 2026-12-18 | Manifest-registered `.seg` segments for bitmap, JSON path bitmap, and 64-bit FTS indexes with zero crash-recovery rebuilds. |
| [MS-0039](milestones/0039-commit-path-prepared-index-deltas-chunked.md) | 2026-12-17 | Prepared index deltas outside commit lock, chunked WAL & write-set spill, `SELECT ... FOR UPDATE`/`SHARE` row locks + deadlock detection. |
| [MS-0038](milestones/0038-one-query-engine-plan-algebra-optimizer-operator.md) | 2026-12-17 | Unified `rizzdb-exec` plan algebra, optimizer, and vectorized operator tree replacing legacy query routes. |
| [MS-0037](milestones/0037-oracles-first-type-agreement-resource-bounds.md) | 2026-12-15 | Type/value agreement oracle, resource-cap/deadline oracle, deterministic executor, release A/B `bench-smoke`. |
| [MS-0036](milestones/0036-target-architecture-decisions-and-prototypes.md) | 2026-12-15 | Target architecture ADRs ([ADR-0077](adr/0077-target-architecture-one-plan-and-executor.md)–[ADR-0083](adr/0083-derived-indexes-are-manifest-registered-segments.md)) and push-pipeline / segmented-bitmap prototypes. |
| [MS-0032](milestones/0032-structural-convergence-single-binder-streaming.md) | 2026-12-15 | Single binder (`SlotId` IR), streaming `Txn` cursors, unified execution pipeline, and central `QueryLimits`. |
| [MS-0029](milestones/0029-structural-consolidation-unified-sql-ir-sidecar.md) | 2026-12-14 | Structural consolidation across decoders, DDL/CommitFence, binder/coercion, sidecar stores, and `rizzdb-sync`. |
| [MS-0030](milestones/0030-test-architecture-deterministic-reproduction-and.md) | 2026-12-13 | Structural `nextest` test tiers, `RIZZDB_SEED=` reproduction, shared nightly test archive, and the [Testing & Verification Guide](testing.md). |
| [MS-0028](milestones/0028-architectural-hardening-resource-bounds-and-zero.md) | 2026-12-13 | Transactional DDL ([ADR-0060](adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)), linear-time regex, undo-log savepoints, parser/server/COPY bounds, and multi-round red-team hardening. |
| [MS-0022](milestones/0022-production-hosted-server-demo-on-gcp-kubernetes.md) | 2026-12-12 | Head-to-head search & HTAP parity vs. PostgreSQL + ParadeDB/`pg_duckdb`/`pg_mooncake` (synthetic 10-query rule-graded NDCG@10 `1.0000`, `JsonOrderedTopNScan`). |
| [MS-0027](milestones/0027-deep-postgresql-compatibility-upstream.md) | 2026-12-12 | Adapted `pg_regress` & `pg_isolation` suites, SQLancer NoREC/DQE/TLP + SQLsmith, Hermitage + Elle SI checks, external SLT corpora, PCI scorecard. |
| [MS-0026](milestones/0026-postgresql-correctness-isolation-and.md) | 2026-12-12 | 38-digit `DECIMAL`, PG `ORDER BY NULL` semantics, concurrent FK integrity, binary `NUMERIC` wire codec, live PG differential harness. |
| [MS-0020](milestones/0020-postgresql-sql-and-orm-compatibility.md) | 2026-12-11 | Streaming `pgwire`, pooler commands, `COPY FROM STDIN`, `DEFAULT`/`CHECK`/`FK`/`ON CONFLICT`/`RETURNING`, virtual `pg_catalog`, ORM harness. |
| [MS-0021](milestones/0021-review-p0-fixes-core-correctness-and-server.md) | 2026-12-11 | `SCRAM-SHA-256` default auth & safe server defaults, durability/compaction P0 fixes, mutation killers. |
| [MS-0009](milestones/0009-verification-gaps-closed.md) | 2026-12-11 | SQL `CHECKPOINT`/`COMPACT`, randomized SQLite differentials, 9 fuzz targets, crash campaign, `SimVfs` fault tests, Loom models. |
| [MS-0019](milestones/0019-production-hardening-correctness-resource-bounds.md) | 2026-12-10 | Direct `bulk_load`, `JsonShredded`, 18-crate enforced DAG, `rizzdb-server` extraction, Format-4 CRC-32C. |
| [MS-0016](milestones/0016-observability-otel-rollups-ingest-and-time.md) | 2026-12-09 | OTel rollups, adaptive WAL preallocation, `Delta2`/`FloatXor` time-series compression. |
| [MS-0015](milestones/0015-full-text-search-and-facets-at-tantivy-scale.md) | 2026-12-09 | Lazy disk-backed BM25 full-text search (Block-Max WAND, phrases, typos) and SQL `fts_match`/`bm25()`. |
| [MS-0018](milestones/0018-cooldown-stability-dependency-audit-architecture.md) | 2026-12-09 | Cooldown: flake elimination, dependency slimming ([ADR-0050](adr/0050-minimal-runtime-dependency-surface-and-optional.md)), test binary consolidation, monolith splits. |
| [MS-0014](milestones/0014-performance-quick-wins-storage-compression-and.md) | 2026-12-08 | FSST/RLE/LZ4 column compression (3.4× smaller), `DESC` ordered indexes, `MIN`/`MAX` & CTE pushdowns. |
| [MS-0017](milestones/0017-demo-polish-engine-top-n-lookup-join-and-preact.md) | 2026-12-08 | Streaming Top-N PK lookup join, Preact/Vite UI, DB-backed FTS suggest & Telemetry Dock. |
| [MS-0013](milestones/0013-complete-e-shop-with-administration-and-cross-db.md) | 2026-12-06 | Complete 1M-product demo e-shop + `/admin` console and 3-way cross-DB benchmark. |
| [MS-0012](milestones/0012-observability-and-otel-analytics-with-monitoring.md) | 2026-12-06 | `rizzdb-otel` OTLP/HTTP ingest on column-primary tables and Monitoring UI. |
| [MS-0007](milestones/0007-real-clients-over-the-wire.md) | 2026-12-06 | `pgwire` Extended Query, TLS/auth/timeouts/backup/metrics verified with `psycopg`, `tokio-postgres`, and `sqlx`. |
| [MS-0008](milestones/0008-measured-against-postgresql-sqlite-and-duckd.md) | 2026-12-06 | Standing benchmark methodology and GCE host comparison against DuckDB, SQLite, and ClickHouse. |
| [MS-0006](milestones/0006-demo-fast-and-robust.md) | 2026-12-04 | Cloud Run demo speed and reliability hardening. |
