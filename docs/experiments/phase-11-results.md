# Phase 11 results

Measurements of Phase 11 ([spec](../specs/phase-11-synchronous-maintenance.md), exit criteria
8–11), 2026-11-03. Machine: 10 cores (aarch64, 16 KiB pages), 15 GB RAM, a VM whose root file
system is an overlay; other agents may have run builds on the same machine. Release profile
unless stated. Harness and engine: 4f57745 (item 8; the process-kill test from 477b3de), which includes the fixes of the code review
of items 6 and 7 (6ddf16f).

## Latency runs (exit criteria 1 and 9)

`nexdb-experiment latency --seconds 60 --lock-stats 1`: the Phase 10 configuration (`SimVfs`,
1 M rows, 2 writers paced at 1 000 commits/s in total with single-row inserts, updates and
deletes, 2 read-only readers with point reads, forced index facet counts and forced column
aggregates, GC every 100 ms, compaction and checkpoint every 10 s, shadow validator drained
every 100 ms). The harness asserts that the projection and the index are `Attached` before it
measures. Three runs, one after the other on an otherwise idle machine:

- **standard**: as above;
- **heavy** (`--maintenance heavy`): additionally a forced projection rewrite
  (`Engine::rewrite_projection`) and a compaction request every second, 10 % of updates on 100
  hot rows, read-only pins rolled every second and kept 20 s, with 12 000 rows updated under
  the first pin before the run, so the index's dirty set D stays above 10 000 rows while GC's
  prune passes run every 100 ms (implementation notes, item 8);
- **control** (`--representations 0`): no projection and no index; readers do point reads
  only.

### Targets

Hold quantiles are upper bounds of log2 histogram buckets (µs): "1 µs" means every hold of the
quantile was under 1 µs. Single-row `commit()` quantiles are exact (nearest rank).

| Figure | Target | Standard | Heavy | Phase 10 (re-run) | Verdict |
| --- | --- | --- | --- | --- | --- |
| Forced-path `NotCovered` refusals after attach | 0 | **0** (17 521 facet counts, 8 863 column aggregates) | **0** (11 589, 5 950) | 123 754 and 61 788 refusals | **Met** (P1 exit criterion 3) |
| Single-row `commit()` p50 / p99 / p99.9 | p99 ≤ 5 ms | 21.4 µs / **513 µs** / 705 µs (59 870) | 23.8 µs / **500 µs** / 1.09 ms (59 827) | 8.2 µs / 453 µs / 663 µs | **Met** |
| `Store` hold p99.9 (max) | ≤ 1 ms | 16 µs (1.6 ms) | 128 µs (2.7 ms) | 4 µs | **Met** |
| `Authority` hold p99.9 (max) | ≤ 1 ms | 256 µs (0.7 ms) | 64 µs (2.2 ms) | 64 µs | **Met** |
| `Projection` hold p99.9 (max) | ≤ 1 ms | **1 µs** (45 µs) | **1 µs** (22 µs) | 16.4 ms | **Met** (Phase 10: expected miss) |
| `Index` hold p99.9 (max) | ≤ 1 ms | **1 µs** (16 µs) | **1 µs** (21 µs) | 2.0 ms | **Met** (Phase 10: expected miss) |
| `Registry` hold p99.9 (max) | ≤ 1 ms | 8 µs (0.37 ms) | 8 µs (0.46 ms) | 4 µs | **Met** |
| `Subscription` hold p99.9 (max) | ≤ 1 ms | 2 µs (0.17 ms) | 2 µs (12 µs) | 2 µs | **Met** |
| `Commit` hold p50 / p99 / p99.9, mean (max) | none (the commit section) | 32 / 512 / 512 µs, 30.8 µs (51 ms) | 32 / 512 / 1 024 µs, 35.7 µs (45 ms) | p50 8 µs, p99.9 512 µs, mean 19 µs | — |

Every target is met in both runs; nothing was tuned between runs. `Projection` and `Index`
holds are now root-cell clones and swaps (167 698 and 130 555 holds in the standard run, mean
97 ns and 114 ns); the Phase 10 misses (whole-segment scan merge under one read hold,
copy-on-write clones of bitmaps and dirty set) are gone with the exempt work. Maximum work per
hold since start: `Authority` 1 024, `Subscription` 366 / 350, every other class 0 (≤ N).

### Commit latency attribution

| Figure | Standard | Heavy | Control |
| --- | --- | --- | --- |
| Single-row `commit()` p50 / p99 / p99.9 | 21.4 µs / 513 µs / 705 µs | 23.8 µs / 500 µs / 1.09 ms | 7.6 µs / 405 µs / 536 µs |
| `Commit` hold mean / p50 | 30.8 µs / 32 µs | 35.7 µs / 32 µs | 20.4 µs / 8 µs |
| Synchronous apply, ns per mutation: projection / index | 1 897 / 7 438 | 1 944 / 10 529 | — |
| Index `PMap` nodes / containers copied per commit | 3.5 / 1.1 | 6.8 / 1.1 | — |
| Committer commit-mutex wait p50 / p99 / p99.9 | 1 / 256 / 512 µs | 1 / 256 / 1 024 µs | 1 / 256 / 512 µs |
| Waits that overlapped a maintenance install's section: count, p50 / p99 | 54, 128 / 512 µs | 95, 1.0 / 4.1 ms | 0 |
| All committer waits, counting only the maintenance-attributable part: p99 / p99.9 | 1 / 1 µs | 1 / 512 µs | — |

- **The control run attributes the delta.** Without representations the median commit is
  7.6 µs and the median section hold 8 µs; with them, 21 µs and 32 µs. The difference (about
  10 µs of mean hold) is the synchronous apply: 1.9 µs per mutation for the projection (one
  delta append, one root publication) plus 7.4 µs for the index (path copies of three
  persistent maps, about one 8 KiB container copy per commit, the `dirty_since`/`dirty_values`
  maps, one root publication). The p99 (405 → 513 µs) moves less: the tail is set by the same
  sources in all three runs (the `Commit` histograms have their p99 in the `[256, 512)` µs
  bucket, with or without representations). The index apply is the larger share and the place
  to optimize if the commit median matters (not a target).
- **Maintenance installs barely show in commit latency.** In the heavy run, 124 swaps (64
  compactions, 60 rewrites, each a follower registration and an O(1) install), 705 run-merge
  installs and 112 prune installs held the commit section. 95 of 59 828 commits waited behind
  one (p99 among them 4.1 ms); counted over all waits that is p99 1 µs and p99.9 512 µs.
  Single-row commits that overlapped a maintenance episode (a follower registered, or an index
  prune pass installing; 179 commits) had p50 472 µs, p99 2.10 ms, p99.9 2.20 ms; the other
  59 648 had p50 23.7 µs, p99 480 µs, p99.9 900 µs. Both are within the 5 ms target. The
  standard run had 152 overlapping commits (p99 1.02 ms).
- `Commit` hold maxima of 45–52 ms occur in all three runs, the control included, so they are
  not caused by the representations (four to five holds above 16 ms per run; the commit section
  has no target). The `new-values` run below shows a 50 ms maximum on a table with 1 M rows
  even without index growth; its source (most likely an authority-side map growing at 2^20
  entries) is outside Phase 11 and is recorded as an observation for Phase 13 (LSM row store).

### Synchronous framework figures

| Figure | Standard | Heavy |
| --- | --- | --- |
| Tail seals during the run; most entries one seal sorted (since start) | 57; 1 024 | 59; 1 024 |
| Run merges by tier of the merged run; most runs one install replaced | tier 1: 12; 4 | tier 1: 587, tier 2: 118; 4 |
| Swaps installed / abandoned; most catch-up rounds of one swap | 5 / 0; 1 | 124 / 0; 1 |
| Follower registrations / retried / forced; most entries copied by one | 5 / 0 / 0; 1 | 124 / 0 / 0; 2 |
| Handover attaches / retries; most records applied by one (since start) | 2 / 0; 0 | 2 / 0; 0 |
| Index prune installs; codes handled; containers (≤ 8 KiB each) and nodes copied | 552; 59 831; 14 643 and 13 269 | 112; 49 134; 5 658 and 9 058 |
| Most codes / containers of one prune install (since start) | 360 / 50 | 1 024 / 64 |
| Committers that yielded to a waiting install (maintenance priority) | 9 | 24 |
| Disconnects | 0 | 0 |
| \|D\| p50 / p99 / max (rows, sampled every 10 ms) | 68 / 203 / 366 | 18 416 / 30 301 / 30 925 |
| Rechecked dirty candidates per answered index query | 3.1 | 923 |
| Projection delta entries, max / p99 of samples | 10 484 / 10 152 | 33 100 / 32 451 |
| Index lag behind `visible_ts` (commits), every sample | 0 | 0 |

Every install stayed within its bound (N = 1 024 entries, records, codes; 64 containers). No
registration needed a retry and none was forced, so the forced-tail fallback added by the code
review (more than N entries copied on a third attempt) did not occur at this load; it occurs in
the W = 16 saturation test with 100-row commits (debug build, tails of up to 3 300 entries).

### Other figures

| Figure | Standard | Heavy | Control | Phase 10 (re-run) |
| --- | --- | --- | --- | --- |
| Commits/s achieved | 997 | 996 | 997 | 997 |
| Write txn latency from intended start p50 / p95 / p99 | 666 µs / 1.01 ms / 1.14 ms | 458 µs / 1.07 ms / 1.19 ms | 715 µs / 1.01 ms / 1.11 ms | 301 µs / 1.07 ms / 1.19 ms |
| Point read p50 / p95 / p99 | 3.1 / 4.9 / 6.8 µs | 2.7 / 4.6 / 5.6 µs | 1.6 / 2.3 / 4.8 µs | 2.1 / 3.4 / 5.1 µs |
| Index facet count p50 / p95 / p99 | 0.15 / 2.3 / 2.5 ms | 0.53 / 7.0 / 8.4 ms | — | 0.37 / 7.1 / 8.8 ms |
| Column aggregate p50 / p95 / p99 | 12.2 / 13.1 / 13.6 ms | 16.5 / 18.4 / 19.2 ms | — | 13.2 / 19.8 / 20.9 ms |
| Checkpoint (1 M rows) p50 / max | 101 / 113 ms | 102 / 108 ms | 94 / 99 ms | 103 ms |
| Compaction (segment build) mean | 243 ms | 225 ms | — | — |
| Reader pin lifetime p50 / p99 | 4.0 µs / 13.0 ms | 3.8 µs / 17.9 ms | 2.5 / 5.9 µs | 2.5 µs / 7.8 ms |

The heavy run's facet counts are slower because D holds about 30 000 rows (held there on
purpose by the rolling 20 s pins): a facet count rechecks the dirty candidates of its value
against the row store (Phase 7c rule), 923 per query. That is read cost, not a lock hold (the
index root is loaded once and no lock is held while rechecking). The column aggregate reads the
whole 1 M-row segment and the delta outside every lock; its duration is the same order as in
Phase 10, but it no longer holds a lock while it runs.

## Commit holds while every commit interns a new index value

Code review of items 6 and 7, finding 3 (`ValueCodes` grew a `HashMap` and a `Vec` inside the
commit section). `nexdb-experiment new-values --commits 1000000`: single-row inserts on a
two-column table with an index on a column that gets a new value in every commit (no executor,
lock statistics on), twice each, alternating, on the build before the fix (1f48db0 with the
same harness function) and after it (4f57745):

| Build | `Commit` hold p99 / p99.9 / max | `commit()` p99.9 / max |
| --- | --- | --- |
| before (`HashMap` + `Vec`) | 16 µs / 32 µs / 73.0 ms; 16 / 32 µs / 73.6 ms | 20.3 µs / 73.0 ms; 18.9 µs / 73.6 ms |
| after (paged values, hash → code `BTreeMap`) | 16 µs / 32 µs / 50.0 ms; 16 / 32 µs / 50.3 ms | 21.9 µs / 50.0 ms; 23.4 µs / 50.3 ms |

The fix removes about 23 ms from the worst hold (the rehash of the value map and the copy of
the value vector at 2^20 values). The remaining 50 ms maximum is not the index: the standard
latency run's control (no representations) has a 52 ms `Commit` maximum as well (see above).
Codes are still never freed (an index interns at most `u32::MAX − 1` distinct values over its
lifetime): known gap, Phase 17.

## Memory (`nexdb-memory --rows 1000000`)

| Figure | Phase 10 | Phase 11 |
| --- | --- | --- |
| Row store (authorities and durable meta state) | 795 B/row | 809 B/row |
| Projection (segment and empty delta after a compaction) | 48 B/row | 50 B/row |
| Index | 3 B/row | 9.6 B/row |
| Total / row store (V4, ≤ 2.0) | 1.065 | **1.074** (confirmed) |

The index grew by the writer-side latest-value table (4 B per row, ADR 0016 amendment 5) plus
the persistent maps' node overhead (`PMap` nodes of 16 entries with `Arc`s, one-container
`RoaringBitmap`s per 2^16 chunk) and the value codes. The projection's delta log costs what the
P0 delta did (fixed chunks of `AtomicU64` slots, allocated per 1 024 entries); after a
compaction it is empty.

## Correctness, crash loop and process-kill test (exit criterion 11)

- **10-minute correctness run** (`nexdb-experiment correctness --rows 1000000 --seconds 600
  --commit-rate 2000`, `release-checked` profile, shadow validator wired in) on 4f57745:
  1 166 543 commits, 5 207 127 rows written, 22 conflicts, 19 checkpoints, 117 compaction and 9
  index rebuild requests, 4 523 historical reads (6 `SnapshotTooOld`). Shadow oracle: 23 001
  observations checked, **0 divergences**; exit 0 (the shadow validator would abort on any
  rejected commit). Forced column executions: 9 321 answered, **0 refused**; forced index
  executions: 6 907 answered, 64 refused, all during the 9 requested index rebuilds (the
  index is not `Attached` then; exit criterion 1 covers attached representations only);
  automatic executions fell back 66 times, for the same reason. 0 disconnects, 0
  index/projection disagreements (`fetch_fallbacks`). A run on 1f48db0 (before the review
  fixes and item 8) gave the same picture: 1 166 667 commits, 23 298 observations, 0
  divergences, 62 index refusals during rebuilds.
- **Memory trend.** RSS of the correctness run (sampled with the oracle rounds):

  | t | 61 s | 123 s | 184 s | 240 s | 301 s | 362 s | 423 s | 484 s | 540 s |
  | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
  | 4f57745 (MiB) | 2 234 | 2 268 | 2 393 | 2 563 | 2 600 | 2 741 | 2 732 | 2 768 | 2 912 |
  | 1f48db0 (MiB) | 2 301 | 2 365 | 2 497 | 2 640 | 2 689 | 2 579 | 2 675 | 2 597 | 2 844 |

  Phase 10 rose 2 273 → 2 710 MiB (t = 61 → 540 s); Phase 11 rises 2 234 → 2 912 MiB, so the
  trend persists (about +680 MiB over 8 minutes, not flattening). To tell live data from allocator retention, the same
  workload ran under `nexdb-memory --workload 600` (release, counting global allocator; live
  heap = bytes allocated minus freed, sampled every 30 s): live heap 1 088 MiB after setup, then
  between 1 273 and 1 718 MiB with no trend (1 399 MiB at 60 s, 1 393 at 420 s, 1 402 at
  600 s), following the projection delta (9 000–94 000 entries between compactions); the
  simulated file system grew 118 → 174 MiB (WAL and checkpoint files). So the RSS rise is not
  a growing live heap: about 1 GiB of RSS over the live heap at the end is allocator retention
  or fragmentation (the system allocator keeps freed generations, delta chunks and retired
  roots of varying sizes), plus the shadow oracle's state. Not pursued in Phase 11 (decided by
  agent judgment, delegated 2026-11-02); it stays the Phase 17 observation, now with the
  evidence that live memory is flat.

- **Crash loop** (`nexdb-experiment crash --iterations 20`, `release-checked`, 20 000 rows, the
  projection and the index attached at every crash and checked after every recovery): **20/20**
  recoveries, 19 on the last acknowledged commit and 1 including the in-flight commit, 9 921
  commits, 22 checkpoints, 1 476 commits interleaved with checkpoint chunk reads.
- **Process-kill test** (`process_kill_keeps_acknowledged_commits`, 20 `SIGKILL`s on
  `StdVfs`): passes, release and debug, seeds 1–3 and the default. Item 8 added a projection
  and an index to the child (attached before its first commit in every run), and the parent
  checks the rebuilt projection and every index lookup against the row store after each
  recovery; before, the test had no representations.
- **Full suite** (`cargo nextest run --workspace`, 413 tests, and the loom models): passes on
  4f57745. The loom models of the test plan each had their must-fail check done by hand in
  items 5a, 5b, 6 and 7 (spec, implementation notes; exit criterion 10).

## Lock-hold invariant in CI (exit criterion 8)

`tests/work_bound.rs` on 4f57745 (debug):

| Workload | Attach records | Follower tail | Seal | Run-merge install | Prune codes | Prune containers | Forced |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `work_batch` = 1 024 | 1 | 2 | 1 024 | 4 | 1 024 | 6 | 0 |
| `work_batch` = 7 | 2 | 1 | 7 | 4 | 7 | 6 | 0 |
| Hot row, 50 000 distinct values | — | — | — | — | 64 (782 installs) | 64 | — |

Every class but `Commit` reports at most N work items per hold; `Authority`, `Subscription` and
(in its own test, more than N expired read-write pins) `Registry` reach exactly N.
