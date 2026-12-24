# RizzDB Roadmap

Current direction of the project: active milestone, upcoming milestones in priority order, and
unscheduled backlog. Milestone records live in [`docs/records/milestones/`](../records/milestones/README.md)
(`MS-NNNN`); issues live in [`docs/records/issues/`](../records/issues/README.md) (`IS-XXXX`).

```bash
scripts/records.py milestone list --all             # every milestone and its state
scripts/records.py issue list --milestone active    # active milestone's issues
scripts/records.py issue next                       # what to work on next
```

## Now

- **[MS-0046 — Demo-driven engine performance: real workloads to synthetic benchmarks](../records/milestones/0046-demo-driven-engine-performance-real-workloads-to.md)** (`active`):
  Profile real slow queries from the 1M+ e-shop workload over `pgwire` (`EXPLAIN ANALYZE` +
  PostgreSQL 19 / DuckDB baselines), distill bottlenecks into a deterministic synthetic benchmark
  suite in `rizzdb-bench`, and ship general-purpose engine optimizations across Top-N heap sort &
  spill headroom (`IS-8kbr`), unified bitmap/JSON-bitmap SQL pushdown (`IS-b3s7`), unified FTS
  candidate intersection (`IS-6tyv`), HTAP join+aggregate pushdown (`IS-t3px`), and single-pass
  parallel bulk-load/index build toward 10M products (`IS-xsxs`).

## Next

Upcoming milestones in priority order (high-level scope; finalized at activation — no new feature
milestones activate while core subsystems in [readiness-rubric.md](readiness-rubric.md) remain
below v1 readiness, excluding `experimental/`):

1. **[MS-0047 — By-construction memory accounting via Rust 1.100 Allocator API, bounded brakes, and drift oracles](../records/milestones/0047-by-construction-memory-accounting-via-rust-1-100.md):**
   Close unmetered `Array` / default `QueryMemoryPool` / `read_blob` gaps (`IS-eq89`), upgrade to
   Rust 1.100 and wrap `std::alloc::Allocator` in safe fallible `TrackedBuf` / `TrackedVec`
   primitives (`IS-xmnm`, `IS-s8mr`), add lock-free `try_grow` / `fair_budget` brakes across
   `TxnSpill` and `MaintenanceRecovery` (`IS-cprc`), account third-party crates via calibrated
   `roaring`/`rustls` wrappers (`IS-qzbw`) and a zero-DOM streaming / `TrackedVec` flat-tape JSON
   parser in `rizzdb-core` (`IS-p090`), enforce rules via `clippy.toml` and
   `cargo xtask check-disallowed` (`IS-dncb`), and verify `>= 85%` `O(N)` coverage with an
   exhaustive `N`-vs-`4N` Drift Coverage Oracle and server drift telemetry (`IS-knzh`, `ADR-0113`).
2. **[MS-0010 — Single-node analytical scaling](../records/milestones/0010-scaling-on-one-node-and-beyond.md):**
   Multi-core parallel morsel execution, packed validity and compressed scan filters, pipelined
   multi-way join reordering, SIMD `LIKE`, zero-copy high-cardinality text `GROUP BY`, flat join
   hash tables, PK `LIMIT` early-stop, and idle regrouping of insert-only runs.
3. **[MS-0043 — Native vector type and hybrid search](../records/milestones/0043-native-vector-type-and-hybrid-search.md):**
   Native `VECTOR(N)` type with `pgvector`-compatible distance operators, MVCC-consistent
   manifest-registered vector index segments, and single-query hybrid search (BM25 + vector +
   facets via RRF/weighted fusion) ahead of the v1.0 format freeze.
4. **[MS-0035 — Real-world application workloads: analytics and search stacks on one engine](../records/milestones/0035-real-world-application-workloads-analytics-and.md):**
   Schemas and query shapes from real open-source stacks that run PostgreSQL + ClickHouse /
   OpenSearch today (Plausible, PostHog, Langfuse, Mastodon) plus ClickBench, measured head-to-head
   against the reference databases.
5. **[MS-0025 — Production durability, HA, and replication](../records/milestones/0025-production-durability-ha-and-replication.md):**
   Frozen versioned on-disk format with forward-compatible post-v1 hooks and cross-version upgrade
   paths, instant Copy-on-Write local database cloning/branching (`IS-2zwe`), primary-follower
   streaming WAL replication, continuous WAL archiving, PITR, and cross-host restore drills.

## Later

Unscheduled post-v1 backlog (`P3`): single-node table partitioning
([IS-0020](../records/issues/0020-single-node-partitions.md)), geospatial and advanced vector ANN
index families ([IS-0022](../records/issues/0022-future-index-families.md)), serializable snapshot
isolation (SSI) and optional extension framework
([IS-0023](../records/issues/0023-extension-framework-isolation.md)), larger-than-memory / LTO
benchmarks ([IS-0018](../records/issues/0018-query-scale-benchmarks-build-tuning.md)), embedded
range-scan cache ([IS-0029](../records/issues/0029-pk-clustered-range-scan-cache-large-memtable.md)),
long `IN`-list optimizations ([IS-0108](../records/issues/0108-a-statement-with-a-very-long-list-of-values.md),
[IS-p2qz](../records/issues/p2qz-an-ordered-read-of-an-in-list-sorted-by-the.md)), and stateful
property-test pilot ([IS-hktr](../records/issues/hktr-pilot-hegel-for-stateful-property-tests-against.md)).

## Completed Milestones

Completed milestones (exit-criterion verdicts, measurements, and retrospectives) are recorded in
[`docs/records/milestones/`](../records/milestones/README.md) (`scripts/records.py milestone list --all`);
early P0–P4 foundation plans live in [`docs/records/archive/`](../records/archive/).
