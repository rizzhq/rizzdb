---
id: ISS-0139
title: "O(terms) incremental FTS updates and deletes replacing full vocabulary scan"
status: planned
priority: P1
milestone: MS-0015
depends: []
created: 2026-12-07
---

# ISS-0139 — O(terms) incremental FTS updates and deletes replacing full vocabulary scan

## Goal

- In Probe A ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), updating 100
  documents on a 200k-doc / 33.6k-term FTS index takes `870 ms` (`8.70 ms/doc`) on RizzDB vs
  `1.35 ms/doc` on Tantivy (6.5×), `3.41 ms/doc` on PostgreSQL GIN, and `5.71 ms/doc` on SQLite
  FTS5.
- Root cause: `FtsIndex::remove_doc` (`crates/rizzdb-index/src/fts.rs:350`) calls `retain()` over
  every term in `postings` and `title_postings` — $O(|V|)$ per document update or delete, degrading
  linearly with vocabulary size.
- Reference: `refs/tantivy/src/indexer/delete_queue.rs`, `refs/meilisearch/crates/milli/src/update/`.
- When closed: document deletion/replacement uses either a live/tombstone roaring bitmap with
  background/checkpoint compaction or a compact forward index (`doc_id → term_ids`), making FTS
  updates $O(\text{terms in doc})$ (`<0.5 ms/doc` at 200k docs) while preserving exact `doc_count`,
  `avgdl`, and `total_hits`.
