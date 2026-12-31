# ADR-0046 — Persistent full-text indexes and lazy disk format v3

- **Status:** accepted
- **Created:** 2026-12-07
- **Amended by:** [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0022](0022-persisted-representations.md), [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md)

## Context

Catalog search and log exploration need native full-text search (tokenization, prefix matching,
typo fallback, BM25 ranking, and roaring-bitmap intersection with facet filters) inside RizzDB's
single-MVCC-core engine and tight memory budgets (e.g., 1M products with 2M unique SKU terms in
512 MiB RAM, with sub-5 ms database open). The initial eager `.fts` formats (v1/v2) deserialized
every term and roaring bitmap into an in-memory `BTreeMap` on `Engine::open()`, taking ~102 ms at
200k docs and >380 MiB of heap at 1M docs.

## Decision

1. **Engine-managed persistent index (`crates/rizzdb-txn/src/fts.rs`).** Each `IndexKind::Fulltext`
   index (`CREATE FULLTEXT INDEX`) is maintained automatically on commits by `FtsStore` and
   persisted as a CRC32C-checked `fts-{id:08}.fts` file through `Vfs` on creation, `checkpoint()`,
   and `close()` (serialized per index via `LiveFts::persist_lock`). `Engine::open()` loads the
   file when `persisted_ts >= visible_ts` and falls back to rebuilding from the recovered table
   when missing, stale, older-version, or corrupted.
2. **Lazy disk-backed `.fts` format v3 (`RZFTS003`, `crates/rizzdb-index/src/fts.rs`).**
   `FtsIndex::write_with_ts` streams a single sequential file: a 12-byte header (`RZFTS003` +
   version `3`), CRC32C-checked dense `doc_lengths`, interleaved CRC32C-checked multi-doc roaring
   postings and 128-term front-coded dictionary blocks (with singleton `df == 1` postings inlined
   as a 4-byte `doc_id` inside the dictionary entry — zero posting-section bytes and zero extra
   I/O), a CRC32C-checked sparse block index (`O(vocab / 128)`), and a 76-byte CRC32C-checked
   footer.
3. **Bounded on-demand caches + live delta.** `FtsIndex::open_reader` reads only the header,
   footer, `doc_lengths`, and sparse index at open. Dictionary blocks (`MAX_CACHED_DICT_BLOCKS =
   64`) and posting bitmaps (`MAX_CACHED_POSTINGS = 256` / `MAX_CACHED_POSTING_BYTES = 8 MiB`)
   load lazily on query. Live commits write into an in-memory delta plus tombstone bitmap overlaid
   on the immutable disk base and stream-merged on checkpoint.
4. **Normalization, typo fallback, and ranking.** Text is ASCII-lowercased, Latin-diacritic
   folded, hyphen-compound folded, and light-English-plural stemmed (`tokenize`, `stem`). Queries
   combine multi-token AND, bounded prefix expansion (`MAX_PREFIX_EXPANSIONS = 64`), edit-distance-1
   typo fallback (probing exact distance-1 candidates against the sparse index above
   `TYPO_SCAN_VOCAB_LIMIT = 4_096`), and BM25 (`k1 = 1.2`, `b = 0.75`, 2× title boost, capped at
   `MAX_BM25_CANDIDATES = 40_000` while returning exact `total_hits` and `matched_bitmap`).

## Alternatives considered

- **External search engine:** violates the single-MVCC-core thesis and
  adds cross-system synchronization and deployment overhead.
- **Eager in-memory `BTreeMap` (`.fts` v1/v2):** blows cold-start latency and heap limits on
  high-cardinality vocabularies (unique SKUs, log payloads).
- **OS `mmap` or full-file startup prefetch:** bypasses `Vfs` ([ADR-0011](0011-deterministic-io-and-simulation.md)) and leaves page-cache
  memory unbounded in 512 MiB containers.

## Consequences

- FTS open footprint at 1M products / 2M terms drops to ~3.7 MiB heap, keeping total
  container RSS well below 512 MiB while preserving roaring-bitmap integration with facet queries.
- `.fts` v1/v2 files are automatically rebuilt to v3 on open; no manual migration is required.
- Future full-text work (incremental `O(terms)` deletes/updates, Block-Max WAND exact top-K BM25,
  FST Levenshtein automaton) will amend this ADR if the on-disk format or ranking contract changes.

## Amendments

### 2026-12-09

- **Exact Block-Max WAND replaces the 40k candidate cap:** `MAX_BM25_CANDIDATES = 40_000` is
  removed. `FtsIndex` now maintains per-block minimum document lengths (`block_min_dl`, 128 docs
  per block) and `global_min_dl`, and `crates/rizzdb-index/src/fts/wand.rs` scores exact top-K
  BM25 over all matching documents (tiered roaring-algebra scoring for single-token queries and
  lockstep block-cursor WAND for multi-token queries), skipping non-competitive blocks and tiers
  while guaranteeing bit-identical results to full-corpus brute-force BM25.
- **Exact-first prefix expansion & explicit `*`:** Query tokens with an exact dictionary match
  borrow the cached roaring bitmap without prefix expansion unless explicitly suffixed with `*`
  (e.g., `"pro*"`); tokens without an exact match (e.g., `"sam"`, `"wirel"`) still auto-expand
  up to `MAX_PREFIX_EXPANSIONS = 64` terms. `MAX_CACHED_DICT_BLOCKS` is raised from `64` to `256`
  (capped at `4 MiB`) and `limit == 0` queries skip loading title postings.

### 2026-12-09

- **`.fts` disk format v4 (`RZFTS004`):** Each `SparseBlockRef` (128 front-coded terms) now embeds a
  128-byte (1,024-bit, $k = 5$ double-hashed) `BlockBloom` filter (~1 byte/term, ~2.17% false
  positive rate). `DiskFtsSegment::lookup_entry` checks `bloom_may_contain(term)` before touching
  `block_cache` or `Vfs`, rejecting ~98% of absent-term probes without disk I/O. Older v3 files
  rebuild automatically to v4 on `Engine::open`.
- **Zero-dependency automaton-guided typo search (`crates/rizzdb-index/src/fts/automaton.rs`):**
  Replaces the $O(|V|)$ vocabulary scan with `Lev1Automaton` (bit-parallel Damerau-Levenshtein-1
  NFA) and stack-buffer edit-distance-1 neighborhood probing against per-block Bloom filters (each
  surviving disk block is read at most once in lexicographic order) plus bounded `BTreeMap` delta
  probing, eliminating heap allocations and keeping fuzzy latency sub-millisecond independent of
  vocabulary size.

### 2026-12-09

- **Online build, lock-free persist, and WAL-first durability (`.fts` & `.jbm`):**
  `CREATE FULLTEXT INDEX` and `CREATE INDEX ... USING BITMAP (json_col)` now pin `commit_ts`
  (`MaintenancePurpose::Build`) and register a `Building` commit buffer *before* dropping
  `CommitSection`, backfill concurrently outside `CommitSection`, and atomically install the base
  plus replay all buffered concurrent commits under the index write lock (discarding cleanly if
  dropped concurrently). `persist_one` snapshots under a brief read lock (`FtsIndex::snapshot_for_persist` /
  `JsonBitmapIndex::clone`), releases the lock before calling `make_durable(ts)` and writing to
  disk, and `Engine::open()` requires strict `persisted_ts == visible_ts` (rejecting both stale and
  post-crash future sidecars) while sweeping orphan `fts-*.fts(.tmp)` / `jbm-*.jbm(.tmp)` files.
- **Exact MVCC & own-write FTS reads (`Txn::fts_search`, `Txn::fts_rank_scored`):** Both entry
  points now run inside `self.guarded(...)`, track recent commits (`MAX_RECENT_COMMITS = 4_096`)
  and `RowId.sequence > u32::MAX`, overlay post-snapshot commits and uncommitted writes via
  `FtsIndex::search_with_overlay` / `search_top_k_with_overlay` (exact membership, `df`,
  `doc_count`, `total_doc_len`, and top-K refill), conform hydrated rows to `live_columns()`, and
  fall back to an exact snapshot scan while building or for older snapshots.
- **Error propagation & decoder bounds:** Lazy dictionary and posting reads now return `Result`
  (no `.ok()` swallowing of `StorageCorrupted` or VFS I/O errors). On-disk decoding validates all
  offsets, lengths, and entry/block counts before allocation, normalizes tokens to at most 1,024
  bytes (`u16`-safe), and caps dense `doc_lengths` at `MAX_DENSE_DOC_LENGTHS = 4_194_304` (8 MiB)
  with an optional CRC32C-checked sparse `(doc_id, dl)` overflow section (count in footer
  bytes `[68..72]`, zero overhead when absent).

### 2026-12-12

- **`.fts` disk format v5 (`RZFTS\0\0\x05`) with compact per-doc TF and lazy positions:**
  - Singletons (`df == 1, tf == 1`) inline `(doc_id: u32, pos: u32)` directly inside the dictionary
    entry with zero posting/position blob I/O.
  - Multi-doc (or `tf >= 2`) entries record `max_tf: u16`; when `max_tf == 1`, the posting blob
    remains a raw roaring bitmap (zero TF overhead); when `max_tf >= 2`, compact delta-varint
    `(doc_id, tf - 2)` entries are appended inside the same CRC32C-checked posting blob.
  - Token positions are persisted in a separate CRC32C-checked delta-varint blob per `all` posting
    range and loaded lazily into a bounded `position_cache` (`128` entries / `4 MiB`) **only** on
    phrase queries (`"exact phrase"`). Non-phrase queries never read position blobs.
  - Dictionary flag `TITLE_SAME_AS_ALL` (`0x08`) eliminates duplicating title postings on disk
    whenever `title == all` (all terms on single-column `FULLTEXT` indexes). Older v1–v4 `.fts`
    files rebuild automatically to v5 on `Engine::open()`.
- **True per-doc Okapi BM25 & exact phrase search:** Indexing counts true per-document occurrences
  (`tf_all`, `tf_title`) and word-slot document lengths (`dl`), inserting `FIELD_POS_GAP = 100`
  between `title` and `body` so phrases never falsely span fields. Block-Max WAND (`wand.rs`)
  uses exact per-128-doc-block max TF bounds and weighted BM25F frequency `tf_body + 2 * tf_title
  = tf_all + tf_title` (`k1 = 1.2`, `b = 0.75`), remaining bit-identical to full-corpus brute-force
  Okapi BM25. Double-quoted phrases (`"term1 term2 ..."`) and single-term exact quotes (`"term"`)
  work across embedded SQL, `pgwire`, `Database::fts_search`, and MVCC overlays.

### 2026-12-14

- **64-bit `Candidates` (`PBitmap`) across `FtsHits.matched` and FTS `within` filters:** Replaced
  32-bit `RoaringBitmap` in `FtsHits.matched`, `Txn::{fts_search, fts_rank_scored,
  fts_rank_scored_with_ties, fts_rank}` (`within: Option<&Candidates>`), `Reader` trait methods,
  SQL FTS pushdown (`fts_pushdown.rs`), and faceted text search (`facets/{plan,sort_rows}.rs`)
  with 64-bit `rizzdb_index::Candidates`. Tables with `RowId.sequence > u32::MAX` now match and
  filter cleanly on `Txn::fts_scan_fallback_u64` without silent truncation, while tables fitting in
  `u32` keep an O(1) single-chunk `Candidates::to_u32` / `from_u32` fast path.

### 2026-12-07 — [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md)

Extends `IndexKind::Fulltext` to tokenize and index all string leaf values inside `DataType::Json` columns.

### 2026-12-09 — [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md)

Moves persistent full-text index file magic to `RZFTS\0\0\x04`.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Replaces standalone `.fts` sidecar files and table-scan fallback with 64-bit `RowId` manifest-registered `.seg` base/delta segments.

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Consolidates full-text `.seg` store orchestration, retryable online builds, and `ENOSPC` recovery fallback into `SegmentedIndexStore`.
