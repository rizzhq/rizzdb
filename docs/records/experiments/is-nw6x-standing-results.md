# Standing Comparison Table — GCE Host Run (2026-12-25, IS-nw6x)

- **Date:** 2026-12-25
- **Commit:** `7b367b0a785386861efdf6a3d976a441a5f2f4e3` (`7b367b0`)
- **Workflow / Run:** `Bench` (`suite=standing-table`, `prebuilt=false`), GitHub Actions run
  `51832736375` (`standing-table-20261225-7b367b0-1`), `status=ok`
- **Host:** GCE `c3-standard-4-lssd` (4 vCPU, 16 GiB RAM, local NVMe `/mnt/nvme`), page cache
  dropped before each load per [comparison-table.md](comparison-table.md) (Protocol v2:
  PostgreSQL 19 via PGDG, SQLite `3.55.0` via `rusqlite 0.44`, DuckDB `v2.0.1` + `v1.1.3`)
- **Driver build:** `target/standing/release/rizzdb-standing-driver` (`rizzdb_testing=false`, plain
  release without `verify`, SHA-256
  `b90d3ee2efa3c05799260e031dbd6d67fc1c03feefb8a31d20c4021f7b7a7ddd`)

## Pinned Engine Versions & Hashes

| Engine | Version / Package | Binary / Archive SHA-256 |
| --- | --- | --- |
| RizzDB | commit `7b367b0` (`rizzdb_testing=false`, `roaring 0.12.0`, `lsm.memory_budget=4 GiB`, `worker_threads=2`, `Durability::Sync`) | driver `b90d3ee2efa3c05799260e031dbd6d67fc1c03feefb8a31d20c4021f7b7a7ddd` |
| PostgreSQL | `PostgreSQL 19.0 (Debian 19.0-2.pgdg12+1)` (`postgresql-19=19.0-2.pgdg12+1`) | `/usr/lib/postgresql/19/bin/postgres`: `59a0be822d90edafcd99feecdecf9702497e2116a55785d3bb0a5e255c856ff6` |
| SQLite | `3.55.0` (`rusqlite 0.44.0` bundled, `WAL`, `synchronous=FULL`, `cache_size=-4194304`) | bundled in driver `b90d3ee2efa3c05799260e031dbd6d67fc1c03feefb8a31d20c4021f7b7a7ddd` |
| DuckDB (current) | `v2.0.1` | tar.gz `b676268be4d39e4e41a904442c9796c9914e645cc085c7505f048f2c992b5eca` / cli `47d96c334a04beb3b6b9d6571eb49b97af9f6ab2d4f96d4d8eb9a3f406962117` |
| DuckDB (pinned) | `v1.1.3` | zip `efd0fccdb1a28d9ec7a6ebfcde59900068b8ba43a846c9b553c0fd2bbe4acf43` / cli `f1aa00effc5dbda29c1a865f8807540383a9ebf3418fb0569dd1f4ab90e7613` |

## 1. OLTP (4 Threads) vs PostgreSQL 19.0

All three RizzDB seeds completed 29–31 flushes, 16–19 compactions, 6 checkpoints, and 120 GC passes
inside the initial 120 s window (`no_flush_in_window=false`).

| Seed | System | tx/s | Pooled p50 / p99 / p99.9 (µs) | Read p50 / p99 (µs) | Update p50 / p99 (µs) | Insert p50 / p99 (µs) | Window CPU u/s (s) | Flush / Comp / Ckpt / GC | Conflicts |
| --- | --- | ---: | --- | --- | --- | --- | --- | --- | ---: |
| 1 | RizzDB | 34,299.4 | 110.6 / 273.0 / 1,937.5 | 11.1 / 30.3 | 208.3 / 334.8 | 206.7 / 343.5 | 109.0 / 27.5 | 30 / 16 / 6 / 120 | 3 |
| 2 | RizzDB | 33,520.2 | 125.5 / 276.1 / 1,919.9 | 11.1 / 31.5 | 213.3 / 336.4 | 211.9 / 336.2 | 106.2 / 27.8 | 29 / 16 / 6 / 120 | 1 |
| 3 | RizzDB | 36,342.3 | 108.9 / 257.6 / 1,933.4 | 10.7 / 37.3 | 191.8 / 326.7 | 190.1 / 327.0 | 115.4 / 28.9 | 31 / 19 / 6 / 120 | 1 |
| 1 | PostgreSQL | 27,067.0 | 136.6 / 334.4 / 1,970.4 | 45.1 / 84.6 | 230.8 / 382.2 | 230.2 / 387.8 | 31.7 / 29.0 | 0 / 0 / 1 / 0 (WAL 503.4 MiB) | 0 |
| 2 | PostgreSQL | 26,764.3 | 147.0 / 337.3 / 1,943.3 | 45.7 / 85.7 | 232.5 / 386.5 | 231.7 / 390.9 | 31.7 / 28.6 | 0 / 0 / 1 / 0 (WAL 496.9 MiB) | 0 |
| 3 | PostgreSQL | 27,152.1 | 142.6 / 332.1 / 1,956.3 | 45.2 / 84.5 | 229.9 / 372.8 | 229.3 / 380.0 | 32.1 / 29.0 | 0 / 0 / 1 / 0 (WAL 504.4 MiB) | 0 |

- **Median ratio (RizzDB ÷ PG 19.0):** **`1.27x`** throughput (`34,299.4` vs `27,067.0` tx/s),
  lower p50 (`110.6` vs `142.6 µs`), p99 (`273.0` vs `334.4 µs`), and p99.9 (`1,933.4` vs
  `1,956.3 µs`).
- **On-disk size (`du -sb`):** RizzDB median **`172.0 MiB`** total (`170.7–201.1 MiB`, `64.0 MiB`
  WAL retained → `108.0 MiB` non-WAL); PostgreSQL 19.0 median `1,046.7 MiB` total
  (`1,029.5–1,046.9 MiB`), `278.7 MiB` non-WAL (`277.5–278.9 MiB`).

## 2. Embedded (1 Thread) vs SQLite 3.55.0

All three RizzDB seeds completed 14–15 flushes, 19–20 compactions, 3 checkpoints, and 120 GC passes
inside the initial 120 s window (`no_flush_in_window=false`).

| Seed | System | tx/s | Pooled p50 / p99 / p99.9 (µs) | Read p50 / p99 (µs) | Update p50 / p99 (µs) | Insert p50 / p99 (µs) | Window CPU u/s (s) | Flush / Comp / Ckpt / GC |
| --- | --- | ---: | --- | --- | --- | --- | --- | --- |
| 1 | RizzDB | 17,304.6 | 81.0 / 141.3 / 326.2 | 8.1 / 25.4 | 103.6 / 157.7 | 94.8 / 139.0 | 35.7 / 10.9 | 15 / 20 / 3 / 120 |
| 2 | RizzDB | 16,502.5 | 82.9 / 147.9 / 398.2 | 9.1 / 28.1 | 106.2 / 164.4 | 96.5 / 143.9 | 36.9 / 10.5 | 14 / 19 / 3 / 120 |
| 3 | RizzDB | 16,493.2 | 83.0 / 165.6 / 394.6 | 9.0 / 28.1 | 106.9 / 208.9 | 96.5 / 199.6 | 36.8 / 10.1 | 14 / 19 / 3 / 120 |
| 1 | SQLite | 10,871.6 | 78.8 / 1,787.2 / 1,981.7 | 3.4 / 5.5 | 101.1 / 1,850.4 | 101.0 / 1,849.9 | 4.7 / 12.8 | 0 / 0 / 0 / 0 |
| 2 | SQLite | 10,842.3 | 17.8 / 1,783.4 / 1,988.3 | 3.4 / 5.6 | 100.6 / 1,848.7 | 100.4 / 1,844.7 | 5.0 / 12.4 | 0 / 0 / 0 / 0 |
| 3 | SQLite | 11,017.4 | 76.4 / 1,785.6 / 1,985.1 | 3.5 / 5.7 | 99.9 / 1,850.3 | 99.6 / 1,848.0 | 5.3 / 12.5 | 0 / 0 / 0 / 0 |

- **Median ratio (RizzDB ÷ SQLite 3.55.0):** **`1.52x`** throughput (`16,502.5` vs `10,871.6`
  tx/s), with **`12.1x`** lower p99 (`147.9 µs` vs `1,785.6 µs`). SQLite 3.55.0 itself improved
  `+10.6%` over SQLite 3.46.0 (`9,830.1` tx/s on 2026-12-06).
- **On-disk size (`du -sb`):** RizzDB median `248.4 MiB` total (`248.4–249.6 MiB`, `128.0 MiB` WAL
  retained → `120.4 MiB` non-WAL); SQLite 3.55.0 median `126.6 MiB` (`126.4–126.6 MiB`).

## 3. Analytics (10M `order_lines`) vs DuckDB `v2.0.1` & `v1.1.3`

Every run verified `results_agree = true` across Q1, Q2, and Q3 against both DuckDB `v2.0.1` and
`v1.1.3` via `scripts/bench/compare-results.py`. RizzDB ran settled without forced full compaction
(`settle_secs 0.04–0.20 s`).

| Query | RizzDB (1t, ms) | DuckDB v2.0.1 def (4t, ms) | Ratio (def) | DuckDB v2.0.1 (1t, ms) | Ratio (1t) | DuckDB v1.1.3 (1t, ms) | Ratio (1.1.3) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Q1 | 31.98 (31.47–32.12) | 4.00 (4.00–4.00) | 7.99x | 9.00 (9.00–9.00) | 3.55x | 10.00 (9.00–10.00) | 3.20x |
| Q2 | 54.50 (54.44–55.05) | 23.00 (23.00–23.00) | 2.37x | 52.00 (52.00–52.00) | **1.05x** | 36.00 (35.00–36.00) | 1.51x |
| Q3 | 42.86 (42.26–43.27) | 14.00 (14.00–14.00) | 3.06x | 32.00 (31.00–32.00) | 1.34x | 32.00 (32.00–32.00) | 1.34x |

- **DuckDB `v2.0.1` vs `v1.5.6` (2026-12-06):** DuckDB `v2.0.1` sped up on Q1 (`6.0 -> 4.0 ms` 4t,
  `12.0 -> 9.0 ms` 1t) and Q3 (`16.0 -> 14.0 ms` 4t, `34.0 -> 32.0 ms` 1t) while slowing on Q2
  (`19.0 -> 23.0 ms` 4t, `40.0 -> 52.0 ms` 1t).
- **On-disk size (`du -sb`):** RizzDB **`280.1 MiB`** (`280.1–280.1 MiB`, down **2.38x** from
  `666.3 MiB` on 2026-12-06); DuckDB `v2.0.1` `185.3 MiB` (`185.3–185.3 MiB`); DuckDB `v1.1.3`
  `180.5 MiB`.

## Per-Command Wall Times

| Command | Wall (s) | User / Sys CPU | Peak RSS |
| --- | ---: | --- | ---: |
| `standing-setup` | 198 | 689.62s / 14.10s | 808 MiB |
| `standing-oltp-pg-s1` | 337 | 189.06s / 78.69s | 925 MiB |
| `standing-oltp-pg-s2` | 335 | 184.94s / 76.90s | 925 MiB |
| `standing-oltp-pg-s3` | 334 | 192.77s / 79.00s | 953 MiB |
| `standing-oltp-sqlite-s1` | 305 | 54.74s / 30.04s | 773 MiB |
| `standing-oltp-sqlite-s2` | 306 | 56.50s / 29.35s | 768 MiB |
| `standing-oltp-sqlite-s3` | 305 | 56.65s / 28.69s | 767 MiB |
| `standing-analytics-r1` | 41 | 62.65s / 3.31s | 1,040 MiB |
| `standing-analytics-r2` | 41 | 62.06s / 3.09s | 1,012 MiB |
| `standing-analytics-r3` | 41 | 62.68s / 3.14s | 1,100 MiB |
| `standing-summary` | 0 | 0.03s / 0.01s | 18 MiB |
| **Total** | **2,243** (~37.4 min) | | |
