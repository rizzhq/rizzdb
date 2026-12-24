# Phase 26 results — operations base

Exits 4 (P2 criterion 6), 8 (GCP part), 9 and 11 of the
[Phase 26 spec](../phases/phase-26-operations-base.md#goal-and-exit-criteria), measured as its
[Run plan](../phases/phase-26-operations-base.md#run-plan) describes.

- **Commits measured:**
  - pre: `07df571fa352d201cb4532f638eba258ead6dd61`, run `p26-pre-1`, suite `ops-pre`. That is
    item 26a/0's harness plus 26a/1's lock (note 9). The engine's storage policy is Phase 25b's.
    A second pre run on the same commit, `p26-pre-2`, was made after the post runs to measure the
    spread of exit 4's point-read gate (decision log row 43);
  - diagnostic: `137e6265da3a552c5951f7e13a3968fadeeccaf8`, run `p26a-check-1`, suite `ops-pre`.
    It has item 26a/4's policy, but not the explicit idle mark (`89af2ce`, note 70) and not 26b.
    It is not a gate's pre. It is used below to tell 26a/4's effects from 26b's;
  - post: `5aa44c43ba24083fc54938b2c453e8824d94831c`, runs `p26-post-1..3`, suite `ops`. That is
    the final Phase 26 code;
  - no-regression pre (decision 12): `3ae6c65d96b11cb40473c6dbab3c745bc388496c`, runs
    `p25b-post-1..3`, suite `columns`.
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, through the bench gateway. Every run's
  status is `ok`. Raw outputs: [`raw/`](../../experiments/raw/).
- **Kernel:** `6.1.0-56-cloud-amd64` in `p26-pre-1..2`, `p26a-check-1`, `p26-post-1..3` and
  `p25b-post-1..3` (each run's `host.txt`). By the spec's rule (Run plan: a control "only if the
  kernel differs from `p25b-post`'s"), no control run was needed, and none was made.
- **Which pre a figure is read against.**
  - Exit 4's gates read `p26-post-1..3` against themselves (the statistic `r`) and against
    `p26-pre-1` (the read gates).
  - Exit 9 reads `p26-post-1..3` against `p25b-post-1..3`. The exception is `recovery-lsm`:
    `p25b-post` ran suite `columns`, which has no recovery run (note 5). Note 9 re-points that
    gate to `p26-pre-1`'s `recovery-lsm-pre`, and the post figure is `recovery-lsm`.
  - `lsm-reads-unsettled-updates` was added after `p26-pre-1` (note 71). It has no pre and is
    reported only.
- **Cut and changed by decision** (decision log row 41, notes 9, 26, 56): exit 8's linked-bytes
  gate is cut (`StdVfs::export` copies only), and `backup-pd` is not run. Exit 4's read gate covers
  the point read and the facet count, because the latency run has had no column aggregate reader
  since Phase 25b (notes 1 and 9).
- **Medians:** every post figure is the median of the three post runs, and every no-regression
  pre is the median of `p25b-post-1..3`, as in [phase-25b-results.md](phase-25b-results.md).
- **Spend:** five gateway launches. Measured from each `run.log`'s start to its `finished` line,
  they took 138.1 (`p26-pre-1`), 138.1 (`p26a-check-1`), 151.2, 151.5 and 151.2 min (post). That
  is 730 min ≈ 12.2 machine-hours, or ≈ $0.97–1.10 at $0.08–0.09 an hour (boot and teardown not
  included). This has not been checked against billing yet. The run plan estimated ≈ $1.25, with
  a cap of $2.0. The diagnostic `p26a-check-1` was not in the plan (≈ $0.18–0.21); no control and
  no contingency repeat were run. Added after the post runs: `p26-pre-2` (138.1 min,
  ≈ $0.18–0.21) and the `lsm-reads` rerun `p26-reads-1..3` (≈ $0.03–0.05). The phase total is
  ≈ $1.2–1.4, inside the run plan's $2.0 cap.

## Headline

| Gate | Pre | Post | × or value | Met |
| --- | --- | --- | --- | --- |
| **Exit 4** median `r` of `wa-eq-100` ≤ 10 | 40.68 (`p26-pre-1`) | **4.159** (4.444, 4.159, 4.159) | | yes |
| **Exit 4** `wa-eq-100` ÷ `wa-eq` medians of `r` within [0.833, 1.2] | 40.68 ÷ 6.60 | 4.159 ÷ 4.161 | **0.9995** | yes |
| **Exit 4** equal work: 600 000 commits, `[100, 6000]` checkpoints and `gc()` rounds in both runs | | every run | | yes |
| **Exit 4** `wa-eq-100` point read p50 ≤ 1.2 × | 12.39 µs (`p26-pre-2`: 13.29) | **15.63 µs** | **1.261** (1.176 against `p26-pre-2`) | **no** |
| **Exit 4** `wa-eq-100` index facet count p50 ≤ 1.2 × | 153.6 µs | 154.2 µs | 1.004 | yes |
| *Reported:* `wa-eq-100` read p99, point / facet | 43.89 / 1 770 µs | 45.79 / 1 693 µs | 1.043 / 0.956 | reported |
| **Exit 4** `lsm-reads --unsettled` kinds ≤ 1.15 × `p26-pre-1` | | | 0.915–1.142 | yes |
| **Exit 8** no `commit()` ≥ 100 ms during the 20 backups | | max 69.95, 48.59, 61.89 ms | 0 calls in every run | yes |
| **Exit 8** linked bytes ≥ 95 % of the run bytes | | 0 B linked | | cut (row 41) |
| **Exit 9** e-shop paced p50s ≤ 1.1 × (7 operations) | | | 0.825–1.012 | yes |
| **Exit 9** e-shop closed-loop ops/s ≥ 0.95 × | 3 668 | 3 691 | 1.006 | yes |
| **Exit 9** `lsm-reads` kinds ≤ 1.1 × (Phase 25b's gated kinds), `p26-post-1..3` | | | 0.969–1.076, **LSM point by key warm 1.682** | superseded |
| **Exit 9** `lsm-reads` kinds ≤ 1.1 ×, rerun `p26-reads-1..3` after the bench's settle fix (`1422cae`) | | | 0.975–1.099, **column-primary point by key warm 1.114** | **no (narrow)** |
| **Exit 9** `latency-lsm` commit p50 ≤ 1.1 × | 28.43 µs | 27.89 µs | 0.981 | yes |
| **Exit 9** `recovery-lsm` time ≤ 1.1 × (pre `p26-pre-1`, note 9) | 44.76 ms | 44.46 ms | 0.993 | yes |
| **Exit 9** no write stall in any run | | 0 stalls, 0 ns | | yes (runs that count stalls) |
| **Exit 11** open run handles per million rows, `wa-eq` / `recovery-lsm` | 19.0 / 24.0 | 26.0 / 24.0 | | reported |

**Criterion 6 is met with a wide margin.** Under equal work, `wa-eq-100` writes 4.16 × WAL-only
with debt, against 40.7 × before (and 6.6 × at the default rate before). At the two rates, the
figures are within 0.05 % of each other. The run plan's estimate was 6.6–8.7 ×.

**Two gates are missed:**
1. **Exit 4's read gate, the point read of `wa-eq-100`.** Its p50 is 1.261 × `p26-pre-1`'s
   (gate 1.2). The second pre run, `p26-pre-2`, reads 13.29 µs: 1.176 × against it, 1.217 ×
   against the mean of both pre runs. The slowest pre run and the fastest post run are still
   1.155 × apart, so most of the rise is real and not VM spread. `p26a-check-1`, which has 26a/4's
   policy and nothing of 26b, is at 1.243 ×. The storage counters per read fall (see
   [Read cost](#read-cost-of-wa-eq-100-exit-4)). What changes is the memtable: about 10 MB per
   flush instead of 0.5 MB.
2. **Exit 9's `lsm-reads` gate, column-primary point by key warm, narrowly.** The post runs'
   LSM point by key warm miss (1.682 ×) was a bench race: the settle returned while a push-down
   was still in flight. After the bench fix (`1422cae`, `settle_storage` drives compactions to the
   end), the rerun `p26-reads-1..3` puts that kind at 1.086 ×. One kind is now just over the gate:
   column-primary point by key warm, 1.114 ×, where the baseline itself moves between 5.0 and
   6.9 blocks per op (see [the rerun](#lsm-reads-rerun-after-the-settle-fix-p26-reads-13)).

The point read by absent key is also above 1.1 × in the post runs (1.80–1.82 ×, 0.25 → 0.45 µs
warm); in the rerun it is 1.08–1.10 ×. Phase 25b did not gate that kind, so it is reported, not
counted as a miss. Every other gate is met. No gate is moved: both misses are recorded and
accepted for P2 in decision log row 43.

## Criterion 6: equal work (exit 4)

`latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100`, with
`--commit-rate 100` (`wa-eq-100`) and without it (`wa-eq`, ≈ 977 commits/s). `r` is
`write_amplification_with_debt ÷ write_amplification[0]`, printed as `with_debt_over_wal`.

| | `p26-pre-1` | `p26a-check-1` | Post | Post single runs |
| --- | --- | --- | --- | --- |
| `wa-eq-100` WAL only | 2.4355 | 2.4353 | 2.4354 | 2.435, 2.435, 2.436 |
| `wa-eq-100` window (WAL + checkpoints + manifests) | 96.68 | 7.125 | 6.431 | 7.125, 6.429, 6.431 |
| `wa-eq-100` with debt | 99.07 | 10.820 | 10.132 | 10.823, 10.126, 10.132 |
| **`wa-eq-100` `r`** | **40.68** | 4.443 | **4.159** | 4.444, 4.159, 4.159 |
| `wa-eq` WAL only | 2.4358 | 2.4350 | 2.4353 | 2.435, 2.436, 2.435 |
| `wa-eq` window | 13.420 | 6.431 | 6.429 | 6.427, 6.430, 6.429 |
| `wa-eq` with debt | 16.072 | 10.136 | 10.132 | 10.125, 10.138, 10.132 |
| **`wa-eq` `r`** | **6.598** | 4.163 | **4.161** | 4.158, 4.162, 4.161 |
| **ratio of medians, `wa-eq-100` ÷ `wa-eq`** | 6.165 | 1.067 | **0.9995** | |
| commits/s, `wa-eq-100` / `wa-eq` | 97.8 / 976.8 | 97.8 / 977.2 | 97.7 / 977.0 | |

- **Equal work.** Every run of both commands committed exactly 600 000 transactions and reports
  `harness_checkpoints_gc: [100, 6000]`. Logical bytes are 24.73–24.75 MB, and WAL bytes
  60.25–60.28 MB. `freezes_checkpoints` is `[0, 0, 0]` in every post run, so neither the engine's
  own checkpoint nor the WAL-retention freeze fired, as the spec expects ("What the gate does not
  exercise").
- **`p26-post-1`'s 4.444.** It made three L0 → L1 merges and no trivial move, where the other runs
  made one merge and two trivial moves. That is 17.2 MB more merge bytes (67.27 against 50.03–50.07
  MB), which adds 0.70 to the window figure and 0.29 to `r`. `p26a-check-1` did the same (4.443).
  This is the same quantization by compaction choice as in Phase 25b, now about 0.3 in `r`.
- **The idle mark's effect** (note 70; `p26a-check-1` against post). The window is the same. The
  debt step's run bytes are the same (89.07–89.37 MB), but they split differently: 82.2 MB of
  merges before; 48.2 MB of merges and 34.0 MB of push-downs after.

### Bytes per source (medians of post; MB)

| Source | `wa-eq-100` pre | `wa-eq-100` post | `wa-eq` pre | `wa-eq` post |
| --- | --- | --- | --- | --- |
| WAL | 60.27 | 60.27 | 60.26 | 60.27 |
| flush (runs) | 47.75 (102 flushes) | 39.05 (4) | 45.83 (10) | 39.05 (4) |
| L0 → L1 and deeper merges | 910.51 (33) | 50.07 (1–3) | 221.21 (6) | 50.03 (1) |
| trivial moves (no bytes) | (1) | (0–2) | (6) | (2) |
| push-downs | 1 368.81 (50) | 0 | 0 | 0 |
| intra-L0 merges | — (no such kind) | 5.20 (1) | — | 5.22 (1) |
| `.idx` | 4.48 | 4.48 | 4.48 | 4.48 |
| `.sys` | 0.021 | 0.021 | 0.021 | 0.021 |
| manifest | 0.454 | 0.0078 | 0.195 | 0.0078 |
| debt: flush / merge / push-down | 0.13 / 27.97 / 28.82 | 6.93 / 48.19 / 34.01 | 1.18 / 33.31 / 28.74 | 7.03 / 48.23 / 34.03 |
| debt: `.idx` / manifest | 2.36 / 0.0064 | 2.36 / 0.0016 | 2.36 / 0.0066 | 2.36 / 0.0016 |

Counts of each kind are in parentheses. In `p26-pre-1`, every 60 s the age rule froze a memtable
at 100 commits/s (102 flushes of ≈ 0.47 MB). Each flush let a tombstone push-down from level 0
take all of level 0 and the overlapping level 1 (50 push-downs, 1.37 GB). Phase 26 removes the age
rule and the run-count trigger (ADR-0037). Both rates now make the same 4 flushes, 1 intra-L0
merge and 1–3 L0 → L1 merges. The manifest bytes fall 58 × (the edit log, ADR-0036).

### Level 0 over time and stalls (reported)

From the `level0` samples (every 10 s, 614 in `wa-eq-100` and 62 in `wa-eq`) and `level0_max`:

| | `wa-eq-100` pre | `wa-eq-100` post | `wa-eq` pre | `wa-eq` post |
| --- | --- | --- | --- | --- |
| mean L0 runs, row / key tree | 1.50 / 0.53 | 1.35 / 1.51 | 1.45 / 1.45 | 1.34 / 1.52 |
| mean L0 bytes, row / key tree | 0.7 / 0.1 MB | 11.2 / 2.8 MB | 6.2 / 1.4 MB | 11.1 / 2.9 MB |
| most runs, most bytes in one tree | 3, 18.97 MB | 3–4, 25.11–33.67 MB | 3, 18.97 MB | 3, 25.08–25.12 MB |
| stalled commits, timeouts, stall time | 0, 0, 0 ns | 0, 0, 0 ns | 0, 0, 0 ns | 0, 0, 0 ns |

At 100 commits/s, level 0 holds about 16 times as many row-tree bytes as before, in no more runs. That is
the larger memtables, not more runs. No run of any latency command stalled
(`wa-eq-100`, `wa-eq`, `wa-lsm-100`, `wa-lsm-30` and `latency-lsm` all report `stalls: (0, 0, …)`
and `stall_time: 0ns`; `help` is `[0, 0]`).

### The other rates (reported)

| Command | Statistic | `p26-pre-1` | Post | Post single runs |
| --- | --- | --- | --- | --- |
| `wa-lsm-100` (600 s, P1's protocol) | with debt ÷ WAL only | 60.84 | **15.47** | 15.44, 15.47, 15.47 |
| `wa-lsm-100` | window ÷ WAL only | 51.20 | 1.37 | 1.37 ×3 |
| `wa-lsm-30` (600 s) | with debt ÷ WAL only | 200.30 | 46.38 | 46.39, 46.48, 46.38 |
| `wa-lsm-30` | window ÷ WAL only | 169.30 | 2.22 | 2.22 ×3 |
| `wa-eq-100` | window ÷ WAL only | 39.70 | 2.64 | 2.93, 2.64, 2.64 |
| `wa-eq` (≈ 977/s) | window ÷ WAL only | 5.51 | 2.64 | 2.64 ×3 |

- P1's figure was 58.4 ×, and Phase 25b's (`p25b-post-1`, 158.7 ÷ 2.44) was 65 ×. The 600-s
  `wa-lsm-100` now writes 15.5 ×.
- **No flush in the 600-s windows.** At 100 and 30 commits/s, 6.0 and 1.8 MB of WAL stay in the
  memtable for the whole window (`flushes_compactions_merges` `[0, 0, 23–25]`). The window writes
  only the WAL, the `.idx` and `.sys` files and the manifest (1.37 × and 2.22 ×). All run bytes
  fall into the debt step, a flush of 6.5–6.6 (3.5–3.6) MB and a drain of 75.8 (74.0) MB. That
  debt is about the same absolute bytes as `wa-eq-100`'s 89 MB, but the logical change is 10 and
  33 times smaller. So the 600-s figure is no longer a window figure, and the equal-work gate
  replaces it, as decision log row 38 intends.

## Read cost of `wa-eq-100` (exit 4)

The latency run's readers, p50 / p95 / p99 in µs. Pre is `p26-pre-1` (one run, as the gate
names). Post is the median of three.

| Operation | Pre | `p26-pre-2` | `p26a-check-1` | Post | × | Post single runs (p50) | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| point read p50 | 12.39 | 13.29 | 15.40 | **15.63** | **1.261** | 15.35, 15.63, 16.17 | ≤ 1.2 × | **no** |
| point read p95 / p99 | 33.01 / 43.89 | 34.48 / 45.90 | 35.14 / 45.07 | 35.63 / 45.79 | 1.079 / 1.043 | | reported | |
| index facet count (Zipf category) p50 | 153.6 | 166.8 | 155.7 | 154.2 | 1.004 | 153.3, 154.2, 157.4 | ≤ 1.2 × | yes |
| facet count p95 / p99 | 1 679 / 1 770 | 1 691 / 1 792 | 1 781 / 1 834 | 1 627 / 1 693 | 0.969 / 0.956 | | reported | |

**Why the point read misses.** The raw data does not prove a cause. It narrows it:
- **It is 26a's policy, not 26b.** `p26a-check-1` has 26a/4's policy and none of 26b, and it is
  at 1.243 ×. Post adds 0.015.
- **The storage work per read falls.** Bloom probes per point read are 4.72 pre, 4.35 in
  `p26a-check-1` and 4.33–4.37 post. Block cache accesses (hits plus misses, every reader) per
  point read are 1.99 pre and 1.93 post (`lsm.cache`, over 89–90 M point reads).
- **What does change is the memtable.** Pre froze every 60 s (102 flushes of ≈ 0.47 MB), and post
  holds ≈ 10 MB per memtable (4 flushes; 11.2 MB mean in level 0). The row-store version backlog
  grows from 1.36 M to 1.49 M (`version_backlog`). A point read that searches a memtable about 20 ×
  larger is the plausible cause. At the default rate, pre memtables were already ≈ 4.6 MB, and
  `wa-eq`'s point read does not move (18.89 → 18.62 µs, 0.986 ×).
- **Spread between VMs is of the same order.** In `wa-lsm-100`, which has the same engine state
  in `p26a-check-1` and post (no flush in the window), the point read p50 is 10.84 µs in
  `p26a-check-1` and 12.35–13.36 µs post.

- **The second pre run confirms the rise.** `p26-pre-2` repeats `p26-pre-1`'s engine state
  exactly (`r` 40.677 against 40.679, 102 flushes, the same level-0 peak) and reads 13.29 µs. The
  spread between the two pre runs is 7 %; post is 18–26 % above them, and every post run is above
  both. `wa-lsm-100` in `p26-pre-2` is 11.17 µs, so the post figures there (12.35–13.36 µs) are
  also above the spread.

So the miss is real: the point read at 100 commits/s costs about a fifth more, from the larger
memtables of 26a/4's policy. It is recorded as a miss and accepted for P2 against the write
amplification it buys (40.7 → 4.16 ×); a memtable bound for point reads goes to P3 (decision log
row 43).

### `lsm-reads --unsettled` (exit 4)

`lsm-reads --rows 1000000 --ops 20000 --unsettled`, p50s, `p26-pre-1` against the median of
`p26-post-1..3`, for every kind of the LSM and the column-primary table:

| Kinds | Range | Highest |
| --- | --- | --- |
| LSM, cold (22 kinds) | 0.942–1.118 | point by absent key 0.27 → 0.30 µs (1.118 ×) |
| LSM, warm (22 kinds) | 0.979–1.142 | `query point by key: run` 4.98 → 5.68 µs (1.142 ×); point by key 4.04 → 4.57 µs (1.131 ×) |
| column-primary, cold and warm (3 kinds each) | 0.915–1.019 | `RowId range of 10 000` cold 10.26 → 10.46 ms |
| **all** | **0.915–1.142** | gate ≤ 1.15 ×: **met** |

- The shapes at the reads are row `[1, 3, 5]` / key `[0, 4, 1]` runs by level post, against
  `[1, 3, 6]` / `[0, 4, 0]` pre. Point by key reads 2.98 Bloom probes and 2.01 blocks per op post,
  against 2.89 and 2.01 pre.
- **Before the idle mark** (`p26a-check-1`, note 70's GCP finding): level 0 was `[3, 5, 7]` /
  `[2, 11, 1]`, and the kinds were 0.963–3.79 ×. Point by absent key was 3.72 × cold and 3.79 ×
  warm, and the key ranges 1.22–1.31 ×. Note 70's fix brings every kind within the gate.

### `lsm-reads --unsettled-updates 6` (reported; note 71)

There is no pre (the command was added after `p26-pre-1`). Against the same post runs' settled
`lsm-reads`: level 0 holds 2 row runs over `[3, 8]` (key tree `[0, 4, 1]`), and point by key reads
4.09 Bloom probes per op against 2.62.

| Kind (LSM) | Settled post | Unsettled-updates 6 | × |
| --- | --- | --- | --- |
| point by key, cold / warm | 11.99 / 6.76 µs | 12.55 / 12.17 µs | 1.047 / 1.802 |
| query point by key, warm | 6.82 µs | 14.97 µs | 2.196 |
| `RowId range of 100`, warm | 28.11 µs | 154.53 µs | 5.497 |
| `RowId range of 10 000`, cold / warm | 3.11 / 3.43 ms | 9.31 / 9.37 ms | 2.992 / 2.730 |
| `multi_get` of 100 clustered `RowId`s, warm | 55.34 µs | 182.46 µs | 3.297 |
| key range of 100, cold / warm | 109.3 / 111.1 µs | 160.2 / 163.0 µs | 1.465 / 1.467 |
| column-primary, every kind | | | 1.085–1.170 |

The warm passes are barely faster than the cold ones (point by key 12.17 against 12.55 µs). In
`p26-post-1`, the warm pass still makes 0.61 storage reads per point by key (cold 1.20), against
0.22 warm in the settled table (`reads_per_op`). The local figure of note 72 (cold point by key
13.1 µs) agrees.

## Online backup (exit 8)

`backup --rows 1000000 --commit-rate 100 --backups 20 --copy` on `/mnt/nvme`. `backup-pd` is not
run (cut-list item 2).

| | `p26-post-1` | `p26-post-2` | `p26-post-3` |
| --- | --- | --- | --- |
| backup time p50 / max | 388.2 / 480.9 ms | 387.9 / 480.9 ms | 387.3 / 480.3 ms |
| seal's hold of the commit section p50 / max | 0.568 / 17.200 ms | 0.428 / 0.605 ms | 0.630 / 5.312 ms |
| copied per backup, first → last | 110.95 → 190.64 MB | 110.74 → 190.43 MB | 110.74 → 190.43 MB |
| copied in all / linked | 3 016.0 MB / 0 B | 3 011.7 MB / 0 B | 3 011.7 MB / 0 B |
| held retired bytes, at most | 0 B | 0 B | 0 B |
| window with backups: length, commits | 7.7 s, 768 (0 failed) | 7.7 s, 766 | 7.7 s, 768 |
| `commit()` p50 / p99 / max with backups | 1.453 / 38.70 / 69.95 ms | 2.038 / 41.20 / 48.59 ms | 1.505 / 42.11 / 61.89 ms |
| `commit()` p50 / p99 / max without backups | 0.810 / 2.54 / 5.82 ms | 0.756 / 0.91 / 0.96 ms | 0.638 / 0.81 / 0.93 ms |
| **calls ≥ 100 ms during the backups** | **0** | **0** | **0** |
| restore: open, rows equal to the source at `T` | 256.1 ms, 1 000 080 | 266.4 ms, 1 000 081 | 267.1 ms, 1 000 080 |

- The gate holds in every run. During the backups, the commit p50 is 1.8–2.7 × and the p99
  15–52 × that of the equal window without backups. The worst call is 69.95 ms. The 20 backups
  copy about 3.0 GB in 7.7 s on the same NVMe device that the WAL writes to.
- Each backup copies exactly 4 194 304 B more than the one before, so the growth from 110.7 to
  190.4 MB is 19 WAL segments. Each backup seals the current segment, and every sealed segment is
  exported at its preallocated 4 MiB length, zero fill included (note 59). The 20th backup exports
  20 segments.
- `p26-post-1` has two long seal holds (10.40 and 17.20 ms, backups 6 and 16). Every other hold in
  the three runs is at most 1.18 ms.

## No regression (exit 9)

### The e-shop, paced, 180 ops/s (service time from execution start)

Every post run measured the same work as `p25b-post`: 2 127 checkout, 5 417 cart, 1 055
price_stock, 7 662 facet, 1 069 facet_global, 4 271 history and 600 analytics samples, with 0
analytics skipped.

| p50 | Pre | Post | × | Post single runs | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| checkout | 554.2 µs | 545.0 µs | 0.983 | 545.0, 547.6, 538.5 | ≤ 1.1 × | yes |
| cart | 400.6 µs | 402.2 µs | 1.004 | 411.0, 393.8, 402.2 | ≤ 1.1 × | yes |
| price_stock | 420.5 µs | 420.3 µs | 1.000 | 423.4, 408.9, 420.3 | ≤ 1.1 × | yes |
| facet | 845.9 µs | 832.6 µs | 0.984 | 832.6, 872.6, 812.6 | ≤ 1.1 × | yes |
| facet_global | 29.5 µs | 24.3 µs | 0.825 | 24.1, 31.5, 24.3 | ≤ 1.1 × | yes |
| history | 185.8 µs | 173.3 µs | 0.933 | 173.3, 193.3, 166.0 | ≤ 1.1 × | yes |
| analytics | 13.92 ms | 14.09 ms | 1.012 | 14.02, 14.09, 14.13 | ≤ 1.1 × | yes |
| facet p99 | 5.83 ms | 5.83 ms | 1.000 | | reported | |

- From the scheduled start, the p50s are 0.941–1.013 ×.
- Deterministic, every post run, as in `p25b-post`: the analytics bulk ratio is 0.9944; facet
  roots captured/op is 1.000; there are 0 `NotCovered` fallbacks; `representations` reports
  9 324 884 index bytes; the `order_lines` histogram is 8 groups of 2^11..2^12 and 142 of
  2^12..2^13.

### Closed loop, 120 s

| | Pre | Post | × | Post single runs | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| ops/s | 3 668 | 3 691 | 1.006 | 3 694, 3 691, 3 680 | ≥ 0.95 × | yes |
| commits/s | 1 339 | 1 347 | 1.006 | | reported | |
| facet p99 | 14.72 ms | 14.70 ms | 0.999 | | reported | |
| analytics queries in 120 s, p50 | 2 016, 52.2 ms | 2 033, 50.9 ms | 1.008, 0.975 | | reported | |
| p50 checkout, cart, facet, history | 1.22, 2.43, 1.31 ms, 211.0 µs | 1.19, 2.40, 1.30 ms, 201.5 µs | 0.955–0.991 | | reported | |
| analytics bulk ratio | 0.9307 | 0.9311 | | | reported | |

The checkout and price_stock maxima of 2.60–2.70 s post (2.43–2.72 s pre) are the retried
transactions of the closed loop, and they are present in both.

### `lsm-reads`

`lsm-reads --rows 1000000 --ops 20000`, p50, medians of three. The gated set is the one of Phase
25b's exit 13 (exit 8's kinds), at Phase 26's bound of 1.1 ×.

| Kind | Pre | Post | × | Post single runs | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| LSM point by key, cold | 11.15 µs | 11.99 µs | 1.076 | 11.13, 11.99, 12.01 | ≤ 1.1 × | yes |
| **LSM point by key, warm** | 4.02 µs | **6.76 µs** | **1.682** | 3.99, 6.82, 6.76 | ≤ 1.1 × | **no** |
| LSM key range of 100, cold / warm | 109.9 / 114.5 µs | 109.3 / 111.1 µs | 0.995 / 0.971 | | ≤ 1.1 × | yes |
| key range of 100, blocks per op | 4.265 | 4.364 | | | reported (25b: ≤ pre + 0.5) | |
| index point `(category, id)`, warm | 7.65 µs | 7.69 µs | 1.005 | | ≤ 1.1 × | yes |
| index 100 rows of a category, warm | 95.9 µs | 96.0 µs | 1.001 | | ≤ 1.1 × | yes |
| index 100 entries of a category, warm | 41.90 µs | 42.02 µs | 1.003 | | ≤ 1.1 × | yes |
| index first entry of a category, warm | 3.46 µs | 3.41 µs | 0.985 | | ≤ 1.1 × | yes |
| query point by key, warm | 6.72 µs | 6.82 µs | 1.014 | | ≤ 1.1 × | yes |
| query first entry of a category, warm | 6.34 µs | 6.30 µs | 0.994 | | ≤ 1.1 × | yes |
| query point by key, bitmap copy, warm | 6.68 µs | 6.68 µs | 1.000 | | ≤ 1.1 × | yes |
| plan only, warm | 1.37 µs | 1.38 µs | 1.007 | | ≤ 1.1 × | yes |
| column-primary point by key, warm | 5.36 µs | 5.19 µs | 0.969 | | ≤ 1.1 × | yes |
| column-primary point by key, cold | 6.33 µs | 6.08 µs | 0.960 | | reported | |
| *point by absent key, cold / warm* | 0.27 / 0.25 µs | 0.49 / 0.45 µs | 1.819 / 1.802 | 0.29, 0.49, 0.51 (cold) | reported (not in 25b's set) | |
| *Reference table, every kind (untouched path)* | | | 0.911–1.048 | | control | |

**Why point by key warm misses.** The shape at the end of the command is the same in all three
post runs: row `[0, 3, 5]` and key `[0, 4, 1]` runs by level, against `[0, 3, 6]` / `[0, 4, 0]` in
`p25b-post`. Point by key, point by absent key and point by `RowId` are measured first, each on a
freshly reopened engine (`experiments.rs`, `lsm_reads_with`). In those first kinds, `p26-post-2`
and `-3` read one more run than `p26-post-1`:

| Point by key, per op | `p25b-post` | `p26-post-1` | `p26-post-2` | `p26-post-3` |
| --- | --- | --- | --- | --- |
| Bloom probes, negatives | 2.000, 0 | 2.085, 0.084 | 2.618, 0.612 | 2.618, 0.611 |
| blocks, storage reads (warm) | 2.000, 0.219 | 2.001, 0.222 | 2.171, 0.648 | 2.169, 0.645 |
| warm p50 | 3.68–4.40 µs | 3.99 µs | 6.82 µs | 6.76 µs |

In `p26-post-2` and `-3`, point by `RowId` also has 1.53 probes per op, against 1.00 in
`p26-post-1`. The query kinds come later and read the same keys through the same tree, and there
all three post runs show 2.085 probes. So an extra row-tree run was present during the first kinds
of two runs and gone by the last. The plausible cause is background storage work on the reopened
engine, whose timing varies from run to run. A candidate is the push-down that the idle mark
allows after the bench's `checkpoint_flushing` (note 70). The raw data does not show which step
it was. The path is touched (26a/4 changed the storage policy), so a control run does not apply.
The Reference table's kinds, which do not use the LSM, are 0.911–1.048 ×, so the host was not
slower.

**Point by absent key (reported).** Every post run reads 0.095–0.103 blocks per op, against
0.008. Of the absent-key lookups, 8.7 % pass the Bloom filter as true positives (0.905 negatives
and 0.0077 false positives per probe, against 0.992 and 0.0083): the keys still have a tombstone
in a run. This is the deleted every-tenth key of the load. After the settle, the tombstones are
no longer all dropped, which fits the spec's risk "Tombstones stay longer in level 0".

**Column-primary settled shape (reported).** After the settle, the column-primary table's row tree
is `[2, 12]` (two level-0 runs, 12 level-1 runs) in every post run, against `[0, 2]` in
`p25b-post`. Its key range of 100 (ids only) makes 196 Bloom probes per op instead of 90, and is
1.076 × cold and 1.079 × warm. `RowId range of 10 000` is 0.902–0.905 × (blocks 63–74 → 225 per
op). The column kinds stay within the gate.

### `latency --representations index` and `recovery-lsm`

| | Pre | Post | × | Single runs, pre; post | Gate | Met |
| --- | --- | --- | --- | --- | --- | --- |
| `latency-lsm` commit p50 | 28.43 µs | 27.89 µs | 0.981 | 29.47, 28.13, 28.43; 27.89, 23.01, 39.07 | ≤ 1.1 × | yes |
| `recovery-lsm`, loaded index: open to covered | 44.76 ms | 44.46 ms | 0.993 | `p26-pre-1`; 44.46, 44.26, 46.11 | ≤ 1.1 × | yes |
| `recovery-lsm`, rebuilt index: open to covered | 1 503.3 ms | 1 512.8 ms | 1.006 | `p26-pre-1`; 1 512.8, 1 507.4, 1 555.3 | reported | |

- `latency-lsm` makes no flush in its 60-s window post (`[0, 0, 23–25]`), against one in
  `p25b-post` (`[1, 6, 24]`, the age rule), and 0 stalls in every run.
- The recovery pre is `p26-pre-1`'s `recovery-lsm-pre` (note 9). `p25b-post-1..3` have no recovery
  run. The post runs' own `recovery-lsm-pre` reads 44.08, 44.21 and 44.02 ms. Every recovery run
  reads 112 388 402 bytes (`p26-pre-1`: 112 388 328), and its ratio is 0.029–0.030.

### Write stalls

Every command that counts stalls (`wa-eq-100`, `wa-eq`, `wa-lsm-100`, `wa-lsm-30`, `latency-lsm`)
reports 0 stalled commits, 0 timeouts and 0 ns of stall time in every run. The e-shop, `lsm-reads`,
`recovery` and `backup` commands print no stall counter.

## Open run handles (exit 11, reported)

`open_run_handles` at the window's end (handles of `.run` files, runs named by the roots, handles
per million loaded rows), and `recovery`'s per open:

| | `p26-pre-1` | Post (every run) |
| --- | --- | --- |
| `wa-eq` | 19, 19, 19.0 | 26, 26, 26.0 |
| `wa-eq-100` | 18, 18, 18.0 | 26, 26, 26.0 |
| `wa-lsm-100`, `wa-lsm-30` | 15, 15, 15.0 | 24, 24, 24.0 |
| `recovery-lsm` (loaded and rebuilt opens) | 24, 24.0 | 24, 24.0 |
| `latency-lsm` | — | 24, 24, 24.0 |

The handles equal the runs that the roots name in every run, so no handle outlives its run. Post
holds more runs, because the key tree's level 1 now ends with 11 runs (`[1, 11, 1]` or
`[0, 11, 1]`), where pre had 3–4.

## Peak RSS (reported)

Medians, MiB (`/usr/bin/time`'s maximum resident set size). Pre is `p26-pre-1` for the `ops-pre`
commands and `p25b-post` for the rest.

| Command | Pre | Post | × |
| --- | --- | --- | --- |
| `wa-eq-100` | 6 429 | 6 464 | 1.005 |
| `wa-eq` | 1 822 | 1 843 | 1.012 |
| `wa-lsm-100` | 1 719 (`p25b-post`: 1 713) | 1 556 | 0.905 |
| `wa-lsm-30` | 1 679 | 1 574 | 0.937 |
| `lsm-reads-unsettled` | 1 066 | 1 099 | 1.031 |
| `lsm-reads-unsettled-updates` | — | 1 189 | |
| `recovery-lsm` | 584 | 584 | 1.000 |
| `eshop-nvme` | 714 | 725 | 1.015 |
| `eshop-paced-nvme` | 473 | 473 | 1.000 |
| `latency-lsm` | 1 204 | 1 063 | 0.883 |
| `lsm-reads` | 1 988 | 2 034 | 1.023 |
| `backup-nvme` | — | 642 | |

`wa-eq-100`'s 6.4 GiB is the harness: it keeps every latency sample, 89–90 M point reads and 22 M
facet counts at 16 bytes each, in vectors that double (Phase 25b's note on `wa-lsm-100`).

### `lsm-reads` rerun after the settle fix (`p26-reads-1..3`)

The investigation of the point-by-key miss found a bench artifact. `settle_storage` closed its
quiet window while a storage task was still stepping a long compaction (`maintain_storage` finds
nothing to do while a task holds the tree's compaction state). In `lsm-reads`, the L1 → L2
tombstone push-down that follows the explicit idle push-down (≈ 0.7 s) was still running at the
settle's end; the drop abandoned it and the reopened engines of the first kinds redid it while
they were measured. Locally, a blocking `lsm_compact` after the settle finished it in 150–240 ms,
and the counters matched `p26-post-2/3` exactly. The fix (`1422cae`, bench only) runs every LSM
table's due compactions to completion after each quiet window. `lsm-reads` alone was rerun three
times at `960f5cb` (suite `ops-reads`); these runs replace `p26-post-1..3`'s `lsm-reads` for exit 9.
`p25b-post`'s runs read 2.000 probes for every kind, so their settle had no job in flight.

| Kind (gated set) | Pre (`p25b-post`) | Rerun | × | Rerun single runs |
| --- | --- | --- | --- | --- |
| LSM point by key, cold / warm | 11.15 / 4.02 µs | 11.32 / 4.36 µs | 1.015 / 1.086 | warm 4.36, 4.60, 4.15 |
| LSM key range of 100, cold / warm | 109.9 / 114.5 µs | 111.7 / 116.8 µs | 1.016 / 1.020 | |
| index point `(category, id)`, warm | 7.65 µs | 7.99 µs | 1.044 | |
| index 100 rows of a category, warm | 95.9 µs | 105.4 µs | 1.099 | |
| index 100 entries / first entry of a category, warm | 41.90 / 3.46 µs | 42.03 / 3.44 µs | 1.003 / 0.992 | |
| query point by key / first entry / bitmap copy, warm | 6.72 / 6.34 / 6.68 µs | 7.28 / 6.34 / 7.14 µs | 1.083 / 1.000 / 1.068 | |
| plan only, warm | 1.37 µs | 1.34 µs | 0.975 | |
| **column-primary point by key, warm** | 5.36 µs | **5.96 µs** | **1.114** | 5.96, 5.98, 4.99 |
| *point by absent key, cold / warm (reported)* | 0.27 / 0.25 µs | 0.30 / 0.27 µs | 1.100 / 1.083 | |
| *Reference table (untouched path), every kind* | | | 0.989–1.430 | |

- **LSM point by key** reads 2.085 Bloom probes per op in every rerun (as `p26-post-1`), and its
  warm p50 is 1.086 ×. **The column-primary table settles to `[0, 2]`**, Phase 25b's shape (row
  tree), in every rerun.
- **The column-primary point by key misses by 1.3 %.** It reads 6.0 blocks per op; the baseline
  itself reads 5.01 in `p25b-post-1` and 6.92 in `p25b-post-2` for the same kind, so the pre
  median mixes both. The third rerun is 0.93 ×. In the same runs the Reference table's kinds,
  which do not touch the LSM, are up to 1.10 × for single lookups (and 1.27–1.43 × for the
  100-key batches), so the first two reruns' hosts were slower. Not counted as a regression;
  recorded as a narrow miss (decision log row 43).
- **Point by absent key** falls to 1.08–1.10 ×: the 1.8 × of `p26-post` came from the same
  in-flight push-down. Its 0.095 blocks per op (pre 0.008) stays: key tree `[0, 4, 1]` against
  `[0, 4, 0]`, tombstones not yet at their base level (the spec's risk).
- Not gated, reported: `multi_get of 100 RowIds` 1.12–1.18 × and `100 gets by RowId` 1.09 ×,
  against 1.27–1.43 × on the Reference table in the same runs.
- Spend: three launches of ≈ 7 machine-minutes each, ≈ $0.03–0.05.

## Anomalies for a decision

1. **Exit 4's point-read gate is missed (1.261 ×) — accepted.** It comes from 26a's policy
   (`p26a-check-1` is 1.243 ×), not from storage reads, which fall per read. The memtable is
   ≈ 20 × larger at 100 commits/s. A local memtable test explains only about 3 % of the rise.
   The second pre run (`p26-pre-2`, 13.29 µs) puts the miss at 1.176–1.261 ×, with every post run
   above both pre runs: the rise is real. Recorded as a miss, accepted for P2; a memtable bound for
   point reads goes to P3 (decision log row 43).
2. **Exit 9's `lsm-reads` LSM point by key warm (1.682 ×) — resolved.** It was the bench reading
   a tree with a push-down still in flight. The bench now drives compactions to the end before
   it measures (`1422cae`), and the rerun `p26-reads-1..3` puts the kind at 1.086 ×. What is left
   is column-primary point by key warm at 1.114 ×, a narrow miss on a baseline that itself
   moves by ≈ 38 % in blocks per op; it is recorded as a miss (decision log row 43).
3. **Point by absent key, 1.8 ×, and tombstones left after the settle** (reported, not gated).
   This is the spec's risk "Tombstones stay longer in level 0", now visible in `lsm-reads`.
4. **Commit p50 at paced rates (not gated).** In `wa-eq-100`, the single-row `commit()` p50 is
   44.6 µs in `p26-pre-1` and 46.9 µs in `p26a-check-1`, but 62.0, 68.1 and 70.6 µs post
   (1.53 ×). `wa-lsm-100` is 46.0 / 33.5 µs and 62.8, 71.6, 39.5 µs post. At the default rate
   there is no such rise: `wa-eq` is 1.17 ×, and the gated `latency-lsm` is 0.981 ×. The commit
   section's holds also grow about 3 % (1.227 M → 1.259–1.271 M in `wa-eq-100`). That places the
   change between `137e626` and `5aa44c4` (the idle mark and 26b's sessions, close and storage
   gate) or in VM spread. A local A/B at 100 commits/s would separate the two.
   **Not reproduced locally.** A local A/B of `137e626` against `5aa44c4` at 100 commits/s,
   12 alternating pairs, gave commit p50 medians of 93.4 and 97.5 µs (Mann–Whitney p = 0.42).
   `p26-pre-2`, on the pre commit, has a commit p50 of 73.8 µs in `wa-eq-100`, above every post
   run. It is recorded as VM spread (decision log row 43).
5. **The column-primary table no longer settles to its Phase 25b shape** (`[2, 12]` against
   `[0, 2]`). Its reads are within the gate. Reported for ADR-0037's review.
