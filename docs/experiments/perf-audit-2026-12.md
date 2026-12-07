# Multi-Domain Performance Audit (2026-12-07)

- **Date:** 2026-12-07
- **Commit:** `3c0f4b5` (plain release build: `rizzdb-server`, `rizzdb-sqlbench`, `rizzdb-otel`, `rizzdb-events-server`, plus embedded FTS/facet driver)
- **Host:** Development VM — 2 vCPU (`Intel Xeon @ 2.30 GHz`, KVM), 7.8 GiB RAM, `overlay` filesystem.
- **Role of these figures:** Diagnostic local audit (warm / CPU / algorithmic / disk-footprint gaps across areas not deeply tested in MS-0008). Decision-grade disk-sync (`fdatasync`), cold-cache, and multi-core (4+ vCPU) numbers remain on GCE `c3-standard-4-lssd` ([bench-gcp.md](../bench-gcp.md); latest runs on 2026-12-06 in [engine-comparison.md](engine-comparison.md) and [issue-13-results.md](issue-13-results.md)).

## Summary of Findings

| Area | Where RizzDB Already Leads / Matches | Largest Measured Gaps | Target Milestone |
| --- | --- | --- | --- |
| **FTS + Facets** (200k docs) | 2-term & 3-term AND (`0.21` / `0.10 ms`, 4.4–7.8× faster than Tantivy, 29–65× faster than SQLite FTS5 & PG 16 GIN); pure bitmap facets (`0.32 ms`) | Cold open (`102 ms` vs Tantivy `1.29 ms`, **79×**); doc updates (`8.70 ms/doc` vs Tantivy `1.35 ms`, **6.4×**, $O(\|V\|)$ `remove_doc`); broad BM25 (`2.61` vs `0.42 ms`, **6.3×**); FTS+facets (`1.46` vs `0.53 ms`, **2.8×**) | [MS-0015](../milestones/0015-full-text-search-and-facets-at-tantivy-scale.md) |
| **OLTP Server** (50k products, 100k orders) | PK reads 1c/16c (`2.6k` / `1.7k op/s`, beating PG 16 & MySQL 8.4); 16-client hot-SKU checkout (`952 op/s` vs PG `620`, MySQL `256` = **3.7×**); live HTAP join+agg (`17.5 ms` vs PG `62.9`, SQLite `85.3`, MySQL `229` = **3.6–13.1×**) | `catalog_filter` mixed-direction `ORDER BY rating DESC, id ASC LIMIT 20` (`1.38 ms` vs PG `0.38 ms`, **3.7×**); `IN (50)` over pgwire (`2.14` vs `0.68 ms`, **3.1×**); row-primary non-WAL size (`36.7 MiB` vs MySQL `16.1`, SQLite `9.4`) | [MS-0014](../milestones/0014-performance-quick-wins-storage-compression-and.md) |
| **Deeper OLAP & Compression** (1M facts, 1k dims, 100k big_dims) | `IN` 20 values on column (`10.7 ms` vs DuckDB `12.8`, CH `42.5`); CTE outer filter (`8.1 ms` vs CH `37.9`); low peak RSS (`58.8 MiB`) | **3-way join** (`1,957 ms` vs DuckDB 1t `32.4 ms` = **60×**); **uncompressed disk** (`284–382 MiB` vs CH `88` / DuckDB `138`, **5.09×** raw zlib-1 headroom); **`LIKE` on 115 MB PLAIN text** (`860 ms` vs CH 1t `90 ms` = **9.5×**); **50k text `GROUP BY`** (`539 ms` vs CH `98` / DuckDB `113`); **`MIN`/`MAX`** (`4.05`/`208.8 ms` vs DuckDB `0.74 ms`); **`ORDER BY SUM(x)`** parse error; single-thread scan vs 2–4t | [MS-0014](../milestones/0014-performance-quick-wins-storage-compression-and.md) & [MS-0010](../milestones/0010-scaling-on-one-node-and-beyond.md) |
| **OTel & Events** | `rizzdb-events` exact match with DuckDB: `cohort 14×7` in **`1.46 ms`** (**17×** faster than DuckDB `24.7 ms`, **26×** faster than CH `37.7 ms`); `rizzdb-otel` `metrics_rollup` (`1.08 ms`), `trace_by_id` (`1.92 ms`), `logs_search_fts` (`5.06 ms`) beat CH | `rizzdb-otel` `overview` (`173.2 ms` vs DuckDB `2.2 ms` = **79×**, pulls 50k rows to Rust); OTel disk footprint (`42.6 MiB` total / ~`10.5 MiB` non-WAL = `138 B/rec` vs DuckDB `26.4 B/rec`, CH `45.8 B/rec`) | [MS-0016](../milestones/0016-observability-otel-rollups-ingest-and-time.md) |

---

## Probe A — Full-Text Search & Facets (200k Products, ~33.6k Distinct Terms)

All engines loaded identical 200k products (`title`, `description`, `category_id`, `brand`, `price_cents`, `in_stock`). Warm p50 latencies (ms), 25 repeats.

| Metric / Query | RizzDB (col + FTS + Bitmap) | Tantivy (Rust) | SQLite FTS5 | PostgreSQL 16 (GIN) | RizzDB vs Fastest |
| --- | ---: | ---: | ---: | ---: | --- |
| Build + Index (ms) | 5,218 (`1,448` load + `3,770` idx) | **2,602** | 3,180 | 14,226 | 2.0× vs Tantivy |
| Open fresh (ms) | 102.02 | 1.29 | **1.19** | — | **79× vs Tantivy** |
| On-disk size (MiB) | 51.92 (`.fts` = `8.15`) | **16.14** | 62.92 | 164.08 (`GIN` = `10.59`) | **3.2× vs Tantivy** |
| `fts_rare_single` (200 hits, top 20) | 0.066 | **0.018** | 0.354 | 1.225 | 3.7× vs Tantivy (5.4× > SQLite, 19× > PG) |
| `fts_broad_single` (`"pro"`, 20k–29k hits) | 2.614 | **0.417** | 22.407 | 85.294 | **6.3× vs Tantivy** (8.6× > SQLite, 33× > PG) |
| `fts_2term_and` (`"wireless gaming"`, 1,034 hits) | **0.207** | 0.920 | 6.031 | 13.624 | **4.4× faster than Tantivy** |
| `fts_3term_and` (`"usb laptop mechanical"`, 149 hits) | **0.103** | 0.801 | 4.714 | 5.295 | **7.8× faster than Tantivy** |
| `fts_prefix` (`"wirel*"`, 19.6k hits) | **1.646** | — | 24.540 | 92.549 | **15× > SQLite, 56× > PG** |
| `fts_typo` (edit distance 1) | 1.645 *(matched prefix)* | **0.222** | — | — | True non-prefix typo scans all `BTreeMap` terms $O(\|V\|)$ |
| `fts_plus_facets_counts` | 1.456 (`pure_bitmap` = `0.324`) | **0.525** | 66.056 | 46.790 | **2.8× vs Tantivy** (32–45× > PG/SQLite) |
| `fts_update_100_docs` (ms/doc) | 8.705 (`870 ms` total) | **1.348** | 5.707 | 3.407 | **6.5× slower than Tantivy** |

**Root causes verified in `crates/rizzdb-index/src/fts.rs`:**
1. `remove_doc` (lines 350–357) calls `retain()` across the entire `postings` and `title_postings` `BTreeMap`s ($O(\|V\|)$ per document update/delete).
2. `decode_with_ts` (lines 422–528) eagerly deserializes the entire `.fts` file on `Database::open` instead of lazy mmap/FST + posting blocks (`refs/tantivy/src/postings/block_segment_postings.rs`).
3. `search()` (lines 587–747) always prefix-expands every token, clones roaring bitmaps per token, scans linearly up to a `MAX_BM25_CANDIDATES = 40_000` cap calling `.contains(doc_id)` per bitmap instead of Block-Max WAND (`refs/tantivy/src/query/boolean_query/block_wand_intersection.rs`, `refs/lucene/.../WANDScorer.java`), and falls back to an $O(\|V\|)$ vocabulary scan for typos (`refs/meilisearch/crates/milli/src/search/fst_utils.rs`).

---

## Probe B — OLTP Server, Composite Filter & Concurrency (50k Products, 20k Users, 100k Orders)

TCP loopback (`psycopg3` for RizzDB & PostgreSQL 16; `pymysql` for MySQL 8.4 InnoDB; in-process `sqlite3` WAL reference).

| Scenario | RizzDB-col (pgwire) | RizzDB-row (pgwire) | PostgreSQL 16 | MySQL 8.4 InnoDB | SQLite WAL (in-proc) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Load + Indexes (s) | 3.83 | 3.78 | 1.39 | 6.10 | **0.63** |
| `pk_point_read_1c` p50 ms (`op/s`) | 0.378 (`2,390`) | **0.357 (`2,612`)** | 0.459 (`2,049`) | 0.482 (`1,780`) | *0.016 (`59k`)* |
| `catalog_filter_1c` p50 ms (`op/s`) | 1.381 (`673`) | 1.457 (`655`) | **0.378 (`2,422`)** | 0.789 (`1,230`) | *0.064 (`14k`)* |
| `in_list_50_1c` p50 ms (`op/s`) | 2.140 (`443`) | 2.192 (`449`) | **0.683 (`1,379`)** | 1.244 (`798`) | *0.214 (`4.4k`)* |
| `order_history_1c` p50 ms (`op/s`) | 0.566 (`1,682`) | 0.627 (`1,604`) | **0.368 (`2,354`)** | 0.619 (`1,286`) | *0.035 (`26k`)* |
| `checkout_tx_1c` p50 ms (`op/s`) | **4.568 (`214`)** | 4.706 (`189`) | 4.750 (`209`) | 13.431 (`73`) | *6.028 (`162`)* |
| `admin_htap_join_agg` p50 ms | **17.47** | 43.15 | 62.87 | 228.98 | *85.33* |
| `pk_point_read_16c` `op/s` (p99 ms) | 1,116 (`29.3`) | **1,706 (`24.5`)** | 997 (`34.7`) | 893 (`27.3`) | — |
| `checkout_tx_16c` `op/s` (p99 ms) | **952 (`32.1`)** | 801 (`39.7`) | 620 (`70.1`) | 256 (`64.0`) | — |
| Disk non-WAL / total (MiB) | 23.44 / 55.44 | 36.68 / 68.68 | 21.20 | **16.06** | *9.42* |

**Root causes verified:**
1. `catalog_filter` (`ORDER BY rating DESC, id ASC LIMIT 20`) misses `IndexKeep` pushdown at `crates/rizzdb-query/src/plan.rs:906` because ordered indexes lack per-column `DESC` direction encoding (`ISS-0134`).
2. `in_list_50` re-parses and binds 50 literals per request over pgwire (`ISS-0138`, `ISS-0108`).
3. Row-primary and index `.run` files store uncompressed entries without key prefix compression (`crates/rizzdb-lsm/src/run.rs`; `ISS-0136`).

---

## Probe C — Deeper OLAP & Disk Compression (1M Facts, 1k Dims, 100k Big Dims)

Warm p50 latencies (ms). RizzDB `3way_join_group`, `high_card_int_groupby_200k`, and `high_card_text_groupby_50k` initially failed with `invalid query: unexpected trailing token Some(LParen)` on `ORDER BY SUM(amount) DESC` (`crates/rizzdb-query/src/sql/parser.rs:631`; `ISS-0137`) and were re-measured with an explicit `AS total` alias.

| Metric / Query | RizzDB-col (1t) | RizzDB-row (1t) | DuckDB (1t) | DuckDB (2t) | ClickHouse chDB (1t) | ClickHouse chDB (2t) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Load + Indexes (s) | 9.07 | 6.74 | 4.98 | 4.04 | 1.59 | **1.56** |
| On-disk size (MiB) | 283.85 *(zlib-1: **55.32**, 5.09×)* | 381.69 *(zlib-1: **75.20**, 5.05×)* | 138.01 | 138.01 | **88.28** | **88.28** |
| `3way_join_group` | 1,957.08 | 1,740.42 | 32.38 | **21.95** | 152.18 | 86.53 |
| `cte_outer_filter` | 8.10 | 225.22 | 5.79 | **4.19** | 37.90 | 22.47 |
| `high_card_int_groupby_200k` | 167.18 | 461.04 | 109.83 | 80.07 | 184.19 | **67.66** |
| `high_card_text_groupby_50k` | 538.52 | 611.41 | 113.47 | **64.49** | 98.25 | 70.46 |
| `order_by_large_limit_10k` | 52.83 | 262.18 | 23.63 | **17.26** | 88.65 | 50.85 |
| `min_max_indexed_ts` | 4.05 | 208.80 | **0.74** | 0.77 | 26.82 | 15.81 |
| `in_list_20_ordered_idx` | 10.65 | 222.11 | 12.83 | **8.15** | 42.51 | 23.61 |
| `like_long_json_text` (115 MB PLAIN) | 859.82 | 1,057.27 | 155.49 | 76.35 | 90.29 | **49.32** |
| `count_distinct_high_card` | 151.25 | 379.22 | 115.78 | 75.05 | 86.88 | **59.44** |

**Key insights:**
1. **5.09× raw compression headroom:** Sampling all `.run` files in 64 KiB blocks with fast `zlib level 1` reduces RizzDB-col from `281.9 → 55.3 MiB` and RizzDB-row from `379.7 → 75.2 MiB` (smaller than both DuckDB and ClickHouse). Implementing FSST (`refs/fsst/fsst.h`) + RLE (`ISS-0135`) and row/index block compression (`ISS-0136`) directly closes the storage footprint gap across OLTP, OLAP, and OTel.
2. **60× 3-way join cliff (`1,957 ms` vs DuckDB `32.4 ms`):** Whereas 2-way joins are within `1.2×` of DuckDB (`MS-0008`), chaining a second join drops out of the vectorized pipeline (`ISS-0019`, `ISS-0105`).
3. **Large `PLAIN` text scans (`860 ms` `LIKE`, `539 ms` 50k text `GROUP BY`):** When text exceeds dictionary cardinality, scanning per-row `Arc<str>` instead of whole-buffer Volnitsky/SIMD search (`refs/clickhouse/src/Common/Volnitsky.h`) and zero-copy string-view hash aggregation (`refs/duckdb/src/execution/aggregate_hashtable.cpp`) costs 5–10× (`ISS-0146`).

---

## Probe D — OTel Observability & Events/Cohort Analytics

### D1: OpenTelemetry (20k Spans + 20k Logs + 40k Metrics)

| Metric | `rizzdb-otel` (live HTTP OTLP + 10 indexes) | DuckDB (bulk `COPY`) | ClickHouse chDB (bulk `INFILE`) |
| --- | ---: | ---: | ---: |
| Ingest spans / logs / metrics (`rec/s`) | 15.3k / 19.2k / 25.8k | 162k / 234k / 512k | 289k / 407k / 645k |
| Disk total / non-WAL (`B/rec`) | `42.56 MiB` / ~`10.5 MiB` (`558` / ~`138 B/rec`) | **`2.01 MiB` (`26.4 B/rec`)** | `3.50 MiB` (`45.8 B/rec`) |
| `overview` (ms) | 173.24 | **2.20** | 5.01 |
| `error_traces` (ms) | 5.47 | **2.95** | 7.94 |
| `trace_by_id` (ms) | 1.92 | **1.55** | 10.42 |
| `logs_search` (FTS vs LIKE/pos, ms) | **5.06** | 7.06 | 10.53 |
| `metrics_rollup` (ms) | **1.08** | 10.12 | 7.50 |

`rizzdb-otel`'s `overview()` (`crates/rizzdb-otel/src/store.rs:483`) fetches up to 50,000 full 10-column rows and aggregates in Rust instead of SQL `GROUP BY` (`ISS-0143`, expected 35–50× speedup).

### D2: Events & Cohort Analytics (500k Marks, 30k Users, 30 Days)

Exact counts verified equal between `rizzdb-events` and DuckDB (`dau=5994`, `and=195`, `wau=23767`).

| Metric | `rizzdb-events-server` (HTTP JSON) | DuckDB (in-proc) | ClickHouse chDB (in-proc) |
| --- | ---: | ---: | ---: |
| Ingest / load (`marks/s`) | 287.7k *(live HTTP batches)* | 2,047k *(bulk TSV)* | 1,699k *(bulk TSV)* |
| `dau_day15` (ms) | **1.12** | 4.57 | 6.86 |
| `funnel_visit_and_purchase` (ms) | **1.15** | 9.23 | 11.45 |
| `wau_7days_union` (ms) | **1.27** | 6.19 | 9.70 |
| `cohort_14x7` (ms) | **1.46** | 24.69 *(17×)* | 37.71 *(26×)* |
| Disk total (MiB) | 22.66 *(mostly preallocated WAL)* | **2.01** | 3.55 |
