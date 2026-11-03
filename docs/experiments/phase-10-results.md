# Phase 10 results

Measurements of Phase 10 ([spec](../specs/phase-10-locks-and-horizons.md), exit criteria 9–11),
2026-11-03. Machine: 10 cores (aarch64, 16 KiB pages), 15 GB RAM, a VM whose root file system
is an overlay; other agents may have run builds on the same machine. Release profile.

## Latency run (exit criterion 10)

`nexdb-experiment latency --seconds 60 --lock-stats 1`: `SimVfs`, 1 M rows, 2 writers paced at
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

## Lock-statistics overhead (Phase 8 open item)

`nexdb-experiment latency --commit-rate 1000000 --seconds 10` (saturated), 1 M rows, ten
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

`nexdb-experiment commit-disk --dir /home/agent/nexdb-commit-disk` (release, `StdVfs`): a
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

Reading: the commit section is almost entirely the WAL `fsync` (92 %), so throughput does not
grow with writers (about 7 100 commits/s at every W, 3.5× the 2 000 commits/s headroom
threshold). The tails grow with W (p99.9 42 ms at W = 2 to 751 ms at W = 16): one device stall
(most likely the checkpoint's own file sync every 10 s competing with WAL syncs on the same
device) delays every waiting writer. B misses the 5 ms p99 by 0.28 ms; paced syncs are slower
than saturated ones (303 µs vs 117 µs p50: an idle virtual device), and the p99 is set by the
same stalls.

**Outcome (decided by agent judgment, delegated 2026-11-02): nothing is decided; group commit
stays off.** Applied literally, the rule would say *adopt* (fsync share 92 % ≥ 50 % and B's
p99 5.28 ms > 5 ms). But the device is exactly the class the gate exists to exclude (overlay
file system, VM, write-back cache, named in the spec's gate): a 113 µs flush on a write-back
virtual disk is not evidence that `fsync` reaches stable media, the numeric gate only failed to
detect it, and the miss is marginal and caused by stalls rather than by the per-commit fsync
cost that group commit amortizes. The measurement is listed for the user's host in the P1
joint review (`nexdb-experiment commit-disk --dir <empty directory on a local SSD>`); it does
not block Phase 11. If the host run confirms the rule's outcome, group commit gets its ADR,
spec amendment and work item before Phase 11's commit-path work (the pipeline phases of item
9 make it a change of `write` only).
