# 0006. Snapshot registry and GC horizon

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-2
- **Related:** ADR 0003, ADR 0007, ADR 0008, README invariant 6, README open question 6

## Context

Version GC, column compaction and bitmap pruning all discard history. Invariant 6 forbids
discarding anything that an active snapshot, index build or checkpoint still needs. There
must be one place that defines how far back history must be kept.

## Decision

- A `SnapshotRegistry` hands out RAII `SnapshotPin` guards. Pins are taken by open
  transactions, explicit user pins (historical reads), index builds, segment builds and
  checkpoints in progress.
- `gc_horizon = min(pinned read_ts)`, or `visible_ts` when nothing is pinned.
- A version may be removed only if a **newer version of the same row exists with
  `commit_ts <= gc_horizon`**. A tombstone can be removed together with all older versions
  once it is at or below the horizon.
- Snapshot reads with `read_ts < gc_horizon` that are not pinned are rejected with
  `SnapshotTooOld`. A snapshot read is valid only through a pin.
- P0 does not expire pins automatically. A configurable maximum pin age is a P1 item.
- Pins are in-memory only. After recovery, no historical snapshots older than the recovered
  state are available.

## Alternatives considered

- **Per-representation retention:** easy to get inconsistent, and violates the "one horizon"
  property tests rely on.
- **Time-based retention (keep N seconds):** simpler to operate, but makes correctness depend
  on timing. Can be layered on top as a pin policy later.

## Consequences

- A forgotten pin stops GC. Phase 7 measures pin duration and version backlog.
- All reclaiming components query one function, which makes the invariant testable.
