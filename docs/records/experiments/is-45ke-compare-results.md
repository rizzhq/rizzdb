# 5-Engine Comparison (`compare-write`) — Post-`IS-rnb6` / `IS-8b42` Re-Measurement vs DuckDB `2.0.1`, SQLite & ClickHouse/chDB `4.6.0` (2026-12-25, IS-45ke)

- **Date:** 2026-12-25
- **Commit:** `bbe8b45` (includes `IS-rnb6` `5405fb9` and `IS-8b42` `c23f7cb`, `roaring 0.12.0`,
  `build_source: ci-prebuilt`)
- **Workflow / Run:** `Bench` (`suite=compare-write`, `prebuilt=true`), GitHub Actions run
  `51852782294` (`compare-write-20261225-bbe8b45-1`), `status=ok`, `19m 24s` VM run
- **Host:** GCE `c3-standard-4-lssd` (4 vCPU Intel Xeon Platinum 8481C @ 2.70 GHz, 16 GiB RAM,
  local NVMe `/mnt/nvme` + `pd-balanced` `/mnt/pd`, Debian 12 kernel `6.1.0-59-cloud-amd64`)
- **Engines:** RizzDB (`rizzdb-row`, `rizzdb-column` via `rizzdb-sqlbench`), DuckDB `2.0.1`
  (PyPI), SQLite (Debian 12 Python `sqlite3`, WAL + `synchronous=FULL`), ClickHouse via chDB
  `4.6.0` (PyPI, MergeTree, `fsync_after_insert = 0`).
- **Dataset & protocol:** 1M `facts` (16 columns, 3 secondary indexes) + 1k `dims` + 100k
  `big_dims`, single-threaded queries (`scripts/bench/compare/compare.py`).
- **Agreement:** **34/34 `rows agree: yes`** across every Scan (19), Serving (8), and Write (7)
  query on both NVMe and `pd-balanced` — including `insert 5000 rows in one statement` (fixed in
  `IS-rnb6`).

## `IS-nw6x` → `IS-45ke` Before / After Delta (`rizzdb-column`, NVMe)

| Query | Pre-fix (`IS-nw6x`, `afc844e`) | **Post-fix (`IS-45ke`, `bbe8b45`)** | Speedup |
| --- | ---: | ---: | ---: |
| `insert 5000 rows in one statement` | *failed (AST limit)* | **`61.04 ms`** *(10× DuckDB `605 ms`)* | **fixed (`IS-rnb6`)** |
| `sum of three columns` | `371 ms` | **`10.19 ms`** | **36.4×** |
| `count distinct` | `53.98 ms` | **`4.44 ms`** *(beats DuckDB `5.27 ms`)* | **12.2×** |
| `group by 10 integers` | `49.20 ms` | **`5.75 ms`** *(beats ClickHouse `5.94 ms`)* | **8.6×** |
| `join to 1000 rows, group` | `56.77 ms` | **`7.04 ms`** **(#1 fastest of all 5)** | **8.1×** |
| `mixed: group by 10 ints beside ins` | `51.39 ms` | **`6.82 ms`** **(#1 fastest of all 5)** | **7.5×** |
| `group by two keys` | `87.28 ms` | **`14.62 ms`** *(beats ClickHouse `21.84 ms`)* | **6.0×** |
| `sum of one column` | `14.46 ms` | **`3.08 ms`** | **4.7×** |
| `mixed: sum of one col beside upd` | `14.98 ms` | **`3.58 ms`** | **4.2×** |
| `filter 0.01 %` | `8.64 ms` | **`2.31 ms`** *(beats ClickHouse `3.06 ms`)* | **3.7×** |
| `filter 50 %` | `30.29 ms` | **`8.51 ms`** | **3.6×** |
| `top 10 by a column` | `86.97 ms` | **`24.23 ms`** | **3.6×** |
| `filter 1 %` | `15.33 ms` | **`4.33 ms`** | **3.5×** |
| `filter 10 %` | `17.39 ms` | **`5.17 ms`** | **3.4×** |
| `filtered join` | `16.65 ms` | **`5.19 ms`** *(beats ClickHouse `6.53 ms`)* | **3.2×** |
| `group by 100k integers, top 10` | `86.21 ms` | **`34.08 ms`** | **2.5×** |
| `text equality` | `23.45 ms` | **`10.72 ms`** *(beats ClickHouse `12.30 ms`)* | **2.2×** |
| `join to 100k rows, group` | `56.01 ms` | **`26.45 ms`** *(beats ClickHouse `38.99 ms`)* | **2.1×** |
| `group by 5 texts` | `24.68 ms` | **`12.17 ms`** *(beats ClickHouse `19.21 ms`)* | **2.0×** |
| `group by 1000 texts` | `25.63 ms` | **`13.74 ms`** *(beats ClickHouse `13.83 ms`)* | **1.9×** |
| `two predicates` | `22.47 ms` | **`11.87 ms`** | **1.9×** |

## Scans & Serving on NVMe (warm median ms; bold = fastest; 27/27 `rows agree: yes`)

### Scan

| Query | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| sum of one column | 344 | 3.08 | **1.21** | 43.00 | 2.66 |
| sum of three columns | 390 | 10.19 | **3.25** | 130 | 5.29 |
| filter 0.01 % | 344 | 2.31 | 2.03 | **0.038** | 3.06 |
| filter 1 % | 345 | 4.33 | **2.66** | 11.56 | 3.71 |
| filter 10 % | 353 | 5.17 | **2.71** | 130 | 3.81 |
| filter 50 % | 388 | 8.51 | **2.84** | 651 | 4.23 |
| two predicates | 365 | 11.87 | **2.65** | 75.75 | 3.87 |
| text equality | 384 | 10.72 | **6.64** | 89.99 | 12.30 |
| `LIKE` on a long text | 397 | 65.60 | 34.60 | 121 | **1.64** |
| group by 10 integers | 369 | 5.75 | **5.19** | 77.86 | 5.94 |
| group by 5 texts | 403 | 12.17 | **6.12** | 364 | 19.21 |
| group by 1000 texts | 430 | 13.74 | **6.51** | 459 | 13.83 |
| group by 100k integers, top 10 | 406 | 34.08 | 21.02 | 491 | **14.16** |
| group by two keys | 420 | 14.62 | **13.10** | 1,936 | 21.84 |
| top 10 by a column | 387 | 24.23 | 3.18 | 95.13 | **2.62** |
| count distinct | 338 | 4.44 | 5.27 | **0.962** | 3.30 |
| join to 1000 rows, group | 369 | **7.04** | 7.76 | 1,501 | 16.93 |
| join to 100k rows, group | 410 | 26.45 | **21.86** | 1,006 | 38.99 |
| filtered join | 347 | 5.19 | **4.00** | 138 | 6.53 |

### Serving (each repeat another key)

| Query | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| row by primary key | 0.112 | 1.59 | 0.973 | **0.031** | 3.59 |
| three columns by primary key | 0.019 | 0.019 | 0.378 | **0.012** | 1.89 |
| indexed equality, limit 20 | 0.420 | 0.089 | 1.60 | **0.079** | 2.70 |
| indexed range, limit 50 | 0.210 | 0.247 | 1.89 | **0.061** | 4.60 |
| filter, top 24 by amount | 0.108 | 0.140 | 6.15 | **0.030** | 8.22 |
| ten rows by key list | 0.785 | 0.412 | 0.754 | **0.037** | 2.20 |
| row joined to its dimension | 0.065 | 0.066 | 0.849 | **0.022** | 3.18 |
| indexed equality, aggregate | 23.54 | **0.412** | 2.68 | 1.36 | 3.96 |

## Writes, Concurrent Commits & Mixed Load (NVMe / `pd-balanced`)

### Concurrent Single-Row Commits (throughput rows/s; p99 ms)

| Concurrency (disk) | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 2 writers (NVMe) | **9,074/s (0.57 ms)** | 8,180/s (2.03 ms) | 1,144/s (5.04 ms) | 2,547/s (8.51 ms) | 750/s (7.40 ms) |
| 8 writers (NVMe) | **29,136/s (0.41 ms)** | 21,822/s (1.04 ms) | 1,294/s (18.67 ms) | 2,685/s (30.95 ms) | 1,152/s (20.30 ms) |
| 32 writers (NVMe) | **37,703/s (2.18 ms)** | 28,573/s (3.13 ms) | 1,168/s (59.03 ms) | 3,211/s (113 ms) | 1,321/s (80.82 ms) |
| 2 writers (`pd-balanced`) | 3,035/s (1.33 ms) | **3,065/s (0.97 ms)** | 800/s (3.26 ms) | 2,069/s (2.99 ms) | 782/s (8.12 ms) |
| 8 writers (`pd-balanced`) | 11,104/s (1.90 ms) | **11,706/s (0.98 ms)** | 763/s (25.45 ms) | 1,725/s (40.95 ms) | 1,196/s (21.11 ms) |
| 32 writers (`pd-balanced`) | 34,170/s (1.59 ms) | **35,635/s (1.58 ms)** | 727/s (136 ms) | 1,320/s (151 ms) | 1,349/s (84.81 ms) |

### Single-Stream Writes & Mixed Reads Beside 197 Writes/s (NVMe, ms; 7/7 write `rows agree: yes`)

| Operation | `rizzdb-row` | `rizzdb-column` | DuckDB `2.0.1` | SQLite | ClickHouse (chDB `4.6.0`) |
| --- | ---: | ---: | ---: | ---: | ---: |
| insert a row, a commit each | 0.109 | **0.106** | 1.44 | 0.435 | 1.59 |
| insert 1000 rows in one statement | 10.11 | 9.94 | 109 | 51.21 | **2.83** |
| insert 5000 rows in one statement | 62.62 | 61.04 | 605 | 150 | **7.85** |
| update a row by key, a commit each | 0.229 | 0.192 | 1.96 | **0.148** | 569 |
| update 1 % by predicate | 357 | 69.57 | **11.29** | 225 | 804 |
| delete a row by key, a commit each | 0.184 | 0.151 | 1.33 | **0.149** | 637 |
| delete 1 % by predicate | 551 | 170 | **67.15** | 500 | 1,003 |
| bulk load (3 tables + 3 indexes) | 4,620 | 4,168 | 3,411 | 7,186 | **1,206** |
| mixed: row by PK beside 197 ins/s | 0.008 | **0.008** | 0.628 | 0.024 | 3.73 |
| mixed: indexed range 50 beside ins | 0.193 | 0.113 | 1.91 | **0.057** | 6.02 |
| mixed: row by PK beside 197 upd/s | **0.008** | 0.009 | 0.678 | 0.024 | 3.83 |
| mixed: `GROUP BY` 10 ints beside ins | 329 | **6.82** | 7.02 | 80.16 | 6.85 |
| mixed: `SUM(col)` beside upd | 292 | 3.58 | **2.61** | 44.45 | 2.69 |

### Operational Footprint (NVMe)

| Engine | Open (ms) | Peak Memory (MiB) | On Disk (MiB) |
| --- | ---: | ---: | ---: |
| `rizzdb-row` | 11.05 | 194 | 115 |
| **`rizzdb-column`** | **9.97** | 155 | **75** |
| DuckDB `2.0.1` | 23.11 | 506 | 196 |
| SQLite | 134 | **67** | 153 |
| ClickHouse (chDB `4.6.0`) | 58.87 | 991 | 99 |
