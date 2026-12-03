# Phase 10 results

Measurements of Phase 10 ([spec](../phases/phase-10-locks-and-horizons.md), exit criteria 9–11),
2026-11-03. Machine: 10 cores (aarch64, 16 KiB pages), 15 GB RAM, a VM whose root file system
is an overlay; other agents may have run builds on the same machine. Release profile.

## Latency run (exit criterion 10)

`rizzdb-experiment latency --seconds 60 --lock-stats 1`: `SimVfs`, 1 M rows, 2 writers paced at
1 000 commits/s in total (single-row inserts, updates and deletes), 2 read-only readers (point
reads, forced index facet counts, forced column aggregates), background maintenance (one task
per representation), GC every 100 ms, compaction and checkpoint every 10 s, shadow validator
on. Harness commit: the Phase 10 item 9 commit. Two runs; the second (below) adds the index
copy-on-write counters used for the attribution, its figures are within a few percent of the
first (single-row `commit()` p99 487 µs, Projection p99.9 11.1 ms, Index p99.9 2.0 ms).

### Targets

| Figure | Target | Result | Verdict |
| --- | --- | --- | --- |
| Single-row `commit()` p50 / p99 / p99.9 | p99 ≤ 5 ms | 7.3 µs / 515 µs / 679 µs (59 890 commits) | **Met** |
| `Store` hold p99.9 | ≤ 1 ms | 8 µs (max 3.7 ms) | **Met** |
| `Authority` hold p99.9 | ≤ 1 ms | 128 µs (max 3.7 ms) | **Met** |
| `Registry` hold p99.9 | ≤ 1 ms | 4 µs (max 91 µs) | **Met** |
| `Subscription` hold p99.9 | ≤ 1 ms | 2 µs (max 71 µs) | **Met** |
| `Projection` hold p99.9 | ≤ 1 ms from Phase 11 | 11.8 ms | Expected miss (attributed below) |
| `Index` hold p99.9 | ≤ 1 ms from Phase 11 | 2.0 ms | Expected miss (attributed below) |
| `Commit` hold | none (the commit section) | p50 8 µs, p99 / p99.9 512 µs, mean 19 µs | — |

Hold quantiles are upper bounds of log2 histogram buckets (µs), so "128 µs" means the hold was
in `[64, 128)` µs. Maximum work per hold since start: `Authority` 1 024, `Projection` 259,
`Index` 406, `Subscription` 366 (all ≤ N = 1 024); `Store`, `Registry` 0 work items reported.

### Attribution of the expected misses

- **`Projection` (p99.9 11.8 ms).** 5 108 holds in `[8, 16)` ms and 1 354 in `[4, 8)` ms;
  6 462 column aggregate scans ran. The projection scan merge (`scan_positions` →
  `merge_scan`) reads the whole 1 M-row segment plus the delta under one read hold: maximum
  exempt work 1 014 624 (segment rows plus delta rows), the Phase 10 exempt operation removed
  by Phase 11 (chunked reads of a published root). The compaction finish and slot compaction
  are exempt too but rare (5 holds at `[1, 2)` ms). Non-exempt work stays ≤ 259 records.
- **`Index` (p99.9 2.0 ms).** 3 375 holds in `[0.5, 8)` ms; the run counted 3 112 bitmap and
  3 139 dirty-set copy-on-write clones (a pump or prune writes while a facet count holds the
  `Arc`), maximum exempt work 16 395 bitmap containers plus dirty entries. This is the exempt
  "copy-on-write clone" row, removed by Phase 11 (persistent root). Prune batches and pumps
  report at most 406 items.

### Other figures

| Figure | Value |
| --- | --- |
| Commits/s achieved | 997 |
| Write txn latency from intended start p50 / p95 / p99 | 301 µs / 1.07 ms / 1.19 ms |
| Point read p50 / p95 / p99 | 2.1 µs / 3.4 µs / 5.1 µs |
| Index facet count p50 / p95 / p99 | 0.37 ms / 7.1 ms / 8.8 ms (12 321 answered, 123 754 `NotCovered` refusals, retried at once) |
| Column aggregate p50 / p95 / p99 | 13.2 ms / 19.8 ms / 20.9 ms (6 462 answered, 61 788 refusals) |
| Checkpoint (1 M rows, from a pin) p50 / max | 109 ms / 112 ms |
| Index lag behind `visible_ts` (commits), p50 / p99 / max, during a compaction | 0 / 2 / 2 (81 samples) |
| The same without a compaction in progress | 0 / 2 / 3 (4 505 samples) |
| Reader pin lifetime p50 / p99 | 2.5 µs / 7.8 ms |

The index lag is the same with and without a compaction in progress: with one task per
representation (item 8) a projection compaction no longer delays the index (finding F4). The
refusal counts are not a regression: readers at `visible_ts` are refused while the
representation is a few commits behind and retry immediately (Phase 7 results showed the same
pattern).

### Re-run after the code review of items 6b–10

The same command on the review fixes (index prune hold records the value bitmaps intersected
as exempt work; keep-sets without row clones, costing the versions walked; `VecDeque`
chains). The latency run already drained its shadow validator every 100 ms, so finding 4 did
not affect it; the re-run checks the prune changes. Figures are within run-to-run noise of the
run above, and every verdict stands:

| Figure | Before the review | After |
| --- | --- | --- |
| Single-row `commit()` p50 / p99 / p99.9 | 7.3 µs / 515 µs / 679 µs | 8.2 µs / 453 µs / 663 µs (59 858 commits) |
| p99.9 hold `Store` / `Authority` / `Registry` / `Subscription` | 8 / 128 / 4 / 2 µs | 4 / 64 / 4 / 2 µs |
| p99.9 hold `Projection` / `Index` | 11.8 ms / 2.0 ms | 16.4 ms / 2.0 ms (expected misses) |
| Max work `Authority` / `Projection` / `Index` / `Subscription` | 1 024 / 259 / 406 / 366 | 1 024 / 265 / 374 / 380 |
| Max exempt work `Projection` / `Index` | 1 014 624 / 16 395 | 1 014 611 / 16 974 |
| Index copy-on-write clones (bitmaps / dirty set) | 3 112 / 3 139 | 2 988 / 3 035 |
| Commits/s; checkpoint p50 | 997; 109 ms | 997; 103 ms |
| Index lag p99 with / without compaction (commits) | 2 / 2 | 2 / 2 |

`Projection` p99.9 is the same `[8, 16)` ms bucket as before (16.4 ms is its upper bound:
5 065 holds there, 1 415 in `[4, 8)` ms, one above 16 ms, 6 481 column aggregate scans); the
exempt scan merge is unchanged. `Index` maximum exempt work now also counts the value bitmaps
a prune batch intersects (+579 over the earlier maximum), small next to the copy-on-write
clones.

## Lock-statistics overhead (Phase 8 open item)

`rizzdb-experiment latency --commit-rate 1000000 --seconds 10` (saturated), 1 M rows, ten
alternating on/off pairs on the item 9 build (after items 7 and 8):

| Lock statistics | Commits/s mean (min–max) | Point read p50 (range) |
| --- | --- | --- |
| on | 89 213 (87 681–91 186) | 2.17–2.29 µs |
| off | 96 875 (94 391–100 373) | 1.96–2.13 µs |

Mean gap **7.9 %** (per pair 4.9–10.6 %, median 7.6 %), against 9.3 % in Phase 8 (mean of
62 159 vs 68 558 commits/s, per pair −0.4 to −25.9 %, measured while another agent built).
For a like-for-like baseline, four alternating pairs on the build before item 6b (c05ebfe,
items 1–6a, same machine, same hour): on 68 583 (67 400–69 946), off 70 952 (70 262–71 443)
commits/s, gap **3.3 %** (per pair 2.1–4.7 %). So Phase 8's 9.3 % was inflated by the
concurrent build; the overhead measured cleanly was 3.3 % before items 6b–9 and is 7.9 % after
them.

In absolute terms the instrumentation costs about 0.49 µs per commit before and 0.89 µs after
(`1/on − 1/off`); the relative gap grew mostly because the baseline got faster (70 952 → 96 875
commits/s with statistics off: no `DurableState` mirror in the commit section since item 6b,
mutations and keys prepared outside it since item 9), and partly because each commit and
maintenance step now takes more timed holds: `prepare` takes one more store read hold, and
two maintenance tasks (item 8) step and time their projection and index holds independently.
Not pursued further (decided by agent judgment, delegated 2026-11-02): the cost is two clock
reads and a few relaxed atomic updates per timed hold, inherent to timing sub-microsecond
holds; `lock_stats` stays off by default and the bench turns it on explicitly. Items 7 and 8
themselves did not reduce the per-hold cost; they bound the long holds, which the saturated
throughput does not see.

## Real-disk commit measurement (exit criterion 11, RFC question 8)

`rizzdb-experiment commit-disk --dir /home/agent/rizzdb-commit-disk` (release, `StdVfs`): a
100 000-row table, single-row updates, each writer its own key range, GC every 100 ms, a
checkpoint every 10 s, lock statistics and the shadow validator on. Environment: 10 CPUs
(aarch64) in a VM; the directory is on the root file system, an **overlay** whose upper layer
is on a virtio block device with a **write-back** cache (`/sys/block/vd*/queue/write_cache`).
Three runs; the third (below) staggers the paced writers' start times (the first two started
all eight writers on the same pacing grid, so they arrived in bursts of 8; B's p50 was then
0.95 ms instead of 0.40 ms, its p99 the same 5.3 ms). The saturated figures of the three runs
agree within 3 %.

Validity gate: `sync_data` p50 at W = 1 is 117 µs (≥ 50 µs), and with 16 KiB rows 152 µs
(+30 %, outside 10 %): the numeric gate **passes**.

A (saturated, 20 s each):

| W | Commits/s | `commit()` p50 / p99 / p99.9 | Section mean / p99 | `sync_data` p50 / mean / p99 | fsync share |
| --- | --- | --- | --- | --- | --- |
| 1 | 7 563 | 122 µs / 242 µs / 478 µs | 129 µs / 256 µs | 113 / 122 / 217 µs | 94 % |
| 2 | 7 213 | 128 µs / 280 µs / 42.7 ms | 135 µs / 256 µs | 117 / 125 / 209 µs | 92 % |
| 4 | 7 051 | 130 µs / 280 µs / 138 ms | 139 µs / 256 µs | 117 / 127 / 225 µs | 92 % |
| 8 | 7 073 | 130 µs / 262 µs / 332 ms | 138 µs / 256 µs | 121 / 127 / 225 µs | 92 % |
| 16 | 7 083 | 131 µs / 263 µs / 751 ms | 138 µs / 256 µs | 121 / 127 / 217 µs | 92 % |

B (8 writers paced at 1 000 commits/s in total, 60 s): achieved 999.9 commits/s; `commit()`
p50 404 µs, **p99 5.28 ms**, p99.9 14.1 ms; section mean 389 µs; `sync_data` p50 303 µs, mean
359 µs, p99 1.6 ms; fsync share 92 %.

The runs above (the item 10 commit) never drained the shadow validator: its subscription queue,
pushed inside the commit section, grew for the whole measurement (code review of items 6b–10,
finding 4; V1–V3 had the same defect but are not Phase 10 figures and were not re-run; the
latency run and the workload-based runs always drained). The fixed harness drains it every
100 ms and also reports, per run, the longest
`commit()` call, the calls of 100 ms or more, the fewest and most commits of one writer, the
mean wait for the commit mutex and the longest section hold (upper bound of its log2 bucket);
`--checkpoints 0` turns the checkpoints off. Two runs on the same VM after the fix
(2026-11-03, gate again 117 / 152 µs, passed):

A with checkpoints (as specified):

| W | Commits/s | `commit()` p50 / p99 / p99.9 / max | Calls ≥ 100 ms | Commits per writer (min–max) | Mean commit-mutex wait | Longest section hold | fsync share |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 7 014 | 124 µs / 285 µs / 603 µs / 22.8 ms | 0 | 140 942 | 5 ns | < 32.8 ms | 94 % |
| 2 | 6 691 | 132 µs / 317 µs / 45.7 ms / 323 ms | 16 | 66 344–67 559 | 150 µs | < 32.8 ms | 92 % |
| 4 | 6 476 | 135 µs / 315 µs / 150 ms / 1.06 s | 208 | 28 216–37 226 | 465 µs | < 16.4 ms | 92 % |
| 8 | 5 998 | 141 µs / 355 µs / 373 ms / 1.48 s | 410 | 12 130–17 794 | 1.17 ms | < 16.4 ms | 92 % |
| 16 | 6 105 | 139 µs / 349 µs / 775 ms / 4.31 s | 510 | 3 891–11 360 | 2.46 ms | < 16.4 ms | 92 % |

A without checkpoints (`--checkpoints 0`, the control run):

| W | Commits/s | `commit()` p50 / p99 / p99.9 / max | Calls ≥ 100 ms | Commits per writer (min–max) | Mean commit-mutex wait | Longest section hold |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 5 709 | 140 µs / 365 µs / 726 µs / 14.0 ms | 0 | 114 767 | 0 | < 16.4 ms |
| 2 | 6 797 | 131 µs / 319 µs / 46.7 ms / 290 ms | 24 | 65 254–70 936 | 147 µs | < 16.4 ms |
| 4 | 6 650 | 134 µs / 287 µs / 144 ms / 800 ms | 199 | 31 883–35 179 | 451 µs | < 16.4 ms |
| 8 | 6 150 | 139 µs / 343 µs / 372 ms / 1.85 s | 363 | 12 262–21 906 | 1.14 ms | < 131 ms |
| 16 | 6 075 | 141 µs / 330 µs / 863 ms / 3.42 s | 442 | 4 690–11 683 | 2.47 ms | < 16.4 ms |

B (8 writers paced at 1 000 commits/s): with checkpoints `commit()` p50 415 µs, p99 5.80 ms,
p99.9 14.5 ms, max 27.9 ms, per writer 7 505–7 506; without checkpoints p99 5.75 ms, p99.9
15.6 ms, max 59.9 ms, per writer 7 511–7 512. `sync_data` p50 336 µs, p99 1.4–1.5 ms in both.

Reading:

- The commit section is almost entirely the WAL `fsync` (92 %), so throughput does not grow
  with writers (6 000–7 600 commits/s at every W across all runs, at least 3× the 2 000
  commits/s headroom threshold).
- **The validator backlog was not the cause** of the item 10 tails: after the fix the
  saturated figures are within the run-to-run spread (6 000–7 000 commits/s here against
  7 100 before; the W = 16 p99.9 775 ms against 751 ms; B's p99 5.80 ms against 5.28 ms).
  The item 10 figures stay valid as recorded; the runs after the fix are the ones to compare
  with the host.
- **The checkpoint was not the cause either** (correcting the item 10 attribution): without
  any checkpoint the tails are the same (W = 16 p99.9 863 ms, longest call 3.4 s, 442 calls
  of 100 ms or more).
- **Writer starvation on the commit mutex is.** The section stays short (p99 ≤ 512 µs, the
  longest hold below 33 ms in every run but one, 131 ms once), yet single `commit()` calls
  wait up to 4.3 s, the number of slow calls grows with W at flat throughput, and the shares become
  unequal: at W = 16 one writer committed 3 891 times and another 11 360 (2.9×; 2.5× without
  checkpoints), where each writer runs the same loop. A call that waits seconds while no
  section lasts more than 16 ms waited through hundreds of other writers' sections: the
  commit mutex is a `std::sync::Mutex`, which is not fair (a writer that releases it and
  comes back within a few microseconds usually takes it again before a parked waiter is
  scheduled). With W = 1 there is nobody to starve and the longest call is 14–23 ms. B is
  paced (one commit per writer every 8 ms) and its shares are equal; its p99 is set by the
  slow paced syncs (p50 336 µs, p99 1.4 ms on an idle virtual device) queueing behind each
  other, not by starvation.
- A group-commit queue serves waiting writers in arrival order and removes this starvation
  (as would a fair lock); it would not change B's per-sync latency on this device, except by
  batching syncs that queue.

**Outcome (decided by agent judgment, delegated 2026-11-02): nothing is decided; group commit
stays off.** Applied literally, the rule says *adopt* (fsync share 92 % ≥ 50 % and B's p99
above 5 ms, in every run). The outcome rests **only on the device-validity argument**, which
overrides the numeric gate: the device is the class the gate exists to exclude (overlay file
system, VM, write-back cache, named in the spec's gate), and a 117 µs flush on a write-back
virtual disk is not evidence that `fsync` reaches stable media; the numeric gate only failed
to detect it. The earlier supporting argument that B's miss "comes from stalls rather than the
per-commit fsync cost" is withdrawn: the stalls are starvation, which a group-commit queue
removes. The measurement is listed for the user's host in the P1 joint review
(`rizzdb-experiment commit-disk --dir <empty directory on a local SSD>`, which now prints the
per-writer shares and slow calls; `--checkpoints 0` for the control run); the starvation result
is input to that decision: if the host shows the same unequal shares and multi-second calls
under saturation, that is a reason for an ordered commit queue (group commit or at least a fair
commit lock) independent of the fsync figures. It does not block Phase 11. If the host run
confirms the rule's outcome, group commit gets its ADR, spec amendment and work item before
Phase 11's commit-path work (the pipeline phases of item 9 make it a change of `write` only).

## 10-minute correctness run

`rizzdb-experiment correctness --rows 1000000 --seconds 600 --commit-rate 2000` on 92f5e5d
(before the review fixes), `release-checked` profile, shadow validator wired in:

- 1 166 428 commits, 5 206 583 rows written, 26 conflicts, 19 checkpoints, 6 `SnapshotTooOld`.
- Shadow oracle: 24 599 observations checked, **0 divergences**; the run exited 0 (the shadow
  validator would have aborted it on any rejected commit).
- RSS rose from 2 273 MiB (t = 61 s) to 2 710 MiB (t = 540 s). Part of the level over P0's
  1.2–1.8 GB is the shadow validator's full state copy; whether the rise is a trend or
  retention noise is not decided by a 10-minute run and is an open observation for Phase 17
  (memory measurement with and without the validator).
