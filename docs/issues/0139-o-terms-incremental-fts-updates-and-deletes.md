---
id: ISS-0139
title: "O(terms) incremental FTS updates and deletes replacing full vocabulary scan"
status: done
priority: P1
milestone: MS-0015
depends: []
created: 2026-12-07
closed: 2026-12-09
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

## Behavior

- `FtsIndex` stores in-memory delta postings keyed by shared immutable `std::sync::Arc<str>`
  (`TermKey`), reusing the existing `Arc<str>` when a term is already present in the delta.
- A compact forward delta map (`delta_docs: HashMap<u32, (Box<[TermKey]>, u32)>`) tracks only
  documents currently present in the in-memory delta, storing title terms first followed by
  body-only terms with `title_count`. Persisted lazy disk segments (`open_reader` / post-persist)
  keep `delta_docs` empty (`0` bytes).
- `FtsIndex::remove_doc(doc_id)` never scans `postings` or `title_postings`:
  - Updates `doc_lengths[doc_id] = 0`, `doc_count`, and `total_doc_len` in $O(1)$.
  - Marks `doc_id` in `tombstones` in $O(1)$ when a disk base segment is present.
  - Removes `doc_id` only from the terms listed in `delta_docs.remove(&doc_id)` in
    $O(\text{terms in doc} \cdot \log |V_\Delta|)$.
- In `crates/rizzdb-txn/src/fts.rs`, `FtsStore::apply_commit` skips FTS re-indexing for
  `MutationOp::Patch { slots, .. }` when none of the patched columns belong to the fulltext index's
  indexed columns, avoiding unnecessary lock acquisition, tokenization, and tombstones on unrelated
  column updates (such as stock or price updates).

## Tests

- Unit tests in `crates/rizzdb-index/src/fts/tests.rs` covering:
  - Repeated updates, deletes, and re-inserts of the same `doc_id` on both pure in-memory and
    disk-backed (`open_reader`) indexes, verifying exact `doc_count`, `total_doc_len`, `matched`,
    `total_hits`, `top_docs`, and streaming checkpoint merge parity against a freshly built index.
  - Empty-text document insert/replace/delete and `FtsBulkBuilder::into_index()` incremental
    updates/deletes.
  - High-vocabulary update test (20k+ distinct terms) asserting sub-millisecond per-doc updates
    and exact posting cleanup (no orphaned empty terms in delta).
- Integration test in `crates/rizzdb/tests/suite/facade_and_server.rs` verifying that updating a
  non-indexed column (`UPDATE ... SET stock = ...`) preserves FTS results while updating an indexed
  text column immediately updates FTS search results.
- Release Probe A 200k-doc measurement verifying `fts_update_100_docs < 0.5 ms/doc`.

## Outcome

- Delivered as specified:
  - `crates/rizzdb-index/src/fts/mod.rs` & `crates/rizzdb-index/src/fts/bulk.rs`: switched in-memory
    delta maps to shared immutable `TermKey = std::sync::Arc<str>` (reusing existing keys on repeat
    terms) and added `delta_docs: HashMap<u32, (Box<[TermKey]>, u32)>`. `FtsIndex::remove_doc` now
    runs in $O(1)$ for disk-base docs (tombstone insert) and $O(\text{terms in doc} \cdot \log |V_\Delta|)$
    for delta docs with zero vocabulary-wide `retain()` scans.
  - `crates/rizzdb-txn/src/fts.rs`: `FtsStore::apply_commit` skips FTS lock acquisition and
    re-indexing for `MutationOp::Patch` when none of the patched `slots` belong to the FTS index's
    indexed columns.
  - `crates/rizzdb-bench/src/fts_probe.rs`: added reproducible plain-release `rizzdb-experiment
    fts-probe` Probe A 200k-doc FTS + Facets benchmark.
- **Measurement (plain release build, `testing: off`, 200,000 rows, 32,178 distinct terms, 100 SQL
  `UPDATE`s in one transaction):**
  - `fts_update_docs`: **`6.30 ms` total (`0.063 ms/doc`)**, down from `8.705 ms/doc` in Probe A
    (138× faster; well under the `<0.5 ms/doc` target).
- **Tests:** `incremental_updates_deletes_and_reinserts_match_fresh_rebuild` (`rizzdb-index`),
  `fts_patch_skips_unindexed_columns_and_updates_indexed_columns` (`rizzdb::suite`).
- **Gate:** Local checks (`rizzdb-index` FTS tests, `rizzdb::suite` FTS tests, `records check`; full
  workspace closeout & hosted CI run at `MS-0015` push).


