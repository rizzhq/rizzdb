---
id: ISS-ky3t
title: "FTS and JSON index builds lose concurrent commits; FTS reads ignore the snapshot and swallow read errors"
status: planned
priority: P0
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-ky3t — FTS and JSON index builds lose concurrent commits; FTS reads ignore the snapshot and swallow read errors

## Goal

Full-text and JSON bitmap indexes diverge from their tables ([the review](../reviews/2026-12-09-fable.md), findings B1, B3, B5).

- **B1, reproduced:** `CREATE FULLTEXT INDEX` commits the index at T0, builds from T0 and
  registers afterwards, with no catch-up: 7,280 of 8,058 rows inserted during a 5.8 s build are
  never found by `fts_match`, also after checkpoint, close and reopen. The JSON bitmap index
  build has the same shape (from the code).
- **B3, reproduced:** FTS reads use the latest committed index state, not the reader's
  snapshot or its own writes; the `bm25()` top-K path returns fewer than `LIMIT` rows.
- **B5, from the code:** a sidecar file ahead of the recovered state is loaded
  (`persisted_ts >= visible_ts`); read and CRC errors become "no postings"; the index lock
  couples searches and persistence to the global commit section.

When this closes: an index built while writers run contains every committed row at its
publication; FTS and JSON-index reads equal a scan of the reader's snapshot, own writes
included; a sidecar ahead of the recovered state is rebuilt; a read error is an error. The
model and the crash loop generate these operations.
