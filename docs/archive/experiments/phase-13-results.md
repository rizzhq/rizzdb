# Phase 13 results (draft)

Measurements of Phase 13b ([spec](../phases/phase-13b-lsm-row-store.md)): item 2a (commit-section
anatomy, the Phase 11 `Commit` maxima), item 2b (`SimVfs` pages), item 8 (LSM
measurements, exit criteria 5, 8 and 9) and item 9 (write amplification with checkpoints, exit
criterion 11, P1 exit criterion 5). Draft: the phase is not closed; the joint review reads
it first.

**Machine (every run below):** 10 cores (aarch64, 16 KiB pages), 15 GB RAM, Linux 7.0.14 in a
VM whose root file system is an overlay (virtio block device, write-back cache). The agent was
the only one running; no build ran during a measurement (runs were sequential, from copies of
the release binaries). Load average before each run 2.3–4.0 (the runs' own threads: two
writers, two readers, a maintenance thread and the executor). Release profile.

## Item 2a: the `Commit` hold maxima (Phase 11 open item)

**Instrumentation** (commit `2798e1d`): with lock statistics on, the commit guard records per
hold its kind (`Commit`, `Ddl`, `Maintenance`, `Checkpoint` capture, `Other`) and the durations
of the pipeline phases `validate` (`validate_and_assign`), `wal_append` (meta validation,
encoding, rollover if any, the append), `wal_sync`, `record` (recent-change table),
`authority` (the authority apply, store read lock included), `sync_apply`, `subscription` and
`publication`; the WAL reports its last sync duration, so the append/sync split costs no extra
clock read. Per 1-second window the engine keeps the longest hold with its phases, each phase's
maximum and each kind's maximum (`Engine::take_anatomy_window`). `SimVfs::measure_holds` times
every hold of the simulated file system's single mutex from its acquisition and keeps the
longest (operation, file, length), and since the review fix H1 also the longest wait for it
(the waiting operation). The latency run takes both every second and records its storage and WAL segment size.
A "window" is one such sample: the harness thread that takes it also runs the 10-s
checkpoints, so a window that straddles a checkpoint lasts up to that checkpoint longer than
1 s (reference checkpoints 72–117 ms; review finding L5); window counts below are per sample.

**Overhead.** With lock statistics off the guard carries no anatomy (no clock read; one
branch per mark). With them on a commit reads the clock about 8 more times (19–20 ns per
`Instant::now()` on this machine, measured for the review with a scratch loop of 10 M reads, five
rounds, release; about 0.16 µs per commit) plus a few relaxed atomic maxima. Saturated runs
(`latency --commit-rate 1000000 --seconds 10`, LSM tables, 1 M rows), four alternating pairs
each, base `aec5a86` against `2798e1d`: lock statistics off 18 819 (18 091–19 862) against
18 973 (18 335–19 660) commits/s; on 19 048 (18 644–19 674) against 19 390 (19 281–19 558).
No difference outside the run-to-run noise (±5 %).

**Runs.** Re-measured after the agent code review of items 2a, 2b and 8 (finding H1):
`SimVfs::measure_holds` had taken a hold's start time before acquiring the mutex, so an
operation that waited for the mutex recorded its wait as its own hold, and the first draft of
this section attributed the checkpoint's hold to the WAL append that waited for it. The
corrected measurement (commit `a483104`) starts a hold at the acquisition and records the
longest wait apart, with the waiting operation; the anatomy line prints both. The runs below
use the code of `2798e1d` (before item 2b) and of `07587dd` (item 2b) with `a483104`'s
measurement change cherry-picked in scratch worktrees (no other change), release builds, run
one at a time, 2026-11-03 20:52–21:05 UTC, load average 2.5–3.6 before each run (the runs'
own threads; a read-only review agent was idle):
`rizzdb-experiment latency --seconds 60 --storage reference [--segment-size 1048576]`, the
Phase 10/11 configuration (`SimVfs`, 1 M rows, two writers paced at 1 000 commits/s,
checkpoint and projection compaction every 10 s, GC every 100 ms), standard mode, 4 MiB
segments (the bench's size) and 1 MiB segments, three runs each, interleaved. (The first
draft's runs at 14:54–15:16 UTC also had one control-mode run per size; with the corrected
measurement they were not repeated: the control runs showed the same pattern and are not
needed for the attribution.)

| Run | `Commit` hold max | Windows with a hold ≥ 1 ms | … whose largest part is `wal_append` | … with a `SimVfs` hold ≥ half of it (wait excluded): all / not on the WAL | … whose WAL append **waited** ≥ half of it | Longest `.tbl` `sync` hold | Longest WAL `append` hold (its own) | Single-row `commit()` p50 / p99 / p99.9 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| before 2b, 4 MiB ×3 | 18.8 / 11.9 / 22.0 ms | 9 / 9 / 7 | 6 / 6 / 5 | 6 / 5 / 5; 5 / 5 / 5 | 5 / 5 / 5 | 17.5 / 13.1 / 22.8 ms | 4.3 / 0.33 / 0.27 ms | 29–31 µs / 627–711 µs / 0.86–1.76 ms |
| before 2b, 1 MiB ×3 | 14.3 / 27.1 / 12.1 ms | 13 / 15 / 7 | 5 / 6 / 5 | 5 / 8 / 5; 5 / 5 / 5 | 5 / 5 / 5 | 13.0 / 28.5 / 12.7 ms | 0.20 / 2.1 / 2.0 ms | 22–33 µs / 511–754 µs / 0.86–2.57 ms |

- **Every checkpoint window (t = 10, 20, 30, 40, 50 s; 5 of 5 in all six runs) holds a commit
  that waited for the `SimVfs` mutex in its WAL append** while the checkpoint's `sync` of its
  65 MB `.tbl` full-state file held it for 7.5–28.5 ms. For example (first 4 MiB run):
  `t=50s Commit 18818us [validate 1 wal_append 18322 …] | simvfs 17512us sync …11.tbl len
  65199576 wait 18179us append wal-…48226.log`: of the commit's 18.3 ms in `wal_append`, 18.2 ms
  were the wait. These are the maxima of five of the six runs; the sixth's (14.3 ms, 1 MiB run
  1) is a `sync_apply` hold at t = 44 s with no `SimVfs` hold above 23 µs in its window.
- **Mechanism.** `SimVfs` serializes every operation of every file on one mutex and kept each
  file in one `Vec<u8>` for its current and one for its durable content. The checkpoint's
  `sync` of its 65 MB file copied every unsynced byte into the durable `Vec` while holding that
  mutex, and the committing thread's WAL append waited for it. The WAL append's own holds stay
  short (at most 0.2–4.3 ms per run, in other windows, never in a checkpoint window); the first
  draft's claim that the WAL append itself held the mutex for 9–18 ms in some checkpoint
  windows, and its hypothesis of page faults stalled behind the checkpoint's buffers, came from
  the wait counted as a hold and are withdrawn.
- **The hypothesis as stated is rejected**: the WAL segment's own reallocation is not the
  cause. With 1 MiB segments (a WAL `Vec` of at most 1 MiB) the maxima stay (12.1–27.1 ms
  against 11.9–22.0 ms), in the same checkpoint windows, behind the same `.tbl` syncs.
- **What it is instead: `SimVfs` whole-file copies of the checkpoint files under its one
  mutex**, which the WAL append has to wait for. That is `SimVfs` code, which exit criterion 8
  says to fix, and the fix is item 2b's paging (no whole-file copies). Item 2b therefore ran
  (decided by agent judgment (delegated 2026-11-02): the spec's trigger "the maxima in the
  append or sync, and a 1 MiB run removes them" is met in its first half only; the second half
  fails because the copied file is the checkpoint, not the segment, and paging removes both).
- **Smaller parts.** Holds of 1–9.5 ms in `validate` in the first seconds (the recent-change
  table pruned after the setup's GC), `sync_apply` up to 14.3 ms and `authority` up to 5.5 ms in
  other windows; not attributed below the phase (the residual maxima of item 8, below).

## Item 2b: `SimVfs` in pages

`SimVfs` keeps file contents in 64 KiB pages (commit `07587dd`): full pages are shared (`Arc`)
between a file's current and durable content, the tail is owned; an append never moves earlier
bytes, a sync of an append-only file shares the new pages and copies only the tail's new bytes.
`tests/sim_pages.rs` measures every append and sync with a counting allocator: at most the
operation's own data plus three pages (an 8 MiB WAL in 200-byte frames synced each time; a
32 MiB file in 1 MiB blocks synced once: 0 bytes allocated by the sync beyond the page list).
On the previous `SimVfs` the test fails at an append that allocated 12.5 MiB.

**Re-run** (code of `07587dd` with the corrected hold measurement, as above; same commands,
interleaved with the runs above):

| Run | `Commit` hold max (largest part) | Windows with a hold ≥ 1 ms | … `wal_append` largest | … `SimVfs` hold ≥ half (wait excluded) / WAL append waited ≥ half | Longest `SimVfs` hold of the run | Longest commit hold in a checkpoint window | Single-row `commit()` p50 / p99 / p99.9 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| after 2b, 4 MiB ×3 | 1.0 (`validate`, t = 1 s) / 2.1 (`wal_append`) / 9.3 ms (`validate`, t = 1 s) | 1 / 2 / 7 | 0 / 1 / 2 | 0 / 0 / 2; 0 / 0 / 1 | 0.48 (`sync_dir`) / 0.44 (`sync_dir`) / 5.3 ms (WAL `append`, t = 28 s) | 0.86 / 2.1 / 5.6 ms | 29–34 µs / 626–793 µs / 0.83–1.44 ms |
| after 2b, 1 MiB ×3 | 3.4 (`wal_append`) / 11.2 (`validate`, t = 45 s) / 4.7 ms (`authority`) | 3 / 5 / 3 | 1 / 2 / 0 | 0 / 1 / 0; 0 / 0 / 0 | 0.97 / 3.4 / 2.2 ms (WAL `append`) | 2.0 / 1.6 / 1.1 ms | 23–33 µs / 470–679 µs / 0.79–0.94 ms |

**The Phase 11 maxima are attributed and removed:** no checkpoint window holds a commit that
waited for a `.tbl` `sync` any more (the longest `.tbl` hold is an `append` of one 1 MiB block,
0.33–0.69 ms), and the longest commit hold of a checkpoint window is 0.86–5.6 ms (was
7.5–28.5 ms). One commit waited for a `sync_dir` (2.1 ms hold, it clones the directory map) in
a checkpoint window. The longest `SimVfs` hold of a run is 0.44–5.3 ms (the first draft's
0.48 ms counted waits as holds and came from other runs; it is replaced by these figures): in
four of the six runs a WAL append's own hold of 1–5.3 ms outside the checkpoint windows (at
segment lengths of 0.1–2.3 MB; not attributed: preemption of the holder is the open
hypothesis, as for the residual maxima of item 8). The remaining maxima
(1.0–11.2 ms) sit in `validate` (the first seconds, once at t = 45 s), `authority`, `sync_apply`
and those WAL appends; not attributed below the phase, below every target, and recorded with
the residual maxima of item 8 (open, Phase 17). Single-row commit latency is unchanged (p99
470–793 µs against 511–754 µs before 2b), as expected: the maxima were too rare to move it.

## Item 8: LSM measurements

All runs use `LsmConfig::standard()` (every run printed `lsm config: LsmConfig { memory_budget:
268435456, block_bytes: 4096, bloom_bits_per_key: 10, run_target_bytes: 8388608,
level_base_bytes: 33554432, level_ratio: 10, l0_trigger: 4, l0_stop: 12, max_frozen: 2, …,
checkpoint_wal_bytes: 67108864, … }`; the 4× run changes only `memory_budget`), release builds,
the same machine, one run at a time, 15:38–16:37 UTC. Binaries: `12917b5` (latency, reads, 4×
run, oversized reopen), `82769b9` (help tail, saturated runs; their code is unchanged in
`12917b5`), and `a8f29d2` (the compaction breakdown, which only adds counters; built from the tree before that commit was made, identical code).

### Targets

| Exit criterion | Target | Result (3 runs unless stated) | Verdict |
| --- | --- | --- | --- |
| 5: 4× memory, data | ≥ 256 MiB live encoded rows on `StdVfs`, budget 64 MiB | `live_bytes` (the authority's live encoded row bytes, the spec's measure) 268.7 MB = 256.2 MiB loaded (1 186 000 rows; the target is 268.4 MB, so a 0.1 % margin), 274.6–274.9 MB after the workload; on disk after the load (review re-run): 341.9 MB of runs (both trees, all named) and 11.5 MB of WAL | **Met** |
| 5: heap | ≤ budget + 64 MiB = 128 MiB at every 1-s sample | max 67.7–67.8 MiB in the workload, 30.7–33.1 MiB in the load, 39.3–39.4 MiB in the verification; 0 of 324–326 samples above | **Met** |
| 5: reopen heap | same bound during the replay | peak 22.6–24.9 MiB (sampled every 10 ms; 27 MB of WAL replayed in 103–112 ms) | **Met** |
| 5: metadata | run metadata ≤ budget / 4 = 16 MiB | max 6.40–6.51 MiB | **Met** |
| 5: reads | every read returns the expected row | 2.84–2.88 M reads during the workload (107–110 M rows in ranges), then every key (1.317 M) after the reopen against the digest file; a full `RowId` scan counts the present keys exactly (1.212 M). Review re-run with every read digest-checked (finding M3, below): 2.60 M reads, 98.6 M range rows, all checked | **Met** |
| 8: lock holds | p99.9 ≤ 1 ms for every class but `Commit` | ≤ 64 µs (`Authority`), `Lsm` 2 µs | **Met** |
| 8: commit latency | single-row `commit()` p99 ≤ 5 ms | 648–679 µs (p50 33–37 µs, p99.9 915–950 µs) | **Met** |
| 8: `Commit` maxima | attributed, fixed if engine or `SimVfs` code | Phase 11's 15–38 ms: attributed and fixed (items 2a, 2b). LSM runs: 2.0 / 5.3 / 4.7 ms, attributed to phases (`validate`, `sync_apply`, once `wal_append`), root cause below a phase not attributed | **Met** for the Phase 11 maxima; residual open (below) |
| 8: segment size | recorded; LSM and reference compared at equal sizes | 4 MiB in every run of both storages (the bench's size, below the 16 MiB cap) | **Met** |
| 8: oversized reopen | reported with its replay heap peak | 128 MiB of 64 MiB segments (written with a 1 GiB budget) reopened with 64 MiB: peak 160.6 MB (first run; heap before the reopen not subtracted), 154.2 MB above the base (review re-run), above the 4× run's 128 MiB ceiling | Reported (no target) |
| 8: `section_io` | 0 | 0 in every LSM run | **Met** |
| 9: measurements | recorded | below | Done |
| P1 5: write amplification | L1 run: (WAL + checkpoints + manifest) / logical ≤ 10 × WAL / logical | LSM **43–45×** (101.8–105.3 against 2.34); reference 57.4× (134.3–134.8); without the harness's 10 s checkpoints (one 300-s run) 11.2× | **Missed** in item 8; **met with item 9 at the L1 workload's rate** (5.6–7.4× debt-inclusive over 600 s at four level-0 start points, [below](#item-9-write-amplification-with-checkpoints-p1-exit-criterion-5)); rate and size dependence open (Phase 17) |

### Latency run with LSM tables (exit criterion 8)

`rizzdb-experiment latency --seconds 60 --storage lsm|reference`, three runs each, interleaved;
the L1 workload as in Phases 10 and 11 (standard mode, `SimVfs`, 1 M rows, projection and
index attached). With LSM tables the run first settles the storage (no flush or compaction due)
so the load's work is not in the window; it made no difference here (identical counters).

| Figure | LSM | Reference |
| --- | --- | --- |
| Single-row `commit()` p50 / p99 / p99.9 | 33–37 µs / 648–679 µs / 915–950 µs | 31–33 µs / 669–692 µs / 877–1 395 µs |
| p99.9 hold: `Store` / `Authority` / `Lsm` / `Registry` / `Subscription` / `Projection` / `Index` | 16 / 32 / 2 / 16 / 16 / 1 / 1 µs | 16–32 / 256 / — / 16 / 4–8 / 1 / 1 µs |
| `Commit` hold p50 / p99 / p99.9 / max | 32 / 512 / 1 024 µs / 2.0, 5.3, 4.7 ms | 32 / 512 / 512–1 024 µs / 15.8, 5.8, 17.4 ms |
| Longest hold's largest part (three longest per run) | `sync_apply` 2.0–2.7 ms, `validate` 4.4–5.3 ms (t = 2–5 s and t = 58 s), `wal_append` 3.3 ms once | `validate` 17.3 ms (t = 1 s), `sync_apply` 13.1 ms, `wal_append` 5.6 ms, `authority` 4.8 ms |
| Point read (readers) p50 / p95 | 40 µs / 124 µs | 3.2 µs / 5.3 µs |
| Index facet count p50 / p95 | 171 µs / 2.4 ms | 155 µs / 2.4 ms |
| Forced-path `NotCovered` after attach | 0 | 0 |
| Checkpoint p50 / max | 9.6–10.5 ms / 31–35 ms | 72–79 ms / 86–97 ms |
| Flushes / compactions / memtable run merges | 5 / 11 / 15 | — |
| Stalls, help calls, `section_io` | 0, 0, 0 | — |
| Run shape at the end (row tree; key tree) | L1 4, L2 6 runs; L1 3, L2 1 | — |

**Residual `Commit` maxima (open, not attributed below the phase).** The longest holds of the
LSM runs (2.0–5.3 ms) and the reference runs (5.8–17.4 ms) sit in `validate` (in the first
seconds after the setup and once at t = 58 s), `sync_apply`, and once `wal_append`, with no
`SimVfs` hold longer than 0.3 ms in their windows. In the 300-s LSM run without explicit
checkpoints one hold of 43 ms had two slow phases at once (`validate` 7.7 ms, `wal_append`
35.5 ms) while the longest `SimVfs` hold of its window was 6.8 ms: a stall of the committing
thread, not of one pipeline step. Hypotheses: preemption on the VM (other single holds of
1–6 ms in `Store`, `Registry`, `Index` in the same runs) and the recent-change table's prune of
the setup's entries. None reaches a target (the commit section has none; commit p99 is met);
recorded as an open finding for Phase 17, decided by agent judgment (delegated 2026-11-02). (The
`SimVfs` figures of this section were measured before the review fix H1 and include the waits
for the mutex: they bound the holds from above, and a hold of a window is not necessarily
another thread's.)

### Write and read amplification (exit criterion 9, P1 exit criterion 5)

| Figure | LSM | Reference |
| --- | --- | --- |
| WAL / logical bytes | 2.34 | 2.34 |
| (WAL + component files + manifests) / logical, 10-s checkpoints | 101.8–105.3 | 134.3–134.8 |
| Same, no harness checkpoints (300 s; checkpoint task by WAL volume, age freezes) | 26.2 (one run) | — |
| Run bytes written per WAL byte, 10-s checkpoints / none | 44.0 / 10.2 | — |
| Flushed / compacted run bytes in 60 s | 6.8 MB / 246.6 MB | — |

**Where the run bytes come from** (one run each with the per-kind counters, `a8f29d2`):

| Run | Flushes (bytes) | Compactions: merge / trivial move / GC / push-down | Bytes written by compactions from L0 / from L1 |
| --- | --- | --- | --- |
| 60 s, 10-s checkpoints | 5 (6.8 MB) | 6 / 1 / 0 / 4 | 220.8 MB / 25.8 MB |
| 300 s, no harness checkpoints | 5 (24.0 MB) | 4 / 4 / 0 / 4 | 233.5 MB / 8.6 MB |

**Write amplification misses the P1 target** (L1 run: 43–45× the WAL-only figure against at
most 10×; P0 58× (Phase 7 results: 134 with 10-s full checkpoints against 2.32 WAL-only), the
reference authority today 57×). Cause, from the breakdown: 90–96 % of the
run bytes are level-0 compactions, each of which rewrites the whole overlapping L1 of its tree
(random keys overlap every L1 run; the row tree's L1 holds about its 32 MiB target):

1. **The harness's checkpoint every 10 s makes every flush small** (1.4 MB; a checkpoint is a
   flush, ADR-0014), so four flushes bring 5.5 MB into an L0 compaction that rewrites a
   32 MiB L1. Without those checkpoints (memtables flushed by size and the 60-s age rule,
   4.8 MB each) the same workload gives 10.2× run bytes per WAL byte and 11.2× in total.
2. **Tombstone push-downs of L0 key-tree runs** (spec "GC compaction": a run whose tombstones
   are ≥ a quarter of its entries and not at their base level is pushed down when no score is
   due). Every flushed key-tree run of this workload is a third tombstones (20 % inserts, 10 %
   deletes, updates do not touch the key tree), so it is pushed into L1 at once: an L0
   compaction of the key tree per flush instead of per four (4 push-downs among the 10 rewriting compactions of the 60-s run).

*Superseded by item 9 (below), which fixes both causes in this phase.* Item 8's decision was:
not fixed in this phase, **decided by agent judgment (delegated 2026-11-02)**: both causes are
specified compaction policy (ADR-0014 amendment 4's leveled parameters; the push-down rule
from spec reviews 13b-4 and 13b-2.9, with tests asserting it), so a change belongs in a spec
revision with its own review, not in a measurement item. Open finding for Phase 17, with
candidate remedies to measure there: no push-down out of L0 while the tree has write traffic
(the next L0 compaction drops the tombstones anyway), an L1 target sized to the L0 inflow
(RocksDB's dynamic level bytes), and checkpoints of LSM tables that do not force a flush of a
small memtable (raise `replay_from` only, keeping the WAL longer). The LSM figure is already
below the reference's 57×, and without forced checkpoints near the target.

### Reads: LSM against the reference authority (exit criterion 9)

`rizzdb-experiment lsm-reads --rows 1000000 --ops 20000 --seed 1|2|3`: the experiment table
loaded through commits of 1 000 rows, every tenth key deleted (absent keys inside the runs'
key ranges), checkpointed and settled (row tree: L1 3, L2 5–6 runs; key tree: L1 4, L2 0–1);
for each kind the engine is reopened (cold: empty cache, 128 MiB), the kind's operations run
once, then again (warm); single-threaded, `SimVfs`. Ranges of 10 000: 2 000 operations. Ranges
are over the table's `RowId`s or keys starting at a random present key. (The `RowId` range of
10 000 was one `scan_chunk` call of 10 000 chains when measured; since the review fix M1,
`Txn::scan_chunk` walks at most `work_batch` = 1 024 chains per call and the harness reads ten
chunks; not re-measured.) Three seeds; the
spread of every p50 is within ±8 % (the table shows seed 1, ranges in brackets where they
differ more).

| Read | Reference p50 / p99 | LSM cold p50 / p99 | LSM warm p50 / p99 | Blocks touched per read | Blocks read from the `Vfs` per read (cold / warm) |
| --- | --- | --- | --- | --- | --- |
| Point by key | 1.2 µs / 2.6–5.2 µs | 25.4–26.0 µs / 45–50 µs | 5.8–6.9 µs / 50–52 µs | 2.0 | 0.96–0.97 / 0.62–0.64 |
| Point by absent key | 0.58 µs / 1–4 µs | 0.13–0.17 µs / 0.3–0.8 µs | 0.13–0.17 µs / 0.4–0.7 µs | 0.01–0.10 | 0.01 / 0.00 |
| Point by `RowId` | 0.9 µs / 1.8–4.9 µs | 21.5 µs / 35–37 µs | 1.4–1.5 µs / 31–34 µs | 1.0 | 0.56–0.57 / 0.08–0.12 |
| `RowId` range of 100 | 4.6 µs / 9–10 µs | 35–37 µs / 100–103 µs | 17–18 µs / 112–116 µs | 3.4–3.5 | 1.0 / 0.7–0.8 |
| `RowId` range of 10 000 | 228–232 µs / 268–377 µs | 1.82–1.88 ms / 6.8–7.0 ms | 1.86–2.03 ms / 7.0–7.2 ms | 173–174 | 47–49 / 44–46 |
| Key range of 100 (90 rows) | 9.9 µs / 18–21 µs | 96–98 µs / 173–186 µs | 97–98 µs / 197–203 µs | 91.8 | 1.9 / 1.6 |

- **Bloom filter:** over the point reads by key (present and absent), 60 851–61 842 probes,
  19 882–20 853 negatives, 153–175 false positives: **false-positive rate 0.76–0.83 %**
  (expected about 0.8 % at 10 bits per key). Absent keys cost 0.13–0.17 µs (the key tree's
  filter answers), less than the reference's 0.58 µs.
- **Cache:** hit rate 91.8–92.1 % cold, 93.3–93.6 % warm over all kinds. Warm point reads still
  miss 0.6 blocks per read: the cold pass of point reads by key loads 0.96 blocks per read from
  the `Vfs` (about 19 000 block loads for 20 000 reads, so about that many distinct blocks of
  the key and row trees), and the warm pass missing 0.62 per read means those decoded blocks do
  not fit the 128 MiB cache together with the other kinds' blocks. (The first draft's "about
  40 000 distinct blocks, about 400 MB decoded" was an estimate from two blocks per read, not a
  measurement; review finding L3. The decoded bytes per block are not counted; a count of
  distinct blocks and decoded bytes would need a cache counter, not added.)
- **Read amplification:** a point read by key reads two blocks (key tree, then row tree), by
  `RowId` one; a key range reads one row-tree block per key (ADR-0014: a key-tree scan plus a
  lookup per row), so a key range of 100 costs about 92 block lookups; `RowId` ranges read
  blocks sequentially (3.4 per 100 rows, 174 per 10 000).
- **Cost:** a cache miss decodes the whole 4 KiB block into rows (about 20 µs: point by `RowId`
  cold against warm), so LSM point reads are 5–20× and ranges 8–10× slower than the
  reference authority's in-memory reads, as ADR-0014 expected for a store larger than memory.
  Decoding only the requested entry and prefix compression are Phase 17 candidates (the spec
  lists compression and prefix compression as measured-first, Phase 17).

### Saturated commits

`rizzdb-experiment latency --commit-rate 1000000 --seconds 10 --storage lsm|reference` (two
writers, each commit a point read plus one write; readers running), two runs each: LSM 18 330 /
18 388 commits/s, reference 40 764 / 42 345. The writers' point read dominates (40 µs p50 with
LSM against 3 µs, above). No stall in either LSM run. A Phase 17 item with the read cost above.

### Help path without an executor (amendment 12)

`rizzdb-experiment help-tail --commits 3000000 --seed 1|2|3`: single-row inserts into a fresh
LSM table, no executor, so stalled committers flush and (at `l0_stop` uninstalled runs)
checkpoint themselves.

| Figure | Seed 1 | Seed 2 | Seed 3 |
| --- | --- | --- | --- |
| All commits p50 / p99 / p99.9 / max | 2.5 / 10.9 / 35.5 µs / 269 ms | 2.5 / 9.9 / 31.7 µs / 280 ms | 2.7 / 11.7 / 36.2 µs / 292 ms |
| Commits that helped (one flush of a 16 MiB memtable, 9.3 MB run): count, p50 / max | 31, 133 / 159 ms | 31, 134 / 158 ms | 31, 143 / 171 ms |
| Commits whose help ran a checkpoint: count, time | 1, 269 ms | 1, 280 ms | 1, 292 ms |
| Stalls, total help time, run time | 32, 4.43 s, 97.1 s | 32, 4.50 s, 94.8 s | 32, 4.66 s, 97.8 s |

The helper checkpoint (amendment 12) costs about twice a plain help (it flushes and installs
the table's first entry naming 12 uninstalled runs). One commit in 97 000 helps; the tail is
one memtable flush. This workload inserts increasing keys, so the four compactions were
trivial moves: a help call that merges L0 into L1 (at `l0_stop` 12 runs with overlapping keys)
did not occur and is not measured here (open, Phase 17).

### The 4× run (exit criterion 5)

`rizzdb-memory larger-than-memory --dir <empty dir> --budget-mib 64 --seconds 300 --seed
1|2|3` (`StdVfs` on the overlay root file system, thread executor): table `big(k, ver, pad)`
with 150–249-byte pads, 1 186 000 rows loaded in commits of 1 000 rows (12–13 s), then 300 s
of two writers paced at 2 000 commits/s in total (67 % updates, 19 % inserts, 14 % deletes;
600 000 commits) and two readers (point by key, by `RowId`, key ranges of 100, `RowId` chunks
of 100; 2.84–2.88 M reads, 107.7–109.7 M rows checked in ranges), each checked against a digest
file outside the database (16 bytes per key: version, deleted, previously deleted, check
value); then the engine is dropped without a final checkpoint, reopened (replaying the WAL
tail) and every key is verified.

| Figure | Seed 1 | Seed 2 | Seed 3 |
| --- | --- | --- | --- |
| Live heap max: load / workload / reopen / verification (MiB) | 30.7 / 67.8 / 24.9 / 39.4 | 32.0 / 67.7 / 24.0 / 39.4 | 33.1 / 67.7 / 22.6 / 39.3 |
| Samples above 128 MiB | 0 of 326 | 0 of 324 | 0 of 324 |
| Run metadata max (MiB) | 6.45 | 6.51 | 6.40 |
| Commit p50 / p99 / p99.9 / max (`StdVfs`, `fsync` per commit) | 233 µs / 629 µs / 7.7 ms / 81 ms | 247 µs / 595 µs / 7.6 ms / 87 ms | 240 µs / 563 µs / 7.5 ms / 85 ms |
| Cache hit rate, Bloom false-positive rate | 77.6 %, 0.82 % | 77.6 %, 0.82 % | 77.7 %, 0.82 % |
| Runs at the end (row tree L0/L1/L2; key tree L1/L2) | 2/4/42; 4/19 | 2/3/41; 4/19 | 2/4/38; 4/19 |
| Run bytes named by the `Version` / all `.run` files in the directory | 388 / 823 MB | 388 / 874 MB | 381 / 857 MB |
| Reopen: WAL replayed, time | 27.4 MB, 112 ms | 27.3 MB, 103 ms | 27.3 MB, 110 ms |
| Verification: keys, present rows = full scan rows, time | 1 318 184, 1 213 456, 5.0 s | 1 317 762, 1 212 578, 5.0 s | 1 316 829, 1 212 152, 5.0 s |

**Review re-run (finding M3).** The code review of items 2a, 2b and 8 found that key ranges,
`RowId` chunks and point reads by `RowId` of an absent key were not checked against the
digest, and that an absent key was accepted whenever the version had changed. Since `4a136c0`
a key range reads the digest states of its 100 keys before the snapshot and after the read and
checks every key (present rows within their version bounds, absent keys only where an absent
state is visible: absent before or after, deleted just before the first state, or an unknown
state between them); a `RowId` chunk is read twice (the first read names its keys, whose
states are read before the second snapshot; strictly increasing `RowId`s, version bounds); an
absent key read by `RowId` is checked like a point read. One run (seed 1, release `4a136c0`,
2026-11-03 21:05–21:10 UTC, standard configuration as above): **every read checked, no
mismatch** — 2.60 M reads (1.04 M by key, 0.52 M by `RowId`, 0.52 M key ranges, 0.52 M chunks;
fewer than before because a chunk is now read twice), 98.6 M rows in ranges; heap max 30.7 /
67.7 / 26.0 / 39.3 MiB (load / workload / reopen / verification), 0 of 326 samples above
128 MiB, run metadata max 6.43 MiB, commit p50 / p99 / p99.9 / max 273 µs / 976 µs / 7.9 ms /
123 ms, cache hit rate 79.6 %, Bloom false-positive rate 0.82 %, no stall; reopen 27.4 MB of WAL
in 102 ms; verification 1 318 246 keys, 1 213 550 present = full scan rows, 5.0 s. On disk
after the load: 341.9 MB of runs (all named by the `Version`) and 11.5 MB of WAL for 268.7 MB of
`live_bytes`.

Write stalls: none. **Space:** the directory holds 2.1–2.3× the bytes the current `Version`
names: compaction inputs are retired when their last root drops but deleted only by the next
checkpoint's cleanup (the checkpoint task runs every 64 MiB of WAL). Not a criterion; recorded
for Phase 17 (cleanup after compaction installs).

**Oversized segments** (`rizzdb-memory oversized-reopen --dir <dir> --written-budget-mib 1024
--budget-mib 64 --wal-mib 128`): an LSM database written under a 1 GiB budget (segment cap
64 MiB), 827 000 rows, no checkpoint after the table's creation; reopened with a 64 MiB budget
(cap 4 MiB for new segments): 134 MB of WAL replayed in 483 ms, **replay heap peak 160.6 MB**,
above the 128 MiB the 4× criterion allows at that budget. That figure is the live heap's peak
without subtracting the heap before the reopen, which the 4× run's samples subtract (review
finding L3); the report now carries both and the reopen's own peak: re-run (release `4a136c0`):
base 1.6 kB (the written engine is dropped before the reopen), **peak above the base 154.2 MB
(147.0 MiB)**, 134 MB replayed in 476 ms. Recovery reads one segment at a time
(13a), so a segment written before a smaller cap applied costs its whole size during replay;
the cap protects only databases whose segments were written under it. Reported as the spec
asks; streaming frames out of a segment is the fix if it matters (Phase 17).

## Item 9: write amplification with checkpoints (P1 exit criterion 5)

Spec "Write amplification with checkpoints (work item 9)": checkpoints keep small LSM memtables
in the WAL (rule A: frozen only for entry-less tables, before the storage starts, with
uninstalled runs, or once the table holds back `checkpoint_wal_bytes / 2` of WAL), and no
level-0 push-down while the table has write traffic unless it is a trivial move (rule B).
Decided by agent judgment (delegated 2026-11-02).

**Runs** (2026-11-03, 19:20–20:27 UTC, same machine and conditions as item 8, sequential, from
copies of the release binaries): `rizzdb-experiment latency --seconds 600|60 --storage lsm`
(`LsmConfig::standard()`, every run printed the same `lsm config` as item 8; the L1 workload,
`SimVfs`, 1 M rows, about 980 commits/s, 4 MiB segments, the harness's checkpoint every 10 s).
After binary `4d4da8b`; before binary `7879348` (item 8's code). The **debt-inclusive** figure
adds the bytes written after the window by a flushing checkpoint, a level-0 drain of both trees
and a settle (an upper bound of the owed work; spec "Measurement").

| Run | (WAL + files + manifests) / logical | × WAL-only | Debt-inclusive | × WAL-only | Run bytes / WAL byte | Flushes / compactions (merge, trivial, GC, push-down) | Compaction bytes from L0 / L1 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **after, 600 s, run 1** | 14.82 | 6.34× | 17.37 | **7.43×** | 5.34 | 10 / 10, 2, 0, 0 | 221.2 MB / 34.5 MB |
| **after, 600 s, run 2** | 13.40 | 5.73× | 15.95 | **6.82×** | 4.73 | 10 / 6, 6, 0, 0 | 221.1 MB / 0 |
| **after, 600 s, run 3** | 14.12 | 6.04× | 16.67 | **7.13×** | 5.03 | 10 / 8, 4, 0, 0 | 221.2 MB / 17.2 MB |
| before (item 8 binary), 600 s | 93.54 | 40.0× | — | — | 39.0 | 59 / 21, 2, 0, 58 | 2 106.4 MB / 54.6 MB |
| after, 60 s, runs 1–3 | 41.26–41.44 | 17.6–17.7× | 63.4–63.7 | 27.1× | 16.6–16.7 | 1 / 2, 4, 0, 0 | 89.0 MB / 0 |
| before (item 8), 60 s | 101.8–105.3 | 43–45× | — | — | 44.0 | 5 / 6, 1, 0, 4 | 220.8 MB / 25.8 MB |
| after, 600 s, 2 M rows (no target) | 18.08 | 7.73× | 20.40 | 8.72× | 6.72 | 10 / 12, 3, 0, 0 | 241.9 MB / 92.8 MB |
| after, 600 s, 100 commits/s (no target) | 85.42 | 36.5× | 108.0 | 46.1× | 35.5 | 10 / 5, 4, 0, 1 | 197.1 MB / 0 |

WAL / logical bytes is 2.34 in every run, so the target is 23.4 (10×).

**Re-measured after the code review of item 9** (findings M1–M3; release `7113fd6`, which
includes the per-tree traffic flag of M1 and the repeated level-0 drain of M2; 2026-11-03
21:32–22:03 UTC, same machine, one run at a time, load average 2.1–4.6 before each run, a
read-only review agent idle). The three runs above all started their window with three
level-0 runs per tree (the setup's settle leaves them; M3), so they measured one point of the
level-0 cycle. `--l0-phase K` adds K flushing rounds of a mixed batch before the window:

| Run (600 s, `--l0-phase K`) | Level 0 at the start (rows, keys) | (WAL + files + manifests) / logical | × WAL-only | Debt-inclusive | × WAL-only | Run bytes / WAL byte | Flushes / compactions (merge, trivial, GC, push-down) | Compaction bytes from L0 / L1 | Single-row `commit()` p50 / p99 / p99.9 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| K = 1 | 0, 0 | 10.71 | 4.58× | 12.97 | **5.55×** | 3.58 | 10 / 4, 2, 0, 1 | 158.7 MB / 0 | 39 / 239 / 731 µs |
| K = 2 | 1, 1 | 10.87 | 4.65× | 13.18 | **5.64×** | 3.65 | 10 / 5, 1, 0, 1 | 154.0 MB / 8.6 MB | 37 / 232 / 723 µs |
| K = 3 | 2, 2 | 11.75 | 5.03× | 13.35 | **5.71×** | 3.31 | 10 / 5, 0, 0, 0 | 127.5 MB / 16.1 MB | 33 / 190 / 585 µs |

With K = 0 (the three runs above, item 9's binary) the window holds three level-0 compactions
per tree (after the first, fifth and ninth flush), with K = 1–3 two, so K = 0 is the costly
phase: across the four start points the debt-inclusive figure is 5.6–7.4× (target 10×). The two
push-downs at K = 1, 2 are key-tree push-downs under update-only traffic, which M1's per-tree
flag allows (the key tree gets no flush from updates). **The debt-inclusive figure is not
strictly an upper bound** (M3): it drains level 0 and settles every due score, but the
amortized cost of deeper merges (L1 → L2 and below) that the window's bytes will cause once
those scores reach 1 is not charged (for scale: compactions out of L1 wrote 0–34.5 MB per
600 s at 1 M rows and 92.8 MB at 2 M rows in the windows above, against 127–221 MB out of L0).

**P1 exit criterion 5 (decided by agent judgment (delegated 2026-11-02); flagged for the P1
joint review):** met at the L1 workload's rate (1 M rows, about 980 commits/s: 5.6–7.4×
debt-inclusive over 600 s at four level-0 start points); the rate dependence (100 commits/s:
36.5×, 46.1× debt-inclusive) and the size dependence (7.1× at 1 M rows → 8.7× at 2 M rows,
debt-inclusive) stay open for Phase 17.

- **Exit criterion 11 is met:** the debt-inclusive figure over 600 s is 6.8–7.4× the WAL-only
  figure (target 10×; 5.6–5.7× at the three other level-0 start points re-measured after the
  review, above), against 40.0× for the item 8 binary over the same window. The run bytes
  per WAL byte fall from 39.0 to 4.7–5.3: 10 flushes of about 4.7 MB (the 60-s age rule; the
  10-s checkpoints flush nothing, checkpoint p50 0.26–0.30 ms against 10.3 ms), level-0 merges
  every four flushes per tree (about 221 MB in 600 s), no push-down (58 before).
- **The 60-s command misses 10× (17.6×), and says little:** every 60-s window starts after the
  setup's settle with three level-0 runs per tree, so its single age flush completes four and
  both trees' level-0 compactions (89 MB, one L1 rewrite per tree) land in one minute of writes.
  The windows are identical across runs. Its debt-inclusive figure (27×) charges a whole
  level-0 drain to one minute. Recorded for the P1 joint review: the criterion is judged over
  600 s (spec, exit criterion 11).
- **Database size:** at 2 M rows (L1 and L2 larger, the row tree's L2 at 19 runs) the same
  workload gives 8.7× debt-inclusive, below the target, with more L1 → L2 bytes.
- **Write rate (known limitation, open for Phase 17):** at 100 commits/s the 60-s flushes are a
  tenth of the size and each level-0 compaction still rewrites the L1 of its tree: 36.5×
  (46.1× debt-inclusive). In bytes per second this is small (197 MB of compactions in 600 s), but
  the ratio follows the L1 size, not the change, at low rates (spec "Known limitation"). No
  before figure was measured at this rate.
- **Latency regression check** (the 60-s runs, against item 8): single-row `commit()` p50 / p99 /
  p99.9 30–36 µs / 414–663 µs / 718–920 µs (item 8: 33–37 / 648–679 / 915–950 µs); p99.9 holds
  `Store` 16, `Authority` 32, `Lsm` 2, `Registry` 8–16, `Subscription` 16 µs (unchanged); `Commit`
  max 3.6–6.1 ms (item 8: 2.0–5.3 ms; the residual open finding); stalls, help calls and
  `section_io` 0. The 600-s runs: commit p99 196–220 µs, p99.9 657–746 µs, `Commit` max 12.9–29.4
  ms (one hold per run, also 12.5 ms in the before binary's 600-s run: the residual maxima, not
  attributed here).
- **Help tail** (`help-tail --commits 3000000 --seed 1`, one run): all commits p50 / p99 / p99.9
  2.8 / 12.6 / 39.4 µs, max 305 ms (item 8 seed 1: 2.5 / 10.9 / 35.5 µs, 269 ms); 31 commits
  helped, p50 145 ms, max 154 ms (133 / 159 ms); one helper checkpoint, 305 ms (269 ms); 100.6 s
  (97.1 s). Within about 10 % of item 8; the helper checkpoint of an entry-less table still
  freezes and flushes (rule A's first case).
- **Crash loop** (`rizzdb-experiment crash --storage lsm --iterations 20 --seed 1..10`, release
  `4d4da8b`): 20/20 recoveries in every seed, every content check equal; 630–1 237 commits,
  1–5 checkpoints and 15–20 re-persists per seed, 478–919 installs and 493–937 LSM components
  checked, 504–965 flushes and 85–171 compactions; all recoveries at `A` (as in item 7: the
  `A + 1` path is rare at this scale; the CI test pins a seed that reaches it).

