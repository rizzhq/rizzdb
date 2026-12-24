# Phase 65 — Bounded Open Run Files and a Trimmed WAL Backup (ISS-0031)

- **Status:** Closed (2026-12-02; fast tier, `RIZZDB_LSM_TINY=1` fast tier)
- **Roadmap item:** ISS-0031 (the open-fd bound and the WAL trim; the catch-up bound, format and
  memory caps and the backpressure items are split into ISS-0039)
- **Goal:** One file descriptor per run meant a large database failed with `EMFILE` on the usual
  `ulimit -n` (the 50 M load needed a raised limit; decision log row 33(d)). An online backup
  exported each sealed WAL segment whole, preallocated zeros included.

## Behavior

- **Open run files** ([ADR-0043](../../adr/0043-bounded-open-run-files.md)): `rizzdb_lsm::RunFiles`
  keeps at most `LsmConfig::max_open_runs` run files open per engine (512; tiny 8), least
  recently used closed first; `LsmEnv::open_run` attaches every run handle to it
  (`RunHandle::with_files`). A read of a closed run reopens it by name and checks its length
  against the manifest (`StorageCorrupted` otherwise). A read keeps its file until it returns;
  a dropped handle forgets its file before the run is retired.
- **Counters:** `LsmStats::open_run_files`, `run_file_reopens`, `run_file_evictions`.
- **WAL trim:** `rizzdb_log::wal::frames_end` finds where a segment's frames end by their
  `len` fields (a zero `len` is the preallocated tail; a frame past the end of the file stops
  it; a segment without a current header is kept whole). `Engine::backup` exports each sealed
  segment up to there. Recovery reads the shorter file the same: zeros end the log as the end
  of the file does.

## Tests

- `files::tests::keeps_at_most_capacity_open_and_reopens_the_least_recently_used`,
  `files::tests::a_reopened_file_of_another_length_is_corrupt_and_forget_closes`.
- `open_run_files::reads_stay_correct_within_the_open_run_bound`: four tables, more than six
  times the bound of 3 in run files; scans and point reads equal before and after a reopen,
  `open_run_files ≤ 3`, reopens and evictions counted.
- `backup::backup_prepares_a_spare` (extended): with preallocated 8 KiB segments the exported
  segments end at their last frame, and the restore equals the source at `T`.
- The whole workspace with `RIZZDB_LSM_TINY=1` runs every LSM test with a bound of 8.

## Outcome

- An engine holds at most 512 run files open (plus reads in flight) at any data size; the
  50 M load no longer depends on `ulimit -n` for its runs.
- A backup of a database with preallocated segments copies only their frames.
- Split into ISS-0039: the index-attach catch-up bound, the manifest snapshot limit, bitmap
  value-code reclamation, the per-row-group byte bound, conflict-table / index-root / key-log
  accounting under `memory_budget`, streaming WAL replay, a slowdown stage before
  `WriteStalled`, a durable failure state for failed ordered-index builds, long-snapshot
  GC/dirty-set handling.
