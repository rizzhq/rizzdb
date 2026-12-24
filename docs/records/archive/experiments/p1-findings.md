# P1 findings

Phase 17 ([spec](../phases/phase-17-p1-measurements.md)): the final P1 engine measured against
the P1 exit criteria ([P1 plan](../p1-plan.md)) and the P0 value hypotheses. Release binaries
of `a23d0da` (the Phase 16 close; later commits change documentation only), built in a separate
worktree after their definition of done; one run each, one at a time, no build running
(2026-11-14). Machine: 4 cores (x86_64), 15 GB RAM, Linux 6.18 in a cloud VM; `SimVfs` unless
noted, so fsync and file I/O are memory copies.

## P1 exit criteria

| # | Criterion | Verdict | Evidence |
| --- | --- | --- | --- |
| 1 | LSM and column-primary tables pass the differential suite against the reference and each other; crash loop 20/20 with each | **Met** | Model and query differentials on reference, LSM and column tables (with DDL since Phase 16) in every definition of done; crash loop LSM 200/200 (Phase 14), column 200/200 (Phase 15) and 60/60 (Phase 16) |
| 2 | Data ≥ 4× the memory budget for both storages (real file system) | **Met, narrowed** | LSM with a projection and an index: heap ≤ 125.7 MiB against 160 MiB (Phase 14); column: ≤ 56.3 MiB against 128 MiB (Phase 15). Narrowed: representations are resident, O(rows), outside `memory_budget` (paging moved to P2) |
| 3 | Fresh snapshots covered by synchronous representations | **Met, narrowed** | Phase 11 (ADR-0016 amendment 8: while `Attached`; after a disconnect a bounded wait then `NotCovered`); V2 below: lag 0 at 10 000 rows/s |
| 4 | Lock-hold invariant: work bound in CI; p99.9 hold ≤ 1 ms, `commit()` p99 ≤ 5 ms | **Met** | `work_bound` in every definition of done (with DDL since Phase 16); latency 60 s below: every class but `Commit` ≤ 256 µs (reference) / ≤ 64 µs (LSM); `commit()` p99 158 / 219 µs |
| 5 | Write amplification follows change, not size (L1: ≤ 10× WAL-only) | **Met at the L1 rate; rate dependence open** | L1 600 s debt-inclusive: LSM 6.0× (Phase 14), column 4.6–4.7× (Phase 15); 2 M rows: **9.4×** (13b: 8.7×); 100 commits/s: **58.4×** (13b: 36.5×) |
| 6 | Recovery loads persisted representations | **Met** | Loaded / rebuilt 0.046 (LSM) and 0.030 (column) below; Phase 14: 0.034–0.037 |
| 7 | V1–V4 re-run; V3 after columnar results | **Re-run: V1, V2, V4 confirmed; V3 falsified at 1 %** | Below |
| 8 | No P0 regression; the 10-minute correctness run 0 divergences | **Met** | Every P0 test in every definition of done; correctness 600 s: 860 observations, **0 divergences** |

## Value hypotheses (V1–V4)

| # | Hypothesis | Threshold | Phase 7c / 12 | P1 (Phase 17) | Verdict |
| --- | --- | --- | --- | --- | --- |
| V1 | Column scan ≥ 5× row scan with ≤ 5 % delta | ≥ 5× at 0, 1, 5 % | 7.8×, 6.6×, 5.6× (7c) | **41.1×, 36.8×, 27.1×** (20 %: 20.0×) | Confirmed, wider margin |
| V2 | p99 lag ≤ 100 ms at 10 000 rows/s | sustained | 6.6 / 4.6 ms (7c) | **0 / 0 ms**, sustained, with compaction too | Confirmed (synchronous maintenance: no lag) |
| V3 | Index ≥ 10× column at ≤ 1 % selectivity | every category ≤ 1 % | lookup 13.5×, 28.2×, 133.8× (12) | lookup **8.6×**, 13.3×, 39.4× at 0.97 / 0.50 / 0.10 %; count 46.8×, 75.1×, 184.8× | **Falsified at 0.97 %** (lookups); counts confirmed |
| V4 | Projection + index memory ≤ 2× row store | ≤ 2.0 | 1.069 (7c) | **1.747** | Confirmed, smaller margin |

**V1.** `rizzdb-experiment v1`: row path 1.34–2.23 s, column path 33–112 ms. The row path is
the reference authority's chunked scan (P1 moved the row path behind the `Authority`
interface); the column path is the Phase 7c/12 columnar execution on the synchronous
projection.

**V3.** The index lookup at 0.97 % (9 718 rows) takes 1.02 ms against the column path's
8.83 ms. The column path got faster relative to the index since Phase 12 (it is a synchronous
projection with a compacted segment), and the lookup returns rows through the row store's
fetch path; with `to_rows()` the gap is 3.9–16.7×. Counts (no row fetch) stay 47–185×. With
5 % of rows updated and the dirty set unsettled, the 1 % lookup is 3.7× (6.6× after GC). The
Phase 12 review already flagged the `to_rows()` reading of V3; P1 does not change V3's
threshold.

**V4.** `rizzdb-memory --rows 1000000`: row store 207 B/row (P0: 747 B/row: P1 dropped the
`DurableState` mirror), projection 145 B/row (P0: 48: the Phase 11 synchronous writer's
structures — latest-value table, persistent maps, row sets), index 9.6 B/row (P0: 3.2). The
ratio rises because the row store shrank 3.6× while the representations grew ≈ 3×; the
representations' absolute size is a P2 memory item (they are resident, criterion 2's
narrowing).

## Latency and lock holds

`rizzdb-experiment latency --seconds 60` (reference) and `--storage lsm`:

| Storage | `commit()` p50 / p99 / p99.9 | p99.9 hold: Store / Authority / Projection / Index / Registry / Subscription / Lsm |
| --- | --- | --- |
| Reference | 39.9 / 157.6 / 600.8 µs | 64 / 256 / 1 / 1 / 32 / 8 / — µs |
| LSM | 47.1 / 219.3 / 812.2 µs | 32 / 64 / 1 / 1 / 32 / 16 / 2 µs |

`Commit` p99.9 1.0–2.0 ms (excluded by criterion 4). Column tables (Phase 16): `commit()` p99
187–250 µs, holds ≤ 64 µs.

## Write amplification

`rizzdb-experiment latency --seconds 600 --storage lsm` (the L1 workload with the projection and
index, 10-s harness checkpoints), debt-inclusive against WAL-only:

| Run | WAL / logical | Debt-inclusive / logical | × WAL-only | 13b |
| --- | --- | --- | --- | --- |
| L1, 1 M rows, ≈ 1 000 commits/s (Phase 14, three runs) | 2.34 | 13.98–14.16 | 5.98–6.05× | 5.55–5.71× |
| 2 M rows, ≈ 1 000 commits/s | 2.34 | 21.97 | **9.4×** | 8.7× |
| 1 M rows, **100 commits/s** | 2.34 | 136.85 | **58.4×** | 36.5× |

The figure follows change at the L1 rate, grows slowly with size (9.4× at 2 M rows, within
10×) and does not follow change at a low rate: at 100 commits/s the harness's 10-s checkpoints
rewrite the projection and index files (Phase 14) and the key and row trees' level-0 merges
dominate a small change volume. The 60-s window of the LSM latency run gives 30.4× (the 13b
spec moved criterion 5 to 600 s because 60 s does not reach steady state). **Open for P2:** a
checkpoint cadence and a representation-rewrite rule tied to change volume rather than time,
and the key tree's share of run bytes (≈ 50 % on column tables, Phase 15).

## Recovery

`rizzdb-experiment recovery --storage lsm|column --rows 1000000`: the loaded open covers both
representations at 104.6 ms (LSM) and 94.3 ms (column), loading 8.9 MB in 65 / 59 ms; a forced
rebuild takes 2.30 s / 3.13 s: ratios **0.046** and **0.030**.

## Reads: LSM against the reference (P0) authority

`rizzdb-experiment lsm-reads --rows 1000000 --ops 20000` (p50; cold = first pass after a reopen,
warm = second pass):

| Read | Reference cold / warm | LSM cold / warm | LSM / reference (warm) |
| --- | --- | --- | --- |
| Point by key | 1.74 / 1.48 µs | 36.4 / 9.1 µs | 6.1× |
| Point by `RowId` | 1.11 / 0.93 µs | 29.2 / 2.4 µs | 2.6× |
| Point by absent key | 0.75 / 0.55 µs | 0.30 / 0.28 µs | 0.5× (Bloom filter) |
| Key range of 100 | 21.9 / 22.3 µs | 133.9 / 131.5 µs | 5.9× |
| `RowId` range of 100 | 8.3 / 8.4 µs | 55.7 / 43.4 µs | 5.2× |
| `RowId` range of 10 000 | 725 / 721 µs | 3 164 / 3 174 µs | 4.4× |

As in 13b (5–20×): the LSM pays block decoding and a key-tree hop for keyed reads; absent keys
are faster through the Bloom filter. P1 accepted this cost for data larger than memory; block
decoding (13b's eager decode of every entry) is a P2 performance item.

## Correctness

`rizzdb-experiment correctness --seconds 600` (1 M rows, LSM tables, thread executor, 2 000
commits/s): setup 17.5 s, 860 shadow-oracle observations, **0 divergences**, no maintenance
panic.

## Open findings carried from P1 phases

- Rate dependence of write amplification (above).
- V3 at 1 % with row fetches (above).
- Representation memory per row (V4; criterion 2's narrowing).
- `Commit` maxima of 2–17 ms and an oversized reopen above `budget + 64 MiB` (Phase 13b) — not
  re-measured.
- Group commit undecided on this VM's device (Phase 10): needs a decision-grade host.
- RSS above the live heap (Phase 11) — not re-measured.
