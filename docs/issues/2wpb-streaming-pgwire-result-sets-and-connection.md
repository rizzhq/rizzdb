---
id: ISS-2wpb
title: "Streaming pgwire result sets and connection-pooler protocol compatibility"
status: planned
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
---

# ISS-2wpb — Streaming pgwire result sets and connection-pooler protocol compatibility

## Goal

Production cloud web services running multiple pods against a hosted `rizzdb-server` rely on
connection pools (`sqlx::PgPool`, `deadpool-postgres`, `psycopg_pool`, PgBouncer) and cannot
afford full in-memory result buffering on large analytical queries:

1. Stream `DataRow` frames in bounded batches over `pgwire` instead of materializing entire result
   sets in RAM before sending the first byte.
2. Handle common pooler and driver session-management statements cleanly (`SET`, `SHOW`,
   `RESET ALL`, `DISCARD ALL`, `DEALLOCATE [ALL]`, `LISTEN`/`UNLISTEN` clean errors) and verify
   E2E with `sqlx::PgPool` and `psycopg_pool`.
