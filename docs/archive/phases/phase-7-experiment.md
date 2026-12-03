# Phase 7 — First end-to-end experiment

- **Status:** Implemented (2026-11-01; approved 2026-11-01, agent judgment; decisions delegated by the user)
- **Plan section:** [`docs/prototype-plan.md` → Phase 7](../prototype-plan.md#phase-7--first-end-to-end-experiment-2-weeks)
- **ADRs:** 0003, 0006, 0007, 0008, 0010, 0011 (amended below)

## Goal and exit criteria

Run the whole prototype on a table of at least 1M rows under a concurrent workload, check its
results, crash it repeatedly, and measure. The value hypotheses V1–V4 are decided by numbers
whose thresholds and methods are fixed **here, before measuring**. A falsified hypothesis is a
valid result.

Exit criteria:

1. **Scale.** 1 000 000 rows loaded through the normal commit path in batched commits; a
   concurrent workload runs on that table with a projection and an index maintained in the
   background.
2. **Correctness under load.** In the *correctness run* (1M rows, at least 1 hour, profile with
   debug assertions), every query answered through a forced column or index path equals the row
   path at the same snapshot, and every recorded result (point reads, aggregates, facet counts)
   equals the **shadow oracle** at its snapshot. Zero divergences.
3. **Crash loop.** At least 20 deterministic crash/recover/continue iterations at 20 000 rows,
   each recovering to the model state at `A` or `A + 1` (see "Crash loop"), with representations
   rebuilt and answering correctly; plus one timed crash and recovery at 1M rows.
4. **Measurements recorded** in `docs/archive/experiments/phase-7-results.md`, each with the run it
   comes from: write amplification (WAL only, WAL + checkpoints), delta backlog, row-store
   version backlog, snapshot pin duration, compaction duration and throughput, memory per row
   with a breakdown, p50/p95/p99 latencies, index false-positive rate, coverage fallback rate,
   recovery and rebuild times at 1M, and V1–V4 with a verdict each.
5. **Findings write-up** (`docs/archive/experiments/phase-7-findings.md`) feeding the storage-engine RFC.

Deviation from the plan: the plan's exit asks for a multi-hour run; this spec requires one hour
(on demand, not in CI) and records the duration achieved. Commit throughput (ADR 0003) is
reported but not interpreted: `SimVfs` makes `fsync` a memory copy.

## Scope

**In scope:**

- **Item 0, test infrastructure and instrumentation** (not engine performance work):
  - `SimVfs`: free a file object once no directory entry, durable entry or pending operation
    refers to it; incremental durable sync for append-only files (no lost ranges);
    `appended_bytes(prefix)` and `resident_bytes()` counters.
  - Engine accessors: projection delta length, last build and compaction durations, index bitmap
    copy-on-write clone count.
- A crate `rizzdb-bench` (library + binary `rizzdb-experiment`): Zipf generator, loader, workload
  driver, shadow oracle, measurements, the runs below; short variants as CI tests.
- The two documents.

**Out of scope:** engine performance work (findings may recommend it), disk I/O, comparisons
with other databases, persisted representations, building representations before the load
(incremental load is optional and reported only if run).

## Design

### Data

`items(id Int64 PK, category Text NOT NULL, value Int64 NULL, payload Json NULL)`:

- `category`: Zipf over 1 000 categories `c0000…c0999`, `s = 1.1` (top category ≈ 17.9 %, rank
  100 ≈ 0.11 %). V3 picks categories by measured counts closest to 5 %, 1 %, 0.5 %, 0.1 %.
- `value`: uniform `0..1_000_000`, 1 % NULL. `payload`: `{"n":…,"tag":…}`, 50 % NULL.
- Loaded with ids `0..N` in commits of 1 000 rows; then `create_projection(items_p: id, category,
  value)` and `create_index(items_category)`, built by maintenance, then one compaction and `gc`.
- Engine config for all runs: `SimVfs`, WAL `segment_size` 4 MiB, stream capacity 65 536,
  `ThreadExecutor` maintenance.

### Shadow oracle

Writers know every committed write set exactly (key → new `(category, value)` or delete, with the
commit timestamp returned by `commit`). Readers record `(read_ts, query, result)`. After the run
(or periodically, from a bounded log), the oracle replays committed write sets in timestamp
order over a `key → (category, value)` map with per-category `COUNT` and `SUM(value)`, and at
each timestamp compares every recorded result taken at that snapshot:

- point reads by key: row content (category, value);
- `SUM(value)`, `COUNT(*)` grouped by category: exact (Int64);
- facet counts and `category = c` lookups: counts per category, lookup row count.

This checks commit apply, GC, the stream and every path at 1M rows, at O(rows) memory. The
reduced-scale model oracle of the earlier draft is replaced by it; the full model still checks
the crash loop.

### Runs

| Run | Writers | Readers | Background | Purpose |
| --- | --- | --- | --- | --- |
| correctness | 4, unpaced | 4: point, historical (`read_at` ≤ 1 s, a rolling history pin), aggregate, facet; every query on row + applicable forced paths + auto | GC 100 ms, compaction 5 s, index rebuild 60 s, checkpoint 30 s | criterion 2; FP and fallback rates |
| measure-latency | 2, paced | 2: point reads, index lookups, column aggregates (no row-path full scans) | GC 100 ms, compaction 10 s | latencies, pin duration, backlogs, compaction |
| V1, V3 | none | 1, quiescent at a pinned snapshot | none | hypotheses |
| V2 | paced updates | none | GC 100 ms; no compaction, rebuild or checkpoint | hypothesis; a second, reported-only figure with compaction every 10 s |
| V4 | none | none | settled (after compaction and `gc`) | hypothesis, in one process |
| recovery-1m | — | — | — | timed checkpoint + crash + recover + rebuild at 1M |

The correctness run uses a profile with `opt-level = 3` and `debug-assertions = true`; all
measurement runs use plain `release`.

### Crash loop

20 000 rows, deterministic single driver (one transaction at a time, seeded; concurrency is
covered by the stress tests): repeat ≥ 20 times — arm `halt_after(n)`, run transactions and
maintenance until the halt, crash, recover. With `A` the last acknowledged commit, recovery
must land on `A` or `A + 1` (the in-flight transaction, known from `CommitOutcomeUnknown`),
compared with the model by key and content (RowIds of lost inserts may differ). Then the
projection and index are rebuilt and compared (aggregate per category and every category's
lookup) with the model; the driver continues on the recovered database with a model rebuilt from
the surviving history.

### Measurements

- **Latency:** paced operations are timed from their intended start (no coordinated omission);
  p50/p95/p99 from sorted samples, per operation and path.
- **V2 lag:** sample every 10 ms `(now, visible_ts, complete_through)` for the projection and the
  index; lag = `now − publish time of complete_through + 1` (0 when caught up), from a map of
  commit timestamps to publish instants recorded by writers; p99 over samples (10 ms
  resolution). A rate is *sustained* if committed updated rows reach ≥ 95 % of the target, lag
  does not grow over the window and no subscription disconnects. "Updated rows/s" counts
  committed row updates only.
- **Write amplification:** `SimVfs::appended_bytes("wal-")` (and `+ "checkpoint-"`) divided by
  the logical bytes written: encoded row size for puts, 8 bytes for deletes.
- **Backlogs:** projection delta length and row-store version count, sampled; max and p99.
- **Pin duration:** snapshot lifetimes in the measure-latency run; p50/p99.
- **Compaction:** duration and rows/s from the engine's build-duration accessor.
- **Memory (V4):** a counting global allocator (`stats_alloc`, no `unsafe` in workspace code),
  in one process: allocated bytes after load (+ `gc`), after the projection is built and
  compacted, after the index is built, each minus `SimVfs::resident_bytes()`. Reported as row
  store (including `DurableState`), projection, index; per row.
- **FP rate, fallback rate:** `IndexStats::false_positives / candidates`; NotCovered share of
  forced executions and auto fallbacks in the correctness run.

### Value hypotheses (thresholds and methods fixed before measuring)

| # | Method | Verdict rule |
| --- | --- | --- |
| V1 | `SUM(value) GROUP BY category`, quiescent, at a pinned snapshot; delta fraction 0 %, 1 %, 5 %, 20 % = distinct rows updated (updates only, 1 000-row commits) after a compaction, pumped, then `gc`; achieved fraction verified by the delta-length accessor; 2 warm-up runs, then 9 interleaved row/column pairs, `rizzdb_query::execute` timed end to end; medians | **Confirmed** if column ≥ 5× faster than row at 0 %, 1 % and 5 %; 20 % reported only. A reported-only micro-measurement times segment decode + aggregate on the `rizzdb-column` API directly, to separate representation from materialization cost. |
| V2 | as defined above, 10 000 updated rows/s (100 rows per commit, 100 commits/s) for 30 s, pump-only | **Confirmed** if p99 lag ≤ 100 ms for projection and index at a sustained 10 000 rows/s; otherwise also report the highest sustained rate |
| V3 | `category = c` selecting `id`, `category`, `value` (projection columns) plus `COUNT(*)`, quiescent, pinned; categories at about 0.1 %, 0.5 %, 1 %, 5 %; same timing method as V1, index vs column | **Confirmed** if index ≥ 10× faster than column at every category ≤ 1 % |
| V4 | allocated bytes with projection + index vs row store only, as above | **Confirmed** if ≤ 2× |

### ADR 0011 amendment

The experiment binary (`rizzdb-experiment`) may spawn threads and read process information; it is
not engine code. A crate-level `allow` names this amendment.

## Test plan

| Exit criterion | Tests / runs |
| --- | --- |
| 0 | `SimVfs` unit tests: freed files, incremental sync equivalent to full sync under faults, counters |
| 1, 2 | `rizzdb-experiment correctness` (1M rows, 1 h); CI test: 20 000 rows, 3 s, shadow oracle |
| 3 | Crash-loop test (20 iterations at 20 000 rows; CI variant 5 at 5 000); `recovery-1m` run |
| 4, 5 | `rizzdb-experiment v1|v2|v3|v4|latency|recovery`; results and findings documents |

## Open questions

None; resolved by agent judgment (decisions delegated by the user): the runs and methods above;
shadow oracle instead of a reduced-scale model oracle; one-hour correctness run; `SimVfs` only.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-7/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | `SimVfs` fixes and counters; engine accessors | Unit tests | — | Reviewed | |
| 1 | `rizzdb-bench`: data, loader, workload driver, shadow oracle, correctness run | CI correctness test | 0 | Reviewed | |
| 2 | Crash loop and 1M recovery | Exit criterion 3 | 1 | Reviewed | |
| 3 | V1–V4 and measurement runs; results and findings | Exit criteria 1, 4, 5 | 2 | Reviewed | |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

- Item 1: a 60 s correctness run at 1M rows (`release-checked`) on 2026-11-01: setup 25.5 s,
  866 232 commits (unpaced writers, about 14 000 commits/s on `SimVfs`), 543 observations, 0
  divergences; readers are slow because every aggregate also runs the row path over 1M rows.
- Item 1, deviation: the one-hour correctness run paces writers at 2 000 commits/s in total
  (`--commit-rate`): unpaced, the oracle's record of committed write sets (about 14 000
  commits/s) would not fit in the machine's 15 GB within an hour.
- Item 1: the first one-hour attempt was killed by the OOM killer after 57 minutes (15 GB RSS).
  Two causes, both in the harness: the oracle kept every commit and observation until the end,
  and the writers' 20 % inserts against 10 % deletes grew the table by about 1 100 rows/s.
  Fixes: a streaming oracle that processes everything below a watermark (minimum of
  `visible_ts`, the history pin and per-thread markers published under a gate), and 15 %
  inserts / 15 % deletes / 70 % updates (the spec left the mix open; the first attempt used
  20 / 10 / 70). A 10-minute run before the gate fix found a watermark race (a historical read below
  an advanced watermark), reported as "arrived below the watermark", not a divergence.
- Item 1: the one-hour correctness run (2026-11-01, `release-checked`, 1M rows, 2 000
  commits/s) ran 3 602 s: 6 774 552 commits, 25 199 444 rows written, 17 719 observations (3 520
  historical) checked by the shadow oracle, 0 divergences; 58 index rebuilds, 550 compactions,
  111 checkpoints, no maintenance panics. RSS grew from 2.7 GB to 8.9 GB peak. A 10-minute
  diagnostic with the counting allocator (`rizzdb-memory --workload 600`) showed live heap flat
  at 1.2–1.8 GB (oscillating with the compaction cycle) and `SimVfs` flat at about 155 MiB, so
  the RSS growth is allocator retention (glibc arenas under many threads), not an engine leak.
- Item 3, code review fixes and method decisions (2026-11-01):
  - The one-hour run checked row and forced paths only; the unforced (automatic) path the
    "Runs" table asks for was added after it (compared with the row path; fallbacks counted),
    and a 10-minute 1M-row run with it is recorded in the results.
  - V2 "lag does not grow" is decided by a least-squares fit of lag against time: growth over
    the window ≤ 10 ms for projection and index. Each V2 window starts after the previous
    window's backlog drained (coverage at `visible_ts`, then 1 s idle).
  - Latency run: forced-path refusals (`NotCovered`) are counted per operation and reported
    beside the latencies, which cover answered executions only. The row-store version count
    walks the store under its read lock, so it is sampled once a second (not every 100 ms) and
    its lock hold time is reported. A checkpoint runs every 10 s so the WAL + checkpoint write
    amplification is a steady-state figure; it includes `MANIFEST-*` bytes. The index readers
    use facet counts (`COUNT(*) WHERE category = c` on the index path) rather than lookups
    returning rows. Compaction duration is reported as the mean build duration; index
    rebuild duration comes from `recovery-1m`.
  - V4 subtracts the `SimVfs` buffers' heap capacity (growth slack included), not their length;
    the V4 run checkpoints after the load so the loaded WAL is not counted. `recovery-1m`
    reports durable bytes.
  - The V1 micro-measurement still materializes a `Value` per cell: `rizzdb-column` exposes
    values only (no dictionary codes or typed blocks), so it is a lower bound for the current
    API, not for the representation.
- Item 2: the crash loop's "model" is the key → content map the shadow oracle uses (the full
  MVCC model adds nothing for a single driver). 20 iterations at 20 000 rows (release, seed 1):
  18 recoveries at `A`, 2 at `A + 1`, 10 321 acknowledged commits, 32 checkpoints before halts,
  2.9 s. The 1M recovery timing is recorded with the measurements. One maintenance round builds
  both representations, so their rebuild is reported as one duration.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 `SimVfs` leaks removed files | Item 0 frees them |
| spec | agent review 1 | 2 every `SimVfs` sync copies the whole file | Item 0 incremental sync; 4 MiB WAL segments |
| spec | agent review 1 | 3 cross-path row scans starve the sequencer | Separate correctness and measurement runs |
| spec | agent review 1 | 4 V2 confounded and under-defined | Pump-only window; metric and "sustained" defined; background figure reported only |
| spec | agent review 1 | 5 RSS denominator polluted | Counting allocator in one process, `SimVfs` bytes subtracted, breakdown |
| spec | agent review 1 | 6 plan drift (long run, FP rate, fallbacks, version backlog, restart cost) | 1 h run with recorded deviation; metrics and 1M recovery added |
| spec | agent review 1 | 7 V1/V3 conditions unspecified | Quiescent pinned runs, delta control and verification, warm-up, interleaving, projection columns |
| spec | agent review 1 | 8 cross-path oracle weak; historical reads below coverage | Shadow oracle; NotCovered counted, not a divergence; rolling history pin |
| spec | agent review 1 | 9 reduced-scale oracle gaps; recorder not reusable | Replaced by the shadow oracle at 1M (multi-container bitmaps covered) |
| spec | agent review 1 | 10 crash-loop model state with concurrency | Deterministic single driver; `A`/`A + 1`; key-content comparison |
| spec | agent review 1 | 11 index copy-on-write clones under readers | Clone counter; no index readers in the V2 run |
| spec | agent review 1 | 12 V1 measures materialization | Reported-only micro-measurement on `rizzdb-column` |
| spec | agent review 1 | 13 WA and compaction need instrumentation | `appended_bytes`, build durations in item 0 |
| spec | agent review 1 | 14 latency coordinated omission; ambiguous "scan" | Intended-start timing; per operation and path; pins from the latency run |
| spec | agent review 1 | 15 release drops debug assertions | Checked profile for the correctness run |
| spec | agent review 1 | 16 Zipf top share wrong | Corrected; V3 categories by measured counts |
| spec | agent review 1 | 17 threads and `/proc` in the binary | ADR 0011 amended; RSS replaced by the allocator |
| 3 | code review | 1 latency readers drop `NotCovered` silently | Fixed in a7a3da8: counted per operation and reported |
| 3 | code review | 2 version count under the store lock every 100 ms inflates writer latency | Fixed in a7a3da8: sampled once a second, lock hold reported |
| 3 | code review | 3 WAL + checkpoint amplification from one post-window checkpoint; manifest excluded | Fixed in a7a3da8: checkpoint every 10 s, manifest included |
| 3 | code review | 4 V2 windows reuse a backlog; lag understated | Fixed in a7a3da8: drain before each window |
| 3 | code review | 5 V2 growth heuristic too weak, unrecorded | Fixed in a7a3da8: least-squares growth ≤ 10 ms; recorded in notes |
| 3 | code review | 6 automatic path never checked in the correctness run | Fixed in a7a3da8; 10-minute run with it recorded (the one-hour run predates it) |
| 3 | code review | 7 crash loop checks counts only | Fixed in a7a3da8: SUM per category and lookup key sets |
| 3 | code review | 8 V4 subtracts `SimVfs` length, not capacity | Fixed in a7a3da8: `heap_bytes()` |
| 3 | code review | 9 recovery bytes double-counted | Fixed in a7a3da8: `durable_bytes()` |
| 3 | code review | 10 V1 delta fraction not verified at scale | Fixed in a7a3da8: asserted |
| 3 | code review | 11 V1 micro still materializes values | Not fixed: the column API has no code-level access; recorded as a finding |
| 3 | code review | 12 a panicking thread freezes the watermark until the run ends | Fixed in a7a3da8: `StopOnPanic` ends the run |
| 3 | code review | 13 unrecorded deviations (durations, facet vs lookup, V4 checkpoint, stale section reference, page size) | Recorded in notes; page size read from `/proc/self/smaps` in a7a3da8 |
| 3 | code review | 14 test gaps (incremental oracle, A+1 coverage, percentile, sustained) | Tests added in a7a3da8; an injected wrong observation is covered by the oracle unit tests, not by a workload test |

## Retro

- Every long-run failure was in the harness (oracle memory, unbalanced workload, watermark race), none in the engine. Run a 10-minute soak with memory sampling before every multi-hour run, and design oracles as streaming from the start.
- Fixing thresholds and methods before measuring made the falsified V1 an unambiguous result instead of a debate.
- The code review found measurement-method errors that would have changed reported numbers; review measurement code before the first full measurement, not after.
- RSS sampling alone cannot separate leaks from allocator behavior; a counting allocator should be part of every long run.
