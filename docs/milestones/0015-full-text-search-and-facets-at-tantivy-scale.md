---
id: MS-0015
title: "Full-text search and facets at Tantivy scale"
status: done
created: 2026-12-07
closed: 2026-12-09
---

# MS-0015 — Full-text search and facets at Tantivy scale

## Goal

Bring RizzDB's native full-text search and faceted filtering (`crates/rizzdb-index/src/fts/`) from an
eager in-memory roaring map to Tantivy/Meilisearch-class operational and query performance while
preserving its existing 4–8× advantage on multi-term AND queries and zero-ETL MVCC integration
([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):

- **$O(\text{terms})$ incremental document updates/deletes** (`ISS-0139`), eliminating the
  $O(|V|)$ full-vocabulary scan in `remove_doc` (`8.70 ms/doc` → `<0.5 ms/doc`).
- **Sub-5 ms cold open** (`ISS-0140`, done) via a lazy disk-backed front-coded term dictionary and
  on-demand posting blocks (`102 ms` → `<5 ms` at 200k docs, `3.66 MiB` heap at 1M docs / 2M terms).
- **Block-Max WAND exact top-K BM25 & zero-clone intersection** (`ISS-0141`), removing the 40k
  candidate truncation cap and closing the 6.3× broad-term (`2.61` vs `0.42 ms`) and 2.8×
  FTS+facets (`1.46` vs `0.53 ms`) gaps against Tantivy.
- **Automaton-guided typo search & SQL FTS predicate** (`ISS-0142`), replacing blind candidate
  probing and $O(|V|)$ scans with a Damerau-Levenshtein-1 automaton + per-block Bloom filter, and
  exposing `FULLTEXT` matching and BM25 ranking directly in SQL over both embedded SQL and pgwire.

## Exit criteria

- **E1 — Lazy disk-backed open (`ISS-0140`, done):** Cold open of a persisted 200k-doc `.fts`
  segment completes in `<5 ms`, and a 1M-doc / 2M-term segment opens with `<10 MiB` FTS heap.
- **E2 — $O(\text{terms})$ incremental updates & deletes (`ISS-0139`):** Removing or replacing a
  document never scans the vocabulary (`O(terms in doc)` for delta docs, `O(1)` tombstone for
  disk-base docs); updating 100 documents on a 200k-doc / ~33k-term FTS index completes in
  `<0.5 ms/doc` while keeping `doc_count`, `total_doc_len`/`avgdl`, `total_hits`, and `matched`
  exact across updates, deletes, and checkpoints.
- **E3 — Exact Block-Max WAND top-K BM25 & zero-clone intersection (`ISS-0141`):** The 40k
  candidate truncation cap is removed; top-K BM25 matches a brute-force full-corpus reference
  scorer identically across randomized tests; on the 200k-doc Probe A suite, warm p50 reaches
  `<0.6 ms` on broad single-term BM25 (`"pro"`) and `<0.7 ms` on FTS + disjunctive facets without
  regressing 2-term/3-term AND (`<0.25 ms`).
- **E4 — Automaton typo search & SQL FTS predicate (`ISS-0142`):** Damerau-Levenshtein-1 typo
  matching uses an automaton without $O(|V|)$ linear scans, reaching `<0.5 ms` warm p50 at 200k
  docs (`33k+` terms) and sub-millisecond on 1M-doc / 2M-term vocabularies; SQL supports querying
  `FULLTEXT` indexes and BM25 ranking over both embedded SQL (`Database::query`) and pgwire
  (`rizzdb-server`).
- **E5 — Verified impact in `rizzdb-demo-shop`:** Live e-shop search, typeahead suggest, typo
  fallback, faceted search, and product update latency are measured and verified on the seeded
  demo catalog with all demo tests passing.

## Protocol

- **200k-doc Probe A FTS + Facets harness (plain release build):** 200,000 products (`title`,
  `description`, `category_id`, `brand`, `price_cents`, `in_stock`; ~33k distinct terms) on a
  column-primary table with `CREATE FULLTEXT INDEX` + bitmap facet indexes. Measure cold open,
  warm p50 (25 repeats) across `fts_rare_single`, `fts_broad_single` (`"pro"`), `fts_2term_and`,
  `fts_3term_and`, `fts_prefix`, `fts_typo` (non-prefix edit distance 1), `fts_plus_facets_counts`,
  and `fts_update_100_docs` (`ms/doc`), comparing before/after and against the Probe A Tantivy
  reference baseline in [perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md).
- **Demo verification (`rizzdb-demo-shop` release build):** Measure search (`"pro"`, `"oled"`,
  `"nordtech oled"`, typo `"ultrabok"` / `"nordtch"`), suggest, faceted search, and admin product
  update latency against the seeded demo catalog and verify end-to-end tests.

## Outcome

All four issues (`ISS-0140`, `ISS-0139`, `ISS-0141`, `ISS-0142`) are closed on `main` with all five
exit criteria met (zero external dependencies added):

- **E1 — Lazy disk-backed open (`ISS-0140`): MET.** Lazy `.fts` disk format (`ADR-0046`) reduced
  1M-product / 2M-term FTS open heap from `>380 MiB` to `3.66 MiB` (`434.5 KiB` at 200k docs
  including v4 per-block Bloom filters).
- **E2 — $O(\text{terms})$ incremental updates & deletes (`ISS-0139`): MET.** Shared `TermKey`
  (`Arc<str>`) + `delta_docs` reverse map + `MutationOp::Patch` indexed-column skip eliminated all
  $O(|V|)$ `retain()` scans. Probe A 200k-doc `fts_update_docs` (100 SQL `UPDATE`s): `8.705 ms/doc`
  → **`0.056 ms/doc`** (**155× faster**; target `<0.5 ms/doc`).
- **E3 — Exact Block-Max WAND top-K BM25 & zero-clone intersection (`ISS-0141`): MET.** Removed
  `MAX_BM25_CANDIDATES = 40_000`; exact tiered + lockstep block-cursor Block-Max WAND matches
  full-corpus brute-force BM25 bit-identically across 50k-doc differential tests; container-level
  `Candidates::from_u32` and zero-clone `TokenBitmap` cut Probe A warm p50 (200k rows, 32,178 terms):
  - `fts_broad_single` (`"pro"`, 40k hits): `1.353 ms` → **`0.062 ms`** (**21.8× faster**; **6.7×
    faster than Tantivy's `0.417 ms`**; target `<0.6 ms`).
  - `fts_plus_facets_counts`: `1.071 ms` → **`0.336 ms`** (**3.2× faster**; **1.56× faster than
    Tantivy's `0.525 ms`**; target `<0.7 ms`).
  - `fts_2term_and`: **`0.099 ms`**, `fts_3term_and`: **`0.089 ms`** (target `<0.25 ms`);
    `fts_prefix`: **`0.359 ms`**.
- **E4 — Automaton typo search & SQL FTS predicate (`ISS-0142`): MET.** `.fts` v4 (`RZFTS004`)
  embeds a 128-byte (1,024-bit, $k = 5$) per-block Bloom filter + zero-dependency `Lev1Automaton`
  + stack-buffer neighborhood probing (`ADR-0046` amendment); SQL adds `fts_match([idx,] query)`,
  `MATCH (cols...) AGAINST (query)`, and `bm25([[idx,] query])` with Block-Max WAND top-K pushdown
  and pgwire Simple + Extended Query support (`ADR-0052`):
  - Probe A 200k-doc warm p50: `fts_typo_same_first` (`"ultrabok"`) = **`0.371 ms`**,
    `fts_typo_diff_first` (`"oltrabook"`) = **`0.369 ms`** (target `<0.5 ms`);
    `sql_fts_topk_bm25` (`WHERE fts_match($1) ORDER BY bm25() DESC LIMIT 20`, 40k hits) = **`0.073 ms`**.
- **E5 — Verified impact in `rizzdb-demo-shop`: MET.** All 15/15 `rizzdb-demo-shop` tests pass;
  measured live against release `rizzdb-demo-shop --scale 1m` (**1,000,000 products, 2,000,423 FTS
  terms**):
  - `suggest: 'oled'`: `15.0 ms` (`ISS-0140` baseline) → **`1.58 ms` engine / `4.73 ms` wall**.
  - `search: 'oled'` (73,672 hits + all disjunctive facets + top-24 BM25): `27.6 ms` → **`7.45 ms`
    engine / `12.40 ms` wall**.
  - `suggest typo: 'ultrabok'` (2M vocab): `11.0 ms` → **`3.56 ms` engine / `5.76 ms` wall**.
  - `search typo: 'ultrabok'` (189,878 hits + facets): `26.5 ms` → **`10.72 ms` engine / `14.91 ms`
    wall**; `typo diff-1st: 'oltrabook'`: **`11.50 ms` engine / `16.57 ms` wall**.
  - `POST /api/sql` `fts_match('oled') ORDER BY bm25() DESC LIMIT 20`: **`1.32 ms` engine / `2.51 ms`
    wall**; `MATCH (...) AGAINST ('ultrabok') LIMIT 10`: **`2.86 ms` engine / `5.46 ms` wall**.
  - `PATCH /api/products/:id` (name FTS update): **`7.57 ms` wall p50**; price-only (FTS skipped):
    **`4.76 ms` wall p50**.

## Retrospective

- **What worked well:** Building a dedicated, reproducible plain-release Probe A harness
  (`rizzdb-experiment fts-probe`) inside `ISS-0139` paid off on every subsequent issue — each
  change was verified against both exact differential tests and 200k-doc release timings, and
  confirmed end-to-end on 1M-product `rizzdb-demo-shop`. Keeping everything pure zero-dependency
  Rust preserved our `MS-0018` minimal dependency surface (`ADR-0050`).
- **Friction & lessons learned:** `Candidates::from_u32` was a hidden bottleneck in FTS+facets
  (converting a 40k-bit `RoaringBitmap` by per-ID iteration took ~0.75 ms before rewriting to
  portable 64k-container framing, dropping it to ~0.01 ms). Also, deterministic lexicographic
  ordering of typo candidates was essential so capped (`16`-term) disk-segment and in-memory
  `BTreeMap` fallback always agree identically.
- **DX / CI / monolith / ADR check:** `ADR-0046` amended cleanly for both `ISS-0141` and
  `ISS-0142`; `ADR-0052` added in the same commit; `README.md` synced; new FTS logic kept modular
  (`fts/{wand,automaton}.rs`, `sql/fts_pushdown.rs`). Open suggestions: `0`.
- **Recommendation:** No cooldown needed (clean feature milestone right after `MS-0018`); proceed
  to `MS-0016` (OTel rollups, ingest & time-series compression) or `MS-0009` (verification gaps)
  after user sign-off.


