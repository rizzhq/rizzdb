# Phase 27 — P2 measurements, a bounded Q3 scan item, findings and review brief

- **Status:** Implemented. Phase 27 is closed (2026-11-24) with no miss
  ([results](../experiments/phase-27-results.md), [Outcome](#outcome)): every P2 exit criterion
  is met on `p27-p2-1..3` at `556a9e3`, criterion 7 with a proxy and a restatement accepted at the joint review
  ([findings](../experiments/p2-findings.md)); Q3 went from 3.16 × to 2.37 × DuckDB with one fix
  item. P2 is complete and awaits the joint review ([brief](../p2-review-brief.md)); P3 is
  drafted in [p3-plan.md](../p3-plan.md).
- **Approval:** Approved (2026-11-24) by the coordinator after one agent review round (4 high,
  7 medium, 9 low, every finding resolved in the [Review log](#review-log); the fixes revise
  rules and the run plan, not the design, so no second round). The four open questions of the
  first draft were decided by the coordinator (decision log row 44; decisions 16–19). The user
  delegated P2's remaining decisions to the coordinator.
- **Plan section:** [`docs/p2-plan.md#phase-27--p2-measurements-and-review`](../p2-plan.md)
- **ADRs:** none new. The fix item (27a/2) stays inside ADR-0034 (column format v2 and the scan);
  if its design needs a change to an ADR rule (for example the check modes), it stops and goes
  back to the coordinator.
- **Size:** M (one fix item of at most ≈ 500 changed lines, bench and suite changes, five
  gateway launches plus three conditional ones, three records).
- **Inputs:** [P2 plan](../p2-plan.md) (exit criteria, targets from Phase 18, the measurement
  environment), [P2 decision log](../p2-decision-log.md) rows 1–44 (rows 5, 6, 16, 25, 31, 34,
  38, 40, 43 and 44 above all), [Phase 18 results](../experiments/phase-18-results.md) (targets),
  the results of Phases 20–26, the [Phase 25 spec](phase-25-column-format-v2-and-projections-retired.md)
  (decision 7: Phase 27 gates the 50 M comparison), [P1 findings](../experiments/p1-findings.md)
  and the [Phase 17 spec](phase-17-p1-measurements.md) (the P1 equivalent).

## Goal and exit criteria

Measure the final P2 engine against the seven P2 exit criteria on the decision-grade host,
three runs per criterion, after one bounded attempt at criterion 4's open Q3 miss; then record
the findings, the review brief and a draft P3 plan.

1. **27a, profile.** One GCP run profiles Q3 at the Phase 26 close, and a local breakdown
   gives a cost model of Q3's scan per row and per group. The per-step figures sum to within
   10 % of Q3's warm time **in the standard release build** of the same run (GCP) and of the
   local pinned breakdown; the profiling build's Q3 is reported beside it.
2. **27a, fix or recorded miss.** Either one fix item (≤ ≈ 500 changed lines) lands whose
   prediction (decision 5) puts Q3 ≤ 2.8 × DuckDB (one thread) on the GCP host, with results
   equal DuckDB's, the scan's counters exact and decision 13's no-regression line met; or the
   escalation line fires, the coordinator decides, and the miss is recorded. No fix item
   without a prediction at or below 2.8 ×.
3. **27b, measurements.** Every P2 criterion 1–7 has a verdict from the rule in decision 3:
   criteria 1–4, the GCP parts of 7 and (unless decision 17 reuses `p26-post`) criterion 6 from
   three gateway runs at one commit (decision 3's definition); criterion 5 and the local parts
   of 7 from the definition of done and a crash campaign at that commit.
4. **27c, records.** [`docs/archive/experiments/p2-findings.md`](../experiments/p2-findings.md),
   [`docs/p2-review-brief.md`](../p2-review-brief.md) and a draft
   [`docs/p3-plan.md`](../p3-plan.md) (Draft, for the joint review), as listed in
   [Records](#records-27c).
5. **Spend.** The phase stays inside its cap ($4.0 at the all-in rate, decision 14); the user's
   hard limits hold (≤ ≈ $5 per launch, ≤ ≈ $20 for P2). The billing console cannot be read
   from this session (gcloud billing is not open to the agent), so the spend is reported as an
   estimate and the user checks billing at the final review.

## Scope

**In:**
- 27a: a profile suite and a local Q3 breakdown (bench-side replicas, no engine timers); one
  fix item in the column scan's filter path (or the executor), chosen from the profile; one GCP
  check of Q3 after the fix.
- 27b: suites `p2` and `p2-wa` in `scripts/bench/gce-startup.sh`, bench-only changes they need
  (suffixed analytics outputs, cleanup, a half-rate e-shop run, labelled extra DuckDB rounds);
  three `p2` launches and three conditional `p2-wa` launches; the local criterion 5 and
  criterion 7 checks; `docs/archive/experiments/phase-27-results.md`.
- 27c: the three records; at phase close the README milestone and the P2 plan's status.

**Out:**
- Any change to a target, a gate or a protocol fixed by Phase 18, an earlier phase or the user
  (rows 6, 38).
- Engine work beyond 27a/2: the P3 items of rows 33(d), 37(d), 42(b), 43(c) and 43(e) stay open
  and go to the brief and the P3 draft.
- Larger machines, ARM, multi-thread scans (criterion 4 is against DuckDB on one thread, row 5),
  a gateway change (decision 18).
- V1–V4 (not in P2 criterion 7; V1 was deleted with projections, row 35(a)) and the
  `lsm-reads`/`facet-sel` no-regression sets (Phases 25b and 26 have their latest figures).
- A second agent review of the records (they cite the results and the decision log).

## Part 27a — the bounded Q3 scan item

### What Q3 is and where its time goes

- **Query** (`crates/rizzdb-bench/src/eshop.rs`, `analytics_query_defs`): `SUM(amount) GROUP BY
  category` over `order_lines` with `day >= from_day`, the last 7 of 365 days (selected
  fraction `f` = 0.0192). Column-primary, compacted to 258 deep groups of ≈ 38 760 lines;
  `day` (`Date`, 9 bits FOR) is random per line, so zones skip nothing. DuckDB 1.1.3 runs the
  same query on `BIGINT` columns (`duckdb_queries`).
- **Path:** `crates/rizzdb-txn/src/lsm/colscan.rs` (`next_chunk`, `slice`, `emit_puts`: the
  filter slot is decoded over the slice with `decode_over`, tested per value with the raw
  `i64` bounds of A10b, and the kept rows' `category` and `amount` are gathered with
  `ValueChunk::gather`); FOR unpacking and the fused check in
  `crates/rizzdb-lsm/src/encoding.rs` (`FusedCheck`); the stream's bulk append into ≈ 24
  executor batches; the per-batch typed kernel of A9 in `crates/rizzdb-query/src/{exec,kernels}.rs`.
- **Counters** (every Phase 25/25b post run): values decoded per row 1.0384, fused checks per
  row 1.00 (516 abandoned: the gathered slots), `rows_merged = rows_local = 0`, 258 of 258
  groups bulk, `crc_bytes` 45.0 MB (Q1 22.5 MB: Q3 also reads, CRCs and structurally checks the
  whole `category` and `amount` chunks to gather 1.9 % of them).
- **Figures.** Phase 25's model: 50 ms (1.6 ×), 44 ms with word-wise unpacking. Local after
  A10b (spec note 13): 75.9 ms (2.34 × against 32.4 ms). GCP: 99.7 ms (`p25-post-1..3`,
  3.02 ×) and 101.1 ms (`p25b-post-1..3`, 3.14 ×; DuckDB printed 32, 32, 33 ms). Q2 moved less
  between hosts (89 → 98 ms) than Q3 (76 → 100 ms), so part of Q3's cost is host-sensitive, and
  the model has never accounted for ≈ 30 ms of the local figure. The gate needs ≈ 10 ms off Q3
  on GCP; 2.8 × of 32–33 ms is 90–92 ms.
- **No hardware counters anywhere so far.** The developer VM has neither a `perf` package nor
  a PMU (row 31(a); spec note 13), which is why A9's 1.6 ns gap was never explained; the GCP
  VMs have no PMU either (decision 18).

### Already done (not candidates)

Dense groups and the move-through/bulk append (A5–A6b); word-wise unpacking, the one lever of
A10; the typed fused check, raw filter bounds, bulk row ids, whole-slice decode into the
output and clean slices counted without walking sequences (A10b); the per-batch typed kernel
(A9; Q3 groups only ≈ 190 000 rows, ≤ 1 ms); the batched column fetch (A10c; bitmap lookups,
not scans). Cut and left to P3: RLE (A8; `day` is random, so it would not help) and the
per-entry DICT `select` (A7; `day` is FOR, not DICT). Out of bounds: skipping or weakening the
CRC and structural checks of gathered chunks (ADR-0034's trust boundary), filling the block
cache from scans (Phase 25 decision 5), sorting or clustering by `day` (changes the data),
parallel scans (row 5).

### Candidate levers (the profile chooses; none is designed here)

| # | Lever | Expected saving on Q3 (10 M) | Evidence |
| --- | --- | --- | --- |
| L1 | **Code-domain filter.** Compare `day`'s FOR deltas against bounds rebased once (`lo − base`, `hi − base`), producing the kept positions in the unpack loop, without a decoded `i64` column, a validity vector and a per-value closure over `ColumnVec` per slice; the fused check folded on the same pass | 5–12 ms | Model rows "decode and fused-check `day`" (9 ms) and "compare" (5 ms); 10 M × 9 bytes written and re-read per run; Q3's host-sensitive gap is on this per-value path (Q2 has no filter) |
| L2 | **Fewer `next_chunk` calls for selective scans.** Q3 keeps ≈ 19 rows of 1 024 a slice, so ≈ 9 800 calls deliver ≈ 190 000 rows; let a filtered slice span more of the group when the stream bulk-appends | 3–13 ms | Model row "≈ 9 800 `next_chunk` calls" (15 ms at the kept 1.5 µs); ≈ 0.31 µs a call measured locally, but at `work_batch` 64, not 1 024 (Phase 25 spec, "Constants"; the Q2 model's sensitivity line: "a `next_chunk` at today's 0.31 µs would save 12 ms"), so the per-call cost at Q3's batch is unmeasured; `scan-costs` measures it at 1 024 and 65 536 |
| L3 | **Per-slice scratch.** On Q3's bulk slices (`n == r.len()`, `colscan.rs` `emit_puts`, no `pass` mask since A10b) `emit_puts` still allocates a decoded `Column` for `day`, `kept`, `at_range`, the expanded `kept` and `kept_puts` per slice; reuse buffers owned by the scan | 1–3 ms | ≈ 9 800 slices × ≈ 5 allocations; not in any model |
| L4 | **Whatever the GCP profile names** for the 76 → 100 ms host gap, if it is not L1–L3 (for example a branchy loop or a cache effect of the 8481C) | unknown | `p25-post`/`p25b-post` against A10b's local figures |

### Item 27a/1 — profile and cost model

- **Bench:** `eshop-analytics --only-query 3` (new flag): with `--reuse`, only Q3's warm passes
  run, so a profile samples Q3 alone. `scan-costs` gains Q3 step replicas (filter decode and
  test, gather, stream, executor, per call), bench-side like its existing replicas; no timer is
  added to the engine.
- **GCP, suite `q3-profile`** (added in this item, bench and script only), in this order:
  1. the **standard release build** (the VM's normal build): `eshop-analytics --lines 10000000`
     with the DuckDB side (as suite `analytics`). Its Q1–Q3 warm figures are the profile's
     reference, the prediction's base (decision 5) and the no-regression base (decision 13);
  2. `scan-costs --lines 2000000` from the standard build (the GCP constants);
  3. `apt-get install linux-perf` (Debian 12); a **profiling build** in
     `CARGO_TARGET_DIR=target/prof` with `RUSTFLAGS=-Cforce-frame-pointers=yes` and
     `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only`; two `eshop-analytics --reuse --only-query 3`
     runs of that binary on step 1's directory under `perf record -e cpu-clock -g`;
     `perf report --no-children` and `perf annotate` of the top symbols to text files. The
     profiling build's Q3 is reported beside step 1's.
- **Local:** the same `scan-costs` breakdown pinned (`taskset -c 0`), median of 7.
- **Output:** an implementation note with Q3's per-step ns per row and per group on both hosts,
  summing to within 10 % of the standard-build warm Q3 (exit 1); each lever's predicted GCP
  ratio; the chosen lever.

### Item 27a/2 — the fix

- **Prediction rule** (decision 5; decision log row 44): predicted GCP Q3 = `p27-profile-1`'s
  standard-build Q3 minus, for each step the lever changes, that step's GCP time × the local
  fraction the lever removes from it. Predicted ratio = that ÷ `p27-profile-1`'s own DuckDB Q3
  (decision 6's reading). **Escalation line:** if the chosen lever does not predict ≤ 2.8 ×,
  the item stops before code is written and the coordinator decides: **one** more attempt with
  a different lever (or pair) inside the same ≈ 500 lines, or record the miss and go to 27b.
  There is no third attempt.
- **Bound:** ≈ 500 changed lines, `git diff --shortstat <range> -- crates/`, tests included.
  If review-required tests push it over, the coordinator decides as in row 41.
- **Acceptance:**
  - Q1–Q3 equal DuckDB's results (`eshop_analytics_completes_at_small_scale` and a local 10 M
    run); exit 3's counters of Phase 25 unchanged or changed as the note predicts;
  - the scan's property tests (`scan_equals_merge_all`, the colscan tests) green, plus
    mutation-checked tests for the new path;
  - **local Q3 falls by at least 80 % of the lever's predicted local saving** (pinned, median of
    7, the item's commit against its parent);
  - decision 13's no-regression line, read on `p27-q3check-1`;
  - review: `/code-review` at `high`, `ultra` if the fused check or a check mode changes; a
    300-run `release-checked` crash campaign only if the diff leaves the read path.
- **GCP check:** `p27-q3check-1` (suite `analytics`, the Phase 25a retro: read the ratio where
  the gate is read before the decision-grade runs). Above 3 × there, the coordinator decides
  whether 27b measures as is.

## Part 27b — P2 measurements

### Criteria, commands and gates

Targets are Phase 18's ([results](../experiments/phase-18-results.md#p2-targets-the-specs-target-rules-applied)),
unchanged (row 6). "Median" means the median of the three runs; "every run" means each of them.
`p26-post` figures are the medians of `p26-post-1..3` with Phase 26's statistic named.

| P2 | Command (suite) | Gate | Latest figure |
| --- | --- | --- | --- |
| 1 | `eshop --dir /mnt/nvme/eshop` (`p2`; 120 s, 8 clients, closed loop) | commits/s ≥ 72, median | 1 347 commits/s, median of `p26-post-1..3` |
| 1 | `eshop --dir /mnt/nvme/eshop-half --rate <½ of eshop-nvme ops/s>` (`p2`; Phase 18's protocol unchanged, decision 7) checkout p99 (from the scheduled start) ≤ 10 ms, median; valid only if the run's achieved ops/s is 50 % ± 5 % of the same run's `eshop-nvme` (else a failed command, decision 3); the rate used, service-time p99, maxima and stall counters reported | **not measured since Phase 18** (884 ms); since Phase 23 the paced runs are at 180 ops/s, ≈ 5 % of today's load (checkout p99 0.95 ms, `p26-post-1`) |
| 1 | fio and `commit-disk` of the same run | fsync honest: every `commit-disk` `valid: true` | every run since Phase 18 |
| 2 | `commit-disk --dir /mnt/{nvme,pd}/commit-disk --preallocate --fio-p50-us <overwrite p50>` (`p2`) | W = 16 ÷ W = 1 ≥ 4 × on NVMe and pd, median; every run: `over_100ms` 0 and max commit < 100 ms | 4.74 × / 7.53 ×, max 47.2 ms (`p20-commit-2..4`) |
| 2 | the same without `--preallocate` | reported | 6.62 × / 7.78 × |
| 3 | `eshop-nvme` above | facet p99 ≤ 338 ms, median and every run; every facet op `FacetPath::Bitmap` (0 `NotCovered` fallbacks); dirty inserts of brand, category, color, size, material 0, every run | facet p99 14.70 ms (median of `p26-post-1..3`); dirty inserts `[0, 0, 0, 0, 0, 2621, 339]` (`p26-post-1`) |
| 4 | `eshop-analytics --lines 10000000` + DuckDB 1.1.3 (`p2`) | Q2 and Q3 warm ÷ DuckDB 1 thread warm, per run, median ≤ 3 × (decision 6's reading); results equal DuckDB's, every run | Q2 2.77 ×, Q3 **3.14 ×** (`p25b-post-1..3`) |
| 4 | the same at `--lines 50000000` (`p2`, outputs suffixed `-50m`) | **gated as the 10 M line** (Phase 25 decision 7: "Phase 27 gates it"); the findings give its own verdict | Q2 2.84 ×, **Q3 3.20 ×** (`p25-analytics-50m-2`, one run) |
| 5 | local, [below](#criterion-5-and-the-local-part-of-criterion-7) | every test and the campaign pass | every definition of done since Phase 22 |
| 6 | `latency --storage lsm --commits 600000 --checkpoint-commits 6000 --gc-commits 100 --commit-rate 100` (`wa-eq-100`) and without `--commit-rate` (`wa-eq`) (`p2-wa`, or `p26-post` by decision 17) | median `r` (`with_debt_over_wal` = `write_amplification_with_debt ÷ write_amplification[0]`) of `wa-eq-100` ≤ 10; ratio of the two commands' medians of `r` in [0.833, 1.2] (a cross-run ratio, decision 3's exception); equal work every run (600 000 commits, `harness_checkpoints_gc: [100, 6000]`) | median `r` 4.159; ratio 0.9995 (`p26-post-1..3`) |
| 6 | `latency --seconds 600 --storage lsm --commit-rate 100` (`wa-lsm-100`, same suite) | reported next to the gate (row 38) | 124.9 / 148.4 with debt (`p25b-post-1..3`) |
| 7 (P1 4) | `latency --seconds 60` (reference) and `--storage lsm --representations index` (`p2`) | p99.9 hold ≤ 1 ms for every class but `Commit`, `commit()` p99 ≤ 5 ms, median; `work_bound` in the definition of done | P1: holds ≤ 256 µs, `commit()` p99 158 / 219 µs |
| 7 (P1 6) | `recovery --storage lsm` and `--storage column`, `--rows 1000000` (`p2`) | every run: `loaded.builds == 0` and `loaded.rebuilt == []`, and the tool's ratio line (loaded ÷ forced rebuild) ≤ 0.5 (`main.rs` `recovery`, its `verdict` line; Phase 14's gate under P1 criterion 6) | P1 0.046 / 0.030; LSM 0.029 (44.46 ms ÷ 1.51 s, `p26-post-1`) |
| 7 (P1 8) | `correctness --seconds 600` (`p2`) | 0 divergences, no maintenance panic, every run | P1: 0 of 860 |
| 7 (P1 2) | `rizzdb-memory larger-than-memory --dir /mnt/nvme/ltm --budget-mib 64 --seconds 300 --representations --ordered` (LSM) and `--storage column --ordered` (`p2`) | every run: the binary's own verdict `within bounds` (`heap_violations` 0 and `metadata_max` within its bound, `memory.rs` `larger-than-memory`) and its full verification | Phase 23 note 17, developer VM: 0 of 421 above (LSM, ordered) |
| 7 (P1 1, 3) | local, below | pass | every definition of done |

P1 criterion 2 reads "Data at least 4× the configured memory budget works for both storages
(real file system)"; P2 criterion 7 requires it "for order tables with secondary indexes", and
the `big` table with its indexes stands in for them (decision 16). Criterion 7's P1 criteria 4,
6 and 8 run on `SimVfs` (row 4), so they are host-independent; they run in `p2` anyway
(decision 10).

### Criterion 5 and the local part of criterion 7

At the measured commit, on the developer VM, one after another with nothing else running:
- **The definition of done** (AGENTS.md), including `RIZZDB_LSM_TINY=1`, plus one
  `RIZZDB_STORAGE=column` nextest run. It contains, by criterion:
  - composite primary keys, unique and range secondary indexes, `Decimal`/`Date`/`Timestamp`
    (P2 5): `lines_histories_match_the_model_on_every_storage`,
    `ordered_index_histories_match_the_model_on_every_storage` and
    `ddl_histories_match_the_model_on_every_storage` (`crates/rizzdb-txn/tests/differential.rs`),
    `composite_keys_on_every_storage` and `own_write_uniqueness_matches_a_model` (`keys.rs`),
    `uniqueness_at_the_snapshot` and `composite_unique_with_floats` (`ordered_indexes.rs`), the
    query differential (`crates/rizzdb-query/tests/differential.rs`), the model crate's own tests
    (`tests/model`);
  - the crash loop with them and DDL (P2 5, P1 1): `crash_loop_recovers_every_time{,_with_lsm,
    _with_column_tables}`, `async_crash_loops_*`, `crashes_in_every_build_step`,
    `crash_loop_with_backup_stream` (`crates/rizzdb-bench/tests/crash_loop.rs`);
  - P1 1's differentials: `lsm_engine_matches_the_reference_engine_on_identical_histories`,
    `column_engine_matches_model_on_3k_histories`;
  - P1 3 as restated by row 37(a): `forced_table_columns_at_visible_ts_is_covered`
    (`crates/rizzdb-query/tests/differential.rs`), `fresh_snapshots_are_covered_index`
    (`crates/rizzdb-txn/tests/differential.rs`);
  - P1 4's work bound: `crates/rizzdb-txn/tests/work_bound.rs`.
- **A 300-run `release-checked` crash campaign:** `rizzdb-experiment crash --rows 300
  --iterations 2`, fresh seeds 1900–1949 × reference, LSM and column-primary storage × 0 % and
  50 % `--async-percent`, with the backup stream (row 42(a)); 300 of 300 pass.

### Suites (item 27b/0)

Two new suites, so one Spot preemption loses at most one of them, and the 2-hour equal-work
runs do not delay the rest. Durations come from the named `run.log`s: each `== name: cmd
(time)` line is a command's start, so a command's duration is the gap to the next `==` line, and
the `finished:` line closes the last; setup (apt, toolchain, build) is ≈ 1.7 min a run.

**`p2`** (≈ 58 min):

| Command | Source of the estimate | min |
| --- | --- | --- |
| fio nvme, pd, nvme overwrite, pd overwrite | `p20-commit-*` | 2.5 |
| `commit-disk` × 2 disks × with and without `--preallocate` | `p20-commit-3` (2.9 each) | 11.6 |
| `eshop-nvme`, then `eshop-half-nvme` at `half_rate eshop-nvme` | `p26-post-1` (2.6), `p18-baseline-1` (2.9) | 5.5 |
| `eshop-analytics` 10 M + du + DuckDB | `p25b-post-1` | 1.2 |
| `eshop-analytics` 50 M + du + DuckDB (suffix `-50m`) | `p25-analytics-50m-2` | 6.0 |
| `latency-reference`, `latency-lsm --representations index` | `p18-baseline-1`, `p26-post-1` | 2.3 |
| `recovery-lsm`, `recovery-column` | `p26-post-1` (0.7), `p18-baseline-1` (1.1) | 1.8 |
| `correctness --seconds 600` | 600 s + 17.5 s setup (P1) | 10.5 |
| `ltm-lsm`, `ltm-column` (`rizzdb-memory`) | Phase 23 note 17 (LSM, ≈ 7 min); `--storage column --ordered` has never run, so ≈ 8 min is a guess until 27b/0 times it locally | 15 |
| **Total with setup** | | **≈ 58** |

**`p2-wa`** (≈ 126 min; launched only under decision 17): `wa-eq-100` (103.1, `p26-post-1`),
`wa-eq` (10.4), `wa-lsm-100` (10.2), setup 1.7.

The item also:
- makes `half_rate` refuse instead of falling back: today it substitutes 2 000 ops/s when
  `eshop-nvme.txt` has no `ops/s` line (`${ops:-2000}`, `gce-startup.sh` `half_rate`), so a
  failed closed-loop run would yield a gated p99 at 1 000 ops/s. With no figure, `eshop-half-nvme`
  is skipped and written to `failures.txt`; otherwise the rate used is written to
  `eshop-half-rate.txt`;
- gives `suite_analytics` and `duckdb_side` a suffix argument used for **every** file they
  write (`eshop-analytics`, `analytics-du`, `duckdb`, `duckdb-install`, `crosscheck`, the
  `.time` file), and `crosscheck` reads the suffixed RizzDB and DuckDB outputs;
- before the 50 M load: `rm -rf /mnt/nvme/analytics` and `rm -f /mnt/nvme/duck.db*
  /mnt/nvme/lines.csv`;
- adds `/mnt/nvme/ltm*` to `run_cmd`'s cleanup;
- prints the extra DuckDB rounds (decision 6) in a block of their own;
- **acceptance:** `RIZZDB_SUITE_DRY=1` lists both suites with distinct output names; a local
  small-scale smoke runs the analytics part at two sizes in one directory tree, with both
  crosschecks equal; every other new command line runs once locally at small sizes; the
  `ltm --storage column --ordered` run is timed locally at the suite's settings; no engine
  change.

### Measurement

**Run plan** (the gateway: `c3-standard-4-lssd` Spot only, one VM at a time, ≤ 12 launches a
day, ≤ 4 h a run). Costs at three rates: the VM's Spot rate, $0.08–0.09/h; the billing-derived
Compute rate, ≈ $0.13–0.15/h (row 25: 45.4 Kč of Compute for ≈ 13 machine-hours plus boots,
local SSD and `pd-balanced` included); and the **all-in rate, ≈ $0.26/h** (row 25: 77.5 Kč ≈
$3.4 for ≈ 13 machine-hours, the gateway, registry, DNS and storage included), the upper bound.

| Run | Commit | Suite | Duration | Cost (VM / Compute / all-in) |
| --- | --- | --- | --- | --- |
| `p27-profile-1` | 27a/1's commit (Phase 26 engine) | `q3-profile` | ≈ 20 min | $0.03 / $0.05 / $0.09 |
| `p27-q3check-1` | 27a/2's last commit | `analytics` | ≈ 4 min | $0.01 / $0.01 / $0.02 |
| `p27-p2-1..3` | the measured commit | `p2` | 3 × ≈ 58 min | $0.25 / $0.41 / $0.75 |
| `p27-wa-1..3` (decision 17) | same | `p2-wa` | 3 × ≈ 126 min | $0.53 / $0.88 / $1.64 |
| **Planned, boots included** | | | ≈ 10.0 h (≈ 3.6 h without `p2-wa`) | $0.80–0.90 / $1.30–1.50 / **$2.60** ($0.94 without `p2-wa`) |
| Contingency: one repeat of each suite (`q3-profile`, `p2`, `p2-wa`) | | | ≈ 3.4 h | $0.27–0.31 / $0.44–0.51 / $0.88 |
| **Phase cap** | | | | **$4.0 all-in** |

- **The measured commit** is one hash for every decision-grade run: the commit after 27a/2 and
  27b/0, or after any later bench-only fix. A bench-only fix after `p27-p2-1` (or later)
  restarts the set at the new hash (decision 3).
- `p27-p2-1` is read before `-2` and `-3` launch, so a harness defect costs one run, not three
  (Phase 25a retro).
- Wall time ≈ 10 h serial (≈ 3.6 h without `p2-wa`). The largest single launch is ≈ $0.56
  all-in, far below ≈ $5.
- The kernel is recorded per run (`host.txt`); decision 13 covers a kernel change.

**P2 spend so far** (estimates except where billing is named):

| Part | Basis | $ |
| --- | --- | --- |
| Through 2026-11-17, Phases 18–23 (≈ 13.0 machine-h in the `run.log`s) | billing console (the user), row 25: 77.5 Kč | 3.4 |
| Phases 24, 24b, 25, 25b, 26 (with `p26a-check-1`): 1.58 + 1.97 + 5.70 + 1.28 + 14.69 ≈ 25.2 machine-h | `run.log` start to `finished` × $0.08–0.09/h (+ fixed services 0.45–0.6), × $0.13–0.15/h (+ 0.45–0.6), or × $0.26/h all-in | 2.5–2.9, 3.7–4.4, or 6.6 |
| **Total so far** | | **≈ 5.9–10.0** |
| Phase 27, planned with contingency | above | ≤ 3.5 all-in (cap 4.0) |
| **P2 total after Phase 27** | | **≤ ≈ 13.5 all-in** (≤ 14.0 at the cap) |
| **Remaining under ≈ $20** | | **≥ ≈ 6.5** after Phase 27 (≥ ≈ 10.0 before it) |

The results docs' own spend lines (rows 27, 34, 40, 43 and the Phase 24–25 results) add up to
≈ $6.2–6.7 with the fixed services, inside the range above. The spend is reported as an
estimate; the user checks billing at the final review.

## Decisions

1. **Approval route.** Phase 27 is a measurement phase with one bounded fix item, so the spec
   gets one agent review round, then the coordinator. The fix's design is a note in 27a/2,
   reviewed with its code.
2. **Targets and protocols are not moved.** Every gate above is Phase 18's target or a protocol
   the user or an earlier phase fixed (rows 5, 6, 38; Phase 25 decision 7). Phase 27 restates
   them; it does not refine them after seeing data.
3. **Decision-grade rule.** A criterion is met when the median of three runs at one commit (one
   hash, every run after the last bench fix, the `p2-wa` runs included) meets its target. Bound gates ("no commit ≥ 100 ms",
   "0 divergences", the `ltm` and `recovery` verdicts, "results equal DuckDB's", "dirty inserts
   0", "0 `NotCovered`") must hold in every run. Ratio gates are taken within a run (RizzDB ÷
   DuckDB of the same VM), then the median; the one exception is criterion 6's ratio of the two
   commands' medians of `r`, which is across runs by Phase 26's definition. A run that is
   preempted or ends `failed` is repeated; one that ends `partial` keeps its complete commands,
   and only the failed command is repeated. A command that fails twice is recorded as a miss.
4. **On a miss.** The miss is recorded with its figures and mechanism, the gate is not moved,
   and the coordinator decides: accept it for P2 with a named P3 item (as rows 34, 40, 43), or
   a bounded bench fix and a re-run when the evidence points at the harness (as row 43(a)).
   Every miss goes into the findings and the review brief. No engine fix in 27b.
5. **27a's line is 2.8 × predicted on the GCP host** (decision log row 44). Phase 25a's local
   protocol said 2.34 × and GCP said 3.02 ×, so a local ratio is not evidence. The prediction
   applies the lever's local saving, as a fraction of the steps it changes, to those steps' GCP
   time in `p27-profile-1`'s standard build, over that run's own DuckDB Q3. The 0.2 × margin
   covers DuckDB's 1 ms resolution (≈ 3 % at 32–33 ms) and run spread (Q3 3.01–3.16 × across six
   runs). Above the line, the coordinator decides before code, with at most one further attempt.
6. **DuckDB's reading is fixed and its resolution stated.** RizzDB warm is the bench's median of
   5 warm runs (`Q1-Q3 warm median of 5`); DuckDB warm is the median of the three rounds in the
   `== warm threads=1 (3 rounds)` block of `duckdb.txt`, as in Phases 18–25b. The findings give
   each ratio's band (RizzDB ÷ (d ± 0.5 ms)), DuckDB's user + sys times, and the mean of five
   extra warm rounds printed in a separately labelled block, all reported only. Changing the gate
   to the finer figure would change a protocol after the data (row 6).
7. **Criterion 1's checkout p99 uses Phase 18's protocol unchanged** (row 6): a run paced at
   half the same run's closed-loop rate (`half_rate`, as `suite_baseline`), analytics unpaced,
   latency from the scheduled start, no executor added and no preallocation (the `eshop`
   command creates its engine with neither, as in Phase 18). The findings record that criterion
   1 ran that way. Maxima and stall counters are reported. The 180 ops/s paced runs of
   Phases 23–26 are not that load and do not answer it.
8. **Criterion 2 gates the default configuration.** Real files preallocate the WAL by default
   since row 12, so the preallocated `commit-disk` is gated (against fio's overwrite job, as
   Phase 20); without preallocation is reported.
9. **Criterion 6** is decided by decision 17.
10. **Criterion 7's P1 parts run in `p2`.** P1 criteria 4, 6 and 8 are `SimVfs` figures, cheap
    to run three times on the gateway, and that keeps every P2 figure on one host and commit.
    P1 criterion 2 (larger than memory) runs on the NVMe disk (a real file system, as P1
    required).
11. **Criterion 5 is local.** Correctness coverage is in the tests; a 300-run campaign with
    fresh seeds at the measured commit is the three-run equivalent for the crash loop.
12. **Two suites, the first `p2` run read first** (see Run plan).
13. **One no-regression rule for 27a/2.** GCP Q1 and Q2 warm ≤ 1.1 × the standard-build figures
    of `p27-profile-1`, read on `p27-q3check-1` and confirmed on the medians of `p27-p2-1..3`.
    The local pinned A/B (median of 7) is supporting evidence only. If a run's kernel differs
    from `p27-profile-1`'s, a control run of the profile commit on the new kernel is made, as in
    row 16. No Phase 27 gate reads a single pre run (Phase 26 retro): every other gate is a
    fixed target on three runs or a within-run ratio.
14. **Budget.** Phase cap $4.0 at the all-in rate, contingency included. Before any launch that
    would take the phase above $3.0 all-in, the coordinator checks the plan; above $4.0, or if
    P2's all-in estimate would pass ≈ $15, it stops and asks the user. The user's limits
    (≤ ≈ $5 per launch, ≤ ≈ $20 for P2) are the hard limits.
15. **Records are written from the evidence.** The brief lists every decision-log row as taken
    by agent judgment, with the user's decisions D1–D5 and the user's choices in rows 33(a) and
    38 named as the user's.
16. **Criterion 7's larger-than-memory proxy** (coordinator, row 44). `rizzdb-memory
    larger-than-memory --representations --ordered` (LSM: table `big(k, ver, pad)` with the
    bitmap index `big_ver (ver)` and the ordered index `big_ver_k (ver, k)`; Phase 23 exit 7
    names Phase 27 for this repeat) and `--storage column --ordered` are the measurement. No
    orders-shaped run exists; the findings record the result as a proxy for "order tables with
    secondary indexes".
17. **Criterion 6: reuse or re-run** (coordinator, row 44). If 27a/2's diff under `crates/`
    stays inside the read and scan path (`crates/rizzdb-txn/src/lsm/colscan.rs`, the decode and
    check code of `crates/rizzdb-lsm/src/encoding.rs`, `crates/rizzdb-query`), criterion 6 is read
    from `p26-post-1..3` at `5aa44c4`, stated as such in the findings, and `p2-wa` is not
    launched. Otherwise `p27-wa-1..3` run at the measured commit. 27b/0 adds `p2-wa` either way.
18. **No gateway change; `perf` with `cpu-clock` only** (coordinator, row 44). The gateway's VMs
    have no PMU; the profile samples `cpu-clock` with frame pointers and reads the scan's
    counters and the bench replicas.
19. **The half-load run follows Phase 18's protocol unchanged** (coordinator, row 44; decision 7).
    No extra run with a paced analytics thread or an executor.

## Open questions

None. The draft's four were decided by the coordinator (decisions 16–19, decision log row 44).

## Records (27c)

- **`docs/archive/experiments/phase-27-results.md`** (27b/1): every gate's three runs, medians and
  verdicts, the kernel, the spend estimate.
- **`docs/archive/experiments/p2-findings.md`**: each P2 criterion 1–7 with its verdict (Met, Met with a
  recorded narrowing or proxy, Missed), the evidence (run ids, medians, the phase results it
  builds on), the 10 M and 50 M verdicts of criterion 4 separately, how criterion 1 ran
  (decision 7), and where criterion 6 was read (decision 17); the misses carried through P2 (rows
  14, 16, 18, 23, 27, 31(a), 34, 40, 43); the P1 criteria of criterion 7 in one table; the open
  findings.
- **`docs/p2-review-brief.md`**: what P2 delivered (Phases 18–26 and 27a); the criteria and
  their verdicts; every decision taken by agent judgment (rows 1–44 and any later Phase 27
  rows), each with its reason and where it is recorded, the user's own decisions (D1–D5, rows
  33(a), 38) named apart; risks; the open P3 items: the LSM open-fd bound (row 33(d)), the
  index-attach catch-up bound (row 37(d)), the WAL tail trim of exported backups (row 42(b)),
  the engine's settle points (`CompactStep::Busy`, the close abandoning a multi-step compaction,
  row 43(e)) and the point-read memtable bound (row 43(c)); the process notes (rows 23, 37; the
  retros of Phases 25 and 26); the spend estimate for the user's billing check.
- **`docs/p3-plan.md`** (Draft): the query engine by decision D3 (our own design inspired by
  DataFusion, Arrow and DuckDB: a logical plan, streaming operators, hash join, then SQL, with a
  design and performance comparison against them), then server and protocol, replication and
  partitions as the P2 plan's "Later (P3)" lists them; the open P2 items above placed in
  phases; the P2 misses that P3 is expected to close (the row build, the planner's fixed cost,
  Q3 if still open, the 50 M figures); measurement on the same host and gateway; open questions
  for the joint review.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-27/<#>`.
The items run strictly in the order of the table.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 27a/1 | Q3 profile: `--only-query 3`, the `scan-costs` Q3 replicas, suite `q3-profile`, `p27-profile-1`, local breakdown, cost model note, lever chosen | Exit 1; note with per-step figures on both hosts (standard build; profiling build beside it) and each lever's predicted GCP ratio | spec Approved | Implemented (note 1) | `f161175` |
| 27a/2 | Q3 fix (one lever, at most one further attempt, ≤ ≈ 500 changed lines), or the escalation recorded; `p27-q3check-1` | Exit 2; acceptance as in 27a/2; decision 13 read on `p27-q3check-1` | 27a/1 | Implemented (note 2) | `0766432` |
| 27b/0 | Bench: suites `p2` and `p2-wa`, the suffix argument, cleanup, the half-rate run, the labelled DuckDB rounds | 27b/0's acceptance (dry run with distinct names, two-size smoke with equal crosschecks, `half_rate` refuses without a figure, local runs of every new command, `ltm` column timed); no engine change | 27a/2 | Implemented (note 3) | `556a9e3` |
| 27b/1 | Runs `p27-p2-1..3` and, by decision 17, `p27-wa-1..3`; `phase-27-results.md` | Exit 3 for criteria 1–4, 6 and 7's GCP parts by decision 3; decision 13 confirmed; every miss recorded (decision 4); spend estimate reported | 27b/0 | Implemented (note 4) | `5b8c121` |
| 27b/2 | Local: the definition of done, the column run and the 300-run campaign at the measured commit | Exit 3 for criterion 5 and 7's local parts | 27b/1 | Implemented (note 5) | `234f495` |
| 27c/1 | P2 findings and review brief | Exit 4 (findings, brief); every decision-log row listed | 27b/2 | Implemented (note 6) | `32b956d` |
| 27c/2 | P3 plan draft; phase close (README milestone, P2 plan status) | Exit 4 (P3 draft); exit 5 | 27c/1 | Implemented (note 7) | this commit |

## Risks

- **Q3 has no lever under 2.8 ×.** L1–L3 together may save ≈ 10–25 ms; the host gap may lie
  elsewhere. Then the coordinator records the miss (decision 5) and criterion 4 goes to the
  review as missed by ≈ 5 %.
- **The 50 M line is now gated** and stood at Q3 3.20 × in its one run; a fix that brings 10 M
  under 3 × may not bring 50 M under it. A miss is recorded separately.
- **Criterion 1's checkout p99 at half load is unknown.** At ≈ 1 850 ops/s with an unpaced
  analytics thread on four vCPUs and no executor, it could exceed 10 ms (closed loop: 12.6 ms,
  `p26-post-1`). It is a target from Phase 18 that no later phase measured; a miss is recorded,
  not fixed in Phase 27.
- **Old harness paths.** `recovery --storage column`, `ltm --storage column --ordered` and the
  50 M load inside a longer suite have not run on the gateway since Phases 18–25; 27b/0's local
  checks and reading `p27-p2-1` first contain this.
- **Spot preemption** of a 2-hour `p2-wa` run costs ≈ $0.56 all-in and a day's wall time; the
  contingency covers one.
- **Billing drift.** The spend since 2026-11-17 is an estimate; at the all-in rate P2's total is
  still ≤ ≈ $14 after Phase 27.
- **The fix touches a checked path.** The fused check is part of ADR-0034's trust boundary; a
  lever that folds it into a code-domain loop needs the `ultra` review and mutation tests for
  every check rule it moves.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

1. **27a/1: Q3's profile and cost model** (`p27-profile-1`, commit `f161175`, `c3-standard-4-lssd`;
   local: the development container, `taskset -c 0`, median of 7).
   - **Reference (standard build, GCP):** RizzDB warm Q1–Q3 60.0 / 100.3 / **101.1 ms**; DuckDB
     (one thread, the `== warm threads=1` block's median) Q3 **32 ms** (38, 32, 32): **3.16 ×**
     (band 3.11–3.21 ×). Cross-check equal. The profiling build's Q3 was 104.7 / 104.4 / 101.6 ms
     (two `perf record` runs and `perf stat`), within 4 % of the standard build's.
   - **Step breakdown** (`scan-costs --lines 2000000`; 52 groups, 2 005 slices, 1 954 calls,
     38 669 kept rows). GCP ms at 10 M are the 2 M shares applied to the 10 M Q3 (the 2 M run is
     10.42 ns/row, the 10 M run 10.11 ns/row):

     | Step | GCP 2 M ns/row | GCP 2 M µs/group | GCP share | GCP 10 M ms | local 2 M ns/row | local 10 M ns/row |
     | --- | --- | --- | --- | --- | --- | --- |
     | chunks: read, CRC, structural check, group load | 1.80 | 69.1 | 17.2 % | 17.4 | 1.29 | 1.58 |
     | slice setup | 1.17 | 45.2 | 11.3 % | 11.4 | 1.04 | 1.09 |
     | filter decode (`day` `decode_range`, fused check) | 2.60 | 100.0 | 25.0 % | 25.3 | 2.34 | 2.57 |
     | filter test (validity count, bound test into `kept`) | 3.40 | 130.7 | 32.6 % | 32.9 | 3.15 | 3.06 |
     | gather (row ids, `day` picked, `category`/`amount`) | 0.64 | 24.8 | 6.2 % | 6.3 | 0.63 | 0.65 |
     | per call | 0.28 | 10.8 | 2.7 % | 2.7 | 0.33 | 0.41 |
     | stream | 0.39 | 15.1 | 3.8 % | 3.8 | 0.50 | 0.40 |
     | executor | 0.25 | 9.5 | 2.4 % | 2.4 | 0.30 | 0.16 |
     | **sum** | 10.53 | 405.1 | 101.1 % | 102.2 | 9.57 | 9.92 |
     | measured warm Q3 | 10.42 | | | 101.1 | 9.18 | 9.18 |

     Sum ÷ measured: GCP 1.011, local 0.95–1.04 (2 M, three runs) and 1.080 (10 M): exit 1 met.
     The per-call cost measured from the real scan at `work_batch` 1 024 against 65 536 is
     1 256 ns on GCP (≈ 0.8 µs locally); it is reported, not summed (it also holds per-slice work).
   - **The profile agrees** (flat, `--no-children`, 3 K `cpu-clock` samples per run):
     `ValueChunk::decode_range` 23.4 %, `emit_puts` closure (the bound test) 12.8 %, the
     `kept` vector's `extend` over the filter 10.7 %, `slice`'s positions vector 7.3 %, CRC32C
     9.2 %, the kernel's copy to user 4.8 %, `push_value` 3.0 %, `emit_puts` 2.8 %, `next_chunk`
     2.2 %. Decode and test of `day` are ≈ 47 % of samples by symbol, 58 % by the replica.
   - **Levers by decision 5's rule** (ratio = predicted Q3 ÷ 32 ms; line 2.8 × = 89.6 ms, so a
     lever must remove ≥ 11.5 ms):
     - **L1 (code-domain filter)** changes filter decode and filter test (58.2 ms) and the `day`
       pick in gather. Break-even is a 20 % cut of those two steps. The lever writes no decoded
       `day` column, no validity vector and no second pass; the unpack, the V checks and the fold
       stay. Estimated local cut 40–60 %: predicted 66–78 ms, **2.1–2.4 ×**; at a 25 % cut
       86.5 ms, 2.70 ×. The local fraction is measured on the replica's two steps before the GCP
       check (27a/2's acceptance).
     - **L2 (fewer calls)**: the real per-call cost on GCP, 1 256 ns × 9 766 calls, is ≤ 12.3 ms,
       and the replica's per-call step is 2.7 ms; at most ≈ 89 ms, 2.78 ×, only with the whole
       cost removed. Not chosen.
     - **L3 (per-slice scratch)**: ≈ 1–3 ms, 3.07–3.13 ×. Not chosen.
     - **L4**: the profile names no step outside L1–L3 except the chunk read's CRC (integrity,
       kept) and the kernel copy (page cache reads).
   - **Chosen: L1** (predicted ≤ 2.8 × with margin; no escalation).
2. **27a/2: lever L1, the code-domain filter** (commit `0766432`; 389 changed lines under
   `crates/`, bound ≈ 500).
   - **Design.** `ValueChunk::select_i64` tests the filter bounds inside the FOR word-wise unpack
     loop, now shared with `decode_range` (`unpack_for`): the bounds are biased and rebased once
     against the chunk's base, and a delta passes iff `d − dlo ≤ dhi − dlo` (one unsigned
     compare). Only the kept values are decoded out; every value is still checked (G7, G12) and
     folded into the fused check as by `decode_range`. `emit_puts` uses it for a bulk slice
     (`n = R`) of a FOR slot without NULLs, checked by `selects_i64` before the fold (an `Ok`
     fallback inside `folded` would have advanced the cached cursor); the kept values go to the
     output directly (`Decoded::Kept`). Scratch reuse (L3) not done.
   - **Tests.** A proptest against decode-then-test over all of `i64` (every width, the bias,
     half-open and unbounded bounds, the fused check finished against the zone); deterministic
     bounds, empty, whole, Date, nullable and DICT eligibility, G7, G12 and a planted base; two
     `late_materialization` cases (bulk whole, bulk one row) on the row oracle and exact
     counters. Mutation-checked (`≤` → `<`, fold removed, `filter_evaluations` zeroed, one kept
     value dropped): each fails a test.
   - **Correctness and counters.** Local 10 M checks equal GCP's and DuckDB's; every Q1–Q3
     counter line byte-identical before and after (Q3: 1.0384 values decoded per row,
     `filter_evaluations` 10 000 000, `fused_abandoned` 518, 259/259 bulk groups).
   - **Local (pinned, medians of 14 alternating rounds; the container varied ±20–50 %).**
     `scan-costs` 2 M filter decode + test 5.63 → 3.27 ns/row (**−42 %**, the prediction input;
     34 % on per-run sums); Q3 `--only-query 3` 10 M 92.9 → 72.4 ms (−20.5 ms, 87–91 % of the
     predicted local saving; acceptance ≥ 80 %); Q1 60.9 → 60.8, Q2 97.5 → 96.3 ms.
   - **Prediction (decision 5):** 101.1 − 0.42 × 58.2 = 76.7 ms, 2.40 ×.
   - **`p27-q3check-1`** (GCP, suite `analytics`, `0766432`): RizzDB warm Q1–Q3 59.9 / 101.0 /
     **77.1 ms**, DuckDB Q3 32 ms (38, 32, 32): **2.41 ×** (band 2.37–2.45 ×), as predicted.
     Cross-check equal. **Decision 13:** Q1 0.998 ×, Q2 1.007 × `p27-profile-1`'s standard build
     (≤ 1.1 ×): no regression. Exit 2 met; criterion 4's 10 M Q3 line is read on `p27-p2-1..3`.
3. **27b/0: suites `p2` and `p2-wa`** (script only, `scripts/bench/gce-startup.sh`).
   - `commit_disks` (`suite_commit`'s fio and `commit-disk` runs) and `wa_runs` (`suite_ops-pre`'s
     three runs, which produced `p26-post-*`) are shared, their commands unchanged; every older
     suite's dry listing keeps its output names (`columns`, `analytics`, `analytics-50m`,
     `q3-profile` gain only the `crosscheck:` line and the duckdb description).
   - `half_rate` has no fallback: `eshop_half` skips the run and writes `failures.txt` when
     `eshop-nvme.txt` has no `ops/s` figure ≥ 2; in `p2` the rate goes to `eshop-half-rate.txt`.
     The 50 % ± 5 % validity check is read in the results, not by the script.
   - `suite_analytics`/`duckdb_side` take a suffix for every file; the 50 M load is preceded by
     the cleanup; `run_cmd` also removes `/mnt/nvme/ltm*`. `duckdb.txt` gains, after the gated
     block, `== extra warm threads=1 (5 rounds, reported only)` and its means (decision 6), in
     every suite using `duckdb_side`.
   - `correctness` runs at its default `--rows 1000000`; `ltm-column` has no `--representations`
     (as the table's command).
   - **Local acceptance:** dry listings distinct; `suite_p2` and `suite_p2-wa` ran end to end at
     small sizes (all exit 0, empty `failures.txt`); both crosschecks equal at 200 000 and
     400 000 lines with the real DuckDB 1.1.3; `half_rate` refused with no figure, a missing
     file and `1 ops/s`. At the suite's settings (`--budget-mib 64 --seconds 300`) `ltm-column`
     took 5 min 39 s, `verdict: within bounds` (`heap_violations (0, 750)`), and `ltm-lsm`
     5 min 39 s, within bounds. A 15 s smoke of `ltm-lsm` reported one heap sample above its
     ceiling (165 MiB against 160 MiB, stage 4); the binary exits 0 on that verdict, so the
     results read the verdict line, not the exit status. `p2` ≈ 55–57 min with setup.
   - **Decision 17:** 27a/2's diff under `crates/` is in the read and scan path only
     (`encoding.rs` `select_i64`, `colscan.rs` `emit_puts`, their tests, `scan_costs.rs`), so
     criterion 6 reuses `p26-post-1..3` and `p2-wa` is not launched.

4. **27b/1: `p27-p2-1..3`** at the measured commit `556a9e3` (suite `p2`; 52.4, 52.6 and 52.9 min;
   status `ok`, no `failures.txt`, no preemption; kernel `6.1.0-56-cloud-amd64` throughout, so
   no control run). `p27-p2-1` was read before `-2` and `-3` were launched; no bench fix followed.
   Every GCP-measured gate is met (medians): commits/s 1 341; half-load checkout p99 4.514 ms
   (achieved 51.0–51.1 % of the closed loop, so every run is valid); W16/W1 preallocated 4.47 ×
   (NVMe) and 6.79 × (pd), max commit 38.6 ms; facet p99 14.643 ms, 0 `NotCovered`, dirty inserts
   0 on the five gated positions; Q2 / Q3 ÷ DuckDB 2.77 × / 2.37 × at 10 M and 2.84 × / 2.43 × at
   50 M, results equal; criterion 7's latency, recovery, correctness and `ltm` lines in every run.
   Criterion 6 from `p26-post-1..3` (decision 17). Decision 13 confirmed on the medians: Q1
   0.974 ×, Q2 0.994 × `p27-profile-1`'s standard build. Reported anomaly: checkout p99.9
   38–87 ms and max 179–193 ms at half load (service time, not queueing). Phase 27's GCP spend
   ≈ 3.1 machine-hours, ≈ $0.81 all-in. Results:
   [phase-27-results.md](../experiments/phase-27-results.md).

5. **27b/2: criterion 5 and criterion 7's local parts** at the measured commit `556a9e3`, on the
   developer VM.
   - **Definition of done:** all nine AGENTS.md commands passed (1 330 tests in the nextest
     run, the `RIZZDB_LSM_TINY=1` run and the `RIZZDB_STORAGE=column` run, the doc tests, loom,
     rustdoc, clippy, fmt, `check-disallowed.sh`). They ran in 27b/0's verification at the same
     code state: `556a9e3` changed only `scripts/bench/gce-startup.sh` after `0766432`, so the
     tree under `crates/` is identical. The tests named under
     [criterion 5](#criterion-5-and-the-local-part-of-criterion-7) are in those runs.
   - **Crash campaign:** `release-checked` `rizzdb-experiment crash --rows 300 --iterations 2`,
     seeds 1900–1949 × `reference`, `lsm`, `column` × `--async-percent` 0 and 50, the backup
     stream on (the default, row 42(a)): **300 passed, 0 failed**, no panic, 472 s.
   - **Order:** the campaign ran while `p27-p2-2..3` were still on the gateway, before 27b/1
     was recorded, not after it as the work-item table says. It is local and does not depend on
     any GCP figure, and it ran at the measured commit, so its result stands; recorded in
     decision log row 46.
   - Criterion 5 and P1 criteria 1 and 3 (criterion 7's local parts) are met.

6. **27c/1: findings and review brief.**
   [`p2-findings.md`](../experiments/p2-findings.md) gives each P2 criterion's verdict and
   evidence (criterion 4 at 10 M and 50 M separately, criterion 1's protocol by decision 7,
   criterion 6's source by decision 17), the P1 criteria of criterion 7 in one table, the misses
   of rows 14, 16, 18, 23, 27, 31(a), 34, 40 and 43 with their status, and the open findings.
   [`p2-review-brief.md`](../p2-review-brief.md) gives what P2 delivered, the verdicts, the
   narrowings and proxies to accept, the user's decisions (D1–D5, rows 33(a), 38) apart from
   decision-log rows 1–46, risks, the open P3 items, the process notes, the spend estimate and the
   list for the final review. Every figure is taken from a cited results file, spec note or
   decision-log row. Judgment calls: criterion 6 is "Met, with a recorded narrowing", because
   the gate reads two rates under the user's equal-work protocol (row 38) while P1's time-based
   protocol still reads 15.47 × with debt; criterion 7 is "Met, with a proxy" (P1 2, decision 16)
   "and a restatement" (P1 3, row 37(a)); criteria 1–5 are "Met". Row 25 is listed as the
   coordinator's, with its billing figure credited to the user.

7. **27c/2: P3 plan draft and phase close.**
   - [`docs/p3-plan.md`](../p3-plan.md), Status Draft, modelled on the P2 plan: goal, exit
     criteria as proposals, phases 28–37 (baseline; engine bounds and settle points; logical plan
     and streaming operators; the read path; hash join; SQL; server and protocol; replication;
     partitions; measurements and comparison), the open P2 items of the brief and row 30(a)
     placed in phases, the P2 misses and limits P3 is expected to close (Q3 recorded as closed,
     not open), the same host and gateway, the budget and twelve open questions. No target number
     is fixed: those the user has not set are open questions.
   - README: the milestone section had no record of P1's close (P1 is recorded in its plan), so
     it gains a short "Plans" paragraph after the milestone list: P0 and P1 closed, P2 complete
     and awaiting the joint review, P3 drafted. M6 stays unticked (cost-based planning open).
   - P2 plan: the Status line says P2 is done pending the joint review; the phase table gains a
     Status column (each phase's close date from its spec); Phase 27's section gains its close
     line with the findings, the brief and the P3 draft, as Phase 17 did in the P1 plan.
   - 27b/2's Commits cell, left as "this commit", is set to `234f495`, and 27c/1's to `32b956d`.
   - No decision-log row: placing items in a draft plan for the joint review decides nothing;
     the ADR index is unchanged (no ADR in Phase 27).

## Review log

One row per finding. Round 1: an independent agent review of the first draft (20 findings: 4
high, 7 medium, 9 low; verdict "not approvable as is"). Resolutions are the coordinator's
decisions unless stated.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review round 1 (1, high) | The 50 M comparison was "reported", but Phase 25 decision 7 says Phase 27 gates it | Gated as the 10 M line (median of three within-run ratios ≤ 3 ×, results equal); its own verdict in the findings; risk added |
| spec | agent review round 1 (2, high) | The profile rebuilt the binary with debug info and frame pointers, so its Q3 was not the gated build's, and exit 1 and the prediction rested on it | Standard release build first (analytics + DuckDB, `scan-costs`); profiling build in `CARGO_TARGET_DIR=target/prof`, `perf` on `--reuse` runs from it; exit 1 and the prediction use the standard build's Q3, the profiling build's beside it |
| spec | agent review round 1 (3, high) | `suite_analytics` twice in one run overwrites its outputs and reuses `duck.db`, `lines.csv` and the data directory; the crosscheck would read the wrong file | Suffix argument for `suite_analytics`/`duckdb_side` on every file, the `rm` before the 50 M load, the crosscheck reads suffixed files; 27b/0 acceptance: dry-run names and a two-size local smoke with equal crosschecks |
| spec | agent review round 1 (4, high) | Three different no-regression rules for 27a/2 (local ≤ 1.05 ×, GCP against `p25b-post`, a kernel caveat) | One rule, decision 13: GCP Q1/Q2 ≤ 1.1 × `p27-profile-1`'s standard build, read on `p27-q3check-1`, confirmed on the `p2` medians; local A/B supporting; kernel change → control run as row 16 |
| spec | agent review round 1 (5, medium) | The GCP prediction rule was a new rule without a record; "Q3 locally ≤ 2.8 ×" contradicted it; "a different lever" was unbounded | Rule referenced to decision log row 44; local acceptance "Q3 falls by ≥ 80 % of the predicted local saving (pinned, median of 7)"; one further attempt only, inside the same ≈ 500 lines |
| spec | agent review round 1 (6, medium) | "`scan-costs` gains Q3 step timers" left open whether timers enter the engine | Bench-side replicas only, no engine timers (Scope, 27a/1) |
| spec | agent review round 1 (7, medium) | Which RizzDB and DuckDB figures form the ratio, and where the extra rounds go, was unstated | Decision 6: RizzDB median of 5; DuckDB median of the `== warm threads=1 (3 rounds)` block; extra rounds in a separate labelled block; user + sys reported |
| spec | agent review round 1 (8, medium) | Criterion 1's protocol named Phase 18's but not that `eshop` runs without an executor or preallocation; maxima and stalls missing | Decision 7: protocol unchanged (row 6), no extra executor run; maxima and stall counters reported; the findings record how it ran |
| spec | agent review round 1 (9, medium) | `p26-post` figures cited without saying which statistic (median, single run, `r`) | Every latest figure names its runs and statistic; criterion 6 cites `with_debt_over_wal` |
| spec | agent review round 1 (10, medium) | The cost used the VM rate only; row 25's all-in figure (≈ $0.26/h) was missing; the plan said billing would be read, which this session cannot do | All-in rate added as the upper bound; phase cap $4.0 all-in with the contingency sized to it; spend reported as an estimate and checked by the user at the final review; the user's limits are the hard limits |
| spec | agent review round 1 (11, medium) | `half_rate` falls back to 2 000 ops/s (`${ops:-2000}`, `gce-startup.sh` `half_rate`); a failed `eshop-nvme` would give a gated p99 at 1 000 ops/s | 27b/0: `half_rate` refuses, `eshop-half-nvme` is skipped and written to `failures.txt`; the rate used is recorded; the gate is valid only at 50 % ± 5 % of the same run's closed-loop ops/s |
| spec | agent review round 1 (12, low) | Crash seeds 1200–1249 were used in Phase 26 (and 1250–1299) | Fresh seeds 1900–1949 |
| spec | agent review round 1 (13, low) | "One commit" undefined when a bench-only fix is forced; criterion 6's ratio of medians contradicts "ratio gates within a run"; decision 3 silent on a repeat that also fails | Decision 3: one hash, every run after the last bench fix, `p2-wa` included, and a bench fix restarts the set; criterion 6's ratio named as the cross-run exception; a command failing twice is recorded as a miss |
| spec | agent review round 1 (14, low) | "27b/0 in parallel to 27a" breaks one work item at a time (development-process.md); 27b/2 must follow 27b/0 (the measured commit includes it) | Items strictly sequential; 27b/0 after 27a/2; 27b/2 after 27b/1 (so after 27b/0) |
| spec | agent review round 1 (15, low) | "Nine gateway runs" against eight in the plan; the contingency omitted `q3-profile`; durations misread the `==` lines | Size: five launches plus three conditional; contingency of one repeat of each of the three suites, ≈ 3.4 h, costs updated; the `==` lines described as start times, durations as gaps closed by `finished:` |
| spec | agent review round 1 (16, low) | The findings' list of misses omitted row 31(a) (A9's kernel missed locally) | Added to the findings' list; also cited for the missing local PMU |
| spec | agent review round 1 (17, low) | Decision 10's "Criterion 2" meant P1 criterion 2; `ltm --storage column --ordered` never ran, so its duration had no source; the gate re-derived the binary's check | Decision 10 says P1 criterion 2; the column run is timed locally in 27b/0, its estimate marked a guess; the gate is the binary's verdict (`heap_violations`, `metadata_max`) |
| spec | agent review round 1 (18, low) | "A bench flag … if the item adds one" left the profile undecided; the prediction divided by a median of four DuckDB values | `eshop-analytics --only-query 3` decided in 27a/1; the prediction uses `p27-profile-1`'s own DuckDB Q3 |
| spec | agent review round 1 (19, low) | L2 cited "spec note 1" (it is the Phase 25 Q2 model's sensitivity line), and the 0.31 µs was measured at `work_batch` 64, not 1 024; L3 listed `pass`, which Q3's bulk slices do not allocate (`n == r.len()`) | L2's evidence corrected (per-call cost at 1 024 unmeasured; `scan-costs` measures it); L3's allocation list corrected (`pass` removed) |
| spec | agent review round 1 (20, low) | Recovery gate qualitative; fields unnamed; the tool's ratio line not gated | Gated on `loaded.builds == 0`, `loaded.rebuilt == []` and the tool's ratio ≤ 0.5 (`main.rs` `recovery`; Phase 14's gate under P1 criterion 6) |

## Outcome

Measured on `p27-p2-1..3` at `556a9e3` (suite `p2`, kernel `6.1.0-56-cloud-amd64` throughout,
no control run), after `p27-profile-1` at `f161175` and `p27-q3check-1` at `0766432`; criterion 6
from `p26-post-1..3` at `5aa44c4` (decision 17); criterion 5 and criterion 7's local parts on the
developer VM at the same `crates/` tree. See [phase-27-results.md](../experiments/phase-27-results.md)
and [p2-findings.md](../experiments/p2-findings.md).

| Exit | Outcome |
| --- | --- |
| 1 Profile | Met by 27a/1 (note 1): the step breakdown sums to 1.011 × the standard-build warm Q3 on GCP (101.1 ms) and 0.95–1.04 × (2 M) and 1.080 × (10 M) locally, within 10 %; the profiling build's Q3 (101.6–104.7 ms) reported beside it. |
| 2 Fix | Met by 27a/2 (note 2): lever L1, the code-domain filter (`0766432`, 389 changed lines, bound ≈ 500), predicted 2.40 × and measured 2.41 × on `p27-q3check-1` (line 2.8 ×); results equal DuckDB's, counters unchanged, local saving 87–91 % of the prediction (≥ 80 %); decision 13 held (Q1 0.998 ×, Q2 1.007 ×; on the `p2` medians 0.974 ×, 0.994 ×). No escalation. |
| 3 Measurements | Met (notes 4–5): every P2 criterion has a verdict by decision 3, no miss, so decision 4 did not fire. Criteria 1–4 and 7's GCP parts from `p27-p2-1..3` (commits/s 1 341; half-load checkout p99 4.514 ms; W16/W1 4.47 × / 6.79 ×; facet p99 14.643 ms; Q2 / Q3 2.77 × / 2.37 × at 10 M and 2.84 × / 2.43 × at 50 M); criterion 6 from `p26-post-1..3` (`r` 4.159, ratio 0.9995); criterion 5 and 7's local parts from the definition of done and the 300 / 300 campaign. |
| 4 Records | Met: [p2-findings.md](../experiments/p2-findings.md) and [p2-review-brief.md](../p2-review-brief.md) (27c/1, note 6); [p3-plan.md](../p3-plan.md), Draft (27c/2, note 7). |
| 5 Spend | Met as an estimate: ≈ 3.1 machine-hours, ≈ $0.81 all-in, against the run plan's $0.94 without `p2-wa` and the $4.0 cap; the largest launch ≈ 53 min, far below ≈ $5; P2 ≈ $6.7–10.8 all-in, under ≈ $20. Billing is not readable from the session; the user checks it at the joint review. |

**What differed from the design.**
- `p2-wa` was not launched: decision 17 applied (27a/2 stayed in the read and scan path), which
  saved ≈ $1.6 all-in (row 46(b)). No contingency repeat was needed.
- 27b/2's crash campaign ran while `p27-p2-2..3` were on the gateway, before 27b/1 was recorded,
  against the table's strict order; accepted (row 46(c)). Its definition of done is 27b/0's run
  at the same `crates/` tree.
- The `scan-costs` Q3 replica works on directory copies, because Phase 26's directory lock
  refuses three engines on one directory (row 45(c)).
- L3 (per-slice scratch) was not done; L1 alone cleared the line.

## Retro

**What went well.**
- **The GCP prediction rule held to 0.01 ×** (predicted 2.40 ×, measured 2.41 ×). Predicting on
  the host where the gate is read, from that host's step times, replaced a local ratio that had
  not transferred (2.34 × locally against 3.02 × on GCP in Phase 25a).
- **Reading `p27-p2-1` before launching `-2` and `-3`** confirmed the new suite end to end at the
  cost of one run; the other two ran without a bench fix, so the set did not restart.
- **Decision 17 saved ≈ $1.6 all-in** and ≈ 6 h of gateway time by reusing `p26-post-1..3` for
  criterion 6, with a rule fixed before the diff was known.

**What did not.**
- **The definition of done, started as a background run, was killed by the default 30-minute
  limit** of the tool before it finished; the remaining steps (`RIZZDB_LSM_TINY=1` and the column
  run) were rerun with a 2-hour timeout and passed. A run of that length needs an explicit timeout.
- **The campaign order deviated** from the work-item table (row 46(c)). The result stands, but
  the deviation was recorded after the fact rather than decided before the run.
- **`ltm-lsm`'s 15 s smoke exited 0 on `BOUND EXCEEDED`** (one heap sample at 165 MiB against
  160 MiB, note 3): the binary's exit status does not carry its verdict, so the results read
  the verdict line of every `ltm` run, not its exit status.
- **The `scan-costs` directory-copy workaround** (row 45(c)): the directory lock, correct for the
  engine, forced a bench to copy data directories to run three engines.

**Process suggestions.**
- Give every long local run an explicit timeout (or split it into its commands) and check that
  it finished, rather than relying on the default limit.
- Make verdict-carrying binaries (`rizzdb-memory larger-than-memory`, `recovery`) exit non-zero
  when their verdict fails, so a suite's `failures.txt` records it; until then a results doc
  reads verdict lines.
- When a work item could run out of the table's order, decide it before running and record it
  in the same commit.
- Keep the GCP prediction rule (a prediction on the gated host before code) for any bounded fix
  item in P3; keep "read the first decision-grade run first".
- A bench helper that opens one engine and serves several replicas would avoid copying data
  directories under the directory lock.
