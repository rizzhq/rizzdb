# Phase 69 — The Index-Attach Catch-up Is Bounded by Work and Time (`#39`)

- **Status:** Closed (2026-12-03; fast tier, local checks only; the full phase-close checks were still running at this commit)
- **Roadmap item:** `#39` (the catch-up bound; the format and memory caps and the backpressure
  and durability items are split into `#43`)
- **Goal:** A handover (an index or another synchronous representation attaching to the commit
  path) caught up in at most eight rounds per attach attempt, each round applying what was
  queued when it started. Rounds bound their number, not their size: when commits arrive
  faster than the catch-up applies them the rounds grow geometrically, up to the stream's
  65,536 records each, and one `maintain()` call ran for over 190 s in a debug build
  (Phase 25, decision-log row 37(d)). Under such a load the index might also never attach:
  every third attach found too much queued and the handover started over.

## Behavior

- **Catch-up by work, then by time** (`EngineInner::handover_attempt`,
  [ADR 0016 amendment](../adr/0016-synchronous-maintenance-and-non-blocking-reads.md#2026-12-03-phase-69-the-catch-up-is-bounded-by-work-and-time-and-slows-committers)):
  the catch-up first applies what the build left queued (one round, at most
  `stream_capacity` records). If more than N records (`work_batch`, 1,024) arrived
  meanwhile, the rest of the attempt runs with **committers slowed**: the maintenance
  priority gate stays raised, so every commit waits up to `maintenance_priority_wait` (2 ms)
  before its section, as it does for a waiting install. The catch-up goes on in batches of N
  until at most N records are behind, or until `EngineConfig::catch_up_slowdown` (new,
  200 ms, clock seam) has passed; the attach then takes what is left under the existing
  rules (at most N records; the third attempt up to 4 N mutations, otherwise the restart
  after `rebuild_backoff`). After an attach retry one more round applies what that attach
  found queued. The gate is lowered when the attempt ends, however it ends.
- **The bound of one handover step:** the build, at most three rounds of at most
  `stream_capacity` records, and `catch_up_slowdown` plus one batch; before, up to 24
  rounds.
- **Counters:** `SyncStats::catch_up_slowdowns` (attempts that slowed committers),
  `catch_up_timeouts` (slowed catch-ups that reached the deadline still behind).
- Unchanged: what an attach applies under the commit section, the restart and failure rules,
  and a catch-up that keeps up (no commit waits for it).

## Tests

- `sync_tests::handover::a_catch_up_behind_its_writers_slows_them_and_attaches`: two batches
  committed per batch applied, five times: one slowdown, the 24 commits after it wait at the
  gate, an ordinary attach (no retry, at most N records), the gate lowered, the
  representation exact at every snapshot; a rebuild without the load slows no one.
- `sync_tests::handover::a_slowed_catch_up_ends_at_its_deadline`: the same load without an
  end: the step returns after the deadline (a timeout before each of the three attach
  attempts, 19 batches in all), restarts after the backoff without a counted failure, and
  attaches exactly once the load stops.
- Mutation-checked: four faults (the gate not lowered, no round after a retry, no slowdown,
  the deadline compared strictly) each fail them.
- The existing handover tests (retries, the forced attach and its cap, one large commit,
  overflow, rebuild requests, the three-thread build) pass unchanged.

## Outcome

- Delivered as specified: a handover step's catch-up is bounded by work (three rounds of the
  queue) and time (`catch_up_slowdown`), and a catch-up that is behind slows committers until
  it attaches or the deadline passes.
- **Not done:**
  - No measurement under a real saturating load (threads, a release build): the behaviour is
    shown by the two deterministic tests only. What 200 ms of commits delayed by up to 2 ms
    costs a write-heavy workload while an index attaches was not measured, and the bench's
    `SyncLine` does not print the two new counters.
  - A load that outruns the catch-up even with every commit delayed still restarts the
    handover after each third attach (counted; see the ADR amendment).
  - The rest of `#39` is `#43`: the manifest snapshot limit, bitmap value-code
    reclamation, the per-row-group byte bound, accounting under `memory_budget`, streaming
    WAL replay, a slowdown stage before `WriteStalled`, a durable failure state for failed
    ordered-index builds, long-snapshot GC.
