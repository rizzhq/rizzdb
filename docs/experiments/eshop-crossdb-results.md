# Cross-DB E-Shop Domain Benchmark Results (MS-0013, ISS-0132)

Reproducible comparison of the complete e-shop domain workload (storefront catalog + PDP
reviews + hot-SKU ACID checkout + order fulfillment + inventory restock + review submission +
live zero-ETL admin HTAP dashboard) across **RizzDB over pgwire (`psycopg` v3)**,
**PostgreSQL 16.16**, and **SQLite 3.46.1 (WAL, `synchronous=FULL`)**, instrumented with live
OTLP export to `rizzdb-otel`.

## 3-Way CI Run (GitHub Actions `ubuntu-latest`, 2026-12-06)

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

1. **RizzDB over TCP pgwire outperforms PostgreSQL 16 on 6 of 7 domain scenarios** (1.31x–1.87x
   lower median latency on PDP+reviews and every transactional OLTP workflow, and 2.04x faster
   initial seeding).
2. **Zero-ETL HTAP advantage:** On `admin_htap_dashboard` (live order funnel, category revenue
   join, carrier counts, and low-stock SKU count running immediately after OLTP mutations on the
   same database), RizzDB (`0.992 ms` p50, `1,001 op/s`) is **3.71x faster than PostgreSQL 16**
   and **4.70x faster than in-process SQLite** thanks to column-primary storage and bitmap/ordered
   secondary indexes.
3. **Asymmetries stated:** SQLite runs in-process (zero TCP/pgwire round-trip overhead) on a
   single connection, whereas RizzDB and PostgreSQL both pay TCP loopback + `psycopg` v3 wire
   serialization on every statement. On `catalog_filter`, PostgreSQL's composite B-tree index
   `(category_id, brand, in_stock, rating_tenths, id)` satisfies the filter and sort in one tree
   probe, whereas RizzDB intersects bitmap/ordered indexes across separate structures.

## Reproducing Locally or in CI

```bash
# Local 2-way (RizzDB pgwire vs SQLite WAL) with live OTLP collector:
cargo build --release -p rizzdb --bin rizzdb-server -p rizzdb-otel --bin rizzdb-otel
python3 scripts/bench/eshop_crossdb.py --engines rizzdb-pgwire,sqlite

# Full 3-way (RizzDB pgwire vs PostgreSQL 16 vs SQLite WAL) via GitHub Actions:
gh workflow run eshop-crossdb.yml --ref main
```
