# ADR-0023 — Group commit, three watermarks and an ordered publish stage

- **Status:** accepted
- **Created:** 2026-11-14
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0019](0019-lock-hold-invariant.md)
- **Amended by:** [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0039](0039-owned-sessions-and-engine-close.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md)
- **Related:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md)

## Context

Today one mutex, the commit section, holds a commit's whole pipeline: validation, timestamp
assignment, the WAL append **and its `sync_data`**, the authority apply, the synchronous
representations, the commit stream and the publication of `visible_ts`. `commit_ts` is
always `visible_ts + 1`.

On honest disks this caps throughput at one commit per fsync, whatever the number of writers:
- local NVMe: 4 200/s at W = 1 and 3 800/s at W = 16;
- pd-balanced: 1 100/s;
- latency grows linearly with W.

These figures are from the GCP smoke run of 2026-11-14 and the earlier baseline. The fsync
share of the section is 95–98 %. [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md) left group commit open pending real-disk
device; that is now settled. The e-shop goal needs short, durable commits at high concurrency.

## Decision

1. **Three watermarks** replace the single `visible_ts`:

   | Watermark | Meaning |
   | --- | --- |
   | `assigned_ts` | Highest `commit_ts` handed out and appended to the WAL. Advanced only in the commit section |
   | `durable_ts` | Every commit at or below it is synced to the WAL. Monotonic |
   | `visible_ts` | Every commit at or below it is applied, represented and published; snapshots read at it |

   - `visible_ts ≤ assigned_ts` and `durable_ts ≤ assigned_ts`.
   - Commits become visible strictly in `commit_ts` order.
   - A commit with durability `Sync` is visible only once durable.
   - `commit_ts == assigned_ts + 1` replaces `commit_ts == visible_ts + 1`.
   - `DurableMeta.visible_ts` (the log crate's) now means *appended through*. It equals
     `visible_ts` only while the pipeline is drained, which is when the checkpoint header reads
     it.

2. **All commit-section state stays under the commit section** (one lock, as today):
   - `Durable`;
   - the recent-change table;
   - the synchronous representations;
   - subscriptions;
   - catalog history;
   - the new **publish queue**.

   The pipeline releases and re-takes the section around the fsync instead of splitting the
   state across locks:

   1. **Prepare**, outside any lock (unchanged).
   2. **Sequence**, in the section.
      - Prune and validate against the recent-change table, as today.
      - Validate the record against the log's meta rules and the size limit. A
        `TransactionTooLarge` returns here, before anything changes.
      - Assign `commit_ts = assigned_ts + 1` and append the record to the WAL **without
        syncing**. An append error poisons.
      - Then record the keys in the recent-change table, advance `assigned_ts`, and push
        `(record, prevs, durability)` to the publish queue.

      Keys recorded at sequence time make first-committer-wins correct with in-flight
      commits. The conflict horizon is at most `visible_ts`, below every in-flight timestamp,
      so pruning never removes an in-flight entry.
   3. **Durability**, outside the section. A `Sync` commit waits until
      `durable_ts ≥ commit_ts`.
      - After each append, the sequence step publishes the **sync point**,
        `(appended_through, Arc<SyncHandle>)` of the current segment, into a leaf cell (a
        small mutex, `LockClass::Durability`, taken with nothing else held).
      - The first waiter that finds no sync in progress becomes the **leader**. It reads the
        sync point from the cell, calls `sync_data` with no lock held, raises `durable_ts`
        with `fetch_max`, and wakes the waiters. The leader never takes the commit section.
      - A drop guard on leadership clears the in-progress flag, poisons and wakes all if the
        leader unwinds.
      - A segment rollover syncs the old segment before writing the new segment's header.
      - A **sync failure** permanently fails the WAL: later appends and syncs return
        `CommitOutcomeUnknown`, and `durable_ts` never rises again. This guards against a
        later `fsync` succeeding after the kernel dropped dirty pages. The engine is poisoned
        and every waiter is woken.
   4. **Publish (flat combining)**, in the section. The commit re-takes the section and
      publishes the queue's head in `commit_ts` order, for as long as the head is publishable.
      - A head is publishable when it is `Async`, or `Sync` and durable.
      - Each publish runs today's body: authority apply, synchronous representations, commit
        stream, `visible_ts = commit_ts`.
      - It stops at the first head that is not publishable.
      - The commit returns once `visible_ts ≥ commit_ts`. If its own entry is still queued
        behind a non-durable `Sync` head, it waits for durability (or becomes the leader) and
        tries again.

      Whoever holds the section publishes what is ready, so publication never waits on a
      thread that is not running.

3. **Every other holder of the section drains.** These are DDL, checkpoint capture, header
   capture, LSM freeze and merge installs, index prune installs, handover attach,
   subscriptions, projection installs and rebuild requests: every caller of
   `commit_section`, `committer_section`, `maintenance_section` and `install_section`
   except the sequence and publish steps.
   - Draining means two things before anything else.
     - If `durable_ts < assigned_ts`, the holder syncs to `assigned_ts` itself: it reads the
       sync point and calls `sync_data`. It never waits for an outside leader, so there is no
       wait cycle with a leader.
     - It then publishes the whole queue.
   - **Rule: nothing persisted may cover a timestamp above `durable_ts`.** Checkpoints and
     component `replay_from` edits run only in drained sections, where
     `durable_ts == assigned_ts == visible_ts`.
   - The holder keeps the section, so nothing new is sequenced, and it sees exactly today's
     quiescent state: `visible_ts == assigned_ts == durable meta`.
   - The drain lives in the section's acquisition function. Only the sequence and publish
     steps use the non-draining variant.

4. **Durability modes per transaction.**
   - **`Durability::Sync`** (default): `commit()` returns once the commit is durable and
     visible.
   - **`Durability::Async`:** `commit()` returns once the commit is visible (read-your-writes
     holds), possibly before it is durable. An `Async` commit queued behind a non-durable
     `Sync` commit still waits for that commit's fsync, because visibility is in order.
   - **Crash semantics:** a crash loses a suffix of the commit order containing no acknowledged
     `Sync` commit. `Async` commits in that suffix are lost, and readers may have seen them.
     `Engine::sync()` makes everything assigned durable.

5. **Recovery tolerates a torn group, and only that.** With several unsynced frames, a crash
   can tear frame N + 1 while frame N + 2 survives, because page writeback mixes sectors.
   - **WAL format 3:** the frame header gains `synced_through`, the `durable_ts` known when
     the frame was appended. Decision D2 means no format-2 compatibility is kept.
   - **Accepted tear:** recovery treats an invalid frame N + 1 as a torn tail only if every
     valid frame after it in the segment has `synced_through < N + 1`. Then frame N + 1 was
     never known durable. Everything else is corruption, as today, so [ADR-0011](0011-deterministic-io-and-simulation.md)'s bit-rot
     detection holds for every frame a sync covered.
   - **Cleanup before new commits:** the valid frames after an accepted tear are counted as
     `lost_after_tear`. Before any new commit, recovery installs the manifest at N, then
     truncates the segment at the tear and syncs it. This is the existing truncation path,
     so stale frames never share a segment with reused timestamps.

6. **Failure.** A failed append or sync poisons the engine. Any failure after a commit was
   sequenced returns `CommitOutcomeUnknown`, never `Poisoned`, because the record is in the
   WAL. Every wait loop (durability, the publish
   retry, the drain) re-checks the poison flag, and poisoning wakes all waiters. A panic in the
   sequence or publish step poisons through the existing unwind guard and releases the
   section.

7. **Fairness.** The section stays a `std::sync::Mutex`, which keeps [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md)'s maintenance
   priority gate. Group commit shortens holds to validation, append and apply. Writer fairness
   under saturation is measured. A FIFO lock with a priority class is left for later if the
   measurement asks for it.

8. **Lock ranks ([ADR-0019](0019-lock-hold-invariant.md)).** One new class, **`Durability`** (leader state). It is a leaf: no
   other lock is taken while holding it.
   - The WAL stays inside the commit section's state, as today.
   - The sync-point cell and the leader state are `Durability` leaves, taken briefly with
     nothing else held, or under `Commit` by the sequence step and drainers.
   - No thread waits for another while holding `Durability`.

## Alternatives considered

- **A separate publish turnstile with the representation and subscription state moved out of
  the section** (this ADR's first draft). Design review found that every section holder
  (checkpoint, freezes, attach, subscriptions, prune installs) would need its own drain, and
  that the state the publish step mutates would have no single owner. Flat combining under the
  one section keeps today's ownership and needs a drain only in the acquisition function.
- **Publish inside the section without releasing it across the fsync.** That holds the mutex
  across the fsync, which is the problem.
- **Parallel apply with out-of-order visibility masks** (Hekaton style). More throughput, but
  every authority and representation would need to tolerate holes. Deferred; the
  ordered publish stage is measured first.
- **`O_DSYNC` writes or `io_uring`.** Orthogonal. The leader can switch its sync primitive
  later.
- **Keep group commit off and recommend `Async`.** It gives up the durability default the
  e-shop needs (orders, payments).

## Consequences

- **Throughput** scales with concurrent committers up to the section's serial work per commit:
  validation, append and apply, about 50–80 µs on LSM. That is roughly
  12–20 k commits/s before the section saturates, against one commit per fsync today. Applying commits only to touched tables ([ADR-0024](0024-narrow-table-storage-traits.md)) and later work
  on the apply raise that.
- **Commits in flight** are a new state. The debug cross-check, which reads storage, skips the
  comparison when the recent-change table's conflict is newer than the `visible_ts` loaded
  before the check. `commit_traced` returns both `assigned_ts` and `visible_ts`.
- **The LSM write stall** admits in `prepare`. Up to W in-flight commits can pass admission
  together, so the memtable budget can be overshot by W commits. Freezes also pay a drain,
  which can include one fsync. Both are accepted and measured.
- **Checkpoint capture, DDL and installs** pay a drain, which waits for at most the in-flight
  commits.
- **Recovery changes in one place, the torn-group rule** (with WAL format 3). The WAL stays
  ordered, and a crash loses only commits never acknowledged, or acknowledged `Async`.
- **Rollovers:** a rollover in the sequence step syncs the old segment, the new header and the
  directory inside the section, and then raises `durable_ts`. It counts against the
  single-commit latency bound.
- **Tests to add:**
  - the model checks `Sync` acknowledgement implies survival;
  - the crash loop crashes between append, sync and publish;
  - loom covers the leader handoff and the publish turnstile.

## Amendments

### 2026-11-15

1. **Decision 5's bit-rot claim is narrowed.** `synced_through` protects a frame only once a
   later frame, appended after the sync that covered it, carries the higher value. The
   **final group** of the last segment, synced with no later frame appended before the crash,
   has no such witness: bit rot in it reads as a torn group, and its frames are dropped as
   `lost_after_tear`, acknowledged `Sync` commits included. The same holds, briefly, for a frame
   appended between a sync's return and the raise of the synced-through value (it carries the
   older value). This window is inherent to a single sync per group: closing it would need a
   second sync (a witness frame) per group. Mitigations: recovery always starts a fresh
   segment, so a recovered segment is never the last one again; a clean close (`Engine` drop)
   syncs and starts a new empty segment ("seal"), so after a clean shutdown the last group is
   in a segment that admits no tear; the loss is reported in the open result
   (`RecoveryReport::{torn_tail, lost_after_tear}`). No strict mode that refuses such a
   recovery is offered.
2. **Syncs of one WAL are serialized** (one mutex across `sync_data` and the failure flag):
   handles share one open file description, so a concurrent `fdatasync` could succeed after
   another consumed the error. A drainer or rollover holding the commit section may wait for
   one in-progress sync there.

### 2026-11-26

Changes from the initial decision:

- The WAL segment format and the payload format are 6, not 3; frames keep `synced_through` and formats 2–5 are refused.
- Publish applies only the tables a commit touched, not every authority ([ADR-0024](0024-narrow-table-storage-traits.md) decision 3).
- `Closed` is also checked in the section before a timestamp is assigned, and the WAL seal is part of the close ([ADR-0039](0039-owned-sessions-and-engine-close.md) decision 3).
- The drain list's "projection installs" are gone ([ADR-0035](0035-resident-projections-retired.md)).
- Checked and unchanged: `Txn::prepare` runs outside the commit section; the record's byte encoding and size check run inside it, as decision 2.2 says.

### 2026-12-09 — [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md)

Preserves `synced_through` group-commit recovery across the `RZWAL\0\0\x07` segment format bump.

### 2026-12-13 — [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md)

Centralizes WAL sync, watermark updates, and `CommitOutcomeUnknown`/`Poisoned` transitions in `CommitFence`.

### 2026-12-15 — [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

Appends `KIND_TXN_CHUNK` frames outside `CommitSection` while preserving group-commit `durable_ts`/`visible_ts` ordering on `KIND_TXN_COMMIT`.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Replaces `SyncReps` publish apply with bounded signed-delta updates on derived segment indexes.

### 2026-12-22 — [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md)

Exposes `RecoveryReport::discarded_tail_bytes` and verifies raw WAL tails (`require_clean_tail = true`) during read-only offline `verify`.

### 2026-12-31

Refines Decision 5's torn-group rule under [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md) non-timestamped `TxnChunk` / `TxnAbort` frames so recovery never inspects unverified torn bytes at `pos`:

- `torn_group_window` decides solely from CRC-verified frames after `pos`: every surviving frame
  must carry `synced_through < torn` (`torn = last_ts + 1`) and every timestamped post-tear frame
  must satisfy `ts >= min_ts` while advancing `min_ts = ts + 1` (rejecting both `ts < torn` and
  duplicate or regressing post-tear timestamps as `WalCorrupted`).
- Allowing the first surviving unsynced post-tear frame to carry `ts == torn` with
  `synced_through < torn` recovers cleanly when a sparse-sector crash zeroes or corrupts the header
  of an unsynced `TxnChunk` / `TxnAbort` preceding an unsynced `Single(torn)` or `TxnCommit(torn)`.
- Covered-segment chunk scanning (`WalReader::scan_covered_segment_for_chunks`) propagates
  `Vfs::open_read` I/O errors directly as `Error::Io` rather than skipping the segment.

