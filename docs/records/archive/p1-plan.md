# P1 plan

- **Status:** Approved (2026-11-02, agent judgment; the user delegated P1 through implementation
  on 2026-11-02, with a joint review at the end)
- **Design:** [RFC 0001](rfcs/0001-storage-engine.md) (accepted), ADR-0013–ADR-0022
- **Process:** [development-process.md](../development-process.md): spec → agent review →
  implementation per work item → agent code review → close; definition of done before every
  push (`AGENTS.md`)

## 1. Goal

Turn the P0 prototype into a storage engine that holds data larger than memory, offers
row-primary and column-primary tables behind one authority interface, keeps fresh snapshots
covered, bounds commit latency by a measured invariant, and persists its representations, while
keeping every P0 correctness guarantee (snapshot equivalence, atomic publication, durable
recovery, stable `RowId`, explicit coverage, safe reclamation, deterministic index lifecycle).

**P1 exit criteria:**

1. Row-primary (LSM) and column-primary tables pass the same differential suite against the
   reference authority and against each other, and the crash loop (20/20) with each.
2. Data at least 4× the configured memory budget works for both storages (real file system).
3. Fresh snapshots are always covered by synchronous representations (forced column and index
   queries at `visible_ts` never return `NotCovered`). Narrowed by the Phase 11 spec (ADR-0016
   amendment 8, agent judgment, 2026-11-03): the guarantee holds while the representation is
   `Attached`, for snapshots at or above its lower bound; after a disconnect (a panic in its
   apply), forced queries wait a bounded time (`reattach_wait`, 100 ms) for the rebuilt
   representation to re-attach and then return `NotCovered`. Restated by P2 Phase 25b
   ([P2 decision log](p2-decision-log.md) row 37): with projections retired, the forced column
   query is the table-columns scan, which the table's authority answers at every snapshot at
   or above its lower bound; bitmap indexes keep the Phase 11 narrowing.
4. Lock-hold invariant: CI work bound holds; latency run p99.9 hold ≤ 1 ms, single-row commit
   p99 ≤ 5 ms on `SimVfs` (values may be revised after Phase 10 with a recorded reason).
   Phase 10 measured single-row commit p99 515 µs and p99.9 hold ≤ 128 µs for `Store`,
   `Authority`, `Registry` and `Subscription`; `Projection` (11.8 ms) and `Index` (2.0 ms) miss
   because of whole-structure operations exempt until Phase 11 (ADR-0019 amendment), so their
   1 ms target applies from Phase 11
   ([results](experiments/phase-10-results.md)). Targets unchanged.
5. Write amplification with checkpoints follows change, not database size (L1 run: at most 10×
   the WAL-only figure, against 58× in P0). *Status (Phase 13b, decided by agent judgment (delegated
   2026-11-02), flagged for the P1 joint review):* met at the L1 workload's rate (5.6–7.4×
   debt-inclusive over 600 s with LSM tables); the rate dependence (100 commits/s: 36.5×) and
   the size dependence (7.1× at 1 M → 8.7× at 2 M rows) are open for Phase 17
   ([results](experiments/phase-13-results.md)).
6. Recovery loads persisted representations instead of rebuilding them.
7. V1–V4 re-run; V3 re-run after columnar results.
8. No P0 regression: every P0 test and the 10-minute correctness run (0 divergences).

**Non-goals:** see RFC 0001 section 7 (distribution, SQL parser and wire protocol, serializable
isolation, cost-based planning, approximate indexes, multiple partitions per table).

## 2. Phases

Phases continue P0's numbering. Each phase has a spec in `docs/specs/`, accepts the ADRs it
first depends on, and closes with a retro. Sizes are rough, for ordering only.

| Phase | Title | ADRs accepted | Size |
| --- | --- | --- | --- |
| 8 | Authority interface, reference authority, recent-change table, stable column ids, instrumentation | 0013, 0017 (table part), 0020 (identity part) | M |
| 9 | WAL format 2 and the extended `Vfs` with a real file system adapter | 0018 (WAL, I/O parts) | M |
| 10 | Locks and horizons: two horizons, transaction kinds, pin policy, incremental GC, chunked checkpoints without the mirror, lock-hold invariant | 0017, 0019 | L |
| 11 | Synchronous maintenance on non-blocking structures | 0016 | L |
| 12 | Columnar query results; V3 re-run | 0021 | S |
| 13 | Manifest v2, recovery v2 and the LSM row-primary store | 0014, 0018 (manifest part) | XL |
| 14 | Persisted representations and WAL retention | 0022 | L |
| 15 | Column-primary tables (15a append-only, 15b updates and deletes) | 0015 | XL |
| 16 | Schema evolution: add, rename, drop column | 0020 (DDL part) | M |
| 17 | P1 measurements, findings and review brief | — | M |

### Phase 8 — authority interface

- `Authority` trait (ADR-0013); the P0 version store behind it as the **reference authority**;
  representation builds and the query fallback go through the trait; commit validation goes
  through the **recent-change table** (ADR-0017, with the single P0 horizon until Phase 10).
- Minimal in-memory **append-only column-primary authority** (segment + delta, no persistence)
  to validate the trait early; differential tests: reference vs. columnar.
- `ColumnId` becomes a stable identifier (ADR-0020), before any P1 format is persisted.
- Lock-hold instrumentation: per-lock hold-time histograms and per-hold work counters.
- Exit: all P0 tests pass through the trait; differential suite runs on both authorities;
  instrumentation reports per-lock histograms for the L1 run.

### Phase 9 — WAL format 2 and I/O

- Segment salt mixed into frame CRCs; versioned record kinds; format 1 still readable; the
  Phase 1 embedded-frame test now recovers.
- `Vfs` gains `read_at`, `sync_data`, directory sync; `SimVfs` models them; a `std::fs`
  adapter; process-kill crash tests on a real directory.
- Exit: crash loop on `SimVfs` and the process-kill test pass; format 1 databases open.

### Phase 10 — locks and horizons

- Transaction kinds (`begin_read_only`), conflict and version horizons, monotonic clock seam,
  pin ages; hard limit for read-write transactions; read-only guarantee and budget-based
  revocation; `key_owner` uniqueness check outside the commit section.
- Reference checkpoint from a pinned snapshot in bounded chunks; the `DurableState` mirror
  removed.
- Incremental GC and prunes over change lists in batches of ≤ 1 024; chunked checkpoint reads;
  one maintenance task per asynchronous representation (F4).
- Lock-hold invariant: work bound asserted in CI; latency run measured; group commit decided
  from a real-disk measurement (RFC question 8).
- Exit: CI work bound; latency run figures recorded against the targets.
- Outcome (2026-11-03): group commit **not decided**. The real-disk measurement ran in the
  agent's VM (overlay root, write-back virtio cache): fsync share 92 %, about 7 100 commits/s
  saturated, paced `commit()` p99 5.28 ms; the rule would say "adopt", but the device is not
  decision-grade. Group commit stays off; `rizzdb-experiment commit-disk --dir <local SSD>` is
  run on the user's host in the P1 joint review, and an "adopt" there adds the ADR, spec
  amendment and work item before Phase 11's commit-path work. It does not block Phase 11.
  The same runs show writer starvation on the unfair commit mutex under saturation (W = 16:
  single `commit()` calls up to 4.3 s while no section exceeded 33 ms, per-writer shares
  3 891–11 360; unchanged without checkpoints), which an ordered group-commit queue removes:
  input to the decision on the host.

### Phase 11 — synchronous maintenance

- Chunked append-only delta with sorted-run `RowId` index, overflow dictionary, generations;
  bitmap and dirty-set root of persistent maps; per-row prune; failure semantics
  (`catch_unwind`, per-representation `applied_through`, disconnect); lifecycle handover.
- Loom models: generation swap, root publication, handover.
- Exit: exit criterion 3; commit latency within the Phase 10 targets.

### Phase 12 — columnar results

- `ResultSet` as batches; row view at the API boundary; reference evaluator produces batches.
- Exit: V3 re-run recorded.

### Phase 13 — manifest v2, recovery v2, LSM row store

- Manifest v2 components, `rebuild-required`, recovery v2.
- LSM: memtable (Phase 11 structures), runs with Bloom filters and block index, leveled
  compaction in bounded steps, key index LSM, decoded-block cache, checkpoints as flushes
  (since 13b work item 9 a checkpoint keeps a small memtable in the WAL, ADR-0014 amendment 13).
- Exit: crash loop 20/20 with LSM tables; data 4× the memory budget; differential suite.
- Split into [13a](phases/phase-13a-manifest-v2-and-recovery-v2.md) (manifest v2, recovery v2,
  reference authority) and [13b](phases/phase-13b-lsm-row-store.md) (LSM), agent judgment,
  2026-11-03. **Narrowing of exit criterion 2 for Phase 13** (13b review finding 15): the 4×
  memory run covers the LSM authority's data without projections or indexes, which stay in
  memory until Phase 14; Phase 14 repeats the run with one projection and one index.
- 13a implemented 2026-11-03 (crash loop 20/20 over 10 seeds, process-kill 20/20, 10-minute
  correctness run 0 divergences; results in its spec). 13b's engine items may start.
- 13b implemented 2026-11-03 (all work items reviewed): LSM is the default for new tables; crash
  loop 20/20 over 10 seeds with LSM; data 4× the memory budget met; write amplification
  5.6–7.4× over 600-s windows (work item 9); results in
  [phase-13-results](experiments/phase-13-results.md), open items listed in the 13b retro.

### Phase 14 — persisted representations

- Projection segments and index bitmaps as manifest components; WAL retention across
  components; `rebuild-required` for laggards.
- Exit: recovery loads representations (exit criterion 6); WAL retention tests; the Phase 13b
  4× memory run (real file system) repeated with one projection and one index on the LSM table
  (completes P1 exit criterion 2 for row-primary tables).
- Spec: [Phase 14](phases/phase-14-persisted-representations.md) (approved 2026-11-03, agent
  judgment; size L). **Narrowing of exit criterion 2 for representations** (decided by agent
  judgment (delegated 2026-11-02), flagged for the P1 joint review): projections and indexes stay
  resident in memory in P1 (their files are loaded whole; paging comes with or after Phase 15's
  segment reader), so their memory is O(rows) and outside `memory_budget`; the Phase 14 4× run
  uses a projection `(k, ver)` and a low-cardinality index on `ver` and bounds the heap at
  `memory_budget + 96 MiB` (13b's 64 MiB allowance plus 32 MiB for the representations).
- Implemented 2026-11-13 (all work items reviewed): recovery loads both representations at
  open (ratio 0.034–0.037 against a forced rebuild, P1 exit criterion 6 met); the 4× run with a
  projection and an index stays at ≤ 125.7 MiB against a 160 MiB ceiling (P1 exit criterion 2
  for row-primary tables met); write amplification 5.98–6.05× (criterion 5 kept); latency and
  holds within criterion 4; crash loop 200/200 with representations loaded, process-kill 20/20;
  results in [phase-14-results](experiments/phase-14-results.md). **Representation paging moves
  to P2** (Phase 15 decision 1 builds no segment reader; projections and indexes stay resident,
  O(rows), outside `memory_budget`; decided by agent judgment under the 2026-11-13 delegation,
  flagged for the P1 joint review).

### Phase 15 — column-primary tables

- 15a: persisted segments, generations, forced compaction, key index; append-only.
- 15b: updates and deletes, timestamped delete bitmaps, generation retention to the version
  horizon.
- Exit: exit criteria 1 and 2 for column-primary tables.
- Implemented 2026-11-14 ([spec](phases/phase-15-column-primary-tables.md), decision 1: a
  column-primary table is an LSM table whose row-tree runs use column-format blocks, so 15a and
  15b became one phase; decided by agent judgment under the 2026-11-13 delegation, flagged for
  the P1 joint review). P1 exit criteria 1 and 2 met for column-primary tables: the model and
  query differentials, crash loop 200/200 and process kill 20/20 on column tables; the 4× run
  at ≤ 56.3 MiB against 128 MiB; columnar aggregates at 0.12–0.26 of the row path, 0.33 of the
  bytes; write amplification 4.60–4.71×; results in
  [phase-15-results](experiments/phase-15-results.md).

### Phase 16 — schema evolution

- `ADD COLUMN` with default, `RENAME COLUMN`, `DROP COLUMN` as catalog records; schema versions
  in runs and segments; compaction drops dropped columns.
- Implemented 2026-11-14 ([spec](phases/phase-16-schema-evolution.md), size L): `ADD COLUMN`
  with a default, `RENAME` and `DROP COLUMN` on reference, LSM and column tables; the model and
  query differentials with DDL; a dropped payload leaves the runs (LSM 0.83×, column 0.49× of
  the row-tree bytes); the crash campaign and DDL crashed at every operation pass; results in
  [phase-16-results](experiments/phase-16-results.md). Not in P1 (decided by agent judgment
  under the 2026-11-13 delegation, flagged for the P1 joint review): `DROP PROJECTION` /
  `DROP INDEX`, so a referenced column cannot be dropped; no compaction trigger for dropped
  data.

### Phase 17 — measurements and review

- V1–V4, latency run, write amplification, recovery, larger-than-memory scans and lookups, LSM
  vs. P0 point and range reads; findings; P1 review brief with the decisions taken by agent
  judgment.
- Implemented 2026-11-14 ([spec](phases/phase-17-p1-measurements.md)): all eight P1 exit
  criteria met or met with a recorded narrowing; criterion 5's rate dependence open (58.4× at
  100 commits/s); V1, V2, V4 confirmed, V3 falsified at 0.97 % for lookups that fetch rows;
  [findings](experiments/p1-findings.md), [review brief](p1-review-brief.md),
  [decisions](p1-review-decisions.md). **P1 is ready for the joint review.**

## 3. Risks

| Risk | Mitigation |
| --- | --- |
| LSM and column-primary together are the largest P1 items | Interface and reference first (Phase 8), shared durability model, differential tests between authorities |
| Synchronous maintenance lengthens commits | Gated by the lock-hold invariant (Phase 10); group commit decided from measurement |
| Non-blocking structures are subtle | Loom models for every publication protocol; proptests against the reference |
| Recovery with several components | Manifest v2 and recovery v2 before persisted representations; crash loop per phase |
| Scope | Phases are ordered so that each one leaves the engine working; 15b and 16 can move to P2 if needed, recorded in the review brief |

## 4. Compatibility

P1 databases (WAL format 2, later manifest v2) cannot be opened by P0 binaries: a P0 reader
would treat a format 2 segment as a torn tail. P1 binaries open P0 databases and upgrade them.
