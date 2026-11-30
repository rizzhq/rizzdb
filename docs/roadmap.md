# RizzDB Roadmap

- **Status:** Living backlog (created 2026-11-30). Replaces the fixed P4/P5 milestone plans
  ([p4-plan.md](p4-plan.md) is kept as historical context).
- **How this is used:** Instead of committing to an eight-phase milestone up front, topics are
  picked from here one phase at a time. Detailed design, targets and open questions are settled
  in each phase's short spec ([development-process.md](development-process.md)).
- **Baseline:** P0–P3 closed (P3, consolidation, Phases 28–30b, on 2026-11-30), with
  `p3-close-1` ([phase-30b-results.md](experiments/phase-30b-results.md)) as the current
  measured baseline on the GCE host (`c3-standard-4-lssd`).

---

## 1. Query Engine

Making RizzDB able to plan and execute rich analytical and transactional queries cleanly, using
DataFusion, Arrow and DuckDB as design and performance references.

- **Logical plan & rewrite layer** *(depends on: —)*
  - Logical IR (`Scan`, `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`, `Join`) with typing
    and rule-based rewrites.
  - Access-path selection (point/range key, ordered index, bitmap, column scan) becomes a
    physical planning step with a cost model instead of fixed selectivity thresholds (replaces
    `BITMAP_MAX_FRACTION_COLUMN`, closes the 50 % column-lookup miss).
  - Eliminate planner fixed cost for light queries (point reads, order history).
- **Streaming physical operators & batch representation** *(depends on: logical plan)*
  - Streaming execution over typed column batches instead of materializing whole results.
  - Typed `MIN`/`MAX` kernels, top-K, single-pass sort, stripped residual filters, and RLE/DICT
    encoded filters where a workload benefits.
  - Decide batch validity representation (`Vec<bool>` vs. packed bitmaps, ADR 0009) and whether
    Arrow is supported at the boundary (interchange/export) or not yet.
  - Decide single-threaded vs. parallel (morsel/partitioned) execution — P3 close showed a
    4.7–9.8× gap to 4-thread DuckDB on 10 M analytics vs. 2.3–2.7× at 1 thread.
- **Hash join & join planning** *(depends on: streaming operators)*
  - Inner, left, semi and anti hash joins under a memory budget (open question: spill to disk
    vs. refuse above budget).
  - Cardinality-based build-side choice and join ordering; differentials against the reference
    model and DuckDB.
- **Read path & point-read tuning** *(independent, or alongside operators)*
  - Direct-to-batch row construction for keyed and range reads (eliminating per-row
    `Vec<Value>` allocations and composite-key point-read overhead).
  - Descending ordered-index scan with `LIMIT` (avoid reading the whole prefix).
  - Point-read memtable bound / faster lookup on large memtables; stable baseline check for
    column-primary warm point reads; hot-path allocation cleanup (guided by profiling).

---

## 2. Event & Cohort Analytics (`bitmapist`-style)

Optimizing for high-rate event marking and fast set-algebra analytics over user sets
([suggestions.md](suggestions.md), 2026-11-29).

- **Model:** `(event, bucket, user_id)` where each event per time bucket (hour/day/week/month)
  is a roaring bitmap of user IDs.
- **Queries:** bitmap `AND`/`OR`/`XOR`/`NOT` across events and time buckets, cheap `COUNT`
  (popcount), and retention cohort tables (users who did `A` in week `N` who also did `B` in
  weeks `N+1..N+k`).
- **Work:** benchmark workload in `rizzdb-bench` measuring cohort query latency and high-rate
  append write cost on the bitmap index; expose/optimize multi-bitmap set algebra in the query
  engine and SQL/API where needed.

---

## 3. SQL Frontend

- **Parser, binder & type system** *(depends on: logical plan, hash join)*
  - SQL text → AST → bound logical plan with `Decimal`, `Date`, `Timestamp` rules.
  - Open question: own parser (educational) vs. `sqlparser` crate (already in `refs/`).
- **Statement coverage**
  - Queries (filters, grouping, ordering, limits, inner/outer joins), DML (`INSERT`, `UPDATE`,
    `DELETE`), DDL (tables, indexes, `DROP TABLE`, truncate/rename), transactions over owned
    sessions.
  - Cap expression recursion depth.
- **Verification**
  - `sqllogictest`-style corpus and differential testing against the reference model and DuckDB.

---

## 4. Embedding Facade, Server & Network Protocol

- **Public facade crate (`rizzdb`)** *(depends on: —, best designed with server sessions)*
  - Clean embedding API hiding `EngineInner` and internal crates; storage choice on table
    definition rather than `EngineConfig`; named/typed row access instead of positional vectors.
- **Standalone server & wire protocol** *(depends on: SQL frontend, facade)*
  - Standalone server process with one owned session per connection, clean shutdown via
    `Engine::settle`/`close`, and online backup over the server.
  - Restore `Session::read_at` and `Session::sync`; guard against leaked sessions/parked
    transactions holding GC horizons or directory locks.
  - Protocol: PostgreSQL wire protocol (`pgwire` in `refs/`), subset (simple vs. extended
    query) and authentication to be decided when picked.
  - Bridge sync/thread-local engine calls with an async server runtime; unified metrics and
    observability surface.

---

## 5. Engine Robustness, Resource Bounds & Verification

Carried from post-P2 review triage ([review-triage.md](review-triage.md)) — pick items as they
become relevant for scale, long-running servers, or safety.

- **Resource bounds & liveness**
  - **LSM open-fd bound:** fd cache or coalescing small runs (50 M load currently needs raised
    `ulimit -n`).
  - **Index-attach catch-up bound:** bound catch-up by work/time rather than rounds under write
    saturation.
  - **WAL tail trim on backup export:** trim sealed segments to their last frame instead of
    exporting full 4 MiB preallocated segments.
  - **Memory & format caps:** 64 MiB manifest snapshot limit, bitmap value-code reclamation/cap,
    per-row-group byte bound, accounting for conflict table / index roots / key-log memtables
    under `memory_budget`, streaming WAL replay instead of whole-segment reads.
  - **Backpressure & durability polish:** slowdown stage and priority for stalled trees before
    `WriteStalled`; durable failure state for failed ordered-index builds; long-snapshot impact
    on GC horizon and bitmap dirty sets.
- **Verification gaps**
  - Multi-writer crash loops (crashes during group commit with concurrent writers) and a
    black-box concurrency history checker.
  - Fuzzing of WAL, manifest and run decoders; Miri / sanitizer runs.
  - Additional loom models (backup vs. cleanup/close, block cache, real index build, registry
    races).
  - Stronger `SimVfs` fault injection (bit rot on synced data, persistent `ENOSPC`, errors on
    create/rename/read); self-maintaining crash-loop seeds.

---

## 6. Benchmarks, Comparisons & Build Tuning

- **Standing comparison table** ([comparison-table.md](experiments/comparison-table.md)): build
  the driver for PostgreSQL (OLTP), SQLite (embedded) and DuckDB (analytics) and record the
  first baseline column.
- **Query & scale benchmarks:** add e-shop join queries, DataFusion comparison, the
  orders-shaped larger-than-memory run (replacing P2 criterion 7's proxy), and the
  `bitmapist`-style cohort workload.
- **Build & perf checks:** evaluate `lto = "thin"` on the measurement host (cross-crate
  inlining after `rizzdb-index` extraction); measure row-primary vs. column-primary on the same
  workload, single-commit-section scaling, and column-primary key-tree overhead (~43 B/row).
- **Carried from the P3 close:** DuckDB at a current release in the analytics comparison.

---

## 7. Scaling: Partitions & Replication

Formerly P5 — single-node partitioning and primary-follower replication.

- **Partitions:** partition IDs in the public API, partitioned tables, partition pruning in the
  planner, per-partition maintenance.
- **Replication:** follower seeded from an online backup (with optional hard-link export if
  seeding cost demands it), applying the leader's WAL with bounded lag, consistent snapshot
  reads on followers, leader/follower crash loops. Revisit formal specification tooling
  (Quint/TLA+) for the replication protocol.
- **Later / exploratory:** sharding, replicated logs, object storage, distributed transactions.

---

## 8. Future Index Families & Extensions

Longer-term direction (not needed by any current workload):

- **More index families:** JSON-path, full-text inverted, vector (ANN) with exact MVCC
  visibility, geospatial.
- **Extension framework:** versioned, capability-checked extension functions, types and index
  implementations.
- **Isolation:** serializable isolation / predicate conflicts, savepoints (when SQL needs them).

---

## Measurement Host & Cloud Budget

- **Host:** GCE `c3-standard-4-lssd` Spot (4 vCPU, 16 GB, local NVMe, `pd-balanced`) via the
  bench gateway ([bench-gcp.md](bench-gcp.md)), one VM at a time. Larger machines require
  explicit user approval.
- **Standing spend limits** (decision-log row 65): ≤ ≈ $5 per launch, stop and ask before
  passing 75 % of an active budget window (≈ $15 for the next wave of work).
