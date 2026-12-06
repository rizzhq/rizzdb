# Standing Comparison Table — GCE Host Run (2026-12-06, ISS-0013)

- **Date:** 2026-12-06
- **Commit:** `1059575e02315fff9ef1f76a934872c97c6d667f` (`1059575`)
- **Workflow / Run:** `Bench` (`suite=standing-table`), GitHub Actions run `47711429525` (`standing-table-20261206-1059575-1`), `status=ok`
- **Host:** GCE `c3-standard-4-lssd` (4 vCPU, 16 GiB RAM, local NVMe `/mnt/nvme`), page cache dropped before each load per [comparison-table.md](comparison-table.md)
- **Driver build:** `target/standing/release/rizzdb-standing-driver` (`rizzdb_testing=false`, plain release without `verify`, SHA-256 `65dda7e20b70cddeeda00afecf6fe709db8b1bb67ef6d5c1587909d0b523cbcf`)

## Pinned Engine Versions & Hashes

| Engine | Version / Package | Binary / Archive SHA-256 |
| --- | --- | --- |
| RizzDB | commit `1059575` (`rizzdb_testing=false`, `lsm.memory_budget=4 GiB`, `worker_threads=2`, `Durability::Sync`) | driver `65dda7e20b70cddeeda00afecf6fe709db8b1bb67ef6d5c1587909d0b523cbcf` |
| PostgreSQL | `PostgreSQL 15.20 (Debian 15.20-0+deb12u1)` (`postgresql-15=15.20-0+deb12u1`) | `/usr/lib/postgresql/15/bin/postgres`: `4d22e86a2fe2e869b2d16e8e050d540f7a8506dee5ae6ed40a55f51646a4420d` |
| SQLite | `3.46.0` (`rusqlite` bundled, `WAL`, `synchronous=FULL`, `cache_size=-4194304`) | bundled in driver `65dda7e20b70cddeeda00afecf6fe709db8b1bb67ef6d5c1587909d0b523cbcf` |
| DuckDB (current) | `v1.5.6` | zip `6e89deac1ebbc36eed0291caf8b567b030c7b86ac35998f71854e22b3c5d5e2f` / cli `61238cfbe9dfeaad4bcfcd8a48f6f7123dae2e9603aaadb1f77a4217aeb8980c` |
| DuckDB (pinned) | `v1.1.3` | zip `efd0fccdb1a28d9ec7a6ebfcde59900068b8ba43a846c9b553c0fd2bbe4acf43` / cli `f1aa00effc5dbda29c1a865f8807540383a9ebf3418fb0569dd1f4ab90e7613` |

## 1. OLTP (4 Threads) vs PostgreSQL 15.20

All three RizzDB seeds completed 27–28 flushes, 54–55 compactions, 5 checkpoints, and 120 GC
passes inside the initial 120 s window (`no_flush_in_window=false`).

| Seed | System | tx/s | Pooled p50 / p99 / p99.9 (µs) | Read p50 / p99 (µs) | Update p50 / p99 (µs) | Insert p50 / p99 (µs) | Window CPU u/s (s) | Flush / Comp / Ckpt / GC | Conflicts |
| --- | --- | ---: | --- | --- | --- | --- | --- | --- | ---: |
| 1 | RizzDB | 30,627.7 | 110.3 / 513.7 / 2,494.6 | 11.5 / 25.4 | 213.2 / 869.1 | 212.4 / 908.7 | 93.9 / 28.3 | 27 / 54 / 5 / 120 | 76 |
| 2 | RizzDB | 32,070.1 | 118.0 / 314.6 / 2,340.9 | 11.4 / 24.6 | 213.4 / 511.2 | 212.6 / 513.3 | 96.1 / 29.0 | 27 / 55 / 5 / 120 | 21 |
| 3 | RizzDB | 32,554.6 | 114.3 / 288.3 / 2,325.2 | 9.8 / 22.0 | 212.3 / 469.8 | 211.4 / 482.2 | 89.1 / 27.7 | 28 / 55 / 5 / 120 | 56 |
| 1 | PostgreSQL | 25,259.6 | 148.4 / 474.1 / 2,384.3 | 48.4 / 90.8 | 242.1 / 697.9 | 241.7 / 704.8 | 32.2 / 27.2 | 0 / 0 / 1 / 0 (WAL 307.8 MiB) | 0 |
| 2 | PostgreSQL | 25,589.4 | 148.4 / 474.8 / 2,380.3 | 47.2 / 88.4 | 236.2 / 748.4 | 235.8 / 753.2 | 31.4 / 27.8 | 0 / 0 / 1 / 0 (WAL 439.7 MiB) | 0 |
| 3 | PostgreSQL | 25,683.0 | 141.6 / 550.8 / 2,377.4 | 46.8 / 87.7 | 231.7 / 860.7 | 231.2 / 864.3 | 31.9 / 27.0 | 0 / 0 / 1 / 0 (WAL 466.6 MiB) | 0 |

- **Median ratio (RizzDB ÷ PG):** `1.25x` throughput (`32,070.1` vs `25,589.4` tx/s), lower p50,
  p99, and p99.9.
- **On-disk size (`du -sb`):** RizzDB median `706.7 MiB` total (`662.8–716.7 MiB`; engine-reported
  `wal_retained_bytes = 128.0 MiB`, so `578.7 MiB` non-WAL); PostgreSQL median `960.4 MiB` total
  (`814.6–994.1 MiB`), `272.4 MiB` non-WAL (`270.6–274.1 MiB`).

## 2. Embedded (1 Thread) vs SQLite 3.46.0

All three RizzDB seeds completed 15–16 flushes, 41–43 compactions, 3 checkpoints, and 120 GC
passes inside the 120 s window (`no_flush_in_window=false`).

| Seed | System | tx/s | Pooled p50 / p99 / p99.9 (µs) | Read p50 / p99 (µs) | Update p50 / p99 (µs) | Insert p50 / p99 (µs) | Window CPU u/s (s) | Flush / Comp / Ckpt / GC |
| --- | --- | ---: | --- | --- | --- | --- | --- | --- |
| 1 | RizzDB | 17,067.3 | 78.5 / 142.6 / 494.0 | 8.7 / 16.8 | 102.9 / 167.9 | 94.4 / 154.0 | 32.9 / 11.6 | 15 / 41 / 3 / 120 |
| 2 | RizzDB | 16,983.1 | 79.4 / 142.7 / 493.8 | 8.6 / 16.8 | 103.3 / 160.1 | 95.1 / 147.8 | 33.1 / 11.3 | 15 / 41 / 3 / 120 |
| 3 | RizzDB | 18,089.0 | 77.4 / 159.2 / 441.9 | 7.1 / 14.5 | 98.4 / 180.0 | 91.6 / 172.7 | 31.1 / 11.3 | 16 / 43 / 3 / 120 |
| 1 | SQLite | 9,830.1 | 77.4 / 2,121.8 / 2,862.5 | 3.5 / 5.9 | 99.7 / 2,191.0 | 99.8 / 2,196.8 | 4.9 / 10.9 | 0 / 0 / 0 / 0 |
| 2 | SQLite | 10,120.5 | 25.8 / 2,111.6 / 2,395.6 | 3.5 / 5.8 | 101.8 / 2,173.3 | 101.5 / 2,173.2 | 4.7 / 11.8 | 0 / 0 / 0 / 0 |
| 3 | SQLite | 9,577.7 | 77.6 / 2,121.0 / 3,225.6 | 3.6 / 6.1 | 103.7 / 2,192.3 | 103.7 / 2,194.0 | 4.6 / 11.5 | 0 / 0 / 0 / 0 |

- **Median ratio (RizzDB ÷ SQLite):** `1.74x` throughput (`17,067.3` vs `9,830.1` tx/s), with
  `14.9x` lower p99 (`142.7 µs` vs `2,121.0 µs`).
- **On-disk size (`du -sb`):** RizzDB median `639.3 MiB` total (`639.0–641.7 MiB`; `128.0 MiB` WAL
  retained, `511.3 MiB` non-WAL); SQLite median `125.0 MiB` (`124.3–125.2 MiB`).

## 3. Analytics (10M `order_lines`) vs DuckDB v1.5.6 & v1.1.3

Every run verified `results_agree = true` across Q1, Q2, and Q3 against both DuckDB `v1.5.6` and
`v1.1.3` via `scripts/bench/compare-results.py` (byte-identical CSV outputs: Q1 17 B, Q2 7,011 B,
Q3 6,101 B). RizzDB ran settled without forced full compaction (`settle_secs ~0.09 s`).

| Query | RizzDB (1t, ms) | DuckDB v1.5.6 def (4t, ms) | Ratio (def) | DuckDB v1.5.6 (1t, ms) | Ratio (1t) | DuckDB v1.1.3 (1t, ms) | Ratio (1.1.3) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Q1 | 23.13 (22.88–23.15) | 6.00 (6.00–6.00) | 3.86x | 12.00 (12.00–12.00) | 1.93x | 10.00 (10.00–10.00) | 2.31x |
| Q2 | 44.94 (44.77–44.99) | 19.00 (18.00–19.00) | 2.37x | 40.00 (40.00–40.00) | 1.12x | 36.00 (36.00–36.00) | 1.25x |
| Q3 | 40.48 (40.41–40.58) | 16.00 (16.00–16.00) | 2.53x | 34.00 (34.00–35.00) | 1.19x | 32.00 (32.00–33.00) | 1.27x |

- **On-disk size (`du -sb`):** RizzDB `666.3 MiB` (`666.3–666.3 MiB`, column-primary with PK index
  tree); DuckDB v1.5.6 `185.0 MiB` (`185.0–185.3 MiB`); DuckDB v1.1.3 `180.3 MiB`.

## Per-Command Wall Times

| Command | Wall (s) | User / Sys CPU | Peak RSS |
| --- | ---: | --- | ---: |
| `standing-setup` | 144 | 468.78s / 13.53s | 572 MiB |
| `standing-oltp-pg-s1` | 337 | 165.57s / 75.81s | 802 MiB |
| `standing-oltp-pg-s2` | 335 | 169.53s / 77.49s | 837 MiB |
| `standing-oltp-pg-s3` | 335 | 162.59s / 75.68s | 841 MiB |
| `standing-oltp-sqlite-s1` | 306 | 51.26s / 29.06s | 704 MiB |
| `standing-oltp-sqlite-s2` | 306 | 51.57s / 29.51s | 698 MiB |
| `standing-oltp-sqlite-s3` | 306 | 48.58s / 29.45s | 697 MiB |
| `standing-analytics-r1` | 37 | 58.68s / 3.51s | 1,014 MiB |
| `standing-analytics-r2` | 37 | 58.47s / 3.60s | 1,108 MiB |
| `standing-analytics-r3` | 37 | 58.82s / 3.43s | 1,051 MiB |
| `standing-summary` | 0 | — | — |
| **Total** | **2,180** | | |
