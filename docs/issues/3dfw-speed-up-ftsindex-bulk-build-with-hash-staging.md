---
id: ISS-3dfw
title: "Speed up FtsIndex bulk build with hash staging and reusable tokenization scratch buffers"
status: planned
priority: P1
depends: []
created: 2026-12-08
---

# ISS-3dfw — Speed up FtsIndex bulk build with hash staging and reusable tokenization scratch buffers

## Goal

Profiling `CREATE FULLTEXT INDEX idx_products_fts ON products (sku, name, brand, color, tags, specs)` on 1,000,000 products shows it takes **55.4 s** on a 2-vCPU VM (2.3x slower than SQLite FTS5's 24.4 s on the same 1M corpus) and drives peak seed RSS to **812 MiB**:

1. `FtsIndex::insert_doc` (`crates/rizzdb-index/src/fts.rs`) inserts directly into two `BTreeMap<Box<str>, PostingSet>` maps (`postings` and `title_postings`). With 1M unique SKUs (plus compound parts), ~2M unique terms are inserted into both B-trees (~4M inserts + ~25M cache-missing B-tree lookups).
2. `tokenize()` allocates a fresh `Vec<String>` (~30 owned `String`s per doc = ~30M heap allocations), and `insert_doc` allocates two fresh `HashSet<&str>` per document (2M heap allocations).

When this issue closes:
- `crates/rizzdb-index/src/fts.rs` provides a zero-per-doc-allocation tokenization helper (`tokenize_with` / scratch reuse) and a bulk builder (`FtsBulkBuilder`) that stages postings in hash maps with reusable scratch buffers and materializes the sorted `FtsIndex` (and persisted v3 `.fts` file) in one pass at finish.
- `build_fts_from_table` (`crates/rizzdb-txn/src/fts.rs`) uses `FtsBulkBuilder` and reuses `title`/`body` scratch strings across rows.
- All existing FTS unit, persistence, typo-fallback, and differential tests pass with identical tokenization, BM25 ranking, and `.fts` v3 on-disk format, while `idx_products_fts` build time and peak RSS drop significantly.
