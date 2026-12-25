# 5-Engine Comparison (`compare-write`) — RizzDB vs DuckDB `2.0.1`, SQLite & ClickHouse/chDB `4.6.0` (2026-12-25, IS-nw6x)

- **Date:** 2026-12-25
- **Commit:** `afc844e` (`7b367b0` engine binary, `roaring 0.12.0`, `build_source: ci-prebuilt`)
- **Workflow / Run:** `Bench` (`suite=compare-write`, `prebuilt=true`), GitHub Actions run
  `51838572705` (`compare-write-20261225-afc844e-1`), `status=ok`
- **Host:** GCE `c3-standard-4-lssd` (4 vCPU, 16 GiB RAM, local NVMe `/mnt/nvme` + `pd-balanced`
  `/mnt/pd`)
- **Engines:** RizzDB (`rizzdb-row`, `rizzdb-column` via `rizzdb-sqlbench`), DuckDB `2.0.1`
  (PyPI), SQLite (Debian 12 Python `sqlite3`, WAL + `synchronous=FULL`), ClickHouse via chDB
  `4.6.0` (PyPI, MergeTree, `fsync_after_insert = 0`).
- **Dataset & protocol:** 1M `facts` (16 columns, 3 secondary indexes) + 1k `dims` + 100k
  `big_dims`, single-threaded queries (`scripts/bench/compare/compare.py`).

## Scans & Serving on NVMe (warm median ms; bold = fastest; 27/27 `rows agree: yes`)

### Scan

| Query | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| sum of one column | 348 | 14.46 | **1.21** | 43.55 | 2.47 |
| sum of three columns | 408 | 371 | **3.25** | 130 | 5.03 |
| filter 0.01 % | 346 | 8.64 | 2.02 | **0.042** | 2.95 |
| filter 1 % | 349 | 15.33 | **2.66** | 12.30 | 3.59 |
| filter 10 % | 357 | 17.39 | **2.69** | 134 | 3.75 |
| filter 50 % | 392 | 30.29 | **2.84** | 668 | 4.17 |
| two predicates | 369 | 22.47 | **2.64** | 76.10 | 3.87 |
| text equality | 386 | 23.45 | **6.65** | 89.94 | 11.56 |
| `LIKE` on a long text | 397 | 65.70 | 34.88 | 120 | **1.66** |
| group by 10 integers | 390 | 49.20 | **5.18** | 78.00 | 5.83 |
| group by 5 texts | 405 | 24.68 | **6.13** | 366 | 18.32 |
| group by 1000 texts | 432 | 25.63 | **6.46** | 462 | 13.14 |
| group by 100k integers, top 10 | 434 | 86.21 | 21.09 | 495 | **13.11** |
| group by two keys | 470 | 87.28 | **13.06** | 1,970 | 20.89 |
| top 10 by a column | 387 | 86.97 | 3.25 | 95.69 | **2.73** |
| count distinct | 380 | 53.98 | 5.25 | **0.971** | 3.28 |
| join to 1000 rows, group | 398 | 56.77 | **7.83** | 1,466 | 16.00 |
| join to 100k rows, group | 412 | 56.01 | **21.94** | 1,009 | 38.48 |
| filtered join | 351 | 16.65 | **3.99** | 132 | 6.16 |

### Serving (each repeat another key)

| Query | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| row by primary key | 0.110 | 1.60 | 0.964 | **0.029** | 3.40 |
| three columns by primary key | 0.019 | 0.021 | 0.375 | **0.012** | 1.81 |
| indexed equality, limit 20 | 0.415 | 0.091 | 1.58 | **0.075** | 2.65 |
| indexed range, limit 50 | 0.209 | 0.245 | 1.88 | **0.064** | 4.42 |
| filter, top 24 by amount | 0.100 | 0.127 | 6.05 | **0.030** | 7.68 |
| ten rows by key list | 0.788 | 0.407 | 0.748 | **0.037** | 2.10 |
| row joined to its dimension | 0.065 | 0.065 | 0.835 | **0.022** | 3.12 |
| indexed equality, aggregate | 23.15 | **0.451** | 2.66 | 1.29 | 3.83 |

## Writes, Concurrent Commits & Mixed Load (NVMe / `pd-balanced`)

### Concurrent Single-Row Commits (throughput rows/s; p99 ms)

| Concurrency (disk) | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2 writers (NVMe) | 6,768/s (0.81 ms) | **11,164/s (0.37 ms)** | 1,381/s (2.60 ms) | 3,105/s (8.37 ms) | 790/s (5.53 ms) |
| 8 writers (NVMe) | 18,159/s (4.78 ms) | **26,980/s (0.91 ms)** | 1,533/s (8.40 ms) | 3,144/s (30.57 ms) | 1,212/s (18.36 ms) |
| 32 writers (NVMe) | 27,686/s (4.78 ms) | **30,908/s (3.34 ms)** | 1,391/s (50.06 ms) | 3,346/s (104 ms) | 1,356/s (81.20 ms) |
| 2 writers (`pd-balanced`) | **3,644/s (1.02 ms)** | 3,533/s (1.20 ms) | 956/s (2.78 ms) | 2,607/s (8.17 ms) | 773/s (5.27 ms) |
| 8 writers (`pd-balanced`) | 13,066/s (1.24 ms) | **13,487/s (1.36 ms)** | 889/s (17.89 ms) | 1,619/s (62.83 ms) | 1,171/s (20.03 ms) |
| 32 writers (`pd-balanced`) | 29,384/s (2.27 ms) | **31,812/s (2.37 ms)** | 838/s (117 ms) | 1,380/s (367 ms) | 1,354/s (84.53 ms) |

### Single-Stream Writes & Mixed Reads Beside 197 Writes/s (NVMe, ms)

| Operation | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| insert a row, a commit each | 0.130 | **0.113** | 1.36 | 0.255 | 1.60 |
| insert 1000 rows in one statement | 12.48 | 12.31 | 104 | 50.23 | **2.96** |
| update 1 % by predicate | 344 | 83.22 | **11.29** | 228 | 457 |
| delete 1 % by predicate | 545 | 186 | **65.59** | 504 | 726 |
| bulk load (3 tables + 3 indexes) | 4,668 | 4,698 | 3,327 | 7,075 | **1,151** |
| mixed: row by PK beside 197 ins/s | 0.008 | **0.007** | 0.624 | 0.024 | 3.65 |
| mixed: row by PK beside 197 upd/s | 0.008 | **0.008** | 0.657 | 0.024 | 3.74 |
| mixed: `GROUP BY` 10 ints beside ins | 338 | 51.39 | **6.76** | 80.63 | 6.86 |
| mixed: `SUM(col)` beside upd | 289 | 14.98 | **2.42** | 45.32 | 2.66 |

### Operational Footprint (NVMe)

| Engine | Open (ms) | Peak Memory (MiB) | On Disk (MiB) |
| --- | ---: | ---: | ---: |
| `rizzdb-row` | 10.27 | 192 | 115 |
| **`rizzdb-column`** | **8.81** | 154 | **75** |
| DuckDB `2.0.1` | 22.83 | 512 | 196 |
| SQLite | 138 | **66** | 153 |
| ClickHouse (chDB `4.6.0`) | 56.14 | 900 | 99 |

## Key Findings & Follow-Up Signals

1. **Footprint, open time, concurrent commits, and mixed serving:** `rizzdb-column` is now the
   **smallest on disk (`75 MiB` vs ClickHouse `99`, SQLite `153`, DuckDB `196 MiB`)** and **fastest
   to open (`8.81 ms`)**, sustains **`30.9k–31.8k` durable commits/s at 32 writers** (`2.37–3.34 ms`
   p99 — `22–38×` DuckDB `2.0.1` and chDB `4.6.0`), and leads all five engines on mixed-load
   primary-key reads (`0.007–0.008 ms`).
2. **AST complexity guard hit on 5,000-row `INSERT VALUES`:** Both `rizzdb-row` and `rizzdb-column`
   rejected `insert 5000 rows in one statement` (`5,000 × 16` literals) with `statement expression
   exceeds maximum complexity (131072 nodes)`, which caused the subsequent cumulative write checks
   on that DB copy to diverge from the other three engines. Worth evaluating whether bulk `VALUES`
   rows should be bounded separately from expression-tree complexity.
3. **Analytical scan regression vs December 2026 baseline:** Compared to the 2026-12-06 `compare-write`
   measurements in [`engine-comparison.md`](engine-comparison.md), `rizzdb-column` scan latencies
   regressed (notably `sum of three columns` at `371 ms` vs `14.46 ms` for one column, `sum of one
   column` `2.0 -> 14.46 ms`, `group by 10 integers` `3.7 -> 49.20 ms`, `LIKE` `8.04 -> 65.70 ms`,
   `COUNT(DISTINCT)` `3.37 -> 53.98 ms`), matching the scan slowdown observed in `pg-extensions-eval`
   and `standing-table`. Should be profiled and addressed in a dedicated performance follow-up.
