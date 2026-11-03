# Phase 13 results (draft)

Measurements of Phase 13b ([spec](../specs/phase-13b-lsm-row-store.md)): item 2a (commit-section
anatomy, the Phase 11 `Commit` maxima), item 2b (`SimVfs` pages) and item 8 (LSM
measurements, exit criteria 5, 8 and 9). Draft: the phase is not closed; the joint review reads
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
every hold of the simulated file system's single mutex and keeps the longest (operation, file,
length). The latency run takes both every second and records its storage and WAL segment size.

**Overhead.** With lock statistics off the guard carries no anatomy (no clock read; one
branch per mark). With them on a commit reads the clock about 8 more times (23 ns per read on
this machine, measured: 0.2 µs per commit) plus a few relaxed atomic maxima. Saturated runs
(`latency --commit-rate 1000000 --seconds 10`, LSM tables, 1 M rows), four alternating pairs
each, base `aec5a86` against `2798e1d`: lock statistics off 18 819 (18 091–19 862) against
18 973 (18 335–19 660) commits/s; on 19 048 (18 644–19 674) against 19 390 (19 281–19 558).
No difference outside the run-to-run noise (±5 %).

**Runs** (binary of `2798e1d`): `nexdb-experiment latency --seconds 60 --storage reference
[--segment-size 1048576] [--representations 0]`, the Phase 10/11 configuration (`SimVfs`, 1 M
rows, two writers paced at 1 000 commits/s, checkpoint and projection compaction every 10 s, GC
every 100 ms), the reference authority as in Phase 11; standard mode with 4 MiB segments (the
bench's size) and with 1 MiB segments three times each, interleaved, and the control mode once
at each size. 14:54–15:03 UTC.

| Run | `Commit` hold max | Windows with a hold ≥ 1 ms | … whose largest part is `wal_append` | … with a `SimVfs` hold ≥ half of it | Single-row `commit()` p50 / p99 / p99.9 |
| --- | --- | --- | --- | --- | --- |
| standard, 4 MiB ×3 | 16.3 / 12.9 / 12.8 ms | 6 / 6 / 6 | 5 / 5 / 5 | 6 / 5 / 5 | 24–27 µs / 627–653 µs / 817–886 µs |
| standard, 1 MiB ×3 | 12.3 / 12.1 / 11.1 ms | 7 / 6 / 8 | 6 / 5 / 5 | 5 / 5 / 5 | 27–29 µs / 551–665 µs / 820–872 µs |
| control, 4 MiB | 18.0 ms | 9 | 6 | 6 | 9.1 µs / 509 µs / 752 µs |
| control, 1 MiB | 10.9 ms | 7 | 5 | 5 | 9.4 µs / 480 µs / 670 µs |

- **Every maximum is a transaction commit held in `wal_append`**, and the five longest holds of
  every run fall in the windows `t = 10, 20, 30, 40, 50 s`: the checkpoints (every 10 s; each
  writes a 65 MB `.tbl` full-state file). For example (first 4 MiB run): `t=10s Commit 16 259 µs
  [validate 1, wal_append 16 213, wal_sync 3, …]`, longest `SimVfs` hold in that window: `sync`
  of `00000000000000000003.tbl`, length 64 935 708, 16 631 µs.
- **Mechanism.** `SimVfs` serializes every operation of every file on one mutex and keeps each
  file in one `Vec<u8>` for its current and one for its durable content. The checkpoint's
  `sync` of its 65 MB file copied every unsynced byte into the durable `Vec` (and grew it by
  doubling) while holding that mutex: 9.5–16.6 ms in the windows where it was the longest
  hold. The commit's WAL append waited for the mutex for that time. In the other checkpoint
  windows the WAL append itself held the mutex for 9–18 ms at segment lengths of 0.3–3.6 MB,
  far from a doubling boundary of its own `Vec` (e.g. `append wal-…4642.log len 1 612 049,
  11 267 µs`); the cause inside the append is not visible to the measurement. Hypothesis: page
  faults of the WAL buffer stalled behind the checkpoint thread's allocation, copy and release
  of its 65–130 MB buffers (memory-map lock); it disappears with item 2b (below), which
  removes those buffers.
- **The hypothesis as stated is rejected**: the WAL segment's own reallocation is not the
  cause. With 1 MiB segments (a WAL `Vec` of at most 1 MiB) the maxima stay (10.9–12.3 ms
  against 12.8–18.0 ms) and stay in `wal_append` at the checkpoints. The control runs (no
  representations) show the same, so the synchronous representations are not involved.
- **What it is instead: `SimVfs` whole-file copies of the checkpoint files under its one
  mutex**, which the WAL append has to pass. That is `SimVfs` code, which exit criterion 8 says
  to fix, and the fix is item 2b's paging (no whole-file copies). Item 2b therefore ran
  (decided by agent judgment (delegated 2026-11-02): the spec's trigger "the maxima in the
  append or sync, and a 1 MiB run removes them" is met in its first half only; the second half
  fails because the copied file is the checkpoint, not the segment, and paging removes both).
- **Smaller parts.** Holds of about 1 ms in `validate` (once per run, in the first seconds: the
  recent-change table pruned after the setup's GC) and `authority` up to 0.6–3.4 ms (store and
  authority lock); none above 5 ms. Maintenance installs held the section at most 0.32–0.36 ms,
  checkpoint captures at most 9 µs.

## Item 2b: `SimVfs` in pages

`SimVfs` keeps file contents in 64 KiB pages (commit `07587dd`): full pages are shared (`Arc`)
between a file's current and durable content, the tail is owned; an append never moves earlier
bytes, a sync of an append-only file shares the new pages and copies only the tail's new bytes.
`tests/sim_pages.rs` measures every append and sync with a counting allocator: at most the
operation's own data plus three pages (an 8 MiB WAL in 200-byte frames synced each time; a
32 MiB file in 1 MiB blocks synced once: 0 bytes allocated by the sync beyond the page list).
On the previous `SimVfs` the test fails at an append that allocated 12.5 MiB.

**Re-run** (binary of `07587dd`; same commands; 15:10–15:16 UTC):

| Run | `Commit` hold max (largest part) | Windows ≥ 1 ms | … `wal_append` largest | Longest `SimVfs` hold of the run | Single-row `commit()` p50 / p99 / p99.9 |
| --- | --- | --- | --- | --- | --- |
| standard, 4 MiB ×3 | 7.2 (`authority`) / 2.1 (`authority`) / 1.5 ms (`authority`) | 2 / 3 / 3 | 0 / 0 / 0 | 0.48 / 0.41 / 0.43 ms (`.tbl` append, `sync_dir`) | 24–28 µs / 620–678 µs / 829–892 µs |
| standard, 1 MiB | 1.7 ms (`authority`) | 3 | 0 | 0.43 ms (`sync_dir`) | 26 µs / 663 µs / 890 µs |
| control, 4 MiB | 2.0 ms (`authority`) | 3 | 0 | 0.31 ms (`sync_dir`) | 10 µs / 546 µs / 697 µs |

**The Phase 11 maxima are attributed and removed:** no hold is longest in `wal_append` any
more, the checkpoint windows are no longer the longest, and the longest `SimVfs` hold of any
run is 0.48 ms (was 9.5–18 ms; `sync_dir` clones the directory map, `.tbl` appends copy one 1 MiB block). The remaining maxima (1.5–2.1 ms, one 7.2 ms in the last second
of a run) are the commit's authority apply waiting for the reference authority's lock
(`Authority` wait max 1.5–10.2 ms in the same runs: a GC prune or checkpoint chunk read holding
it, or preemption of its holder; not attributed further, below every target and in the
reference authority, which LSM tables do not use). Single-row commit latency is unchanged
(p99 620–678 µs against 551–665 µs before), as expected: the maxima were too rare to move it.

## Item 8: LSM measurements

(Pending.)
