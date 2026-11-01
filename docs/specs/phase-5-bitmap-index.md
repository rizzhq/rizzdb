# Phase 5 — Index framework and bitmap index (M5)

- **Status:** Implemented (2026-11-01; approved 2026-11-01, agent judgment; decisions delegated by the user)
- **Plan section:** [`docs/prototype-plan.md` → Phase 5](../prototype-plan.md#phase-5--m5-index-framework--bitmapfacet-index-2-weeks)
- **ADRs accepted with this spec:** 0008 (bitmap index as candidate superset with recheck),
  amended as below; ADR 0012 amended. Relies on 0003, 0006, 0007, 0011 (accepted).

## Goal and exit criteria

Phase 5 adds the second secondary representation: a **bitmap index** on one column, built and
maintained through the same lifecycle and commit stream as projections (Phase 4). Lookups and
facet counts use the bitmaps as a candidate superset and recheck every candidate against the row
store at the query snapshot, so a wrong bit can cost time but never correctness — provided no bit
is ever missing (the superset invariant).

Exit criteria:

1. **Equivalence.** 10 000 seeded histories with index lookups and facet counts, interleaved with
   maintenance, rebuilds, disconnects and GC, produce exactly the model's results; the index path
   answers most of them (target 90 %, observed share recorded and asserted).
2. **Superset invariant.** Property test: at every covered pinned snapshot, for every value, every
   row whose visible version has that value has its bit set — including after pruning with pins
   held below later updates. Loom models cover the two races that matter (prune ∥ pump,
   query capture ∥ reset).
3. **Lifecycle and recovery.** Index DDL is durable, including across `CommitOutcomeUnknown` and
   checkpoints; after every crash seed an index query is answered correctly from a rebuilt index;
   a rebuild request resets and rebuilds.
4. **Concurrency.** Under a real maintenance thread with writers and GC, every answered index
   lookup and facet count equals the scan path at the same snapshot.
5. **False positives are measured**, not hidden: run-wide counts of candidates, false positives and
   bits removed by pruning are recorded, with absolute minimums in a GC-heavy configuration.

## Scope

**In scope:** `IndexId`, `IndexDef`, `CatalogChange::CreateIndex` through record, codec,
`DurableState`, checkpoint, recovery and the engine's catalog versions; the model's DDL
alignment; crate-level bitmap state using `roaring::RoaringTreemap` per distinct value; lifecycle
shared in behavior with projections (subscribe and backfill, pump, reset on disconnect);
pruning at the GC horizon; `Engine::rebuild_index` with subscription cancellation;
`index_lookup`, `facet_counts` and their scan references; history ops; the tests above.

**Out of scope:** `drop_index` (no DDL removes anything in P0), nullable indexed columns,
multi-column or range indexes, exact versioned bitmaps (ADR 0008 alternative), planner
integration (Phase 6).

## Design

### DDL

```rust
pub struct IndexId(u32);                                    // dense from 0
pub struct IndexDef { pub id: IndexId, pub name: String, pub table: TableId, pub column: ColumnId }
CatalogChange::CreateIndex(IndexDef)                        // codec tag 2
```

- The column must be `NOT NULL` and of type `Int64`, `Text` or `Bool` (`InvalidSchema`
  otherwise); the table must exist; names unique among indexes (`TableExists { name }` reused);
  `UnknownIndex { index }` for an id not in the snapshot's catalog.
- `DurableState` validates and stores index definitions with `created_at` (same rules as
  projections: dense ids, created after the table, `catalog_version` counts all DDL, distinct DDL
  timestamps); the checkpoint encodes them.
- Engine catalog plumbing (all must count index DDL): `VersionStore::catalog_version_at`,
  `latest_catalog_version`, `Representation::apply` (the `unreachable!` arm), and the DDL sort in
  `from_durable`, which becomes one ordered list of `(created_at, DdlRef)`. A test runs
  `create_index`, a write commit and recovery and checks the catalog versions on both sides.
- The model records index DDL like projection DDL (`record_other_ddl`).

### Index state

```rust
struct IndexState {
    def: IndexDef,
    lifecycle: Lifecycle,                         // shared enum with projections
    epoch: u64,                                   // bumped by every reset
    bitmaps: Arc<BTreeMap<Value, RoaringTreemap>>, // value → RowId.sequence; copy-on-write
    built_at: Timestamp,                          // Tb
    complete_through: Timestamp,
    pruned: Timestamp,                            // last prune horizon applied
    subscription: Option<Arc<Subscription>>,
}
```

- **Superset invariant:** for every covered `T` and value `v`, every row whose version visible at
  `T` has `v` is in `bitmaps[v]`.
- **Build** (`Registered` step): read `epoch`; `subscribe_at_current()` → `Tb`, pin; read the row
  store at `Tb` and set one bit per live row; release the pin; install only if `epoch` is
  unchanged (otherwise cancel the new subscription and stay `Registered`);
  `complete_through = Tb`; `CatchingUp`.
- **Pump:** density check as for projections (each record is `complete_through + 1`); for every
  `Put` on the table set the bit of the after-image's value; deletes set nothing; advance
  `complete_through`. `Ready` when caught up. Disconnect → reset. Build and pump
  `debug_assert!(row_id.partition_id == 0)`.
- **Reset** (disconnect or `rebuild_index`): `epoch += 1`, clear bitmaps, cancel the
  subscription (`Subscription::cancel()` marks it disconnected; `publish` drops cancelled
  subscriptions in its `retain`), `Registered`.
- **Coverage** = `[max(Tb, pruned), complete_through]` while built (as projections). Every query
  holds a pin at or above any prune horizon (ADR 0006), so the `max` never excludes an admitted
  query; scans also `debug_assert!(T >= pruned)`.
- **Prune(H)** (from `Engine::gc`, after the row store's GC), decoupled so that the store lock
  and an index lock are never held together (the Phase 4 rule stays):
  1. Under one store read lock, record `A = applied_through` and compute, in one pass over the
     table's chains, `keep[seq]` = the set of values among the row's retained versions at `H`
     (the version visible at `H` plus all newer versions); reclaimed rows are absent.
  2. Under the index write lock, if the index is built, `epoch` is unchanged since step 1 and
     `complete_through <= A`, replace the bitmaps by the filtered ones (a bit `(v, seq)` survives
     iff `v ∈ keep[seq]`; empty bitmaps removed), count `bits_pruned`, set `pruned = H`.
     Otherwise skip this round (the next GC prunes).
  - Why this is safe: every bit in the index comes from commits `<= complete_through <= A`, all of
    which step 1 saw; a commit after `A` cannot have set a bit, and a reset in between changes
    `epoch`. Removing a bit only when no retained version at `H` has the value keeps the invariant
    for all `T >= H`.

### Locks

- The store lock and an index lock are never held at the same time. The index map lock is a leaf,
  like the projection map lock. Maintenance stays serialized by the maintenance mutex and now
  advances projections and indexes.
- A lookup takes the store read lock twice (catalog and type check, then recheck), with the
  index read lock in between and neither nested. This amends "every public operation takes the
  store lock at most once": the pin keeps `read_ts` readable across both acquisitions.

### Queries

```rust
impl Txn<'_> {                       // and ReadTxn, without overlay
    /// Rows whose current value in the indexed column equals `value`, in RowId order.
    pub fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>>;
    /// Number of visible rows per value (values with zero rows omitted), in value order.
    pub fn facet_counts(&self, i: IndexId) -> Result<Vec<(Value, usize)>>;
    /// The same answers from a full row-store scan (reference and fallback).
    pub fn lookup_by_scan(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>>;
    pub fn facets_by_scan(&self, i: IndexId) -> Result<Vec<(Value, usize)>>;
}
```

- Error order, identical in the scan references except the last step: index in the snapshot's
  catalog (`UnknownIndex`), value type (`TypeMismatch`; `Null` is a mismatch), coverage
  (`NotCovered`).
- **Capture:** the coverage check and the `Arc` clone of the bitmaps happen under **one** index
  read lock acquisition (ADR 0008: atomic `(bitmaps, complete_through)`), so a concurrent reset
  cannot hand a covered query empty bitmaps.
- **Lookup:** candidates = `bitmaps[value]`; recheck each candidate's visible row at `read_ts`
  under one store read lock (value must equal); then the shared `overlay()` helper.
- **Facets:** recheck every candidate of every value under one store read lock and keep, per row,
  its rechecked value (a row can be a candidate under several values because of stale bits; it
  counts at most once, under its visible value); then apply the overlay to the row set: own
  written rows of the table are removed from whatever value they had, own live rows are counted
  under their new value (creating groups the bitmaps do not contain); zeros dropped last.
- Counters: `index_scans`, `candidates`, `false_positives` (candidates failing the recheck),
  `bits_pruned`, `prunes_skipped`, `resets`, `rebuilds`.

### Engine API

`Engine::create_index(name, table, column)`, `index_coverage`, `index_lifecycle`,
`wait_for_index(i, ts, timeout)` (same rules as `wait_for_coverage`), `rebuild_index(i)` (reset;
maintenance rebuilds), `index_stats()`.

### ADR amendments

ADR 0008:
- "A query may use the index only if it is `READY` and `T` is in coverage" becomes: coverage
  decides (`CatchingUp` or `Ready`), consistent with projections (Phase 4); `READY` is
  informational.
- Lifecycle is the shared `Registered → CatchingUp → Ready` of projections; `BUILDING` is the
  synchronous build step, and `FAILED` and `DROPPED` are not in P0 (a build error panics the
  maintenance task like other engine bugs; no drop).
- Coverage is `[max(Tb, pruned), complete_through]`.
- Pruning is two-step (compute keep-sets under the store lock, apply under the index write lock if
  nothing newer was applied and the epoch is unchanged) instead of "under the apply lock".

ADR 0012: P0 DDL is `create_table`, `create_projection` and `create_index`; `drop_index` is not
in P0, and `rebuild_index` is an engine operation, not DDL.

### History changes

- `Op::IndexLookup { txn, category }` (one of the generated categories) and `Op::Facets { txn }`
  on an index of `items.category` (Text, NOT NULL); `Op::RebuildIndex`. Behind
  `HistoryConfig::index_ratio` (default 0; no draws when 0). The engine target creates the
  projection only when `projection_ratio > 0` and the index only when `index_ratio > 0`; `Pump`
  advances whatever exists.
- Results: lookups as `OpResult::Rows` (RowId order); facets as `OpResult::Facets(Vec<(Value, usize)>)`.
  The engine target waits for coverage and falls back to the scan path only below the lower
  bound (after a rebuild or reset), counting fallbacks.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1, 5 | Differential A: 10 000 histories (`index_ratio` 0.3, `gc_ratio` 0.05, stream capacity 3); every result equal; index share asserted; fallbacks 0 in histories without reset or rebuild. Differential B: 2 000 histories with capacity 65 536 and `gc_ratio` 0.2; absolute minimums for `bits_pruned`, `false_positives` and prunes that kept an older-value bit for a pinned snapshot. |
| 2 | Property test on a small table: random commits, pins held below later updates, pumps, GC/prunes; after each step check the invariant at every covered pinned snapshot directly against the row store; assert the "kept for a pinned older version" case occurred. Loom: prune ∥ pump of a new value; capture ∥ reset. |
| 3 | Crash harness (300 seeds) with index histories, halts around the `CreateIndex` append (`CommitOutcomeUnknown`) and around checkpoints with indexes; every seed answers an index query after recovery. Codec/state tests; catalog-version test; `rebuild_index` and cancel unit tests; facet overlay unit test (own update v→w, own insert with a new value, own delete) against `facets_by_scan`. |
| 4 | Stress (20 seeds): `ThreadExecutor`, writers, GC, rebuilds, readers comparing index path with scan path at the same snapshot; minimum answered queries; no maintenance panic. |

## Open questions

None; resolved by agent judgment (decisions delegated by the user): the ADR amendments above;
`drop_index` and nullable columns out of P0; bitmaps keyed by `RowId.sequence` per table
(partition 0 only); decoupled pruning.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-5/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Index DDL end to end (core types, record, codec, state, checkpoint, recovery, engine catalog versions, model alignment) | Codec/state/recovery tests; catalog-version test | — | Reviewed | |
| 2 | Index state, lifecycle, pump, prune, cancel, queries, engine API | Unit tests; property test; loom models | 1 | Reviewed | |
| 3 | History ops, differentials A and B, crash harness, stress | Exit criteria 1, 3, 4, 5 | 2 | Reviewed | |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

- Item 1: model alignment for index DDL moves to item 3, where histories first create an index.
  `create_index` publishes the DDL record on the commit stream like other DDL; index state is
  attached in item 2.
- Item 2: prune is split into `KeepSets::compute` (store read lock) and
  `IndexState::apply_prune` (index write lock), and the coverage check plus `Arc` clone is
  `IndexState::capture`, so the loom models run the engine's own code. Both models were checked
  against mutants (no `complete_through > applied` skip; capture ignoring coverage) and fail on
  them. Bitmaps are copy-on-write (`Arc::make_mut` in pump): a pump while a query holds the
  bitmaps clones them, which is acceptable at P0 sizes and is measured in Phase 7.
- Item 2: `Subscription::push` refuses a cancelled subscription, so `publish`'s `retain` drops it
  on the next commit; `Engine::subscription_count` exposes this to tests.
- Item 2: a build that sees a reset (epoch change) on install cancels its subscription and stays
  `Registered` (`discarded_builds`).
- Item 2: property test (200 seeds × 80 steps, stream capacity 8, rebuilds): observed 19 786
  covered checks, 1 220 pruned bits, 2 394 bits kept only for an older retained version;
  minimums 5 000 / 300 / 600.
- Item 3: `RebuildIndex` is drawn at 1 % of generator steps; `IndexLookup` 60 % / `Facets` 40 %
  of index reads. `execute_steps` creates the projection only for histories with
  `ScanProjection`, `Compact`, or `Pump` without index ops, and the index only for histories with
  index ops (the projection is no longer created implicitly for index histories).
- Item 3: the `resets` counter counts resets of a built index only; `disconnects` separates
  disconnect resets. A rebuild of an unbuilt index still bumps the epoch.
- Item 3, deviation: "fallbacks 0 in histories without reset or rebuild" is not asserted.
  Transactions begun before the first build (the index is built lazily by maintenance) are
  legitimately below `Tb` and fall back. The asserted index share covers the concern.
- Item 3, observed on 2026-11-01:
  - Differential A (10 000 histories, capacity 3, `gc_ratio` 0.05): index share 94.8 %
    (59 821 / 3 266), 1 434 disconnects, 29 704 rebuild requests, 227 324 candidates,
    29 218 false positives, 69 894 pruned bits, 77 519 bits kept for an older version.
    Minimums at about 25 %.
  - Differential B (2 000 histories, capacity 65 536, `gc_ratio` 0.2): share 95.3 %,
    4 032 false positives, 18 420 pruned bits, 74 192 bits kept for an older version.
  - Crash harness (300 history seeds): passes with at least 200 seeds rebuilding a durable index.
  - DDL crash sweep (200 seeds, halts within 12 VFS operations around the `CreateIndex` append
    and checkpoints): 92 seeds with the index, 108 without, 108 `CommitOutcomeUnknown`.
  - Stress (20 seeds): 5 762 answered, 238 not covered or timed out, 5 prunes skipped, 0 builds
    discarded, 2 096 pruned bits. Skipped prunes occur only under concurrency; no discarded build
    was observed (the race window is a single build); the branch is `IndexState::install`, unit
    tested after a reset (code review).
- Liveness (code review): rebuild requests arriving faster than a build takes would discard
  every build and keep the index `Registered`; irrelevant at P0 sizes, noted for P1.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | Coverage check and candidate capture not required to be atomic; a reset between them gives a false negative | Fixed: one index read lock for check and `Arc` clone; loom model |
| spec | agent review 1 | Store → index nesting in queries vs index → store in prune can deadlock | Fixed: decoupled prune; the two locks are never held together |
| spec | agent review 1 | Catalog-version functions ignore index DDL; commits would carry a stale version | Fixed: functions listed in DDL; catalog-version test |
| spec | agent review 1 | `rebuild_index` leaves the old subscription live; a build in flight can lose a rebuild | Fixed: `Subscription::cancel`; epoch check at install and prune |
| spec | agent review 1 | NULL semantics undefined and untested | Fixed: indexed columns must be NOT NULL in P0 |
| spec | agent review 1 | Facet overlay under-specified | Fixed: per-row rechecked value, overlay rules, unit test |
| spec | agent review 1 | Tests can pass vacuously (capacity 3, sequential property test, lifecycle not durable, implicit projection, fallbacks) | Fixed: differential B, pins below updates, loom, targeted crash points, gated DDL, fallback assertion |
| spec | agent review 1 | Prune cost under both locks stalls commits | Fixed: one-pass keep-sets, store lock only in step 1 |
| spec | agent review 1 | Coverage lower bound inconsistent with projections | Fixed: `max(Tb, pruned)` |
| spec | agent review 1 | Scan references must share error order; partition assumption | Fixed: stated; `debug_assert` |
| spec | agent review 1 | ADR 0012 and ADR 0008 lifecycle not amended | Fixed: amendments listed |
| spec | agent review 1 | Cut `last_received` and the dead skip | Fixed: removed |
| 3 | code review | Stress tests hung instead of failing when a reader assertion fired (`done` set after joins) | `StopOnDrop` guard in all three stress scopes |
| 2 | code review | Discarded-build branch and both epoch checks untestable (mutant survived) | Build split into `install`, unit-tested after a reset; prune epoch check documented as defence in depth |
| 2 | code review | Loom capture model bypassed `index_capture` | Shared `index::capture` used by queries and the model |
| 2 | code review | `debug_assert!(ts >= pruned)` in capture could never fire | Removed (coverage already includes it; `check_covered` guards the store) |
| 2 | code review | Property-test minimum for kept bits (100) below the noted 600 | Raised to 600 |
| 3 | code review | Kept-for-older counter is cumulative per prune round | `prune_rounds_kept_for_older` added with a minimum |
| 3 | code review | DDL crash sweep never recovered from a checkpoint holding the index; facets compared only with the scan path | Wider halt range; seeds recovering from such a checkpoint counted (≥ 20); facets compared with the model |
| 3 | code review | History crash harness cannot halt before the index DDL; `create_items_index` unwraps | Accepted: halts start at 20 VFS operations; DDL halts are the separate sweep |
| 3 | code review | Stress asserted only answered queries | Minimums for pruned bits and resets of a built index |
| 2 | code review | Liveness under rapid rebuild requests | Noted (Implementation notes) |

## Retro

- A timing-dependent concurrency test let a mutant survive; a deterministic in-crate test that holds the lock replaced it. Prefer deterministic interleavings (or loom) over sleeps for every liveness or ordering property.
- Separate locks with a strict "never held together" rule (store vs index) kept the prune design reviewable; loom models covered the two-step prune.
- Statistics counters (false positives, kept-for-older bits, skipped prunes) were added for tests and later made Phase 7 measurements almost free.
