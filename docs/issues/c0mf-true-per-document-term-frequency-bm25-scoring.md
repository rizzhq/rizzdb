---
id: ISS-c0mf
title: "True per-document term-frequency BM25 scoring and phrase search in USING FULLTEXT"
status: done
priority: P1
milestone: MS-0022
depends: []
created: 2026-12-11
adrs: [ADR-0046]
closed: 2026-12-12
---

# ISS-c0mf — True per-document term-frequency BM25 scoring and phrase search in USING FULLTEXT

## Goal

The 2026-12-11 independent review ([2026-12-11-claude.md](../reviews/2026-12-11-claude.md))
flagged that RizzDB's `USING FULLTEXT` postings currently store presence bitmaps without
per-document term frequencies (`tf`) or token positions — so a document repeating a term 50 times
scores identically to one mentioning it once, and phrase queries are unsupported.

Upgrade the persistent `.fts` posting format to store compact per-document term frequencies (and
optional position lists for phrase search `"exact phrase"`), compute exact Okapi BM25 with true
`tf` and field length normalization under Block-Max WAND, and verify relevance quality and latency
against ParadeDB (`pg_search` / Tantivy) on realistic e-commerce catalogs.

## Behavior

- **True per-document term frequency (`tf`) & document length (`dl`):**
  - Indexing counts every occurrence of each normalized term per document (`tf: u16`, saturating at
    `u16::MAX`), tracking both total occurrences (`tf_all`) and title-field occurrences
    (`tf_title`), and records total document word-slot length `dl` (not unique term count).
  - Effective BM25F weighted term frequency is `tf_body + 2 * tf_title = tf_all + tf_title` for
    exact matches (`* 0.75` for prefix expansions, `* 0.55` for edit-distance-1 typo fallback),
    scored with exact Okapi BM25 (`k1 = 1.2`, `b = 0.75`). A document repeating a query term
    outscores an equal-length document mentioning it once.
  - Exact Block-Max WAND (`crates/rizzdb-index/src/fts/wand.rs`) maintains per-128-doc-block max
    TF bounds alongside `block_min_dl` and remains bit-identical to full-corpus brute-force Okapi
    BM25 across single-term, multi-term, repeated-term, prefix, typo, phrase, and overlay queries.
- **Exact phrase search (`"exact phrase"`):**
  - Query parsing (`tokenize_query`) recognizes double-quoted phrases (`"term1 term2 ..."`) and
    supports mixing quoted phrases with free terms (`nordtech "pro ultrabook" oled`) under AND
    semantics.
  - Token positions advance by 1 per word slot within a field (with compound synonyms sharing their
    word slot so `"wi-fi 7"` and `"wifi 7"` both match `"Wi-Fi 7"`) and insert a `FIELD_POS_GAP =
    100` position gap between `title` and `body` so phrases never falsely cross field boundaries.
  - Phrase verification intersects candidate term bitmaps first, then lazily loads CRC32C-checked
    position lists only for phrase terms and checks contiguous positions `p, p+1, ..., p+k-1`.
    Non-phrase queries never read position blobs from disk.
- **Persistent `.fts` format v5 (`RZFTS\0\0\x05`, `ADR-0046` amendment):**
  - Singletons (`df == 1, tf == 1`) inline `(doc_id, pos)` directly inside the dictionary entry
    with zero posting/position blob overhead.
  - Multi-doc (or `tf > 1`) terms store `max_tf: u16` in the dictionary entry; terms with
    `max_tf == 1` write zero extra TF bytes; terms with `max_tf >= 2` append compact delta-varint
    `(doc_id, tf - 2)` entries to the posting blob. Positions live in a separate lazy
    CRC32C-checked delta-varint blob per `all` posting range.
  - When `title` postings equal `all` postings (common on single-column indexes), flag
    `TITLE_SAME_AS_ALL` (`0x08`) eliminates duplicating the title bitmap/TF blob on disk.
  - Older `.fts` v1–v4 files rebuild automatically to v5 on `Engine::open()`.
- **Fuzz & MVCC parity:**
  - `FtsIndex::search_with_overlay` / `search_top_k_with_overlay` preserve exact `tf`, `dl`, and
    phrase matching across uncommitted writes and concurrent MVCC snapshots.
  - `fuzz_fts_bytes` exercises `.fts` v5 decoding, TF scoring, and phrase queries without panics.

## Tests

- Unit tests in `crates/rizzdb-index/src/fts/tests.rs`:
  - Repeated-term (`tf = 1` vs `tf = 2` vs `tf = 5`) BM25 ranking in both title and body,
    in-memory, bulk-built, persisted v5, and MVCC overlay.
  - Exact Block-Max WAND vs. brute-force Okapi BM25 bit-identity across 2,500 docs with varied `tf`
    (1..10), lengths, single-term, multi-term, prefix, typo, and phrase queries, plus high-TF
    (`tf = 1..=2500`) IEEE-754 monotonicity regression test.
  - Exact phrase search: adjacent match vs. non-adjacent / reversed words, repeated-word phrases
    (`"oled oled"`), mixed phrase + free term, hyphenated compounds (`"wi-fi 7"`), cross-field
    boundary rejection (`title` end + `body` start and body-before-title), updates/deletes/
    checkpoint/reopen, and MVCC uncommitted overlay.
  - `.fts` v5 round-trip, `TITLE_SAME_AS_ALL` single-column compactness, incremental vs. bulk vs.
    parallel sharded byte-for-byte parity, `merge_disjoint` TF replacement, and CRC / bounds /
    ordering corruption detection on TF, position, and dictionary blobs.
- SQL integration test (`sql_fts_true_tf_bm25_and_exact_phrase_search` in
  `crates/rizzdb-query/tests/fast/sql/fts.rs`) verifying `fts_match('"exact phrase"')` and true-TF
  `bm25()` across in-memory, checkpointed, and v5-reopened tables.
- `fuzz_corpus_fts_decoder_replay_and_mutations` re-synced to `.fts` v5 and passing.

## Outcome

- Implemented `.fts` v5 (`RZFTS\0\0\x05`, `ADR-0046` amended) with compact per-document `tf`
  (`extra_tf` delta-varint encoding for `tf >= 2`, zero TF overhead when `max_tf == 1`, single-col
  `TITLE_SAME_AS_ALL` deduplication) and lazy CRC32C-checked position lists for exact phrase search
  (`"exact phrase"` with `FIELD_POS_GAP = 100` across field transitions).
- Upgraded exact Okapi BM25 (`k1 = 1.2, b = 0.75`) and Block-Max WAND (`crates/rizzdb-index/src/fts/wand.rs`)
  with per-128-doc block-max TF upper bounds, an IEEE-754-monotonic BM25 denominator formulation
  (`(idf * (k1 + 1)) / (1 + norm / tf_weight)`), and MVCC overlay `doc_len` / phrase parity.
- Completed an independent adversarial persistence & scoring review and fixed all 5 findings
  (high-TF IEEE-754 monotonicity, dictionary prefix-coding zip-bomb bounds + ordering checks,
  `merge_disjoint` TF overwrite, body-before-title `FIELD_POS_GAP`, cache-key / flag / roaring
  bounds validation).
- Verified with `scripts/check-closeout.py --fast` (1471/1471 `nextest` CI tests, `fmt`, `clippy`,
  `xtask check-disallowed`, `records.py check`, `--no-default-features`, `loom` check, `rustdoc`,
  and doctests) and `rizzdb-index` `loom_` tests.

