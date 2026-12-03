# Phase 11 results

Measurements of Phase 11 ([spec](../phases/phase-11-synchronous-maintenance.md), exit criteria
8–11), 2026-11-03. Machine: 10 cores (aarch64, 16 KiB pages), 15 GB RAM, a VM whose root file
system is an overlay; other agents may have run builds on the same machine. Release profile
unless stated. Harness and engine: 4f57745 (item 8; process-kill test from 477b3de), which
includes the fixes of the code review of items 6 and 7 (6ddf16f); the latency runs are on
9c73c92 (code review of item 8: windowed maxima, capped forced attach).

## Latency runs (exit criteria 1 and 9)

`rizzdb-experiment latency --seconds 60 --lock-stats 1`: the Phase 10 configuration (`SimVfs`,
1 M rows, 2 writers paced at 1 000 commits/s in total with single-row inserts, updates and
deletes, 2 read-only readers with point reads, forced index facet counts and forced column
aggregates, GC every 100 ms, compaction and checkpoint every 10 s, shadow validator drained
every 100 ms). The harness asserts that the projection and the index are `Attached` before it
measures, and resets the lock and `SyncStats` maxima at the start of the measurement window
(`Engine::reset_maxima`), so every maximum below is the run's own. Three modes:

- **standard**: as above;
- **heavy** (`--maintenance heavy`): additionally a forced projection rewrite
  (`Engine::rewrite_projection`) and a compaction request every second, 10 % of updates on 100
  hot rows, read-only pins rolled every second and kept 20 s, with 12 000 rows updated under
  the first pin before the run, so the index's dirty set D stays above 10 000 rows while GC's
  prune passes run every 100 ms (implementation notes, item 8);
- **control** (`--representations 0`): no projection and no index; readers do point reads
  only.

**Runs:** each mode three times, interleaved (standard, heavy, control, three rounds;
05:46–05:56 UTC, binary 9c73c92, otherwise idle machine). Figures are the **median of the
three runs, with the min–max range** in brackets. A first round of single runs on 4f57745
(before the maxima were windowed) gave figures inside these ranges, except its maxima, which
included the setup (bulk load and the initial compaction): `Commit` maxima of 45–52 ms there
against 15–38 ms windowed here.

### Targets

Hold quantiles are upper bounds of log2 histogram buckets (µs): "1 µs" means every hold of the
quantile was under 1 µs. Single-row `commit()` quantiles are exact (nearest rank).

| Figure | Target | Standard | Heavy | Phase 10 (one run, re-run figures) | Verdict |
| --- | --- | --- | --- | --- | --- |
| Forced-path `NotCovered` refusals after attach | 0 | **0** in every run (about 17 500 facet counts and 8 900 column aggregates per run) | **0** in every run (11 200–12 000 and 5 800–6 100) | 123 754 and 61 788 refusals | **Met** (P1 exit criterion 3) |
| Single-row `commit()` p50 | — | 21.4 µs (20.5–22.5) | 24.7 µs (24.6–26.4) | 8.2 µs | — |
| Single-row `commit()` p99 | ≤ 5 ms | **530 µs** (507–543) | **547 µs** (526–560) | 453 µs | **Met** |
| Single-row `commit()` p99.9 | — | 676 µs (673–730) | 1.21 ms (1.19–1.45) | 663 µs | — |
| `Store` hold p99.9 (max) | ≤ 1 ms | 8 µs (8–16) (max 1.3–1.9 ms) | 128 µs (max 1.8–5.7 ms) | 4 µs | **Met** |
| `Authority` hold p99.9 (max) | ≤ 1 ms | 256 µs (max 0.45–0.51 ms) | 64 µs (max 1.3–3.7 ms) | 64 µs | **Met** |
| `Projection` hold p99.9 (max) | ≤ 1 ms | **1 µs** (max 32–56 µs) | **1 µs** (max 25–61 µs) | 16.4 ms | **Met** (Phase 10: expected miss) |
| `Index` hold p99.9 (max) | ≤ 1 ms | **1 µs** (max 13–28 µs) | **1 µs** (max 24–222 µs) | 2.0 ms | **Met** (Phase 10: expected miss) |
| `Registry` hold p99.9 (max) | ≤ 1 ms | 8 µs (max 0.09–2.1 ms) | 8 µs (max 0.07–0.38 ms) | 4 µs | **Met** |
| `Subscription` hold p99.9 (max) | ≤ 1 ms | 4 µs (max 13–18 µs) | 8 µs (max 13–57 µs) | 2 µs | **Met** |
| `Commit` hold p50 / p99 / p99.9 | none (the commit section) | 32 / 512 / 512 µs (all runs) | 32 / 512 / 1 024 µs (p99.9 1 024–2 048) | p50 8 µs, p99.9 512 µs | — |
| `Commit` hold mean (max) | none | 31.1 µs (30.1–31.9) (max 16.0–21.4 ms) | 37.8 µs (37.4–40.0) (max 16.2–37.6 ms) | mean 19 µs | — |

Every target is met in all six runs with representations; nothing was tuned between runs.
`Projection` and `Index` holds are now root-cell clones and swaps (about 168 000 and 131 000
holds per standard run, mean about 100 ns and 115 ns); the Phase 10 misses (whole-segment scan
merge under one read hold, copy-on-write clones of bitmaps and dirty set) are gone with the
exempt work. Maximum work per hold in every run: `Authority` 1 024, `Subscription` 341–364,
every other class 0 (≤ N). Single holds above 1 ms occur in `Store`, `Authority` and
`Registry` in every mode, the control included (up to 23–24 ms there for `Store` and
`Authority`, with 84 M store holds per control run); they are rare enough to stay outside the
p99.9 and are not attributed (most likely preemption of the holding thread on a VM with more
runnable threads than cores at times; hypothesis).

### Commit latency attribution

| Figure | Standard | Heavy | Control |
| --- | --- | --- | --- |
| Single-row `commit()` p50 / p99 / p99.9 | 21.4 / 530 / 676 µs | 24.7 / 547 / 1 213 µs | 8.3 µs (7.6–8.5) / 435 µs (407–448) / 572 µs (560–966) |
| `Commit` hold mean / p50 | 31.1 µs / 32 µs | 37.8 µs / 32 µs | 21.2 µs (19.3–22.7) / 8 µs |
| `Commit` hold max | 16.9 ms (16.0–21.4) | 16.5 ms (16.2–37.6) | 16.2 ms (15.2–22.7) |
| Synchronous apply, ns per mutation: projection / index | 1 957 (1 888–1 978) / 7 540 (7 337–7 555) | 2 016 (1 958–2 022) / 10 535 (10 532–10 576) | — |
| Index `PMap` nodes / containers copied per commit | 3.5 / 1.1 | 6.8 / 1.1 | — |
| Committer commit-mutex wait p50 / p99 / p99.9 | 1 / 256–512 / 512 µs | 1 / 256–512 / 1 024 µs | 1 / 256 / 512 µs |
| Waits that overlapped a maintenance install's section: count, p99 among them | 50 (38–90), 512 µs (256–1 024) | 90 (90–97), 4.1 ms (2.0–4.1) | 0 |
| All committer waits, counting only the maintenance-attributable part: p99.9 | 1 µs (1–128) | 512 µs (512–1 024) | — |
| Single-row commits overlapping a maintenance episode: count, p99, p99.9 | 148 (144–219), 776 µs (719–886), 784 µs (752–1 103) | 184 (175–189), 1.58 ms (1.39–2.07), 2.09 ms (1.99–2.28) | — |
| The other single-row commits: p99, p99.9 | 528 µs (504–543), 675 µs (669–726) | 531 µs (511–541), 1.13 ms (0.98–1.42) | — |

- **The control run attributes the median.** Without representations the median commit is
  8.3 µs and the median section hold 8 µs; with them, 21 µs and 32 µs. The difference (about
  10 µs of mean hold) is the synchronous apply: about 2 µs per mutation for the projection
  (one delta append, one root publication) plus 7.5 µs for the index (path copies of three
  persistent maps, about one 8 KiB container copy per commit, the `dirty_since`/`dirty_values`
  maps, one root publication); in the heavy run the index apply costs 10.5 µs (D is about 150
  times larger, so its maps are deeper). The p99 moves less (435 → 530 µs): the `Commit`
  histograms have their p99 in the `[256, 512)` µs bucket with or without representations.
  The index apply is the larger share and the place to optimize if the commit median matters
  (no target).
- **Maintenance installs barely show in commit latency.** In each heavy run about 125 swaps
  (64–65 compactions, 60–61 rewrites, each a follower registration and an O(1) install), about
  700 run-merge installs and about 110 prune installs held the commit section. About 90 of
  60 000 commits per run waited behind one (p99 among them 2.0–4.1 ms); counted over all
  committer waits that is p99.9 512 µs–1 ms. Commits that overlapped a maintenance episode (a
  follower registered, or an index prune pass installing) had p99 1.4–2.1 ms, the others
  511–541 µs; both within the 5 ms target.
- **`Commit` hold maxima** of 15–38 ms (windowed) occur in every mode, the control included,
  so they are not caused by the representations (a handful of holds above 16 ms per run; the
  commit section has no target). Their cause is not established. Hypotheses: preemption of the
  committer while it holds the mutex (other long single holds in `Store`/`Authority` above),
  or growth of an authority-side map; recorded as an observation for Phase 13 (LSM row store),
  where the authority's structures change anyway.

### Synchronous framework figures

| Figure (per run; median, range) | Standard | Heavy |
| --- | --- | --- |
| Run merges installed; most runs one install replaced | 12; 4 | about 700 (tier 1 and tier 2); 4 |
| Swaps installed / abandoned | 5 / 0 | 125 (124–126) / 0 |
| Follower registrations: retried / forced; most attempts of one swap; most entries one copied | 0 / 0; 1; 0 (0–2) | 0 / 0; 1; 2 (1–2) |
| Handover attaches during the run / forced / restarted over the 4 N cap | 0 / 0 / 0 | 0 / 0 / 0 |
| Index prune installs: most codes / containers of one | 344 (338–361) / 50 (49–50) | 1 024 / 64 |
| \|D\| p50 / p99 / max (rows, sampled every 10 ms) | 68 / 206 / 349 | 18 409 / 30 297 / 30 927 |
| Rechecked dirty candidates per answered index query | 3 | about 920 |
| Disconnects | 0 | 0 |
| Index lag behind `visible_ts` (commits), every sample | 0 | 0 |

Every install stayed within its bound (N = 1 024 entries, records, codes; 64 containers); no
registration needed a retry and none was forced, so the forced-tail fallback of the code review
(more than N entries copied on a third attempt) did not occur at this load. It occurs in the
W = 16 saturation test with 100-row commits (debug build, tails of up to 3 300 entries; the test
asserts at most 20 400). The tail seal sorts at most 1 024 entries (writers' lifetime maximum).

### Other figures

| Figure | Standard | Heavy | Control | Phase 10 (re-run) |
| --- | --- | --- | --- | --- |
| Commits/s achieved | 997 | 997 (981–997) | 997 | 997 |
| Index facet count p50 / p95 / p99 | 0.15 / 2.3 / 2.5 ms | 0.54 / 7.2 / 8.6 ms | — | 0.37 / 7.1 / 8.8 ms |
| Column aggregate p50 / p95 / p99 | 12.2 / 13.1 / 13.5 ms | 16.7 / 18.6 / 19.5 ms | — | 13.2 / 19.8 / 20.9 ms |

The other figures of the first round (point reads 2.7–3.1 µs p50, checkpoints about 100 ms,
compactions about 230 ms, reader pin lifetime p99 13–18 ms with representations) were not
re-extracted per run; they are in the run logs and of the same order as Phase 10. The heavy
run's facet counts are slower because D holds about 30 000 rows (on purpose, by the rolling
20 s pins): a facet count rechecks the dirty candidates of its value against the row store
(Phase 7c rule), about 920 per query. That is read cost, not a lock hold (the index root is
loaded once and no lock is held while rechecking). The column aggregate reads the whole 1 M-row
segment and the delta outside every lock.

## Commit holds while every commit interns a new index value

Code review of items 6 and 7, finding 3 (`ValueCodes` grew a `HashMap` and a `Vec` inside the
commit section). `rizzdb-experiment new-values --commits 1000000`: single-row inserts on a
two-column table with an index on a column that gets a new value in every commit (no executor,
lock statistics on), twice each, alternating, on the build before the fix (1f48db0 with the
same harness function) and after it (4f57745):

| Build | `Commit` hold p99 / p99.9 / max | `commit()` p99.9 / max |
| --- | --- | --- |
| before (`HashMap` + `Vec`) | 16 µs / 32 µs / 73.0 ms; 16 / 32 µs / 73.6 ms | 20.3 µs / 73.0 ms; 18.9 µs / 73.6 ms |
| after (paged values, hash → code `BTreeMap`) | 16 µs / 32 µs / 50.0 ms; 16 / 32 µs / 50.3 ms | 21.9 µs / 50.0 ms; 23.4 µs / 50.3 ms |

The fix removes about 23 ms from the worst hold, consistently in both pairs of runs, which
matches the rehash of the value map and the copy of the value vector at 2^20 values. The
remaining 50 ms maximum is not attributed (hypothesis: the authority's own maps growing at
2^20 rows in this insert-only run; the latency runs' control mode, without representations,
also shows `Commit` maxima of 15–23 ms).
Codes are still never freed (an index interns at most `u32::MAX − 1` distinct values over its
lifetime): known gap, Phase 17.

## Memory (`rizzdb-memory --rows 1000000`)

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

- **10-minute correctness run** (`rizzdb-experiment correctness --rows 1000000 --seconds 600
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
  workload ran under `rizzdb-memory --workload 600` (release, counting global allocator; live
  heap = bytes allocated minus freed, sampled every 30 s): live heap 1 088 MiB after setup, then
  between 1 273 and 1 718 MiB with no trend (1 399 MiB at 60 s, 1 393 at 420 s, 1 402 at
  600 s), following the projection delta (9 000–94 000 entries between compactions); the
  simulated file system grew 118 → 174 MiB (WAL and checkpoint files). So the live heap does not
  grow over the run. **Hypothesis, not measured:** the RSS above the live heap (about 1 GiB at
  the end) is allocator retention or fragmentation (freed generations, delta chunks and
  retired roots of varying sizes) plus the shadow oracle's state. The two figures come from
  different builds (`release-checked` correctness binary, release `rizzdb-memory`) and no
  allocator statistics were taken, so the gap is not attributed further. Not pursued in
  Phase 11 (decided by agent judgment, delegated 2026-11-02); it stays the Phase 17
  observation (memory with and without the validator, allocator statistics).

- **Crash loop** (`rizzdb-experiment crash --iterations 20`, `release-checked`, 20 000 rows, the
  projection and the index attached at every crash and checked after every recovery): **20/20**
  recoveries, 19 on the last acknowledged commit and 1 including the in-flight commit, 9 921
  commits, 22 checkpoints, 1 476 commits interleaved with checkpoint chunk reads.
- **Process-kill test** (`process_kill_keeps_acknowledged_commits`, 20 `SIGKILL`s on
  `StdVfs`): passes, release and debug, seeds 1–3 and the default. Item 8 added a projection
  and an index to the child (attached before its first commit in every run), and the parent
  checks the rebuilt projection and every index lookup against the row store after each
  recovery; before, the test had no representations.
- **Full suite** (`cargo nextest run --workspace`, and the loom models): passes on 4f57745
  (413 tests) and 9c73c92 (415 tests). The loom models of the test plan each had their must-fail check done by hand in
  items 5a, 5b, 6 and 7 (spec, implementation notes; exit criterion 10).

## Lock-hold invariant in CI (exit criterion 8)

`tests/work_bound.rs` on 4f57745 (debug):

| Workload | Attach records | Follower tail | Seal | Run-merge install | Prune codes | Prune containers | Forced |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `work_batch` = 1 024 | 1 | 2 | 1 024 | 4 | 1 024 | 6 | 0 |
| `work_batch` = 7 | 2 | 1 | 7 | 4 | 7 | 6 | 0 |
| Hot row, 50 000 distinct values | — | — | — | — | 64 (782 installs) | 64 | — |

Every class but `Commit` reports at most N work items per hold; `Authority`, `Subscription` and
(in its own test, more than N expired read-write pins) `Registry` reach exactly N. The
work-bound workload asserts that no forced install happened ("Forced" = 0); it does not
exercise the forced paths. Those are tested elsewhere: the forced handover attach within its
4 N-mutation cap and the restart above it in `handover.rs`
(`the_third_attach_attempt_applies_a_queue_within_the_cap`,
`an_attach_queue_over_the_cap_restarts_the_handover`), and a forced follower registration in
the saturation test (`swaps_install_under_saturation`, tail at most 20 400 entries; ADR 0019,
Phase 11 amendment 2).
