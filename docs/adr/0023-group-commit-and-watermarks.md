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

**1. Three watermarks** replace the single `visible_ts`:

| Watermark | Meaning |
| --- | --- |
| `assigned_ts` | Highest `commit_ts` handed out. Advanced only in the commit section |
| `durable_ts` | Every commit at or below it is synced to the WAL |
| `visible_ts` | Every commit at or below it is applied, represented and published; snapshots read at it |

- **Invariants:** `visible_ts ≤ assigned_ts` and `durable_ts ≤ assigned_ts`.
- **Ordering:** commits become visible strictly in `commit_ts` order.
- **Durability:** for a commit with durability `Sync`, *visible implies durable*.
- `commit_ts == visible_ts + 1` holds no longer; `commit_ts == assigned_ts + 1` replaces it.

**2. The pipeline** is split into four stages:

1. **Prepare**, outside any lock (unchanged).
2. **Sequence**, in the commit section, which is now short:
   - prune and validate against the recent-change table;
   - assign `commit_ts = assigned_ts + 1`;
   - **record the commit's keys in the recent-change table**;
   - **append the record to the WAL without syncing it**;
   - advance `assigned_ts`;
   - take a publish ticket.

   Recording the keys at sequence time is what makes first-committer-wins correct with
   in-flight commits: a later validator sees the conflict even before the earlier commit is
   visible. Its own snapshot cannot contain the earlier commit, because `read_ts ≤ visible_ts`.
3. **Durability**, outside the section. A `Sync` commit waits until `durable_ts ≥ commit_ts`.
   - **Leader:** the first waiter to find no sync in progress becomes the leader.
   - **What the leader syncs:** it reads the WAL's appended-through timestamp and a sync
     handle of the current segment (briefly under the WAL lock), calls `sync_data` without
     any lock held, raises `durable_ts`, and wakes the waiters.
   - **Followers:** they wait on a condition variable.
   - **Rollover:** a segment rollover syncs the old segment before the new segment's header is
     written, so a durable prefix never has a gap.
4. **Publish**, outside the section, in ticket (`commit_ts`) order. The commit waits until
   `visible_ts == commit_ts − 1`, then, as today, in this order:
   - applies to the authorities;
   - applies the synchronous representations;
   - pushes to the commit stream;
   - stores `visible_ts = commit_ts` and wakes the next ticket.

   Only one commit publishes at a time, by construction.

**3. Durability modes per transaction.**
- **`Durability::Sync`** (default): `commit()` returns after the commit is durable and
  visible.
- **`Durability::Async`:** the publish stage does not wait for durability, so a crash can lose
  a visible commit. The loss is bounded: the commit is in the WAL buffer of the OS, and every
  later `Sync` commit makes it durable, because the WAL is ordered. `Engine::sync()` makes
  everything assigned durable.

  The publish stage itself stays ordered. A `Sync` commit behind an `Async` one waits for its
  own durability, which covers the `Async` one too. So every committed state a `Sync` commit
  acknowledges, or a reader saw before it, survives except later `Async` commits.

**4. Drain for everyone else.** Every holder of the commit section other than a data commit
first **drains**: it waits until `visible_ts == assigned_ts` while holding the section, so
nothing is in flight. These holders are:
- DDL;
- checkpoint capture;
- index prune installs;
- generation swaps;
- the LSM's structural installs that take the section today.

With nothing in flight, everything such a holder relied on (no commit between its reads,
`visible_ts` fixed) holds as before. DDL then writes and syncs its record inside the section,
as today.

**5. Failure.** A WAL append or sync failure poisons the engine, as today. Every commit not yet
known durable returns `CommitOutcomeUnknown`. A failure while publishing (an authority unwind)
poisons. Its successors in the ticket order see the poison and return `CommitOutcomeUnknown`:
they are durable but cannot become visible in this process. Recovery replays them.

**6. Fair admission.** The commit section becomes a FIFO ticket lock (`CommitLock`): a mutex
plus a ticket counter and a condition variable. The 4.3 s single-commit outliers of Phase 10
came from the unfair `std::sync::Mutex` under saturation.

**7. Lock ranks (ADR 0019).** Two new classes, timed like the others:
- **`Durability`:** the leader's state and the WAL's sync handoff. Rank below `Commit`: never
  taken while holding the commit section, except by the drain, which waits on it as a
  condition, not as a lock.
- **`Publish`:** the turnstile. The publish stage takes `Store` (read) and the representation
  locks below it, as today's section does.

## Alternatives considered

- **Keep the publish stage inside the commit section and only take the fsync out.** Simpler:
  visibility stays sequenced by the mutex. But after the append the section would have to
  wait for durability before applying, so it would hold the mutex across the fsync again,
  which is the problem. A variant that applies first and publishes `visible_ts` later breaks
  the guarantee that readers never see an applied but unpublished state: authorities serve
  `read_ts`-filtered versions, but LSM memtables and the synchronous representations assume
  application in publication order.
- **Parallel apply with out-of-order visibility masks** (Hekaton style). More throughput, but
  every authority and representation would need to tolerate holes. Out of scope for P2; the
  ordered publish stage is measured first.
- **`O_DSYNC` writes or `io_uring`.** Orthogonal. The leader can switch its sync primitive
  later.
- **Keep group commit off and recommend `Async`.** It gives up the durability default the
  e-shop needs (orders, payments).

## Consequences

- **Throughput** scales with concurrent committers up to the publish stage's apply cost
  (Phase 18: about 40–60 µs per commit on LSM), so roughly 15–25 k commits/s on one core
  before the publish stage saturates. Phase 21 (apply only touched tables) and later work
  on the apply raise that.
- **Commits in flight** are a new state. Debug cross-checks that read storage must treat
  conflicts in (`visible_ts`, `assigned_ts`] as known from the recent-change table only.
- **Checkpoint capture, DDL and installs** pay a drain, which waits for at most the in-flight
  commits.
- **Recovery is unchanged:** the WAL stays ordered, and a crash loses only commits never
  acknowledged (or acknowledged `Async`).
- **Tests to add:**
  - the model checks `Sync` acknowledgement implies survival;
  - the crash loop crashes between append, sync and publish;
  - loom covers the leader handoff and the publish turnstile.
