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

**[MS-0049 — Architectural guardrails, single-authority invariants, and readiness recovery](../records/milestones/0049-architectural-guardrails-single-authority.md):**
Close the systemic gaps surfaced by the independent blind BARS baseline review (`xtask`
memory/VFS/`mem-bounded` ratchets, exhaustive `WindowFunc` spill oracle + P0 `LAG` fix,
unified `.seg` framing & metered Roaring decode, end-to-end `MemoryManager`/`FilePool`
plumbing, single SQL quoting and GUC/control authority, bounded `SqlBinder` view DAGs, and
`COPY`/DER/`core` fuzzing) and restore every core subsystem to `Readiness >= 7.0`.

## Next

Upcoming milestones in priority order (high-level scope; finalized at activation — no new feature
milestones activate while core subsystems in [readiness-rubric.md](readiness-rubric.md) remain
below v1 readiness, excluding `experimental/`):

1. **[MS-0048 — Standalone static Linux builds and global allocator evaluation](../records/milestones/0048-standalone-static-linux-builds-and-global.md):**
   Building on `MS-0047`'s `CountingAlloc<A>` and drift/RSS pressure tests, evaluate static
   `musl` builds paired with a production multithreaded global allocator (`mimalloc` with purge
   tuning, `jemalloc`, or alternatives) against the portable `glibc` baseline (`ADR-0045`), and
   deliver zero-dependency Linux release binaries and `FROM scratch` server images.
2. **[MS-0050 — Hardened core runtime, formal verification, and physical slab memory](../records/milestones/0050-hardened-core-runtime-formal-verification-and.md):**
   Two-wave production adoption of the validated `experimental/rizzlang` findings: (Wave A)
   panic-free `zerocopy` trust boundaries, deterministic `HashMap` / `DepthBudget` / `must_use`
   guardrails, allocator-backed `TrackedString`/`TrackedHashMap`/slab-backed collections, two-tier
   `#![no_std]` isolation (pure `no_std` wire core + `no_std`/`alloc` engine crates), and offline
   `cargo-kani` proofs in nightly CI; (Wave B) dynamic lock-free `MemoryArbitrator`,
   `SizeClassSlabCache`, and closure-scoped `io_uring` `IoBatch` reads.
3. **[MS-0010 — Single-node analytical scaling](../records/milestones/0010-scaling-on-one-node-and-beyond.md):**
   Multi-core parallel morsel execution, packed validity and compressed scan filters, pipelined
   multi-way join reordering, SIMD `LIKE`, zero-copy high-cardinality text `GROUP BY`, flat join
   hash tables, PK `LIMIT` early-stop, and idle regrouping of insert-only runs.
4. **[MS-0043 — Native vector type and hybrid search](../records/milestones/0043-native-vector-type-and-hybrid-search.md):**
   Native `VECTOR(N)` type with `pgvector`-compatible distance operators, MVCC-consistent
   manifest-registered vector index segments, and single-query hybrid search (BM25 + vector +
   facets via RRF/weighted fusion) ahead of the v1.0 format freeze.
5. **[MS-0035 — Real-world application workloads: analytics and search stacks on one engine](../records/milestones/0035-real-world-application-workloads-analytics-and.md):**
   Schemas and query shapes from real open-source stacks that run PostgreSQL + ClickHouse /
   OpenSearch today (Plausible, PostHog, Langfuse, Mastodon) plus ClickBench, measured head-to-head
   against the reference databases.
6. **[MS-0025 — Production durability, HA, and replication](../records/milestones/0025-production-durability-ha-and-replication.md):**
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
