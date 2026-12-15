---
id: ISS-d87v
title: "Chunked WAL transactions with write-set spill"
status: planned
priority: P1
milestone: MS-0039
depends: []
created: 2026-12-15
---

# ISS-d87v — Chunked WAL transactions with write-set spill

## Goal

Implement the multi-record transaction ADR: a transaction larger than one WAL record writes chunks and a final commit record, and its write set spills to a private file above a memory threshold. A 10M-row `UPDATE` and an equally large `INSERT ... SELECT` commit, survive a crash at every operation, and stay within the memory budget.
