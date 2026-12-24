# P2 findings

Phase 27 ([spec](../phases/phase-27-p2-measurements.md)): the final P2 engine measured against
the seven P2 exit criteria ([P2 plan](../p2-plan.md#p2-exit-criteria-targets-are-set-by-phase-18))
and the targets Phase 18 set ([Phase 18 results](phase-18-results.md#p2-targets-the-specs-target-rules-applied)).
Every target, gate and protocol is the one fixed before the data (decision log row 6; Phase 27
decision 2).

- **Measured commit:** `556a9e3` (27a/2's engine `0766432` plus 27b/0's suites). GCP runs
  `p27-p2-1..3`, suite `p2`, on GCE `c3-standard-4-lssd` Spot (Intel Xeon Platinum 8481C, local
  NVMe and `pd-balanced`), through the bench gateway; kernel `6.1.0-56-cloud-amd64` in every
  run; status `ok`, no failed command, no preemption. Figures and raw outputs:
  [phase-27-results.md](phase-27-results.md).
- **Criterion 6** is read from `p26-post-1..3` at `5aa44c4` (decision 17), because 27a/2 changed
  only the read and scan path.
- **Criterion 5 and the local parts of criterion 7** ran on the developer VM at the same
  `crates/` tree (spec note 5).
- **Statistic** (decision 3): a criterion is met when the median of three runs at one commit
  meets its target; bound gates hold in every run; ratio gates are taken within a run, then the
  median.

## P2 exit criteria

| # | Criterion (P2 plan) | Verdict | Evidence |
| --- | --- | --- | --- |
| 1 | E-shop benchmark on the decision-grade host: "the commit throughput and p99 targets are met with the fsync honest and the default durability mode" | **Met** | Closed loop 1 341 commits/s (median of 1 357, 1 314, 1 341; target ≥ 72; Phase 18: 36); checkout p99 at half load 4.514 ms from the scheduled start (target ≤ 10 ms; Phase 18: 884 ms), every run valid at 51.0–51.1 % of its closed loop; every `commit-disk` `valid: true`. Run as Phase 18's protocol (below) |
| 2 | Group commit: "at least 4× from W = 1 to W = 16 on that host's device, with no single `commit()` above a bound under saturation" | **Met** | Preallocated (the default since row 12) W16/W1: NVMe **4.47 ×** (4.47, 4.35, 4.62), pd **6.79 ×** (7.52, 6.50, 6.79); `over_100ms` 0 and max commit 38.6 / 36.0 / 38.6 ms. Phase 18: 0.94 × / 0.90 ×, max 206 ms; Phase 20 (`p20-commit-2..4`): 4.74 × / 7.53 × |
| 3 | Facets under filters: "counts for N facet indexes under a conjunction of filters are within the target at the catalog size. A stock or price update does not dirty unrelated facets" | **Met** | Facet p99 **14.643 ms** (14.643, 14.572, 14.770; target ≤ 338 ms; Phase 18: 1 015 ms), every facet op on the bitmap path (0 `NotCovered`); dirty inserts of brand, category, color, size and material 0 in every run (`[0,0,0,0,0,2640,339]`, `[…,2570,331]`, `[…,2616,337]`). Builds on Phases 24 and 24b |
| 4 | Analytics: "a column scan with aggregate on 10–50 M order lines is within a factor (target) of DuckDB on the same host" | **Met at 10 M and at 50 M** | 10 M: Q2 **2.77 ×**, Q3 **2.37 ×**; 50 M: Q2 **2.84 ×**, Q3 **2.43 ×** DuckDB 1.1.3 on one thread (target ≤ 3 ×; Phase 18: Q2 53 ×, Q3 60 ×); results equal DuckDB's in all six crosschecks. Two verdicts below |
| 5 | "Composite PK, unique and range secondary indexes, decimal/date/timestamp: covered by the model and the differentials. The crash loop covers them and DDL" | **Met** | Definition of done at the measured `crates/` tree (1 330 tests in the nextest run, plus the `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column` runs); a 300-run `release-checked` crash campaign, fresh seeds 1900–1949 × three storages × 0 / 50 % async, backup stream on: **300 of 300** (spec note 5). Builds on Phases 22 and 23 |
| 6 | "Write amplification follows change at every rate in the benchmark, including low rates. This closes P1's open item" | **Met** (the user's equal-work protocol, row 38; joint review, row 48) | Median `r` of `wa-eq-100` **4.159** (4.444, 4.159, 4.159; target ≤ 10; P1: 58.4 ×; `p26-pre-1`: 40.68); `wa-eq-100` ÷ `wa-eq` 0.9995 (gate [0.833, 1.2]); equal work in every run. Read from `p26-post-1..3` (decision 17). P1's 600-s protocol (`wa-lsm-100`) is reported only, at 15.47 × with debt |
| 7 | "No regression: P1 criteria 1, 3, 4, 6 and 8 still hold. Criterion 2 (larger than memory) holds for order tables with secondary indexes" | **Met, with a proxy** (P1 2, decision 16) **and a restatement** (P1 3, row 37(a)) | Table [below](#p1-criteria-under-criterion-7) |

## Criterion 1 — how it ran

Phase 18's protocol, unchanged (decision 7; decision log rows 6 and 44(f)): the closed loop
(`eshop-nvme`, 120 s, 8 clients) first, then a run paced at half that run's ops/s
(`eshop-half-nvme`), analytics unpaced, latency from the scheduled start, **no executor and no
preallocation** (the `eshop` command creates its engine with neither, as in Phase 18). The 180
ops/s paced runs of Phases 23–26 are ≈ 5 % of today's load and do not answer it.

| Run | Closed loop commits/s | Rate used (ops/s) | Achieved | % of closed loop | Checkout p99 (scheduled) | Service p99 | Checkout max |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `p27-p2-1` | 1 357 | 1 858 | 1 896 | 51.0 % | 4.544 ms | 2.330 ms | 184.6 ms |
| `p27-p2-2` | 1 314 | 1 800 | 1 838 | 51.1 % | 4.514 ms | 2.679 ms | 192.9 ms |
| `p27-p2-3` | 1 341 | 1 837 | 1 875 | 51.0 % | 4.511 ms | 2.191 ms | 179.3 ms |

The gate is the p99 (Phase 18); the tail above p99.9 is an open finding ([below](#open-findings)).

## Criterion 2 — fio and the two configurations

fio fdatasync p50: NVMe 75 µs (fresh and overwrite); pd 856 µs fresh, 272 µs overwrite (run 1).
The preallocated `commit-disk` is gated against fio's overwrite job (decision 8).

| Configuration | NVMe W16/W1 | pd W16/W1 |
| --- | --- | --- |
| preallocated (gated) | 4.47, 4.35, 4.62 → **4.47 ×** | 7.52, 6.50, 6.79 → **6.79 ×** |
| without preallocation (reported) | 5.78, 6.74, 7.81 → 6.74 × | 7.96, 8.65, 8.37 → 8.37 × |

## Criterion 4 — 10 M and 50 M separately

RizzDB warm is the bench's median of 5 warm runs; DuckDB warm is the median of its three gated
rounds (decision 6).

| Size | Q2 ÷ DuckDB (runs → median) | Q3 ÷ DuckDB (runs → median) | Results | Verdict |
| --- | --- | --- | --- | --- |
| 10 M | 2.74, 2.77, 2.86 → **2.77 ×** | 2.37, 2.38, 2.37 → **2.37 ×** | equal ×3 | **Met** |
| 50 M | 2.86, 2.80, 2.84 → **2.84 ×** | 2.43, 2.43, 2.44 → **2.43 ×** | equal ×3 | **Met** (gated as 10 M, Phase 25 decision 7, row 44(b)) |

- **History of Q3.** 3.02 × in `p25-post-1..3` (row 34(a)) and 3.14 × in `p25b-post-1..3` (row
  40(a)), both missed; 3.20 × at 50 M in `p25-analytics-50m-2` (one run). Phase 27's bounded item
  (27a) profiled Q3 on GCP (`p27-profile-1`: 101.1 ms, 3.16 ×), chose lever L1 (a code-domain
  filter in the FOR unpack loop, predicted 2.40 ×) and landed it in `0766432` (389 changed lines);
  `p27-q3check-1` measured 2.41 × (spec notes 1–2; row 45).
- **No regression from 27a/2** (decision 13): Q1 0.974 ×, Q2 0.994 × `p27-profile-1`'s standard
  build on the `p2` medians.
- **DuckDB's resolution** (reported): DuckDB prints whole milliseconds; the widest bands are at
  10 M: Q2's median run 2.73–2.81 ×, Q2's worst run 2.82–2.91 ×, Q3 2.33–2.41 ×. Every band is
  below 3 ×. DuckDB's user + sys time matches its wall time on Q2 and Q3 (single-thread compute).

## Criterion 5

At the measured `crates/` tree (`556a9e3` changed only `scripts/bench/gce-startup.sh` after
`0766432`), on the developer VM (spec note 5):

- **Definition of done:** all nine AGENTS.md commands passed, including the tests the spec names
  for criterion 5: the model differentials of lines, ordered indexes and DDL on every storage,
  composite keys, own-write uniqueness, uniqueness at the snapshot, composite unique with floats,
  the query differential and the model crate's tests.
- **Crash loop with them and DDL:** `crash_loop_recovers_every_time{,_with_lsm,_with_column_tables}`,
  `async_crash_loops_*`, `crashes_in_every_build_step`, `crash_loop_with_backup_stream`, and the
  300-run campaign: 300 passed, 0 failed, no panic, 472 s.
- Delivered by Phase 22 (memcomparable keys, composite primary keys, `Decimal`/`Date`/`Timestamp`,
  partial-column updates; ADR-0025–ADR-0027) and Phase 23 (unique, range and composite ordered
  indexes with online builds; ADR-0029–ADR-0030).

## Criterion 6 — where it was read

From [phase-26-results.md](phase-26-results.md#headline), `p26-post-1..3` at `5aa44c4`
(decision 17; row 46(b)): 27a/2's `crates/` diff is in the read and scan path only
(`encoding.rs` `select_i64`, `colscan.rs` `emit_puts`, their tests, `scan_costs.rs`), so the write,
checkpoint, compaction and `gc()` paths those runs exercise are unchanged; `p2-wa` was not
launched.

- **Protocol (b), equal work, chosen by the user** (row 38): `wa-eq-100` commits the same 600 000
  transactions at 100 commits/s that `wa-eq` commits at the default rate, each with P1's debt and
  `[100, 6000]` checkpoints and `gc()` rounds.
- **Gate:** median `r` 4.159 ≤ 10; ratio of the two rates' medians 0.9995 (within [0.833, 1.2]).
- **Plain Met, not narrowed** (the user at the joint review, row 48): the equal-work protocol is
  the user's decision on how the criterion is measured (row 38), taken before the runs, not a
  narrowing after them.
- **Reported:** under P1's time-based protocol (600 s at 100 commits/s, row 38), `wa-lsm-100`
  writes 15.47 × its WAL with debt (15.44, 15.47, 15.47) and 1.37 × in its window. The window
  has no flush; the figure is a fixed debt (a ≈ 6.5 MB flush and a ≈ 76 MB drain of the existing
  tree) divided by a 10 × smaller logical change, so it measures that fixed cost, not how write
  amplification follows change ([phase-26-results.md](phase-26-results.md)).
- Delivered by Phase 26's change-driven storage policy and manifest edit log (ADR-0036–ADR-0037),
  with Phase 25's column format.

## P1 criteria under criterion 7

| P1 | Criterion (P1 plan, short) | Where | Gate | Result | Verdict |
| --- | --- | --- | --- | --- | --- |
| 1 | LSM and column-primary tables pass the differential suite against the reference and each other, and the crash loop | local | tests pass | Definition of done (`lsm_engine_matches_the_reference_engine_on_identical_histories`, `column_engine_matches_model_on_3k_histories`, the crash loops); campaign 300 / 300 | **Met** |
| 2 | Data ≥ 4× the memory budget for both storages (real file system); P2: "for order tables with secondary indexes" | GCP, NVMe | binary's verdict `within bounds` and full verification, every run | `ltm` LSM (`--representations --ordered`) and column (`--ordered`), budget 64 MiB, 300 s: `within bounds` ×6; heap violations 0 of 352 / 355 / 354 (LSM) and 432 / 686 / 743 (column); metadata max 9.27–9.29 MiB and 7.70–7.73 MiB (bound 16 MiB) | **Met, proxy** (decision 16): table `big(k, ver, pad)` with a bitmap and an ordered index stands in for order tables; no orders-shaped run exists |
| 3 | Fresh snapshots covered by synchronous representations | local | tests pass | `forced_table_columns_at_visible_ts_is_covered`, `fresh_snapshots_are_covered_index` | **Met, restated** (row 37(a); accepted by the user, row 50): projections are retired, the forced column query is `TableColumns`; bitmap indexes keep the Phase 11 narrowing |
| 4 | Work bound in CI; p99.9 hold ≤ 1 ms (every class but `Commit`), `commit()` p99 ≤ 5 ms (`SimVfs`) | GCP + local | as stated, median | Worst non-`Commit` hold `Authority` 128 µs (reference) and 64 µs (LSM) in every run; `commit()` p99 **88.1 / 91.2 µs** (P1: 158 / 219 µs); `work_bound` in the definition of done | **Met** |
| 6 | Recovery loads persisted representations | GCP | every run: `loaded.builds` 0, `loaded.rebuilt` [], ratio ≤ 0.5 | LSM ratio 0.028–0.029 (loaded 43.1–43.4 ms, rebuild 1.52 s); column 0.015 (42.8–43.0 ms, 2.78–2.79 s) (P1: 0.046 / 0.030) | **Met** |
| 8 | No P0 regression; the 10-minute correctness run 0 divergences | GCP + local | 0 divergences, no maintenance panic, every run | 1 026, 986, 940 observations, 0 divergences, 0 panics (P1: 860); every older test in the definition of done | **Met** |

P1 criterion 5 is P2 criterion 6; P1 criterion 7 (V1–V4) is not in P2 criterion 7 (V1 was
deleted with projections, row 35(a)).

## Misses carried through P2

Every gate missed in Phases 18–26 was recorded and not moved (row 6). Status at the end of P2:

| Row | Phase | Miss | Status |
| --- | --- | --- | --- |
| 14 | 21 | (a) warm key range of 100 at 0.82 × pre (gate 0.5 ×); (b) `multi_get` of 100 random ids 0.90 × (gate 0.5 ×); (c) cart, price_stock, facet_global p50 above 1.1 × at 3.6 × the throughput, not checked at equal load | (a) **P3**: the row build went to Phase 25, then to P3 (row 28(f)); (b) **accepted** (random ids touch one block each); (c) **closed by the user at the joint review (row 57)**: superseded by the paced 180 ops/s runs gated at ≤ 1.1 × in every phase since 23 |
| 16 | 22 | commit p50 1.106 ×, history p50 1.18 × (attributed to the image by a control run); point by key cold 1.09 × / warm 1.22 × | Image part **accepted**; point by key **P3**: Phase 23's inline keys did not recover it (row 18), carried with the row build (row 28(f)) |
| 18 | 23 | paced history p50 2.15 × pre service time (gate 1.5 ×): the query layer's fixed cost | **P3** (the planner's fixed cost; rows 19, 23 kept it open through Phases 24–25; the P3 query engine) |
| 23 | 24 | closed-loop price-band dirty inserts 4.28 × (gate 0.85 ×); the paced, equal-work gate met at 0.80 × | **Accepted** (more work done, not more per change); its lesson, per-operation gates, applied from Phase 24b (row 24) |
| 27 | 24b | (a) paced facet_global p50 1.135 × (gate 1.1 ×); (b) forced bitmap lookup on the row table at 1 % 1.196 × (gate 1.15 ×) | **Closed** in Phase 25 (row 34(d)): (a) 34.9 µs, under the gate; (b) run-to-run spread |
| 31(a) | 25a | A9's typed kernel missed its local gate (2.37 ns a row; the isolated loop 1.0 ns, gap unexplained, no PMU) | **Accepted**: the authoritative check was the GCP ratio, and Q2 is met (2.73 × in Phase 25, 2.77 × now); the gap stays unexplained |
| 34 | 25a | (a) Q3 3.02 × DuckDB (gate 3 ×); (b) automatic choice at two points (column lookup at 50 % 1.436 ×; row counts+residual at 1 % 1.327 × in one run) | (a) **Closed** by 27a/2 (Q3 2.37 × at 10 M, 2.43 × at 50 M); (b) **accepted** (the single 0.35 constant of row 33(c); timing spread) |
| 40 | 25b | (a) "criterion 4 still met": Q3 3.14 ×; (c) column lookup at 50 % 1.546 × | (a) **Closed** by 27a/2; (c) **accepted** as row 34(b) |
| 43 | 26 | (a) `lsm-reads` LSM point by key warm 1.682 × (a bench race); (b) column-primary point by key warm 1.114 × (gate 1.1 ×); (c) `wa-eq-100` point read p50 1.261 × (gate 1.2 ×) | (a) **Closed** (bench settle fix, rerun 1.086 ×); (b) **accepted**; (c) **accepted for P2**, the point-read memtable bound goes to **P3** |

No P2 criterion is missed at the end of P2; the misses above are gates of individual phases.

## Open findings

- **Half-load checkout tail.** Checkout's p99.9 is 86.1, 38.1 and 87.4 ms and its maximum 184.6,
  192.9 and 179.3 ms, against a p99 of ≈ 4.5 ms. The service-time maximum equals the scheduled
  one (run 1: 184.57 ms), so the tail is in the operation itself, not in queueing. Checkout also
  retries (97, 120, 87 operations; 40, 54, 39 aborted) and skips out-of-stock carts. The run has no
  executor and no preallocation by Phase 18's protocol; the cause is not established
  (row 46(d)). Investigated in P3's Phase 28, with the production configuration (row 53).
- **The closest gate of P2:** NVMe preallocated W16/W1 at 4.35 × in run 2 (median 4.47 ×, gate
  4 ×; Phase 20: 4.74 ×). Without preallocation it is 6.74 ×.
- **Criterion 4's margins** are 0.14–0.23 × at Q2 (2.77 × at 10 M, 2.84 × at 50 M; run 1 at 50 M
  2.86 ×) and wider at Q3 (2.37–2.43 ×). Single-thread scans only (row 5).
- **Larger than memory is a proxy** (decision 16): the `big` table with a bitmap and an ordered
  index, not an orders-shaped table. An orders-shaped variant was estimated at ≈ 150–250 bench
  lines for the same mechanism (row 44(c)). **Accepted by the user at the joint review (row 49);**
  the orders-shaped run is planned for P3's Phase 28.
- **P1's time-based write-amplification protocol** still reads 15.47 × with debt at 100
  commits/s over 600 s (reported, row 38); the gate is the equal-work protocol.
- **Open P3 items** (engine):
  - the LSM's open-fd bound: one fd per run, ≈ 24 per million lines; needs an ADR (row 33(d));
  - the index-attach catch-up bound: rounds, not work, so one `maintain()` call can run for
    minutes under write saturation (row 37(d));
  - the WAL tail of exported backups grows by one preallocated 4 MiB segment per backup without
    a checkpoint (row 42(b));
  - the engine's settle points: `maintain_storage` cannot say "busy" (`CompactStep::Busy`), and
    close abandons a multi-step compaction (row 43(e));
  - the point-read memtable bound with 26a/4's ≈ 20 × larger memtables (row 43(c));
  - the row build of keyed and range reads (rows 14(a), 16, 28(f)) and the query layer's fixed
    cost (rows 18, 23).
- **Known limits, not gated:** adversarial flush-size streams (≈ log2(O/f) rewrites per byte, row
  39(b)); group fragmentation after `ADD COLUMN` plus random updates (row 29(d)); hard links in
  backup were cut, so `StdVfs::export` copies only (row 41).
- **Measurement notes:** DuckDB's 1 ms resolution (bands above); the gateway VMs and the
  developer VM have no PMU (rows 31(a), 44(e)); the image is not pinned, so the kernel is recorded
  per run (row 16).
- **Spend** from billing (the user, 2026-11-25): 127.50 Kč (≈ $5.6) for November 2026, which
  holds all of P2's GCP use, with 0 savings; the estimate had been ≈ $6.7–10.8
  ([brief](../p2-review-brief.md#spend)).
