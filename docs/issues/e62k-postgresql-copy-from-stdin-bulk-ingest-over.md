---
id: ISS-e62k
title: "PostgreSQL COPY FROM STDIN bulk ingest over pgwire"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-e62k — PostgreSQL COPY FROM STDIN bulk ingest over pgwire

## Goal

In the PostgreSQL + extensions benchmark (`ISS-pntd`, [pg-extensions-eval.md](../experiments/pg-extensions-eval.md)),
loading 400k rows over `pgwire` took `5.91 s` in RizzDB (500-row `INSERT` batches) vs.
`1.21–1.43 s` in PostgreSQL (`COPY ... FROM STDIN`).

Implement PostgreSQL v3 `CopyInResponse` / `CopyData` / `CopyDone` / `CopyFail` protocol support
in `rizzdb-server` for `COPY <table> [(cols)] FROM STDIN [WITH (FORMAT text|csv, ...)]`, wired
into RizzDB's direct-run `bulk_load` / batched ingest path and verified with `psycopg` v3 `copy()`
and `psql \copy`.
