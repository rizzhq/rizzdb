# Phase 57 — Strict Memory Bounds & 1,000,000 Products in 512 MiB RAM (ISS-0012)

- **Status:** Done (2026-12-01)
- **Roadmap item:** ISS-0012 (memory/row-cache bounds, checkpoint/WAL reclamation, index-build wait, and 1M-product 512 MiB RAM proof; remaining LSM open-fd cache, catch-up & format caps split into ISS-0031)
- **Goal:** Prove and ship RizzDB running **1,000,000 e-shop products** (with 25 secondary indexes, disjunctive roaring-bitmap faceting, native BM25 FTS, and transactional OLTP orders) comfortably inside **512 MiB RAM** (`VmRSS` + `VmHWM` < 512 MiB).

## Scope

1. **`rizzdb` facade (`crates/rizzdb/src/lib.rs`):**
   - Exposed `DatabaseConfig::row_cache_bytes: Option<u64>` (wired to `cfg.lsm.row_cache_bytes`) alongside `memory_budget`.
   - Exposed `Database::checkpoint(&self) -> Result<()>` (`Engine::checkpoint_flushing`) and `Database::wait_indexes_ready(&self, table, timeout) -> Result<bool>` (`Engine::wait_for_index`).
2. **`rizzdb-demo-shop` (`seed.rs`, `shop.rs`, `main.rs`):**
   - Configured `open_or_create` with 512 MiB-safe cache caps (`memory_budget = 96 MiB`, `row_cache_bytes = 16 MiB`).
   - Added `Scale::Xl` (`--scale xl` / `--scale 1m`: **1,000,000 products**, 20,000 users, 50,000 orders, ~125,000 order_items, ~155,000 event marks).
   - Deferred secondary index creation until post-load (`ensure_tables` → insert → `ensure_indexes` → `wait_indexes_ready` → `checkpoint`), added ordered rating indexes (`idx_products_rating_ord`, `idx_products_cat_rating`), and used `rating_tenths DESC` as default catalog sort.
   - Built `FtsIndex` in bounded 25,000-row PK chunks, omitted high-cardinality SKUs from the inverted vocabulary (dropping 1M-doc FTS RAM from `186 MiB` → `39.4 MiB`, vocab `2,000,416` → `407`), and replaced `WHERE id IN (...)` with prepared `WHERE id = $1` PK point lookups.

## Outcome (Measured on 1,000,000 Products, `--release`)

| Metric | Measured (`1,000,000` products) | Budget / Notes |
| --- | --- | --- |
| Seed wall time (`--scale 1m --seed-only`) | `124.6 s` (25 indexes built + checkpointed) | Peak seed RSS: **`169.8 MiB`** |
| On-disk DB size (`du -sh`) | **`135 MiB`** | Column-primary `products` + 25 indexes + orders + events |
| Cold-open + 1M-doc `FtsIndex` build | `31.5 s` | `VmRSS = 215.4 MiB` (`FtsIndex`: `39.4 MiB`, `407` vocab terms) |
| Live `VmRSS` after all 8 endpoints | **`381.6 MiB`** | Under `512 MiB` |
| Peak `VmHWM` across all 8 endpoints | **`419.4 MiB`** | **93 MiB headroom under `512 MiB` Cloud Run limit** |
| `/api/suggest?q=wifi` (1M products) | **`4.0 ms`** | Roaring FTS + prepared PK lookups (down from `1,263 ms`) |
| `/api/products?q=nordtch` (1M typo, 170k hits) | **`56.2 ms`** | Damerau-Levenshtein ≤ 1 + BM25 + PK lookups (down from `14,665 ms`) |
| `/api/products?q=wifi` (1M, 86k hits) | **`913.0 ms`** | Hyphen folding (`Wi-Fi 7`) + BM25 (down from `15,100 ms`) |
| `/api/analytics` (1M products + 50k orders + 12×8 cohorts) | `1,643.5 ms` | Columnar hash join + EventStore cohorts |

- Split remaining ISS-0012 robustness items (LSM open-fd cap, index catch-up work/time bound, WAL tail trim on backup, manifest/bitmap/row-group format caps) into ISS-0031.

