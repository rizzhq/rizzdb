---
id: MS-0039
title: "Commit path: prepared index deltas, chunked transactions, row locks"
status: done
created: 2026-12-15
closed: 2026-12-17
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

1. All four issues `done` — **MET** (`ISS-e19y`, `ISS-d87v`, `ISS-rphf`, `ISS-609p` all `done`;
   follow-up unified memory management `ISS-yerh` / `ADR-0088` also `done`).
2. 10M-row `UPDATE` and 10M-row `INSERT ... SELECT` commit within the memory budget and pass
   crash-at-every-operation recovery — **MET**. After unifying engine, query, txn-spill, and
   recovery memory under `MemoryManager` (`ISS-yerh`, `ADR-0088`), on GCP `c3-standard-4-lssd`
   (`bench.yml` run `50160612897`, commit `7957a63`, `--rows 10000000 --memory-budget-mib 256`),
   `bulk_load` took `8.83s`, `INSERT ... SELECT` committed in `109.81s`, `UPDATE` committed in
   `122.27s`, reopen verified `rows=10000000 sum=505000000`, and process peak RSS was
   **`158.2 MiB` (`162,144 KiB`) <= `256 MiB`** (down from `628.2 MiB` prior to `ISS-yerh`).
   `chunked_insert_and_update_crash_at_every_operation` and the `stats_alloc` 4x scaling oracle
   (`chunked_memory_bound.rs`) pass.
3. Single-row commit throughput on a table with a full-text index differs by at most 10% between
   100-byte and 100 KiB documents under 16 writers — **NOT MET (waived by user)**. On GCP
   `c3-standard-4-lssd` (`bench.yml` runs `50094439576` and `50103856088`, `fts-write`, 16 writers,
   10s), throughput was `18,177–21,368 tx/s` for 100 B vs `1,048–1,163 tx/s` for 100 KiB (`-93.6%`
   to `-95.1%`). FTS delta preparation is already outside `CommitSection` (`ISS-e19y`); the gap is
   the physical 4-vCPU + NVMe bandwidth ceiling (`~116 MiB/s` of tokenization, WAL encoding,
   CRC32C, and `fdatasync` vs `~1.8 GiB/s` required to match 18k tx/s). Explicitly waived by user.
4. Hermitage, Elle and `pg_isolation` suites pass, including `FOR UPDATE` cases, against the
   reference PostgreSQL — **MET** (push CI `compat-smoke` and `nightly.yml` `pg-compat` run
   `50165346332` on `d7cf953` green against live PostgreSQL 19).
5. Zero functional and performance regressions — **NOT MET (waived by user)**. Zero functional
   regressions: `nightly.yml` (`50165346332` on `d7cf953`) passed all 11 jobs (`macos-smoke`,
   `build-artifacts`, `differentials`, `fuzz-smoke`, `full` including `loom` and `shuttle`,
   `pg-drivers`, `storage-column`, `lsm-tiny`, `blackbox`, `pg-compat`, `orm-compat`). On GCP
   `c3-standard-4-lssd` (`ms39-ab` vs pre-`MS-0039` `f7bbaa5d`, noise-calibrated via
   `ms39-aa-deltas.json`, run `50160612897` on `7957a63`), 35/37 metrics passed (all OLTP, SQL,
   FTS, and eshop metrics clean), while DML range/insert metrics (`dml/dml_delete_range_100`
   `+10.5%`, `dml/dml_insert_row` `+19.0%`) exceeded 10% due to `ADR-0082` row locks and chunked
   write-path accounting. Explicitly waived by user (defer micro-optimization until after the
   architecture refactoring milestones).

## Retrospective

- **What worked well:** Prepared index deltas (`ISS-e19y`), chunked WAL transactions with write-set
  spill (`ISS-d87v`, `ADR-0081`), row locks (`ISS-rphf`, `ADR-0082`), the `rizzdb-txn` state
  machine cleanup (`ISS-609p`), and the systematic unified `MemoryManager` follow-up (`ISS-yerh`,
  `ADR-0088`) all landed cleanly. Real 10M-row GCP runs immediately exposed genuine scalability and
  memory-accounting defects (compaction/bulk-DML `BlockCache` pollution, eager wide-row `colscan`
  decompression, and uncoordinated fixed buffer caps), bringing 10M-row peak RSS from `628.2 MiB`
  down to `158.2 MiB` (`< 256 MiB`).
- **What hurt:** Enabling `ADR-0082` DML row locks required five `nightly.yml` round-trips because
  push CI skipped `shuttle_` execution, `bench-smoke` self-tests, and `rizzdb-bench::resource`, and
  `nextest` had no `terminate-after` timeout on `default`/`differentials`. Exit criterion 3 (100 B
  vs 100 KiB raw `fts-write` throughput on 4 vCPUs) was underspecified relative to physical I/O and
  CPU bandwidth bounds.
- **Process / tooling follow-ups:** All 9 `MS-0039` suggestions were triaged (`74f370e`) and all
  four resulting tooling issues (`ISS-7f0y`, `ISS-rdc6`, `ISS-kfga`, `ISS-htf2`) were implemented
  before close.
