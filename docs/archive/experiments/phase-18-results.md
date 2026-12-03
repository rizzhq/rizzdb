# Phase 18 results — real-disk baseline and e-shop benchmark

- **Commit measured:** `c8873eac7c8b52aa9921aa7be83e6ca5b0518906` (the P1 engine, before Phase 19)
- **Host:** GCE `c3-standard-4-lssd` Spot, us-central1-a, Intel Xeon Platinum 8481C, 4 vCPU,
  15 GiB; local NVMe SSD 375 GiB (ext4, `noatime`) and pd-balanced 100 GiB (ext4); kernel
  6.1.0-54-cloud-amd64. Launched through the bench gateway ([bench-gcp.md](../../bench-gcp.md)).
- **Runs:** `p18-baseline-1..3` (suite `baseline`), `p18-analytics-1` (suite `analytics`). Raw
  outputs: [`raw/`](../../experiments/raw/). Figures below are the median of the three baseline runs unless
  stated.
- **fio gate:** fdatasync p50 74–93 µs on NVMe, 840–856 µs on pd. Every `commit-disk` run
  passed the Phase 10 gate (`valid: true`), so the disks are honest.

## Commits on real disks (`commit-disk`)

| Writers | NVMe commits/s | NVMe p99 | pd commits/s | pd p99 |
| --- | --- | --- | --- | --- |
| 1 | 4 136 | 0.32 ms | 1 174 | 1.14 ms |
| 2 | 3 855 | 1.48 ms | 1 116 | 5.76 ms |
| 4 | 3 845 | 2.62 ms | 1 109 | 8.83 ms |
| 8 | 3 959 | 3.89 ms | 1 144 | 19.1 ms |
| 16 | 3 878 | 8.05 ms | 1 062 | 50.8 ms |

- Throughput is flat in W: one commit per `sync_data`, and the fsync is 95–97 % of the commit
  section. Latency grows linearly with W. The slowest single commit was 44.7 ms (NVMe) and
  206 ms (pd, W = 16).
- Paced B (8 writers at 1 000/s): NVMe p50 / p99 / p99.9 = 0.27 / 0.37–1.14 / 1.4–2.9 ms; pd
  0.86–0.97 / 2.5–9.2 / 6.6–15.6 ms.
- This is the problem Phase 20 (group commit) solves; P2 exit criterion 2 is unmet at 0.94×.

## E-shop (`eshop`, 120 s measured, 16 closed-loop clients)

| | NVMe | pd |
| --- | --- | --- |
| ops/s | 95 (93–98) | 95 (94–98) |
| commits/s | 36 | 35 |
| bytes written / commit | 4 704 | 4 705 |

| Operation (NVMe) | p50 | p99 | p99.9 | max |
| --- | --- | --- | --- | --- |
| checkout | 1.72 ms | 12.1 ms | 16.3 ms | 20.5 ms |
| cart | 0.98 ms | 10.8 ms | 14.5 ms | 18.8 ms |
| price_stock | 0.89 ms | 10.8 ms | 13.7 ms | 13.7 ms |
| facet | 73.6 ms | 1 015 ms | 1 315 ms | 1 604 ms |
| facet_global | 3.66 ms | 19.1 ms | 23.1 ms | 23.6 ms |
| history | 1.14 ms | 350 ms | 430 ms | 442 ms |
| analytics (dedicated thread) | 253 ms | 368 ms | 400 ms | 400 ms |

Findings:
1. **The e-shop is CPU-bound by the filtered facet query, not by the disk.** NVMe and pd give the
   same throughput; the facet operation (35 % of the mix) takes 74 ms at p50 because the API
   has no filtered facet counts: the client fetches the rows of the more selective filter and
   counts in the client (emulation list below). Four vCPUs are saturated.
2. **Every product write dirties all six facet indexes** (dirty max 1 534 for each of brand,
   category, color, size, material and price_band). A price or stock change re-derives facets
   it does not touch (architecture review P6; P2 exit criterion 3).
3. **`history` has a 350 ms p99**: no range index on (customer, created), so an equality lookup
   plus a client sort; heavy customers (Zipf) dominate the tail.
4. **The commit path is not the bottleneck at this load** (36 commits/s against 4 136 possible),
   but commit tails (checkout p99 12 ms) come from CPU contention with facet queries and the
   section, not the fsync.
5. **Paced run (50 % of closed-loop ops/s, ~47 ops/s target, 53 achieved):** every operation's
   p99 is 0.7–1.1 s (checkout 884 ms). Each client runs its operations in order with
   latency counted from the scheduled start, so a 1 s facet query delays the client's next
   operations: head-of-line blocking within the client, which is the honest open-loop figure for
   this client model. Checkout p99 at 50 % load therefore depends on the facet work (Phases 23
   and 24) as much as on the commit path.

### Emulations (the gap list)

| Operation | Emulation | Phase that removes it |
| --- | --- | --- |
| checkout | composite key `(order, line)` as `order * 8 + line`; stock decrement rewrites the whole product row | 22 (composite PK and partial-column updates) |
| price_stock | full-row update of the product | 22 (partial-column updates) |
| facet | no filtered facet counts, no index intersection: one index lookup on the more selective filter, the other filter and all counts in the client | 24 |
| history | no range index on (customer, created): equality lookup, client sort | 23 |
| analytics | no expressions in aggregates: SUM over a stored `amount = qty * price` column | P3 (query engine) |

## Single-thread CPU baseline (`SimVfs`)

- `latency --storage lsm` (60 s): see `raw/p18-baseline-*/latency-lsm.txt`; Phase 19 used the
  30 s variant as its regression check (commit p50 ≈ 57–59 µs).
- Write amplification (WAL-only, then WAL + checkpoint + manifest, at the default ~980
  commits/s, 1 M rows): LSM 600 s 2.34 / 14.2–15.3×, column 2.34 / 11.1×, LSM 60 s 2.34 /
  45.2×. The 100 commits/s figure stays P1's 58.4× (a byte ratio; `SimVfs`, decision log row 4).

## Analytics comparison (`eshop-analytics`, 10 M lines)

One run (`p18-analytics-1`), NVMe. RizzDB: column-primary `order_lines`, compacted, caches
dropped before the cold pass; one thread. DuckDB v1.1.3 CLI on the same CSV; warm figures are
the median of three rounds.

| Query | RizzDB cold | RizzDB warm | DuckDB 1 thread cold / warm | DuckDB 4 threads cold / warm | RizzDB warm ÷ DuckDB 1 thread |
| --- | --- | --- | --- | --- | --- |
| Q1 revenue since day | 1.37 s | 1.33 s | 69 / 10 ms | 49 / 5 ms | 133× |
| Q2 revenue by category | 1.89 s | 1.90 s | 62 / 36 ms | 29 / 17 ms | **53×** |
| Q3 top products | 1.93 s | 1.92 s | 49 / 32 ms | 20 / 15 ms | **60×** |

- **Results agree:** Q1–Q3 return 803158012856, 46731430514017 and 894962292227 in both
  engines. The run's `crosscheck.txt` misparsed DuckDB's box-drawn tables (fixed in
  `gce-startup.sh`); the values were compared from `duckdb.txt`.
- **Load:** RizzDB 879 s for 10 M lines through transactions (≈ 11 k lines/s) plus 10 s compact;
  peak RSS 2.3 GiB. DuckDB loads the CSV in a fraction of that (`duckdb.txt`).
- **Cold ≈ warm** in RizzDB: the scan is CPU-bound (row-at-a-time decode and aggregation), not
  I/O-bound. DuckDB's vectorized, compressed scan is 50–130× faster on one thread.
- Criterion 4 (≤ 3×) is a factor of ~20 away. Phase 25 (column format v2, vectorized scan) is
  where it is decided. The target stays as set: revising it now, after seeing the gap, would
  fit it to the data (decision log row 6).

## P2 targets (the spec's target rules applied)

| P2 criterion | Baseline (B) | Target |
| --- | --- | --- |
| 1, e-shop commits | 36 commits/s closed loop (NVMe); checkout p99 at 50 % load 884 ms | ≥ 72 commits/s closed loop on NVMe; checkout p99 ≤ 10 ms at 50 % of closed-loop load |
| 2, group commit | W = 16 / W = 1 = 0.94× (NVMe), 0.90× (pd); max commit 206 ms | ≥ 4× on NVMe and pd; no single `commit()` > 100 ms |
| 3, facets | facet p99 1 015 ms; price/stock dirties all 6 facets | filtered facet p99 ≤ 338 ms with filtered counts as one engine call; price/stock leaves brand, category, color, size and material clean |
| 4, analytics | Q2 53×, Q3 60× DuckDB (1 thread) warm | Q2/Q3 warm ≤ 3 × DuckDB (1 thread), 10 M lines |
| 6, write amplification | 58.4× at 100 commits/s (P1) | ≤ 10× WAL-only at 100 commits/s |
