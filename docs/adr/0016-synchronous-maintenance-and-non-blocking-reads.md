# ADR-0016 — Synchronous maintenance of cheap representations and non-blocking reads

- **Status:** accepted
- **Created:** 2026-11-02
- **Amended by:** [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0041](0041-foundation-crate-and-index-crate.md)
- **Audit (2026-11-26):** Amended by [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0035](0035-resident-projections-retired.md). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Related:** amends [ADR-0003](0003-single-commit-sequencer.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0008](0008-bitmap-index-candidate-superset.md); README invariants 2, 5, 7

## Context

Asynchronous maintenance leaves fresh snapshots uncovered (F5: 93 % of forced column queries
refused). A delta write costs ~190 ns per row against a 760 µs median commit, but today's
locks would make commits wait for scans and whole-bitmap copies.

## Decision

- Each representation declares a mode. **Synchronous** (column delta, bitmap bits, dirty set):
  applied in the commit section after the authority and before publication. (Authority
  memtables use the same structures but belong to the authority, [ADR-0013](0013-authority-interface-and-table-storage.md).)
  **Asynchronous** (segment builds, compaction, rebuilds, expensive future indexes, replicas):
  fed from the change stream with coverage, **one maintenance task per representation** (F4);
  queries wait a bounded time for coverage, then go to the authority.
- **Coverage** of every representation is its own published `applied_through`, never
  `visible_ts`.
- **Failure semantics:** everything that can fail is prepared before the WAL write (extends
  [ADR-0003](0003-single-commit-sequencer.md)). Each synchronous apply runs under `catch_unwind`, builds privately and publishes in
  one step; a panic disconnects only that representation (atomic lifecycle, checked by queries)
  and it is rebuilt. Only an authority failure poisons the engine. This narrows [ADR-0003](0003-single-commit-sequencer.md)'s
  "any panic after the WAL write poisons" to the authority and the publication itself.
- **Lifecycle handover:** a new or rebuilt synchronous representation is built asynchronously
  from a pinned snapshot, catches up from the change stream, and attaches under the commit
  section once its backlog is at most N = 1 024 records ([ADR-0019](0019-lock-hold-invariant.md)); it is query-visible only
  after attaching. This replaces [ADR-0008](0008-bitmap-index-candidate-superset.md)'s `CATCHING_UP → READY` transition for synchronous
  representations.
- **Non-blocking reads:** readers load one published root (`Arc`) and never block appends.
  Deltas and memtables are chunked append-only logs with a `RowId` index of immutable sorted
  runs plus an append-only tail, and append-only overflow dictionaries. Bitmaps and the dirty
  set live in one root of persistent maps, copied per touched container and published per
  commit, so a capture is one load. Generation swaps catch up outside the commit section and
  copy a tail of at most N = 1 024 records under it. This replaces [ADR-0006](0006-snapshot-registry-and-gc-horizon.md)'s and [ADR-0008](0008-bitmap-index-candidate-superset.md)'s
  reclamation and pruning under a representation's apply lock, and [ADR-0007](0007-column-segments-with-delta-merge.md)'s two-step
  compaction (Begin from the row store, Finish under the apply lock) for synchronous deltas.
- **Derived projections keep P0's coverage rule:** a compaction raises their lower bound to
  `T0'` and older snapshots go to the authority ([ADR-0007](0007-column-segments-with-delta-merge.md)). Only authorities keep old
  generations ([ADR-0015](0015-column-primary-tables.md)), because nothing is below them.
- **Reclamation:** `Arc` generations, published by a lock held only for the swap or clone (no
  `unsafe`; loom-modelable). `arc-swap` is the upgrade if contention is measured.
- **Prune** of bitmaps under synchronous apply works per row: rows changed after the keep-sets
  were computed are skipped.

## Alternatives considered

- **Bounded wait for coverage only:** simple, adds latency, does not remove F5.
- **Gap overlay from the change stream:** every query merges recent commits in every
  representation.
- **Epoch reclamation (`crossbeam-epoch`):** requires `unsafe`; a long scan delays all
  reclamation.

## Consequences

- F5 disappears for synchronous representations; the commit section gets longer (group commit
  is decided after measurement, RFC 0001 question 8).
- The commit pipeline is built in three phases (validate and assign the timestamp; write and
  confirm durably; apply and publish), so group commit can batch the middle phase later
  without changing the others.
- Loom models are required for the generation swap and the root publication.

## Amendments (2026-11-03)

Accepted with these clarifications:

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
   next pass.
10. **Maintenance priority:** follower registrations and handover attaches signal a waiting
    install; committers wait at most `maintenance_priority_wait` (2 ms) before taking the
    commit mutex, so these installs cannot starve (writer-vs-writer fairness is unchanged).
11. **Empty root:** a disconnect stores `Disconnected`, then publishes `Root::Empty`, which is
    never covered, so the failed generation's memory is released.

## Amendment (2026-11-03)

- Amendments 3 and 10 are bounded further by the code review of items 6 and 7 (finding 2): a
  follower registration and a handover attach retry at most twice and then copy the whole
  remaining tail under the commit section (counted); index prune installs and run-merge
  installs take the commit section with maintenance priority as well.
- Measured: 0 forced-query refusals
  after attach in both latency runs (amendment 8's guarantee); single-row `commit()` p99 about
  0.5 ms with all maintenance at load; synchronous apply about 1.9 µs per mutation for a
  projection and 7–11 µs for an index.

## Amendment (2026-11-03)

A representation loaded from its persisted component at recovery is attached at open, before
the first commit, without the handover (amendment 7's lifecycle gains `Attached` at open); the
handover stays the path for new and rebuilt representations ([ADR-0022](0022-persisted-representations.md) amendment 6).

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- Projections are removed, so bitmap indexes are the only synchronous representation; generation swaps and followers are deleted ([ADR-0035](0035-resident-projections-retired.md) decisions 1 and 4).
- Coverage's upper bound is `visible_ts` while attached, not the representation's own `applied_through`; only writers of touched tables apply ([ADR-0024](0024-narrow-table-storage-traits.md) decision 5).
- The commit section no longer spans the WAL sync: a sequence step and a publish step, with the sync outside ([ADR-0023](0023-group-commit-and-watermarks.md)).
- Not every expensive index is an asynchronous representation: ordered indexes are authority trees with an online backfill ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md) decision 1, [ADR-0030](0030-online-index-build-and-representation-drops.md)).
- Still holds: `catch_unwind` per apply, the lifecycle states, the handover, the work bound of 1 024.

## Amendments (2026-11-28)

### 2026-11-28 — the prune install step, and the framework names the index writer

The prune install of amendment 1 ("background work installs through commit-section steps of at
most N items") is one function, `install_step`, beside the index writer's prune code; it moves
with it to `rizzdb-index` ([ADR-0041](0041-foundation-crate-and-index-crate.md)
decision 4). The engine's prune pass (root load, batch, hook, retained values, keep-sets, the
maintenance section) calls it under the section, and the four index loom models and the
index read-guard model call the same function on a synchronous set (`SyncReps`) behind a loom
mutex, with their commits through `SyncReps::apply`, instead of a hand-written copy of the
install. Its order is the one the pass had: the retired list is taken out of the set; under
`catch_unwind`, the epoch check, the writer, the install and the publication; the list is put
back on every path, so amendment 6 still holds (retired roots are freed by the commit guard
after the mutex); a panic disconnects and retires the writer and counts the disconnect, and
never unwinds into the section (only an authority failure poisons).

The framework trait no longer offers `as_any_mut` (a downcast through `Any`). It names the one
concrete writer it serves through a provided, `#[doc(hidden)]` method `SyncWriter::index_writer`
(`None` by default; the bitmap index writer returns itself; the test writer keeps the default),
used by the install step and by the engine's gated test support. The apply, publish, attach
and disconnect paths stay generic over the trait.

### 2026-11-29 — I2: the publication protocol is in `rizzdb-index`

The representation contract this ADR's publication rules describe, the root cell
holder and coverage (`RepShared`, `RepControl`, `Root`, `LiveRoot`, `HasLower`, `Lifecycle`,
`RepId`), is the module `rizzdb_index::rep` (formerly `crates/rizzdb-txn/src/root.rs`), unchanged:
the order of a publication (root swap, then `Attached`, then `applied`), of a disconnect
(`Disconnected`, then `Root::Empty`, then `epoch += 1`) and of a reset, and `covered`'s
reading of the lower bound, are those of the amendments above. `RootCell` and the commit
stream are in `rizzdb-base` ([ADR-0041](0041-foundation-crate-and-index-crate.md) decision 1). The entry points that were `pub(crate)` in
one crate (`RepShared`'s attach, disconnect and reset) are `pub` between the crates and kept
inside `rizzdb-index` and `rizzdb-txn` by the dependency lint ([ADR-0041](0041-foundation-crate-and-index-crate.md) decision 7).

### 2026-11-29 — I3: the framework is in `rizzdb-index`

The synchronous framework this ADR decides
(`SyncWriter`, `SyncReps` with its apply under `catch_unwind`, `Retired`, `SyncStats`,
`Episode`, the injection hook) is the module `rizzdb_index::sync_rep` (formerly
`crates/rizzdb-txn/src/synchronous.rs`), and the handover's catch-up and attach under the
commit section (`catch_up`, `try_attach`, `Attach`) the module `rizzdb_index::attach`; both
unchanged, with their four loom models (the fresh snapshot's coverage, the disconnect, the
attach that misses no commit, the re-attach that never mixes roots), which run in the loom
command with `-p rizzdb-index`. The handover's state machine (its retries, restarts and
backoff, `SyncBuild`), the prune pass and the commit path that calls `SyncReps::apply` stay
in the engine ([ADR-0041](0041-foundation-crate-and-index-crate.md) decision 4); the test writer (`LogWriter`) is `rizzdb_index::testing`,
behind the `testing` feature.

### 2026-12-03 — the catch-up is bounded by work and time, and slows committers

The handover's catch-up outside the section was bounded by rounds
(eight per attach attempt, each applying what was queued when it started), which bounds
neither the work nor the time of a handover step under commits that arrive faster than they
are applied (decision-log row 37(d)). It is now: one round of what the build left queued; then,
if more than N records are behind, batches of N with the **maintenance priority gate held
raised** (amendment 10: each committer waits up to `maintenance_priority_wait` before its
section) until at most N are behind or `EngineConfig::catch_up_slowdown` (200 ms, clock
seam) has passed; after an attach retry, one round of what that attach found queued. The
attach under the section is unchanged (N records; the last attempt 4 N mutations, else the
restart after a backoff).

This extends amendment 10's use of the gate: it was raised only while an install waited for
the commit mutex; a catch-up that is behind now holds it for up to `catch_up_slowdown` plus
its attach attempts. Committers still never block longer than `maintenance_priority_wait`
per commit for it. Rejected: applying the remainder under the commit section (unbounded
hold), and ending the catch-up at a deadline without slowing anyone (bounded step, but an
index that never attaches under a sustained load).

Not decided here: a load that outruns the catch-up even with every commit delayed (many
writer threads with large commits) still restarts the handover after each third attach;
`attach_overflows` and `catch_up_timeouts` count it.
