# ADR-0006 — Snapshot registry and GC horizon

- **Status:** accepted
- **Created:** 2026-10-31
- **Amended by:** [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)
- **Related:** [ADR-0003](0003-single-commit-sequencer.md), [ADR-0007](0007-column-segments-with-delta-merge.md), [ADR-0008](0008-bitmap-index-candidate-superset.md)

## Context

Version GC, column compaction and bitmap pruning all discard history. Invariant 6 forbids
discarding anything that an active snapshot, index build or checkpoint still needs. There
must be one place that defines how far back history must be kept, and taking a snapshot must
not race with that.

## Decision

### Pins

- A `SnapshotRegistry` hands out RAII `SnapshotPin` guards. Pins are taken by open
  transactions, explicit user pins (historical reads), index builds, segment builds and
  checkpoints in progress.
- **All pin operations and the horizon computation happen under one registry lock:**
  - `pin_current()` reads `visible_ts` and registers the pin atomically.
  - `pin_at(ts)` succeeds only if `ts >= horizon` at that moment, otherwise it fails with
    `SnapshotTooOld`.
  - `horizon()` returns `min(pinned read_ts)`, or `visible_ts` when nothing is pinned, and
    is computed under the same lock.
- Because `visible_ts` only grows and every new pin is taken under the lock at or above the
  current horizon, the horizon is monotonic and a pin can never be below a horizon that GC
  already used.
- Snapshot reads happen only through a pin.

### Reclamation rule

For a row, the **retained versions** at horizon `H` are:

- the version visible at `H` (the newest version with `commit_ts <= H`), unless it is a
  tombstone, and
- every version with `commit_ts > H`.

Everything else may be removed. In the **row store**, a row whose version visible at `H` is a
tombstone, with no newer versions, may be removed completely. Bitmap pruning ([ADR-0008](0008-bitmap-index-candidate-superset.md)) uses the
same definition of retained versions.

**Delta stores are different** ([ADR-0007](0007-column-segments-with-delta-merge.md)): a delta version, including a tombstone, also hides
the row's older value in the base segment. Removing it would make the segment value visible
again. Delta stores therefore follow their own rule in [ADR-0007](0007-column-segments-with-delta-merge.md).

Any reclamation of a representation runs under that representation's apply lock, so it cannot
interleave with the application of a new commit.

### Lifetime

- Pins do not expire automatically at first; a configurable maximum pin age is deferred.
- Pins are in-memory only. After recovery, `horizon = visible_ts` and no older snapshots are
  available.

## Alternatives considered

- **Per-representation retention:** easy to get inconsistent, and violates the "one horizon"
  property tests rely on.
- **Time-based retention (keep N seconds):** simpler to operate, but makes correctness depend
  on timing. Can be layered on top as a pin policy later.
- **Lock-free pin registration:** possible with epoch schemes, but the "load `visible_ts`, then
  register" race is easy to get wrong. A mutex is sufficient initially.

## Consequences

- A forgotten pin stops GC. measures pin duration and version backlog.
- All reclaiming components query one function, which makes the invariant testable.
- The registry lock is on the transaction-begin path, which is acceptable at single-node commit rates.

## Amendments

### 2026-11-26

Changes from the initial decision:

- The single horizon `min(pinned read_ts)` is replaced by two: a conflict horizon (oldest read-write pin) and a version horizon (oldest pin of any kind) ([ADR-0017](0017-conflict-table-and-two-horizons.md)).
- Pins do expire: a read-write age limit (15 minutes by default) and revocation of read-only pins under a retention budget ([ADR-0017](0017-conflict-table-and-two-horizons.md)).
- Reclamation no longer runs under a representation's apply lock; it uses `Arc` generations and per-row prunes installed under the commit section ([ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)).
- The delta-store rule for resident column projections is void: projections are retired ([ADR-0035](0035-resident-projections-retired.md)).
- Still holds: `SnapshotRegistry`, RAII `SnapshotPin`, pinning under one lock, pins in memory only.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Caps LSM GC at `min(replay_from)` across live segmented derived indexes and prunes settled dirty bits during `.seg` merges.

### 2026-12-18 — [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

Reclaims unreferenced `.blb` files only after `version_horizon` and `manifest.min_replay_from()` pass their creation/retirement window.
