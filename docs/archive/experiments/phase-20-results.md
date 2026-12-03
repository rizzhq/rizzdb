# Phase 20 results — group commit and WAL preallocation

- **Commit measured:** `fe31f7e3915824669f550749d51d8df32b4a0a2c` (Phase 20 items 1–3 plus the
  item 4 fixes: background executor in `commit-disk`, spare preallocated segments).
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, as Phase 18 (local NVMe 375 GiB ext4
  `noatime`; pd-balanced 100 GiB ext4). Launched through the bench gateway.
- **Runs:** `p20-commit-2..4` (suite `commit`). Raw outputs: [`raw/`](../../experiments/raw/). Figures are the
  median of the three runs. `p20-commit-1` (at the item 1–3 commit, before the fixes) is kept
  in `raw/` for the record; it found the stall described under "Slow commits" and is not part of
  the medians.
- **fio gate:** every `commit-disk` run (12 of 12) reported `valid: true`. fdatasync p50:
  NVMe 68–84 µs (default job) and 67–83 µs (overwrite job); pd 791–881 µs (default) and
  247–276 µs (overwrite). The preallocated runs are gated against the overwrite job, which
  writes the file in full first: a preallocated segment is overwritten in place, and fio's
  default job converts unwritten extents on every write.

## Group commit (`commit-disk`, exit 2)

Without preallocation (each segment grows by appends):

| Writers | NVMe commits/s | NVMe p99 | group size | pd commits/s | pd p99 | group size |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 3 869 | 0.37 ms | 1.0 | 1 182 | 1.09 ms | 1.0 |
| 2 | 4 116 | 0.62 ms | 1.0 | 1 273 | 2.05 ms | 1.0 |
| 4 | 7 574 | 0.88 ms | 2.0 | 2 560 | 2.07 ms | 2.0 |
| 8 | 14 699 | 2.02 ms | 4.1 | 5 167 | 2.08 ms | 4.2 |
| 16 | 25 491 | 2.28 ms | 8.0 | 9 707 | 2.27 ms | 8.1 |
| W16 / W1 | **6.62×** | | | **7.78×** | | |

With preallocation (the default for real files since item 4, `WalPreallocation::Auto`):

| Writers | NVMe commits/s | NVMe p99 | group size | pd commits/s | pd p99 | group size |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | 10 264 | 0.13 ms | 1.0 | 3 375 | 0.41 ms | 1.0 |
| 2 | 10 942 | 0.23 ms | 1.0 | 3 573 | 0.77 ms | 1.0 |
| 4 | 18 848 | 0.28 ms | 2.0 | 7 245 | 0.76 ms | 2.0 |
| 8 | 34 348 | 0.45 ms | 4.1 | 14 119 | 0.86 ms | 4.2 |
| 16 | 46 977 | 2.18 ms | 6.8 | 25 445 | 1.06 ms | 8.1 |
| W16 / W1 | **4.74×** | | | **7.53×** | | |

- **Exit 2 is met in both variants:** W16/W1 ≥ 4× on NVMe and pd. Against the Phase 18 engine
  (4 136 / 1 062 commits/s at W = 16), the default configuration commits 11.4× (NVMe) and 24×
  (pd) more at 16 writers.
- **B (8 writers paced at 1 000/s), NVMe p99:** 0.38 ms without, 0.16 ms with preallocation
  (target ≤ 2 ms). pd: 1.33 / 0.46 ms.
- **No commit above 100 ms** in any of the 36 measured `commit-disk` runs. Maximum single
  commit: 11.1 ms (NVMe), 8.7 ms (pd) without preallocation; 47.2 ms (NVMe), 9.8 ms (pd) with
  it. `over_100ms` and LSM stalls are 0 everywhere.
- **Two writers do not group** (group size 1.0, +6–8 % throughput): the second writer arrives
  while the first one's sync runs and becomes the next leader alone. Grouping starts at W = 4,
  where the group size tracks W / 2. This is the leader handoff ADR-0023 chose (no waiting
  window); a delay to collect followers would trade W = 1 latency for it and is not proposed (the
  optional leader loop of the item 1–3 review, spec note 13 g, stays undone).
- **W = 1 without preallocation is 6 % below Phase 18** (3 869 vs 4 136 commits/s). The sync
  itself is about the same (p50 217–225 µs in Phase 18, 225–258 µs here); the rest is the
  sequence step and the publish turnstile, both short (section p50 ≈ 5 µs). Not pursued:
  the default now preallocates.

## WAL preallocation (exit 6)

- **NVMe `sync_data` p50 at W = 1: 225 µs → 76 µs (−66 %).** The adoption rule (≥ 25 %) is met;
  preallocation is adopted and is the default for `StdVfs` with a background executor
  (`WalPreallocation::Auto`; `SimVfs` tests stay off unless forced). pd: 770 → 258 µs (−66 %).
- Appending a segment makes every `fdatasync` journal a size change (ext4 metadata), which
  costs 3× the data write on NVMe; overwriting a zero-filled segment avoids it. The preallocated
  `sync_data` p50 (76 µs) matches fio's overwrite job (67–83 µs).
- Spare segments are prepared off the commit path; a rollover renames the spare. The NVMe max
  commit with preallocation (21–47 ms) is higher than without (2–11 ms), at every W including 1.
  It does not breach the 100 ms bound; the likely source is the 64 MiB zero-fill of the next
  spare competing for the device. Recorded, not pursued in P2.
- **Disk cost:** a segment plus a spare, 2 × 64 MiB by default (2 × 16 MiB when LSM tables cap
  the segment size), per database.

## Fairness (exit 5, reported, not gated)

`per_writer` fewest / most at W = 16 (median run): NVMe 31 923 / 31 994 (0.2 % spread), pd
12 141 / 12 178; with preallocation 58 713 / 58 955 and 31 803 / 31 866. The unfair
`std::sync::Mutex` section does not starve writers under this load.

## Slow commits (the `p20-commit-1` finding)

`p20-commit-1` had commits up to 519 ms at W = 16 while syncs and the section stayed short. The
item 4 attribution (`Engine::take_slow_commits()`) placed them in `prepare`: `commit-disk` ran
without a background executor, so frozen memtables were flushed only by stalled committers
helping. With a `ThreadExecutor` (as every real deployment has), the stall is gone. The
attribution stays in `commit-disk`'s output (`slow`, `stalls`, `flushes` per run).

## E-shop (unchanged, as expected)

| | Phase 18 | Phase 20 (median) |
| --- | --- | --- |
| closed loop ops/s, commits/s | 95, 36 | 98, 37 |
| checkout p99 | 12.1 ms | 11.3 ms |
| facet p50 / p99 | 73.6 ms / 1 015 ms | 73.4 ms / 1 004 ms |
| paced checkout p99 (50 % load) | 884 ms | 901 ms |

The e-shop is CPU-bound on the filtered facet query (Phase 18 finding 1); group commit does not
move it. P2 exit criterion 1 (≥ 72 commits/s, checkout p99 ≤ 10 ms at 50 % load) waits for
Phases 22–24.
