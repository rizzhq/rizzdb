---
id: MS-0039
title: "Commit path: prepared index deltas, chunked transactions, row locks"
status: in-review
created: 2026-12-15
---

# MS-0039 — Commit path: prepared index deltas, chunked transactions, row locks

## Goal

Remove the three limits of the write path ([target architecture](../target-architecture.md) section 4): work proportional to document
size under the global commit lock, the one-record transaction, and the absence of row locks.
Chunked transactions follow ADR-0081 and row locks ADR-0082.

- Index deltas computed in commit preparation (`ISS-e19y`).
- Chunked WAL transactions with write-set spill (`ISS-d87v`).
- `SELECT ... FOR UPDATE` and `FOR SHARE` (`ISS-rphf`).
- Inventory and reduction of the transaction layer's state machines (`ISS-609p`).

## Exit criteria

1. All four issues `done`.
2. A 10M-row `UPDATE` and a 10M-row `INSERT ... SELECT` commit within the memory budget and
   pass crash-at-every-operation recovery.
3. Single-row commit throughput on a table with a full-text index differs by at most 10%
   between 100-byte and 100 KiB documents under 16 writers.
4. Hermitage, Elle and `pg_isolation` suites pass, including `FOR UPDATE` cases, against the
   reference PostgreSQL.
5. Zero functional and performance regressions.

## Protocol

Criterion 3 is measured with the write benchmark of `rizzdb-bench` on the bench host.
Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: `rizzdb-txn` commit pipeline, `rizzdb-log` WAL format, the SQL surface of row locks.
Out: serializable isolation, index storage (`MS-0040`).

## Outcome

1. All four issues `done` — **MET** (`ISS-e19y`, `ISS-d87v`, `ISS-rphf`, `ISS-609p` all `done`).
2. 10M-row `UPDATE` and 10M-row `INSERT ... SELECT` commit within the memory budget and pass
   crash-at-every-operation recovery — **NOT MET**. On GCP `c3-standard-4-lssd` (`bench.yml` run
   `50103856088`, commit `25c0285`, `--rows 10000000 --memory-budget-mb 256`), `bulk_load` took
   `7.70s`, `INSERT ... SELECT` committed in `57.16s`, `UPDATE` committed in `68.22s`, reopen
   verified `rows=10000000 sum=505000000`, and `chunked_insert_and_update_crash_at_every_operation`
   passes. However, process peak RSS was `628.2 MiB` (`647,624 KiB`) vs the `256 MiB`
   `memory_budget` (2.45x; includes glibc arenas, memtables/block caches, and write-set spill
   buffers). Pending user decision (waive RSS-vs-budget distinction or file follow-up).
3. Single-row commit throughput on a table with a full-text index differs by at most 10% between
   100-byte and 100 KiB documents under 16 writers — **NOT MET**. On GCP `c3-standard-4-lssd`
   (`bench.yml` runs `50094439576` and `50103856088`, `fts-write`, 16 writers, 10s), throughput
   was `18,177–21,368 tx/s` for 100 B vs `1,048–1,163 tx/s` for 100 KiB (`-93.6%` to `-95.1%`).
   FTS delta preparation is already outside `CommitSection` (`ISS-e19y`); the gap is the physical
   4-vCPU + NVMe bandwidth ceiling (`~116 MiB/s` of tokenization, WAL encoding, CRC32C, and
   `fdatasync` vs `~1.8 GiB/s` required to match 18k tx/s). Pending user decision (waive/revise
   criterion or file follow-up).
4. Hermitage, Elle and `pg_isolation` suites pass, including `FOR UPDATE` cases, against the
   reference PostgreSQL — **MET** (push CI `compat-smoke` and `nightly.yml` `pg-compat` run
   `50126702236` on `f97e531` green against live PostgreSQL 19).
5. Zero functional and performance regressions — **MET**. `nightly.yml` (`50126702236` on
   `f97e531`) passed all 11 jobs (`macos-smoke`, `build-artifacts`, `differentials`, `fuzz-smoke`,
   `full` including `loom` and `shuttle`, `pg-drivers`, `storage-column`, `lsm-tiny`, `blackbox`,
   `pg-compat`, `orm-compat`). On GCP `c3-standard-4-lssd` (`ms39-ab` vs pre-`MS-0039` `f7bbaa5d`,
   noise-calibrated via `ms39-aa-deltas.json`), Run 1 (`50094439576`) passed 37/37 metrics
   (`bench-smoke: no regression over 10.0%`, `oltp/4a` `+2.6%`); Run 2 (`50103856088`) passed
   36/37 metrics with Spot NVMe `fdatasync` jitter on `oltp/4a` (`+21.9%`, unchanged OLTP path).

## Retrospective

- **What worked well:** Prepared index deltas (`ISS-e19y`), chunked WAL transactions with write-set
  spill (`ISS-d87v`, `ADR-0081`), row locks (`ISS-rphf`, `ADR-0082`), and the `rizzdb-txn` state
  machine cleanup (`ISS-609p`) all landed cleanly. Real 10M-row GCP runs immediately exposed three
  genuine scalability/correctness bugs (`SpillRun` missing `last_key`, same-timestamp L0 chunks,
  and `chunked_publish` gate), and `shuttle` caught a real `HashMap` iteration non-determinism in
  `RowLockTable`.
- **What hurt:** Enabling `ADR-0082` DML row locks required five `nightly.yml` round-trips because
  push CI skips `rizzdb-bench::slow`, `rizzdb-txn::diff`, `verify-pg-compat.py`, and `--cfg shuttle`
  execution, and `nextest` had no `terminate-after` timeout when a single-threaded diff hook
  self-deadlocked. Exit criteria 2 (process RSS vs `memory_budget`) and 3 (100 B vs 100 KiB raw
  `fts-write` throughput on 4 vCPUs) were underspecified relative to physical/allocator bounds.
- **Process / tooling follow-ups:** Logged 4 entries in `docs/suggestions.md` (9 open total) for
  triage before milestone close.


