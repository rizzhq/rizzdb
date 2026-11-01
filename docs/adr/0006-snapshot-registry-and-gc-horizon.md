# 0006. Snapshot registry and GC horizon

- **Status:** Accepted (2026-11-01, with the Phase 2 spec)
- **Date:** 2026-10-31
- **Phase / spec:** phase-2
- **Related:** ADR 0003, ADR 0007, ADR 0008, README invariant 6, README open question 6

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
tombstone, with no newer versions, may be removed completely. Bitmap pruning (ADR 0008) uses the
same definition of retained versions.

**Delta stores are different** (ADR 0007): a delta version, including a tombstone, also hides
the row's older value in the base segment. Removing it would make the segment value visible
again. Delta stores therefore follow their own rule in ADR 0007.

Any reclamation of a representation runs under that representation's apply lock, so it cannot
interleave with the application of a new commit.

### Lifetime

- P0 does not expire pins automatically. A configurable maximum pin age is a P1 item.
- Pins are in-memory only. After recovery, `horizon = visible_ts` and no older snapshots are
  available.

## Alternatives considered

- **Per-representation retention:** easy to get inconsistent, and violates the "one horizon"
  property tests rely on.
- **Time-based retention (keep N seconds):** simpler to operate, but makes correctness depend
  on timing. Can be layered on top as a pin policy later.
- **Lock-free pin registration:** possible with epoch schemes, but the "load `visible_ts`, then
  register" race is easy to get wrong. A lock is enough for P0.

## Consequences

- A forgotten pin stops GC. Phase 7 measures pin duration and version backlog.
- All reclaiming components query one function, which makes the invariant testable.
- The registry lock is on the transaction-begin path. That is acceptable for P0.
