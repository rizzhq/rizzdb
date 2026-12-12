---
id: ISS-f3ny
title: "Preserve implicit transaction atomicity for pgwire Simple Query batches and Extended Query pipelines"
status: planned
priority: P0
milestone: MS-0027
depends: []
created: 2026-12-12
---

# ISS-f3ny — Preserve implicit transaction atomicity for pgwire Simple Query batches and Extended Query pipelines

## Goal

A client can observe a durable partial write after receiving an error for an implicit
transaction. On both layouts a single Simple Query containing two inserts of the same
primary key leaves the first row visible to a second connection after 23505. Sending the
two statements in one psycopg pipeline without an intervening Sync gives the same result.
PostgreSQL 16.2 retains neither row. See [Astra's evidence](../reviews/2026-12-12-astra.md)
and [probe](../reviews/2026-12-12-astra/probe.py).

Make an implicit group of ordinary DML atomic until the end of one Simple Query message
or Extended Query Sync boundary. Preserve explicit transaction control and the successful
commit of an earlier group separated by Sync. Define safe behavior for statements that
cannot join an implicit group before accepting partial writes.

## Tests

- Assert the SQLSTATE, ReadyForQuery state and rows visible from an independent connection
  after success, constraint failure, parse/bind failure, cancellation and disconnect.
- Exercise row and column tables, both protocols, Flush versus Sync, explicit transaction
  control, read-your-writes, repeated use of the same connection and restart. Include the
  split-Sync control and the explicit rollback control from the probe.
