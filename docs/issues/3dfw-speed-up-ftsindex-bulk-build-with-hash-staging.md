---
id: ISS-3dfw
title: "Speed up FtsIndex bulk build with hash staging and reusable tokenization scratch buffers"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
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

## Outcome

- **Arena-backed `FtsBulkBuilder` and reusable tokenization scratch (`crates/rizzdb-index/src/fts.rs`):**
  - Extracted `stem_tail(buf, start)` and reusable `TokenizeScratch` buffers so bulk tokenization performs zero per-document `Vec<String>` or `HashSet` allocations, computing a SplitMix64-avalanched 32-bit hash (`hash_term32`) once per token and deduplicating via integer-first sorting (`(hash32, slice, !is_title)`).
  - Added compact 16-byte `BulkPostings` (`BothOne(u32)` / `BodyOne(u32)` / `General(Box<(PostingSet, Option<PostingSet>)>)`) with O(1) monotonic `RoaringBitmap::push` fast path (`PostingSet::insert_sorted`, falling back to `insert` for out-of-order doc IDs).
  - Added `BulkTermTable`, an open-addressed hash table over a single contiguous UTF-8 `arena: String` (zero per-term `Box<str>` heap allocations, single-probe insert, arena-free rehash).
  - Added `FtsBulkBuilder::write_with_ts` / `encode_with_ts` / `into_index`: drops hash buckets/hashes before allocating a `(prefix_key8, term_id)` sort index, sorts once, and streams byte-identical format v3 (`RZFTS003`) directly with borrowed dictionary block writes (`flush_dict_block_entries`) and reusable bitmap/block scratch buffers, never constructing two giant `BTreeMap`s.
- **Direct streaming persist and zero-copy batch column reads (`crates/rizzdb-txn/src/fts.rs`):**
  - Added zero-copy `append_column_text` reading `&str` / `&Json` directly from projected `ColumnVec::{Text, Dict, Json}` slots instead of cloning `Value` per row/column.
  - Replaced `build_fts_from_table` with `build_fts_builder_from_table` and `build_and_persist_fts_from_table`, streaming `FtsBulkBuilder::write_with_ts` directly to `fts-{id:08}.fts.tmp`, syncing, atomically renaming to `fts-{id:08}.fts`, freeing staging memory, reopening the lazy `FtsIndex::open_reader`, and registering clean (`dirty = false`) in both `load_or_rebuild_fts` and `create_fulltext_index_inner`.
- **Measured 1M seed (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM):**
  - Wall time: **136.5 s → 118.2 s** (−18.2 s on top of `ISS-9g20`; cumulative **244.0 s → 118.2 s**, **2.06× faster / −51.6 %**)
  - User CPU: **149.8 s → 131.7 s** (cumulative **267.5 s → 131.7 s**, −50.8 %)
  - Peak RSS: **708.9 MiB → 336.0 MiB** (−372.9 MiB on top of `ISS-9g20`; cumulative **812.0 MiB → 336.0 MiB**, **−58.6 %**)
  - On-disk size: **216 MiB** (`fts-00000008.fts` 62 MiB, `jbm-00000001.jbm` 21 MiB — byte-identical format)
- **Verification:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default and `--all-features`), `scripts/records.py check`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1531/1531 passed), `scripts/check-bench-plain.py` (13/13 ok), standalone per-crate checks (`rizzdb-base`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-model`), `cargo nextest run --workspace --release --profile differentials` (133/133 passed), 45/45 `loom_` concurrency tests, plus `RIZZDB_STORAGE=column` and `RIZZDB_LSM_TINY=1` FTS tests. New test: `bulk_builder_produces_byte_identical_v3_and_search_results` (`rizzdb-index`).

