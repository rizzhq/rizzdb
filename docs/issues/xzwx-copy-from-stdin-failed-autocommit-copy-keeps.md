---
id: ISS-xzwx
title: "COPY FROM STDIN: failed autocommit COPY keeps committed batches and an unterminated row buffers without bound"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
---

# ISS-xzwx — COPY FROM STDIN: failed autocommit COPY keeps committed batches and an unterminated row buffers without bound

## Goal

Findings 4 and 13 (part 2) of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Two confirmed defects in `crates/rizzdb-server/src/copy.rs` plus write-path constraint parity:

- **Atomicity:** an autocommit `COPY b FROM STDIN` of 12,000 good rows followed by a malformed
  row — or aborted by the client with `CopyFail` — returns an error, yet `SELECT count(*) FROM b`
  shows 10,000 rows. The direct path uses `BulkLoadMode::BestEffort`, which falls back to
  `bulk_load_batched` (commit every 5,000 rows) when another session is writing. PostgreSQL leaves
  0 rows.
- **Memory bound:** CopyData without a row terminator is buffered outside `QueryMemoryPool` and
  outside the statement timeout: with `--query-memory-limit-mb 64`, sending 768 MiB of one
  unterminated row grew server RSS from 10 MiB to 787 MiB.
- **Write-path constraint parity (Finding 13):** `Database::insert_rows` and `bulk_load` skip
  `CHECK` and `FOREIGN KEY` checks enforced on SQL paths; unify constraint validation across write
  paths.

When this closes, a failed or aborted `COPY` leaves no rows in any mode, a single COPY row or
buffered tail is capped and charged to the query memory limit, and `CHECK`/`FOREIGN KEY`
constraints are enforced consistently across `COPY`, `insert_rows`, and `bulk_load`. Reproducer:
`docs/reviews/2026-12-12-claude/server_liveness.py copy-partial` / `copy-mem`.
