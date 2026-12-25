# Cross-DB E-Shop Domain Benchmark Results (MS-0013, IS-0132)

Reproducible comparison of the complete e-shop domain workload (storefront catalog + PDP
reviews + hot-SKU ACID checkout + order fulfillment + inventory restock + review submission +
live zero-ETL admin HTAP dashboard) across **RizzDB over pgwire (`psycopg` v3)**,
**PostgreSQL** (PG 19.0 on 2026-12-25; PG 16.16 on 2026-12-06), and **SQLite 3.46.1 (WAL,
`synchronous=FULL`)**, instrumented with live OTLP export to `rizzdb-otel`.

## 3-Way CI Run vs PostgreSQL 19.0 (GitHub Actions `ubuntu-latest`, 2026-12-25, IS-nw6x)

- **Workflow / Run:** `E-Shop Cross-DB Benchmark` (`.github/workflows/eshop-crossdb.yml`), run
  `51833345505`, commit `f8dfd20` (`products=2000`, `users=2000`, `orders=6000`, `ops=200`)
- **Cross-engine agreement:** `results_agree = true` — identical pre-run fingerprint SHA-256
  `aea41e9201e7a02f` and post-run fingerprint `6a160cc233168113` across all three engines.

### Engine Versions & Seed Time (2026-12-25)

| Engine | Configuration | Seed + Index Time (ms) | Pre / Post Fingerprint |
| --- | --- | ---: | --- |
| **RizzDB (pgwire)** | `rizzdb-server` release (`roaring 0.12`), `psycopg3`, Sync WAL, column-primary tables | **2,387.0** | `aea41e9201e7a02f` / `6a160cc233168113` |
| **PostgreSQL 19.0** | `postgres:19` (`Debian 19.0-2.pgdg13+1`), `psycopg3`, `synchronous_commit=on`, TCP loopback | 5,350.9 | `aea41e9201e7a02f` / `6a160cc233168113` |
| **SQLite 3.46.1** | in-process `sqlite3`, `journal_mode=WAL`, `synchronous=FULL` | 263.4 | `aea41e9201e7a02f` / `6a160cc233168113` |

### Per-Scenario Latency (p50 / p99 ms) and Throughput (op/s) (2026-12-25)

| Scenario | RizzDB pgwire p50 / p99 (op/s) | PostgreSQL 19.0 p50 / p99 (op/s) | SQLite WAL p50 / p99 (op/s) | RizzDB vs PG 19 (p50) |
| --- | ---: | ---: | ---: | ---: |
| `catalog_filter` | 0.269 / 0.360 (3,598 op/s) | **0.263 / 0.384 (3,784 op/s)** | 0.025 / 0.059 (34,614 op/s) | 0.98x *(near parity)* |
| `pdp_and_reviews` | **0.430 / 0.552 (2,411 op/s)** | 0.495 / 0.544 (2,012 op/s) | 0.028 / 0.054 (34,650 op/s) | **1.15x faster** |
| `checkout_hot_sku` | **0.710 / 1.043 (1,319 op/s)** | 1.316 / 1.621 (759 op/s) | 0.187 / 1.312 (3,481 op/s) | **1.85x faster** |
| `order_fulfillment` | **0.483 / 1.467 (1,757 op/s)** | 0.822 / 2.824 (1,177 op/s) | 0.140 / 0.589 (6,676 op/s) | **1.70x faster** |
| `inventory_restock` | **0.638 / 0.998 (1,594 op/s)** | 0.861 / 1.125 (1,169 op/s) | 0.126 / 0.158 (7,577 op/s) | **1.35x faster** |
| `review_submit` | **1.074 / 2.040 (968 op/s)** | 1.179 / 1.449 (835 op/s) | 0.172 / 0.297 (5,423 op/s) | **1.10x faster** |
| `admin_htap_dashboard` | **1.041 / 1.331 (950 op/s)** | 3.226 / 4.069 (305 op/s) | 5.506 / 6.466 (181 op/s) | **3.10x faster** (5.29x vs SQLite) |

**Highlights vs PostgreSQL 19.0:** RizzDB leads PostgreSQL 19.0 on 6 of 7 scenarios (`1.10x–1.85x`
on transactional workflows, `3.10x` on `admin_htap_dashboard`, and `2.24x` faster seeding) and
closed `catalog_filter` from `0.33x` (2026-12-06) to near parity (`0.269 ms` vs `0.263 ms`, `0.98x`,
with lower p99 `0.360` vs `0.384 ms`).

---

## Historical Baseline: 3-Way CI Run vs PostgreSQL 16.16 (GitHub Actions `ubuntu-latest`, 2026-12-06)

- **Workflow / Run:** `E-Shop Cross-DB Benchmark` (`.github/workflows/eshop-crossdb.yml`), run
  `47717379755`, commit `afb51c8` (`products=2000`, `users=2000`, `orders=6000`, `ops=200`)
- **Cross-engine agreement:** `results_agree = true` — identical fingerprint SHA-256
  `d1a2f1f088e4d0e3` across all three engines (`catalog_top10_ids`, `orders_by_status`,
  `revenue_by_category`, `low_stock_count`).
- **OTLP collector verification:** `rizzdb-otel` received the benchmark trace and per-scenario
  gauge metrics over `/v1/traces` and `/v1/metrics` during the run.

### Engine Versions & Seed Time

| Engine | Configuration | Seed + Index Time (ms) | Fingerprint SHA-256 |
| --- | --- | ---: | --- |
| **RizzDB (pgwire)** | `rizzdb-server` release, `psycopg3`, Sync WAL, column-primary operational tables | **1,613.7** | `d1a2f1f088e4d0e3` |
| **PostgreSQL 16.16** | `postgres:16` (`Debian 16.16-1.pgdg13+1`), `psycopg3`, `synchronous_commit=on`, TCP loopback | 3,296.0 | `d1a2f1f088e4d0e3` |
| **SQLite 3.46.1** | in-process `sqlite3`, `journal_mode=WAL`, `synchronous=FULL` | 191.4 | `d1a2f1f088e4d0e3` |

### Per-Scenario Latency (p50 / p99 ms) and Throughput (op/s)

| Scenario | RizzDB pgwire p50 / p99 (op/s) | PostgreSQL 16 p50 / p99 (op/s) | SQLite WAL p50 / p99 (op/s) | RizzDB vs PG (p50) |
| --- | ---: | ---: | ---: | ---: |
| `catalog_filter` | 0.391 / 0.996 (2,404 op/s) | 0.129 / 0.300 (7,201 op/s) | 0.021 / 0.048 (38,809 op/s) | 0.33x |
| `pdp_and_reviews` | **0.218 / 0.270 (4,528 op/s)** | 0.357 / 0.476 (2,840 op/s) | 0.022 / 0.039 (43,258 op/s) | **1.64x faster** |
| `checkout_hot_sku` | **0.543 / 0.766 (1,790 op/s)** | 0.898 / 1.182 (1,232 op/s) | 0.105 / 0.827 (6,223 op/s) | **1.65x faster** |
| `order_fulfillment` | **0.314 / 0.557 (2,937 op/s)** | 0.588 / 0.757 (1,930 op/s) | 0.084 / 0.232 (11,145 op/s) | **1.87x faster** |
| `inventory_restock` | **0.373 / 0.415 (2,673 op/s)** | 0.490 / 0.782 (1,892 op/s) | 0.075 / 0.098 (12,682 op/s) | **1.31x faster** |
| `review_submit` | **0.656 / 0.940 (1,505 op/s)** | 1.012 / 1.173 (1,079 op/s) | 0.097 / 0.195 (9,756 op/s) | **1.54x faster** |
| `admin_htap_dashboard` | **0.992 / 1.293 (1,001 op/s)** | 3.685 / 4.549 (269 op/s) | 4.660 / 5.307 (214 op/s) | **3.71x faster** (4.70x vs SQLite) |

## Key Observations

1. **RizzDB over TCP pgwire outperforms PostgreSQL on 6 of 7 domain scenarios** (`1.10x–1.85x` vs
   PG 19.0; `1.31x–1.87x` vs PG 16.16) and is `2.0x–2.2x` faster at initial seeding.
2. **Zero-ETL HTAP advantage:** On `admin_htap_dashboard` (live order funnel, category revenue
   join, carrier counts, and low-stock SKU count running immediately after OLTP mutations on the
   same database), RizzDB (`1.041 ms` p50) is **3.10x faster than PostgreSQL 19.0** and
   **5.29x faster than in-process SQLite** thanks to column-primary storage and bitmap/ordered
   secondary indexes.
3. **Asymmetries stated:** SQLite runs in-process (zero TCP/pgwire round-trip overhead) on a
   single connection, whereas RizzDB and PostgreSQL both pay TCP loopback + `psycopg` v3 wire
   serialization on every statement.

## Reproducing Locally or in CI

```bash
# Local 2-way (RizzDB pgwire vs SQLite WAL) with live OTLP collector:
cargo build --release -p rizzdb-server --bin rizzdb-server
cargo build --release --manifest-path experimental/Cargo.toml -p rizzdb-otel --bin rizzdb-otel
python3 scripts/bench/eshop_crossdb.py --engines rizzdb-pgwire,sqlite

# Full 3-way (RizzDB pgwire vs PostgreSQL 19 vs SQLite WAL) via GitHub Actions:
gh workflow run eshop-crossdb.yml --ref main
```
