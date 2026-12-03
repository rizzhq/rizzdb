# Phase 4 — Column representation (M4)

- **Status:** Implemented (2026-11-01; approved 2026-11-01, by agent judgment after two agent review rounds; decisions delegated by the user)
- **Plan section:** [`docs/prototype-plan.md` → Phase 4](../prototype-plan.md#phase-4--m4-column-representation-3-weeks-largest-risk)
- **ADRs accepted with this spec:** 0007 (column segments with delta merge), 0009 (own batch
  type). Implemented here and already accepted: the commit-stream part of 0003, the `Executor`
  part of 0011, the projection DDL part of 0012. ADR-0008's lifecycle is shared by projections
  (ADR-0007, "Column projections use the same lifecycle"); 0008 itself is accepted in Phase 5.

## Goal and exit criteria

Phase 4 adds the first secondary representation: column **projections** of a table, built from
the row store at a snapshot `T0`, kept current by consuming the commit stream into a delta
store, merged by `RowId` on read, and compacted in the background. Correctness first: a
projection either answers exactly what the row store would, or says `NotCovered`.

Exit criteria:

1. **Snapshot equivalence.** 10 000 seeded histories with projection scans (with and without a
   column filter), interleaved with maintenance steps, compactions, GC and consumer
   disconnects, produce exactly the model's results. The column path answers most projection
   scans (target 90 %; the observed share is recorded and asserted as a minimum).
2. **Never stale.** A projection whose delta lags returns `NotCovered` for every snapshot above
   its `complete_through`, and never returns rows that differ from the model (property test).
3. **Compaction.** Scans before, during and after compaction equal the model; after a swap the
   coverage is `[T0', complete_through]`; snapshots below `T0'` are `NotCovered` on the column
   path and still correct through the fallback.
4. **Encodings and zone maps.** Every encoding round-trips (property tests), and zone maps never
   prune a block that contains a matching row (property test).
5. **Durability.** Projection DDL is durable; after a crash and recovery, projections are
   rebuilt and answer correctly (crash harness with projection DDL, at least 300 seeds).
6. **Concurrency.** A stress test with a real maintenance thread, compactions and concurrent
   writers verifies every recorded projection scan against the model.

## Scope

**In scope:** `Batch`/`ColumnVec` (ADR-0009); the commit stream (ADR-0003) and the `Executor`
trait with a manual (deterministic) and a thread executor (ADR-0011); `create_projection` DDL end
to end (record, codec, `DurableState`, checkpoint, recovery, engine catalog); crate
`rizzdb-column` with segments, encodings, zone maps, delta store, merge-on-read, coverage,
lifecycle, delta retention and compaction; projection scans on `Txn`/`ReadTxn` with the
write-set overlay; a single-column `ValueRange` filter used for zone-map pruning; the tests above.

**Out of scope:** general predicates, the query builder and automatic access-path selection
(Phase 6); persisted segments (P1, decided in Phase 1.1); dropping projections; multi-column
sort orders; bitmap indexes (Phase 5).

## References studied

- `refs/duckdb/src/storage/table/row_group.cpp`, `row_version_manager.cpp`,
  `update_segment.cpp`: column segments with per-row version information and updates kept
  beside the base data; RizzDB keeps the base segment immutable and puts every newer version in
  a delta store merged by `RowId` (ADR-0007).
- `refs/duckdb/src/storage/compression/` (RLE, bit-packing, dictionary): encoding shapes; P0
  uses the three simplest (frame-of-reference bit-packing, dictionary, plain).
- `refs/postgres/src/backend/access/brin/README`: block-range min/max summaries that may only
  produce false positives — the zone-map rule here.

## Design

### Batches (ADR-0009, `rizzdb-core`)

```rust
pub enum ColumnVec {
    Int64(Vec<i64>), Float64(Vec<F64>), Bool(Vec<bool>), Text(Vec<Arc<str>>), Json(Vec<Json>),
}
pub struct Column { pub data: ColumnVec, pub validity: Vec<bool> }   // validity[i] = not NULL
pub struct Batch { pub row_ids: Vec<RowId>, pub columns: Vec<Column> }
impl Batch {
    pub fn rows(&self) -> Vec<(RowId, Vec<Value>)>;                    // row view (tests, overlay)
    pub fn from_rows(types: &[DataType], rows: Vec<(RowId, Vec<Value>)>) -> Batch;
}
```

NULL slots hold a type default in `data`. Rows are in `RowId` order. Batches are immutable once
built.

### Commit stream (ADR-0003)

- The engine keeps a list of subscriptions. **Inside the commit section, after applying to the
  store and before `visible_ts.store`**, it pushes `Arc<Record>` to every subscription (row
  commits and DDL alike). Pushes are therefore in commit order, `subscribe_at_current` never sees
  a record twice or misses one, and any snapshot that can observe commit `k` finds record `k`
  already queued. DDL that creates a projection inserts its `Registered` state at the same point,
  before publication, so a snapshot that sees the projection in its catalog always finds its
  state. (A projection's coverage may briefly reach above `visible_ts`; no snapshot can ask for
  it.)
- `Engine::subscribe_at_current() -> (Timestamp, SnapshotPin, Subscription)` takes the commit lock,
  so no record can be published between choosing `Tb = visible_ts`, pinning it and registering.
- Each subscription has a bounded queue (`EngineConfig::stream_capacity`, default 65 536; tests
  use small values). If a push finds it full, the subscription is marked **disconnected** and
  dropped from the list; the committer never blocks.
- A consumer asserts that received timestamps are dense (`prev + 1`).

### Engine shape and executor (ADR-0011)

- `Engine` becomes a handle around `Arc<EngineInner>` (it derefs to the inner state, so existing
  code is unchanged); background tasks hold a `Weak<EngineInner>` and stop when it is gone.
- **The maintenance step** `Engine::maintain() -> Step` (`Progress` or `Idle`) advances every
  projection by one lifecycle step (below) and pumps up to `pump_batch` (default 1 024) records.
  It is the **only** code that changes a projection's structure (segment, `T0`, delta reset), and
  it is serialized by a maintenance mutex (`try_lock`; a concurrent caller gets `Idle`).
  Receiving from the subscription and applying happen under one projection write lock.
- The `Engine` handle owns the executor and stops it (joining its threads) before releasing the
  inner state, so the last `Arc<EngineInner>` is never dropped on a maintenance thread;
  `ThreadExecutor::drop` never joins the current thread.
- ADR-0011's "engine code must not spawn threads" is amended: `ThreadExecutor` is the one
  allowed exception.
- Deterministic tests call `maintain()` themselves; no thread exists unless asked for.
- `pub trait Executor { fn spawn(&self, task: Box<dyn FnMut() -> Step + Send>); }` with one
  implementation, `ThreadExecutor`, which loops the task on a thread, sleeps 1 ms after `Idle`,
  catches a panic in the task and keeps it (`ThreadExecutor::panics()`), and stops on drop. It is
  the only engine code allowed to spawn threads (module-level allow citing ADR-0011).
  `EngineConfig::executor: Option<Arc<dyn Executor>>` (default `None`); if set, the engine spawns
  one maintenance task calling `maintain()`.
- A density violation (gap in the stream) is a bug: `maintain` panics. Under `ThreadExecutor`
  the panic is recorded and the stress test fails on it.

### Projection DDL (ADR-0012)

```rust
pub struct ProjectionId(u32);                      // rizzdb-core, assigned sequentially from 0
pub struct ProjectionDef { pub id: ProjectionId, pub name: String, pub table: TableId, pub columns: Vec<ColumnId> }
CatalogChange::CreateProjection(ProjectionDef)     // codec tag 1
```

- `Engine::create_projection(name, table, columns) -> Result<(ProjectionId, Timestamp)>`, under
  the commit lock like `create_table`: the table must exist in the latest catalog
  (`UnknownTable`), columns non-empty, in range and distinct (`InvalidSchema`), name unique among
  projections (`TableExists` is reused for names; Q2), then a `CatalogRecord` through `Durable`.
- `DurableState` validates and stores projection definitions with their `created_at`; checkpoints
  encode them (the checkpoint encoding changes; no compatibility with Phase 1 files is kept in
  P0). The catalog version counts all DDL; recovery rebuilds the catalog history by sorting all
  DDL by `created_at` (replacing Phase 2's "version `i + 1` is table `i`").
- A projection is visible in a snapshot's catalog like a table; a projection id not in the
  snapshot's catalog is `UnknownProjection { projection }` (new error). Projection contents are
  never persisted: after recovery every projection starts `Registered` (ADR-0012).
- Validation (DDL, `DurableState`, checkpoint load): projection ids dense from 0; names unique;
  table exists and was created earlier; columns non-empty, in range, distinct; all DDL
  `created_at` distinct and `<= visible_ts`; `catalog_version == tables + projections`. The engine's
  catalog history becomes a list of `Table` / `Projection` entries sorted by version.

### Segments (`rizzdb-column`)

A segment holds, for one projection, the projected columns of every row visible at `T0`, in
`RowId` order, split into **blocks** of `block_rows` rows (`EngineConfig::block_rows`, default
1 024; the differential and crash tests use 4 so block boundaries and pruning actually occur).

- `row_ids: Vec<RowId>`; per projected column an `EncodedColumn`:
  - `Int64`: frame of reference (block minimum) + bit-packing of `value - min` with the minimal
    bit width per block.
  - `Text`: a sorted dictionary per segment + bit-packed codes.
  - `Float64`, `Bool`, `Json`: plain.
  - Validity: one bit per row.
- **Zone map** per block for `Int64`, `Float64` and `Text` columns: `min`, `max` (by `Value`'s order, over non-NULL values) and
  `null_count`.
- `Segment::decode(block, column) -> Column` and `Segment::rows(…)`; encodings are pure functions
  with round-trip property tests.

### Filter

```rust
pub struct ValueRange { pub column: ColumnId, pub lower: Bound<Value>, pub upper: Bound<Value> }
```

Keeps rows whose value in `column` is non-NULL, of the column's type, and inside the bounds (SQL
three-valued logic: NULL never matches). Values order by `Value`'s total order: NaN is greatest,
`-0.0` equals `0.0`, so NaN matches `> x` (as PostgreSQL orders it). `column` must be one of the
projection's columns (`InvalidSchema` otherwise). Error order, identical for both scans:
projection in the snapshot's catalog, then filter column and type, then coverage. Type checks like `KeyRange` (`TypeMismatch`). A block is
skipped if its zone map shows no non-NULL value could be in range. Zone maps prune **segment
rows only**; delta versions are always evaluated (ADR-0007).

### Locks

Locks: the commit mutex, the store `RwLock`, one `RwLock` per projection state, the projection
map's `RwLock`, and the registry mutex.

- The projection **map** lock is a leaf: `maintain`, `gc` and readers clone the `Arc`s of the
  states they need and release it before taking any other lock; DDL inserts into it under the
  commit lock only.
- The store lock and a projection lock are **never held together**. A projection scan does the
  snapshot-catalog check under a store read lock, releases it, then takes the projection read
  lock. GC prunes the row store under the store write lock, releases it, then prunes each
  projection under its own write lock.
- The registry mutex is a leaf and may be taken under any other lock (pinning under the commit
  lock, dropping a pin under a projection lock).
- Segment builds read the row store under one store read lock for the whole table, which stalls
  commits for the duration of a build; accepted for P0 (measured in Phase 7).

### Delta store and merge

```rust
struct ProjectionState {
    lifecycle: Lifecycle,          // Registered | Building | CatchingUp | Ready
    segment: Option<Arc<Segment>>, // with its T0
    delta: BTreeMap<RowId, Vec<(Timestamp, Option<Vec<Value>>)>>,   // projected after-images, ascending ts
    complete_through: Timestamp,
    subscription: Option<Subscription>,
}
```

- Each projection has one `RwLock<ProjectionState>`; the consumer holds the write lock while
  applying a record (the **apply lock**), readers hold the read lock for the duration of a scan,
  so `(segment, delta, complete_through)` is captured atomically.
- **Apply** (from the stream; records with `commit_ts <= complete_through` are skipped after the
  density check): for every mutation on the projection's table, append
  `(commit_ts, Some(projected values))` or `(commit_ts, None)`; set `complete_through =
  commit_ts`. Records for other tables or DDL only advance `complete_through`.
- **Coverage** = `[max(T0, pruned), complete_through]` while `CatchingUp` or `Ready`, where
  `pruned` is the highest horizon passed to `prune`; none otherwise.
- **Scan at `T`** (only if covered, else `NotCovered`): segment rows whose `RowId` has no delta
  version in `(T0, T]` and pass the filter (with zone-map block skipping), plus for each `RowId`
  with delta versions in `(T0, T]` its newest such version unless it is a tombstone, if it passes
  the filter. Result in `RowId` order as a `Batch`.

### Lifecycle (shared with Phase 5)

Every transition happens inside `maintain()`. Crate split: `rizzdb-column` holds `Segment` and
`DeltaStore` (apply, prune, merge-scan); `rizzdb-txn` holds the lifecycle, subscription, `pending`
compaction and epoch, because they need the engine's commit stream, registry and row store.

- `Registered`: subscribe (`subscribe_at_current` → `Tb`, pin, subscription), build the segment
  from the row store at `Tb` with `T0 = Tb`, set `complete_through = last_received = Tb`, release
  the pin, bump the projection's **epoch**, move to `CatchingUp`.
- `CatchingUp` / `Ready`: apply up to `pump_batch` queued records; `CatchingUp → Ready` when
  `complete_through >= visible_ts` observed after applying.
- Disconnected subscription (found at any step) → reset to `Registered`: segment, delta,
  `complete_through`, `last_received`, pending compaction all cleared; epoch bumped.
- Reads use the projection whenever `T` is covered, in `CatchingUp` or `Ready`.

### Delta retention (ADR-0007)

`prune(H)` (called by `Engine::gc` for every projection with the same horizon): for each row,
drop delta versions that have a newer delta version with `commit_ts <= H`. The newest version
visible at `H`, tombstones included, is kept: it hides the segment value. Coverage becomes `[max(T0, H), complete_through]`; if
the consumer lags so that the lower bound exceeds `complete_through`, the interval is empty and
every read is `NotCovered` until pumping catches up.

### Compaction

Compaction is two maintenance steps, so commits, pumps, GC, disconnects and rebuilds can happen
in between:

1. **Begin** (a step in `CatchingUp` or `Ready`, when a compaction was requested and none is
   pending): pin
   `T0' = visible_ts` (`pin_current`), build a new segment from the row store at `T0'`, keep it as
   `pending = (segment, T0', pin, epoch)`.
2. **Finish** (the next step for that projection): under the apply lock, if the epoch is unchanged
   and `T0' >= T0`: new delta = the current delta's versions with `commit_ts > T0'`;
   `complete_through = max(complete_through, T0')`; swap segment and delta; bump the epoch.
   Otherwise discard `pending` (with serialized maintenance only a reset can intervene, and a reset
   clears `pending` itself, so the epoch check is a `debug_assert`). Release the pin either way.
   The request flag is cleared at a successful Finish; a reset keeps it, so the compaction is
   retried after the rebuild. Begin and Finish steps also pump.

The consumer tracks `last_received` separately (density check) and skips records with
`commit_ts <= complete_through`: if it lagged behind `T0'`, those records are already in the new
segment. `Engine::compact(p)` only sets the request flag; with `EngineConfig::compact_threshold`
(default `None`, no automatic compaction in P0) maintenance would request it itself.

Snapshots below the new `T0'` are `NotCovered` afterwards (the coverage lower bound only grows).

### Engine API

```rust
impl Txn<'_> {
    /// Projection scan through the column path; `NotCovered` if the snapshot is not covered.
    pub fn scan_projection(&self, p: ProjectionId, filter: Option<&ValueRange>) -> Result<Batch>;
    /// The same result computed from the row store (the reference and the fallback path).
    pub fn scan_projected(&self, p: ProjectionId, filter: Option<&ValueRange>) -> Result<Batch>;
}
// same on ReadTxn
impl Engine {
    pub fn create_projection(&self, name: &str, table: TableId, columns: Vec<ColumnId>) -> Result<(ProjectionId, Timestamp)>;
    pub fn projection_coverage(&self, p: ProjectionId) -> Option<SnapshotInterval>;
    pub fn wait_for_coverage(&self, p: ProjectionId, ts: Timestamp, timeout: Duration) -> bool;
    pub fn compact(&self, p: ProjectionId) -> Result<()>;
}
```

- Both scans apply the transaction's write-set overlay (own rows of that table are removed, then
  re-added projected and filtered); results are equal by construction when covered.
- `wait_for_coverage(p, ts, timeout) -> bool`: returns `false` as soon as `ts` is below the
  current coverage lower bound (permanent, re-checked after every step or poll) or the engine is
  poisoned; `true` once covered. Without an executor it runs `maintain()` itself; a `Registered`
  projection is not decidable yet and keeps being maintained (the build always makes progress).
  Failing to cover a `ts` at or above the lower bound while `maintain()` reports `Idle` is a bug
  and panics. With an executor it waits up to `timeout`.

### History changes

- The projection is `items(id, category, value)` (so `Int64` bit-packing and `Text` dictionaries
  run), created right after `items`, before any transaction.
- `Op::ScanProjection { txn, filter: Option<(Bound<f64>, Bound<f64>)> }` with the filter on
  `value` (`Float64`), bounds drawn from the row-value distribution including NaN, ±inf, -0.0;
  `Op::Pump { steps }`; `Op::Compact`. Behind `HistoryConfig::projection_ratio` (default 0; draws
  only when > 0).
- Result: `OpResult::Projected(Vec<(RowId, Vec<Value>)>)`. The model computes it from its overlaid
  scan. The engine target answers through the column path after `wait_for_coverage`; only if the
  snapshot is below the coverage lower bound (permanent) does it fall back to `scan_projected`,
  and it counts the fallback.
- The engine target calls `maintain()` for `Pump`; the stream capacity is small (8), so
  disconnects and rebuilds happen.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1 | Differential: 10 000 histories (`projection_ratio` 0.3, `gc_ratio` 0.05, `block_rows` 4), every `OpResult` equal to the model. Run-wide minimums (set to about 25 % of observed counts in Implementation notes): column-path share (target 90 %; if unreachable with the disconnect rate, the observed value and the reason are recorded), disconnect-rebuilds, finished compactions, pending compactions discarded by a reset, merged scans (non-empty segment and delta), post-compaction scans with `T > T0'`, scans with at least one pruned block, tombstones hiding segment rows. |
| 2 | Property test with a stream capacity larger than the commits it makes (so the projection lags but stays connected): build, stop pumping, commit more; every scan above `complete_through` is `NotCovered`; every covered scan equals the model; after pumping it covers again. |
| 3 | Unit tests: scans before Begin, between Begin and Finish (with commits in between), and after Finish; coverage after swap; fallback for `T < T0'`; a reset between Begin and Finish discards the pending segment and the compaction is retried. Included in criterion 1 via `Op::Compact` and `Op::Pump`. |
| 4 | Proptests: each encoding round-trips (incl. NULLs, NaN, -0.0, empty and full blocks, `i64::MIN/MAX`); zone maps never exclude a block with a matching row for random `ValueRange`s. |
| 5 | Crash harness (300 seeds): histories with `create_projection` after `items`; halt, crash, open; projections rebuilt; projection scans equal the model at `k`. Codec and `DurableState` tests for the new record kind. |
| 6 | Stress (20 long seeds): writers, a `ThreadExecutor` maintenance task, a thread requesting compactions, readers recording `(ts, scan_projection result)` or `NotCovered` / timeout separately; replay through the model; every answered scan equals the model at its `ts`; a minimum number of answered scans; no recorded task panic. |

## Open questions

None. Resolved on 2026-11-01 by agent judgment (decisions delegated by the user):

1. **Crate placement.** `rizzdb-column` holds the pure data structures (`Segment`, `DeltaStore`);
   the lifecycle and engine wiring stay in `rizzdb-txn` (no dependency cycle).
2. **Projection name collisions** reuse `TableExists { name }`; a dedicated error is not worth it
   in P0.
3. **Maintenance granularity:** one maintenance entry point for all projections and the only
   structural writer; building a segment is one step (large tables block maintenance and commits
   during the build, acceptable for P0); compaction is two steps.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-4/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `Batch`, `ColumnVec`, `ProjectionId`, `ProjectionDef`, `ValueRange` in core | Unit tests | — | Reviewed | aba9d87 |
| 2 | Projection DDL: record, codec, `DurableState`, checkpoint, recovery ordering; engine catalog; `UnknownProjection` | Codec/state tests; recovery test | 1 | Reviewed | d98e9b5 |
| 3 | Engine handle (`Arc`/`Weak`, executor ownership), commit stream pushed before publication, `Executor`/`ThreadExecutor`, `maintain()` skeleton (projection states and their insertion at DDL time arrive in item 5) | Unit tests incl. disconnect, density, panic capture | 2 | Reviewed | 145a6b6 |
| 4 | `rizzdb-column`: segments, encodings, zone maps (configurable block size) | Exit criterion 4 | 1 | Reviewed | 3a9de14 (block size parameter added with item 3) |
| 5 | Delta store, merge-on-read, coverage, lifecycle, engine projection scans, `wait_for_coverage` | Exit criterion 2 | 3, 4 | Reviewed | 54934ff |
| 6 | Retention and two-step compaction with epoch check | Exit criterion 3 | 5 | Reviewed | 54934ff |
| 7 | History ops and differential | Exit criterion 1 | 6 | Reviewed | 760ad3d |
| 8 | Crash harness and stress test | Exit criteria 5–6 | 6 | Reviewed | HEAD |

## Implementation notes

- **Differential statistics** (2026-11-01, 10 000 histories, stream capacity 3, 4-row blocks):
  59 013 column-path scans and 4 001 fallbacks (93.6 %, target 90 %), 1 818 disconnect resets,
  70 722 finished compactions, 105 pending compactions discarded by a reset, 29 555 merged scans,
  32 303 post-compaction scans, 15 063 scans with pruned blocks, 21 312 segment rows hidden by
  tombstones. The test asserts an 85 % column share and about 25 % of the other counts. With
  stream capacity 8 almost no disconnects happened (1 reset), so the test uses 3.
- **Stress oracle:** the concurrent projection test compares every answered column-path scan with
  the row path at the same snapshot instead of replaying through the model; the row path is
  itself verified against the model by the Phase 2 stress test. Observed: 5 670 answered scans,
  330 not covered or timed out, 132 compactions over 20 seeds, no maintenance panic.
- **Crash harness:** 300 seeds with projection histories and halts; at least 200 must leave a
  durable projection, which is rebuilt and compared with the model at the recovered timestamp.
- **Model DDL alignment:** the model records projection DDL (`record_other_ddl`) so commit
  timestamps and snapshot catalog versions match the engine; it does not model projections
  otherwise (their result is computed from the model's overlaid scan).
- **Items 3+4, 5+6 and 7 (with Phase 3 review fixes) landed as combined commits** where their
  code could not build separately.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent round 1 | H1 compaction swap had no generation check (rebuild or second compaction in between gives stale reads) | Maintenance is the only structural writer; two-step compaction with an epoch check and `T0' >= T0` |
| spec | agent round 1 | H2 the deterministic test could not reach the compaction window | Compaction split into Begin/Finish maintenance steps interleaved with history ops |
| spec | agent round 1 | H3 integer filter on a `Float64` column; no `Int64` in the projection | Float bounds incl. special values; projection `(id, category, value)` |
| spec | agent round 1 | M1 stream push location ambiguous | Push and projection-state insertion inside the commit section |
| spec | agent round 1 | M2 lock order unspecified; store/projection deadlock | Locks section: never both; registry a leaf allowed under the commit lock |
| spec | agent round 1 | M3 fallback and 90 % target unsound | Fallback only below the lower bound; `wait_for_coverage` must succeed otherwise; extra run-wide minimums |
| spec | agent round 1 | M4 zone maps vacuous with 16 rows | Configurable block size, 4 in tests |
| spec | agent round 1 | M5 executor does not fit `Engine`; default thread; silent panics | `Arc`/`Weak` handle; no executor by default; panics captured |
| spec | agent round 1 | M6 builds stall commits | Accepted for P0, stated, measured in Phase 7 |
| spec | agent round 1 | L1 ADR-0007 compaction text differs | ADR-0007 amended before acceptance |
| spec | agent round 1 | L2 coverage lower bound after prune | `max(T0, pruned)` |
| spec | agent round 1 | L3 rebuild must reset state | Stated |
| spec | agent round 1 | L4 DDL and recovery validation | Listed; catalog entries become an enum |
| spec | agent round 1 | L5 unknown projection, filter column, error order, ordering of NaN | `UnknownProjection`; `InvalidSchema` for a non-projected filter column; order and NaN stated. Mid-history projection creation not done: the model has no projections in its catalog, so the projection is created before any transaction |
| spec | agent round 1 | L6 lag test could pass via disconnect | Larger capacity in that test |
| spec | agent round 1 | L7 stress test could pass vacuously | NotCovered/timeouts recorded separately; minimum answered scans |
| spec | agent round 1 | L8 item 1 committed before approval; items too large | Items 1 and 4 are pure data types not affected by the review; items 5–6 split into 5–8 |
| spec | agent round 2 | H1 `wait_for_coverage` panics after a rebuild or compaction raises `T0` above `ts` | Lower bound re-checked after every step; `false` when permanent; `Registered` keeps maintaining |
| spec | agent round 2 | M1, M2 projection state and stream push after `visible_ts.store` | Both happen after the store apply and before publication |
| spec | agent round 2 | M3 projection-map lock vs commit lock deadlock | Map lock is a leaf; callers clone `Arc`s first |
| spec | agent round 2 | M4 concurrent `maintain()` callers | Maintenance mutex with `try_lock`; receive and apply under one write lock |
| spec | agent round 2 | M5 epoch-mismatch metric unreachable | Metric is "pending discarded by a reset"; epoch check is a `debug_assert` |
| spec | agent round 2 | M6 `ThreadExecutor` joining itself on drop | Handle owns the executor and stops it first; drop never joins the current thread |
| spec | agent round 2 | M7 block size not configurable | Parameter added to `Segment::build` |
| spec | agent round 2 | M8 crate dependency cycle | Data structures in `rizzdb-column`, lifecycle in `rizzdb-txn` |
| spec | agent round 2 | L1 contradictory coverage text; empty interval | `max(T0, H)` only; empty interval is legal |
| spec | agent round 2 | L2 registry-leaf rule | Registry may be taken under any lock |
| 3, 5 | code review | `wait_for_coverage` panicked when another thread held the maintenance mutex (`try_lock` → `Idle` counted as idle) | Waiters use a blocking `maintain` round; `Idle` now means a genuine round. Deterministic in-crate test holding the mutex; fails on the old code |
| 3 | code review | Dropping one engine stopped a shared `ThreadExecutor` for good (one global stop flag) | `Executor::spawn` returns a `TaskHandle`; the engine stops only its own task. Test: reopen with the same executor |
| 5 | code review | `wait_for_coverage` with `ts > visible_ts` panicked or waited out the timeout | Returns `false` at once |
| 3 | code review | A panic in maintenance poisoned the maintenance mutex and silently disabled it | Poison is recovered (`into_inner`), as for the other locks |
| 5 | code review | Skip-at-or-below-`complete_through` and compaction delta rules masked by the merge filter (equivalent mutants) | `debug_assert!` that a delta record is above the segment's `T0` |
| 5 | code review | Density assert never exercised | Unit test with a gap (`should_panic`) |
| 5 | code review | Commits to other tables advancing coverage untested (surviving mutant) | Two-table test |
| 3 | code review | Push-before-publish not modelled (loom test passed `|| ()`) | Loom model with a subscription; fails on the swapped order |
| 5 | code review | Exit criterion 2 was one deterministic case and pumped everything | Property test with `pump_batch = 1`, pins, GC and compactions (100 seeds) |
| 8 | code review | Crash harness never recovered projection DDL from a checkpoint | `projections_survive_recovery_as_definitions` checkpoints first |
| 8 | code review | Stress oracle is the row path; no filtered scans or write sets under concurrency | Accepted for P0 (recorded deviation); the row path is model-checked separately |
| 3 | code review | Build left `CatchingUp` until the next round although caught up (found by the two-table test) | Build sets `Ready` when `Tb >= visible_ts` |
| spec | agent round 2 | L3 poisoned engine in `wait_for_coverage` | Returns `false` |
| spec | agent round 2 | L4 compaction request semantics | Begin only when connected; flag cleared at Finish; steps also pump |
| spec | agent round 2 | L5 test 3 "during compaction" | Scans between Begin and Finish |
| spec | agent round 2 | L6 executor text vs ADR-0011 | One implementation; ADR-0011 amended for the exception |
| spec | agent round 2 | L7 90 % target inconsistent | Target with recorded observed value; the test asserts the observed-based minimum |
| spec | agent round 2 | L8 item order for DDL-time state insertion | Item 3 only the stream; insertion arrives with item 5 |

## Retro

- The planned schedule risk was real: the largest spec (33 spec findings over two rounds) and the most review rows. Two rounds were justified for the snapshot-correctness design.
- Two-step compaction (build outside the lock, install with an epoch check) became the template for the index prune in Phase 5.
- Mid-implementation design changes (build reaching Ready, T0 assertion) were recorded as amendments promptly; keep amending the spec in the same commit as the code.
