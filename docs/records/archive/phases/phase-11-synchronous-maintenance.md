# Phase 11 — Synchronous maintenance on non-blocking structures

- **Status:** Implemented (2026-11-03; approved 2026-11-03, agent judgment; P1 delegated by the user 2026-11-02)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 11; P1 exit criteria 3 and 4
- **ADRs:** 0016 (synchronous maintenance and non-blocking reads; accepted with this spec,
  amendments below), which amends ADR-0003, ADR-0006, ADR-0007, ADR-0008; relies on 0017 and 0019 as amended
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
but `Commit` meets the ADR-0019 targets, including `Projection` and `Index`.

1. **Fresh snapshots are covered (P1 exit criterion 3).** For a projection or index in state
   `Attached`, every snapshot taken at or after its attach (`begin`, `begin_read_only`,
   `read_at`) with `read_ts ≥ lower` that is not excluded is inside its coverage for as long as
   it stays `Attached`: forced column and index queries at such a snapshot never return
   `NotCovered`, with no `wait_for_coverage` (`read_at(ts)` with `ts` below the lower bound, for
   example below a projection's `T0`, may return `NotCovered`, as in P0). **Narrowing of P1 exit
   criterion 3** (ADR-0016 amendment 8, noted in `docs/p1-plan.md`): the guarantee holds while
   the representation is `Attached`; after a disconnect, forced queries wait up to
   `EngineConfig::reattach_wait` (default 100 ms) for the re-attach and then return
   `NotCovered`. Proved deterministically (every step of the model differential suites
   runs forced column and index queries at a snapshot taken right after the commit, no wait),
   under concurrency (stress test with commits, GC, compactions, rewrites, run merges and
   checkpoints racing forced readers), by a loom model, and in the latency run (0 refusals
   after attach).
2. **Non-blocking reads.** Projection and index reads take no lock but the root cell (held for
   one `Arc` clone); no projection or index state is behind a `RwLock`; a reader holding a root
   for the whole test does not delay 10 000 commits, GC, a compaction or a rewrite
   (deterministic test with a parked reader).
3. **Delta log.** The chunked append-only delta (`rizzdb_column::DeltaWriter`/`DeltaRoot`)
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
   is `Disconnected` with an empty root (its old generation is freed, `Weak` test), its forced
   queries wait up to `reattach_wait` and then return `NotCovered` (automatic queries fall
   back), it is rebuilt through the handover and then answers exactly. A panic in a build is
   caught too; rebuild attempts back off and after `max_rebuilds` consecutive failures the
   representation is `Failed` (terminal until `rebuild_*` or reopen). A panic in the authority
   apply poisons the engine (`Poisoned` on every later commit and `poisoned() == true`).
6. **Handover.** A new, recovered or rebuilt representation is built from a pinned snapshot,
   catches up from the commit stream outside the commit section and attaches under it with at
   most N = 1 024 records (`work_batch` in tests) applied there; commits concurrent with the
   build are neither lost nor applied twice; it is query-visible only once `Attached`.
7. **Generation swaps.** Compactions and rewrites build generation `g+1` outside every lock,
   catch up until within N entries, copy at most N entries under the commit section and
   register `g+1` as a **follower** that every commit appends to beside `g`; the swap itself
   is then an O(1) install. A swap never uncovers a live snapshot (the new lower bound is
   `max(T', old lower)` for a compaction and `max(old lower, H)` for a rewrite, with `T'` and
   `H` at or below the version horizon at that time). Under saturation (W = 16 unpaced
   writers) a requested compaction and a forced rewrite both install. An old generation is
   freed when its last reader drops it (tested with `Weak`).
8. **Lock-hold invariant (P1 exit criterion 4).** The exempt-work API and its five table rows
   are removed. `tests/work_bound.rs` asserts `max_work ≤ 1 024` for every class but `Commit`
   and, new, that every commit-section install (handover tail, follower catch-up tail, tail
   seal, run-merge install, prune install in codes and in containers copied) handled at most
   N items, including for a hot row with 50 000 distinct indexed values.
9. **Latency run.** `rizzdb-experiment latency` (L1, `SimVfs`, 60 s): p99.9 hold ≤ 1 ms for every
   class but `Commit`, **including `Projection` and `Index`**; single-row `commit()` p99 ≤ 5 ms;
   0 `NotCovered` refusals on the forced paths after attach. A second run (`--maintenance
   heavy`) forces a rewrite and a compaction every second and an index prune pass every
   100 ms, so commit p99 is measured while follower tails and prune installs run; the same
   targets apply. A missed target is attributed with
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
- **Old generations for derived projections** below the swap: P0 rule (ADR-0016: only
  authorities keep old generations, Phase 15). Readers of the previous root finish on it
  through their `Arc`.
- **LSM memtable and column-primary delta** (Phases 13 and 15) reuse the delta log; their
  extensions (full rows, delete bitmaps) are theirs.
- `arc-swap` (RFC question 5: the upgrade if root contention is measured; the root cell's
  `Projection`/`Index` hold histograms are that measurement).

## References studied

- LevelDB `db/skiplist.h` (single writer under external synchronization, readers without
  locks, nodes never freed while readers may hold them) and `util/arena.h` (append-only
  arena): the single-writer, readers-never-block discipline of the delta log; RizzDB uses
  atomics and `Arc` instead of raw pointers (no `unsafe`).
- LevelDB `db/version_set.h` (reference-counted `Version`s, readers pin the version they
  started on): `Arc` roots and generations.
- TiFlash `Storages/DeltaMerge/DeltaIndex/DeltaIndex.h` (`cloneWithUpdates`: readers get a
  shared copy of the delta tree, updates make a new one; `placed_rows` as a published length):
  an index over an append-only delta, published by length. RizzDB sorts immutable runs instead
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
| Projection generation swap | background build; follower registration (≤ N entries) and O(1) install under the commit section | projection task or GC | — | — |
| Projection run merge | background merge, O(runs) install under the commit section | projection task | — | — |
| Index bitmaps, D, dirty order | synchronous | commit section | `IndexRoot` | `Index` (root cell, one clone) |
| Index per-row prune | keep-sets outside (authority hold ≤ N), install under the commit section (≤ N codes, ≤ `PRUNE_INSTALL_CONTAINERS` containers) | GC or index task | — | — |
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
   next `commit_section()` returns `Poisoned` (ADR-0016: only an authority failure poisons);
3. **synchronous apply**: `section.sync.apply(&record, ..)` — for each attached writer whose
   table the record touches, `catch_unwind(AssertUnwindSafe(|| writer.apply(..)))`; the writer
   appends privately (to its generation and to its follower generation, if a swap registered
   one) and publishes its new root as its last action; an unwind disconnects that
   representation (below). Then, for **every** attached writer, `applied.store(commit_ts,
   Release)` (unrelated commits and DDL advance coverage without a new root);
4. push to the commit-stream subscriptions (handover catch-ups, shadow validator);
5. `visible_ts.store(commit_ts, Release)`.

After the guard is released, `CommitGuard::drop` drops the roots and writers retired during the
section (`SyncReps::retired`, taken out before the mutex guard is dropped), so freeing an old
generation or path-copied nodes never happens under the commit mutex.

`SyncReps` holds writers as trait objects, so the framework (item 5a) never names the
projection or index types and items 6 and 7 do not edit it:

```rust
// rizzdb_txn::synchronous
pub(crate) trait SyncWriter: Send {
    fn rep(&self) -> RepId;
    /// Whether `record` touches this representation's table (catalog records: never).
    fn touches(&self, record: &Record) -> bool;
    /// Applies privately, then publishes the new root; may unwind (caught by the caller).
    fn apply(&mut self, record: &Record, locks: &LockStats, retired: &mut Retired);
    /// Advances coverage (`applied.store`, Release) after every commit.
    fn advance(&self, ts: Timestamp);
    /// Disconnect: lifecycle `Disconnected`, then `Root::Empty`, then `epoch += 1`.
    fn disconnect(&self, locks: &LockStats, retired: &mut Retired);
    /// For installs: downcast to the concrete writer of item 6 or 7.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}
pub(crate) struct SyncReps { writers: BTreeMap<RepId, Box<dyn SyncWriter>>, retired: Retired }
/// Old roots and writers, dropped after the commit mutex is released.
pub(crate) struct Retired(Vec<Box<dyn std::any::Any + Send>>);
```

DDL (`apply_ddl_and_publish`) runs step 3 as "advance `applied_through` only". A
`create_projection`/`create_index` publishes the new representation's shared handle in state
`Registered` before `visible_ts`, as today; its task is spawned after the section.

**Work per commit in the section** (outside ADR-0019's invariant, measured by commit latency):
O(mutations × representations of the table) appends and path copies, one root publication per
touched representation, one atomic store per attached representation, plus an occasional tail
seal (sorting ≤ N entries, amortized O(log N) per entry).

### Publication: root cells, `applied_through`, lifecycle

```rust
// rizzdb_txn::root
/// One published root: a mutex held only to clone or swap the `Arc` (ADR-0016 reclamation;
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
/// Ready` and ADR-0008's `CATCHING_UP → READY`). `Failed` is terminal until an explicit
/// rebuild request or a reopen.
#[repr(u8)]
pub enum Lifecycle { Registered, Building, CatchingUp, Attached, Disconnected, Failed }

/// What readers, tasks and the writer share for one representation.
pub(crate) struct RepShared<T> {
    pub root: RootCell<T>,
    /// Coverage upper bound; stored (Release) after the root it covers is published.
    pub applied: AtomicU64,
    pub lifecycle: AtomicU8,          // `Lifecycle`, Release/Acquire
    /// Bumped by every disconnect and rebuild request; builds and installs check it.
    pub epoch: AtomicU64,
    /// Failed attempts since the last attach (reattach wait, backoff, `Failed`).
    pub rebuilds: AtomicU32,
    /// Notified on every lifecycle store (forced-query waits).
    pub changed: (Mutex<()>, Condvar),
}

pub(crate) trait HasLower { fn lower(&self) -> Timestamp; }
impl<T: HasLower> RepShared<T> {
    /// Reader protocol: `applied` (Acquire), then the root, then `lifecycle` (Acquire).
    /// `Err(coverage)` unless `Attached` and `lower ≤ ts ≤ applied`.
    pub fn covered(&self, locks: &LockStats, ts: Timestamp)
        -> Result<Arc<T>, Option<SnapshotInterval>>;
}
/// Every published root; `Empty` (after a disconnect or reset) is never covered.
pub(crate) enum Root<T> { Empty, Live(T) }
```

- **Writer order:** data (log slots, path-copied nodes) → `root.swap` (mutex release) →
  `applied.store` (Release) → `visible_ts.store` (Release). **Reader order:** `read_ts` from
  the registry (Acquire of `visible_ts`) → `applied` → root → `lifecycle`. Hence a reader that
  sees `applied = a` gets a root containing every commit `≤ a`, and a reader at `read_ts ≤
  visible_ts` of an attached representation sees `applied ≥ read_ts` (criterion 1; loom model
  `loom_fresh_snapshot_is_covered`).
- **The empty root is uncoverable by construction.** Roots are `enum Root<T> { Empty, Live(T)
  }`; `covered()` returns `Err(None)` for `Empty` whatever `applied` and `lifecycle` say.
  Disconnect and reset store `lifecycle = Disconnected` (Release) **before** swapping in
  `Empty`, then `epoch += 1`; `applied` is left alone.
- **Attach and re-attach order:** root (`swap` to `Live`) → `lifecycle = Attached` (Release) →
  `applied.store` (Release). A rebuilt representation reuses its `applied` atomic, whose old
  value `a_old` is at most the new root's attach point. Cases for a reader (`applied`, root,
  `lifecycle`): it loads the new `applied` ⇒ it loads the new `Live` root and sees `Attached`;
  it loads `a_old` and the new `Live` root ⇒ that root contains every commit `≤ a_old`;
  it loads `a_old` and `Empty` ⇒ `NotCovered`; it loads `a_old` and the **old** `Live` root ⇒
  that root contains every commit `≤ a_old` (it was published before the disconnect), and the
  answer is exact. No interleaving pairs `Empty` with a covered answer (loom
  `loom_reattach_never_mixes_roots`, including the disconnect and re-attach interleavings).
- A root may contain commits above the `applied` the reader loaded; reads filter by `ts`
  (delta) or are covered by D (index: those rows are dirty in that root), so this is safe.
- Readers keep a root only for one `Txn` call; no `Txn` caches roots across calls, so an old
  generation lives at most as long as one query.
- The read guard (Phase 10) still holds: a prune or swap reaches a reader only through the root
  cell's mutex, which orders the exclusion before the reader's leave check
  (`loom_excluded_reader_never_sees_pruned_representations` extended to root loads).

### Failure semantics (ADR-0016)

- **Prepared before the WAL write:** value types and nullability (checked at
  `insert`/`update`, unchanged), `RowId.partition_id == ZERO` (P1: one partition). What remains
  in an apply cannot fail on valid input; capacity limits (u32 dictionary codes, u32 value codes
  of an index) are assertions, which the failure path below absorbs.
- **Private build, one-step publish:** the projection writer appends into slots beyond the
  published length and publishes a new root at the end; the index writer path-copies into its
  own `IndexRoot` and publishes it at the end. An unwind before the publish leaves nothing
  visible.
- **Disconnect** (`SyncWriter::disconnect`, in the section): `lifecycle = Disconnected`
  (Release), then swap in `Root::Empty` (the old generation is retired, so its memory is freed
  once the last reader drops it), remove the writer (retired), `epoch += 1`, `SyncStats::disconnects += 1`. Its `applied` stays at the last commit it
  published, so coverage never includes the failed commit even before the lifecycle store is
  seen.
- **Queries during a rebuild:** a forced query on a representation that is not `Attached`
  waits only if it is being **rebuilt after a disconnect** (`RepShared::rebuilds > 0` since
  the last attach, lifecycle `Disconnected`, `Registered`, `Building` or `CatchingUp`): it
  waits on `RepShared::changed: Condvar` (notified by every lifecycle store) with a deadline of
  `EngineConfig::reattach_wait` (default 100 ms) on the clock seam, re-checking `covered()`
  after each wake-up, then returns `NotCovered { coverage: None }`. A representation that was
  never attached since create or open (`rebuilds == 0`) and `Failed` return `NotCovered` at
  once, as before Phase 11. `SimClock` tests advance the clock from the test thread and call
  `RepShared::notify` (test hook) so the waiter re-checks its deadline. The automatic planner
  falls back to the authority without waiting.
- **Rebuild with backoff:** the representation's task sees `Disconnected`, sets `Registered`
  and runs the handover. The build and catch-up run under `catch_unwind` as well; a panic there
  counts as a failed attempt. Consecutive failed attempts (disconnect, build panic) wait
  `rebuild_backoff × 2^(k−1)` (default 10 ms, clock seam) before the next attempt; after
  `max_rebuilds` (default 5) the lifecycle becomes `Failed` (counter
  `SyncStats::failed`), which `rebuild_index`/`rebuild_projection` or a reopen clears. A
  successful attach resets the count.
- **Test hook:** `EngineConfig::inject_rep_panic: Option<(RepId, Timestamp)>` (`#[doc(hidden)]`)
  panics inside that representation's apply of that commit after half of its mutations were
  appended (or, for an index, after the first path copy).
- Requires `panic = "unwind"` (the workspace default). Under `abort`, a representation panic
  aborts the process and recovery rebuilds it; documented on `EngineConfig`.
- **Error precedence of `commit()`** unchanged; a representation panic is not an error of the
  commit.

### Lifecycle handover (ADR-0016)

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
   `lifecycle = Attached`, `applied.store` (this order, above), insert the writer into
   `section.sync`.

From then on every commit applies synchronously. `request_rebuild` (index) and a reset run
in the commit section: retire the writer, `epoch += 1`, `lifecycle = Registered`. `Engine::open`
starts every representation in `Registered` (rebuilt as in P0 until Phase 14);
`wait_for_coverage`/`wait_for_index` return once the representation is `Attached` and covers
`ts`.

### Delta log (`rizzdb-column`; ADR-0016, RFC 8.4)

New modules `sync.rs` (std/loom shim: `AtomicU64`, `AtomicUsize`, and `SetOnce<T>` =
`std::sync::OnceLock<T>`, under loom a `loom::sync::Mutex<Option<T>>`), `log.rs`, `runs.rs`,
`view.rs`, `generation.rs`. `delta.rs` (`DeltaStore`) stays, unchanged, as the test oracle
(`#[doc(hidden)] pub mod oracle`). `rizzdb-column` gets `loom` under
`[target.'cfg(loom)'.dependencies]`; the models live in `rizzdb-txn` (CI command unchanged).

```rust
/// Entries per chunk (N in production; tests and loom use 2–8).
pub const CHUNK_ENTRIES: usize = 1_024;

/// A fixed-size block of log entries, never reallocated. Slots are written once by the
/// single writer (Relaxed) before the root that covers them is published.
pub struct Chunk {
    row: Box<[AtomicU64]>,            // RowId.sequence (partition ZERO)
    ts: Box<[AtomicU64]>,             // commit_ts
    put: Box<[AtomicU64]>,            // bit per entry: 1 = row image, 0 = tombstone
    shadows: Box<[AtomicU64]>,        // bit per entry: the row had an older entry in this generation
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
    /// Per full chunk, the cumulative number of entries that shadow an older entry of their
    /// row (bit `shadows` in `Chunk`); see `reclaimable_at`.
    shadow_prefix: Arc<[u64]>,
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
    /// Replaces the contiguous slice `merged.inputs` of the runs if it is still present
    /// (`Arc::ptr_eq`) and the generation matches; O(runs). Returns whether it installed.
    pub fn install_merged_run(&mut self, merged: MergedRun) -> bool;
}

impl DeltaRoot {
    /// ADR-0007 merge: segment rows without a visible delta version in `(t0, ts]`, plus each
    /// row's newest such version unless a tombstone, plus the overlay; zone maps prune segment
    /// blocks only. Same output as `oracle::DeltaStore::merge_scan`.
    pub fn merge_scan(&self, ts: Timestamp, columns: &[usize],
        filter: Option<(usize, &ValueRange)>, overlay: &Overlay) -> (Batch, ScanStats);
    /// Values of `ids` (sorted) at `ts`; `None` if one is not visible (as the oracle).
    pub fn fetch(&self, ts: Timestamp, ids: &[RowId], columns: &[usize]) -> Option<Batch>;
    /// Entries with `ts ≤ t` (binary search: the log is in ts order).
    pub fn entries_at_or_below(&self, t: Timestamp) -> usize;
    /// Entries a rewrite at `h` would drop: entries whose shadowing successor has `ts ≤ h`,
    /// i.e. the `shadows` entries with `ts ≤ h` (each drops exactly its predecessor).
    /// O(log len + CHUNK_ENTRIES / 64): binary search, chunk prefix, popcount.
    pub fn reclaimable_at(&self, h: Timestamp) -> usize;
    /// The next merge of the tiered policy, if any (outside every lock).
    pub fn merge_runs(&self, policy: RunMergePolicy) -> Option<MergedRun>;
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
- **Runs, tiered merges.** A sealed run has tier 0 (N entries); a run of tier `t` holds about
  `F^t × N` entries (`RunMergePolicy { fan_in: F }`, default 4). Runs are kept in log order;
  whenever `F` adjacent runs have the same tier, the projection task merges them into one run
  of the next tier (outside every lock, O(entries merged)) and installs it under the commit
  section by replacing that contiguous slice (`Arc::ptr_eq` check, O(runs)). Each entry is
  merged O(log_F(len / N)) times, and the run count stays ≤ `(F − 1) × (tiers + 1)` plus the
  merges in flight (about 12 at 125 000 entries), instead of "merge everything when more than
  8". A fetch costs one binary search per run plus one pass over the tail.
- **Memory:** `AtomicU64` columns cost what `Vec<i64>` did; validity and tombstones are bits;
  overflow strings are stored once per generation. Reported by `rizzdb-memory` (item 8).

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
pub(crate) struct ProjectionWriter {
    shared: Arc<ProjectionShared>, delta: DeltaWriter, lower: Timestamp,
    /// Generation `g+1` of a swap between follower registration and install (below).
    follower: Option<(DeltaWriter, Timestamp /* its lower */, u64 /* epoch */)>,
}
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
| **Compact** at `T'` | `Engine::compact(p)`, or forced: `len > max(16 N, segment.len() / 8)` and `entries_at_or_below(H) ≥ len / 2` | built from the authority at `T'` | entries with `ts > T'`, re-encoded against the new dictionary | `max(T', old lower)` |
| **Rewrite** at `H` | GC, if `reclaimable_at(H) ≥ max(N, len / 2)` | the same `Arc<Segment>` | per row: newest entry `≤ H` (tombstones kept, ADR-0007) and every entry `> H`; new overflow arena | `max(old lower, H)` |

The rewrite trigger counts exactly what the rewrite would drop, so a horizon that creeps
forward re-triggers only once half the log is reclaimable again (each rewrite at least halves
the log), not on every GC pass.

`H` is the version horizon; `T' = max(H, t0)` of the current generation, pinned atomically by a
new registry call (a compaction cannot start below its own delta's `T0`, whose versions in
`(H, T0]` the old log does not hold):

```rust
impl SnapshotRegistry {
    /// Pins `max(min, version horizon)` (≤ `visible_ts`) under the registry lock.
    pub fn pin_at_or_above_horizon(this: &Arc<Self>, min: Timestamp, visible: &AtomicU64,
        kind: PinKind, clock: &dyn Clock) -> SnapshotPin;
}

// rizzdb_column::generation
pub enum SwapKind { Compact { segment: Arc<Segment> }, Rewrite }
pub struct GenerationBuild { /* new DeltaWriter, source generation, horizon, copied: usize */ }
#[derive(Debug)] pub struct Stale;          // the source generation is gone
impl GenerationBuild {
    /// Copies the retained entries of `from[..from.len]` (outside every lock).
    pub fn start(from: &DeltaRoot, horizon: Timestamp, kind: SwapKind, generation: u64,
        tail_bound: usize) -> Self;
    /// Copies `from[copied..from.len]`; returns the number copied.
    pub fn catch_up(&mut self, from: &DeltaRoot) -> Result<usize, Stale>;
    /// Entries the follower registration would copy from the live writer.
    pub fn remaining(&self, from: &DeltaWriter) -> Result<usize, Stale>;
    /// Under the commit section: copies the rest from the live writer and returns the
    /// follower, which from now on receives every append the live writer receives.
    pub fn into_follower(self, from: &DeltaWriter) -> Result<DeltaWriter, Stale>;
}
```

**Protocol** (projection task, or GC for a rewrite; under the projection's maintenance mutex,
which GC takes with `try_lock` and skips when busy):

1. Compact: `pin = pin_at_or_above_horizon(root.delta.segment.t0())`, `T' = pin.ts()`; build
   the segment from the authority at `T'` in chunks, checking `cancel_build` between chunks
   (cancelled → drop, see GC); drop the pin.
2. `root0 = rep.root.load()`; `build = GenerationBuild::start(&root0.delta, T', kind, g + 1)`.
3. Catch up outside the section: `n = build.catch_up(&rep.root.load().delta)?` until the last
   round copied ≤ N entries. Copying is faster than appending, so each round shrinks the gap;
   rounds are counted (`SyncStats::swap_rounds`, maximum reported) and the task yields between
   them, but there is no abandon limit.
4. **Register the follower** (commit section): `lifecycle == Attached`, `epoch` unchanged and
   `writer.delta.generation() == g`, else `Stale`. If `build.remaining(&writer.delta) > N`
   (commits arrived while the task waited for the mutex), release and go to 3. Else
   `writer.follower = Some(build.into_follower(&writer.delta)?)` (≤ N entries copied;
   `SyncStats::max_follower_tail`). From this commit on, `ProjectionWriter::apply` appends every
   version to the live delta **and** to the follower (published root unchanged: readers still
   use `g`). The follower append runs under its own `catch_unwind`: a panic there drops only
   the follower (retired; `SyncStats::followers_dropped`), the live generation and the commit
   are unaffected, and the swap is retried at a later task step. Registration and the
   handover attach use **maintenance priority** (below), so they cannot starve behind the
   unfair commit mutex. Between catch-up rounds the task releases and reacquires the
   projection's maintenance mutex, so run merges and GC rewrites (`try_lock`) are not blocked
   by a long catch-up (each round re-checks `epoch` and the source generation).
5. **Install** (next commit section the task takes, O(1)): if the follower is still registered
   and the epoch unchanged, `writer.delta = writer.follower.take()`, `writer.lower = new
   lower`, publish the root; the old root and old delta are retired. A disconnect drops the
   follower with the writer.

**Maintenance priority** (`EngineInner::maintenance_waiting: AtomicUsize` plus a
`Mutex<()>`/`Condvar` gate): a task about to take the commit mutex for a follower
registration or a handover attach increments the counter, takes the mutex, installs (≤ N),
decrements and notifies. A committer, before taking the commit mutex, checks the counter;
while it is nonzero it waits on the condvar up to `maintenance_priority_wait` (default 2 ms,
measured with the clock seam; `SimClock` tests advance the clock from the test thread and
notify the condvar through a test hook) and then proceeds regardless. So a waiting install
gets the mutex within one section plus at most the commits already queued, and commits are
delayed at most 2 ms (counted in `SyncStats::priority_waits`, reported in the latency runs).
This removes starvation of maintenance installs only; starvation **between writers** on the
unfair commit mutex (Phase 10 results) is unchanged and stays with the group-commit decision
on the user's host.

A follower doubles the per-commit append cost of that projection between steps 4 and 5 (one
task step). `SyncStats` counts swaps, rounds, registrations retried and installs. The
saturation test runs W = 16 unpaced writers and asserts that a requested compaction, a
forced rewrite and a handover attach each install within a bound derived from the protocol
(one catch-up round plus `maintenance_priority_wait` plus one section), not by luck: the test
also asserts `priority_waits > 0` and that registration took at most 2 attempts.

**Why a swap never uncovers a live snapshot:** every live pin is `≥` the version horizon at
any later time; the new lower bound is `max(T', old lower)` with `T' = max(H, t0)` (compact)
or `max(old lower, H)` (rewrite), and `H` was the version horizon when the swap began.
Readers that loaded the old root keep reading the old generation through their `Arc`
(excluded pins are handled by the read guard).

**Reclamation:** the old `ProjectionRoot`, `DeltaWriter` and segment are dropped by whoever
holds the last `Arc`: after the install, outside the commit mutex (retired list), or by the
last reader. No generation list is kept for derived projections.

### Index on a persistent root

```rust
// rizzdb_txn::pmap — persistent B+tree, fanout 16 (min 8), `Arc` nodes, path copying.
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

// rizzdb_txn::pbitmap — u64 set chunked by 2^16: one roaring container per chunk.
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
    pub bitmaps: PMap<Value, PBitmap>,           // superset (ADR-0008)
    pub dirty: PBitmap,                          // D (ADR-0008, Phase 7c)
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
    /// Per dirty row, the codes it may have bits for, as a sorted set (deduplicated): its
    /// value when it became dirty plus every value put since (bits of a clean row are
    /// exactly its latest value). Size ≤ the row's distinct values while dirty.
    dirty_values: BTreeMap<u64, BTreeSet<u32>>,
}
/// Value ↔ u32 code, per index. Codes are never freed: an index can intern at most
/// u32::MAX − 1 distinct values over its lifetime (a rebuild starts afresh); exceeding it is
/// an assertion, i.e. a disconnect (failure semantics).
pub(crate) struct ValueCodes { values: Vec<Value>, codes: HashMap<Value, u32> }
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
- **Per-row prune at `H`** (RFC 8.4 rule). Runs from GC, or from the index task when `|D| >
  max(4 096, bitmap rows / 8)`. The task loads `EngineInner::version_horizon: AtomicU64` fresh
  at the start of every pass (never a value cached from an earlier pass); GC stores there the
  horizon it last pruned the authority at, after that prune. `Authority::retained_values` also
  returns the authority's prune point at capture (`RetainedBatch::pruned_at`), and the install
  uses `H' = max(H, pruned_at)` for the "settled" and `dirty_since ≤ H'` rules. **Guarantee:**
  keep-sets are never interpreted below the authority's prune point (where chains were already
  shortened), and `H'` never exceeds a version horizon GC computed, so no live snapshot is
  below it. Both callers hold the index's maintenance mutex (GC by `try_lock`,
  skipping a busy index). One pass:
  1. batch: `root = rep.root.load()`; up to N `(ts, seq)` from `root.dirty_by_ts` with `ts ≤ H`
     after the cursor `(ts, seq, code)` (no lock);
  2. keep-sets: `Authority::retained_values(H, column, rows, N)` → `(C, prefix, keeps)`
     (authority hold ≤ N versions; unchanged from Phase 10);
  3. **install** (commit section): stop if `epoch` changed; `lower = max(lower, H)`; walk the
     prefix rows with `dirty_since[r] ≤ C` (rows changed after `C` are skipped: their
     keep-sets are stale) and, inside a row, its `dirty_values[r]` codes in order from the
     in-row cursor, while **codes handled ≤ N and containers copied ≤
     `PRUNE_INSTALL_CONTAINERS` (64, about 512 KiB)** (at least one code always): remove `r`
     from `bitmaps[v]` for every handled code not in its keep-set (all codes if the authority
     no longer holds `r`; none if its chain was not walked) and remove from `dirty_values[r]`
     **only those codes whose bits were removed**; codes in the keep-set stay in
     `dirty_values[r]` (their bits stay and a later pass must reconsider them). When the bound
     stops inside a row, the cursor records `(ts, seq, last code)` and the next install
     resumes there with a fresh keep-set (the row is reselected in step 1). **All codes
     handled** means: the in-row cursor reached the end of `dirty_values[r]` in this pass and
     `dirty_since[r]` is unchanged since the row's first install in this pass (a commit to the
     row in between restarts its cursor at the next pass). A row leaves `D` (and
     `dirty_by_ts`, `dirty_since`, `dirty_values`) only when all its codes were handled, it is
     settled or reclaimed, and `dirty_since[r] ≤ H`. Publish the root.
  4. GC releases the commit mutex and yields (`std::thread::yield_now`) between installs.
  The O(distinct values) batch intersection of Phase 10 is gone: the install touches only the
  bits it removes, and a hot row with 50 000 distinct values is pruned across about 780
  installs (each removal from a distinct value's bitmap copies one container, so the
  64-container bound, not the 1 024-code bound, limits each install; work-bound test). `SyncStats` records codes and containers (and bytes)
  copied per install, maximum and histogram; the latency run reports the commit-mutex wait
  attributable to GC installs (waits that overlap a GC-held section).
- Indexes keep no generations: a prune publishes a new root like a commit.

### GC (Phase 11)

`gc()` keeps steps 1–4 of Phase 10 (horizons, budget loop, conflict horizon, authority prune);
after the authority prune it stores the version horizon in `EngineInner::version_horizon`
(`fetch_max`, Release), then:

- **indexes:** the per-row prune passes above (GC mutex → index maintenance mutex
  (`try_lock`) → commit mutex is a new edge; GC's installs never touch the recent-change
  table, ADR-0017 amendment 6 stays true);
- **projections:** a rewrite per attached projection whose rule holds (maintenance mutex by
  `try_lock`);
- **cancellation (asynchronous):** in the budget loop, `cancel_compactions` sets `cancel_build`
  on projections whose compaction pin is older than the read-only guarantee or holds the
  horizon over budget. It returns, and `RetentionStats::cancelled_compactions` counts, only
  `false → true` transitions (`swap`), so a build that has not yet seen its flag is not
  counted twice. GC does **not** wait under the GC mutex for the build to drop its pin: the
  loop treats a newly set flag as "nothing more to do this pass" and ends; the build checks
  the flag between chunks and drops its pin, and the horizon advances on the **next** GC pass.
  This deviates from Phase 10, where cancelling a `Pending` compaction dropped its pin
  synchronously inside the loop (`Pending` and its pin between task steps are gone: the pin
  exists only while a compaction build runs). Test: over budget with a compaction build parked
  at a chunk boundary, pass 1 sets the flag (count 1, horizon unchanged), the build resumes and
  cancels, pass 2 advances the horizon (count still 1).

### Lock order (complete, Phase 11)

checkpoint mutex → commit mutex → store lock → authority lock; commit mutex → root cell
(leaf); GC mutex → representation maintenance mutex (`try_lock`, projections and indexes) →
commit mutex; GC mutex →
registry, authority (one at a time, released before the commit mutex); representation
maintenance mutex → commit mutex (handover, swaps, run-merge installs). Leaves: registry lock,
subscription queues, root cells, projection and index map locks. Readers take only leaves.
`ProjectionState`'s and `IndexState`'s `RwLock`s are removed.

### Lock-hold invariant (ADR-0019 as amended)

- The **exempt-work table is empty**: `Timed::exempt_work`, `LockStatsSnapshot::max_exempt_work`
  and their call sites are deleted (the five rows: compaction finish, slot compaction, scan
  merge and fetch under one hold, copy-on-write clones, prune intersection).
- `Projection` and `Index` lock classes now time root-cell holds only (O(1), no work). The
  Phase 10 "known gap" (a large record pumped in one hold counted as 1) is gone: catch-up
  applies to private state, and the attach copies ≤ N records under the section.
- **Commit-section installs** are outside the invariant (ADR-0019: the commit section,
  including tails of at most N it copies) but bounded deterministically, recorded in
  `SyncStats` and asserted by the work-bound test: `max_attach_records`, `max_follower_tail`
  (entries; the swap install itself is O(1)), `max_seal` (entries sorted), `max_run_install`
  (runs replaced), `max_prune_install` (codes handled), each ≤ N (`work_batch`), and
  `max_prune_containers` ≤ `PRUNE_INSTALL_CONTAINERS`.
- Item units unchanged otherwise (ADR-0019 amendment 1).

### Dependencies

**No new dependency.** The persistent map is in-house (`PMap`, about 400 lines with tests):

- `im`/`imbl` and `rpds` (persistent ordered maps) are MPL-2.0 while RizzDB's license is not yet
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

ADR-0016 is accepted with these clarifications (recorded in its `Amendments` section in the
approval commit):

1. **Single writer under the commit mutex:** the writer state of synchronous representations
   lives in the commit section; background work installs through commit-section steps of at
   most N items (handover tail, follower catch-up tail, tail seal, run-merge install, prune
   install).
2. **Tail sealing by the writer:** the tail is sorted into a run by the writer when it reaches
   N entries (deterministic bound for readers, no coordination); tiered run merges run in the
   background and install in O(runs).
3. **Swaps at the version horizon, through a follower:** compactions pin `max(version
   horizon, T0)` and rewrites (the delta prune) use the horizon, so no swap uncovers a live
   snapshot; the new generation becomes a synchronous follower (the handover's attach
   mechanism) and the swap installs in O(1), so swaps cannot starve under sustained writes;
   derived projections keep one generation in the root.
4. **`applied_through` is an atomic beside the root**, stored after the root it covers;
   unrelated commits advance it without a new root.
5. **Index old values from a writer-side latest-value table** (4 B per row) and per-dirty-row
   value lists, so the per-row prune touches only the bits it removes.
6. **Root cell** = `Mutex<Arc<T>>` held for a clone or swap; retired roots are dropped outside
   the commit mutex.
7. **Lifecycle** `Registered → Building → CatchingUp → Attached`, `Disconnected → Registered`,
   `Failed` after `max_rebuilds` consecutive failed attempts (with backoff); only `Attached`
   answers queries; attach stores the lifecycle before `applied`; a disconnect publishes an
   empty root.
8. **Fresh-snapshot coverage is guaranteed while `Attached`** (narrowing P1 exit criterion
   3): during a rebuild after a disconnect, forced queries wait up to `reattach_wait` for the
   re-attach and then return `NotCovered`; snapshots below the lower bound are not covered
   (P0 rule).
9. **Compaction cancellation is asynchronous:** GC sets a flag and the horizon advances on its
   next pass (deviation from Phase 10's synchronous cancellation of `Pending`).
10. **Maintenance priority:** follower registrations and handover attaches signal a waiting
    install; committers wait at most `maintenance_priority_wait` (2 ms) before taking the
    commit mutex, so these installs cannot starve (writer-vs-writer fairness is unchanged).
11. **Empty root:** a disconnect stores `Disconnected`, then publishes `Root::Empty`, which is
    never covered, so the failed generation's memory is released.

ADR-0019's Phase 10 amendment 3 (exempt work) is closed: every row is removed and the
`Projection` and `Index` targets apply (noted in its amendments at phase close, item 8).

## Test plan

| Test | Kind | Proves |
| --- | --- | --- |
| `PMap` vs `BTreeMap` (insert, remove, update, range; random sizes 0–5 000, fanout edge cases); after `clone` + one mutation, nodes copied ≤ depth × fanout and the clone unchanged | proptest | 4 |
| `PMap` structural invariants checked after **every** operation in the proptests (`check_invariants`, test-only): keys strictly sorted within and across nodes, separator keys correct, every non-root node between 8 and 16 entries, uniform leaf depth, cached `len` equal to the count | proptest | 4 |
| `PBitmap` vs `RoaringTreemap` (random u64 sets around chunk boundaries, including removing the last value of a chunk: the chunk leaves the map, `len` stays exact); one insert into a shared bitmap clones exactly one container | proptest | 4 |
| `DeltaRoot` vs `oracle::DeltaStore`: random histories (puts, tombstones, Text with and without overflow, Json, NULLs), `chunk_entries` and `tail_bound` ∈ 1..=8, tiered run merges at random points; `merge_scan` (with filters and overlays) and `fetch` equal at every `T` in coverage; run count within the tiered bound | proptest | 3 |
| Generation build: `start` + `catch_up` + `into_follower` + follower appends at random split points vs the oracle's `after(T')` (compact) and `prune(H)` (rewrite); `Stale` on a changed generation; `entries_at_or_below`; `reclaimable_at(H)` equals the number of entries the oracle's `prune(H)` drops | proptest | 3, 7 |
| Rewrite trigger: horizon advancing by one commit per GC pass over a hot row does not rewrite on every pass (rewrites ≤ log2 of the entries appended) | unit | 7 |
| A root loaded before 100 appends, a seal, a run merge and a swap still answers as before | unit | 2, 3 |
| Index: superset and exactness outside D after every commit and every prune install, at every pinned snapshot; D equals the P0 rule after complete passes without concurrent commits; `dirty_values` and `latest` agree with the authority (port of `per_row_prune_matches_p0_dirty_set`, `index_differential.rs`) | differential | 4 |
| A row changed after its keep-set capture is skipped by the install (deterministic; must fail with the `dirty_since ≤ C` check removed) | unit | 4 |
| Unsettled across two passes: a row with versions `a` (≤ H₁), `b`, `c` (> H₁) is pruned at H₁ (bits `a` removed, `b`, `c` kept, codes `b`, `c` stay in `dirty_values`), then GC at H₂ ≥ ts(`c`) removes `b` and settles the row; superset and exactness after each pass (must fail if kept codes are dropped at H₁) | differential | 4 |
| Hot row: one row updated through 50 000 distinct indexed values under an old pin, then the pin released and GC run: every install ≤ N codes and ≤ `PRUNE_INSTALL_CONTAINERS` containers, the row stays in D until its last code is handled, superset and exactness hold after every install, D and the bitmaps equal the P0 rule at the end (in `work_bound.rs` and as a unit test with `work_batch = 7`) | CI / unit | 4, 8 |
| `ValueCodes` capacity: a test-only cap of 4 codes makes the fifth distinct value disconnect the index (failure path), not poison | unit | 5 |
| Fresh-snapshot coverage: model differential suite (`tests/differential.rs`) and query differential run forced column and index queries at `begin_read_only()` right after each commit, without waiting; 0 `NotCovered` | differential | 1 |
| Stress: 4 writers, 4 forced readers, GC every few ms, explicit compactions, forced rewrites (`work_batch = 7`), run merges, checkpoints; every forced read succeeds and equals the authority at its snapshot | stress | 1, 7 |
| Parked reader: holds a projection root and an index root while 10 000 commits, GC, a compaction and a rewrite complete; commit latency unaffected (no wait on any lock the reader holds — asserted by the lock statistics' wait times of `Projection`/`Index` being only root-cell waits ≤ 1 hold) | integration | 2 |
| Framework (item 5a, test-only `SyncWriter` that records what it applied): applies in commit order, `applied` advances on unrelated commits and DDL, a panic in `apply` disconnects only that writer, the retired list is dropped after the commit mutex (a `Drop` that asserts the mutex is free) | unit | 5 |
| Panic injection (`inject_rep_panic`) for a projection and an index: commit `Ok`, `poisoned() == false`, other representations and the authority exact, failed one `Disconnected` with an empty root (`Weak` to the old generation dead once readers drop it) → forced query waits `reattach_wait` (`SimClock`) then `NotCovered`, automatic falls back → rebuilt → exact; an injected authority panic poisons | integration | 5 |
| Rebuild backoff: a build that panics on every attempt (hook) backs off `10, 20, 40, 80` ms (`SimClock`) and is `Failed` after 5; forced queries on `Failed` return `NotCovered` at once; `rebuild_index` clears it | integration (`SimClock`) | 5 |
| Handover: commits on 3 threads during a build with `work_batch = 3`; attach tail ≤ 3 records; attach retried when the queue is longer; subscription overflow restarts the build; `rebuild_index` during catch-up aborts the attach; reopen attaches every representation | integration | 6 |
| Swaps: compaction and rewrite with commits between every catch-up round and between follower registration and install (deterministic hooks); follower tail ≤ N; the follower holds every append made while registered; no live pin loses coverage; new lower `max(T', old lower)`; `Weak` to the old generation is dead after the last reader drops its root | integration | 7 |
| Swap under saturation: W = 16 unpaced writers on one table (real threads, std mutex), a requested compaction and a forced rewrite both install within 10 s; `max_follower_tail ≤ N` | integration | 7 |
| Compaction cancellation (asynchronous): over budget with a compaction build parked at a chunk boundary (hook), GC pass 1 sets the flag (`cancelled_compactions = 1`, horizon unchanged, GC returns without waiting), the build cancels, pass 2 advances the horizon, a third pass does not count again (`SimClock`) | integration (`SimClock`) | 7 |
| Work bound (`tests/work_bound.rs`): Phase 10 workload plus rewrites, tiered run merges, a handover under commits and the hot-row prune; `max_work ≤ 1 024` all classes but `Commit`; every `SyncStats` maximum ≤ N (codes, entries, records, runs) and containers ≤ `PRUNE_INSTALL_CONTAINERS`, each ≥ 1 (exercised); with `work_batch = 7`, ≤ 7 | CI | 8 |
| Existing suites, crash loop (20/20), process-kill test, 10-minute correctness run | existing | 11 |
| Latency runs (default and `--maintenance heavy`) | manual / nightly | 9 |

**Loom models** (`--cfg loom`, in `rizzdb-txn`, through the shims; tiny chunks, `N = 2`). Each
lists the change that must make it fail, checked once by hand:

- `loom_delta_append_is_published_whole` — writer appends a two-entry commit (crossing a chunk
  boundary) and seals; reader loads the root and scans at `T`: sees all or none of the commit,
  never an unset slot. *Fails if the root is published before the slots are written.*
- `loom_fresh_snapshot_is_covered` — commit: authority apply, representation apply + root,
  `applied`, `visible_ts`; reader: pin, `covered()`. Never `NotCovered`. *Fails with `applied`
  stored before the root, or `visible_ts` before `applied`.*
- `loom_generation_swap_loses_no_append` — writer commits two appends; swapper builds `g+1`,
  catches up, registers it as a follower and installs, both under the modelled commit mutex;
  reader at a pinned `T`: same answer before and after the swap, and the final writer holds
  every append exactly once. *Fails if registration skips the `remaining` copy, or if
  `apply` does not append to the follower.*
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
- `loom_reattach_never_mixes_roots` — disconnect (`Disconnected`, `Empty`) → `request_rebuild`
  → re-attach of a rebuilt root with the reused `applied` atomic, against readers (`applied`,
  root, `lifecycle`) placed before, between and after each store of both the disconnect and
  the re-attach: every reader gets an exact answer from one `Live` root or `NotCovered`, never
  `Empty` claimed as covered nor the new `applied` with the old root. *Fails with `applied`
  stored before `lifecycle` (or before the root) at attach, or with `covered()` accepting
  `Empty`.*
- The read-guard model `loom_excluded_reader_never_sees_pruned_representations` moves (item 5a)
  to its own module `src/loom_read_guard/mod.rs` with a shared harness; item 6 adds
  `src/loom_read_guard/projection.rs` (root loads against a rewrite install) and item 7
  `src/loom_read_guard/index.rs` (against a prune install), so the two items do not edit the
  same file.

**Latency run** (`rizzdb-experiment latency --seconds 60 --lock-stats 1`, the Phase 10
configuration: `SimVfs`, 1 M rows, 1 000 commits/s, 2 read-only readers with point reads,
forced index facet counts and forced column aggregates, GC every 100 ms, compaction and
checkpoint every 10 s, shadow validator drained every 100 ms). The harness waits until every
representation is `Attached` before measuring. New outputs: refusals per forced path (target
0); `Commit` hold p50/p99/p99.9 and mean, with the synchronous-apply share (ns per mutation per
projection and per index, `lock_stats` only); index nodes and containers copied per commit;
`SyncStats` maxima and counts (seals, run merges per tier, swaps, rounds, follower
registrations retried, prune installs with codes and containers/bytes copied); commit-mutex
wait p99/p99.9 attributable to maintenance installs (GC prune installs, follower
registrations, run-merge installs; a wait counts when the section it waited for was held by
maintenance); `|D|` p99 and recheck volume per facet count; the Phase 10 figures beside the
new ones. A control run without representations attributes the commit-latency delta (Phase 10
retro).

**Heavy-maintenance latency run** (`--maintenance heavy`, otherwise identical): a forced
rewrite of the projection every second (hot keys: 10 % of updates go to 100 rows, so the
rewrite rule fires), a compaction every second, an index prune pass every 100 ms over a dirty
set kept above 10 000 rows. Same targets (p99.9 hold ≤ 1 ms per class but `Commit`,
single-row `commit()` p99 ≤ 5 ms, 0 refusals); reports commit p99/p99.9 in windows with and
without a follower registered or a prune install in progress.

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **Single writer under the commit mutex** for every published change of a synchronous
   representation, rather than a second per-representation writer lock: one serialization
   point, no lock order between commits and maintenance beyond "maintenance mutex → commit
   mutex", and installs bounded by N like the swap tail ADR-0019 already exempts.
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
   removal, which the append-only log does not allow; triggered by the exact number of
   entries it would drop (`reclaimable_at(H)`, entries whose shadowing successor has `ts ≤
   H`), so it neither repeats while the horizon is stuck nor while it creeps (review 1,
   finding 4).
7. **Writer-side latest-value table** (4 B per row) for the index instead of an authority read
   at prepare time (which would race DDL and add a read per mutation) or the Phase 10 batch
   intersection (O(distinct values) per hold).
8. **`dirty_by_ts` published in the root** so prune batches are selected without the commit
   section; `dirty_since` and `dirty_values` stay writer-private.
9. **In-house `PMap`**, no new dependency (license, observability; see Dependencies).
10. **`PBitmap` chunks of 2^16** sharing one-container `RoaringBitmap`s: a commit copies at most
    one 8 KiB container per touched value and one for D (RFC 8.4 cost model).
11. **Swaps through a synchronous follower** (review 1, finding 2): once a generation build is
    within N entries, it is registered as a follower that every commit appends to, and the
    swap installs in O(1). This replaces "8 rounds, then abandon", which starved under
    sustained writes on the unfair commit mutex; it reuses the handover's attach mechanism.
12. **Panic semantics need `panic = "unwind"`**; under `abort` the process restarts and recovery
    rebuilds, which is documented rather than prevented.
13. **The attach bound counts records** (ADR-0019 item for handover) and the swap bound counts
    log entries (stricter: a record may hold many).
14. **GC runs index prunes and projection rewrites inline** (deterministic tests, Phase 10
    style); compactions, run merges, size-triggered prunes and handovers run in the
    representation's task.
15. **`Pending` compactions removed**: a compaction pin lives only during its build within one
    task step; cancellation becomes a flag the build checks between chunks, counted on
    `false → true` only, effective on the next GC pass (review 1, finding 3).
16. **Loom models stay in `rizzdb-txn`** (CI command unchanged); `rizzdb-column` gets a loom shim
    and a `cfg(loom)` dependency so the models drive the real log types.
17. **Narrowed fresh-snapshot guarantee** (review 1, finding 5): never `NotCovered` while
    `Attached`; during a rebuild forced queries wait up to `reattach_wait` (100 ms), then
    `NotCovered`; rebuilds back off (10 ms doubling) and stop at `Failed` after 5 attempts.
    Making a rebuilt representation cover every snapshot immediately would need old
    generations kept across a disconnect, which contradicts releasing the failed state.
18. **Projections and indexes stay asynchronous until items 6 and 7** (review 1, finding 6):
    the framework and the handover are tested with a test-only writer, so no interim state
    puts commits behind representation `RwLock`s.
19. **Prune installs bounded in codes and containers** (N codes, 64 containers ≈ 512 KiB),
    with in-row cursors for rows with many values; GC yields between installs (review 1,
    findings 1 and 8).
20. **Tiered run merges** (fan-in 4) instead of "merge everything above 8 runs", so each entry
    is merged O(log) times (review 1, finding 9).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-11/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `PMap` (persistent B+tree) and `PBitmap` (new files `rizzdb-txn/src/pmap.rs`, `pbitmap.rs`); copy counters; test-only `check_invariants`; proptests vs `BTreeMap`/`RoaringTreemap` | Part of exit criterion 4 | — | Reviewed | 4696ea9 |
| 2 | Delta log in `rizzdb-column`: `sync.rs` shim (+ `cfg(loom)` dependency), `Chunk` (with `shadows` bits), `Arena`, `DeltaWriter` with sealing, `SortedRun`, `DeltaRoot` reads (`merge_scan`, `fetch`, shared `merge_segment`), `reclaimable_at`, tiered `merge_runs`/`install_merged_run`; `DeltaStore` moved to `oracle`; proptests vs the oracle | Exit criterion 3 (without swaps) | — | Reviewed | cd5beb6 |
| 3 | Generation build (`rizzdb-column/src/generation.rs`): `GenerationBuild` start/catch-up/`into_follower` for compact and rewrite, text re-encoding, `Stale`; proptests | Part of exit criteria 3, 7 | 2 | Reviewed | 952bd11 |
| 4 | Read-path split, no behavior change: projection and index read paths of `txn.rs` move to `impl Txn` blocks in `projection.rs` and `index.rs`; GC's representation steps behind `prune_projections`/`prune_indexes` | Existing tests unchanged | — | Reviewed | c1b803d |
| 5a | Synchronous framework, failure semantics: `root.rs` (`RootCell`, `RepShared`, new `Lifecycle` incl. `Failed`), `synchronous.rs` (`SyncWriter` trait objects, `SyncReps` in `CommitSection`, `catch_unwind`, disconnect with empty root, `Retired` dropped after the mutex), `PoisonOnUnwind`, `SyncStats`, framework config (`inject_rep_panic`, `reattach_wait`, `rebuild_backoff`, `max_rebuilds`); read-guard loom model moved to `src/loom_read_guard/`; tested with a test-only `SyncWriter`; projections and indexes stay asynchronous; loom `fresh_snapshot_is_covered`, `disconnect_never_claims_coverage` | Exit criterion 5 (framework part) | 4 | Reviewed | 32463dc, 2d7b021 |
| 5b | Handover, generic over a `SyncBuild` trait (build at `Tb`, catch up outside, attach ≤ N with the lifecycle-before-`applied` order), backoff and `Failed`, the bounded re-attach wait for forced queries; tested with the test-only writer; loom `handover_attach_misses_no_commit`, `reattach_never_mixes_roots` | Exit criterion 6 (framework part) | 5a | Reviewed | 5b9f66b, 2d7b021 |
| 6 | Projections switch to synchronous on the delta log: `ProjectionShared`/`ProjectionWriter` (a `SyncWriter` + `SyncBuild`), root reads, tiered run merges in the task, compaction and rewrite swaps with follower registration and O(1) install, `reclaimable_at` rewrite trigger, `pin_at_or_above_horizon`, `EngineInner::version_horizon` (set by `gc()`), asynchronous cancellation flag, `Pending` removed, projection config (compaction threshold, `RunMergePolicy`), projection exempt work removed; fresh-snapshot differential (column), panic injection, swap, saturation, cancellation, reclamation and parked-reader tests; loom `delta_append_is_published_whole`, `generation_swap_loses_no_append`, `loom_read_guard/projection.rs` | Exit criteria 1, 2, 3, 5, 6, 7 (projections) | 3, 5b | Reviewed | f4eb227, 4ae6d0d, 6ddf16f |
| 7 | Indexes switch to synchronous on the persistent root: `IndexRoot`, `IndexShared`, `IndexWriter` (`ValueCodes`, `LatestValues`, sorted-set `dirty_values`), per-row prune (root batch, keep-sets, install ≤ N codes and ≤ 64 containers with in-row cursor), GC through the index maintenance mutex (`try_lock`) with yields, size-triggered prune at the fresh `version_horizon`, index exempt work removed; fresh-snapshot differential (index), panic injection, differential port, skip and hot-row tests, parked reader; loom `index_root_capture_is_atomic`, `per_row_prune_skips_rows_changed_after_capture`, `loom_read_guard/index.rs` | Exit criteria 1, 2, 4, 5, 6 (index) | 1, 5b; 6 for `version_horizon` | Reviewed | 49d82f3, 3658c33, 5dd5a21, 6ddf16f |
| 8 | Lock-hold invariant and measurement: `exempt_work` API removed; `work_bound.rs` with `SyncStats` maxima (incl. hot row); stress test; both latency runs with outputs and control run; memory figure (`rizzdb-memory`); crash loop, process-kill test, 10-minute correctness run; `docs/archive/experiments/phase-11-results.md`; ADR-0016/ADR-0019 amendment notes | Exit criteria 8, 9, 10, 11 | 6, 7 | Reviewed | 4f57745, 477b3de, 9c73c92 |

**Parallelism** (file-disjoint sets; the review gate of development process step 3 still
reviews items one at a time in the table's order):

- **1, 2 and 4** in parallel: new `pmap.rs`/`pbitmap.rs` plus one `mod` line in `lib.rs`;
  `rizzdb-column` only; `txn.rs`/`projection.rs`/`index.rs`.
- **3** beside 4, 5a and 5b once 2 is done (`rizzdb-column/src/generation.rs` only).
- **5a → 5b** are sequential (same files: `root.rs`, `synchronous.rs`, `lib.rs`).
- **6 and 7** in parallel after 5b: `SyncReps` holds trait objects and the read-guard models
  live in separate files, so 6 touches `projection.rs`, `rizzdb-column`,
  `loom_read_guard/projection.rs`, `registry.rs` and `gc()`'s projection step; 7 touches
  `index.rs`, `pmap.rs`, `pbitmap.rs`, `loom_read_guard/index.rs`. The one shared edit is
  `EngineInner::version_horizon` (owned by item 6, two lines in `lib.rs`); item 7's
  size-triggered prune is its last commit and lands after 6. Both add their own config fields
  to `EngineConfig` (adjacent lines; a trivial rebase). Both also add cases to
  `tests/differential.rs` (fresh-snapshot forced queries) and to the panic-injection test:
  each item adds **separate test functions** (`..._projection`, `..._index`) and the second
  to land rebases on conflict.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Item 1** (decided by agent judgment (delegated 2026-11-02)):

- Copy counters are cumulative; callers diff them around a mutation.
- `update` mutates in place for a present key and inserts on `Some(v)` for an absent one,
  copying nothing for an absent key; removing or updating an absent key and a duplicate
  `PBitmap` insert copy nothing.
- The clone-copy test asserts at most 2 × height nodes copied by one mutation of a clone.
- Nodes use `std::sync::Arc` (immutable once published; they reach readers only through the
  root cell).
- Separator keys are lower bounds and are not rewritten on removal.
- An inverted `range` yields nothing.
- `#![allow(dead_code)]` in both files until item 7 uses them.

**Items 2–3** (decided by agent judgment (delegated 2026-11-02)):

- `Chunk`, `ChunkColumn` and `Arena` are crate-private.
- The segment merge shared with the oracle lives in a private `merge.rs` (`merge_segment`
  generic over `Stored`); `Overlay` and `ScanStats` moved there and are still exported.
- `SortedRun` carries its tier.
- An overflow text code is the dictionary length plus an index into one arena shared by all
  text columns.
- Reads ignore entries at or below `t0`, as the oracle does.
- One loom smoke model lives in `rizzdb-column`; the publication models stay with items 6
  and 7.
- `GenerationBuild::catch_up` returns the entries handled.
- An entry at or below the horizon arriving after `start` is kept by a rewrite and skipped by
  a compaction (exact; the protocol never produces it). The follower keeps the source chunk
  size. `Stale` implements `Display` and `Error`.
- The old `DeltaStore` is the oracle at `rizzdb_column::oracle`, still re-exported
  (`#[doc(hidden)]`) at the crate root until item 6 drops it.
- **Against the test plan's claim:** the creeping-horizon test's bound "rewrites ≤ log2 of the
  entries appended" holds only with cold inserts; a hot row alone gives about entries / N
  rewrites (each rewrite drops all but one entry of the row, so the log only refills to N).

**Item 4** (read-path split; each point decided by agent judgment (delegated 2026-11-02)):

- The public `Txn` methods (the read-guard wrappers and their docs) stay in `txn.rs`; their
  `*_unguarded` bodies and helpers moved unchanged into `impl Txn<'_>` blocks in
  `projection.rs` (`projection_query`, `overlay_projected`, `projected_overlay`,
  `scan_positions`, `fetch_from_projections`, ...) and `index.rs` (`index_query`,
  `index_capture`, `committed_matches`, `fetch_from_store`, facet counts, scan references,
  `merge_by_id`, `merge_batch`, `facets`). `Txn`'s `engine`, `pin`, `snapshot` and `writes`,
  `WriteOp` and `overlay` became `pub(crate)` for that.
- The index scan's "does a projection cover this snapshot" check is
  `Txn::projection_covers` in `projection.rs`, so item 6 changes projection reads without
  touching `index.rs`.
- GC's representation steps were already `prune_projections`/`prune_indexes`; the pending
  compaction cancellation (`cancel_compactions`) moved beside them into `projection.rs`, so
  item 6's asynchronous cancellation edits only the call sites in `gc()`.

**Item 5a** (synchronous framework; each point decided by agent judgment (delegated
2026-11-02)):

- `RepShared<T>` is `{ root: RootCell<Root<T>>, ctl: RepControl }` and derefs to
  `RepControl` (`applied`, `lifecycle`, `epoch`, `rebuilds`, plus `retry_at`, the backoff
  deadline used by item 5b), so the handover and the commit section work on the
  type-erased control part. `covered()` returns a `LiveRoot<T>` (an `Arc<Root<T>>` known to be
  `Live`, dereferencing to `T`). `RepShared::{attach, disconnect, reset}` implement the store
  orders of the spec; `disconnect` counts a failed attempt (`rebuilds += 1`), `reset` (a
  rebuild request) does not, except that it gives a `Failed` representation a fresh set of
  attempts. `changed` is a std `Mutex`/`Condvar` (no loom model waits on it; held only for a
  check or a notify); `covered_or_wait` (the forced-query wait) is in place for item 5b.
- `SyncWriter` gains `control()`, `apply_private` (private apply, no publication: the
  handover catch-up and attach tail), `publish` and `attach`; `apply` is the provided
  `apply_private` + `publish`. `SyncReps::{insert, retire, get_mut, contains, take_retired}`
  serve the handover and the installs of items 6 and 7.
- `inject_rep_panic` is honored through a thread-local flag `SyncReps::apply` sets around the
  hooked writer's apply; writers call `synchronous::injection_point()` at their halfway point
  (the test writer does). A second hidden hook, `EngineConfig::inject_authority_panic:
  Option<Timestamp>`, panics in the authority apply for the poisoning test.
- `PoisonOnUnwind` wraps the whole publication phase of a commit and of DDL (authority apply,
  synchronous apply, subscription push, `visible_ts`): representation applies catch their own
  unwinds, so only the authority or the publication itself can reach it.
- `CommitGuard` holds the timed guard and the section flag as `Option`s; its `Drop` takes
  `sync.retired`, releases the mutex, then the flag, then drops what was retired.
- `SyncStats` has `disconnects` only; later items add their counters. `root.rs` and
  `synchronous.rs` carry `#![allow(dead_code)]` until items 6 and 7 add production writers.
- The read-guard model moved to `src/loom_read_guard/mod.rs` with the harness `Guarded`
  (pin, exclude-then-horizon, enter/read/leave) and `exact_or_too_old`; it reuses the index
  loom fixtures (`index::loom_tests::{setup, commit, T}` and `IndexState::pump` became
  `pub(crate)`).
- `loom_fresh_snapshot_is_covered` also reads at the loaded `applied` (as `read_at` may):
  a reader that starts from `visible_ts` cannot observe `applied` stored before the root,
  because `visible_ts` is stored after both. Must-fail checks by hand: the model fails with
  `applied` advanced before the writers apply, and with `visible_ts` stored before the
  synchronous apply; `loom_disconnect_never_claims_coverage` fails with `applied` advanced
  before the apply's result is known.

**Item 5b** (handover; each point decided by agent judgment (delegated 2026-11-02)):

- The handover lives in `handover.rs`: `SyncBuild { rep, control, build(engine, Tb),
  before_attach (test hook) }`, `EngineInner::handover_step(&dyn SyncBuild) -> Step` (the task
  step; the caller holds the maintenance mutex), the shared steps `catch_up` and `try_attach`
  (also driven by the loom model with a modelled commit section; `lib::publish_to` is the
  section's subscription push, shared likewise), and `EngineInner::request_sync_rebuild`
  (commit section: retire the writer, `RepShared::reset`). Items 6 and 7 call
  `handover_step` from `maintain_locked`.
- One attempt runs steps 1–5 within one task step (the catch-up loops until at most N
  records are behind; a retried attach goes back to it). A restart (subscription overflow, or
  an epoch change after the build, during the catch-up or at the attach) is counted in
  `SyncStats::build_restarts` and puts the lifecycle back to `Registered` for the next step.
- Failures: a disconnect counts itself (`rebuilds += 1` in `RepShared::disconnect`); a panic
  in the build, the catch-up or the attach tail is a failed attempt (`build_failures`). After
  the `k`-th consecutive failure the task stores `retry_at = now + rebuild_backoff × 2^(k−1)`
  (clock seam) and `Registered`, or `Failed` once `k ≥ max_rebuilds`; a step before
  `retry_at` is `Idle` (no sleep inside the step, so `SimClock` tests drive it). A successful
  attach resets `rebuilds` and `retry_at`.
- Maintenance priority is implemented here (the handover attach uses it; item 6 reuses it for
  follower registration): `EngineInner::maintenance_section()` and
  `committer_section()` (used by `Txn::commit` and the three DDL calls), the counter
  `maintenance_waiting`, a std `Mutex`/`Condvar` gate, `EngineConfig::
  maintenance_priority_wait` (2 ms) and `SyncStats::priority_waits`. The counter is
  decremented as soon as the install holds the mutex.
- The forced-query wait is `RepShared::covered_or_wait(locks, ts, clock, reattach_wait)`;
  items 6 and 7 call it on their forced paths.
- `SyncStats` gains `failed`, `build_failures`, `build_restarts`, `attaches`,
  `attach_retries`, `max_attach_records` and `priority_waits`.
- The test writer's root now holds the table's rows at `Tb` plus a log of mutations, so a
  rebuilt representation is compared with the authority at every snapshot of its coverage.
  The "reopen attaches every representation" case of the handover test needs engine-owned
  representations and moves to items 6 and 7.
- Must-fail checks by hand: `loom_handover_attach_misses_no_commit` fails when the attach does
  not apply the queued tail; `loom_reattach_never_mixes_roots` fails with `applied` stored
  before the root at attach only if the disconnect and the reset also leave the old root in
  place: each protection (the store order, the empty root) alone keeps it passing, so the
  model cannot fail on either one alone. "`covered()` accepting `Empty`" cannot be expressed
  (an `Empty` root has no state to answer from: `LiveRoot` is constructed from `Live` only).

**Item 6** (synchronous projections; each point decided by agent judgment (delegated
2026-11-02)):

- `ProjectionShared` holds `def`, `types`, `rep: RepShared<ProjectionRoot>`, the
  `compact_requested` and `cancel_build` flags, the running compaction build's pin (age and
  timestamp, for GC's cancellation rule) and a generation counter: generation numbers are
  unique per projection for its lifetime (never restarted by rebuilds or disconnects), which
  resolves code-review note 6 on `Stale`. `ProjectionRoot` also carries `from_compaction`
  (statistics). Readers use `RepShared::covered`; `RepShared::{coverage, attached_root}` were
  added for accessors and maintenance.
- Chunks hold `min(CHUNK_ENTRIES, work_batch)` entries and the tail seals at `work_batch`
  entries. New `EngineConfig` fields: `run_merge_policy` (fan-in 4) and
  `compaction_threshold` (16 × 1 024; the forced rule also needs `len > segment rows / 8`
  and half the entries at or below the version horizon). `pump_batch` is unused and kept.
- One task step: the handover until `Attached`, then all due run merges (one commit-section
  install each, plain priority), then a compaction if requested or due. A compaction's request
  flag is taken at the start and set again if the swap is abandoned (stale, rebuilt, follower
  dropped); a cancelled compaction is not re-requested, and the forced rule waits until the
  horizon passed the cancelled pin.
- Swaps run in one call: build, catch-up rounds, registration (maintenance priority, retried
  while more than N entries are behind), then the O(1) install in a second maintenance-priority
  section (the spec gives priority to the registration only; the install uses it as well so it
  cannot starve under saturation either). **Deviation:** the maintenance mutex is **not**
  released between catch-up rounds, and no run merge runs between rounds: the only other taker
  of the mutex is GC's rewrite, which would make the build stale, and a run-merge install
  between rounds waits on the unfair commit mutex while the gap grows (the W = 16 saturation
  test hung that way under full-suite load). Merges resume after the swap.
- A rewrite keeps the source's `from_compaction`; its new lower bound is `max(old lower, H)`;
  GC skips a busy projection (`try_lock`) until its next pass. Without a rewrite the lower
  bound no longer rises with the horizon (P0 raised `pruned` on every GC).
- GC's budget loop ends the pass once `cancel_compactions` newly set a flag (asynchronous
  cancellation); `RetentionStats::over_budget` stays false for that pass.
- The automatic planner reads through `Txn::try_scan_projection_columns` (new `Reader` method
  with a default), which does not wait for a re-attach; forced scans
  (`scan_projection{,_columns}`) wait up to `reattach_wait`. `Engine::rebuild_projection`
  requests a rebuild (also clears `Failed`).
- `wait_until_covered` (no executor) waits out a rebuild backoff instead of asserting that
  idle maintenance cannot cover (the gap item 7 reported for `wait_for_index` after a
  disconnect).
- `SyncStats` gains `swaps`, `swaps_abandoned`, `swap_rounds`, `max_swap_rounds`,
  `follower_registrations`, `registration_retries`, `max_follower_tail`, `followers_dropped`,
  `run_merges`, `max_run_install`, `max_seal`; `EngineInner::sync_stats` is an `Arc` (the
  writer records seals and dropped followers). `ProjectionStats` drops `resets` and
  `discarded_compactions` and gains `rewrites` and `cancelled_builds`;
  `projection_delta_len` now counts delta entries.
- The public `Lifecycle` is `root::Lifecycle` (`SyncLifecycle` stays as an alias of the same
  type); the `#![allow(dead_code)]` of `root.rs`, `synchronous.rs` and `handover.rs` are gone
  (`SyncReps::contains` and `EngineInner::pump_batch` removed; `Timed::exempt_work` stays for
  item 8 to delete).
- Swap, registration, follower-panic, cancellation, saturation, parked-reader, creeping-horizon
  and panic-injection tests are unit tests in `src/projection_tests.rs` (hooks in
  `ProjectionShared::hooks`, test builds only); the Phase 10 cancellation test in
  `tests/horizons.rs` moved there. The saturation test loops compactions until a committer
  was seen yielding (`priority_waits > 0`; the window is short), then forces a rewrite through
  GC, all within 10 s, with at most one registration retry per swap. The creeping-horizon test
  asserts at most entries / N rewrites (implementation note of items 2–3).
- Loom models are in `src/projection_loom.rs` (with a shared fixture) and
  `src/loom_read_guard/projection.rs`. Must-fail checks by hand:
  `loom_delta_append_is_published_whole` fails when the root is published between a commit's
  appends; `loom_generation_swap_loses_no_append` fails without the follower append and when
  `into_follower` skips copying the remaining entries;
  `loom_excluded_reader_never_sees_a_rewritten_projection` fails when the rewrite installs
  before GC excludes the pin.

**Item 7** (synchronous index; each point decided by agent judgment (delegated 2026-11-02)):

- `index.rs` holds `IndexRoot` (plus `rows`, the rows with a latest value, for the size
  trigger), `IndexShared` (`def`, `rep: RepShared<IndexRoot>`, a test-only prune hook),
  `IndexWriter` (a `SyncWriter`), `IndexBuild` (a `SyncBuild`), `ValueCodes` (`HashMap`, cap
  `EngineConfig::max_index_codes`, `#[doc(hidden)]`, default `u32::MAX − 1`) and
  `LatestValues` (pages of 4 096 `u32`, `u32::MAX` = none). The index task step is
  `handover_step(&IndexBuild)`; `rebuild_index` is `request_sync_rebuild`. `index_stats` is an
  `Arc` shared with the writers.
- The prune install interprets keep-sets at `H' = max(H, pruned_at)` and raises the root's
  `lower` to `H'` (the spec says `H`): the bits it removes are exact only from `H'` on, and
  `H'` never exceeds a version horizon GC computed. `RetainedBatch::pruned_at` is the
  authority's coverage lower bound.
- In-row cursor: `(dirty_by_ts key, dirty_since at the row's first install in the pass, last
  code)`. A row whose `dirty_since` changed since its first install in the pass is left for the
  next pass. A row's removal from D counts against the container bound like a code (one D
  container at most); when the bound is reached first, the removal is the next install's first
  item (cursor at the row's last code). At least one item (code or removal) per install.
- Removing a row's bit copies a container only if other rows share the value's 2^16 chunk; a
  value held by the hot row alone loses its chunk (no copy), and then the code bound limits.
  The work-bound hot-row test therefore gives every value a companion row in the same chunk:
  782 installs for 50 000 values, at most 64 containers each.
- The index never lags the authority any more, so a batch row (last touched at or below `H`)
  has newer versions only if a commit lands between its batch selection and its keep-set
  capture. `EngineInner::set_index_prune_hook` (`#[doc(hidden)]`) runs there and makes these
  interleavings deterministic (the "kept for an older version" and "unsettled across two
  passes" tests, and some seeds of the per-row differential); the history differentials no
  longer reach that path, so their minimums for it and for disconnects were replaced.
- `IndexStats`: `discarded_builds` removed (restarts are `SyncStats::build_restarts`);
  `disconnects` counts failed synchronous applies; `resets` counts rebuild requests and
  disconnects of an attached index; new `prune_rows_skipped`, `prunes_busy` (GC's `try_lock`
  failed), `rows_cleaned`; `bitmap_clones` and `dirty_clones` stay at 0 for the latency output
  until item 8. `SyncStats` gains `prune_installs`, `prune_codes`, `max_prune_install`,
  `prune_containers`, `max_prune_containers`, `prune_nodes`; bytes (at most 8 KiB per
  container) and the histogram are left to item 8's latency outputs.
- Size-triggered prune: an index task step that finds the index attached and `|D| > max(4 096,
  rows / 8)` runs one pass at `EngineInner::version_horizon` (loaded fresh per step) and
  reports progress only if a bit was removed or a row left D, so a held horizon does not make
  the task spin (`IndexStats::size_prunes` counts the passes).
- A panic in a prune install (an engine bug; the install changes only the writer's private
  root before it publishes) disconnects the index like a failed apply instead of poisoning
  the commit mutex, as the attach does since the code review of items 1–5b (finding 4).
- `index_lifecycle` returns the synchronous `Lifecycle`, exported as `rizzdb_txn::SyncLifecycle`
  until item 6 switches `rizzdb_txn::Lifecycle` (both names then denote the same type).
- The `Txn` index reads are the forced path (`covered_or_wait`). The automatic planner uses
  `Txn::try_index_scan` (`try_index_lookup` beside it, `Reader::try_index_scan`), which return
  `NotCovered` at once and fall back, as `try_scan_projection_columns` does (code review of
  items 6 and 7, finding 5; this replaces the implementation's earlier deviation, where the
  automatic path waited too).
- Tests: the panic injection, `ValueCodes` capacity, hot-row (`work_batch` 7, and 1 024 with
  the container bound), parked-reader, skip and per-row differential tests are unit tests in
  `index.rs` (they inspect roots and the writer); the unsettled-across-two-passes and
  kept-for-older cases are in `tests/index.rs`; the fresh-snapshot differential is
  `fresh_snapshots_are_covered_index` in `tests/differential.rs`; the 50 000-value hot row is
  `hot_row_index_prune_is_bounded` in `tests/work_bound.rs`, whose non-vacuity check no longer
  lists `Index` (root-cell holds report no work). The Phase 10 read-guard model in
  `loom_read_guard/mod.rs` lost its index half (now `loom_read_guard/index.rs`); the query
  crate's forced-path test makes the index uncovered with a rebuild request.
- Must-fail checks by hand: `loom_per_row_prune_skips_rows_changed_after_capture` and
  `a_row_changed_after_its_keep_set_is_skipped` fail without the `dirty_since ≤ C` check;
  `loom_index_root_capture_is_atomic` fails when the writer publishes a root between the bit
  insert and the D insert; `loom_excluded_index_reader_never_sees_a_pruned_root` fails without
  the read guard's leave check; `a_row_unsettled_across_two_passes_is_settled_by_the_second`
  and the per-row differential fail when the install drops kept codes.

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 (high) `dirty_values` unbounded and not deduplicated; the "first row always" install can exceed N (hot row with 50 000 distinct values) | Revision 2: `dirty_values` is a sorted set; installs bounded by N codes (and 64 containers) with an in-row cursor; a row leaves D only after all its codes are handled; hot-row test in `work_bound.rs` and as a unit test |
| spec | agent review 1 | 2 (high) swaps starve under sustained writes: more than N entries arrive while the task waits on the unfair commit mutex; abandoned after 8 rounds | Revision 2: once within N, the new generation is registered as a synchronous follower in `SyncReps` (commits append to both), swap install O(1), no abandon limit; W = 16 saturation test asserts compaction and rewrite install |
| spec | agent review 1 | 3 GC budget loop vs asynchronous cancellation (double counting, waiting under the GC mutex) | Revision 2: only `false → true` flag transitions counted; GC does not wait, the horizon advances on the next pass; test; recorded as a deviation from Phase 10 (ADR-0016 amendment 9) |
| spec | agent review 1 | 4 rewrite trigger (`shadowing`, `oldest_shadowing ≤ H`) repeats whole-log rewrites as H creeps | Revision 2: trigger on `reclaimable_at(H)` = entries whose shadowing successor has `ts ≤ H` (per-entry `shadows` bit, chunk prefix counts, O(log)); creeping-horizon test |
| spec | agent review 1 | 5 disconnect contradicts P1 exit criterion 3; no bound on rebuild attempts; build panics uncaught; disconnected generation kept alive | Revision 2: narrowing recorded (exit criterion 1, ADR-0016 amendment 8, note in `docs/p1-plan.md`): never `NotCovered` while `Attached`, bounded `reattach_wait` during a rebuild; backoff and terminal `Failed`; builds under `catch_unwind`; empty root swapped in on disconnect |
| spec | agent review 1 | 6 item 5's interim state puts commits behind projection/index `RwLock`s and hides the regression | Revision 2: projections and indexes stay asynchronous until items 6 and 7 switch each over; item 5 split into 5a (framework, failure semantics) and 5b (handover), tested with a test-only writer; `pin_at_or_above_horizon` and `version_horizon` moved to item 6 |
| spec | agent review 1 | 7 attach order lets a reader pair a new `applied` with a non-`Attached` lifecycle or mix roots on re-attach | Revision 2: attach stores root, then `lifecycle`, then `applied`; loom `loom_reattach_never_mixes_roots` |
| spec | agent review 1 | 8 GC prune installs under the commit mutex are unbounded in bytes and contend with commits; the index task's horizon may be stale | Revision 2: installs record and bound containers/bytes copied (64 containers); GC yields between installs; latency run reports commit-mutex wait caused by maintenance; GC takes the index maintenance mutex by `try_lock`; the task loads `version_horizon` fresh (= the authority's prune point) |
| spec | agent review 1 | 9 no latency run with maintenance at load; "merge every run when more than 8" is quadratic-ish | Revision 2: `--maintenance heavy` latency run with the same targets; tiered run merge policy (fan-in 4) |
| spec | agent review 1 | 10 (low) items 6 and 7 not file-disjoint (dispatch arms, read-guard model) | Revision 2: `SyncWriter` trait objects (5a); read-guard model split into per-representation files; parallelism restated |
| spec | agent review 1 | 11 (low) compaction lower bound stated as `T'`; exit criterion 1 silent on `read_ts < lower` | Revision 2: new lower `max(T', old lower)`; criterion 1 requires `read_ts ≥ lower` (`read_at` below `T0` may be `NotCovered`) |
| spec | agent review 1 | 12 (low) `PMap` structural invariants unchecked; `PBitmap` empty-chunk removal untested; `ValueCodes` never frees codes | Revision 2: `check_invariants` after every proptest operation; empty-chunk case in the `PBitmap` proptest; `ValueCodes` capacity documented (u32 per index lifetime) with a capacity test |
| spec | agent review 2 | 1 (high) a reader can pair `a_old` and `lifecycle = Attached` with the empty root after a disconnect or during a re-attach and claim coverage | Revision 3: `Root::Empty` is rejected by `covered()` by construction; `Disconnected` stored before the swap; case analysis fixed; empty-root interleavings in `loom_reattach_never_mixes_roots` |
| spec | agent review 2 | 2 (high) the prune install dropped kept codes from `dirty_values`, losing values a later pass must reconsider | Revision 3: only codes whose bits were removed leave `dirty_values`; differential case with a row unsettled across two passes |
| spec | agent review 2 | 3 follower registration and handover attach can still starve on the unfair commit mutex; catch-up holds the maintenance mutex across rounds | Revision 3: maintenance priority (committers wait ≤ `maintenance_priority_wait` while an install waits); maintenance mutex released between rounds; saturation test asserts a protocol-derived bound; note that writer-vs-writer starvation stays with the group-commit decision |
| spec | agent review 2 | 4 `reattach_wait` also delayed never-attached representations; wait mechanism unspecified | Revision 3: waits only while rebuilding after a disconnect (`rebuilds > 0`); condvar notified on lifecycle stores, clock-seam deadline, `SimClock` notify hook |
| spec | agent review 2 | 5 (low) the task's horizon guarantee relied on GC ordering only | Revision 3: `RetainedBatch::pruned_at`; install uses `max(H, pruned_at)`; guarantee restated |
| spec | agent review 2 | 6 (low) a panic in the follower append disconnected the live generation | Revision 3: follower append under its own `catch_unwind`; drops only the follower (counted) |
| spec | agent review 2 | 7 (low) items 6 and 7 both edit `tests/differential.rs` and the panic-injection test; hot-row install count wrong | Revision 3: separate test functions, rebase on conflict; about 780 installs at 64 containers |
| spec | agent review 2 | 8 (low) "all codes handled" undefined | Revision 3: cursor reached the end with `dirty_since` unchanged since the row's first install in the pass |
| 5a | agent code review | 1 (medium) `create_projection` never advanced `applied` of attached representations (`lib.rs:1236`), `create_table` advanced it twice (`lib.rs:1144`): forced queries `NotCovered` after a `create_projection` | Fixed in 2d7b021: one advance in every DDL call; `applies_in_commit_order_and_advances_on_every_commit` covers all three |
| 5b | agent code review | 2 (low) a rebuild request racing a failing attempt was lost: `fail_attempt`/`schedule_retry`/`restart` stored the lifecycle without checking the attempt's epoch (`handover.rs:172`) | Fixed in 2d7b021: checked and stored under the commit section (where requests run); a changed epoch makes it an uncounted restart; test `a_rebuild_request_during_a_failing_build_is_kept` |
| 5b | agent code review | 3 (low) `attach` reset `rebuilds` before `Attached`, so `covered_or_wait` could give up just before a re-attach (`root.rs:335`) | Fixed in 2d7b021: `rebuilds`/`retry_at` reset after `applied`, then a notify; waiters keep waiting while `Attached` with `rebuilds > 0` and re-check coverage before giving up |
| 5b | agent code review | 4 (low) a panic in the attach itself (assert or `writer.attach`) poisoned the engine (`handover.rs:116`) | Fixed in 2d7b021: under `catch_unwind`; the representation is disconnected (empty root, counted) and rebuilt; test `a_panic_in_the_attach_disconnects_instead_of_poisoning` |
| 5b | agent code review | 5 (low) `loom_reattach_never_mixes_roots` could not detect store-order mistakes (`handover.rs:948`) | Fixed in 2d7b021: a commit between disconnect and re-attach, rebuilt root with lower `Tb = 2` answering ts 1 wrongly if asked. Checked by hand: fails when `covered()` ignores the lower bound, and with `applied` stored before the root once the disconnect and reset keep the old root; with the empty root the attach's store order alone stays unobservable (a reader pairing the new `applied` with an earlier root sees `Empty`) |
| 3 | agent code review | 6 (note) `GenerationBuild` detects `Stale` only by generation number (`generation.rs:134`) | Resolved in item 6: generation numbers are unique per projection for its lifetime (a counter never restarted by rebuilds or disconnects); installs also check the epoch |
| 5b | agent code review | 7 (note) `subscribe_at_current` used the plain commit section (`lib.rs:713`) | Fixed in 2d7b021: maintenance priority (`maintenance_section`) |
| 6, 7 | agent code review | 1 (medium-high) a row split across installs can leave D with a stale bit: codes kept by an earlier install are not judged against a later keep-set (`index.rs:549-556`, `:592`) | Fixed in 6ddf16f: clean only if the current keep-set keeps every remaining code; unit test `a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code` (fails without the check). Not reachable through the protocol (implementation notes, code review of items 6 and 7): kept as defense in depth |
| 6 | agent code review | 2 (high) follower registration can retry forever behind queued multi-row commits (`projection.rs:579-583`, `548-571`; inline in `gc()` at `672-674`) | Fixed in 6ddf16f: third attempt copies the whole tail (counted, `max_forced_tail`); catch-up rounds per attempt bounded (8); same for the handover attach; prune and run-merge installs with maintenance priority; at most 8 run merges per task step; saturation test with 100-row and 300-row commits, ≤ 3 attempts per swap, an index attach and prune installs under the load |
| 7 | agent code review | 3 (medium) `ValueCodes` grows inside the commit section (`HashMap` rehash, `Vec` realloc) and stores each value twice (`index.rs:235-251`) | Fixed in 6ddf16f: values once in fixed pages, hash → code `BTreeMap` (no rehash); worst commit hold under a stream of new values measured in item 8 (Phase 11 results); freeing codes: known gap, Phase 17 |
| 6 | agent code review | 4 (low) `wait_for_coverage` on a `Failed` projection panics (`lib.rs:943`, `1011-1017`) | Fixed in 6ddf16f: `Failed` filter as for indexes; test `waiting_for_a_failed_projection_returns_false` |
| 7 | agent code review | 5 (low) the automatic index path waits for a re-attach (`index.rs:1034-1052`) | Fixed in 6ddf16f: `Txn::try_index_lookup`/`try_index_scan`, `Reader::try_index_scan` used by the automatic planner; tested in `panic_injection_disconnects_and_rebuilds_the_index`; item 7 note replaced |
| 6, 7 | agent code review | 6 (medium) tests: attached representations must stay attached in panic-free differentials; saturation test; split-row test | Fixed in 6ddf16f: assertions in `fresh_snapshots_are_covered_{projection,index}` (index: only after `RebuildIndex`); tests of findings 1 and 2 |
| 8, review | agent code review | 1 (medium) the forced handover attach was untested and bounded only by `stream_capacity` (`handover.rs:306`, `:109`, `:113-130`) | Fixed in 9c73c92: the forced (third) attach applies at most 4 N mutations, above that the handover restarts after `rebuild_backoff` (`attach_overflows`, not a failed attempt); tests `the_third_attach_attempt_applies_a_queue_within_the_cap` and `an_attach_queue_over_the_cap_restarts_the_handover` (generic test writer, compared with the row store at every snapshot) |
| 8, review | agent code review | 2 (medium) the handover catch-up stop rule reset on any decrease of the backlog; a sawtooth never stopped (`handover.rs:292-300`) | Fixed in 9c73c92: at most 8 rounds per attach attempt (`CATCH_UP_ROUNDS`), a round applying what was queued at its start |
| 8, review | agent code review | 3 (medium) ADR-0019 amendment 2 vague about the forced-install limits and claimed `work_bound.rs` asserts them | Fixed in the closing docs commit: limits stated (attach ≤ 4 N mutations; registration tail = entries arriving during the last round plus the section wait, measured maximum 3 300, test bound 20 400); `work_bound.rs` asserts only that no forced install happened in its workload |
| 8, review | agent code review | 4 (medium) saturation asserts that could not fail; `max_follower_tail` recorded only tails ≤ N (`projection_tests.rs:617`, `:620`, `projection.rs:660`) | Fixed in 9c73c92: one swap is forced on purpose (hook commits 100 inserts before every attempt) and `forced_registrations` must grow; `max_forced_tail` and `max_follower_tail` ≤ 20 400; every tail recorded |
| 8, review | agent code review | 5 (medium) latency maxima were since engine start, not windowed (`experiments.rs:889-905`) | Fixed in 9c73c92 (`Engine::reset_maxima` at run start) and in the closing docs commit: every latency mode re-run 3 times, medians with min–max reported; the 50 ms `Commit` maximum is stated as a hypothesis |
| 8, review | agent code review | 6 (low) single runs per mode not disclosed | Resolved with 5: three runs per mode, counts disclosed |
| 8, review | agent code review | 7 (low) RSS "allocator retention" stated as a finding | Fixed in the closing docs commit: worded as a hypothesis (different builds, no allocator statistics); Phase 17 |
| 2, post-close | bisect, 2026-11-03 | (high, performance) `DeltaRoot::fetch` binary-searched the tail and every sorted run per id (`view.rs:170-215`), so absent ids cost O(runs): V3's dirty-variant index lookup 2.6 → 12.2 ms at 4ae6d0d with 48 unmerged runs ("A fetch costs one binary search per run" above) | Fixed in 23a287b: per-generation `RowSet` (bit per row with an entry, pages of atomics, published with the root under the slot rule; replaces `rows: HashSet`), an absent id costs one bit test; proptest over sparse rows vs the oracle and loom model `loom_fetch_sees_the_row_set_of_its_root`. V3 harness merges runs until idle (9de2f58). Figures: [Post-Phase-12 fix](../experiments/phase-7-results.md#post-phase-12-fix-bisect) |
| 2, post-close | agent code review, 2026-11-03 | (medium, performance) `RowSet::insert` (`log.rs:82`) rebuilt the whole sorted page directory per new page: O(pages) `Arc` clones each, about 5·10⁹ refcount operations for a 100M-row table with scattered updates | Fixed in a0259fc (agent judgment, delegated 2026-11-02): a two-level radix of set-once slots (top array of leaves of 1 024 page slots, pages of 1 024 bits; 2 pages per leaf in tests and loom), O(1) insert and lookup; the writer replaces the top array (doubled, a copy of its leaf pointers) only when a row lies beyond it, amortized O(1) per leaf; sized by the largest sequence (dense), 16 B per Mi rows. Chosen over a geometrically grown flat directory: untouched leaves cost nothing for sparse updates. Test `fetch_in_any_order_and_row_set_growth` |
| 2, post-close | agent code review, 2026-11-03 | (low-medium) `RowCursor::contains` (`log.rs:137-145`) relied on ascending ids through a `debug_assert` only; out-of-order ids in release builds could return stale segment values | Fixed in a0259fc: the cursor is gone (radix lookups are O(1) in any order), and `fetch` restarts its segment search when an id is below the previous one, so the order is a cost contract only; test fetches shuffled ids against the ascending answer |
| 2, post-close | agent code review, 2026-11-03 | (low) loom model `loom_fetch_sees_the_row_set_of_its_root` (`view.rs:847-890`) published only after both appends, so a root never met bits set after it | Fixed in a0259fc: the writer appends row 1, publishes R, then appends row 2 (same page) and row 70 (new page and leaf, growing the top array); R's fetch of 1, 2, 70 (in two orders) returns the new value of 1 and the segment values of 2 and 70. Checked by hand: fails when `insert` skips `set_bit` and when `fetch` treats a set bit without an entry in its root as absent |

**Item 8** (lock-hold invariant and measurement; each point decided by agent judgment
(delegated 2026-11-02)):

- `Timed::exempt_work`, the exempt counters and `LockStatsSnapshot::max_exempt_work` are
  deleted; the bench's `LockLine` lost its exempt column.
- `tests/work_bound.rs` asserts every `SyncStats` install maximum (`max_attach_records`,
  `max_follower_tail`, `max_seal`, `max_run_install`, `max_prune_install`) in `1..=N` and
  `max_prune_containers` in `1..=64`, with N = 1 024 and with `work_batch = 7`, and no forced
  registration or attach. The handover tail and the follower tail are non-empty only when
  commits race the install, so one phase of the workload commits single-row updates from a
  second thread while the main thread rebuilds the index, compacts and forces rewrites,
  until both tails were non-empty at least once (not deterministic, bounded to 200 rounds).
  `Registry` non-vacuity has its own test (more than N expired read-write pins excluded by
  GC under a `SimClock`: full batches of N). The hot-row test was already there (item 7).
- The stress test of exit criteria 1 and 7 is `projection_scans_under_concurrency`, now with
  an index on the category column (writers change categories) and forced index lookups and
  facet counts beside the forced column scans at every fresh snapshot; it also requires 20
  prune installs. The index stress test with rebuild requests stays as it was.
- Measurement hooks (lock statistics on only, clock reads allowed as measurement):
  `SyncStats::{applies, apply_mutations, apply_nanos}` per kind (`[projection, index]`; the
  mutations are the record's, one table in the bench), `seals`, `run_merges_by_tier`,
  `commit_waits` and `maintenance_waits` (log2 histograms of committers' commit-mutex waits;
  a wait is attributed to maintenance when `maintenance_holds`, odd while an install holds the
  section, was odd before the wait or changed during it), and `maintenance_active` /
  `maintenance_episodes` (a follower registered until its install; an index prune pass from
  its first install), which the latency run reads around each `commit()` to split commit
  latency into windows. `IndexStats::{apply_commits, apply_nodes, apply_containers}`
  replace the Phase 10 `bitmap_clones`/`dirty_clones`.
- `Engine::index_dirty_len` (public) and `Engine::rewrite_projection` (hidden: a rewrite at
  the version horizon GC last pruned at, whatever the rule says; the heavy run forces one per
  second and the work-bound test uses it under commits).
- Heavy run (`--maintenance heavy`): besides the spec's rewrite and compaction every second
  and 10 % hot updates, read-only pins are rolled every second and kept 20 s, and 12 000 rows
  are updated under the first pin before the run, so D stays above 10 000 rows (at 1 M rows
  the size trigger `max(4 096, rows / 8)` never fires, so GC's 100 ms passes are the prune
  passes). Control run: `--representations 0` (no projection, no index; readers do point
  reads only).
- `rizzdb-experiment new-values --commits N`: single-row inserts with a new indexed value each,
  for finding 3 of the code review of items 6 and 7.
- The process-kill test's child now creates a projection and an index (timestamps 2 and 3)
  and waits for both to attach in every run, and the parent checks the rebuilt
  representations after every recovery: before item 8 it had none, although the spec's
  recovery section says the test exercises attached representations. The crash loop already
  had both.
- Results: [Phase 11 results](../experiments/phase-11-results.md). Every target is met;
  the memory rise of the correctness run persists (see the results).

**Code review of items 6 and 7** (fixes; each point decided by agent judgment (delegated
2026-11-02)):

- Finding 1: the install cleans a row only if the current keep-set keeps every code left in
  `dirty_values[r]` (codes kept by an earlier install of a split row are judged again). Through
  the protocol the keep-set of a row cannot shrink between two installs of one pass: a row is
  reselected by the in-row cursor only while its `dirty_since` (≤ H) is unchanged, so its
  latest version is the one visible at H, and the authority's prune can remove it only if it
  is a tombstone, which keeps no value; any commit to the row changes `dirty_since` and stops
  the cursor. The check is therefore defense in depth, and its unit test drives
  `install_prune` with a crafted keep-set (it fails without the check).
- Finding 2: a follower registration retries at most `REGISTRATION_ATTEMPTS` = 3 times; the
  third copies the whole remaining tail under the section (`SyncStats::forced_registrations`,
  `max_forced_tail`; `max_follower_tail` keeps the ≤ N registrations, and
  `max_registration_attempts` is asserted ≤ 3). Each attempt's catch-up also stops after 8
  rounds (`CATCH_UP_ROUNDS`): with multi-row commits more than N entries arrive during every
  round, so "until a round copied ≤ N" never ended (the strengthened saturation test hung
  there). The handover got the same treatment: its catch-up runs at most 8 rounds per attach
  attempt (a round applies what was queued at its start), and its third attach attempt
  applies the whole queue if it holds at most 4 N mutations, else the handover restarts after
  `rebuild_backoff` (`forced_attaches`, `max_forced_attach_mutations`, `attach_overflows`;
  the cap and the fixed round count are from the code review of item 8, findings 1 and 2). Index prune installs and run-merge
  installs take the commit section with maintenance priority. A projection task step installs
  at most 8 run merges (`MERGES_PER_STEP`): under saturation new runs kept arriving and the
  merge loop never ended, starving the step's compaction (found by the same test). **These
  forced tails are commit-section work above N** (ADR-0019 exempts only tails ≤ N); they occur
  only when commits outrun the catch-up, and their sizes are reported (Phase 11 results).
- Finding 3: `ValueCodes` stores each value once, in pages of 1 024 values (`Vec`s with fixed
  capacity), with a `BTreeMap` from the value's hash to its code(s) instead of a `HashMap`, so
  interning a new value inside the commit section allocates at most one page and one B-tree
  node and never rehashes or reallocates the whole map. Freeing unused codes stays a known
  gap for Phase 17.
- Finding 4: `wait_for_coverage` returns `false` for a `Failed` projection (as
  `wait_for_index` does).
- Finding 6: the fresh-snapshot differentials assert that a representation, once attached,
  stays `Attached` in these panic-free histories (the index may leave it only after a
  `RebuildIndex` op).

## Retro

- "Bounded by N" needs a bound on every loop around the install, not only on the install:
  three liveness bugs (registration retries, catch-up rounds, the run-merge loop) hid behind
  bounded installs and appeared only when a saturation test used multi-row commits. Every
  retry loop gets an explicit cap and a test that drives it past the cap.
- A protection whose trigger cannot be reached through the protocol (review finding 1 of items
  6 and 7) still gets a written argument why it is unreachable; the defensive check is kept,
  but the review log says it is not a reproduced bug.
- Measurement windows must reset maxima and every latency figure needs repeated runs with a
  spread before it goes into a results document; the first results draft quoted since-start
  maxima from single runs. The control run (no representations) is what attributed the commit
  median to the synchronous apply, and showed that the 50 ms commit-section maxima are not
  Phase 11's.
- Statistics recorded only on the good path (`max_follower_tail` for tails ≤ N) made a test
  assertion vacuous; record every value and assert the bound separately.
- Tests that need a race (handover and follower tails) are made deterministic with hooks where
  possible; `work_bound.rs` still uses a committing thread for its tails, bounded to 200 rounds.
