---
id: MS-0039
title: "Commit path: prepared index deltas, chunked transactions, row locks"
status: planned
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
