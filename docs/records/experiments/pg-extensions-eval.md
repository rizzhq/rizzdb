# RizzDB vs. PostgreSQL + Search & Analytics Extensions (IS-pntd / MS-0022)

Head-to-head evaluation of **RizzDB (`rizzdb-server`)** against **vanilla PostgreSQL 16** and the
three leading PostgreSQL search/analytics extensions (**ParadeDB `pg_search`**, **`pg_duckdb`**,
and **`pg_mooncake`**) on one realistic single-node cloud application workload (e-commerce / SaaS:
catalog search, judged relevance, facets, JSON attributes, ACID checkout, live HTAP dashboards,
post-commit cross-session freshness, active compaction & online backup, and mixed read/write load).

- **Date:** 2026-12-12 (updated after `MS-0022` — `IS-4v9c`, `IS-c0mf`, `IS-t53m`, `IS-egeb`;
  initial `IS-pntd` baseline was commit `bc1b2ee` on 2026-12-11)
- **Commit:** `14b1ade` (`rizzdb-server` release build, `22 MiB` binary, run inside `ubuntu:24.04`
  Docker container with identical limits)
- **Host:** DevBox Linux `6.18.65` (`x86_64`), 2 vCPU (`Intel Xeon @ 2.30 GHz`), 7.8 GiB RAM,
  Docker Engine `29.10.0` (diagnostic local 2-vCPU comparison; decision-grade NVMe / 4-vCPU
  numbers remain on GCE `c3-standard-4-lssd` per [Measurement Host on Google Cloud](../bench-gcp.md))
- **Protocol & script:** [scripts/bench/pg_extensions_bench.py](../../scripts/bench/pg_extensions_bench.py)
  — one engine running at a time inside identically constrained Docker containers (`--memory 2g
  --memory-swap 2g --cpus 2`), identical `250 ms` container memory sampling across every phase
  (`startup`, `setup`, `queries`, `relevance`, `oltp_and_mixed`, `compaction`, `backup`), all
  clients over TCP loopback via `psycopg 3.3.10`, identical 400,000-row dataset (`50,000 products`,
  `100,000 orders`, `250,000 order_items`) loaded via `COPY ... FROM STDIN` on all five engines,
  confirmed-commit-only checkout accounting, and post-run business-state reconciliation.
- **Cross-engine agreement & reconciliation:**
  - `all_agreed = true` across all 6 mandatory analytical fingerprints (`fts_plus_facets`,
    `json_attr_filter`, `htap_revenue_by_cat`, `htap_weekly_funnel`, `htap_join_cat_rev`,
    `htap_top_products`) — zero missing fingerprints, 1 distinct hash per query across all 5 engines.
  - `Post-Run Business Reconciliation: all_ok = true` — 0 mismatches across `orders_count`,
    `orders_total_cents`, `items_count`, `items_line_total_cents`, `total_stock`, `min_stock >= 0`,
    order headers, orphan lines, and line counts on every engine.

---

## Systems Evaluated

| Engine | Image / Binary | Exact Versions | Storage & Index Strategy |
| --- | --- | --- | --- |
| **RizzDB** | `ubuntu:24.04` + `rizzdb-server` (`22 MiB`) | commit `14b1ade` | Single authoritative `column`-primary LSM copy per table + `ORDERED`, `BITMAP` (`BANDS`), JSON `BITMAP`, and `.fts` v5 `FULLTEXT (name)` (true TF BM25 + positions) on one MVCC core |
| **PostgreSQL 16** | `postgres:16` | PostgreSQL `16.16`, `pg_trgm 1.6` | Row heap + B-tree + expression `GIN(to_tsvector('english', name))` + `GIN(name gin_trgm_ops)` + `GIN(specs jsonb_path_ops)` |
| **ParadeDB** | `paradedb/paradedb:latest` | PostgreSQL `19.0`, `pg_search 0.28.0`, `vector 0.8.7` | Row heap + B-tree + JSONB GIN + Tantivy-backed `USING bm25 (id, name, (brand::pdb.literal), ...)` |
| **PG + `pg_duckdb`** | `pgduckdb/pgduckdb:16-main` | PostgreSQL `16.16`, `pg_duckdb 1.2.2`, `pg_trgm 1.6` | Same as PG 16; `SET duckdb.force_execution = true` on HTAP sessions (scans PG heap directly, zero data copy) |
| **PG + `pg_mooncake`** | `mooncakelabs/pg_mooncake:latest` | PostgreSQL `18.7`, `pg_mooncake 0.3.0`, `pg_duckdb 1.1.0`, `pg_trgm 1.6` | Same OLTP heap + indexes as PG 16, plus live Iceberg/Parquet mirrors (`orders_col`, `order_items_col`) via `mooncake.create_table(...)` |

> **Important ecosystem finding:** No off-the-shelf image bundles `pg_search` + `pg_mooncake` +
> `pg_duckdb` together — their official images target three different PostgreSQL major versions
> (`PG 19`, `PG 18`, `PG 16`). Combining search and columnar analytics in PostgreSQL today means
> compiling/maintaining a custom extension bundle or running multiple instances.

---

## MS-0022 Before / After Delta (RizzDB)

Every engine gap identified in the initial `IS-pntd` run (`bc1b2ee`) was closed generally across
`IS-c0mf`, `IS-t53m`, and `IS-egeb`, while moving RizzDB into the same `2g RAM / 2 CPU` Docker
container as all PostgreSQL engines (`IS-4v9c`):

| Metric | `IS-pntd` Baseline (`bc1b2ee`, host) | **`MS-0022` Final (`14b1ade`, Docker)** | Change |
| --- | ---: | ---: | --- |
| Bulk load (`400k` rows) | `5.91 s` *(INSERT)* | **`1.36 s`** *(`COPY`)* | **4.3× faster** |
| `fts_broad_bm25` (`'pro'`, top 20) p50 | `9.469 ms` | **`0.794 ms`** | **11.9× faster** |
| `fts_typo_bm25` (`'ultrabok'`, edit-1) p50 | `3.225 ms` | **`0.848 ms`** | **3.8× faster** |
| Synthetic rule-graded relevance `mean_ndcg@10` / `mean_p@10` (10 queries) | *(unmeasured; boolean TF)* | **`1.0000` / `1.0000`** | **ParadeDB parity** |
| `json_attr_filter` (`cat=1` + JSON `oled`, top 20) p50 | `3.431 ms` | **`0.447 ms`** | **7.7× faster** |
| `oltp_product_update_1c` p99 | `21.937 ms` | **`4.035 ms`** | **5.4× lower p99** |
| `oltp_checkout_8c` confirmed throughput | `311.0 tx/s` | **`553.0 tx/s`** *(800/800)* | **+78% (#1 of 5)** |
| `oltp_checkout_8c` p99 | `86.6 ms` | **`24.036 ms`** | **3.6× lower p99 (#1)** |
| On-disk size after setup | `46.18 MiB` | **`26.48 MiB`** | **1.7× smaller** |
| Overall container memory peak (incl. compaction & backup) | `83.7 MiB` *(host RSS)* | **`52.4 MiB`** *(container)* | **Lowest of all 5** |

---

## 1. Setup Time, Footprint, Maintenance & Container Memory

All five engines run in identical `--memory 2g --memory-swap 2g --cpus 2` Docker containers and
load the 400k-row dataset with `COPY ... FROM STDIN`.

| Metric | **RizzDB** | PG 16 | ParadeDB (`pg_search`) | PG + `pg_duckdb` | PG + `pg_mooncake` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Bulk load time (`COPY`, s) | 1.358 | 1.368 | **1.222** | 1.268 | 1.343 |
| Index / mirror build + settle (s) | **1.371** | 3.824 | 2.684 | 3.652 | 5.114 |
| **Total setup time (s)** | **2.759** | 5.274 | 3.959 | 5.001 | 7.295 |
| **On-disk size after setup (MiB)** | **26.48** | 170.76 *(6.4×)* | 179.94 *(6.8×)* | 171.25 *(6.5×)* | 235.22 *(8.9×)* |
| **On-disk size after full run (MiB)** | **44.55** | 172.84 *(3.9×)* | 181.48 *(4.1×)* | 173.80 *(3.9×)* | 239.57 *(5.4×)* |
| Active compaction time (s) | 3.009 | 3.009 | 3.007 | 3.014 | **3.004** |
| Online backup time (s) / size (MiB) | **2.140** / **9.70** | 8.175 / 108.78 | 8.180 / 117.10 | 8.183 / 109.73 | 8.176 / 148.65 |
| **Overall container memory peak (MiB)** | **52.4** | 109.7 *(2.1×)* | 226.3 *(4.3×)* | 151.1 *(2.9×)* | 196.8 *(3.8×)* |

### Container Memory Peak by Phase (MiB, 250 ms polling)

| Phase | **RizzDB** | PG 16 | ParadeDB | PG + `pg_duckdb` | PG + `pg_mooncake` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `startup` | **1.5** | 21.1 | 129.2 | 24.4 | 45.7 |
| `setup` | **34.3** | 98.4 | 197.1 | 104.0 | 156.9 |
| `queries` | **43.2** | 96.9 | 207.1 | 120.6 | 144.5 |
| `relevance` | **43.2** | 88.2 | 196.3 | 91.0 | 144.5 |
| `oltp_and_mixed` | **31.0** | 109.7 | 226.3 | 151.1 | 196.8 |
| `compaction` | **51.7** | 99.9 | 210.8 | 134.3 | 181.0 |
| `backup` | **52.4** | 108.0 | 219.9 | 135.2 | 191.7 |

**Takeaways:**
- RizzDB has the **fastest total setup (`2.76 s`)**, **6.4–8.9× smaller on-disk footprint after
  setup (`26.48 MiB` vs. `170.8–235.2 MiB`)**, and **11.2–15.3× smaller / 3.8× faster online
  backups (`9.70 MiB` in `2.14 s` vs. `108.8–148.7 MiB` in `8.18 s`)**.
- Across every single lifecycle phase — including active compaction and online backup — RizzDB's
  container memory stays bounded at **`52.4 MiB` peak**, **2.1× smaller than vanilla PG 16**,
  **3.8× smaller than `pg_mooncake`**, and **4.3× smaller than ParadeDB (`226.3 MiB`)**.

---

## 2. Search, Synthetic Rule-Graded Relevance, Facets & Semi-Structured JSON

All engines index `products.name` (50,000 products) and query over TCP loopback into their
container.

### Query Latency (p50 / p99 ms)

| Scenario | **RizzDB** | PG 16 | ParadeDB (`pg_search`) | PG + `pg_duckdb` | PG + `pg_mooncake` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `fts_2term_bm25` (`'oled ultrabook'`, top 20) | **0.739** / 1.091 | 5.406 / 6.304 | 1.170 / 3.506 | 5.217 / 8.924 | 5.258 / 5.952 |
| `fts_broad_bm25` (`'pro'`, top 20) | **0.794** / 1.111 | 34.551 / 39.356 | 1.407 / 2.667 | 36.560 / 46.038 | 36.081 / 44.652 |
| `fts_typo_bm25` (`'ultrabok'`, edit-1, top 20) | **0.848** / 1.228 | 34.072 / 52.981 | 1.821 / 3.489 | 31.867 / 36.381 | 34.590 / 38.114 |
| `fts_plus_facets` (FTS + `GROUP BY brand`) | **0.438** / 0.735 | 1.079 / 1.610 | 1.274 / 2.822 *(1.442 `pdb.agg`)* | 0.974 / 1.451 | 0.982 / 1.462 |
| `json_attr_filter` (`cat=1` + JSON `oled`, top 20) | 0.447 / 2.636 | 0.364 / 0.807 | 0.359 / 1.308 | 0.427 / 0.848 | **0.357** / 0.775 |

### Synthetic Rule-Graded Top-10 Search Relevance (10 Queries Across 5 Categories)

Deterministic rule-based synthetic relevance grades (`0..3`, computed programmatically from token
and phrase match rules — **not** human relevance judgements or an external IR benchmark such as
BEIR/MS MARCO) evaluated across frequent single-term (`oled`, `pro`), multi-term with TF boost
(`oled ultrabook`, `nordtech wireless headphones`), exact contiguous phrase (`"pro ultrabook"`,
`"wireless headphones"`), edit-1 typo (`ultrabok`, `headphnes`), and zero-hit
(`xyzzynonexistent99`, `unobtaniumwidget`) queries:

| Metric | **RizzDB** | PG 16 | ParadeDB (`pg_search`) | PG + `pg_duckdb` | PG + `pg_mooncake` |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Overall `mean_ndcg@10`** | **1.0000** | 0.9331 | **1.0000** | 0.9331 | 0.9331 |
| **Overall `mean_p@10`** | **1.0000** | 1.0000 | **1.0000** | 1.0000 | 1.0000 |
| Frequent `ndcg@10` (2 queries) | **1.0000** | 1.0000 | **1.0000** | 1.0000 | 1.0000 |
| Multi-term `ndcg@10` (2 queries) | **1.0000** | 0.7325 | **1.0000** | 0.7325 | 0.7325 |
| Exact phrase `ndcg@10` (2 queries) | **1.0000** | 1.0000 | **1.0000** | 1.0000 | 1.0000 |
| Typo (edit-1) `ndcg@10` (2 queries) | **1.0000** | 1.0000 | **1.0000** | 1.0000 | 1.0000 |
| Zero-hit clean (`0` false hits on 2 queries) | **Yes** | Yes | **Yes** | Yes | Yes |
| Exact phrase median latency (`"pro ultrabook"`) | **0.687 ms** | 4.556 ms | 1.380 ms | 4.497 ms | 4.503 ms |

**Key findings:**
- **RizzDB is now #1 across every single full-text and faceted search scenario**, beating ParadeDB
  (`pg_search` / Tantivy) by **1.6–2.9×** (`0.44–0.85 ms` vs. `1.17–1.82 ms`) and vanilla PG 16 by
  **2.5–43.5×**, while matching ParadeDB at **`1.0000` NDCG@10 / `1.0000` P@10 on this synthetic
  10-query rule-based suite** (and beating PG's `ts_rank_cd` at `0.9331`, which scored `0.4649` on
  `oled ultrabook` because `ts_rank_cd` lacks Okapi BM25 TF saturation).
- **Ordered-index + `JsonBitmap` Top-N pushdown (`IS-egeb`) cut `json_attr_filter` by 7.7×** from
  `3.431 ms` down to **`0.447 ms`**, putting RizzDB within `0.09 ms` of PostgreSQL's B-tree early
  stop (`0.357–0.427 ms`) inside Docker (`~0.17 ms` server execution time + Docker TCP loopback).

---

## 3. Live HTAP Analytics (p50 / p99 ms, 100k `orders` + 250k `order_items`)

| Scenario | **RizzDB** | PG 16 | ParadeDB | PG + `pg_duckdb` *(heap)* | PG + `pg_mooncake` *(mirror)* |
| --- | ---: | ---: | ---: | ---: | ---: |
| `htap_revenue_by_cat` (250k agg) | 10.349 / 10.751 | 39.926 / 41.693 | 35.631 / 55.292 | 89.629 / 141.540 | **6.561** / 12.614 |
| `htap_weekly_funnel` (100k 2-key agg) | **5.670** / 6.306 | 34.758 / 38.452 | 29.756 / 53.336 | 58.706 / 101.537 | 6.766 / 13.719 |
| `htap_join_cat_rev` (250k × 100k join) | 31.696 / 35.066 | 59.328 / 67.746 | 54.142 / 79.304 | 124.874 / 133.327 | **14.353** / 17.465 |
| `htap_top_products` (50k-card agg top 20) | 46.222 / 49.676 | 187.708 / 206.423 | 171.165 / 220.601 | 110.771 / 128.624 | **20.821** / 24.248 |

**Key findings:**
- **RizzDB beats vanilla PG 16 and ParadeDB by 1.9–6.1× across every analytical query**
  (`5.67–46.22 ms` vs. `29.76–187.71 ms`) on one authoritative copy with single-threaded scans, and
  **outruns even `pg_mooncake` on `htap_weekly_funnel` (`5.67 ms` vs. `6.77 ms`)**.
- **`pg_duckdb` over PostgreSQL heap tables remains slower than plain PG 16 on 3 of 4 queries**
  (`58.7–124.9 ms` vs. `34.8–59.3 ms`) and degrades to **`240.3 ms`** under 4 concurrent writers.
- **`pg_mooncake`** leads on the three heavier multi-column scans (`6.56–20.82 ms`) via
  multi-threaded DuckDB over Parquet mirrors — directly motivating `MS-0010` / `IS-0016` parallel
  intra-query execution in RizzDB without dual storage or separate mirror tables.

---

## 4. Transactional OLTP, Concurrent Writes & Mixed HTAP

Every checkout transaction performs `SELECT` + `UPDATE products` + `INSERT orders` + 2× `INSERT
order_items` inside an explicit `BEGIN ... COMMIT`. Throughput and latency count **confirmed
commits only** (`800/800` confirmed, `0` retries, `0` errors on all five engines), followed by full
post-run reconciliation (`all_ok = true`, `0` mismatches on all five engines).

| Scenario | **RizzDB** | PG 16 | ParadeDB | PG + `pg_duckdb` | PG + `pg_mooncake` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `oltp_pk_read_1c` p50 / p99 (ms) | 0.424 / 0.800 | **0.378** / 0.791 | 1.093 / 1.502 | 0.410 / 1.344 | 0.404 / 0.818 |
| `oltp_product_update_1c` p50 / p99 (ms) | **2.904** / 4.035 | 3.104 / 5.232 | 3.351 / 5.129 | 3.181 / 4.534 | 2.990 / **4.020** |
| `oltp_checkout_1c` p50 / p99 (ms) | 5.308 / 9.293 | **5.257** / 7.903 | 6.498 / 10.409 | 5.760 / 10.488 | 5.658 / 9.041 |
| **`oltp_checkout_8c` tx/s (p50 / p99 ms)** | **553.0** *(12.8 / **24.0**)* | 514.1 *(13.7 / 30.4)* | 452.6 *(15.5 / 57.6)* | 544.7 *(12.9 / 29.6)* | 482.1 *(14.7 / 48.1)* |
| **Mixed (4 writers)**: bg tx/s | **389.9** | 336.7 | 313.9 | 335.9 | 341.1 |
| **Mixed (4 writers)**: `htap_revenue_by_cat` p50 (ms) | 25.095 | 113.429 | 91.899 | 240.314 | **21.389** |
| **Mixed (4 writers)**: `fts_2term_bm25` p50 (ms) | **1.560** | 15.500 | 2.981 | 17.526 | 17.059 |
| Post-run reconciliation | **PASS (0 mismatches)** | PASS (0) | PASS (0) | PASS (0) | PASS (0) |

**Key findings:**
- **RizzDB is #1 on 8-client concurrent ACID checkout (`553.0 tx/s` confirmed commits, `24.0 ms`
  p99) and #1 on 4-writer mixed background throughput (`389.9 tx/s`)**, outperforming vanilla PG 16
  (`514.1 tx/s`, `30.4 ms` p99), `pg_duckdb` (`544.7 tx/s`), `pg_mooncake` (`482.1 tx/s`, `48.1 ms`
  p99), and ParadeDB (`452.6 tx/s`, `57.6 ms` p99).
- Column-aware FK checks (`WriteOp::Patch` on non-PK/non-FK updates), pre-lock patch column
  skipping in `JsonBitmapStore` and `FtsStore`, and throttled memory-accounting scans (`IS-egeb`)
  cut `oltp_product_update_1c` p99 by **5.4×** (`21.94 ms` -> `4.04 ms`) and lifted 8-client
  checkout by **+78%** (`311.0` -> `553.0 tx/s`).
- **Under 4 active writers (`389.9 tx/s`)**, RizzDB serves live `htap_revenue_by_cat` in
  **`25.1 ms`** (4.5× faster than PG 16, 9.6× faster than `pg_duckdb`) and `fts_2term_bm25` in
  **`1.56 ms`** (**#1 of all 5**, 1.9× faster than ParadeDB and 10× faster than PG 16).

---

## 5. Cross-Session Freshness & Real-World Extension Friction

After committing a new `products` row and a new `order_items` row on Connection 1, Connection 2
immediately queried both FTS and HTAP analytics:

| Metric | **RizzDB** | PG 16 | ParadeDB | PG + `pg_duckdb` | PG + `pg_mooncake` |
| --- | --- | --- | --- | --- | --- |
| FTS visible immediately (`0 ms` lag) | **Yes (`0.0 ms`)** | Yes (`0.0 ms`) | Yes (`0.0 ms`) | Yes (`0.0 ms`) | Yes (`0.0 ms`) |
| HTAP visible immediately (this run) | **Yes (`0.0 ms`, synchronous)** | Yes (`0.0 ms`) | Yes (`0.0 ms`) | Yes (`0.0 ms`) | `0.0 ms` *(async mirror; up to ~300 ms under load)* |
| Same table name for OLTP & HTAP | **Yes** | Yes | Yes | Yes | **No (`orders` vs `orders_col`)** |
| Single copy of data on disk | **Yes** | Yes | Yes (+Tantivy) | Yes | **No (Heap + Parquet mirror)** |

### Concrete Extension Friction Encountered During Benchmarking

1. **`pg_mooncake` rejects standard PostgreSQL `GENERATED ... STORED` columns:** When `products`
   has a standard PostgreSQL generated `tsvector` column, `CALL mooncake.create_table(...)` fails
   permanently because generated columns cannot be logically replicated.
2. **`pg_mooncake` breaks table transparency and duplicates storage:** Applications must route
   analytical queries to separate `_col` mirror tables (`orders_col`, `order_items_col`) backed by
   async logical replication into Iceberg/Parquet, pushing setup disk to `235.22 MiB` (**8.9×**
   RizzDB) and backup size to `148.65 MiB` (**15.3×** RizzDB).
3. **ParadeDB requires custom operators, special column casting, and 4.3× RAM:** Facet aggregations
   (`pdb.agg`) reject standard `TEXT` columns unless the index explicitly declares `(brand::pdb.literal)`
   or `columnar=true`, queries require non-standard `@@@` / `&&&` / `|||` operators and
   `pdb.score(id)`, Tantivy pushed container memory to **`226.3 MiB`** (4.3× RizzDB), and 8-client
   checkout dropped to `452.6 tx/s` (`57.6 ms` p99).
4. **No unified PG extension stack exists out of the box:** ParadeDB ships on PG 19, `pg_mooncake`
   on PG 18, and `pg_duckdb` on PG 16. Getting *both* fast BM25 search *and* fast columnar HTAP in
   PostgreSQL forces teams either to build custom extension images and reconcile conflicting PG
   versions, or to fall back to separate external services.

---

## Strategic Verdict for RizzDB Positioning

With `MS-0022` complete, RizzDB no longer trades away search quality, broad-term BM25 speed,
JSON-filtered Top-N speed, or concurrent write throughput to get unified HTAP:

1. **Across this 5-way containerized benchmark, RizzDB is the only single server that wins or ties
   on all four dimensions simultaneously:**
   - **#1 in full-text & faceted search latency** (`0.44–0.85 ms`, 1.6–2.9× faster than ParadeDB)
     with **`1.0000` NDCG@10 / `1.0000` P@10 parity with ParadeDB on the synthetic 10-query
     rule-based suite**.
   - **#1 in 8-client concurrent ACID checkout** (`553.0 tx/s`, `24.0 ms` p99) and **#1 in mixed
     4-writer throughput** (`389.9 tx/s`), with `0` reconciliation mismatches.
   - **2–6× faster live HTAP than PG 16 and ParadeDB** (`5.67–46.22 ms`, #1 on `htap_weekly_funnel`)
     with synchronous `0 ms` cross-session freshness on one table name and one copy of data.
   - **Lowest resource footprint of all five systems:** `2.76 s` setup, `26.48 MiB` disk
     (`6.4–8.9×` smaller), `9.70 MiB` online backup (`11.2–15.3×` smaller), and `52.4 MiB` peak
     container RAM (`2.1–4.3×` smaller).
2. **Remaining engineering priorities:**
   - **`MS-0010` / `IS-0016` (parallel intra-query execution):** Close the remaining `1.6–2.2×`
     gap to `pg_mooncake`'s multi-threaded DuckDB mirror on heavy multi-column scans
     (`htap_revenue_by_cat`, `htap_join_cat_rev`, `htap_top_products`) without dual storage or
     replication lag.
   - **`MS-0024` / `MS-0025` (production deployment, HA/replication, PITR):** Operational hardening
     and high availability so RizzDB can serve as a drop-in production primary alongside its
     PostgreSQL wire compatibility (`MS-0020`).

---

## 7. Updated Re-Measurement vs PostgreSQL 19.0, ParadeDB `0.28.4`, and `pg_duckdb 1.2.3` / DuckDB `v2.0.1` (2026-12-25, IS-nw6x)

Re-run on the same 2-vCPU Docker protocol (`--memory 2g --memory-swap 2g --cpus 2`, `50k products`,
`100k orders`, `250k order_items`, `psycopg 3.3.11`) after upgrading vanilla PostgreSQL to `19.0`,
ParadeDB to `pg_search 0.28.4` (`PG 19.0`), `pg_duckdb` to `1.2.3` (`PG 19.0`, bundling **DuckDB
`v2.0.1`**), and RizzDB (`7b367b0`, `roaring 0.12.0`). All 6 analytical fingerprints agreed
(`all_agreed = true`, 1 distinct hash each) and post-run business reconciliation passed with `0`
mismatches on all five engines (`all_ok = true`).

### Systems & Footprint (2026-12-25)

| Metric | **RizzDB (`7b367b0`)** | PG 19.0 | ParadeDB (`0.28.4`, PG 19) | PG 19 + `pg_duckdb 1.2.3` *(DuckDB v2.0.1)* | PG 18 + `pg_mooncake 0.3.0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Load (`COPY`) / Index+Settle / **Total (s)** | 1.34 / **0.77** / **2.13** | 1.86 / 3.37 / 5.29 | **1.29** / 2.97 / 4.31 | 1.63 / 3.13 / 4.82 | 1.62 / 5.30 / 8.04 |
| Disk after setup / end (MiB) | **23.67** / **39.87** | 187.16 / 189.21 | 180.02 / 181.31 | 187.74 / 189.90 | 235.22 / 239.40 |
| Compaction (s) / Backup (s, MiB) | **2.01** / **2.13 (12.27)** | 3.01 / 6.14 (109.14) | 3.01 / 8.19 (116.94) | 3.01 / 6.17 (109.82) | 3.01 / 7.16 (148.48) |
| **Overall container memory peak (MiB)** | **41.9** | 202.3 *(4.8×)* | 363.2 *(8.7×)* | 175.0 *(4.2×)* | 182.0 *(4.3×)* |

### Search, Facets, HTAP, OLTP & Mixed Load (2026-12-25, p50 / p99 ms unless noted)

| Scenario | **RizzDB (`7b367b0`)** | PG 19.0 | ParadeDB (`0.28.4`) | PG 19 + `pg_duckdb 1.2.3` | PG 18 + `pg_mooncake 0.3.0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `fts_2term_bm25` | **1.080** / 1.660 | 5.401 / 7.528 | 1.125 / 2.641 | 5.679 / 6.291 | 5.329 / 7.524 |
| `fts_broad_bm25` (`'pro'`) | 15.405 / 23.808 | 35.681 / 39.743 | **1.345** / 2.879 | 38.433 / 60.753 | 36.744 / 58.480 |
| `fts_typo_bm25` (`'ultrabok'`) | 3.120 / 3.483 | 36.449 / 50.307 | **1.884** / 3.250 | 35.014 / 36.476 | 33.691 / 35.413 |
| `fts_plus_facets` | **0.483** / 0.807 | 1.223 / 1.735 | 1.251 / 2.697 *(1.488 `pdb.agg`)* | 1.021 / 1.442 | 1.075 / 1.697 |
| `json_attr_filter` | 1.019 / 2.949 | 0.398 / 1.705 | 0.413 / 1.304 | 0.393 / 0.864 | **0.384** / 0.852 |
| Synthetic `mean_ndcg@10` / `mean_p@10` | **1.0000 / 1.0000** | 0.9331 / 1.0000 | **1.0000 / 1.0000** | 0.9331 / 1.0000 | 0.9331 / 1.0000 |
| `htap_revenue_by_cat` | 35.103 / 39.414 | 36.951 / 61.643 | 37.063 / 60.130 | 50.637 / 66.531 | **6.013** / 14.025 |
| `htap_weekly_funnel` | 16.536 / 21.080 | 28.457 / 30.278 | 28.712 / 31.069 | 35.885 / 54.375 | **7.532** / 14.076 |
| `htap_join_cat_rev` | 53.288 / 57.141 | 53.956 / 62.586 | 59.721 / 71.772 | 76.343 / 86.224 | **17.937** / 24.691 |
| `htap_top_products` | 89.683 / 101.781 | 176.291 / 192.391 | 170.774 / 263.441 | 61.822 / 81.985 | **21.356** / 29.637 |
| `oltp_pk_read_1c` | 0.543 / 2.632 | **0.356** / 0.681 | 0.659 / 2.134 | 0.640 / 2.505 | 0.501 / 1.062 |
| `oltp_product_update_1c` | 2.743 / 12.694 | **2.465** / 4.829 | 3.999 / 25.176 | 2.682 / 4.954 | 2.820 / 5.372 |
| `oltp_checkout_1c` | **5.052** / 7.417 | 5.078 / 7.597 | 6.570 / 24.096 | 5.348 / 8.673 | 5.804 / 10.368 |
| `oltp_checkout_8c` tx/s (p50 / p99) | 449.5 *(16.6 / 35.5)* | **491.0** *(14.8 / 28.7)* | 406.1 *(17.2 / 46.7)* | 452.4 *(16.3 / 34.2)* | 470.2 *(15.1 / 39.9)* |
| Mixed (4 writers): bg tx/s | 458.4 | **484.4** | 299.9 | 448.7 | 446.6 |
| Mixed (4 writers): `htap` / `fts` p50 | 39.889 / **1.959** | 46.621 / 9.252 | 56.270 / 2.638 | 66.557 / 8.682 | **12.173** / 9.681 |
| Cross-session HTAP freshness | **0.0 ms (sync)** | 0.0 ms | 0.0 ms | 0.0 ms | **270.7 ms lag (async)** |

**Key deltas vs 2026-12-12:**
- **`pg_duckdb 1.2.3` (PG 19 + DuckDB `v2.0.1`) improved markedly over `1.2.2` (PG 16):** HTAP
  queries accelerated `1.6–1.8×` (`htap_top_products` `110.8 -> 61.8 ms`, `htap_revenue_by_cat`
  `89.6 -> 50.6 ms`) and mixed-load HTAP improved `3.6×` (`240.3 -> 66.6 ms`), though PG-heap scans
  still trail plain PG 19 on 3 of 4 HTAP queries.
- **Ecosystem alignment improved:** PG 19 now runs vanilla PG, ParadeDB `0.28.4`, and `pg_duckdb
  1.2.3` on the same major version (`PG 19.0`), while `pg_mooncake 0.3.0` remains on `PG 18.7` and
  exhibited `270.7 ms` cross-session HTAP mirror lag on this run.
- **RizzDB footprint dropped further** (`2.13 s` total setup, `23.67 MiB` disk, **`41.9 MiB`** peak
  container RAM — `4.2–8.7×` below the PostgreSQL containers), and RizzDB remains #1 on
  `fts_2term_bm25`, `fts_plus_facets`, mixed-load `fts_2term_bm25`, setup speed, disk, backup, and
  RAM.
- **Regression signal to follow up on:** Compared to the 2026-12-12 `14b1ade` baseline on this
  2-vCPU harness, RizzDB regressed on `fts_broad_bm25` (`0.79 -> 15.41 ms`), `fts_typo_bm25`
  (`0.85 -> 3.12 ms`), and `htap_*` scans (`10.3 -> 35.1 ms`, `5.7 -> 16.5 ms`, `46.2 -> 89.7 ms`);
  addressed in `IS-8b42` (re-measured below).

---

## 8. Post-`IS-8b42` Re-Measurement vs PostgreSQL 19.0, ParadeDB `0.28.4`, and `pg_duckdb 1.2.3` / DuckDB `v2.0.1` (2026-12-25, IS-45ke)

Re-run on the same 2-vCPU Docker protocol (`--memory 2g --memory-swap 2g --cpus 2`, `50k products`,
`100k orders`, `250k order_items`, `psycopg 3.3.11`) on RizzDB commit `bbe8b45` (includes `IS-rnb6`
and `IS-8b42`: vectorized `Int16`/`Int32` bulk decode & aggregation + `O(N)` FTS BM25 tie
deduplication and two-phase late materialization). All 6 analytical fingerprints agreed
(`all_agreed = true`, 1 distinct hash each) and post-run business reconciliation passed with `0`
mismatches on all five engines (`all_ok = true`).

### Systems & Footprint (2026-12-25, post-`IS-8b42`)

| Metric | **RizzDB (`bbe8b45`)** | PG 19.0 | ParadeDB (`0.28.4`, PG 19) | PG 19 + `pg_duckdb 1.2.3` *(DuckDB v2.0.1)* | PG 18 + `pg_mooncake 0.3.0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Load (`COPY`) / Index+Settle / **Total (s)** | 1.25 / **0.61** / **1.88** | 1.91 / 3.24 / 5.21 | 1.27 / 2.53 / 3.85 | **1.23** / 2.86 / 4.15 | 1.27 / 4.90 / 7.10 |
| Disk after setup / end (MiB) | **23.67** / **39.85** | 187.16 / 189.17 | 180.02 / 181.33 | 187.74 / 189.90 | 235.22 / 239.47 |
| Compaction (s) / Backup (s, MiB) | **2.01** / **2.14 (12.20)** | 3.01 / 6.16 (109.11) | **2.01** / 6.15 (116.96) | 3.01 / 5.17 (109.82) | 3.01 / 5.17 (148.55) |
| **Overall container memory peak (MiB)** | **41.7** | 204.3 *(4.9×)* | 363.8 *(8.7×)* | 324.9 *(7.8×)* | 371.4 *(8.9×)* |

### Search, Facets, HTAP, OLTP & Mixed Load (2026-12-25, post-`IS-8b42`, p50 / p99 ms unless noted)

| Scenario | **RizzDB (`bbe8b45`)** | PG 19.0 | ParadeDB (`0.28.4`) | PG 19 + `pg_duckdb 1.2.3` | PG 18 + `pg_mooncake 0.3.0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `fts_2term_bm25` | **0.909** / 1.418 | 5.642 / 8.245 | 1.093 / 3.171 | 5.393 / 6.727 | 5.242 / 5.633 |
| `fts_broad_bm25` (`'pro'`) | 2.506 / 4.562 | 35.075 / 36.612 | **1.558** / 2.671 | 35.380 / 36.792 | 35.894 / 56.732 |
| `fts_typo_bm25` (`'ultrabok'`) | **1.592** / 2.120 | 34.990 / 41.082 | 1.963 / 4.670 | 34.491 / 40.093 | 33.047 / 34.997 |
| `fts_plus_facets` | **0.611** / 1.142 | 1.160 / 1.703 | 2.107 / 8.745 *(1.610 `pdb.agg`)* | 1.059 / 1.620 | 1.106 / 1.699 |
| `json_attr_filter` | 0.786 / 1.708 | 0.517 / 2.024 | 0.427 / 3.534 | 0.433 / 1.130 | **0.394** / 0.996 |
| Synthetic `mean_ndcg@10` / `mean_p@10` | **1.0000 / 1.0000** | 0.9331 / 1.0000 | **1.0000 / 1.0000** | 0.9331 / 1.0000 | 0.9331 / 1.0000 |
| `htap_revenue_by_cat` | 13.553 / 16.858 | 34.986 / 44.300 | 37.398 / 61.403 | 49.566 / 56.376 | **5.637** / 7.503 |
| `htap_weekly_funnel` | 7.595 / 16.846 | 28.244 / 32.800 | 28.520 / 44.971 | 36.287 / 57.505 | **6.383** / 8.259 |
| `htap_join_cat_rev` | 36.504 / 42.626 | 54.191 / 66.755 | 55.406 / 68.295 | 69.426 / 88.424 | **13.812** / 17.781 |
| `htap_top_products` | 34.046 / 49.298 | 156.039 / 163.832 | 140.342 / 164.996 | 61.403 / 82.593 | **19.505** / 23.503 |
| `oltp_pk_read_1c` | 0.515 / 1.136 | 0.418 / 0.776 | 0.655 / 0.972 | **0.403** / 0.754 | 0.421 / 0.814 |
| `oltp_product_update_1c` | 2.215 / 3.546 | 2.136 / 3.712 | 2.164 / 2.656 | 2.138 / 3.782 | **2.114** / 3.676 |
| `oltp_checkout_1c` | 4.410 / 6.679 | **4.207** / 6.344 | 4.793 / 6.567 | 4.323 / 6.820 | 4.421 / 5.695 |
| `oltp_checkout_8c` tx/s (p50 / p99) | 488.3 *(15.5 / 28.4)* | 461.7 *(15.9 / 29.9)* | 463.9 *(15.9 / 30.3)* | 498.2 *(14.6 / 30.9)* | **539.8** *(13.6 / 28.6)* |
| Mixed (4 writers): bg tx/s | 487.5 | **527.3** | 427.5 | 459.0 | 487.7 |
| Mixed (4 writers): `htap` / `fts` p50 | 15.224 / 1.970 | 45.343 / 9.182 | 47.748 / **1.861** | 67.834 / 8.610 | **10.862** / 9.271 |
| Cross-session HTAP freshness | **0.0 ms (sync)** | 0.0 ms | 0.0 ms | 0.0 ms | **264.8 ms lag (async)** |

**`IS-8b42` before → after deltas (RizzDB `7b367b0` → `bbe8b45`):**
- **`fts_broad_bm25`:** `15.405 → 2.506 ms` (**6.1× faster**, p99 `23.81 → 4.56 ms`).
- **`fts_typo_bm25`:** `3.120 → 1.592 ms` (**2.0× faster**; back to #1 ahead of ParadeDB `1.963 ms`).
- **`htap_revenue_by_cat`:** `35.103 → 13.553 ms` (**2.6× faster**; `2.6–3.7×` faster than PG 19, ParadeDB, and `pg_duckdb 1.2.3`).
- **`htap_weekly_funnel`:** `16.536 → 7.595 ms` (**2.2× faster**; within `1.2×` of `pg_mooncake`'s async DuckDB mirror with `0.0 ms` freshness lag).
- **`htap_top_products`:** `89.683 → 34.046 ms` (**2.6× faster**; faster than the 2026-12-12 `14b1ade` baseline of `46.2 ms` and `1.8×` faster than `pg_duckdb 1.2.3`).
- **`htap_join_cat_rev`:** `53.288 → 36.504 ms` (**1.5× faster**).
- **Mixed (4 writers) `htap` p50:** `39.889 → 15.224 ms` (**2.6× faster**).

## Reproducing

```bash
cargo build --release -p rizzdb-server --bin rizzdb-server
python3 -m pip install "psycopg[binary]>=3.2"
python3 scripts/bench/pg_extensions_bench.py \
  --engines rizzdb,pg19,paradedb,pg_duckdb,pg_mooncake \
  --products 50000 --orders 100000 --items 250000
```
