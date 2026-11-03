# Phase 11 — Synchronous maintenance on non-blocking structures

- **Status:** Draft
- **Plan section:** [P1 plan](../p1-plan.md), Phase 11; P1 exit criteria 3 and 4
- **ADRs:** 0016 (synchronous maintenance and non-blocking reads; accepted with this spec,
  amendments below), which amends 0003, 0006, 0007, 0008; relies on 0017 and 0019 as amended
  by Phase 10 (quoted where used); 0013 (authority trait, unchanged)
- **RFC:** [0001](../rfcs/0001-storage-engine.md) sections 8.3, 8.4, 8.5, question 5
- **Inputs:** [Phase 7 findings](../experiments/phase-7-findings.md) F3, F4, F5, F9;
  [Phase 10 results](../experiments/phase-10-results.md) (`Projection` p99.9 hold 16.4 ms from
  the whole-segment scan merge under one read hold, `Index` 2.0 ms from copy-on-write clones of
  the bitmaps and the dirty set); Phase 10 spec, exempt-work table and retro

## Goal and exit criteria

Column projections and bitmap indexes become **synchronous** representations: every commit
applies to them inside the commit section, so a fresh snapshot is always covered (F5 closed).
Their readers load one published root and hold no lock while they read, so the commit never
waits for a scan, and the Phase 10 exempt work disappears. After this phase every lock class
but `Commit` meets the ADR 0019 targets, including `Projection` and `Index`.

1. **Fresh snapshots are covered (P1 exit criterion 3).** For a projection or index in state
   `Attached`, every snapshot taken at or after its attach (`begin`, `begin_read_only`,
   `read_at`) that is not excluded is inside its coverage for as long as it stays `Attached`:
   forced column and index queries at such a snapshot never return `NotCovered`, with no
   `wait_for_coverage`. Proved deterministically (every step of the model differential suites
   runs forced column and index queries at a snapshot taken right after the commit, no wait),
   under concurrency (stress test with commits, GC, compactions, rewrites, run merges and
   checkpoints racing forced readers), by a loom model, and in the latency run (0 refusals
   after attach).
2. **Non-blocking reads.** Projection and index reads take no lock but the root cell (held for
   one `Arc` clone); no projection or index state is behind a `RwLock`; a reader holding a root
   for the whole test does not delay 10 000 commits, GC, a compaction or a rewrite
   (deterministic test with a parked reader).
3. **Delta log.** The chunked append-only delta (`nexdb_column::DeltaWriter`/`DeltaRoot`)
   answers every scan and fetch like the P0 `DeltaStore` (kept as the test oracle) on random
   histories with seals, run merges, compactions and rewrites at random points, for every
   snapshot in coverage.
4. **Persistent index root.** `PMap` and `PBitmap` equal `BTreeMap` and `RoaringTreemap` on
   random operation sequences, and a mutation copies only the touched path and container
   (counted). The index keeps the superset invariant and exactness outside D after every
   commit and every prune install; after complete prune passes without concurrent commits, D
   equals the P0 rule (Phase 7c), as in Phase 10's differential.
5. **Failure semantics.** A panic injected in the middle of a projection or index apply (after
   part of the record was appended) leaves the commit durable and visible, the engine not
   poisoned, the authority and every other representation exact; the failed representation
   is `Disconnected`, its queries return `NotCovered` (forced) or fall back (automatic), it is
   rebuilt through the handover and then answers exactly. A panic in the authority apply
   poisons the engine (`Poisoned` on every later commit and `poisoned() == true`).
6. **Handover.** A new, recovered or rebuilt representation is built from a pinned snapshot,
   catches up from the commit stream outside the commit section and attaches under it with at
   most N = 1 024 records (`work_batch` in tests) applied there; commits concurrent with the
   build are neither lost nor applied twice; it is query-visible only once `Attached`.
7. **Generation swaps.** Compactions and rewrites build generation `g+1` outside every lock,
   catch up iteratively and copy at most N log entries under the commit section; a swap never
   uncovers a live snapshot (the new lower bound is at most `max(old lower, version
   horizon)`); a swap that does not converge within the round limit is abandoned and counted;
   an old generation is freed when its last reader drops it (tested with `Weak`).
8. **Lock-hold invariant (P1 exit criterion 4).** The exempt-work API and its five table rows
   are removed. `tests/work_bound.rs` asserts `max_work ≤ 1 024` for every class but `Commit`
   and, new, that every commit-section install (handover tail, swap tail, tail seal, run-merge
   install, prune install) handled at most N items.
9. **Latency run.** `nexdb-experiment latency` (L1, `SimVfs`, 60 s): p99.9 hold ≤ 1 ms for every
   class but `Commit`, **including `Projection` and `Index`**; single-row `commit()` p99 ≤ 5 ms;
   0 `NotCovered` refusals on the forced paths after attach. A missed target is attributed with
   the run's own evidence (Phase 10 retro) and fixed in this phase; P1 exit criterion 4 allowed
   one revision, already used, so these targets are not revised.
10. The loom models of the test plan pass, each with its must-fail check done once by hand.
11. All existing tests pass (in what they assert), the crash loop (20/20) and the process-kill
    test pass, and the 10-minute correctness run shows 0 divergences (P1 exit criterion 8:
    every read path changed).

## Scope

**In:** the synchronous apply step in the commit section with per-representation
`applied_through`, lifecycle atomics and root cells; failure semantics (`catch_unwind`,
disconnect, poisoning narrowed to the authority); the lifecycle handover; the chunked
append-only delta log with typed atomic columns, overflow dictionary and arena, sorted runs and
a bounded tail; generation swaps for compaction and for pruning (rewrite) at the version
horizon; run merges; the persistent index root (`PMap`, `PBitmap`) with bitmaps, dirty set and
dirty-by-timestamp order; the index writer's latest-value table and the per-row prune installed
under the commit section; removal of the exempt work; the work-bound and latency-run updates;
loom models for every publication protocol.

**Out:**

- **Persisted representations** (Phase 14): projections and indexes are still rebuilt at
  recovery, now through the handover. No on-disk format changes.
- **Group commit**: off (Phase 10 outcome); decided on the user's host in the P1 joint review.
  The commit pipeline phases are unchanged, so the decision does not touch this phase's code.
- **Asynchronous representations other than builds**: none exist in P1 (full-text, vector and
  replicas are P2). The subscription machinery stays for the handover catch-up and the shadow
  validator.
- **Old generations for derived projections** below the swap: P0 rule (ADR 0016: only
  authorities keep old generations, Phase 15). Readers of the previous root finish on it
  through their `Arc`.
- **LSM memtable and column-primary delta** (Phases 13 and 15) reuse the delta log; their
  extensions (full rows, delete bitmaps) are theirs.
- `arc-swap` (RFC question 5: the upgrade if root contention is measured; the root cell's
  `Projection`/`Index` hold histograms are that measurement).

## References studied

- LevelDB `db/skiplist.h` (single writer under external synchronization, readers without
  locks, nodes never freed while readers may hold them) and `util/arena.h` (append-only
  arena): the single-writer, readers-never-block discipline of the delta log; NexDB uses
  atomics and `Arc` instead of raw pointers (no `unsafe`).
- LevelDB `db/version_set.h` (reference-counted `Version`s, readers pin the version they
  started on): `Arc` roots and generations.
- TiFlash `Storages/DeltaMerge/DeltaIndex/DeltaIndex.h` (`cloneWithUpdates`: readers get a
  shared copy of the delta tree, updates make a new one; `placed_rows` as a published length):
  an index over an append-only delta, published by length. NexDB sorts immutable runs instead
  of mutating a tree.
- DuckDB `storage/table/update_segment.cpp` (shared lock for readers, exclusive lock for
  updates and cleanup on the same segment): the reader/writer coupling this phase removes.
- roaring-rs `treemap/mod.rs` and `bitmap/mod.rs` (`BTreeMap<u32, RoaringBitmap>`, containers
  in a private `Vec`): containers cannot be shared between bitmaps, so `PBitmap` chunks by
  2^16 values and shares one-container `RoaringBitmap`s through `Arc`.

## Design

### Overview

| Representation | Mode | Applied by | Readers load | Lock class of reader holds |
| --- | --- | --- | --- | --- |
| Projection delta (append, seal) | synchronous | commit section | `ProjectionRoot` | `Projection` (root cell, one clone) |
| Projection generation swap, run merge | background build, install under the commit section (≤ N) | projection task or GC | — | — |
| Index bitmaps, D, dirty order | synchronous | commit section | `IndexRoot` | `Index` (root cell, one clone) |
| Index per-row prune | keep-sets outside (authority hold ≤ N), install under the commit section (≤ N) | GC or index task | — | — |
| Builds (handover) | asynchronous, attach under the commit section (≤ N records) | representation task | — | — |

**Single-writer rule.** The published state of an attached synchronous representation (its
root and its `applied_through`) changes only under the commit mutex. The writer state lives
in the commit section (`CommitSection::sync`); background work (builds, generation builds, run
merges, keep-sets) reads immutable inputs outside every lock and hands its result to a short
commit-section install that checks the writer has not moved on and copies at most N items.
There is therefore exactly one writer per representation and no second lock for it.

### Commit section, Phase 11 order

Steps 1–4 (lock, prune the recent-change table, liveness, validate, assign, WAL write) are
unchanged. `Txn::publish` (pipeline phase 4) becomes:

1. record the changes in the recent-change table (unchanged);
2. **authority apply** under the store read lock, inside `PoisonOnUnwind` (a drop guard that
   sets `EngineInner::poisoned` if it unwinds); the std commit mutex is poisoned too, so the
   next `commit_section()` returns `Poisoned` (ADR 0016: only an authority failure poisons);
3. **synchronous apply**: `section.sync.apply(&record, ..)` — for each attached writer whose
   table the record touches, `catch_unwind(AssertUnwindSafe(|| writer.apply(..)))`; the writer
   appends privately and publishes its new root as its last action; an unwind disconnects that
   representation (below). Then, for **every** attached writer, `applied.store(commit_ts,
   Release)` (unrelated commits and DDL advance coverage without a new root);
4. push to the commit-stream subscriptions (handover catch-ups, shadow validator);
5. `visible_ts.store(commit_ts, Release)`.

After the guard is released, `CommitGuard::drop` drops the roots and writers retired during the
section (`SyncReps::retired`, taken out before the mutex guard is dropped), so freeing an old
generation or path-copied nodes never happens under the commit mutex.

DDL (`apply_ddl_and_publish`) runs step 3 as "advance `applied_through` only". A
`create_projection`/`create_index` publishes the new representation's shared handle in state
`Registered` before `visible_ts`, as today; its task is spawned after the section.

**Work per commit in the section** (outside ADR 0019's invariant, measured by commit latency):
O(mutations × representations of the table) appends and path copies, one root publication per
touched representation, one atomic store per attached representation, plus an occasional tail
seal (sorting ≤ N entries, amortized O(log N) per entry).

### Publication: root cells, `applied_through`, lifecycle

```rust
// nexdb_txn::root
/// One published root: a mutex held only to clone or swap the `Arc` (ADR 0016 reclamation;
/// RFC question 5). Leaf lock; timed as `class`; reports no work (O(1)).
pub(crate) struct RootCell<T> { cell: crate::sync::Mutex<Arc<T>>, class: LockClass }
impl<T> RootCell<T> {
    pub fn new(class: LockClass, root: Arc<T>) -> Self;
    pub fn load(&self, locks: &LockStats) -> Arc<T>;
    /// Publishes `root`; returns the previous one, which the caller drops outside every lock.
    #[must_use]
    pub fn swap(&self, locks: &LockStats, root: Arc<T>) -> Arc<T>;
}

/// Lifecycle of a synchronous representation (replaces Phase 4's `Registered → CatchingUp →
/// Ready` and ADR 0008's `CATCHING_UP → READY`).
#[repr(u8)]
pub enum Lifecycle { Registered, Building, CatchingUp, Attached, Disconnected }

/// What readers, tasks and the writer share for one representation.
pub(crate) struct RepShared<T> {
    pub root: RootCell<T>,
    /// Coverage upper bound; stored (Release) after the root it covers is published.
    pub applied: AtomicU64,
    pub lifecycle: AtomicU8,          // `Lifecycle`, Release/Acquire
    /// Bumped by every disconnect and rebuild request; builds and installs check it.
    pub epoch: AtomicU64,
}

pub(crate) trait HasLower { fn lower(&self) -> Timestamp; }
impl<T: HasLower> RepShared<T> {
    /// Reader protocol: `applied` (Acquire), then the root, then `lifecycle` (Acquire).
    /// `Err(coverage)` unless `Attached` and `lower ≤ ts ≤ applied`.
    pub fn covered(&self, locks: &LockStats, ts: Timestamp)
        -> Result<Arc<T>, Option<SnapshotInterval>>;
}
```

- **Writer order:** data (log slots, path-copied nodes) → `root.swap` (mutex release) →
  `applied.store` (Release) → `visible_ts.store` (Release). **Reader order:** `read_ts` from
  the registry (Acquire of `visible_ts`) → `applied` → root → `lifecycle`. Hence a reader that
  sees `applied = a` gets a root containing every commit `≤ a`, and a reader at `read_ts ≤
  visible_ts` of an attached representation sees `applied ≥ read_ts` (criterion 1; loom model
  `loom_fresh_snapshot_is_covered`).
- A root may contain commits above the `applied` the reader loaded; reads filter by `ts`
  (delta) or are covered by D (index: those rows are dirty in that root), so this is safe.
- Readers keep a root only for one `Txn` call; no `Txn` caches roots across calls, so an old
  generation lives at most as long as one query.
- The read guard (Phase 10) still holds: a prune or swap reaches a reader only through the root
  cell's mutex, which orders the exclusion before the reader's leave check
  (`loom_excluded_reader_never_sees_pruned_representations` extended to root loads).

### Failure semantics (ADR 0016)

- **Prepared before the WAL write:** value types and nullability (checked at
  `insert`/`update`, unchanged), `RowId.partition_id == ZERO` (P1: one partition). What remains
  in an apply cannot fail on valid input; capacity limits (u32 dictionary codes, u32 value codes
  of an index) are assertions, which the failure path below absorbs.
- **Private build, one-step publish:** the projection writer appends into slots beyond the
  published length and publishes a new root at the end; the index writer path-copies into its
  own `IndexRoot` and publishes it at the end. An unwind before the publish leaves nothing
  visible.
- **Disconnect** (`SyncReps::disconnect(rep)`, in the section): remove the writer (retired),
  `epoch += 1`, `lifecycle = Disconnected` (Release), `SyncStats::disconnects += 1`. Its
  `applied` stays at the last commit it published, so coverage never includes the failed
  commit even before the lifecycle store is seen. Queries return `NotCovered { coverage:
  None }` for any lifecycle but `Attached`; the automatic planner falls back to the authority.
- The representation's task sees `Disconnected`, sets `Registered` and runs the handover.
- **Test hook:** `EngineConfig::inject_rep_panic: Option<(RepId, Timestamp)>` (`#[doc(hidden)]`)
  panics inside that representation's apply of that commit after half of its mutations were
  appended (or, for an index, after the first path copy).
- Requires `panic = "unwind"` (the workspace default). Under `abort`, a representation panic
  aborts the process and recovery rebuilds it; documented on `EngineConfig`.
- **Error precedence of `commit()`** unchanged; a representation panic is not an error of the
  commit.

### Lifecycle handover (ADR 0016)

A task step of a representation in `Registered` (new, recovered, disconnected or rebuild
requested), under its maintenance mutex:

1. `lifecycle = Building`; remember `epoch`.
2. `subscribe_at_current()` → `(Tb, pin, sub)` (maintenance pin, purpose `Build`).
3. Build a **private writer** from the authority at `Tb` through `scan_in_chunks` (no lock
   held between chunks): a projection gets a segment at `Tb` and an empty generation; an index
   gets its bitmaps, latest-value table and an empty D. Drop the pin. `lifecycle = CatchingUp`.
4. **Catch up outside the section:** `sub.take(N)` and apply to the private writer (no lock:
   it is private), until `visible_ts − writer.applied ≤ N`. A disconnected subscription
   (queue overflow) or an epoch change → cancel, back to step 1 (counted).
5. **Attach** (commit section): if `epoch` changed → cancel `sub`, abort. If `sub.len() > N` →
   release the section and go to 4 (counted in `SyncStats::attach_retries`). Otherwise apply
   the queued records (≤ N; `SyncStats::max_attach_records`), assert `writer.applied ==
   visible_ts`, remove `sub` from `section.subscriptions` and cancel it, publish the root,
   `applied.store`, `lifecycle = Attached`, insert the writer into `section.sync`.

From then on every commit applies synchronously. `request_rebuild` (index) and a reset run
in the commit section: retire the writer, `epoch += 1`, `lifecycle = Registered`. `Engine::open`
starts every representation in `Registered` (rebuilt as in P0 until Phase 14);
`wait_for_coverage`/`wait_for_index` return once the representation is `Attached` and covers
`ts`.

### Delta log (`nexdb-column`; ADR 0016, RFC 8.4)

New modules `sync.rs` (std/loom shim: `AtomicU64`, `AtomicUsize`, and `SetOnce<T>` =
`std::sync::OnceLock<T>`, under loom a `loom::sync::Mutex<Option<T>>`), `log.rs`, `runs.rs`,
`view.rs`, `generation.rs`. `delta.rs` (`DeltaStore`) stays, unchanged, as the test oracle
(`#[doc(hidden)] pub mod oracle`). `nexdb-column` gets `loom` under
`[target.'cfg(loom)'.dependencies]`; the models live in `nexdb-txn` (CI command unchanged).

```rust
/// Entries per chunk (N in production; tests and loom use 2–8).
pub const CHUNK_ENTRIES: usize = 1_024;

/// A fixed-size block of log entries, never reallocated. Slots are written once by the
/// single writer (Relaxed) before the root that covers them is published.
pub struct Chunk {
    row: Box<[AtomicU64]>,            // RowId.sequence (partition ZERO)
    ts: Box<[AtomicU64]>,             // commit_ts
    put: Box<[AtomicU64]>,            // bit per entry: 1 = row image, 0 = tombstone
    columns: Box<[ChunkColumn]>,      // one per projected column
}
/// Typed values as u64: Int64 (`as u64`), Float64 (`to_bits`), Bool (0/1), Text (dictionary
/// code: `< dict.len()` the segment dictionary, else overflow), Json (arena index).
pub struct ChunkColumn { values: Box<[AtomicU64]>, valid: Box<[AtomicU64]> /* bit per entry */ }

/// Append-only, set-once slots in fixed chunks (overflow strings, JSON values).
pub struct Arena<T> { chunks: Arc<[Arc<[SetOnce<T>]>]> }

/// What a reader loads: an immutable view of one generation. Cheap to clone (Arcs).
#[derive(Clone)]
pub struct DeltaRoot {
    pub generation: u64,
    pub segment: Arc<Segment>,                 // t0 = segment.t0()
    chunks: Arc<[Arc<Chunk>]>,
    len: usize,                                // entries published
    runs: Arc<[Arc<SortedRun>]>,               // index over entries [0, sealed)
    sealed: usize,
    text: Arena<Arc<str>>, text_len: usize,    // overflow dictionary
    json: Arena<Json>, json_len: usize,
    pub shadowing: u64,                        // entries that shadow an older entry of their row
    pub oldest_shadowing: Option<Timestamp>,
}
/// Sorted by (row, ts): (row, ts, entry index).
pub struct SortedRun { entries: Box<[(u64, u64, u32)]> }

/// The single writer (lives in the commit section once attached).
pub struct DeltaWriter { /* chunks: Vec<Arc<Chunk>>, len, sealed, runs: Vec<Arc<SortedRun>>,
    text intern: HashMap<Arc<str>, u32>, json arena, rows: HashSet<u64>, shadowing counters,
    tail_bound: usize */ }

impl DeltaWriter {
    pub fn new(segment: Arc<Segment>, generation: u64, chunk_entries: usize, tail_bound: usize) -> Self;
    /// Appends one version (`None`: tombstone) with `ts ≥` every earlier entry's ts (log
    /// order = commit order). Invisible until `root()` is published. Seals the tail into a run
    /// whenever it reaches `tail_bound` entries (sort ≤ N; counted in `SealStats`).
    pub fn append(&mut self, row: RowId, ts: Timestamp, values: Option<&[Value]>);
    pub fn root(&self) -> DeltaRoot;            // O(1): Arc clones and lengths
    pub fn len(&self) -> usize;
    pub fn generation(&self) -> u64;
    /// Replaces the prefix `merged.inputs` of the runs if it is still a prefix (`Arc::ptr_eq`)
    /// and the generation matches; O(runs). Returns whether it installed.
    pub fn install_merged_run(&mut self, merged: MergedRun) -> bool;
}

impl DeltaRoot {
    /// ADR 0007 merge: segment rows without a visible delta version in `(t0, ts]`, plus each
    /// row's newest such version unless a tombstone, plus the overlay; zone maps prune segment
    /// blocks only. Same output as `oracle::DeltaStore::merge_scan`.
    pub fn merge_scan(&self, ts: Timestamp, columns: &[usize],
        filter: Option<(usize, &ValueRange)>, overlay: &Overlay) -> (Batch, ScanStats);
    /// Values of `ids` (sorted) at `ts`; `None` if one is not visible (as the oracle).
    pub fn fetch(&self, ts: Timestamp, ids: &[RowId], columns: &[usize]) -> Option<Batch>;
    /// Entries with `ts ≤ t` (binary search: the log is in ts order).
    pub fn entries_at_or_below(&self, t: Timestamp) -> usize;
    /// Merges every run into one if there are more than `fan_in` (outside every lock).
    pub fn merge_runs(&self, fan_in: usize) -> Option<MergedRun>;
    pub fn version_count(&self) -> usize;       // = len
}
```

- **Visibility of slots.** Writer: write slots and arena entries (Relaxed / `SetOnce::set`),
  add a chunk to `chunks` (a new `Arc<[..]>`, once per `CHUNK_ENTRIES` entries), then publish
  the root. A reader reads only entries `< root.len` and codes `< text_len`/`json_len`, whose
  writes happen-before the root cell's release. A slot not set where the root says it is, is
  an engine bug: `debug_assert!` and treated as a panic (memory stays safe either way; no
  `unsafe`).
- **Reads.** The visible version per row at `ts`: a k-way merge of the runs (each sorted by
  `(row, ts)`) and the tail `[sealed, len)` copied into a private vector, filtered to `ts ≤ T`
  and sorted (≤ N + one commit's entries: the writer seals after every N appends, also in the
  middle of a large commit). The segment merge part of `merge_scan` is shared with the oracle
  (refactored into `merge_segment(changed, ..)`), the delta part is new. Text output keeps
  segment codes and resolves overflow codes through the arena into `Dict::code_of`.
- **Runs.** At most `ceil(len / N)` runs; the projection task merges them when there are more
  than `run_merge_fan_in` (default 8) and installs the merged run under the commit section
  (O(runs)). A fetch costs one binary search per run plus one pass over the tail.
- **Memory:** `AtomicU64` columns cost what `Vec<i64>` did; validity and tombstones are bits;
  overflow strings are stored once per generation. Reported by `nexdb-memory` (item 8).

### Projections on the delta log

```rust
pub(crate) struct ProjectionRoot { pub delta: DeltaRoot, pub lower: Timestamp }   // HasLower
pub(crate) struct ProjectionShared {
    pub def: ProjectionDef, pub types: Vec<DataType>,
    pub rep: RepShared<ProjectionRoot>,
    pub compact_requested: AtomicBool,
    /// Set by GC to cancel a compaction build holding the horizon (Phase 10 review finding 3).
    pub cancel_build: AtomicBool,
}
pub(crate) type Projections = RwLock<BTreeMap<ProjectionId, Arc<ProjectionShared>>>; // leaf, untimed
pub(crate) struct ProjectionWriter { shared: Arc<ProjectionShared>, delta: DeltaWriter, lower: Timestamp }
```

- **Apply** (commit section): for each mutation of the projection's table, `delta.append(row,
  ts, project(columns, row))` or a tombstone; then `rep.root.swap(ProjectionRoot { delta:
  delta.root(), lower })`.
- **Reads** (`Txn::scan_positions`, `fetch_from_projections`): `rep.covered(ts)` →
  `root.delta.merge_scan(..)` / `fetch(..)`, no lock held. The exempt-work calls go.
- Coverage `[lower, applied]`, `lower = max(T0, last rewrite horizon)` per generation.

### Generation swaps (compaction and rewrite)

Both kinds use one protocol; only the new generation's contents differ.

| Kind | Trigger | New segment | New delta | New `lower` |
| --- | --- | --- | --- | --- |
| **Compact** at `T'` | `Engine::compact(p)`, or forced: `len > max(16 N, segment.len() / 8)` and `entries_at_or_below(H) ≥ len / 2` | built from the authority at `T'` | entries with `ts > T'`, re-encoded against the new dictionary | `T'` |
| **Rewrite** at `H` | GC, if `shadowing ≥ max(N, len / 2)` and `oldest_shadowing ≤ H` | the same `Arc<Segment>` | per row: newest entry `≤ H` (tombstones kept, ADR 0007) and every entry `> H`; new overflow arena | `max(lower, H)` |

`H` is the version horizon; `T' = max(H, t0)` of the current generation, pinned atomically by a
new registry call (a compaction cannot start below its own delta's `T0`, whose versions in
`(H, T0]` the old log does not hold):

```rust
impl SnapshotRegistry {
    /// Pins `max(min, version horizon)` (≤ `visible_ts`) under the registry lock.
    pub fn pin_at_or_above_horizon(this: &Arc<Self>, min: Timestamp, visible: &AtomicU64,
        kind: PinKind, clock: &dyn Clock) -> SnapshotPin;
}

// nexdb_column::generation
pub enum SwapKind { Compact { segment: Arc<Segment> }, Rewrite }
pub struct GenerationBuild { /* new DeltaWriter, source generation, horizon, copied: usize */ }
#[derive(Debug)] pub struct Stale;          // the source generation is gone
impl GenerationBuild {
    /// Copies the retained entries of `from[..from.len]` (outside every lock).
    pub fn start(from: &DeltaRoot, horizon: Timestamp, kind: SwapKind, generation: u64,
        tail_bound: usize) -> Self;
    /// Copies `from[copied..from.len]`; returns the number copied.
    pub fn catch_up(&mut self, from: &DeltaRoot) -> Result<usize, Stale>;
    /// Entries the final copy would take from the live writer.
    pub fn remaining(&self, from: &DeltaWriter) -> Result<usize, Stale>;
    /// Under the commit section: copies the rest from the live writer; the new writer.
    pub fn finish(self, from: &DeltaWriter) -> Result<DeltaWriter, Stale>;
}
```

**Protocol** (projection task, or GC for a rewrite; under the projection's maintenance mutex,
which GC takes with `try_lock` and skips when busy):

1. Compact: `pin = pin_at_or_above_horizon(root.delta.segment.t0())`, `T' = pin.ts()`; build
   the segment from the authority at `T'` in chunks, checking `cancel_build` between chunks
   (cancelled → drop, counted in `RetentionStats::cancelled_compactions`); drop the pin.
2. `root0 = rep.root.load()`; `build = GenerationBuild::start(&root0.delta, T', kind, g + 1)`.
3. Up to `swap_rounds` (default 8) times: `n = build.catch_up(&rep.root.load().delta)?`; stop
   when `n ≤ N`.
4. **Install** (commit section): `lifecycle == Attached`, `epoch` unchanged and
   `writer.delta.generation() == g`, else `Stale`. If `build.remaining(&writer.delta) > N`,
   release and go to 3 (the same round budget). Else `writer.delta = build.finish(..)?`,
   `writer.lower = new lower`, publish the root; the old root and old writer are retired.
   `SyncStats::max_swap_tail` records the entries copied here.
5. Out of rounds → abandon (dropped, `SyncStats::swaps_abandoned`); a forced compaction is
   retried at a later task step.

**Why a swap never uncovers a live snapshot:** every live pin is `≥` the version horizon at
any later time; the new lower bound is `T' = max(H, t0) ≤ max(H, old lower)` (compact) or
`max(old lower, H)` (rewrite). Readers that loaded the old root keep reading the old
generation through their `Arc` (excluded pins are handled by the read guard).

**Reclamation:** the old `ProjectionRoot`, `DeltaWriter` and segment are dropped by whoever
holds the last `Arc`: after the install, outside the commit mutex (retired list), or by the
last reader. No generation list is kept for derived projections.

### Index on a persistent root

```rust
// nexdb_txn::pmap — persistent B+tree, fanout 16 (min 8), `Arc` nodes, path copying.
#[derive(Clone)]
pub(crate) struct PMap<K, V> { root: Option<Arc<Node<K, V>>>, len: usize }
impl<K: Ord + Clone, V: Clone> PMap<K, V> {
    pub fn get(&self, k: &K) -> Option<&V>;
    /// Copies only shared nodes on the path (`Arc::make_mut`); returns the old value.
    pub fn insert(&mut self, k: K, v: V) -> Option<V>;
    pub fn remove(&mut self, k: &K) -> Option<V>;
    /// In-place update of a present value (path copy), or insert of `f(None)`.
    pub fn update<R>(&mut self, k: K, f: impl FnOnce(Option<&mut V>) -> (Option<V>, R)) -> R;
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> impl Iterator<Item = (&K, &V)>;
    pub fn len(&self) -> usize;
}

// nexdb_txn::pbitmap — u64 set chunked by 2^16: one roaring container per chunk.
#[derive(Clone, Default)]
pub(crate) struct PBitmap { chunks: PMap<u64, Arc<RoaringBitmap>>, len: u64 }
impl PBitmap {
    pub fn insert(&mut self, v: u64) -> bool;    // path copy + clone of one container (≤ 8 KiB) if shared
    pub fn remove(&mut self, v: u64) -> bool;    // an emptied chunk is removed
    pub fn contains(&self, v: u64) -> bool;
    pub fn len(&self) -> u64;
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_;
    pub fn and_len(&self, other: &PBitmap) -> u64;                       // facet counts
    pub fn iter_and<'a>(&'a self, other: &'a PBitmap) -> impl Iterator<Item = u64> + 'a;
}

pub(crate) struct IndexRoot {                    // HasLower
    pub bitmaps: PMap<Value, PBitmap>,           // superset (ADR 0008)
    pub dirty: PBitmap,                          // D (ADR 0008, Phase 7c)
    pub dirty_by_ts: PMap<(Timestamp, u64), ()>, // D by last change, for prune batches
    pub lower: Timestamp,
}
pub(crate) struct IndexShared { pub def: IndexDef, pub rep: RepShared<IndexRoot> }

/// Writer state (commit section once attached; private during the handover).
pub(crate) struct IndexWriter {
    shared: Arc<IndexShared>,
    root: IndexRoot,                             // the next root; `Arc::new(root.clone())` publishes
    codes: ValueCodes,                           // Value ↔ u32 (u32::MAX = none)
    latest: LatestValues,                        // seq → code of its latest value; pages of 4 096
    dirty_since: BTreeMap<u64, Timestamp>,
    /// Per dirty row, the codes it may have bits for: its value when it became dirty plus
    /// every value put since (bits of a clean row are exactly its latest value).
    dirty_values: BTreeMap<u64, Vec<u32>>,
}
```

- **Apply** of a mutation of row `r` at `ts` (commit section): `old = latest[r]`; if `r ∉ D`:
  `dirty_values[r] = [old]` (or `[]` without one), insert into `D`; move `r` in `dirty_since` and
  `dirty_by_ts` to `ts`. A put of `v`: `bitmaps[v].insert(r)`, add `code(v)` to
  `dirty_values[r]`, `latest[r] = code(v)`; a delete: `latest[r] = none`. Then publish
  `Arc::new(root.clone())` (O(1): the clone copies `Arc`s). This replaces the P0 old-value
  problem (Phase 10 decision 8) without an authority read: the writer knows every row's latest
  value. `LatestValues` grows by fixed pages (no `Vec` reallocation of row data in the
  section).
- **Reads** (`index_capture`, `committed_matches`, facet counts): `rep.covered(ts)` → one root;
  bitmaps and D come from the same commit by construction (one load). Facet count per value:
  `len − and_len(D)` plus rechecks of `iter_and(D)` against the authority, then the overlay
  (unchanged rule).
- **Per-row prune at `H`** (RFC 8.4 rule; GC, or the index task when `|D| > max(4 096,
  bitmap rows / 8)` at the last horizon GC published, `EngineInner::version_horizon:
  AtomicU64`):
  1. batch: `root = rep.root.load()`; up to N `(ts, seq)` from `root.dirty_by_ts` with `ts ≤ H`
     after the cursor (no lock);
  2. keep-sets: `Authority::retained_values(H, column, rows, N)` → `(C, prefix, keeps)`
     (authority hold ≤ N versions; unchanged from Phase 10);
  3. **install** (commit section): stop if `epoch` changed; `lower = max(lower, H)`; for each
     prefix row with `dirty_since[r] ≤ C` (rows changed after `C` are skipped: their keep-sets
     are stale), in order, while the codes handled stay ≤ N (the first row always): remove `r`
     from `bitmaps[v]` for every `v ∈ dirty_values[r]` not in its keep-set (all of them if the
     authority no longer holds `r`; none if its chain was not walked), keep the rest in
     `dirty_values[r]`; if `r` is settled or reclaimed and `dirty_since[r] ≤ H`, remove it
     from `D`, `dirty_by_ts`, `dirty_since`, `dirty_values`. Publish the root. The cursor
     continues after the last row handled.
  The O(distinct values) batch intersection of Phase 10 is gone: the install touches only the
  bits it removes.
- Indexes keep no generations: a prune publishes a new root like a commit.

### GC (Phase 11)

`gc()` keeps steps 1–4 of Phase 10 (horizons, budget loop, conflict horizon, authority prune);
it now also stores the version horizon in `EngineInner::version_horizon` (`fetch_max`), then:

- **indexes:** the per-row prune passes above (GC mutex → commit mutex is a new edge; GC's
  installs never touch the recent-change table, ADR 0017 amendment 6 stays true);
- **projections:** a rewrite per attached projection whose rule holds (maintenance mutex by
  `try_lock`);
- **cancellation:** `cancel_compactions` sets `cancel_build` on projections whose compaction pin
  is older than the read-only guarantee or holds the horizon over budget (the pin exists only
  while a compaction build runs; `Pending` and its pin between steps are gone).

### Lock order (complete, Phase 11)

checkpoint mutex → commit mutex → store lock → authority lock; commit mutex → root cell
(leaf); GC mutex → representation maintenance mutex (`try_lock`) → commit mutex; GC mutex →
registry, authority (one at a time, released before the commit mutex); representation
maintenance mutex → commit mutex (handover, swaps, run-merge installs). Leaves: registry lock,
subscription queues, root cells, projection and index map locks. Readers take only leaves.
`ProjectionState`'s and `IndexState`'s `RwLock`s are removed.

### Lock-hold invariant (ADR 0019 as amended)

- The **exempt-work table is empty**: `Timed::exempt_work`, `LockStatsSnapshot::max_exempt_work`
  and their call sites are deleted (the five rows: compaction finish, slot compaction, scan
  merge and fetch under one hold, copy-on-write clones, prune intersection).
- `Projection` and `Index` lock classes now time root-cell holds only (O(1), no work). The
  `Phase 10` "known gap" (a large record pumped in one hold counted as 1) is gone: catch-up
  applies to private state, and the attach copies ≤ N records under the section.
- **Commit-section installs** are outside the invariant (ADR 0019: the commit section,
  including tails of at most N it copies) but bounded deterministically, recorded in
  `SyncStats` and asserted by the work-bound test: `max_attach_records`, `max_swap_tail`
  (entries), `max_seal` (entries sorted), `max_run_install` (runs replaced), `max_prune_install`
  (codes handled), each ≤ N (`work_batch`).
- Item units unchanged otherwise (ADR 0019 amendment 1).

### Dependencies

**No new dependency.** The persistent map is in-house (`PMap`, about 400 lines with tests):

- `im`/`imbl` and `rpds` (persistent ordered maps) are MPL-2.0 while NexDB's license is not yet
  chosen; their node size and copy counts are not observable, and the work-bound and cost
  figures need both (containers and nodes copied per commit).
- `roaring` (already a dependency) cannot share containers between bitmaps, so a dependency
  would not remove `PBitmap` anyway.
- `arc-swap` stays the upgrade path (RFC question 5); the root-cell hold histograms decide it.

`OnceLock` (std) backs `SetOnce`; loom shims everything through `crate::sync`.

### Persistence and recovery impact

No format changes: WAL format 2, checkpoints and manifests are byte-identical for the same
state. Representations are rebuilt after recovery through the handover (as P0 rebuilt them),
so a database opens with every projection and index `Registered`; queries before attach fall
back or return `NotCovered` when forced, as before Phase 11. The crash loop and the
process-kill test exercise recovery with attached representations at the crash.

### ADR amendments on acceptance

ADR 0016 is accepted with these clarifications (recorded in its `Amendments` section in the
approval commit):

1. **Single writer under the commit mutex:** the writer state of synchronous representations
   lives in the commit section; background work installs through commit-section steps of at
   most N items (handover tail, swap tail, tail seal, run-merge install, prune install).
2. **Tail sealing by the writer:** the tail is sorted into a run by the writer when it reaches
   N entries (deterministic bound for readers, no coordination); run merges run in the
   background and install in O(runs).
3. **Swaps at the version horizon:** compactions pin `max(version horizon, T0)` and rewrites
   (the delta prune) use the horizon, so no swap uncovers a live snapshot; derived projections
   keep one generation in the root.
4. **`applied_through` is an atomic beside the root**, stored after the root it covers;
   unrelated commits advance it without a new root.
5. **Index old values from a writer-side latest-value table** (4 B per row) and per-dirty-row
   value lists, so the per-row prune touches only the bits it removes.
6. **Root cell** = `Mutex<Arc<T>>` held for a clone or swap; retired roots are dropped outside
   the commit mutex.
7. **Lifecycle** `Registered → Building → CatchingUp → Attached`, `Disconnected → Registered`;
   only `Attached` answers queries.

ADR 0019's Phase 10 amendment 3 (exempt work) is closed: every row is removed and the
`Projection` and `Index` targets apply (noted in its amendments at phase close, item 8).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| `PMap` vs `BTreeMap` (insert, remove, update, range; random sizes 0–5 000, fanout edge cases); after `clone` + one mutation, nodes copied ≤ depth × fanout and the clone unchanged | proptest | 4 |
| `PBitmap` vs `RoaringTreemap` (random u64 sets around chunk boundaries); one insert into a shared bitmap clones exactly one container | proptest | 4 |
| `DeltaRoot` vs `oracle::DeltaStore`: random histories (puts, tombstones, Text with and without overflow, Json, NULLs), `chunk_entries` and `tail_bound` ∈ 1..=8, run merges at random points; `merge_scan` (with filters and overlays) and `fetch` equal at every `T` in coverage | proptest | 3 |
| Generation build: `start` + `catch_up` + `finish` at random split points vs the oracle's `after(T')` (compact) and `prune(H)` (rewrite); `Stale` on a changed generation; `entries_at_or_below` | proptest | 3, 7 |
| A root loaded before 100 appends, a seal, a run merge and a swap still answers as before | unit | 2, 3 |
| Index: superset and exactness outside D after every commit and every prune install, at every pinned snapshot; D equals the P0 rule after complete passes without concurrent commits; `dirty_values` and `latest` agree with the authority (port of `per_row_prune_matches_p0_dirty_set`, `index_differential.rs`) | differential | 4 |
| A row changed after its keep-set capture is skipped by the install (deterministic; must fail with the `dirty_since ≤ C` check removed) | unit | 4 |
| Fresh-snapshot coverage: model differential suite (`tests/differential.rs`) and query differential run forced column and index queries at `begin_read_only()` right after each commit, without waiting; 0 `NotCovered` | differential | 1 |
| Stress: 4 writers, 4 forced readers, GC every few ms, explicit compactions, forced rewrites (`work_batch = 7`), run merges, checkpoints; every forced read succeeds and equals the authority at its snapshot | stress | 1, 7 |
| Parked reader: holds a projection root and an index root while 10 000 commits, GC, a compaction and a rewrite complete; commit latency unaffected (no wait on any lock the reader holds — asserted by the lock statistics' wait times of `Projection`/`Index` being only root-cell waits ≤ 1 hold) | integration | 2 |
| Panic injection (`inject_rep_panic`) for a projection and an index: commit `Ok`, `poisoned() == false`, other representations and the authority exact, failed one `Disconnected` → `NotCovered` forced / fallback automatic → rebuilt → exact; an injected authority panic poisons | integration | 5 |
| Handover: commits on 3 threads during a build with `work_batch = 3`; attach tail ≤ 3 records; attach retried when the queue is longer; subscription overflow restarts the build; `rebuild_index` during catch-up aborts the attach; reopen attaches every representation | integration | 6 |
| Swaps: compaction and rewrite with commits between every catch-up round (deterministic hook); swap tail ≤ N; non-convergence (hook commits N + 1 entries per round) abandons after `swap_rounds`; no live pin loses coverage; `Weak` to the old generation is dead after the last reader drops its root | integration | 7 |
| Compaction cancellation: a compaction build holding the horizon over budget is cancelled (`SimClock`), the horizon advances (port of the Phase 10 pending-compaction test) | integration (`SimClock`) | 7 |
| Work bound (`tests/work_bound.rs`): Phase 10 workload plus rewrites, run merges and a handover under commits; `max_work ≤ 1 024` all classes but `Commit`; every `SyncStats` maximum ≤ N and ≥ 1 (exercised); with `work_batch = 7`, ≤ 7 | CI | 8 |
| Existing suites, crash loop (20/20), process-kill test, 10-minute correctness run | existing | 11 |
| Latency run | manual / nightly | 9 |

**Loom models** (`--cfg loom`, in `nexdb-txn`, through the shims; tiny chunks, `N = 2`). Each
lists the change that must make it fail, checked once by hand:

- `loom_delta_append_is_published_whole` — writer appends a two-entry commit (crossing a chunk
  boundary) and seals; reader loads the root and scans at `T`: sees all or none of the commit,
  never an unset slot. *Fails if the root is published before the slots are written.*
- `loom_fresh_snapshot_is_covered` — commit: authority apply, representation apply + root,
  `applied`, `visible_ts`; reader: pin, `covered()`. Never `NotCovered`. *Fails with `applied`
  stored before the root, or `visible_ts` before `applied`.*
- `loom_generation_swap_loses_no_append` — writer commits two appends; swapper builds `g+1`,
  catches up and installs under the modelled commit mutex; reader at a pinned `T`: same answer
  before and after the swap, and the final writer holds every append exactly once. *Fails if
  the install skips the `remaining` copy.*
- `loom_index_root_capture_is_atomic` — commit puts a row (bitmap + D in one root); reader
  captures one root: the row is in the bitmap or not in D's covered snapshots; superset at
  `read_ts` (port of `loom_capture_is_atomic_with_coverage`). *Fails with two separate cells
  for bitmaps and D.*
- `loom_per_row_prune_skips_rows_changed_after_capture` — prune (batch from the root,
  keep-sets at `C`, install under the mutex) against a commit putting the row after `C`: the
  superset invariant holds (port of `loom_prune_never_removes_a_bit_set_by_a_newer_pump`).
  *Fails without the `dirty_since ≤ C` check.*
- `loom_handover_attach_misses_no_commit` — builder subscribes, builds, catches up and
  attaches; a writer commits twice concurrently; after attach the representation equals the
  authority at `applied`, and a reader after `Attached` at `visible_ts` is covered. *Fails if
  the attach does not drain the queue under the mutex.*
- `loom_disconnect_never_claims_coverage` — the apply of commit `T` fails (modelled panic) and
  disconnects; a reader at `T` gets `NotCovered`, a reader at `T − 1` either an exact answer or
  `NotCovered`. *Fails if `applied` is stored before the apply's result is known.*
- `loom_excluded_reader_never_sees_pruned_representations` extended to root loads of a
  projection rewrite and an index prune install.

**Latency run** (`nexdb-experiment latency --seconds 60 --lock-stats 1`, the Phase 10
configuration: `SimVfs`, 1 M rows, 1 000 commits/s, 2 read-only readers with point reads,
forced index facet counts and forced column aggregates, GC every 100 ms, compaction and
checkpoint every 10 s, shadow validator drained every 100 ms). The harness waits until every
representation is `Attached` before measuring. New outputs: refusals per forced path (target
0); `Commit` hold p50/p99/p99.9 and mean, with the synchronous-apply share (ns per mutation per
projection and per index, `lock_stats` only); index nodes and containers copied per commit;
`SyncStats` maxima and counts (seals, run merges, swaps, rounds, abandoned, prune installs);
`|D|` p99 and recheck volume per facet count; the Phase 10 figures beside the new ones. A
control run without representations attributes the commit-latency delta (Phase 10 retro).

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **Single writer under the commit mutex** for every published change of a synchronous
   representation, rather than a second per-representation writer lock: one serialization
   point, no lock order between commits and maintenance beyond "maintenance mutex → commit
   mutex", and installs bounded by N like the swap tail ADR 0019 already exempts.
2. **Writer seals the tail** (sort ≤ N in the section, about 20 µs once per N entries) instead
   of a background sort: readers' tail scans stay ≤ N deterministically, with no backlog when
   the task lags.
3. **Atomic `u64` slots in fixed chunks** (Relaxed writes before a mutex-published root) for
   typed values; `OnceLock` only for overflow strings and JSON. No `unsafe`, no per-value
   allocation; memory as `Vec<i64>`.
4. **One root per touched representation per commit** plus a per-representation `applied`
   atomic, rather than one engine-wide root: commits that do not touch a table cost one atomic
   store per representation.
5. **Compaction and rewrite at the version horizon** (`max(H, T0)`), not at `visible_ts`, so a
   swap never uncovers a live snapshot and criterion 1 holds under compaction without keeping
   old generations in the root.
6. **Delta prune = rewrite generation** (same segment, retained versions) instead of in-place
   removal, which the append-only log does not allow; triggered by shadowing counts so it
   does not repeat while the horizon is stuck.
7. **Writer-side latest-value table** (4 B per row) for the index instead of an authority read
   at prepare time (which would race DDL and add a read per mutation) or the Phase 10 batch
   intersection (O(distinct values) per hold).
8. **`dirty_by_ts` published in the root** so prune batches are selected without the commit
   section; `dirty_since` and `dirty_values` stay writer-private.
9. **In-house `PMap`**, no new dependency (license, observability; see Dependencies).
10. **`PBitmap` chunks of 2^16** sharing one-container `RoaringBitmap`s: a commit copies at most
    one 8 KiB container per touched value and one for D (RFC 8.4 cost model).
11. **Swap round limit 8, then abandon**, instead of an unbounded catch-up or a large tail under
    the section.
12. **Panic semantics need `panic = "unwind"`**; under `abort` the process restarts and recovery
    rebuilds, which is documented rather than prevented.
13. **The attach bound counts records** (ADR 0019 item for handover) and the swap bound counts
    log entries (stricter: a record may hold many).
14. **GC runs index prunes and projection rewrites inline** (deterministic tests, Phase 10
    style); compactions, run merges, size-triggered prunes and handovers run in the
    representation's task.
15. **`Pending` compactions removed**: a compaction pin lives only during its build within one
    task step; cancellation becomes a flag the build checks between chunks.
16. **Loom models stay in `nexdb-txn`** (CI command unchanged); `nexdb-column` gets a loom shim
    and a `cfg(loom)` dependency so the models drive the real log types.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-11/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `PMap` (persistent B+tree) and `PBitmap` (new files `nexdb-txn/src/pmap.rs`, `pbitmap.rs`); copy counters; proptests vs `BTreeMap`/`RoaringTreemap` | Part of exit criterion 4 | — | Pending | |
| 2 | Delta log in `nexdb-column`: `sync.rs` shim (+ `cfg(loom)` dependency), `Chunk`, `Arena`, `DeltaWriter` with sealing, `SortedRun`, `DeltaRoot` reads (`merge_scan`, `fetch`, shared `merge_segment`), `merge_runs`/`install_merged_run`; `DeltaStore` moved to `oracle`; proptests vs the oracle | Exit criterion 3 (without swaps) | — | Pending | |
| 3 | Generation build (`nexdb-column/src/generation.rs`): `GenerationBuild` start/catch-up/finish for compact and rewrite, text re-encoding, `Stale`; proptests | Part of exit criteria 3, 7 | 2 | Pending | |
| 4 | Read-path split, no behavior change: projection and index read paths of `txn.rs` move to `impl Txn` blocks in `projection.rs` and `index.rs`; GC's representation steps behind `prune_projections`/`prune_indexes` | Existing tests unchanged | — | Pending | |
| 5 | Synchronous framework on the existing structures: `root.rs` (`RootCell`, `RepShared`, new `Lifecycle`), `synchronous.rs` (`SyncReps` in `CommitSection`, `catch_unwind`, disconnect, retired list), `PoisonOnUnwind`, handover (build, catch-up, attach ≤ N), `pin_at_or_above_horizon`, `version_horizon`, config fields (`inject_rep_panic`, `run_merge_fan_in`, `swap_rounds`, compaction and dirty-prune thresholds), `SyncStats`; existing `DeltaStore`/`IndexState` applied in the section (latency not checked until item 8); fresh-snapshot differential, panic injection, handover tests; loom models `fresh_snapshot_is_covered`, `handover_attach_misses_no_commit`, `disconnect_never_claims_coverage` | Exit criteria 1, 5, 6 | 4 | Pending | |
| 6 | Projections on the delta log: `ProjectionShared`/`ProjectionWriter`, root reads, run merges in the task, compaction and rewrite swaps with the install protocol and round limit, GC rewrite trigger, cancellation flag, `Pending` removed, projection exempt work removed; swap, reclamation and parked-reader tests; loom `delta_append_is_published_whole`, `generation_swap_loses_no_append`, read-guard model extended | Exit criteria 2, 3, 7 (projections) | 3, 5 | Pending | |
| 7 | Index on the persistent root: `IndexRoot`, `IndexShared`, `IndexWriter` (`ValueCodes`, `LatestValues`, `dirty_values`), per-row prune (root batch, keep-sets, install ≤ N), size-triggered prune, index exempt work removed; differential port, skip test, parked reader; loom `index_root_capture_is_atomic`, `per_row_prune_skips_rows_changed_after_capture`, read-guard model extended | Exit criteria 2, 4 (index) | 1, 5 | Pending | |
| 8 | Lock-hold invariant and measurement: `exempt_work` API removed; `work_bound.rs` with `SyncStats` maxima; stress test; latency run outputs and control run; memory figure (`nexdb-memory`); crash loop, process-kill test, 10-minute correctness run; `docs/experiments/phase-11-results.md`; ADR 0016/0019 amendment notes and `p1-plan.md` | Exit criteria 8, 9, 10, 11 | 6, 7 | Pending | |

**Parallelism.** Items 1, 2 and 4 touch disjoint files (new `pmap.rs`/`pbitmap.rs` plus a `mod`
line; `nexdb-column` only; `txn.rs`/`projection.rs`/`index.rs`) and can be implemented in
parallel; item 3 (`nexdb-column/src/generation.rs`) can run beside 4 and 5 once 2 is done.
Items 6 and 7 are file-disjoint after item 5: item 5 adds every config field and the
`SyncReps` dispatch arms (calling `ProjectionWriter::apply` and `IndexWriter::apply` in their
modules), so 6 changes `projection.rs` and `nexdb-column`, 7 changes `index.rs`, `pmap.rs`,
`pbitmap.rs`. The review gate (development process, step 3) still reviews items one at a time
in the table's order.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
