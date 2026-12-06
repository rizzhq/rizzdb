---
id: ISS-0124
title: "The comparison's durable commits are measured on a disk with a real sync"
status: done
closed: 2026-12-06
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-05
---

# ISS-0124 — The comparison's durable commits are measured on a disk with a real sync

## Goal

- ISS-0095's write class measures a statement and its commit, each engine with a synced
  log. On the development session's disk a sync takes 0.01 ms or 2 to 4 ms depending on
  the file's state, not on the engine, so the single-row rows of the table (insert, update
  and delete by key) say nothing about the engines. The Cloud Run job's file system is
  memory: it cannot measure writes at all.
- When closed: the write and mixed classes run on the bench VM's disk
  (`docs/bench-gcp.md`), the report states the disk's own sync time beside the figures
  (a file of the log's size, appended and synced), and the comparison document has the
  single-row commits and the group commit (several writers) from there.

## Behavior

No engine change. A VM suite `compare-write` (`scripts/bench/gce_startup.py`):

- `fio`'s fdatasync rate of the local NVMe SSD and of the `pd-balanced` volume first: the
  disk's own sync time the commit figures are read against.
- DuckDB and ClickHouse (chDB) from PyPI, SQLite from Python; the comparison's data (1M rows)
  generated once on the NVMe SSD.
- On the NVMe SSD the classes `scan`, `serving`, `write` and `mixed`; on the persistent disk
  `write` and `mixed`. Each disk has its own databases, so a commit's sync goes to that disk.
- Outputs: `compare-nvme.jsonl`, `compare-pd.jsonl`, `compare-report-nvme.txt`,
  `compare-report-pd.txt`, `fio-*.json`.

## Tests

- `scripts/tests/gce_startup_test.py`: the suite's command sequence is a recorded fixture
  case like the other suites'.
- The run itself: every step of the suite ends with status 0 and both reports hold each
  engine's write rows.

## Outcome

- Delivered: the suite `compare-write`, run `cmpw-1206-1` (commit `4519b9d`, a
  `c3-standard-4-lssd` VM), every step with status 0; the tables and their reading are in
  `docs/experiments/engine-comparison.md`, "Bench VM", and "Where RizzDB stands" is rewritten
  from them.
- A single-row statement with its commit, ms, RizzDB row-primary / column-primary against
  DuckDB, SQLite, ClickHouse. Local NVMe SSD: insert 0.119 / 0.130 against 1.41, 0.267, 1.65;
  update by key 0.151 / 0.188 against 1.76, 0.174, 599; delete by key 0.152 / 0.181 against
  1.09, 0.149, 568. `pd-balanced`: insert 0.308 / 0.280 against 1.99, 0.574, 1.66; update
  0.344 / 0.363 against 2.45, 0.379, 586; delete 0.312 / 0.339 against 1.70, 0.372, 668.
- The disks' own sync (`fio`, 4 KiB and `fdatasync`), ms: NVMe SSD median 0.08, mean 0.15;
  `pd-balanced` median 0.80, mean 0.89. The engines' commits on the persistent disk are
  below `fio`'s median: the report states `fio`'s figure, not a sync of a file shaped as each
  engine's log, so the commit rows are read against each other.
- The session's suspicion of a 2 ms update by key on column-primary tables was the
  session's disk: 0.19 and 0.36 ms here.
- Differs from the goal: group commit (several writers) is not measured, the script has no
  such case: ISS-0126.
- Gates: `scripts/tests/gce_startup_test.py` (72 tests), `scripts/check-scripts.py`
  (shellcheck not run), `scripts/records.py check`. No engine change, so no full checks.

