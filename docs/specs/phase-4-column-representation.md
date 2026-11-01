# Phase 4 — Column representation (M4)

- **Status:** Draft
- **Plan section:** [`docs/prototype-plan.md` → Phase 4](../prototype-plan.md#phase-4--m4-column-representation-3-weeks-largest-risk)
- **ADRs accepted with this spec:** 0007 (column segments with delta merge), 0009 (own batch
  type). Implemented here and already accepted: the commit-stream part of 0003, the `Executor`
  part of 0011, the projection DDL part of 0012. ADR 0008's lifecycle is shared by projections
  (ADR 0007, "Column projections use the same lifecycle"); 0008 itself is accepted in Phase 5.

## Goal and exit criteria

Phase 4 adds the first secondary representation: column **projections** of a table, built from
the row store at a snapshot `T0`, kept current by consuming the commit stream into a delta
store, merged by `RowId` on read, and compacted in the background. Correctness first: a
projection either answers exactly what the row store would, or says `NotCovered`.

Exit criteria:

1. **Snapshot equivalence.** 10 000 seeded histories with projection scans (with and without a
   column filter), interleaved with maintenance steps, compactions, GC and consumer
   disconnects, produce exactly the model's results. At least 90 % of projection scans are
   answered by the column path (not by the row-store fallback).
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

**In scope:** `Batch`/`ColumnVec` (ADR 0009); the commit stream (ADR 0003) and the `Executor`
trait with a manual (deterministic) and a thread executor (ADR 0011); `create_projection` DDL end
to end (record, codec, `DurableState`, checkpoint, recovery, engine catalog); crate
`nexdb-column` with segments, encodings, zone maps, delta store, merge-on-read, coverage,
lifecycle, delta retention and compaction; projection scans on `Txn`/`ReadTxn` with the
write-set overlay; a single-column `ValueRange` filter used for zone-map pruning; the tests above.

**Out of scope:** general predicates, the query builder and automatic access-path selection
(Phase 6); persisted segments (P1, decided in Phase 1.1); dropping projections; multi-column
sort orders; bitmap indexes (Phase 5).

## References studied

- `refs/duckdb/src/storage/table/row_group.cpp`, `row_version_manager.cpp`,
  `update_segment.cpp`: column segments with per-row version information and updates kept
  beside the base data; NexDB keeps the base segment immutable and puts every newer version in
  a delta store merged by `RowId` (ADR 0007).
- `refs/duckdb/src/storage/compression/` (RLE, bit-packing, dictionary): encoding shapes; P0
  uses the three simplest (frame-of-reference bit-packing, dictionary, plain).
- `refs/postgres/src/backend/access/brin/README`: block-range min/max summaries that may only
  produce false positives — the zone-map rule here.

## Design

### Batches (ADR 0009, `nexdb-core`)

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

### Commit stream (ADR 0003)

- The engine keeps a list of subscriptions. After step 6 of the commit section (and after DDL
  publication) it pushes `Arc<Record>` to every subscription, in commit order.
- `Engine::subscribe_at_current() -> (Timestamp, SnapshotPin, Subscription)` takes the commit lock,
  so no record can be published between choosing `Tb = visible_ts`, pinning it and registering.
- Each subscription has a bounded queue (`EngineConfig::stream_capacity`, default 65 536; tests
  use small values). If a push finds it full, the subscription is marked **disconnected** and
  dropped from the list; the committer never blocks.
- A consumer asserts that received timestamps are dense (`prev + 1`).

### Executor (ADR 0011)

```rust
pub enum Step { Progress, Idle }
pub trait Task: Send { fn step(&mut self) -> Step; }
pub trait Executor: Send + Sync { fn spawn(&self, task: Box<dyn Task>); }
```

- `ManualExecutor` stores tasks; tests call `run_step()` (one `step` of each task) and
  `run_until_idle()`. Fully deterministic.
- `ThreadExecutor` runs each task on its own thread, looping `step()` and sleeping 1 ms after
  `Idle`; it is the only engine code allowed to spawn threads (module-level allow citing
  ADR 0011). Dropping it stops the threads.
- The engine spawns one **maintenance task** at `create`/`open` (from `EngineConfig::executor`,
  default a `ThreadExecutor`): each step advances every projection by one lifecycle step or by up
  to `pump_batch` (default 1 024) records.

### Projection DDL (ADR 0012)

```rust
pub struct ProjectionId(u32);                      // nexdb-core, assigned sequentially from 0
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
- A projection is visible in a snapshot's catalog like a table. Projection contents are never
  persisted: after recovery every projection starts `Registered` (ADR 0012).

### Segments (`nexdb-column`)

A segment holds, for one projection, the projected columns of every row visible at `T0`, in
`RowId` order, split into **blocks** of 1 024 rows.

- `row_ids: Vec<RowId>`; per projected column an `EncodedColumn`:
  - `Int64`: frame of reference (block minimum) + bit-packing of `value - min` with the minimal
    bit width per block.
  - `Text`: a sorted dictionary per segment + bit-packed codes.
  - `Float64`, `Bool`, `Json`: plain.
  - Validity: one bit per row.
- **Zone map** per block and column: `min`, `max` (by `Value`'s order, over non-NULL values) and
  `null_count`.
- `Segment::decode(block, column) -> Column` and `Segment::rows(…)`; encodings are pure functions
  with round-trip property tests.

### Filter

```rust
pub struct ValueRange { pub column: ColumnId, pub lower: Bound<Value>, pub upper: Bound<Value> }
```

Keeps rows whose value in `column` is non-NULL, of the column's type, and inside the bounds (SQL
three-valued logic: NULL never matches). Type checks like `KeyRange` (`TypeMismatch`). A block is
skipped if its zone map shows no non-NULL value could be in range. Zone maps prune **segment
rows only**; delta versions are always evaluated (ADR 0007).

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
- **Coverage** = `[T0, complete_through]` while `CatchingUp` or `Ready`; none otherwise.
- **Scan at `T`** (only if covered, else `NotCovered`): segment rows whose `RowId` has no delta
  version in `(T0, T]` and pass the filter (with zone-map block skipping), plus for each `RowId`
  with delta versions in `(T0, T]` its newest such version unless it is a tombstone, if it passes
  the filter. Result in `RowId` order as a `Batch`.

### Lifecycle (shared with Phase 5)

- `Registered → Building`: the maintenance step calls `subscribe_at_current()`, reads the row
  store at `Tb` (under its pin) to build the segment with `T0 = Tb`, sets `complete_through = Tb`,
  releases the pin, and moves to `CatchingUp`.
- `CatchingUp → Ready` when `complete_through >= visible_ts` observed after a pump.
- Any state `→ Registered` when the subscription is found disconnected; the next step rebuilds.
- Reads use the projection in `CatchingUp` or `Ready` if `T` is covered (coverage is what
  matters; `Ready` is informational for Phase 6's planner).

### Delta retention (ADR 0007)

`prune(H)` (called by `Engine::gc` for every projection with the same horizon): for each row,
drop delta versions that have a newer delta version with `commit_ts <= H`. The newest version
visible at `H`, tombstones included, is kept: it hides the segment value. The coverage lower bound
stays `T0` (compaction raises it).

### Compaction

`Engine::compact(projection)` (and a maintenance step when the delta exceeds
`compact_threshold` rows, default 4 096):

1. Pin the current snapshot: `T0' = visible_ts` (`pin_current`).
2. Build a new segment from the row store at `T0'` (no projection lock held).
3. Take the apply lock: new delta = old delta's versions with `commit_ts > T0'`;
   `complete_through = max(complete_through, T0')`; swap segment and delta. Release the pin.

The consumer tracks the last received timestamp separately (for the density check) and skips
records with `commit_ts <= complete_through`: if it lagged behind `T0'`, the records in
`(old complete_through, T0']` are already in the new segment.

Readers that captured the old state under the read lock finished before the swap. Snapshots in
`[T0, T0')` are `NotCovered` afterwards.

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
- `wait_for_coverage` with a `ManualExecutor` runs maintenance steps itself until covered or
  until no progress is possible.

### History changes

- `Op::ScanProjection { txn, filter: Option<(Bound<i64>, Bound<i64>)> }` on the projection of
  `items(category, value)`, filter on `value`; `Op::Pump { steps }`; `Op::Compact`. Behind
  `HistoryConfig::projection_ratio` (default 0; draws only when > 0).
- Result: `OpResult::Projected(Vec<(RowId, Vec<Value>)>)`. The model computes it from its overlaid
  scan. The engine target answers through the column path, waiting for coverage; if the snapshot
  can never be covered (below `T0'` after a compaction) it falls back to `scan_projected` and
  counts the fallback.
- The engine target runs with a `ManualExecutor`; `Pump` runs maintenance steps; the engine's
  stream capacity is small (8), so disconnects and rebuilds happen.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1 | Differential: 10 000 histories (`projection_ratio` 0.3, `gc_ratio` 0.05), every `OpResult` equal to the model; run-wide: ≥ 90 % column-path answers, ≥ 1 000 disconnect-rebuilds, ≥ 1 000 compactions. |
| 2 | Property test: build a projection, stop pumping, commit more; every scan above `complete_through` is `NotCovered`; every covered scan equals the model; after pumping it covers again. |
| 3 | Unit tests: scan at `T0 ≤ T` before compaction, during (a reader holding the read lock while compaction builds), after; coverage after swap; fallback for `T < T0'`. Included in criterion 1 via `Op::Compact`. |
| 4 | Proptests: each encoding round-trips (incl. NULLs, NaN, -0.0, empty and full blocks, `i64::MIN/MAX`); zone maps never exclude a block with a matching row for random `ValueRange`s. |
| 5 | Crash harness (300 seeds): histories with `create_projection` after `items`; halt, crash, open; projections rebuilt; projection scans equal the model at `k`. Codec and `DurableState` tests for the new record kind. |
| 6 | Stress (100 seeds): writers, a `ThreadExecutor` maintenance thread, a thread compacting, readers recording `(ts, scan_projection result)`; replay through the model; every recorded result equals the model at its `ts`. |

## Open questions

None. Resolved on 2026-11-01 by agent judgment (decisions delegated by the user):

1. **Crate placement.** The `Representation` trait moves to `nexdb-log` (next to `Record`), so
   `nexdb-column` can implement it without depending on `nexdb-txn`; `nexdb-txn` re-exports it.
2. **Projection name collisions** reuse `TableExists { name }`; a dedicated error is not worth it
   in P0.
3. **Maintenance granularity:** one task for all projections; building a segment is one step
   (large tables block maintenance during the build, acceptable for P0).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-4/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `Batch`, `ColumnVec`, `ProjectionId`, `ProjectionDef`, `ValueRange` in core | Unit tests | — | Pending | |
| 2 | Projection DDL: record, codec, `DurableState`, checkpoint, recovery ordering; engine catalog | Codec/state tests; recovery test | 1 | Pending | |
| 3 | Commit stream, `Executor`, `ManualExecutor`, `ThreadExecutor`; maintenance task | Unit tests incl. disconnect and density | 2 | Pending | |
| 4 | `nexdb-column`: segments, encodings, zone maps | Exit criterion 4 | 1 | Pending | |
| 5 | Delta store, merge, coverage, lifecycle, retention, compaction; engine scans and `wait_for_coverage` | Exit criteria 2–3 | 3, 4 | Pending | |
| 6 | History ops, differential, crash harness, stress | Exit criteria 1, 5, 6 | 5 | Pending | |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
