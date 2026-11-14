# 0023. Group commit, three watermarks and an ordered publish stage

- **Status:** Accepted (2026-11-14, Phase 20 spec; agent judgment under the P2 delegation)
- **Date:** 2026-11-14
- **Phase / spec:** phase-20-commit-pipeline
- **Related:** ADR 0002 (WAL), ADR 0005 (snapshot isolation), ADR 0016 (synchronous
  maintenance), ADR 0017 (recent-change table), ADR 0019 (lock-hold invariant); Phase 10's
  group-commit decision

## Context

Today one mutex, the commit section, holds a commit's whole pipeline: validation, timestamp
assignment, the WAL append **and its `sync_data`**, the authority apply, the synchronous
representations, the commit stream and the publication of `visible_ts`. `commit_ts` is
always `visible_ts + 1`.

On honest disks this caps throughput at one commit per fsync, whatever the number of writers:
- local NVMe: 4 200/s at W = 1 and 3 800/s at W = 16;
- pd-balanced: 1 100/s;
- latency grows linearly with W.

These figures are from the GCP smoke run of 2026-11-14 and Phase 18's baseline. The fsync
share of the section is 95–98 %. Phase 10 left group commit undecided for lack of an honest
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
      - The first waiter that finds no sync in progress becomes the **leader**. It releases
        the durability state lock, then takes the WAL's sync point (appended-through timestamp
        and a sync handle of the current segment) under the `Durable` lock. It calls
        `sync_data` with no lock held, raises `durable_ts`, and wakes the waiters.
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
   - Draining means emptying the publish queue before anything else: syncing as the leader
     if the head is not durable, then publishing.
   - The holder keeps the section, so nothing new is sequenced, and it sees exactly today's
     quiescent state: `visible_ts == assigned_ts == durable meta`.
   - The drain lives in the section's acquisition function. Only the sequence and publish
     steps use the non-draining variant.

4. **Durability modes per transaction.**
   - **`Durability::Sync`** (default): `commit()` returns once the commit is durable and
     visible.
   - **`Durability::Async`:** `commit()` returns once the commit is visible (read-your-writes
     holds), possibly before it is durable.
   - **Crash semantics:** a crash loses a suffix of the commit order containing no acknowledged
     `Sync` commit. `Async` commits in that suffix are lost, and readers may have seen them.
     `Engine::sync()` makes everything assigned durable.

5. **Recovery tolerates a torn group.** With several unsynced frames, a crash can tear frame
   N + 1 while frame N + 2 survives, because page writeback mixes sectors.
   - In the **last** WAL segment, everything from the first invalid frame onward is a torn
     tail, and the valid frames after it are counted as `lost_after_tear` in the
     `RecoveryReport`.
   - Earlier segments, which a rollover synced, keep today's rule: an invalid frame followed
     by a valid one is corruption.
   - The timestamp-contiguity check still refuses a commit whose predecessor is missing.
   - This weakens ADR 0011's bit-rot detection in the last segment only, accepted for the
     group-commit throughput.

6. **Failure.** A failed append or sync poisons the engine. Every commit not yet known durable
   returns `CommitOutcomeUnknown` (not "durable"). Every wait loop (durability, the publish
   retry, the drain) re-checks the poison flag, and poisoning wakes all waiters. A panic in the
   sequence or publish step poisons through the existing unwind guard and releases the
   section.

7. **Fairness.** The section stays a `std::sync::Mutex`, which keeps ADR 0016's maintenance
   priority gate. Group commit shortens holds to validation, append and apply. Writer fairness
   under saturation is measured. A FIFO lock with a priority class is left for later if the
   measurement asks for it.

8. **Lock ranks (ADR 0019).** One new class, **`Durability`** (leader state). It is a leaf: no
   other lock is taken while holding it.
   - The order is `Commit` → `Durable` (WAL).
   - The leader, outside the section, takes `Durability`, releases it, then takes `Durable`.
   - A drainer that syncs takes `Durable` while holding `Commit`, which is today's order.

## Alternatives considered

- **A separate publish turnstile with the representation and subscription state moved out of
  the section** (this ADR's first draft). The agent review found that every section holder
  (checkpoint, freezes, attach, subscriptions, prune installs) would need its own drain, and
  that the state the publish step mutates would have no single owner. Flat combining under the
  one section keeps today's ownership and needs a drain only in the acquisition function.
- **Publish inside the section without releasing it across the fsync.** That holds the mutex
  across the fsync, which is the problem.
- **Parallel apply with out-of-order visibility masks** (Hekaton style). More throughput, but
  every authority and representation would need to tolerate holes. Out of scope for P2; the
  ordered publish stage is measured first.
- **`O_DSYNC` writes or `io_uring`.** Orthogonal. The leader can switch its sync primitive
  later.
- **Keep group commit off and recommend `Async`.** It gives up the durability default the
  e-shop needs (orders, payments).

## Consequences

- **Throughput** scales with concurrent committers up to the section's serial work per commit:
  validation, append and apply, about 50–80 µs on LSM in Phase 18. That is roughly
  12–20 k commits/s before the section saturates, against one commit per fsync today. Phase 21 (apply only touched tables) and later work
  on the apply raise that.
- **Commits in flight** are a new state. The debug cross-check, which reads storage, skips the
  comparison when the recent-change table's conflict is newer than the `visible_ts` loaded
  before the check. `commit_traced` returns both `assigned_ts` and `visible_ts`.
- **The LSM write stall** admits in `prepare`. Up to W in-flight commits can pass admission
  together, so the memtable budget can be overshot by W commits. Freezes also pay a drain,
  which can include one fsync. Both are accepted and measured.
- **Checkpoint capture, DDL and installs** pay a drain, which waits for at most the in-flight
  commits.
- **Recovery is unchanged:** the WAL stays ordered, and a crash loses only commits never
  acknowledged (or acknowledged `Async`).
- **Tests to add:**
  - the model checks `Sync` acknowledgement implies survival;
  - the crash loop crashes between append, sync and publish;
  - loom covers the leader handoff and the publish turnstile.
