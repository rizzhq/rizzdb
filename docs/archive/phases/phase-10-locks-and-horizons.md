# Phase 10 — Locks and horizons

- **Status:** Implemented (2026-11-03; approved 2026-11-02, agent judgment; P1 delegated by the user 2026-11-02)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 10; P1 exit criterion 4
- **ADRs:** 0017 (two horizons, transaction kinds, pin policy, clock seam; accepted with this
  spec, amendments below), 0019 (lock-hold invariant; accepted with this spec, amendments
  below); amends ADR-0005, ADR-0006, ADR-0011, ADR-0012 through them. Relies on 0013 (authority trait) and 0016
  (quoted: the commit-section tail of a swap or handover is outside the invariant).
- **RFC:** [0001](../rfcs/0001-storage-engine.md) sections 8.1, 8.4, 8.5, questions 4, 8, 11

## Goal and exit criteria

Bound everything a commit can wait for, and bound what old snapshots can hold. After this
phase, no operation outside the commit section holds a lock the commit waits for while it
processes more than N = 1 024 items; read-write transactions cannot hold the recent-change
table for longer than a hard limit; long read-only snapshots are guaranteed for a day and then
kept only within a retention budget; checkpoints no longer run under the commit mutex and the
`DurableState` mirror is gone; maintenance runs one task per asynchronous representation.

1. **Transaction kinds.** `begin()` starts a read-write transaction, `begin_read_only()` and
   `read_at(ts)` read-only ones. A write in a read-only transaction fails with
   `Error::ReadOnlyTransaction` at operation time and buffers nothing; a read-only transaction
   never takes the commit mutex.
2. **Two horizons.** `Engine::horizons()` reports the conflict and the version horizon. The
   recent-change table is pruned at the conflict horizon, authorities and representations at
   the version horizon. A test holds a read-only snapshot while read-write transactions churn
   and GC runs: the recent-change table stays bounded by the writes after the oldest read-write
   `read_ts`, while every version the read-only snapshot needs stays readable.
3. **Read-write hard limit** (simulated clock). At age > `PinPolicy::read_write_limit`
   (default 15 min) a read-write transaction's next operation and its commit fail with
   `SnapshotTooOld`; the commit checks it after pruning and before validation; GC excludes the
   expired pin from both horizons; a read during which the pin was excluded never returns data.
4. **Read-only guarantee and revocation** (simulated clock). A read-only snapshot younger than
   `PinPolicy::read_only_guarantee` (default 24 h) is never revoked. Over budget, GC revokes the
   read-only pins that hold the version horizon and are older than the guarantee, oldest
   snapshot first, until under budget; their next read fails with `SnapshotTooOld`. Retained
   bytes of the reference authority match the model's definition exactly on random histories.
5. **Key uniqueness outside the commit section.** `Txn::insert` checks uniqueness through
   `Authority::key_owner` at its snapshot; in debug builds a commit section that calls any
   authority read method panics (tested).
6. **Checkpoint from a pinned snapshot.** The commit section is held only to capture the
   checkpoint header (catalog, `next_sequence`, `next_txn_id`, `visible_ts`); rows are read
   from a maintenance pin in chunks of ≤ N rows per authority hold; the checkpoint file is
   byte-identical to the P0 encoding of the same state; `Durable` keeps no row state; the
   shadow validator checks every committed record in the differential suites, crash loop,
   process-kill test, correctness run and bench runs; the crash loop (20/20, including the
   checkpoint/WAL interleaving iterations) and the process-kill test pass.
7. **Incremental GC and prunes.** Authority GC, projection delta prune and index prune visit
   only rows on their change lists, in batches of ≤ N per hold, and carry the rest. After a
   complete pass, authority version maps and projection deltas equal the P0 full-walk prune at
   the same horizon; for indexes, D equals P0's D after complete passes without a concurrent
   pump, the superset invariant holds after every step, and bits outside D are exact
   (differential).
8. **One maintenance task per asynchronous representation (F4).** With an executor, every
   projection and index has its own task; a projection build in progress does not delay an
   index's catch-up (deterministic test with a manual executor).
9. **CI work bound.** A test asserts `max_work ≤ 1 024` for every lock class except `Commit`
   over a workload that exercises every bounded operation on tables larger than 3 N rows.
10. **Latency run.** `rizzdb-experiment latency` (L1 workload, `SimVfs`, 60 s) records p99.9
    hold per lock class and single-row commit p99 against the targets (≤ 1 ms, ≤ 5 ms). A
    missed target is recorded with its attribution and either fixed in this phase or revised in
    `docs/p1-plan.md` with the reason (P1 exit criterion 4 allows this once, after Phase 10).
11. **Group commit decided** from the real-disk measurement and decision rule below; RFC
    question 8 closed with the figures.
12. All existing tests pass (in what they assert), and the loom models listed in the test plan
    pass.

## Scope

**In:** transaction kinds; pin kinds, ages, the clock seam; two horizons; the read-write hard
limit; the read-only guarantee and budget revocation with retained bytes for the reference
authority; `key_owner`; chunked authority reads; change lists and incremental GC for the
reference authority, projection deltas and bitmap indexes; checkpoints from a pinned snapshot
and the split of `Durable` into WAL writer and checkpointer; one task per representation; the
work-bound test, the latency run update, the real-disk commit measurement; the commit pipeline
split into named phases (RFC question 8).

**Out:**

- The **flushing rule** of ADR-0017 (in-memory parts retained only by old read-only or
  maintenance pins are flushed to disk): there is nothing to flush to before runs and segments
  exist. It arrives with the components that have on-disk parts: memtables and runs in Phase 13,
  column-primary generations in Phase 15. Phase 10 only reports the oldest pin ages.
- Retained bytes of components other than the reference authority (LSM runs, generations,
  delete bitmaps, key-index history): each component adds its own term when it arrives
  (Phases 13–15). The columnar test authority retains nothing (no updates).
- Non-blocking projection and index structures (Phase 11). Their whole-structure operations
  that remain in Phase 10 are listed as **exempt work** below and are off the commit path.
- Group commit itself: only the decision. If the rule says "adopt", an ADR and a spec
  amendment add it before Phase 11 starts.
- A checkpoint that streams to disk with bounded memory (Phase 13: checkpoints become flushes).
  The checkpoint file is still assembled in memory, as in P0.
- Background GC: `Engine::gc()` stays caller-driven (the bench calls it every 100 ms).

## References studied

- PostgreSQL `src/backend/storage/ipc/procarray.c` (`GlobalVisState`: several horizons for
  different classes of data, computed together) — the model for computing both horizons under
  one registry lock.
- PostgreSQL `src/backend/tcop/postgres.c` (`IdleInTransactionSessionTimeout`): a time limit
  that ends the transaction rather than blocking cleanup; RizzDB ends only the snapshot.
- TiKV `src/server/gc_worker/gc_manager.rs` (safe point from the minimum start timestamp,
  published to GC): horizon published once per GC pass, GC never waits for readers.
- DuckDB `src/storage/checkpoint_manager.cpp` (the checkpoint runs inside its own
  transaction): checkpoint = a reader at a pinned snapshot.
- LevelDB `db/db_impl.cc` (`BuildBatchGroup`) and PostgreSQL `access/transam/xlog.c`
  (`CommitDelay`): the two group-commit designs the decision rule chooses between later.
- TiFlash `DeltaMergeStore_InternalBg.cpp`: per-segment background tasks (F4).

## Design

### Clock seam (ADR-0017, amends ADR-0011)

```rust
// rizzdb_txn::clock
/// Monotonic time in nanoseconds since the clock's origin. Never decreases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MonoTime(pub u64);
impl MonoTime { pub fn saturating_since(self, earlier: MonoTime) -> Duration; }

pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Monotonic: a later call never returns less (Invariant 6 relies on it for pin ages).
    fn now(&self) -> MonoTime;
}
/// `Instant` elapsed since construction (the only engine use of `Instant::now` that decides
/// anything).
pub struct SystemClock { origin: std::time::Instant }
/// Deterministic: starts at 0, moves only through `advance` / `set` (a `set` below the
/// current value panics).
pub struct SimClock { now: AtomicU64 }
impl SimClock { pub fn new() -> Arc<Self>; pub fn advance(&self, d: Duration); pub fn set(&self, t: MonoTime); }
```

- `EngineConfig::clock: Arc<dyn Clock>` (default `SystemClock`).
- `std::time::Instant::now` and `std::time::SystemTime::now` join clippy's `disallowed-methods`
  (ADR-0011 list; `scripts/check-disallowed.sh`'s fixture and expected count updated). Allowed,
  with a local `#[allow]` naming this spec, only in `SystemClock::now` and in measurement code
  that decides nothing: lock-stats helpers, `ProjectionStats::build_nanos`, WAL sync timing,
  the bench and tests. `wait_until_covered`'s timeout is measured with `EngineConfig::clock`
  (review finding 9), so a `SimClock` test controls it too.

### Transaction and pin kinds (ADR-0017, amends ADR-0005 and ADR-0006)

```rust
pub enum TxnKind { ReadWrite, ReadOnly }
pub enum PinKind { ReadWrite, ReadOnly, Maintenance }

impl EngineInner {
    pub fn begin(&self) -> Txn<'_>;                              // ReadWrite at visible_ts
    pub fn begin_read_only(&self) -> Txn<'_>;                    // ReadOnly at visible_ts
    pub fn read_at(&self, ts: Timestamp) -> Result<Txn<'_>>;     // ReadOnly at ts (≥ version horizon)
    pub fn horizons(&self) -> Horizons;                          // computed now (see below)
    pub fn horizon(&self) -> Timestamp;                          // = horizons().version (kept)
}
pub struct Horizons { pub version: Timestamp, pub conflict: Timestamp }
impl Txn<'_> { pub fn kind(&self) -> TxnKind; }
/// Kept so existing callers compile; the kind is a runtime property.
pub type ReadTxn<'e> = Txn<'e>;
```

- **One `Txn` type with a runtime kind** (the `ReadTxn` wrapper becomes an alias; the query
  crate's two `impl_reader!` collapse into one). `insert`, `update` and `delete` on a read-only
  transaction return `Error::ReadOnlyTransaction` before any other check; `commit()` of a
  read-only transaction returns `Ok(None)` without taking the commit mutex (ADR-0005).
- New error in `rizzdb-core`: `#[error("write in a read-only transaction")] ReadOnlyTransaction`.
- **Maintenance pins:** subscription pins (`subscribe_at_current`, used by builds), compaction
  pins (`Pending`), checkpoint pins. They hold the version horizon only, are never revoked or
  expired by the registry, and count toward the oldest-pin metrics, reported per kind and per
  maintenance purpose (`PinAges`: build, compaction, checkpoint).
- **Long operations re-pin per batch where their result allows it** (ADR-0017): GC steps and
  prunes need no pin; builds and checkpoints need one consistent snapshot and keep theirs for
  their duration only (they run to completion within one task step).
- **Pending compactions are cancellable** (review finding 3): a `Pending` compaction holds its
  pin until a later maintenance step installs it, which never happens if the task is not
  stepped. GC cancels (drops, with its pin) a pending compaction that is older than
  `read_only_guarantee`, or that holds the version horizon while GC is over budget;
  compaction is optional work and is requested again later. Counted in
  `RetentionStats::cancelled_compactions`.

### Snapshot registry v2 (ADR-0006 as amended by ADR-0017)

```rust
pub struct SnapshotPin {
    ts: Timestamp, id: u64, kind: PinKind, created: MonoTime,
    state: Arc<PinState>,                  // shared with the registry entry
    registry: Arc<SnapshotRegistry>,
}
pub(crate) struct PinState {
    excluded: AtomicBool,                  // set once, Release; read with Acquire
    horizon: AtomicU64,                    // the version horizon right after the exclusion
}
struct Pins {                              // behind the registry mutex (leaf, `LockClass::Registry`)
    read_write: BTreeMap<(u64, u64), Entry>,   // (ts, id); also creation order (begin pins visible_ts)
    other: BTreeMap<(u64, u64), Entry>,        // read-only and maintenance
    next_id: u64,
}
struct Entry { kind: PinKind, created: MonoTime, state: Arc<PinState> }

impl SnapshotRegistry {
    pub fn pin_current(this: &Arc<Self>, visible: &AtomicU64, kind: PinKind, now: MonoTime) -> SnapshotPin;
    /// `ts` must be in `[version horizon, visible_ts]`.
    pub fn pin_at(this: &Arc<Self>, ts: Timestamp, visible: &AtomicU64, kind: PinKind, now: MonoTime) -> Result<SnapshotPin>;
    /// Excludes every read-write pin older than `limit`, then returns both horizons.
    pub fn horizons(&self, visible: &AtomicU64, now: MonoTime, limit: Duration) -> Horizons;
    /// Excludes `pin` (its owner found it expired); returns the stored horizon.
    pub fn exclude(&self, pin: &SnapshotPin, visible: &AtomicU64) -> Timestamp;
    /// Revokes one read-only pin holding the version horizon if it is older than `guarantee`.
    pub fn revoke_horizon_holder(&self, visible: &AtomicU64, now: MonoTime, guarantee: Duration) -> Revocation;
    pub fn ages(&self, now: MonoTime) -> PinAges;   // oldest age per kind, counts
}
pub enum Revocation { Revoked { ts: Timestamp }, HolderProtected, NothingPinned }
```

- **Exclusion** (expiry of a read-write pin, revocation of a read-only pin) happens only under
  the registry lock: remove the entry from its map, recompute the version horizon `h`, store
  `state.horizon = h`, then `state.excluded = true` (Release). An excluded pin counts in
  neither horizon. `SnapshotPin::drop` removes its entry if it is still present.
- **Clock reads under the lock:** `pin_current` and `pin_at` read `now` (for `created`) inside
  the registry lock, so creation order of read-write pins equals their `ts` order (review
  finding 8); the `now` parameters above are a clock reference in the implementation.
- **Horizons** (under the registry lock): walk `read_write` from its first entry and exclude
  entries with `now − created > limit` (they form a prefix: `begin` pins `visible_ts`, which only
  grows, and reads `now`, under this lock); then `conflict = first(read_write).ts` or
  `visible_ts`, and `version = min(conflict, first(other).ts)`. Each exclusion is one work item;
  at most `WORK_BOUND` exclusions per hold — if more remain, the hold is released and the walk
  continues in a new hold before the horizons are returned (review finding 4a).
- **Monotonicity** (ADR-0006): a new pin is registered at or above the min of the remaining
  entries, which is never below a horizon already returned, because exclusion only removes
  entries. Both horizons are therefore monotonic.
- **Revocation** (`revoke_horizon_holder`): let `v` be the version horizon. If no entry has
  `ts = v` → `NothingPinned`. If any entry at `v` is a read-write or maintenance pin, or a
  read-only pin with `now − created ≤ guarantee` → `HolderProtected` (revoking a pin above an
  unrevocable holder frees nothing). Otherwise exclude the read-only entry at `v` with the
  smallest `created` → `Revoked`. Callers loop (see GC).

### Liveness of a snapshot: the read guard

Every `Txn` method that reads snapshot data (catalog reads included, so the rule is uniform)
runs:

1. **Enter:** if `pin.excluded()` → `SnapshotTooOld { requested: read_ts, horizon:
   pin.horizon() }`. For a read-write transaction also: if `clock.now() − created > limit`,
   call `registry.exclude(&pin)` and fail the same way.
2. **Read** as today.
3. **Leave:** if `pin.excluded()` (Acquire) → `SnapshotTooOld`, discarding the result **or
   error** of step 2 (a `NotCovered` caused by the prune that followed the exclusion is
   reported as `SnapshotTooOld`).

Why it is sound: GC prunes only at horizons computed after the exclusion; the exclusion's
Release store happens before the horizon computation returns, and a prune's effect reaches a
reader only through the lock the prune held (authority, projection, index). A reader that
observed any pruned state therefore observes `excluded = true` in step 3. A loom model checks
it (test plan).

Consequences for the read paths:

- Authority reads at a snapshot below the authority's lower bound must be **safe but may be
  wrong** (they are discarded). `RefAuthority::check_covered` keeps its debug assertion for
  `ts ≤ applied_through` only; the lower-bound check moves to `Txn`: `coverage()` is read
  **before** step 3, and only if step 3 then finds the pin live does
  `debug_assert!(lower <= read_ts)` run (a pin live after the coverage read was live during it,
  so the lower bound cannot have passed it; review finding 2).
- The Phase 8 debug **cross-check** (`Txn::cross_check`, run inside the commit section in debug
  builds) reads authorities, so it runs under the read guard too: if the pin is excluded after
  it, its verdict and its "reclaimed under a pin" assertion are skipped (the commit then fails
  with `SnapshotTooOld` anyway, because liveness is re-checked after it; review finding 2).
- The `expect("index rows are visible")` calls in `index_lookup` and `fetch_from_store` become
  "if the pin is excluded, `SnapshotTooOld`; else panic (engine bug)". No other read path
  `expect`s on snapshot data (checked in review).
- Write operations (`insert`, `update`, `delete`) run the same guard (they read).

### Two horizons and the commit section

- `EngineInner::conflict_horizon: AtomicU64` (exists) is raised by GC to `Horizons::conflict`
  (`fetch_max`, Release) **after** the registry call returned. Each data commit prunes the
  recent-change table up to it (budget `max(1 024, 2 × writes)`, Phase 8 review), as today.
- **Commit order inside the section** (the order is the protocol; loom model below):
  1. lock the commit mutex; poisoned → `Poisoned`;
  2. load `conflict_horizon` (Acquire) and prune the recent-change table up to it;
  3. **liveness:** `pin.excluded()`, or `clock.now() − created > limit` (then `exclude`) →
     `SnapshotTooOld`, not counted as a conflict;
  4. compute keys, validate against the recent-change table (debug cross-check under the read
     guard), durable append, record, apply, publish (unchanged).

  If step 3 finds the pin live, the horizon loaded in step 2 was not computed with this pin
  excluded (an exclusion happens before the horizon that relies on it is published), so it is
  at or below `read_ts` and no entry this transaction needs was pruned. Checking liveness
  before step 2 would be wrong: an exclusion and horizon publication between the check and the
  load would prune entries the validation needs.
- **Invariant:** the recent-change table is pruned **only inside the commit section** (by data
  commits, step 2). GC only publishes the horizon. The argument above depends on it; the loom
  model asserts that no prune happens outside the section (review finding 10).
- A read-write transaction with an empty write set still checks liveness at `commit()` (ADR
  0017: "at commit past it"), outside the section, and returns `Ok(None)` when live.
- **Error precedence of `commit()`:** `Poisoned`, then `SnapshotTooOld`, then `WriteConflict`,
  then durable errors.

### Key uniqueness outside the commit section (ADR-0017)

```rust
/// The row holding `key` visible at covered snapshot `ts` (uniqueness at insert time).
fn key_owner(&self, ts: Timestamp, key: &Value) -> Option<RowId>;
```

- `Txn::insert` checks the overlaid view with `key_owner` (no row clone) plus its own writes,
  as `overlaid_by_key` does today; `get_by_pk` keeps `get_by_key`.
- The commit-section guard sets a thread-local `IN_COMMIT_SECTION` (in **all** builds; it is
  also what decides whether a hold reports work, see the lock-hold invariant); every
  authority read method (`get`, `get_by_key`, `key_owner`, `scan_chunk`, `scan`,
  `scan_key_range`, `retained_rows`) starts with `debug_assert!(!in_commit_section())`. The
  Phase 8 debug cross-check (`Txn::cross_check`, which calls `get`, `changed_after`,
  `key_changed_after` inside the section) clears the flag for its duration and reports no
  work.

### Authority trait changes (ADR-0013, Phase 10 shape)

```rust
// rizzdb_core
/// A bounded slice of a table at a snapshot, in `RowId` order: each live row with the
/// `commit_ts` of its visible version. `resume_after: None` means the scan is complete.
pub struct RowChunk { pub rows: Vec<(RowId, Timestamp, Row)>, pub resume_after: Option<RowId> }

pub trait Authority: Send + Sync {
    // unchanged: coverage, allocate_sequence, supports_updates, apply, get, get_by_key, restore,
    // finish_recovery, changed_after, key_changed_after (debug cross-check)
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Option<RowId>;
    /// Walks at most `max` row chains after `after` under one lock hold (`max` items).
    fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> RowChunk;
    /// Provided: loops `scan_chunk` with `WORK_BOUND`, releasing the lock between chunks.
    fn scan(&self, ts: Timestamp) -> Vec<(RowId, Row)>;
    /// Chunked internally: at most `WORK_BOUND` keys walked per hold, resumed after the last key.
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Vec<(RowId, Row)>;
    /// One GC step at `horizon`: raises `lower` to `horizon`, then processes at most `max`
    /// change-list entries at or below it. `more` = entries at or below `horizon` remain.
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep;
    /// Retained versions at `horizon` of `rows` (at most `WORK_BOUND`), with the
    /// `applied_through` they reflect, under one hold (index keep-sets). Replaces `retained_at`.
    fn retained_rows(&self, horizon: Timestamp, rows: &[RowId]) -> (Timestamp, Vec<(RowId, Vec<(Timestamp, Option<Row>)>)>);
    /// ADR-0017 retained bytes between the two horizons (definition below); O(log n).
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64;
    /// Encoded bytes of the latest version of every live row (the budget's "live data size").
    fn live_bytes(&self) -> u64;
    /// O(1) maintained counters (tests and measurements); `latest` becomes a provided method
    /// over `scan_chunk` at `applied_through`.
    fn version_count(&self) -> usize;
    fn key_count(&self) -> usize;
}
pub struct PruneStep { pub stats: GcStats, pub more: bool }
```

- Chunked reads are consistent: a reader holds a pin at `ts ≥` the version horizon, versions at
  or below `ts` are never changed by apply, and GC keeps the version visible at any horizon
  `≤ ts`, so reading chunk by chunk returns exactly the snapshot (loom model and proptest).
- `WORK_BOUND = 1 024` lives in `rizzdb_txn::locks`; `EngineConfig::work_batch`
  (`#[doc(hidden)]`, default `WORK_BOUND`) lets tests lower every batch size (GC, chunked reads,
  prunes, checkpoint reads) at once.
- `AppendOnlyColumnar`: `scan_chunk` over its `RowId` map; `prune` raises `lower` and reports
  `more: false`; `retained_bytes` is 0; `live_bytes` sums row sizes at apply.
- `get_by_key` and `key_owner` walk the key's `RowId` set (rows that held the key since the last
  prune of their chains); each `RowId` is one item. The set is small unless a key is deleted and
  reinserted many times between GCs; the work counter shows it if it happens.

### Reference authority: change list, incremental GC, retained bytes

```rust
struct Versions {
    lower: Timestamp, applied_through: Timestamp,
    rows: BTreeMap<RowId, Vec<Version>>, keys: BTreeMap<Value, BTreeSet<RowId>>,
    /// Updates and deletes in commit order (inserts create single-version chains, nothing to
    /// reclaim, so a bulk load adds no entries).
    changes: VecDeque<Change>,
    /// `cum` of the last entry popped (prefix sums continue across pops).
    popped_cum: u64,
    live_bytes: u64, version_count: usize,
}
struct Change { commit_ts: Timestamp, row: RowId, cum: u64 }   // cum = Σ superseded bytes so far
```

- **Apply:** for an update or delete of row `r` at `t`, the superseded version is `r`'s
  previous version (always a row: a `RowId` is never reused after a delete). Push `Change {
  t, r, cum: last_cum + size(prev) }`. `live_bytes += size(new) − size(prev)` (a delete adds
  nothing). `size(row)` = `rizzdb_log::codec::row_len(row)`, the length `put_row` would write
  (new helper, tested equal); a tombstone has size 0.
- **Prune step at `H`:** `lower = max(lower, H)`; pop up to `max` entries with `commit_ts ≤ H`
  from the front; for each, apply P0's per-row rule to `r`'s chain at `H` (keep the version
  visible at `H` unless it is a tombstone, and everything newer; a chain that becomes empty is
  removed with its key-set entry). Entries above `H` stay (carry-over). A row appears once per
  update; repeated visits are idempotent.
- **Completeness:** a version becomes reclaimable at `H` only when a newer version with
  `commit_ts ≤ H` exists; that newer version's entry has `commit_ts ≤ H`, so a complete pass
  visits the row. Hence a complete pass equals the P0 full walk (differential test).
- **Retained bytes** (ADR-0017, measurable definition for the reference authority): the sizes
  of the versions that a prune at the conflict horizon would remove but a prune at the version
  horizon keeps:

  `retained(Hv, Hc) = Σ size(prev(w))` over every update or delete `w` with `Hv < w.commit_ts ≤ Hc`

  (a superseded version is reclaimable at `H` iff its successor is at or below `H`).
  Computed as `cum_at(Hc) − cum_at(Hv)`, where `cum_at(x)` is the `cum` of the last entry with
  `commit_ts ≤ x` (binary search in `changes`), or `popped_cum` if there is none. Versions that
  are reclaimable at `Hv` but not yet reclaimed (a pass in progress) are not retained by
  definition.
- After recovery `changes` is empty and `live_bytes` is rebuilt by `restore`.
- **Debug checks moved from the durable layer** (the mirror's validation disappears, see
  checkpoints): `apply` debug-asserts that a delete or update finds a live row, that an update
  keeps the key, and that an inserted key has no live owner.

### GC, retention budget and revocation (ADR-0017)

```rust
pub struct PinPolicy {
    pub read_write_limit: Duration,       // 15 min
    pub read_only_guarantee: Duration,    // 24 h
    pub retention_budget: RetentionBudget,
}
pub enum RetentionBudget {
    /// max(live bytes of all authorities, `min_bytes`); default `min_bytes` = 1 GiB.
    Auto { min_bytes: u64 },
    Fixed(u64),
}
pub struct RetentionStats {
    pub horizons: Horizons, pub ages: PinAges,
    pub retained_bytes: u64, pub live_bytes: u64, pub budget: u64,
    pub over_budget: bool,                 // last GC ended over budget with nothing revocable
    pub revocations: u64, pub over_budget_passes: u64, pub expirations: u64,
    pub cancelled_compactions: u64,
}
impl EngineInner { pub fn retention(&self) -> RetentionStats; }
```

`Engine::gc()` (serialized by a GC mutex; concurrent callers wait):

1. `now = clock.now()`; cancel every pending compaction older than `read_only_guarantee`
   (projection write hold: take `Pending`, drop it with its pin); `h = registry.horizons(visible,
   now, limit)` (excludes expired read-write pins).
2. **Budget loop:** `retained = Σ authority.retained_bytes(h.version, h.conflict)`,
   `budget = policy.budget(Σ live_bytes)`. While `retained > budget`:
   `registry.revoke_horizon_holder(..)`; on `Revoked` recompute `h` and `retained` and
   continue; on `HolderProtected`, if a pending compaction's pin is at `h.version`, cancel it,
   recompute and continue; otherwise set `over_budget`, count the pass, stop (the guarantee
   wins; writes continue until the disk is full — no disk in Phase 10, so this is metrics
   only).
3. `conflict_horizon.fetch_max(h.conflict)` (Release).
4. For every authority: `prune(h.version, work_batch)` until `more` is false (each step one
   hold). Then projections, then indexes (below).

The engine has no logger: the "warning" of ADR-0017 is `RetentionStats::over_budget` and its
counter; the bench prints them.

### Incremental representation prunes

**Projection delta** (`rizzdb-column::DeltaStore`):

- `apply` pushes `(ts, RowId)` onto a new `shadowed: VecDeque` when the row's chain was not
  empty (only chains with two or more versions can lose one).
- `prune_step(horizon, max) -> bool` pops at most `max` entries `≤ horizon` and trims each
  row's chain to the newest version `≤ horizon` and later ones (P0 rule, tombstones kept);
  returns whether entries `≤ horizon` remain. `prune` (full) stays for tests as the oracle.
- `EngineInner::prune_projections(H)`: per projection, first a write hold that sets
  `pruned = max(pruned, H)` (coverage shrinks before anything is removed), then steps of
  `work_batch` entries, one write hold each.
- Slot compaction (`dead > max(1 024, live)`) and the compaction finish (`DeltaStore::after`)
  still rewrite the whole delta under the projection lock: **exempt work** (below).

**Bitmap index** (per-row prune over the dirty set, Phase 7c's D):

- Rows outside D have exact bits, so only D rows can need pruning. `IndexState` adds
  `dirty_by_ts: BTreeSet<(Timestamp, u64)>` beside `dirty_since` (pump keeps both).
- A pass at `H`: (1) index write hold: skip if `Registered`; `pruned = max(pruned, H)`;
  remember `epoch`. (2) Repeat: index read hold — take up to `work_batch` sequences from
  `dirty_by_ts` with `ts ≤ H` after the cursor; none → done. Authority read hold —
  `(C, keep) = retained_rows(H, batch)`. Index write hold — stop if `epoch` changed; for each
  batch row still in D with `dirty_since ≤ C`: remove its bits for values not in its keep-set
  (each value bitmap is intersected once with the batch's bitmap); if the row is settled
  (its only retained version is `≤ H`) and `dirty_since ≤ H`, remove it from D. Rows with
  `dirty_since > C` (a version pumped after the keep-set was captured) are skipped and stay in
  D. This is the RFC 8.4 per-row rule; it replaces P0's "skip the round if anything newer was
  applied".
- Work per hold is the batch's rows; the intersection costs one roaring operation per indexed
  value, which is fine for the low-cardinality columns bitmap indexes are for and is replaced
  by the per-row root in Phase 11.
- `Authority::retained_at` and `KeepSets::compute` over the whole table are removed.

### Checkpoints from a pinned snapshot (amends ADR-0012's P0 practice; ADR-0002 deviation ends)

**`rizzdb-log` split.** `Durable` keeps the WAL writer and a row-free **meta state**; the
checkpointer becomes a separate object the engine locks on its own:

```rust
pub struct DurableMeta {                     // also the checkpoint header
    pub visible_ts: Timestamp, pub catalog_version: CatalogVersion, pub next_txn_id: TxnId,
    pub tables: BTreeMap<TableId, TableMeta>,
    pub projections: BTreeMap<ProjectionId, (ProjectionDef, Timestamp)>,
    pub indexes: BTreeMap<IndexId, (IndexDef, Timestamp)>,
}
pub struct TableMeta { pub def: TableDef, pub created_at: Timestamp, pub next_sequence: u64 }

pub struct Durable { meta: DurableMeta, wal: WalWriter, report: RecoveryReport }
pub struct Opened { pub durable: Durable, pub checkpointer: Checkpointer, pub state: DurableState }
impl Durable {
    pub fn create(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<(Durable, Checkpointer)>;
    /// Recovery as today; `state` is the recovered full state, handed over once.
    pub fn open(vfs: Arc<dyn Vfs>, config: DurableConfig) -> Result<Opened>;
    pub fn meta(&self) -> &DurableMeta;
    /// Validates against the meta state, appends, applies to the meta state.
    pub fn commit(&mut self, record: Record) -> Result<()>;
    pub fn poisoned(&self) -> bool;
    pub fn recovery_report(&self) -> &RecoveryReport;
}
pub trait CheckpointSource {
    /// Rows of `table` at the header's `visible_ts` after `after`, in `RowId` order.
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk>;
}
impl CheckpointSource for DurableState { /* recovery's re-persist and tests */ }
impl Checkpointer {
    /// Steps 1–2 of ADR-0012 for the state `header` + `source`; `Ok(false)` if the current
    /// manifest already names `header.visible_ts`.
    pub fn write_from(&mut self, header: &DurableMeta, source: &mut dyn CheckpointSource) -> Result<bool>;
    pub fn checkpoint_ts(&self) -> Option<Timestamp>;
    pub fn cleanup(&self);                   // unchanged
}
/// The P0 facade (`Durable` + full `DurableState` mirror + checkpoints from the mirror), kept
/// for `rizzdb-log`'s own tests and as the reference of the checkpoint byte-equality test. The
/// engine does not use it.
pub struct MirroredDurable { .. }            // create, open, commit, checkpoint, state()
```

- **Meta validation** keeps every rule that needs no rows: dense `commit_ts`, catalog version,
  every catalog-record rule, known tables, partition 0, non-empty and strictly sorted
  mutations, `check_row` against the definition. **Dropped** at runtime (they need rows):
  delete of a missing row, changed primary key, duplicate primary key. The engine guarantees
  them (operation-time checks, `key_owner`, the recent-change table); `RefAuthority::apply`
  debug-asserts them; recovery still validates every replayed record against the full
  recovered state.
- **Risk and its mitigation** (review finding 1). An engine bug that commits a record breaking
  a dropped rule would now be appended and acknowledged, and the next recovery would fail with
  `WalCorrupted`: the database would not open. Debug assertions do not cover release builds
  and run after the append. Therefore:
  - **Shadow validator** (`rizzdb_txn::testing::ShadowValidator`, test and bench support): a
    `DurableState` fed from a commit-stream subscription taken at engine start (or after
    recovery, seeded from `Opened::state`), which runs `validate_and_apply` on every record
    and panics with the record's description on the first violation. It is enabled in the
    model differential suites, the conflict and stress tests, the crash loop, the
    process-kill test (child side), the 10-minute correctness run and every bench run. Its
    subscription uses an unbounded capacity in these harnesses (a disconnect fails the run).
  - **Recovery names the record:** a replay validation failure reports `WalCorrupted` with a
    reason that names the commit timestamp, record kind, table, `RowId` and key of the
    offending mutation and the violated rule.
  - Recovery **fails hard** on such a record (no automatic skip). An operator option "stop
    replay before the record and report the lost suffix" is a follow-up for Phase 13
    (recovery v2), recorded in the ADR-0017 and ADR-0019 amendments.
- **Meta apply:** `visible_ts`, catalog, `next_txn_id = max(.., txn_id + 1)`,
  `next_sequence = max(.., row_id.sequence + 1)` per mutated table.
- **Encoding is unchanged:** `write_from` writes exactly `DurableState::encode`'s bytes. Each
  table's rows are encoded into a per-table buffer while counting, then `len` and the buffer
  are appended (the row count precedes the rows). Recovery, `load_checkpoint` and the manifest
  are untouched.
- The WAL writer and the checkpointer touch disjoint files except for cleanup, which deletes
  only segments whose successor starts at or below `checkpoint_ts + 1` (immutable once rolled
  over; the writer never reopens them: rollover uses the in-memory salt of the segment it
  closes). Both may now run concurrently; the crash loop tests this interleaving explicitly
  (test plan, review finding 5).

**Engine protocol** (`EngineInner::checkpoint`):

1. Lock the **checkpoint mutex** (`EngineInner::checkpointer: Mutex<Checkpointer>`; ADR-0012's
   single writer; lock order: checkpoint mutex → commit mutex).
2. Commit-section hold (brief, O(catalog)): poisoned → `Poisoned`; `header =
   durable.meta().clone()`; a **maintenance pin** at `visible_ts` (equal to
   `header.visible_ts` under the section). Release the section.
3. If `checkpointer.checkpoint_ts() == Some(header.visible_ts)` → done (no-op, as P0).
4. `write_from(&header, &mut EngineSource { ts, work_batch })`: `next_chunk` resolves the
   table's authority (store read hold, released) and calls `scan_chunk(ts, after, work_batch)`.
   Encoding, file writes, syncs, rename and manifest run without engine locks. Then `cleanup`.
5. Drop the pin. An I/O error returns `Err` and leaves the engine usable (P0 behavior); a crash
   at any point leaves the previous manifest in force (ADR-0012 order unchanged).

**Recovery:** `Engine::open` builds authorities from `Opened::state` and drops it; the
engine holds no second copy of the rows (the mirror cost about one row image per live row,
F7; the change is measured with `rizzdb-bench`'s `memory` binary and recorded).

### One maintenance task per asynchronous representation (F4)

- `EngineInner` keeps `executor: Option<Arc<dyn Executor>>`, a `Weak<EngineInner>` to itself
  (`Arc::new_cyclic`), and `tasks: Mutex<BTreeMap<RepId, TaskHandle>>` with
  `enum RepId { Projection(ProjectionId), Index(IndexId) }`.
- At start, one task per existing projection and index; `create_projection` and
  `create_index` spawn the new representation's task after publication. A task step is
  `weak.upgrade().map_or(Done, |e| e.maintain_one(rep))`.
- Each representation's map value gains a **maintenance mutex** (`try_lock`; busy → `Idle`), so
  a task and a caller of `maintain()` never maintain the same representation at once. The
  engine-wide `maintenance` mutex is removed; `maintain()` (no executor) runs one round over
  all representations, each under its own mutex; `wait_until_covered` uses the blocking
  variant for the representation it waits for.
- `Engine::drop` stops and drains every task before releasing the inner state (as today for
  the single task).
- Builds (segments, bitmaps) read with `scan_chunk` from their pin, so a long build releases the
  authority lock every `work_batch` rows and delays only its own representation.

### Lock order (complete, Phase 10)

checkpoint mutex → commit mutex → store lock → authority lock; representation maintenance
mutex → commit mutex (subscriptions) and → that representation's state lock; GC mutex →
registry, authority, projection or index locks, one at a time. Leaves: registry lock,
subscription queues, projection and index map locks. An authority lock is never held with a
projection or index lock (unchanged).

### Lock-hold invariant (ADR-0019)

**Items** (ADR-0019 plus Phase 10 precision): a row chain walked (reads, GC steps, keep-sets,
checkpoint chunks), a change-list entry (prunes), a key's `RowId` (key lookups), a record
(catch-up pumps), a pin excluded (registry). A point read is one item.

**What reports work.** Only holds outside the commit section report work (`Timed::work`).
Holds taken by the commit section itself (store read hold of the apply, authority write holds,
the subscription push, the registry hold of `subscribe_at_current`) report none; they are the
commit section (ADR-0019: outside the invariant). **Mechanism** (review finding 4d): the
commit-section guard sets the thread-local `IN_COMMIT_SECTION` flag in every build (release
included) for its lifetime; `Timed::work` and `Timed::exempt_work` record nothing while it is
set. CI, the latency run and production therefore count the same holds.

**Exempt work** (`Timed::exempt_work(n)`, recorded as `LockStatsSnapshot::max_exempt_work`, not
in `max_work`): whole-structure operations on projection and index locks, which the commit does
not take in Phase 10. Exempt work is recorded in the units named below (review finding 4c):

| Exempt operation | Lock class | Unit recorded | Removed in |
| --- | --- | --- | --- |
| Projection compaction finish (`DeltaStore::after`) | `Projection` | delta versions copied | Phase 11 (generation swap, tail ≤ N under the commit section) |
| Delta slot compaction | `Projection` | slots copied | Phase 11 (chunked append-only log) |
| Projection scan merge (`scan_positions` → `merge_scan`, `fetch`) under one read hold | `Projection` | segment rows plus delta rows visited | Phase 11 (chunked reads of a published root) |
| Copy-on-write clone of bitmaps or dirty set in pump and prune | `Index` | bitmap containers plus dirty entries copied | Phase 11 (persistent root) |
| Index prune batch intersection (`apply_row_prune`: every value bitmap intersected with the batch, O(distinct values)) | `Index` | value bitmaps intersected | Phase 11 (per-row root) |

With these exempt, the `Projection` CI assertion (`max_work ≤ 1 024`) measures the delta prune
steps, the pump (records) and the coverage and lifecycle holds; the `Index` assertion measures
the prune batches and the pump. **Expected misses:** the `Projection` and `Index` p99.9 hold
targets are expected to be missed in Phase 10 because of the exempt operations; the latency
run records them with their attribution, and the targets are enforced for these classes from
Phase 11. For `Store`, `Authority`, `Registry` and `Subscription` (the commit path) they apply
now.

**CI assertion** (`crates/rizzdb-txn/tests/work_bound.rs`, every CI run, deterministic, no
executor, `lock_stats: true`): a table of 3 N + 17 rows with a projection and an index; two
update rounds over every row and deletes of a third; read-only and read-write scans
(`scan`, full `scan_range`, projection scans, index lookups and facets); builds and pumps
through `maintain()`; GC with pins held and then released (multi-batch passes of authority,
delta and index); compaction; a checkpoint; reopen and a second checkpoint. Asserts
`max_work ≤ 1 024` for every class but `Commit`, that `Authority`'s `max_work` reached at least
1 000 (the batches were full, so the test exercises the bound), and, with `work_batch = 7`,
`max_work ≤ 7` for `Authority`, `Projection` and `Index`.

**Latency run** (manual or nightly; `rizzdb-experiment latency --seconds 60 --lock-stats 1`;
`SimVfs`, 1 M rows, 1 000 commits/s paced, GC every 100 ms, compaction and checkpoint every
10 s): readers switch to `begin_read_only()`; the run reports per class holds, p99 and p99.9
hold, max hold, max work and max exempt work; **single-row commit latency** = duration of the
`commit()` call of transactions with one mutation (p50/p99/p99.9), plus the existing
from-intended-start figure; index lag p99 with and without compaction (F4). Targets: p99.9
hold ≤ 1 ms for every class but `Commit` (expected misses for `Projection` and `Index` as
above); single-row commit p99 ≤ 5 ms. The figures and their attribution go into the
implementation notes (exit criterion 10). The run uses the shadow validator.

### Commit pipeline phases (RFC question 8)

`Txn::commit_traced` is split, without behavior change, into `prepare` (outside the section:
mutations, keys, sizes), `validate_and_assign` (section: prune, liveness, validation,
`commit_ts`), `write` (section: WAL append and sync) and `publish` (section: record changes,
apply, push, publish). Group commit, if adopted, changes only how `write` is batched.

### Group commit decision (RFC question 8)

**Measurement** (`rizzdb-experiment commit-disk --dir <path>`, `StdVfs` on a real directory,
not tmpfs; the report records CPU, device and file system):

- WAL sync timing: `WalWriter` records the duration of each `sync_data` (count, total, log2
  histogram), exposed as `Engine::wal_sync_stats()`.
- 100 000-row table; single-row updates; each writer its own key range (no conflicts); GC every
  100 ms, a checkpoint every 10 s; lock statistics on.
- **A (saturated):** W ∈ {1, 2, 4, 8, 16} writers, unpaced, 20 s each: commits/s; `commit()`
  p50/p99/p99.9; commit-section hold mean and p99; `sync_data` mean and p99;
  **fsync share** = mean `sync_data` / mean commit-section hold.
- **B (paced):** 8 writers, 1 000 commits/s in total, 60 s: achieved rate, `commit()` p99.

**Validity gate** (review finding 6; checked first): if `sync_data` p50 at W = 1 is below
50 µs, or a control run with 16 KiB rows shows `sync_data` p50 within 10 % of the small-row
run, the device (overlay file system, VM, write cache) is assumed not to honor `fsync`. Then
**nothing is decided**: the figures are recorded as invalid, group commit stays off, and the
measurement is listed for the user's host in the P1 joint review (it does not block Phase 11;
group commit stays off until then). The 5 ms target below is ADR-0019's `SimVfs` target reused for a real disk; there is no
separate real-disk target in P1.

**Decision rule:** adopt group commit (ADR, spec amendment and a work item before Phase 11)
iff the fsync share at W = 8 is ≥ 50 % **and** either B misses the target (achieved
< 950 commits/s or `commit()` p99 > 5 ms) or the saturated rate at W = 8 is below 2 000
commits/s (less than 2× headroom over the L1 rate before Phase 11 lengthens the section).
If B misses the target while the fsync share is < 50 %, group commit would not help: record a
finding with the attribution instead. If `sync_data` p99 alone exceeds 5 ms, the target is not
reachable on that device with or without group commit; record it as a hardware limit — but
if the adopt rule also holds, the adopt rule wins (group commit still raises throughput). The
figures and the outcome close RFC question 8 (RFC section 9 and `docs/p1-plan.md` updated).

### Persistence and recovery impact

No on-disk format changes: WAL format 2 unchanged; checkpoint bytes identical for the same
state; manifests unchanged. Pins, horizons, change lists, retained-byte sums and the
recent-change table are in memory only. After recovery: no pins, both horizons equal
`visible_ts`, empty change lists (restored chains have one version) and conflict table,
`live_bytes` rebuilt by `restore`.

### ADR amendments on acceptance

ADR-0017 is accepted with these clarifications (recorded in its `Amendments` section in the
approval commit):

1. An **excluded** pin (expired read-write, revoked read-only) is removed from the registry and
   counts in neither horizon; the version horizon is the oldest *live* snapshot. Reads re-check
   exclusion after reading (read guard), instead of revocation waiting for readers.
2. Revocation targets the read-only pins at the version horizon only; if the horizon is held
   by a read-write, maintenance or protected read-only pin, nothing is revoked.
3. Retained bytes are defined per component; Phase 10 defines the reference authority's
   (formula above). Other components add theirs when they arrive.
4. The flushing rule is deferred to Phases 13 and 15.
5. Monotonic time is `MonoTime` from `EngineConfig::clock`; `Instant::now` and
   `SystemTime::now` are disallowed outside measurement code.
6. The recent-change table is pruned only inside the commit section; GC only publishes the
   conflict horizon.
7. Maintenance pins are never revoked, but a pending compaction (optional work) is cancelled
   with its pin when older than the read-only guarantee or when it holds the horizon over
   budget.
8. With the `DurableState` mirror removed, row-level record rules are no longer checked before
   the WAL append in release builds; a shadow validator checks them in every test and bench
   harness, and recovery **fails hard**, naming the record, if a replayed record violates
   them. An operator option to stop replay before such a record and report the lost suffix is
   a follow-up for Phase 13 (recovery v2).

ADR-0019 is accepted with: the item list above; only holds outside the commit section report
work, decided by a thread-local flag the commit-section guard sets in all builds; the
exempt-work table (each row with its unit and the phase that removes it); `Projection` and
`Index` p99.9 hold targets enforced from Phase 11; the definition of single-row commit latency
in the latency run; amendment 8 of ADR-0017 (shadow validator, hard failure at recovery,
Phase 13 follow-up).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| Kinds: RO writes fail with `ReadOnlyTransaction`, buffer nothing, `commit()` → `Ok(None)` without the commit mutex (poisoned-mutex engine still answers) | unit | 1 |
| Model differential suite (`tests/differential.rs`, query differential): read-only history transactions run through `begin_read_only` | differential | 1, 12 |
| Long read-only snapshot under churn: conflict table bounded by writes after the oldest RW `read_ts` (`conflict_table_len`), RO reads still exact, versions retained | integration | 2 |
| Registry: horizons with mixed kinds; expired prefix excluded; revocation outcomes (`Revoked`, `HolderProtected`, `NothingPinned`); `pin_at` below the version horizon → `SnapshotTooOld`; drop of an excluded pin | unit | 2, 3, 4 |
| Sim clock, RW: age = limit passes, limit + 1 ns fails at next read, write and `commit()`; commit of an expired txn that would also conflict reports `SnapshotTooOld`; empty-write-set commit; GC after expiry advances both horizons and reclaims; the excluded txn's next read fails | integration (`SimClock`) | 3 |
| Sim clock, RO: over a `Fixed` budget, a 23 h 59 m snapshot is kept (`over_budget` set, counter up); at 24 h + 1 ns it is revoked, its next read fails, older reads were exact; under budget at 48 h nothing is revoked; a maintenance pin or young RO pin at the horizon blocks revocation of an older-aged pin above it | integration (`SimClock`) | 4 |
| Retained bytes: random histories with random RO/RW pins and GCs; `retained_bytes` and `live_bytes` equal the model (sum of encoded sizes of versions removable at `Hc` but kept at `Hv`, live latest rows); `row_len` equals `put_row`'s length | proptest vs model | 4 |
| `key_owner` answers like `get_by_key(..).map(id)`; a commit section calling an authority read panics in debug builds (test-only authority hook) | unit | 5 |
| Checkpoint byte equality: random histories (DDL, updates, deletes, reopen); a subscription feeds every record into a `DurableState` via `validate_and_apply`; each checkpoint file equals its `encode` at `checkpoint_ts` | differential | 6 |
| Checkpoint concurrency: commits interleave between chunks (`work_batch = 3`, deterministic interleaving hook); the checkpoint equals the state at its `visible_ts`; recovery after it equals the model | integration | 6 |
| Commit-section hold of a checkpoint reports no row work; `Durable` has no row state (type-level) | unit | 6 |
| `MirroredDurable` runs the existing `rizzdb-log` recovery and crash tests unchanged in what they assert | existing | 6, 12 |
| Crash loop (`rizzdb-experiment crash`, 20 iterations) and process-kill test, both with the shadow validator | crash | 6 |
| Checkpoint/WAL interleaving crash test: `SimVfs`, `segment_size` of a few hundred bytes, commits issued between every `next_chunk`, between `write_from`'s file operations and during `cleanup` (deterministic interleaving hook), so rollovers land inside cleanup; a `SimVfs` crash at every operation index of that interleaving; recovery equals the model at the recovered `visible_ts` and every acknowledged commit is present. Also added as extra iterations of the crash loop | crash | 6 |
| Shadow validator: a deliberately broken commit (test hook skipping the uniqueness check) makes the validator panic naming the record; replaying such a WAL fails with `WalCorrupted` naming ts, kind, table, `RowId` and key | unit | 6 |
| Pending compaction cancelled: never-stepped projection task holds a compaction pin; after `read_only_guarantee` (sim clock) GC cancels it and the horizon advances; over budget with the compaction pin as holder, it is cancelled at once; a later compaction request succeeds | integration (`SimClock`) | 4 |
| Registry: 3 000 expired read-write pins excluded in holds of ≤ 1 024 | unit | 3, 9 |
| `wait_until_covered` times out on `SimClock` advance | unit | 12 |
| Incremental authority GC vs P0 full walk (kept as test oracle): random histories and horizons, `work_batch` ∈ 1..=5; equal version maps after a complete pass; every read at ≥ `H` equal after each partial step | proptest | 7 |
| Delta `prune_step` vs `prune`; index per-row prune vs P0 `apply_prune`: superset and exactness outside D after every step, equal D after complete passes with no concurrent pump; per-row skip of rows pumped after `C` | proptest | 7 |
| F4: a manual `Executor` (test-only, steps chosen tasks): a projection compaction requested and never stepped does not stop the index's task from catching up and covering `visible_ts`; tasks for new DDL; drop stops all tasks | integration | 8 |
| Work bound (`tests/work_bound.rs`) | CI | 9 |
| Latency run, real-disk measurement | manual / nightly | 10, 11 |
| Chunked scans: `scan` and `scan_key_range` with `work_batch = 1..4` equal unchunked results while commits and GC steps interleave | proptest | 7, 9 |

**Loom models** (`--cfg loom`, through the `sync` shim):

- `loom_excluded_reader_never_returns_pruned_data` — a reader (enter, chunked authority read of
  a two-version row, leave) against GC (exclude the pin, compute the horizon, prune). The
  reader returns either the exact snapshot or `SnapshotTooOld`. Must fail if `leave` is removed
  (checked once by hand). Extended by items 3, 4 and 7 to the paths they add: chunked scans
  (several chunks), an incremental GC step, and projection and index prune steps.
- `loom_expired_commit_never_validates_against_a_pruned_table` — commit (lock, load horizon,
  prune, liveness, validate) against GC (exclude, publish the conflict horizon) with a
  conflicting entry above `read_ts`: the commit fails with `SnapshotTooOld` or `WriteConflict`,
  never succeeds; and the recent-change table is never pruned outside the section (the model's
  table asserts its mutex is the commit mutex). Must fail with liveness checked before the
  prune.
- `loom_pin_never_below_concurrent_horizon` extended with an expired read-write pin and a
  concurrent `horizons()`; `loom_horizon_is_monotonic` with exclusions.
- `loom_chunked_scan_is_a_snapshot` — chunk size 1 scan at a pinned `T` against
  `apply_and_publish` of `T + 1` and a GC step at `T`.
- The Phase 5 index prune model ported to the per-row prune (a pump between keep-set capture
  and filter never loses a bit).

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **One `Txn` type with a runtime kind** (`ReadTxn` becomes an alias), so
   `Error::ReadOnlyTransaction` is a real runtime rule (ADR-0017, a future `BEGIN READ ONLY`),
   instead of keeping the typed wrapper that has no write methods.
2. **Exclusion with a read guard** (re-check after reading) rather than revocation that waits
   for in-flight reads: GC and commits never wait for readers, and a forgotten transaction is
   excluded without its cooperation. Excluded pins leave both horizons (ADR-0017 amendment 1).
3. **Revoke only the horizon holder**: revoking a pin above an unrevocable holder frees
   nothing (amendment 2).
4. **Retained bytes** = encoded sizes of versions between the horizons, via prefix sums over
   the change list (exact, O(log n)); the change list records only updates and deletes.
5. **Checkpoint format unchanged** (per-table buffering for the row count) instead of a chunked
   format 3: no recovery change, and byte equality makes a strong differential. Bounded-memory
   checkpoints come with Phase 13.
6. **`MirroredDurable`** keeps the P0 facade for `rizzdb-log` tests and as the checkpoint
   reference, instead of rewriting those tests.
7. **Exempt work for projection and index whole-structure operations** until Phase 11, which
   replaces those structures; bounding them now would be discarded work. They are off the
   commit path in Phase 10.
8. **Index prune by batch intersection** over value bitmaps instead of tracking old values per
   dirty row (which would need an authority read per pumped mutation).
9. **GC stays caller-driven**; revocation is evaluated in GC. A background GC task can come with
   Phase 13's compaction scheduling.
10. **Group commit rule**: fsync share ≥ 50 % and (target missed or < 2× headroom over the
    L1 rate).
11. **Single-row commit latency** is the `commit()` call duration; the from-intended-start
    figure stays reported for comparison with P0's F3.
12. **No logging dependency**: over-budget is a metric and a counter.
13. **`Instant::now` disallowed** outside measurement code, so pin ages cannot bypass the clock
    seam unnoticed; `wait_until_covered` uses the clock too.
14. **Shadow validator plus hard recovery failure** instead of keeping row-level validation
    in the durable layer (which would need the mirror); skipping a bad record at recovery is a
    Phase 13 operator option (review finding 1).
15. **Pending compactions are cancellable** rather than making maintenance pins revocable
    (review finding 3).
16. **Real-disk measurement validity gate**: a device that does not honor `fsync` decides
    nothing; group commit stays off until a valid measurement (review finding 6).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-10/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Clock seam (`MonoTime`, `Clock`, `SystemClock`, `SimClock`), disallowed `Instant::now`/`SystemTime::now`; `TxnKind`, `PinKind`, `begin_read_only`, `ReadTxn` alias, `Error::ReadOnlyTransaction`; registry v2 entries with kind and creation time; `horizons()`; GC publishes the conflict horizon and prunes at the version horizon; maintenance pins | Exit criteria 1, 2 | — | Reviewed | 904abac |
| 2 | Read-write hard limit: `PinState`, exclusion (≤ N per registry hold), read guard (enter/leave) on every read and write, cross-check and coverage assertion under the guard, `expect`s replaced, commit order (prune → liveness → validate), `PinPolicy::read_write_limit`; loom models 1–3 (model 1 over chunked reads); sim-clock RW tests | Exit criterion 3 | 1, 3 | Reviewed | 8a11329 |
| 3 | Chunked authority reads: `RowChunk`, `scan_chunk`, chunked `scan`/`scan_key_range`, `key_owner`, the all-builds `IN_COMMIT_SECTION` flag and the commit-section read assertion, O(1) counters, `work_batch`; builds read in chunks; loom `chunked_scan`; read-guard loom model extended to chunked scans once item 2 lands | Exit criterion 5; part of 9 | 1 | Reviewed | 095f0c9, b388deb |
| 4 | Reference authority change list and incremental GC (`prune(h, max) -> PruneStep`, GC mutex), `live_bytes`, `retained_bytes`, `row_len`; P0 full prune kept as oracle; proptests; read-guard loom model extended to a GC step | Part of 7 | 2, 3 | Reviewed | acdbda7, b388deb |
| 5 | Retention budget and revocation: `PinPolicy` budget and guarantee, `revoke_horizon_holder`, GC budget loop, pending-compaction cancellation, per-purpose pin ages, `RetentionStats`; sim-clock RO and cancellation tests; retained-bytes proptest | Exit criterion 4 | 2, 4 | Reviewed | 2b3a467, b388deb |
| 6a | `rizzdb-log`: `DurableMeta`, row-free `Durable`, separate `Checkpointer::write_from` + `CheckpointSource`, `Opened`, `MirroredDurable`, recovery errors naming the record; log tests ported | Part of 6 | — | Reviewed | d4a5078 |
| 6b | Engine checkpoint from a maintenance pin (checkpoint mutex, header capture, chunked source), engine built from `Opened::state`, `RefAuthority::apply` debug checks; shadow validator wired into the suites, crash loop, process-kill test, correctness run and bench; byte-equality, interleaving crash and concurrency tests; memory figure | Exit criterion 6 | 1, 3, 6a | Reviewed | 08ce674, b95b2a2 |
| 7 | Incremental representation prunes: `DeltaStore` change list and `prune_step`, index `dirty_by_ts` and per-row prune with `retained_rows`, `retained_at` removed, `Timed::exempt_work` with units (incl. projection scan merge); proptests; loom index-prune port; read-guard loom model extended to prune steps | Exit criterion 7 | 2, 4 | Reviewed | 7ec5916, b95b2a2 |
| 8 | One maintenance task per representation: task map, per-representation maintenance mutex, spawn on DDL, drop; manual-executor test | Exit criterion 8 | 3 | Reviewed | 8a8cc73 |
| 9 | Lock-hold invariant: `tests/work_bound.rs`; commit pipeline phases; latency run update (RO readers, single-row commit metric, p99.9 per class, exempt work, index lag); figures recorded against the targets | Exit criteria 9, 10 | 5, 6b, 7, 8 | Reviewed | 547ebf4, b95b2a2 |
| 10 | Real-disk commit measurement (`commit-disk`, WAL sync timing, validity gate), decision by the rule, RFC question 8 and `p1-plan.md` updated | Exit criterion 11 | 9 | Reviewed | fa1c395, b95b2a2 |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Item 1** (decided by agent judgment (delegated 2026-11-02)):

- `PinKind::Maintenance` carries its purpose: `PinKind::Maintenance(MaintenancePurpose)` with
  `MaintenancePurpose { Build, Compaction, Checkpoint }`, so the per-purpose ages need no
  second field. `PinAges` has one `PinAge { oldest, count }` per kind and purpose
  (`read_write`, `read_only`, `build`, `compaction`, `checkpoint`); the registry keeps a
  per-kind `(created, id)` index so `ages()` is O(log n) under the registry lock rather than a
  walk over every pin. `EngineInner::pin_ages()` reports it now; `RetentionStats` (item 5)
  embeds it.
- The registry's pin methods take `clock: &dyn Clock` (the spec's "clock reference") and
  read it under the registry lock. Item 1's `horizons(visible)` has no `now`/`limit` yet;
  item 2 adds them with the exclusion.
- `begin_read_only` and `read_at` use `TxnId::ZERO` (read-only transactions never commit a
  record), as `read_at` did in P0.
- The model differential suites run read-only history transactions through
  `begin_read_only` without changing `Op` (whose `Debug` form is hashed by
  `range_ratio_zero_keeps_existing_histories`): `HistoryTarget::begin_read_only` (default
  `begin`) is used by `execute` for every transaction of the history that has no `Insert`,
  `Update` or `Delete`. This includes the generator's read-only transactions and read-write
  ones that happen not to write; both are read-only by behavior.
- The bench binary `rizzdb-experiment` gets a crate-level `allow(clippy::disallowed_methods)`
  like the bench library already had (measurement code); `Instant::now` in the lock
  statistics and `ProjectionStats::build_nanos` carry local `allow`s naming this spec.

**Item 3** (decided by agent judgment (delegated 2026-11-02)):

- `RowChunk` lives in `rizzdb-core/src/chunk.rs` (re-exported from the crate root), the
  location item 6a uses too; it derives `Clone, Debug, Default, PartialEq, Eq`.
- The provided `Authority::scan` loops `scan_chunk` with `WORK_BOUND` as specified; engine
  reads (`Txn` scans, the scan references, segment and bitmap builds) call
  `authority::scan_in_chunks(authority, ts, work_batch)` so `EngineConfig::work_batch` lowers
  them too. `scan_key_range` is chunked inside the authority, which receives the batch at
  construction (`with_batch`); `RefAuthority::key_range_chunk` is the one-hold step, exposed
  to the crate so the chunked-scan proptest can interleave commits and GC between chunks.
- The thread-local has three states instead of a boolean: outside (holds report work),
  inside the commit section (no work; authority reads panic in debug builds) and
  cross-check (no work; authority reads allowed). The commit-section guard
  (`CommitGuard`, returned by `commit_section()`) enters the section before waiting for the
  mutex and leaves it after releasing it. Consequently the P0 checkpoint's commit hold no
  longer reports its rows as `Commit` work (the Phase 8 lock-stats test now asserts 0 there);
  item 6b moves the rows out of the section anyway.
- Work items of reads: `get` 1; `get_by_key`, `key_owner` the `RowId`s of the key walked;
  `scan_chunk` the chains walked; `scan_key_range` the keys walked per hold.
- `retained_at` (removed by item 7) also asserts that it runs outside the commit section.
- Under `--cfg loom` the flag is a `loom::thread_local!` (loom threads share an OS thread).

**Item 2** (decided by agent judgment (delegated 2026-11-02)):

- The read guard wraps every `Txn` method that returns a `Result` (reads, projection and
  index paths, the scan references, `table`, `table_def`, and the writes). `projection`,
  `index`, `projections_of` and `indexes_of` return `Option`/`Vec` and stay unguarded: the
  catalog is never pruned, and a `Result` would ripple into the query crate's `Reader`
  trait. Writes run their checks inside the guard and buffer only after the leave check
  passed, so a write that fails as too old buffers nothing.
- The lower-bound coverage assertion runs in `Txn::guarded` for the direct table reads
  (`get`, `get_by_pk`, `scan`, `scan_range`), debug builds only, after a successful read;
  both authorities' `check_covered` now assert only `ts <= applied_through`.
- In debug builds the commit re-checks liveness right after the cross-check and fails with
  `SnapshotTooOld` if the pin was excluded during it (the verdict is then skipped). Release
  builds have no cross-check and no second check.
- Commit steps 2–3 are `txn::prune_then_check_liveness`, shared by `commit_traced` and the
  loom model; `ConflictTable::prune` debug-asserts that it runs inside the commit section.
  In `loom_expired_commit_never_validates_against_a_pruned_table` GC excludes the expired
  pin through `horizons()` and the commit's liveness only reads the exclusion (an owner that
  has not looked at the clock, the case where the order matters). Both new models were
  checked by hand to fail without the leave check and with liveness before the prune.
- `Engine::horizons()` is the GC call (it excludes expired read-write pins too);
  `SnapshotRegistry::horizon()` computes without excluding (only used by tests).
- An exclusion batch stores, in each excluded pin, the version horizon computed after the
  whole batch was removed.
- `PinPolicy` is introduced with `read_write_limit`; item 5 adds the guarantee and budget.

**Item 4** (decided by agent judgment (delegated 2026-11-02)):

- `rizzdb_log::codec::row_len` (with `value_len`) computes `put_row`'s length without
  encoding; a proptest checks it against `put_row`. It is the only `rizzdb-log` change.
- `PruneStep` lives beside `GcStats` in `store.rs` and is re-exported. The P0 full walk is
  kept as the test-only `RefAuthority::prune_full`, sharing the per-row rule
  (`Versions::prune_row`) with the incremental step.
- The GC mutex is `EngineInner::gc`; `Engine::gc()` steps every authority with
  `work_batch` entries per step until `more` is false. Projection and index prunes are still
  P0's whole-structure prunes until item 7.
- The read-guard loom model's GC now prunes in steps of one change-list entry.
- The `apply` debug checks moved from the durable layer stay with item 6b (they replace the
  mirror's validation, which item 6b removes).

**Item 5** (decided by agent judgment (delegated 2026-11-02)):

- `PinPolicy`, `RetentionBudget` and `RetentionStats` are defined at the crate root;
  `RetentionBudget::bytes(live)` computes the budget. `Engine::retention()` computes the
  horizons without excluding anything (`SnapshotRegistry::current_horizons`), the retained and
  live bytes now, and reads counters: `expirations` and `revocations` are counted by the
  registry (an expiry excluded by GC or by the owner counts once), `over_budget`,
  `over_budget_passes` and `cancelled_compactions` by GC.
- A cancelled compaction also clears its projection's `compact_requested`, so the
  compaction is requested again by the caller (the bench every 10 s) rather than restarted
  by the next maintenance step.
- `revoke_horizon_holder` reports the pins at the horizon it inspected as registry work.
  `NothingPinned` ends the budget loop without setting `over_budget` (the retained bytes are
  then 0 anyway: both horizons equal `visible_ts` or a read-write pin).
- The retained-bytes proptest runs at the authority level against a model of superseded
  sizes, with random horizon pairs (`version <= conflict`, at or above the authority's lower
  bound) between partial and complete GC passes; the engine-level pins, revocations and
  budget are covered by the simulated-clock tests in `tests/horizons.rs`, which also check
  `retained_bytes` on a known history.

**Item 6a** (`rizzdb-log` split). Each point decided by agent judgment (delegated 2026-11-02):

- `RowChunk` lives in `rizzdb_core::chunk` (re-exported as `rizzdb_core::RowChunk`), added by
  6a because `rizzdb-log` cannot depend on `rizzdb-txn`; item 3's `scan_chunk` returns the same
  type.
- `Durable::commit` takes `&Record` (the spec sketch takes it by value): the caller keeps the
  record for publication and the shadow validator without a clone. `MirroredDurable::commit`
  keeps the P0 by-value signature.
- The meta rules are one function shared by `DurableMeta::validate` and
  `DurableState::validate` (a crate-private `CatalogView` trait), so both apply identical meta
  rules with identical messages (tested); `DurableState::validate` adds the row-level rules.
  `MirroredDurable` validates the full rules once and appends without re-running the meta rules
  (debug-asserted).
- Error naming: a mutation-level reason reads `table <id> "<name>", RowId(<p>:<seq>), key
  <key>: <rule>` (a delete of a missing row has no key to name: `key unknown`; a changed key
  also names the old one). Recovery prefixes the record: `commit record at commit_ts <ts> (txn
  <id>, <n> mutations): …` or `catalog record at commit_ts <ts> (create table …): …`
  (`Record::describe`, reusable by the shadow validator).
- `write_from` checks the chunk contract while encoding (rows strictly ascending, each
  `commit_ts` in `(created_at, visible_ts]`, a resume point at or after the chunk's last row and
  strictly after the previous one) and fails with `CheckpointCorrupted` naming the file it was
  about to write, before any file is created: a broken source never replaces a valid checkpoint
  (recovery would reject such a file). Errors of the source itself are returned unchanged.
- `Checkpointer::write(&DurableState)` stays as a wrapper over `write_from` (bootstrap,
  recovery's re-persist, tests). `StateSource` is the `DurableState` source with a chosen chunk
  size (default 1 024 rows; tests use 1–5); `impl CheckpointSource for DurableState` uses the
  default.
- Until item 6b the engine keeps the P0 behavior through `MirroredDurable`, imported as
  `Durable` in `rizzdb-txn` (a one-line change); 6b replaces it with `Durable` + `Checkpointer`.

**Item 6b** (engine checkpoints from a maintenance pin). Each point decided by agent judgment
(delegated 2026-11-02):

- The engine holds `rizzdb_log::Durable` in the commit section and the `Checkpointer` behind
  `EngineInner::checkpointer` (the checkpoint mutex). `EngineInner::capture_header` is the
  commit-section hold of the protocol (poison checks, `durable.meta().clone()`, a maintenance
  pin at `visible_ts`, optionally a subscription); the checkpoint and the shadow validator
  share it. `EngineSource` resolves the table's authority (store read hold) and calls
  `scan_chunk(ts, after, work_batch)` per chunk. `Engine::open` moves the recovered rows into
  the authorities (`Opened::state` is consumed, not cloned).
- `RefAuthority::apply` debug-asserts the three row-level rules in `Versions::check_record_rules`
  (a delete or update finds a live row, an update keeps the key, an inserted key has no live
  owner). The columnar test authority does not repeat them.
- **Shadow validator seeding.** `ShadowValidator::attach(&engine)` seeds its `DurableState`
  from the engine itself, not from `Opened::state` (which the engine consumes): under the
  commit section it captures the header and subscribes (capacity `usize::MAX`), then reads
  the rows from a maintenance pin through the checkpoint source. After recovery the
  authorities hold exactly the recovered state, so this is the same seed. New in `rizzdb-log`:
  `DurableState::from_source(header, source)` (the state a checkpoint of `header` + `source`
  holds; tested against the P0 encoding in the chunked-encoding proptest).
- The validator is pull-based: harnesses call `drain()` (each history commit, each control
  loop round of the bench, each crash-loop iteration, each child commit of the process-kill
  test); dropping it drains once more and cancels the subscription. A violation panics with
  `Record::describe()` and the rule. Wired into: the model differential suites and the
  conflict suite (through `EngineTarget`), the stress tests, the crash loop, the process-kill
  child, `workload::run` (correctness, memory and bench workloads), the latency run and
  V1–V3. Not into `bulk_load_keeps_conflict_table_bounded` (a bulk-load bound test).
- Test hooks: `EngineConfig::break_uniqueness` (`#[doc(hidden)]`; skips the insert-time
  `key_owner` check and the reference authority's apply checks) and
  `EngineInner::set_checkpoint_hook` (`#[doc(hidden)]`; runs before every chunk read with only
  the checkpoint mutex held). The hook between `write_from`'s file operations and inside
  `cleanup` is a test-side `Vfs` wrapper (`tests/checkpoint.rs`, `HookVfs`), so `rizzdb-log`
  needs no hook.
- **Crash-loop interleaving.** Rather than separate extra iterations, every checkpoint of the
  crash loop now runs with a hook that commits a single-row update before a chunk read with
  probability 0.2, with `work_batch = 64` and 16 KiB WAL segments (rollovers, and segment
  deletions by cleanup, are frequent). The dedicated crash-at-every-operation test is
  `crash_at_every_operation_of_a_checkpoint_wal_interleaving` (256-byte segments,
  `work_batch = 2`, a commit before every chunk read and every checkpoint file operation:
  127 file operations, 27 interleaved commits, a crash at each of the 128 halt points).
- Figures (2026-11-03): `rizzdb-experiment crash --iterations 20` (release): 20/20, 18
  recoveries at `A`, 2 at `A + 1`, 8 251 commits of which 965 interleaved with 14
  checkpoints. Memory (`rizzdb-memory --rows 1000000`, release): row store 951 B/row before
  (authorities plus the `DurableState` mirror) → 795 B/row after (−156 B/row, −16 %);
  projection 48 B/row and index 3 B/row unchanged; V4 ratio 1.065.

**Item 7** (incremental representation prunes). Each point decided by agent judgment
(delegated 2026-11-02):

- `DeltaStore::prune_step(horizon, max) -> PruneProgress { work, more }` (the spec sketch
  returns `bool`): as for the authority after review finding 1, an entry costs the versions
  it removes (at least 1), at most `max` per step, and a row not finished keeps its entry.
  The version visible at the horizon is found by binary search. Slot compaction is split out
  as `DeltaStore::compact_slots` (returns slots copied); `prune` (the oracle) still compacts.
  `DeltaStore::after` rebuilds `shadowed` through `apply`.
- `EngineInner::prune_projections`: a write hold raising `pruned`, steps of `work_batch`, then
  one write hold for `compact_slots` (exempt). Exempt work recorded: compaction finish
  (delta versions copied), slot compaction (slots copied), projection scan merge (segment
  rows plus delta rows of the scan, an upper bound of the rows visited) and
  `fetch_from_projections` (rows fetched; the same projection read under one hold), index
  copy-on-write clones in pump and prune (bitmap containers via roaring's
  `statistics().n_containers`, plus dirty entries).
- The index prune is `begin_prune` (write hold: `pruned`, epoch), `prune_batch` (read hold:
  up to `work_batch` `(ts, seq)` from `dirty_by_ts` with `ts <= H` after a cursor),
  `row_keeps` (authority hold: `retained_rows`) and `apply_row_prune` (write hold). Rows the
  authority no longer holds have no keep-set: all their bits go and they leave D. Only
  removed bits are written (copy-on-write only if something is removed).
- Consequence for the counters: rows changed after the horizon wait for a later pass, so
  `bits_kept_for_older` and `prune_rounds_kept_for_older` count far less than P0's
  whole-table rounds. The coverage minimums of `index_queries_match_model_with_long_lived_bitmaps`
  and of `superset_invariant_holds_through_commits_pumps_and_prunes` were lowered to about
  20–35 % of the counts observed on 2026-11-03 (762 bits / 728 rounds; 86), and
  `gc_prunes_bits_but_keeps_those_a_retained_version_needs` now expects 0 kept bits for rows
  changed after the horizon. `prunes_skipped` now counts batches skipped by a reset.
- `Authority::retained_rows` reports one item per requested row; `retained_at` and
  `KeepSets` are gone.
- Tests: `prune_steps_equal_the_full_prune` (proptest, `rizzdb-column`; reads at and above
  the horizon unchanged after every step), `per_row_prune_matches_p0_dirty_set` (60 seeds,
  batches 1–3, superset and exactness after every step at every pin, D equal to P0's rule
  after every complete pass), `a_row_pumped_after_its_keep_set_is_skipped`, the ported loom
  model `loom_prune_never_removes_a_bit_set_by_a_newer_pump`, and
  `loom_excluded_reader_never_sees_pruned_representations` (the read-guard model over an
  index capture and a delta merge against per-row index prune and delta prune steps; fails
  without the leave check, checked by hand).

**Item 8** (one maintenance task per representation). Each point decided by agent judgment
(delegated 2026-11-02):

- The maintenance mutexes live in their own map, `EngineInner::maintenance: Mutex<BTreeMap<RepId,
  Arc<Mutex<()>>>>` (a leaf lock, held only to clone an entry), instead of inside the
  projection and index map values: the effect is the one specified (one `try_lock` mutex per
  representation) without changing every `projection_state`/`index_state` caller. A new
  representation's mutex is registered and its task spawned after the DDL's commit section
  is released (it is already published; a `maintain()` round in between simply does not see
  it yet).
- `RepId` is public (`rizzdb_txn::RepId`, beside `Representation`), and so is
  `EngineInner::maintain_one(rep)` (the task step). `EngineInner::tasks` is an
  `Option<BTreeMap<RepId, TaskHandle>>`: `Engine::drop` takes it (stopping and draining every
  task), after which no task is spawned. `task_count()` is a `#[doc(hidden)]` test accessor.
- `wait_until_covered` maintains only the representation it waits for (blocking on its
  mutex); `maintain()` runs one round over all of them and skips the busy ones.
- Test: `tests/maintenance.rs` with a manual executor (a projection compaction begun and never
  stepped; the index's task covers `visible_ts` alone; DDL spawns a task; drop stops all;
  reopen spawns one per existing representation).

**Item 9** (lock-hold invariant, pipeline phases, latency run). Each point decided by agent
judgment (delegated 2026-11-02):

- `tests/work_bound.rs` follows the spec's workload (3 N + 17 rows; the second update round
  commits one row per transaction so the pumps see many records; reads on every path at old
  and new snapshots, read-only and read-write; GC with an old and a middle pin held, then
  released; compaction; checkpoint; reopen; second checkpoint; shadow validator attached).
  Observed with N: `Authority`, `Projection`, `Index` and `Subscription` reach 1 024 exactly;
  `Store` and `Registry` report 0. With `work_batch = 7` all three classes stay ≤ 7.
- Pumps report their records as work and take at most `min(pump_batch, work_batch)` records
  per hold (`EngineInner::pump_batch`), so `work_batch` lowers them too.
- Commit pipeline phases: `Txn::prepare` (outside the section: mutations and keys at the
  snapshot's catalog version), `validate_and_assign`, `write`, `publish`. Computing keys and
  mutations outside the section is the one change of placement (no behavior change: the keys
  depend only on the snapshot's catalog version).
- Latency run: readers use `begin_read_only()`; new outputs: single-row `commit()` latency
  (p50/p99/p99.9; every write transaction of the run writes one row, those that found no row
  write nothing and are not counted), `max_exempt_work` per class, index lag in commits sampled
  every 10 ms with and without a compaction in progress (a compaction pin exists), and the
  index copy-on-write clone counters (which now also count clones in prunes).
- **Figures** (2026-11-03, details and attribution in
  [phase-10-results.md](../experiments/phase-10-results.md)): single-row `commit()` p99
  515 µs (target ≤ 5 ms: met); p99.9 hold `Store` 8 µs, `Authority` 128 µs, `Registry` 4 µs,
  `Subscription` 2 µs (≤ 1 ms: met); `Projection` 11.8 ms and `Index` 2.0 ms are the expected
  misses (projection scan merge under one read hold, 1 014 624 exempt rows; index
  copy-on-write clones, 3 112 bitmap and 3 139 dirty-set clones), enforced from Phase 11 as
  this spec states; index lag p99 2 commits with and without compaction (F4). Nothing is
  revised in `docs/p1-plan.md` beyond recording that the `Projection`/`Index` targets apply
  from Phase 11.
- Lock-statistics overhead after items 7/8 (saturated, ten alternating pairs): 7.9 % (Phase
  8: 9.3 %, measured during a concurrent build); a clean baseline on the pre-6b build is 3.3 %
  (four pairs). The absolute cost rose from about 0.49 to 0.89 µs per commit; the relative
  gap grew mostly because the uninstrumented path got 37 % faster. Recorded, not pursued;
  `lock_stats` stays off by default.

**Item 10** (real-disk commit measurement). Each point decided by agent judgment (delegated
2026-11-02):

- `WalWriter` times each `sync_data` into `rizzdb_log::wal::SyncStats` (count, total, max and a
  log2 histogram with 16 linear sub-buckets per power of two, so the gate's 10 % comparison
  is meaningful; quantiles within about 6 %), exposed as `Durable::wal_sync_stats` and
  `EngineInner::wal_sync_stats()` (takes the commit mutex).
- `rizzdb-experiment commit-disk --dir <dir> [--seconds 20] [--paced-seconds 60]`
  (`rizzdb_bench::disk`): a `kv(k, v, pad)` table of 100 000 rows plus a 100-row table with
  16 KiB pads for the gate's control run (so checkpoints stay small); the gate's two W = 1
  runs last `min(seconds, 5)` s; one engine serves all runs, figures are deltas per run; paced
  writers start staggered by `interval / W` (the first runs without the stagger arrived in
  bursts of 8). The report prints the CPU count and the mount of the directory.
- **Outcome: nothing decided, group commit stays off** (details in
  [phase-10-results.md](../experiments/phase-10-results.md)). Three runs on the agent's VM
  (overlay root on a write-back virtio disk): `sync_data` p50 117 µs at W = 1 and 152 µs with
  16 KiB rows, so the numeric gate passed; fsync share 92 %; about 7 100 commits/s at every
  W; B at 1 000 commits/s with `commit()` p99 5.28 ms. The literal rule would adopt group
  commit, but this device is the overlay/VM/write-cache class the gate exists to exclude
  (a 113 µs flush on a write-back virtual disk is not evidence of durable media). (The
  original note added that B's miss came from stalls, "likely the checkpoint's file sync";
  the code review disproved that: see "Code review of items 6b–10", finding 2.) The measurement is listed for the user's host in the P1 joint review; RFC
  question 8 and `docs/p1-plan.md` record this. This deviates from the gate's numeric test and
  is flagged for the user.

**Code review of items 1–6a** (fixes decided by agent judgment (delegated 2026-11-02)):

- Incremental GC (finding 1): `prune_row` finds the version visible at the horizon by binary
  search and removes at most the step's remaining budget; a step's work is the versions
  removed per entry visited (at least 1 per entry), capped at `max`. A row not finished in a
  step keeps its change-list entry at the front. A chain left with only its tombstone drops
  its key-set entry at once (the key cannot be read from it later; no snapshot at or above
  the horizon sees the row). `Vec::drain` still moves the kept tail (a memory move, not
  items walked). Reads (`get`, keys, `scan_chunk`, `key_range_chunk`) find the visible
  version by binary search too.
- Revocation (finding 2): `revoke_horizon_holder` revokes **every** read-only pin at the
  version horizon in one call (revoking only some frees nothing), after checking all of them
  for protection, both in registry holds of at most `WORK_BOUND` pins. This replaces "the
  entry with the smallest `created`" of the design section: the order among pins at one
  timestamp no longer matters.
- `EngineInner::latest_versions` (finding 3) reads from a read-only pin; the trait's
  provided `latest()` is documented as unpinned (quiescent authorities, unit tests only).

**Code review of items 6b–10** (fixes decided by agent judgment (delegated 2026-11-02)):

- Checkpoint pin under GC (finding 1): the checkpoint hooks of the concurrency test, the
  crash-at-every-operation interleaving and the crash loop run a GC pass after each commit,
  so only the checkpoint's maintenance pin keeps the versions its chunks read. Recovery alone
  cannot detect a lost pin (a row missing from the checkpoint is re-put by the replayed
  update), so the crash loop now compares each checkpoint file byte for byte with the shadow
  validator's state at the checkpoint's `visible_ts`. Seed 22 replaces 19 in the CI crash
  loop (the extra GC passes moved the halts; 19 lost the `A + 1` path).
- Index prune exempt work (finding 3): a new row in the exempt-work table; the hold reports
  the value bitmaps it intersected (the batch rows stay its work).
- Chains and keep-sets (finding 5): the reference authority's and the projection delta's
  version chains are `VecDeque`s, so GC drops a prefix without moving the kept tail (the
  change stayed inside the two files; the earlier note "`Vec::drain` still moves the kept
  tail" no longer applies). `Authority::retained_rows` is replaced by
  `retained_values(horizon, column, rows, max) -> RetainedBatch`: per row the distinct values
  of the indexed column among its retained versions, its latest value and `settled`, without
  cloning rows. Work is the versions walked (at least 1 per row); the authority examines a
  prefix of the batch that stays within `max` (the first row always), and the index prune
  continues after the prefix. A row whose retained chain is longer than `WORK_BOUND` (a hot
  row under an old pin) is not walked: the prune leaves its bits and its dirty entry, which
  keeps the superset invariant; a later pass handles it once GC shortens the chain.
- Work-bound test (finding 6): `Authority`, `Projection`, `Index` and `Subscription` must
  reach `max_work >= N`. `Store` reports 0 (store holds are map lookups, no items) and
  `Registry` 0 in this workload (its work comes from exclusions and revocations, bounded by
  the registry unit tests with 3 000 pins). **Known gap:** a pump counts a record as one item,
  so a large record (the work-bound test's 3 089-mutation bulk insert) is applied to a
  projection or index in one hold counted as 1; splitting records across holds is left to
  Phase 11, whose representations replace the pump targets.
- Index differential counters (finding 7): since the per-row prune, a prune batch holds only
  rows last pumped at or below the horizon, so a bit is "kept for an older retained version"
  only when the row changed after the horizon and the index has not pumped that change yet:
  `bits_kept_for_older` and `prune_rounds_kept_for_older` now measure index lag during GC,
  which explains the lowered minimums. `a_lagging_index_keeps_the_bit_of_the_version_at_the_horizon`
  (`tests/index.rs`) covers the path deterministically by withholding the pump.
- Partial revocation (finding 8): with more than `WORK_BOUND` read-only holders at the
  version horizon `v`, `revoke_horizon_holder` removes them in several registry holds; a
  young read-only pin registered by `read_at(v)` between two holds stops the loop. The pins
  revoked before it stay revoked (each was older than the guarantee, so eligible) but free
  nothing, the rest stay live, and the next call returns `HolderProtected`. Kept: it needs
  more than N holders at one timestamp and a concurrent `read_at` of exactly that timestamp,
  and no guarantee is broken; the comment that called the stop harmless is corrected.
- Shadow validator in the bench (finding 4): `commit-disk` and V2 drain it from their control
  threads every 100 ms, V1 and V3 after each write phase, as `workload::run` and the latency
  run already did.
- Real-disk attribution (finding 2): `commit-disk` gained per-run starvation evidence
  (per-writer commit counts, calls ≥ 100 ms, longest call, mean commit-mutex wait, longest
  section hold) and `--checkpoints 0`. A control run without checkpoints shows the same tails,
  and at W = 16 single calls waited up to 3.4–4.3 s while no section exceeded 33 ms (one 131 ms
  hold), with per-writer shares from 3 891 to 11 360: writer starvation on the unfair
  `std::sync::Mutex` commit mutex, not the checkpoint's file sync (the item 10 note above is
  superseded on this point). The "nothing decided" outcome stands but rests only on the
  device-validity argument, which overrides the numeric gate; starvation is input to the
  decision on the user's host (a group-commit queue, or at least a fair commit lock, removes
  it). Figures in [phase-10-results.md](../experiments/phase-10-results.md).
- Latency run re-run after the fixes: single-row `commit()` p99 453 µs, p99.9 holds `Store`
  4 µs, `Authority` 64 µs, `Registry` 4 µs, `Subscription` 2 µs; `Projection` and `Index`
  in the same buckets as before (expected misses). Every verdict stands.

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 (high) dropping row-level validation in `Durable::commit` lets an engine bug make the database unopenable (appended, acknowledged, `WalCorrupted` at replay) | Shadow validator in every test and bench harness; recovery error names the record; hard failure recorded in ADR-0017/ADR-0019 amendments; skip option deferred to Phase 13 |
| spec | agent review 1 | 2 cross-check and the coverage assertion race with a concurrent exclusion → false debug panics in the commit section | Cross-check under the read guard; coverage read before the final exclusion check |
| spec | agent review 1 | 3 a pending compaction's maintenance pin can hold the horizon forever | Cancellation after the guarantee or when it holds the horizon over budget; per-purpose pin ages; "re-pin per batch" stated; tests |
| spec | agent review 1 | 4 work-bound gaps: expired-prefix walk, projection scan merge, exempt units, commit-section mechanism | ≤ N exclusions per registry hold; scan merge exempt; units in the table; `Projection`/`Index` p99.9 expected misses until Phase 11; release-mode thread-local flag |
| spec | agent review 1 | 5 checkpoint/WAL concurrency untested | Interleaving crash test with tiny segments and a crash at every operation; extra crash-loop iterations |
| spec | agent review 1 | 6 real-disk measurement may run on a device that ignores `fsync`; precedence of clauses | Validity gate (decide nothing, re-measure on the host, group commit off); adopt rule wins; 5 ms target provenance stated |
| spec | agent review 1 | 7 item 2 needs `scan_chunk`; loom extensions; exit criterion 7 too strong for indexes | Dependencies fixed; read-guard model extended in items 3, 4, 7; criterion 7 narrowed for indexes |
| spec | agent review 1 | 8 clock read outside the registry lock breaks the expired-prefix argument | `now` read inside the lock in `pin_current`/`pin_at` |
| spec | agent review 1 | 9 `wait_until_covered` timeout bypasses the clock | Routed through `EngineConfig::clock` |
| spec | agent review 1 | 10 "pruned only inside the commit section" is implicit | Stated as an invariant, in ADR-0017 amendment 6, asserted in the loom model |
| 4 | agent code review | 1 (high) incremental GC hold grows with versions, not the batch: `prune_row` scans the chain backwards and drains an unbounded prefix (`reference.rs:86`, `:101`, `:397-421`); same reverse walk in `scan_chunk`/`key_range_chunk` | b388deb: binary search for the visible version; at most the step's budget of versions removed, counted as work; unfinished row keeps its entry; reads use binary search; hot-row test (`gc_of_a_hot_row_is_bounded_per_hold`) |
| 5 | agent code review | 2 (low) `revoke_horizon_holder` collects every pin at the horizon under the registry lock and GC revokes one per call: O(K²) (`registry.rs:397-406`) | b388deb: all unprotected holders checked then revoked in one call, ≤ N pins per hold; test with 3 000 pins at one timestamp |
| 3 | agent code review | 3 (low) `Authority::latest()` via `EngineInner::latest_versions` scans in chunks without a pin (`authority.rs:114`, `lib.rs:1160`) | b388deb: `latest_versions` reads from a read-only pin; trait `latest()` documented as unpinned (quiescent unit tests only) |
| 6b | agent code review (items 6b–10) | 1 (medium) the checkpoint pin is never tested against concurrent GC (`lib.rs:1303` `capture_header`, `tests/checkpoint.rs:207`, `:496`, `crash.rs:148` `interleaving_hook`) | Review commit: the hooks of `commits_between_checkpoint_chunks`, the crash-at-every-operation interleaving and the crash loop run `gc()` after each commit; `commits_between_checkpoint_chunks` also creates a table in the hook (the header excludes it); the crash loop compares every checkpoint byte for byte with the validator's state at its `visible_ts`; the uncrashed interleaving run must checkpoint successfully. Dropping the pin before the chunk reads fails `commits_between_checkpoint_chunks` and the crash loop (checked by hand) |
| 10 | agent code review (items 6b–10) | 2 (medium) results attribute the item 10 tail latency to checkpoint file syncs; ~142 commits ≥ 751 ms at W = 16 with flat throughput look like writer starvation on the unfair commit mutex (`phase-10-results.md`) | Review commit: `commit-disk` reports per-writer commit counts, calls ≥ 100 ms, the longest call, mean commit-mutex wait and the longest section hold, and takes `--checkpoints 0`. Re-run with and without checkpoints: same tails without checkpoints (W = 16 p99.9 863 ms, longest call 3.4 s) while no section exceeded 33 ms (one 131 ms), per-writer shares 3 891–11 360 at W = 16: writer starvation on the unfair `std::sync::Mutex`, not the checkpoint. Results doc corrected; the "not decided" outcome now rests only on the device-validity argument, which overrides the numeric gate; starvation recorded as input for the host decision (RFC question 8, `p1-plan.md`) |
| 7 | agent code review (items 6b–10) | 3 (medium) the index prune hold is O(distinct values) (`index.rs:267` intersects every value bitmap) but reports only the batch (`:506`) | Review commit: `apply_row_prune` records the value bitmaps intersected as exempt work (none when no batch row is eligible); new exempt-table row, removed in Phase 11 (per-row root) |
| 6b, 10 | agent code review (items 6b–10) | 4 (medium) the shadow validator is never drained during `commit-disk` and V1–V3: unbounded queue pushed inside the commit section (`disk.rs:210`; `experiments.rs:121`, `:243`, `:447`) | Review commit: the control threads of `commit-disk` and V2 drain the validator every 100 ms, V1 and V3 after each write phase. Affected runs: the three item 10 `commit-disk` runs (re-run after the fix: figures within run-to-run spread, the tails unchanged) and V1–V3 (not Phase 10 figures, not re-run); the latency run already drained (re-run anyway for findings 3 and 5: verdicts unchanged) |
| 4, 7 | agent code review (items 6b–10) | 5 (low) `Vec::drain(..n)` shifts the kept tail (`reference.rs:115`, `delta.rs:202`); `retained_rows` clones every retained version per row but reports 1 item (`reference.rs:533-540`) | Review commit: reference-authority and delta chains are `VecDeque`s (dropping a prefix moves nothing; localized, so no known gap is needed); `retained_rows` replaced by `Authority::retained_values(horizon, column, rows, max)`: distinct values of the indexed column without row clones, work = versions walked, prefix bounded by `max` (first row always), a chain longer than `WORK_BOUND` not walked and left alone; unit test `retained_values_cost_the_versions_walked` |
| 9 | agent code review (items 6b–10) | 6 (low) `work_bound.rs` asserts non-vacuity only for `Authority`; `Registry`/`Store` report 0; a large record in one pump hold counts 1 item | Review commit: `max_work >= N` asserted for `Authority`, `Projection`, `Index`, `Subscription`; spec notes the 0 for `Store`/`Registry` and the large-record pump as a known gap (implementation notes) |
| 7 | agent code review (items 6b–10) | 7 (low) coverage minimums lowered in `index_differential.rs` (kept_for_older 18 500 → 150, rounds 11 000 → 140) | Review commit: spec states the counters now measure index lag; deterministic test `a_lagging_index_keeps_the_bit_of_the_version_at_the_horizon` withholds the pump |
| 5 | agent code review (items 6b–10) | 8 (low) revocation can be partial when holders exceed `WORK_BOUND` and a young read-only pin registers at the horizon mid-way (`registry.rs:444-466`) | Kept (needs more than N holders at one timestamp and a concurrent `read_at` of exactly that timestamp; the revoked pins were eligible); misleading comment fixed; recorded in the implementation notes |

## Retro

- Tests that interleave work with a maintenance operation must also run the operation's
  adversary (here GC against the checkpoint pin), and must compare the operation's own output,
  not only the state after recovery: replay healed a checkpoint that had lost rows, so the
  original interleaving tests passed with the pin dropped. "Delete the protection and watch a
  test fail" belongs in every work item that adds one.
- Harness support code is on the measured path: an undrained shadow validator pushed into an
  unbounded queue inside the commit section during the item 10 measurement. Every bench
  harness gets the same drain cadence (one helper or one checklist line), and a result is
  attributed only after a control run that removes the suspected cause.
- Attributions of tail latency need the run's own evidence (per-writer shares, the longest
  section hold, a run without the suspected cause) before they go into a results document; a
  plausible mechanism ("probably the checkpoint's sync") is a hypothesis, labelled as such.
- Lowered coverage minimums need a sentence on what the counter measures after the change and
  a deterministic test of the path; otherwise a minimum of 150 can hide a path that no longer
  runs at all.
- Work counters must count what the hold walks (versions, values intersected), not what the
  caller asked for (rows of a batch); a review checklist item for every `work(..)` call:
  "is this the loop bound of the hold?".
