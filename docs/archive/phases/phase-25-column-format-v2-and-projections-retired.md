# Phase 25 — Column format v2 and vectorized scan; projections retired

- **Status:** Implemented. Phase 25 is closed (2026-11-22), with each miss recorded.
  - **Phase 25b done (2026-11-22):** post runs `p25b-post-1..3` at `3ae6c65` against
    `p25-post-1..3`, with `p25-post-5` read where A10c changed the path
    ([results](../experiments/phase-25b-results.md)). Exits 10–12 are met by items B1–B5
    (notes 15–19). Every no-regression gate of exit 13 is met (0.819–1.041 ×). One clause is
    missed: "criterion 4 still met". Q3 is 3.14 × DuckDB, as in Phase 25a (row 34(a)). RizzDB's
    Q3 moved 1.014 × and DuckDB's printed time 33 → 32 ms. Decision log row 40 holds the
    coordinator's pending decision. See [Outcome (Phase 25b)](#outcome-phase-25b).
- **Phase 25a done (2026-11-21):** post runs `p25-post-1..3` at `bb6f342` and
  `p25-post-5` at `eac3fe1` (after A10c), against `p25-pre-1..3` at `aba5f69`
  ([results](../experiments/phase-25-results.md)).
  - **D4's precondition is met** (exit 5, `p25-post-5`): 1.66 ×, 0.86 × and 0.92 × the
    projection at 0.1, 1 and 3 %. Phase 25b may start with item B1.
  - **Missed, recorded, gates not moved:** exit 3's Q3 at 3.02 × DuckDB (gate ≤ 3 ×; Q2 met at
    2.73 ×), and exit 5's automatic choice at two points (the column lookup at 50 %, 1.436 ×;
    the row counts+residual at 1 % in one run, 1.327 ×). The coordinator kept the Q3 gate and
    added no fix item; P2 criterion 4 stays open for Phase 27 (decision log row 34(a)).
  - Every other gate of exits 3–6 and 8 is met, and exits 1, 2 and 7 are met with the cuts of
    decision 14. Exit 9 is reported. See [Outcome (Phase 25a)](#outcome-phase-25a).
- **Approval:** Part A (25a) approved 2026-11-19, after four agent review rounds; the coordinator verified round 4's arithmetic. Part B (25b) is approved as a design but starts only if exit 5's D4 precondition is met; otherwise it goes back to the user.
  - Round 1's verdict was "approvable after fixes; no redesign": 5 high, 14 medium and 7 low
    findings, plus 3 external claims.
  - Round 2's verdict was "approve after fixes": 3 high, 7 medium and 13 low findings; round 1's
    H1, H2, H3, M1 and M10 were confirmed resolved.
  - Round 3 had 2 high, 6 medium and 8 low findings.
  - Round 4 had 2 high, 5 medium and 9 low findings, in the cost model and dense-group
    consistency. The coordinator verifies the arithmetic; there is no fifth agent round.
  - Every finding is resolved in the [Review log](#review-log). The coordinator decided the draft's
  twelve open questions: eleven as recommended (some amended by the reviewer's findings), and one
  reversed (decision 11, finding H5). See [Open questions](#open-questions).
  - **The phase is split.** Part A is **Phase 25a** (format, scan, executor, three carry-overs).
    Part B is **Phase 25b** (projections retired, one carry-over). **Phase 25b starts only if
    Phase 25a's measurement meets D4's precondition** (exit 5).
- **Plan section:** [`docs/p2-plan.md#phase-25--column-format-v2-vectorized-scan-projections-retired`](../p2-plan.md)
- **ADRs:**
  - [0034](../../adr/0034-column-run-format-v2-and-no-merge-scan.md) (new, Proposed): column run
    format 2 with row groups and typed encodings, a chunk cache, fused and structural chunk
    checks, and a scan that merges only overlaps.
  - [0035](../../adr/0035-resident-projections-retired.md) (new, Proposed): resident projections
    retired, conditional on D4's measurement. On acceptance it supersedes ADR-0007 and amends ADR-0016,
    0022, 0030 and 0032.
  - [0018](../../adr/0018-wal-v2-manifest-v2-and-io.md): a new amendment note (proposed) for the
    runtime orphan scan (finding H1).
  - [0019](../../adr/0019-lock-hold-invariant.md): a new amendment note (proposed): compaction is
    counted in groups, and a skipped group is one read-hold unit (finding R2-L9).
  - Relies on 0014 and 0015 (LSM and column-primary tables), 0019 (lock hold and work bound),
    0021 (columnar results), 0024 (narrow traits), 0026 (one type-dispatch point) and 0028 (the
    counting allocator, used by tests).
- **Problems:** architecture review P4 (two column stacks) and P5 (the column scan is not an
  analytical scan); P2 exit criterion 4 (analytics within 3 × DuckDB). Carried in: P2 decision
  log rows 5, 14, 16, 18, 22, 23, 26 and 27 (see
  [Open items carried into this phase](#open-items-carried-into-this-phase)).
- **Depends on:** Phase 24b closed (2026-11-19, decision log row 27); Phase 21 (streaming
  reads), the plan's dependency. Phase 25b depends on Phase 25a closed with D4's precondition
  met.
- **Size:** **above L** for the whole phase. About 6 980 non-mechanical and 400 mechanical lines
  are estimated, which is ≈ 14 050–21 000 inserted and ≈ 9 000–14 000 deleted lines in `crates/`
  at the measured ratios of Phases 23–24b.
  - Phase 25a ≈ 11 300–16 570 inserted, above L and 1.35–2.0 × 24b's 8 368 inserted lines, with a
    projected-total cut rule at the checkpoint after item A6b (decision 14).
  - Phase 25b ≈ 2 750–4 450 inserted, plus most of the deletions (M).
  - See [Work items](#work-items).

## Goal and exit criteria

A scan of a column-primary table reads typed vectors from large, compressed row groups:
- it merges only the `RowId` ranges that more than one source holds;
- it skips a zone-excluded group without reading it, when no other source holds its rows;
- it decodes the non-filter columns only at the rows the filter keeps;
- it checks what it decodes in the same pass.

The executor groups and aggregates those vectors without building a `Value` per row. If the
measurement supports it (D4), the resident projections, a second column stack, are then deleted.
The table's storage (row or column-primary) and its secondary indexes become the only access
paths, and run format 2 the only at-rest column encoding.

The targets below are fixed in this draft, before the `p25-pre` runs (P2 decision log row 6).
Following row 23's lesson:
- **every count gate is deterministic or per operation**;
- every latency gate on the e-shop is on the paced run, where pre and post do the same work. In
  the paced run the analytics thread is now paced too (finding M10).

**Runs and comparisons.**
- Phase 25a's gates compare `p25-post-1..3` against `p25-pre-1..3`, both on suite `columns`
  (["Measurement"](#measurement)).
- Phase 25b's gates compare `p25b-post-1..3` against `p25-post-1..3`, with the accepted
  differences of decision 15.
- Unless a gate says otherwise, figures are medians of three, and deterministic counters must
  hold in every post run.

**Scan counters used by the gates** (defined exactly under
["Scan"](#scan-cratesrizzdb-txnsrclsmcolscanrs-items-a6a7); finding H3).
- **Sequences.** Every sequence a scan examines is counted once:
  `rows_examined = rows_bulk + rows_local + rows_merged + rows_skipped`.
  - `rows_bulk` and `rows_local` count sequences in bulk and local slices, before visibility and
    the filter;
  - `rows_merged` counts sequences the cross-source merge decided, every memtable and
    entries-format sequence included;
  - `rows_skipped` counts the sequences of skipped groups (their `distinct`) and of excluded
    slices.
- **Output.** `rows_emitted` is the rows returned after visibility and the filter.
- **Groups.** `groups_total` is the number of format-2 groups in the scan's root at creation.
  `groups_reached = groups_skipped + groups_loaded`.
- **Attribution.** The gates read **per-query captures**, not engine-wide sums (finding R2-L10).
  `rizzdb_txn::capture_scan_stats(|| …)` returns the stats of the scans that ran on the calling
  thread inside the closure. So the e-shop's `check_stock`, which reads `order_lines` after the
  window, and other threads' scans are excluded.
- **When they land.** Every counter a "fails before" test reads lands in item A0, measured on
  today's code (`values_boxed`, `rows_bulk`, `rows_merged`, `GROUP_KEY_VALUES`, …). Each such
  test therefore fails on an assertion, not a compile error, at its item's parent commit
  (finding R2-L11).

### Part A (Phase 25a): format, scan, executor

1. **Run format 2 and encodings** (ADR-0034 decisions 1–5; local tests).
   - **Format.** The row tree of a column-primary table writes runs of format 2 (header byte 17 =
     2), with the layout and the decode rules G0–G16 under ["Data formats"](#data-formats).
     Golden bytes are written by hand for:
     - one group per encoding: FOR, FLOAT, BOOL, DICT (`I64`, `Text` and `Json`), PLAIN, and RLE
       (`I64` and `Bool`);
     - a clean group; a group with tombstones and several versions; a group with NULLs;
     - a group whose slot count is below the run's (Phase 16);
     - a sequence continued across two groups.
   - **Every encoding round-trips, and its random access equals its full decode.** These are
     property tests per physical type with random NULL patterns:
     - `get(i)` equals `decode_range(0..n)[i]`;
     - `gather(sel)` equals decode-then-gather;
     - `select(range)` equals filtering the decoded values with `ValueRange::matches`.
   - **The writer picks the smallest admissible encoding**, with ties in the order FOR, FLOAT,
     BOOL < RLE < DICT < PLAIN. A test computes every alternative's length and checks the choice.
     The choice is not a decode rule (decision 4). Within its encoding, a chunk must be canonical.
   - **The check modes each reject what they check** (findings H4, R2-H1). There is one
     corruption test per rule G0–G16 and mode, and each fails with `StorageCorrupted` naming the
     rule. The modes are:
     - full, at cache insert;
     - fused, across a scan's contiguous slices of one chunk;
     - structural, on every read;
     - value, on every value handed out.

     A test plants a non-minimal FOR base under a valid CRC. A gather-only read accepts it,
     which documents the trust boundary. A full decode and **`scan_fuses_the_check_across_slices`**
     (a scan at the default `work_batch` of 1 024, whose slices cover the chunk across several
     `next_chunk` calls) reject it with G7.
   - **Groups split only between sequences**, except when the group's entries reach
     `RunOptions::max_group_entries` inside a sequence. The bound is a hard cap of at most 2^20,
     at least the deep `group_entries`, and 128 under `RIZZDB_LSM_TINY` (G2, continuation flags;
     findings M6, R2-M2, R2-M3, R3-M5).
     - Flush, spill and level-0 outputs close at 4 096 entries or an estimated 64 KiB. Rewrites into
       level 1 and below close at 65 536 entries or an estimated 512 KiB, using the estimator under
       ["Writing a group"](#writing-a-group) (decision 3).
     - Tests:
       - a sequence with more versions than the target stays in one group;
       - with a lowered bound, a hot sequence that **follows other entries** in the group
         continues once the group's entries reach the bound, with both flags set;
       - a compaction into level 1 writes groups at the deep target;
       - `lsm_compact_all` rewrites every run once (`crates/rizzdb-txn/src/lsm.rs:2311–2315`), so
         its output has deep groups;
       - a trivial move keeps shallow groups (known limit; finding M5);
       - tiny settings give 16 and 64 entries and continuations at 128 (R3-M5).
   - **The directory is exact.** In the model differential and the crash loop, every group written
     by a flush, a compaction or a spill is checked. Its `clean`, `distinct`, `puts`, `first_seq`,
     `min_ts`, `max_ts`, continuation flags and zones must equal the values recomputed from its
     chunks. This is a debug assertion in `RunWriter::finish`, plus the release-mode G3–G5
     checks at decode. At open, `Σ entries = props.entries` and the `distinct` sum rule hold
     (finding M1).
   - **Format generation A** (decision 13):
     - `MANIFEST_V6_MAGIC`;
     - a v5 manifest is refused with `Unsupported` ("a database written before Phase 25a"), and
       nothing is deleted;
     - a format-1 column run under a v6 manifest is `StorageCorrupted` (G0);
     - a v7 or newer manifest is refused with `Unsupported`;
     - the WAL segment and payload formats do not change in Phase 25a;
     - the format-gate tests follow Phase 24b item 2's.
2. **The scan merges only overlaps** (ADR-0034 decisions 6–7; local, deterministic).
   - **The `ChunkedRead` contract changes** (finding H2). A zone-skipped group counts as one unit
     of `max`, so `examined_through` no longer equals the full merge's chunk by chunk. Item A6
     amends the trait's documentation (`crates/rizzdb-txn/src/table.rs:102–121`, the rule "examines
     at most `max` row chains"; ADR-0019's work bound) to the text under
     ["Scan"](#scan-cratesrizzdb-txnsrclsmcolscanrs-items-a6a7).
   - **Equivalence.** A property test runs the new scan against the Phase 15 scan, kept as an
     oracle (`LsmColumnScan::merge_all`, `#[doc(hidden)]`).
     - **Roots:** column-primary roots and **row-primary LSM roots** (entries-format runs,
       `specs = None`; finding M2), and memtable-only roots. They have one or two memtables, zero
       to four level-0 runs and one to three deeper levels, with overlapping and disjoint ranges,
       tombstones, several versions per row, versions above the snapshot, continued sequences,
       filters that zones exclude, and filters on dropped and added columns. Chunk sizes `max` run
       from 1 to 100 000.
     - **The test checks:**
       - the concatenation of the chunks' rows equals the oracle's concatenation;
       - the last chunk's `more` is false on both, and every earlier one is true;
       - every `examined_through` is **a valid overlay point**: non-decreasing across chunks, at
         or above the last row emitted so far, and below every row emitted later.
     - The model differential runs on three storages through the new scan, under
       `RIZZDB_LSM_TINY=1` and in the `RIZZDB_STORAGE=column` CI job.
   - **Counters, exact on constructed roots:**
     - a fully compacted table: `rows_merged = rows_local = 0`, `groups_bulk = groups_total`, and
       `rows_bulk` equal to the table's rows;
     - a memtable entry inside a deep group: `rows_merged = 1`, with the rows below and above it in
       that group bulk (`groups_bulk` counts the group once, as two slices);
     - an isolated group whose zone excludes the filter: `groups_skipped = 1`, `rows_skipped` equal
       to its `distinct`, and **no chunk of it read** (`chunks_read` unchanged). This fails on the
       Phase 15 scan;
     - the same group overlapped by an older source: not skipped, and merged;
     - a group with a version above the snapshot, or a tombstone: `groups_local = 1` and
       `rows_merged = 0`;
     - a row-primary LSM table: `rows_merged = rows_examined` and `rows_bulk = 0`;
     - one source whose group ends with a continued sequence, scanned at `max = 1`: that sequence
       is resolved by the merge across both groups (finding R2-M1);
     - an excluded slice counts its **sequences**, not its positions, in `rows_skipped`
       (finding R2-L6).
   - **Late materialization** (finding M9). For a slice with `n` candidates, filter decoding `F`,
     `k` kept rows and put range `R`, `values_decoded = F + Σ_{other output slots} (k if k < R/8,
     else R)` (rule 2 as amended in the review of A7). The terms are defined under
     ["Late materialization of a slice"](#late-materialization-of-a-slice). The test checks the
     exact count on bulk and local slices, with and without the filter column as an output. DICT
     and RLE filter chunks evaluate `ValueRange::matches` once per dictionary entry or run,
     counted by `filter_evaluations`.
   - **Typed merge** (finding M12): `values_boxed`, the `Value`s built for run cells in the merge
     path, is **0** on column-primary roots (fails before). Memtable cells are counted separately
     (`mem_values`).
   - **Own writes:** a transaction's own writes over bulk slices equal the oracle with the same
     overlay (`BatchStream`'s rule, over the amended `examined_through`).
   - **Scan memory is bounded** (findings R2-M6, R3-M3, R4-M2, R4-L6).
     - **The bound.** Per source, a scan holds `≤ group_bytes + 6 × (3 + slots) + L` bytes of
       chunks: the group's needed chunks at the estimate's target, 6 bytes of encoding, nulls and
       CRC per chunk, and `L`, the encoded bytes of the group's last sequence past the target.
       Beyond the sources it holds the output chunk, `max × (8 × output slots + 16)` plus its
       Text and JSON heap. `scan_memory_is_bounded` (counting allocator) asserts it plus 64 KiB of
       slack, beyond chunks shared with the cache.
     - **The three cases and their numeric limits:**
       1. **21 deep sources**, 8 Int64 slots, `group_bytes` 512 KiB, `max` 1 024, two output
          slots. The sources hold `21 × (524 288 + 66) = 11 011 434` bytes (21 × 512 KiB is
          10.5 MiB, about 11.0 MB). The output holds `1 024 × 32 = 32 768`. **Limit ≈ 11.11 MB.**
       2. **A long last sequence**, item A6b: one source, `group_bytes` 64 KiB, 8 slots, and a last
          sequence of 4 000 versions whose encoded bytes `L` the writer reports
          (`GroupBuilder::last_sequence_bytes`, about 36 KB). **Limit
          `65 536 + 66 + L + 32 768 + 65 536` ≈ 200 KB.**
       3. **Tiny groups**, item A6a, with the flush (R4-L9): 21 sources, tiny deep `group_bytes`
          4 KiB, 8 slots, `max` 16. **Limit `21 × (4 096 + 66) + 16 × 32 + 65 536` ≈ 153 KB.**
     - **No slot is decoded whole for the merge.** The merge path reserves an output position for
       each winner (a placeholder value and its validity bit) and gathers its rows into those
       positions at the flush (R4-L9).
   - **Debug checks do not move counters** (finding M8). `check_skipped` and `check_bulk` read
     through `RunHandle::read_chunk_unaccounted`, which uses no cache and no counters, so every
     counter test holds in debug builds.
3. **Analytics: P2 exit criterion 4 at 10 M lines** (gateway, `eshop-analytics --lines
   10000000` with the DuckDB side in the same run).
   - **Gate:** Q2 and Q3 warm ≤ **3 ×** DuckDB's single-thread warm time. The ratio is taken
     between the same run's two figures, as a median of the three post runs, and each run's ratio
     is reported (["Cost model of the analytics queries"](#cost-model-of-the-analytics-queries);
     findings H4, M9, R2-H1, R2-H3, R2-M5, R3-H1, R3-H2).
     - **The cost model** (R4-H1, R4-H2, R4-M1). Its baseline has dense groups (A5, A6a) and
       A6b's mandatory move-through and bulk append:
       - baseline: Q2 ≈ 94 ms (2.6 ×), Q3 ≈ 50 ms (1.6 ×);
       - with word-wise unpacking, the only lever: Q2 ≈ 82 ms (2.3 ×), Q3 ≈ 44 ms (1.4 ×).
     - **The model is provisional.** Item A0 measures locally, then updates the model in a note
       **before A3 starts** (R3-H1, R4-M3):
       - today's per-row `BatchStream::pull` cost;
       - the executor's per-row `rows`/`group_of` cost;
       - the per-`next_chunk` fixed cost, measured to exclude per-row work: the same scan at
         `work_batch` 1 024 and at 65 536, with the time difference divided by the difference in
         calls;
       - an `extend_from_slice` replica (an `i64` vector plus a `Vec<bool>` validity), which pins
         the bulk append's cost per value.

       If the updated model is above 2.8 × for Q2 or Q3 even with word-wise unpacking, **A0
       escalates to the coordinator before A3** (R4-M3).
     - **A10's protocol** (R4-L8). A10 runs Q2 and Q3 locally and takes the median of 5 warm runs,
       against DuckDB 1.1.3 on one thread on the same CSV. Above 2.6 ×, it applies word-wise
       unpacking. **Above 2.8 × after it, it escalates to the coordinator before `p25-post-1`.**
     - Pre (Phase 23's post): 1.63 s and 1.54 s, against 36 and 32 ms.
   - **The layout exit 3 runs.** `eshop-analytics` calls `lsm_compact_all`, which rewrites every
     run once into level 1 and below (`lsm.rs:2311–2315`). So the queries read **deep groups**:
     about 260 of ≈ 38 500 lines (["Writing a group"](#writing-a-group)'s estimate). The
     histogram confirms it.
   - **Results equal DuckDB's** (Q1's sum and the Q2/Q3 checksums) in every run, pre and post.
   - **Deterministic, every post run, per query:**
     - Q1–Q3: `rows_merged = rows_local = 0` and `groups_bulk + groups_skipped = groups_total`
       (the table is compacted);
     - values decoded per row: exactly **1.00** for Q1, exactly **2.00** for Q2, and
       **≤ 1 + 2f + 0.01** for Q3, where `f` is Q3's printed selected fraction (cost model
       ≈ 0.019). Sequences are not value slots;
     - `values_checked_fused + values_checked_cached` per row: exactly **1.00** for Q1 and
       **2.00** for Q2. For Q3, `rows ≤ values_checked_fused + values_checked_cached ≤ 1.01 ×
       rows` (`day`; Q3 gathers `category` and `amount`, whose fused checks are abandoned and
       reported as `fused_abandoned`; R3-L6). This checks that the fused check runs at the default
       work batch (finding R2-H1).
   - **Reported:** check work (`values_checked_fused`, `chunks_checked_structural`,
     `crc_bytes`); the **group-size histogram** (entries per group in powers of two, finding M5);
     Q1 warm against DuckDB (cost model ≈ 54.5 ms, 5.5 × the baseline, and ≈ 48.5 ms, 4.9 ×,
     with word-wise unpacking; R4-M2, updated by A0's note 1); cold Q1–Q3; load and compaction time; bytes per
     row on disk; peak RSS. Pre prints the counter lines that today's counters give.
4. **E-shop** (gateway, suite `columns`; the e-shop's `order_lines` is column-primary).
   - **Paced (180 ops/s, analytics thread paced at 5 queries/s in pre and post; finding M10).** The
     5 queries/s are 60 % of the ≈ 8.4/s that `p24b-pre`'s analytics p50 of 118.6 ms allows, so
     pre is not saturated.
     - Item A0 adds `eshop --analytics-rate R`. A query whose scheduled start has passed while
       the previous one still ran **is skipped, not bursted**: the next query starts at the next
       slot after now. `analytics skipped` is reported (finding R2-L10).
     - Gates:
     - analytics p50, service time, **≤ 0.3 ×** pre (cost model 0.08–0.17 ×);
     - the analytics thread's `(rows_bulk + rows_skipped) / rows_examined` **≥ 0.9** in every
       post run, read from the analytics queries' per-query captures, so `check_stock` and other
       threads are excluded. The counters count sequences before the filter, so `day ≥ from_day`
       does not enter the ratio (finding H3). Cost model ≈ 0.99: `order_lines` is insert-only, and only the
       memtable's newest sequences are merged;
     - checkout, cart, price_stock, facet, facet_global and history p50 ≤ 1.1 × (no regression:
       flushes and compactions now encode groups); facet p99 ≤ 1.25 ×.
   - **Closed loop, reported separately** (the analytics thread unpaced, as before): ops/s
     ≥ 0.95 × pre; facet p99 ≤ 338 ms in every post run (P2 exit criterion 3). Reported: the
     analytics thread's queries per second, its p50, commits/s, and the other p50s.
   - **Reported:** the group-size histogram of `order_lines` at the end of the paced run; every
     count per operation next to its absolute value.
5. **`facet-sel`: column-primary fetches and scans; D4's precondition** (gateway).
   - **Settled layout** (finding R2-H2; coordinator). Item A0 makes `facet-sel` call
     `lsm_compact_all` on `sel_col` and on `sel_proj`'s row tree after the load, in pre and post.
     `lsm_compact_all` rewrites every run once, so post's `sel_col` reads deep groups (about
     67–69 of ≈ 14 600–14 900 rows; the cost model below), and pre's reads a settled Phase 15
     layout.
     - `sel_row` is left as Phase 24b measured it, so the 1 % repeat of row 27(b) stays
       comparable with `p24b-pre`.
     - `sel_proj`'s projection fetches do not read its row tree. Compacting the row tree keeps
       the shared cache's contents alike in pre and post.
   - **Column-primary table** (cost models under
     ["Cost model of `facet-sel`"](#cost-model-of-facet-sel-on-the-column-primary-table),
     re-derived from the real `sel_col` layout with its Text `pad`; findings M4, R2-H2):

     | Path | Points | Gate (p50) | Cost model |
     | --- | --- | --- | --- |
     | forced bitmap lookup | 1 % to 50 % | ≤ 0.25 × pre | 0.002–0.01 × |
     | forced bitmap lookup | 0.1 % | ≤ 0.5 × pre | ≈ 0.08–0.12 × (of `p24b-pre`'s 1.06 ms) |

     **"Pre" is `p25-pre`**, the compacted `sel_col` that A0 builds (R3-L8). The cost models'
     ratios are against `p24b-pre`'s uncompacted figures and are context only. If compaction
     moves pre's figures, the gates read the new ones.
     | forced table-columns lookup | every point | ≤ 0.5 × pre | ≤ 0.1 × |
     | forced `Bitmap` counts | every point | ≤ 1.15 × pre | 1.0 × (code unchanged) |
   - **Automatic choice:** p50 ≤ 1.25 × the fastest forced path at every point on the row and
     column-primary tables in every post run (Phase 24 exit 3). `BITMAP_MAX_FRACTION_COLUMN` is
     re-set from a local sweep on the post code, in a note committed before `p25-post-1`
     (decision 9). One re-set from a post run and one re-run are budgeted (finding L6).
   - **Row table:** forced bitmap and scan paths ≤ 1.15 × pre at every point. Phase 25a does not
     aim to change these paths. They are touched only through the cache key's new part and the
     colscan restructure for entries sources (finding L5). This is also the post side of row
     27(b)'s 1 % point (exit 6).
   - **The fetch path's per-group cost is bounded, not only modelled** (coordinator, R2-H2). A
     fetch holds the chunk `Arc`s of each touched group for that group's ids. It reads at most
     **3 chunks per touched group**: sequences and the two needed slots for a clean group with
     `max_ts ≤ T` (plus timestamps and kinds otherwise, which the bound then counts as 5). Test
     `fetch_reads_at_most_three_chunks_per_touched_group` checks `chunks_read ≤ 3 × groups
     touched` on a clean table, for both settled and shallow layouts.
   - **Reported at every point** (finding R2-M7): the `sel_col` forced table-columns lookup
     against the `sel_proj` projection scan, and the ratio.
   - **D4's precondition for Phase 25b** (finding H5; ADR-0035 decision 0). The column-primary
     forced bitmap lookup p50 must be **≤ 3 ×** the row-with-projection table's forced bitmap
     lookup p50, in the same post runs' medians, at the 0.1 %, 1 % and 3 % points.
     - Cost model (R2-L1, one set of figures everywhere): 0.9–1.3 × at 0.1 %, 0.55–0.75 × at
       1 %, and 0.6–0.75 × at 3 %. The per-point ratios are reported at every point.
     - **Why 3 ×** (R2-M7). The projection is a resident, decoded, merge-free copy: the upper bound
       of what any persisted layout can do on this read. Within 3 × of it, the column-primary
       table still beats the row store at these points by an order of magnitude (row 1.17 /
       17.4 / 44 ms against ≈ 0.1 / 0.5 / 1.2 ms). Retiring projections then costs less than the
       factor P2 itself allows for analytics against DuckDB (criterion 4).
     - **A10 measures the 0.1 % ratio locally** on the post code before `p25-post-1`. Above 3 ×,
       it escalates to the coordinator before any post run.
     - Met: item B1 may start.
     - Missed: Phase 25b goes back to the user with the figures. The miss is recorded, the gate is
       not moved, and Phase 25a still closes on its other exits.
6. **Carry-overs** (see [the table](#open-items-carried-into-this-phase)).
   - **Orphans after a quiet reopen** (decision log row 22; finding H1; the ADR-0018 amendment
     note).
     - A recovery that writes no manifest and sees no newer manifest **freezes** the names it
       reports as `orphans_kept`.
     - The hook is in `Checkpointer::install`, after a successful `write_manifest`. That covers
       engine checkpoints and the LSM installs, which reach it through `install_edit`
       (`crates/rizzdb-txn/src/lsm.rs:2144`, `m.install(next)`). It does not cover
       `extend_lease`, which calls `write_manifest` directly (finding R2-M4).
     - At the first successful install, the checkpointer deletes only the frozen names, each
       re-checked first: not referenced by the current manifest, not stranded, and below
       `min(next_file_id, first_id, chosen_next_file_id)`.
     - A failed install keeps the set. The scan is attempted once: a failed delete drops the
       rest of the set, left for the next recovery, and does not suspend deletions (review of
       A1–A2, M1).
     - With frozen names waiting and nothing else to install, `Engine::checkpoint` installs a
       copy of the current manifest (review of A1–A2, M2).
     - Tests (item A1):
       - `retired_compaction_inputs_are_kept_orphans_until_a_recovery_writes_a_manifest`
         (`crates/rizzdb-txn/tests/lsm.rs:179`) is **rewritten** as
         `retired_compaction_inputs_are_deleted_at_the_first_install_after_a_quiet_reopen`. It
         reproduces row 22, and its new assertion fails before;
       - `runtime_orphan_scan_spares_runs_a_reader_holds` holds a scan's old root across the first
         install, while a compaction retires a run of the chosen manifest; the run's file
         survives, the scan completes, and the frozen orphan is gone. A fresh scan at the install
         would have deleted the held run;
       - `checkpoints_flushes_and_compactions_run_concurrently`
         (`crates/rizzdb-txn/tests/lsm.rs:499`; R3-L4) goes back to requiring that no frozen
         orphan survives the next install.
   - **`facet_plan` and the `facet_global` p50** (row 27(a); findings M14 and L7).
     - **Measurement.** Before `p25-pre-1`, item A2 times locally `facet_counts_filtered` in
       `facet_global`'s shape over a seven-position index and over a one-position index, and
       `facet_plan` alone in both, with 20 000 operations each.
     - **Rule, fixed now.** Call the whole operation's local difference (seven minus one) `D`, and
       the `facet_plan` difference `P`. The trim fires if `D > 0`, `P ≥ 1 µs` and `P ≥ D / 2`. If
       `D ≤ 0`, the gap does not reproduce locally: the rule does not fire, and the numbers are
       recorded.
     - **If it fires,** `facet_plan` stops cloning the `TableDef` and the `IndexDef`
       (`crates/rizzdb-txn/src/txn.rs:310`, `crates/rizzdb-txn/src/facets.rs:239`) and keeps
       borrowed positions. Its gate is deterministic: **allocations per `facet_plan` call ≤ 4**
       (counting allocator, ADR-0028; today one per cloned name, column and band vector; fails
       before).
     - **Latency, either way:** paced facet_global p50 ≤ 1.1 × pre.
     - **Closing row 27(a):** if post's paced facet_global p50 is ≤ 1.1 × `p24b-pre`'s 34.4 µs (≤
       37.8 µs) on the same kernel, row 27(a) is closed in a decision-log note. Otherwise it stays
       open for Phase 27, with item A2's local breakdown, and is re-deferred to P3's query engine
       (D3) if the rule did not fire.
   - **The 1 % row lookup point** (row 27(b)). The three `p25-pre` runs repeat it on the code
     Phase 24b measured.
     - If their median is ≤ 1.15 × `p24b-pre`'s 14.56 ms (≤ 16.74 ms), row 27(b) is closed as
       run-to-run spread in a decision-log note.
     - Otherwise, item A2 profiles the row table's bitmap lookup at 1 % before item A3 starts, and
       the finding goes back to design.
     - Exit 5's ≤ 1.15 × gate covers the post side.
   - **The row build** (rows 14(a), 16, 18): re-deferred to P3 (decision 6). Item A0 adds the
     `lsm-reads` kind "key range of 100, ids only" next to the existing one, so the share of the
     row-image decode is measured on the gateway in pre and post. It is reported.
7. **Correctness:**
   - the full definition of done, including loom, `RIZZDB_LSM_TINY` and the CI job
     `storage-column` (`RIZZDB_STORAGE=column`, `.github/workflows/ci.yml`);
   - the model differential on three storages, through the new scan, fetch, point and cursor
     paths;
   - the crash loop: a **1 200-run** local `release-checked` campaign after item A6b (200 seeds per
     storage, sync and 50 % async), with format-2 runs written by flushes, compactions and spills
     and the directory-exactness assertion on;
   - a **300-run** campaign at item A10, after RLE and late materialization (finding M12; 50 seeds
     per storage and mode).
8. **No regression** (suite `columns`, against `p25-pre`):
   - `lsm-reads` LSM point by key cold and warm p50 ≤ 1.05 ×;
   - key range of 100 blocks per op ≤ pre + 0.5;
   - Phase 23 index kinds and Phase 24 fixed-cost kinds warm p50 ≤ 1.1 ×;
   - the new column-primary point by key **warm** p50 ≤ 1.1 × (cold is reported: a known limit,
     since a cold read reads one chunk per needed column);
   - `latency --storage lsm --representations index` commit p50 ≤ 1.1 × (decision 8);
   - `explain` of Q1–Q3 unchanged (golden).
9. **DuckDB at 50 M lines** (decision log row 5). One run, `p25-analytics-50m-1`, at the measured
   post commit (suite `analytics-50m`). **Reported:** Q1–Q3 warm and cold against DuckDB on one
   and four threads, load time, peak RSS and the group-size histogram. Phase 27 gates it with
   three runs (decision 7). If item A0's local RSS check projects more than 12 GiB at 50 M, the
   run uses 25 M and says so.

### Part B (Phase 25b): projections retired

**Precondition:** exit 5's D4 gate is met in `p25-post-1..3`, and Phase 25a is closed. Otherwise
Part B is not started and goes back to the user.

10. **Removal is complete** (ADR-0035 decisions 1, 3, 4).
    - These identifiers no longer exist in `crates/`, outside the refusal messages of old formats:
      `ProjectionDef`, `ProjectionId`, `create_projection`, `drop_projection`,
      `CatalogChange::CreateProjection`, `CatalogChange::DropProjection`, `Scan::Column`,
      `AccessPath::Column`, `FileKind::Segment`, `RepKey::Projection`, `GenerationBuild`,
      `SwapKind`, `SegmentBuilder`, `projection_stats`, `wait_for_coverage`.
      `scripts/check-disallowed.sh` gains a rule that fails on any of them outside an allowlist
      of `// legacy:` markers, as the slot rule does.
    - `rizzdb-column` keeps the delta log, its roots, runs, arenas, `RowSet`, `SetOnce` and the
      oracle `DeltaStore`. `Segment` becomes `MemSchema` (column types only). `file.rs`,
      `generation.rs`, `merge.rs` and the segment's blocks and encodings are deleted.
    - **README** (finding M13):
      - the `CREATE PROJECTION` sketch and the "Secondary projections can lag" sentence
        ("Authority and redundancy", around line 195) are rewritten for column-primary tables;
      - the first end-to-end experiment's "a column projection" (around line 312) is updated;
      - the workspace tree's `rizzdb-column` comment (around line 324) and every other mention of
        projections as a feature are updated.
    - **P1 exit criterion 3**, which P2 criterion 7 requires, is restated (finding M13). P1's
      text: "fresh snapshots are always covered by synchronous representations (forced column
      and index queries at `visible_ts` never return `NotCovered`)".
      - After Part B, a "forced column query" is `AccessPath::TableColumns`, which the table's
        authority answers at every snapshot at or above its lower bound.
      - Bitmap indexes are the only synchronous representations, and the criterion keeps its
        Phase 11 narrowing for them.
      - The restatement goes in Part B's decision-log row. Test
        `forced_table_columns_at_visible_ts_is_covered` runs on row and column-primary tables;
        the forced-index coverage tests stay.
    - The deleted line count is reported (`git diff --shortstat` over Part B's range, `crates/`).
11. **Format generation B** (decision 13; finding L3).
    - `MANIFEST_V7_MAGIC` and record payload `FORMAT_VERSION = 6`. The WAL segment layout does not
      change, so `SEGMENT_FORMAT` stays 6.
    - In payload 6, catalog change tags 1 and 7 are a corruption error.
    - A v6 manifest is refused with `Unsupported` ("a database written before Phase 25b"), and
      nothing is deleted. A payload-5 record cannot be reached, because its database is refused at
      the manifest first. A test plants one under a v7 manifest and checks the corruption error.
    - Newer manifests and payloads are refused with `Unsupported`.
    - A `.seg` file in the directory is left alone: it is no longer an id-named file, so the orphan
      scan neither reads nor deletes it (test).
12. **Tests rewired; the saturation test replaced** (row 26).
    - Every test that used a projection as a generic representation is moved:
      - to a bitmap index, for the persisted-decision, recovery, crash, maintenance, work-bound
        and drop tests;
      - to a column-primary table, where it tested a column access path.

      Tests of projection-only behaviour are deleted. An implementation note lists each file and
      its fate.
    - The differential coverage count per storage (the fixed seed set's ops per kind, Phase 24
      item 1) is unchanged except for the deleted projection kinds, and every remaining kind
      still occurs at least 5 times.
    - `projection::tests::swaps_install_under_saturation` is deleted with projections. Its index
      half becomes `index::tests::prune_installs_under_saturation`:
      - its progress bound counts `gc()` rounds per phase (at most 10 000 rounds to the first
        prune install), instead of a wall clock started with the whole test;
      - a 60-s wall clock stays only as a hang guard;
      - it passes 50 consecutive local runs under `cargo nextest run --workspace` with the default
        test threads (item B5's note).
13. **No regression and the effect of retirement** (`p25b-post-1..3` against `p25-post-1..3`,
    with the accepted differences of decision 15; finding M11).
    - Gates:
      - e-shop paced p50s ≤ 1.1 × and closed-loop ops/s ≥ 0.95 ×;
      - `lsm-reads` kinds as exit 8;
      - `latency --representations index` commit p50 ≤ 1.1 ×;
      - `facet-sel` row and column-primary tables ≤ 1.15 × at every point (`sel_proj` stays as a
        row table without its projection, so the shared cache sees the same tables; its
        projection rows are dropped from the report);
      - analytics Q2/Q3 warm ≤ 1.1 × (finding R2-L12), and criterion 4 still met.
    - **Reported:**
      - write amplification at 100 commits/s (`wa-lsm-100`): pre with `items_p` and the index,
        post with the index only. This is P2 criterion 6, whose rate dependence Phase 26 closes;
      - peak RSS of every command;
      - the deleted lines.

## Scope

**In:**
- exits 1–13; ADR-0034 and ADR-0035, and the ADR-0018 amendment note;
- run format 2 with row groups and six encodings; the chunk cache; the three check modes;
- row cursors, point reads, `multi_get` and fetches over format 2;
- the scan with bulk slices, zone skips and local resolution; late materialization and filters
  on encoded chunks;
- typed grouping and aggregation in the executor;
- the runtime orphan scan; the `facet_plan` measurement and its conditional trim;
- the bench: suite `columns`, the latency `index` mode, the paced analytics thread, the
  column-primary lsm-reads kinds and the ids-only key-range kind; the 50 M run;
- deleting projections, conditional on D4, with two format generations, one per part.

**Out:**
- **Pages inside chunks** (ADR-0034, alternatives): cold point reads on column-primary tables
  read whole chunks. Known limit.
- **Regrouping on trivial moves:** deep levels may hold shallow groups (known limit; finding M5).
- **Row-tree (entries) runs** keep their format: the key tree, ordered-index trees and the row
  tree of LSM tables. So does the row materialization of their reads (decision 6).
- **Multi-column pushdown.** The scan pushes down one `ValueRange`, as today (`plan.rs`,
  `pushdown_of`). The residual stays in the executor, now typed. Conjunctions in the storage scan
  are P3 planner work.
- **Expressions in aggregates** (`SUM(qty * price)`; Phase 18's emulation list), joins, SQL: P3.
- **Parallel scans.** The comparison is single-threaded (row 5).
- **SIMD unpacking.** It is a lever if Q2 misses (Risks), not part of the plan.
- **Statistics and a cost model over groups:** P3. The directory makes them available.
- **Converting a table's storage** (row ↔ column-primary): still deferred (ADR-0014 amendment 10,
  ADR-0035 decision 2).
- **Covering ordered indexes** (ADR-0029 excluded covering columns): P3, if a workload needs them
  after projections go.
- **Change-driven checkpoints** (P2 criterion 6): Phase 26.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| Analytics at 50 M lines after Phase 25 | Decision log row 5 | Exit 9 (one reported run); Phase 27 gates it (decision 7) |
| Row build: warm key range of 100 at 0.82 × (gate 0.5 ×) | Row 14(a), Phase 21 results | Re-deferred to P3 (decision 6); exit 6 adds the ids-only kind as a measurement |
| Warm point by key 1.13 × its control, carried "with Phase 21's row materialization" | Rows 16, 18 | Re-deferred with the row build (decision 6); exit 8 keeps the no-regression gate |
| Paced history p50 (the query layer's fixed cost) | Rows 18, 23 | Re-deferred to P3 (D3, decision 6); exit 4 keeps history p50 ≤ 1.1 × |
| Kept orphans after a reopen that writes no manifest | Row 22, Phase 24 results ("Correctness") | Exit 6, item A1, ADR-0018 amendment note |
| `swaps_install_under_saturation` fails under load | Row 26 | Exit 12, item B5 |
| `facet_global` p50 at 1.135 × after Phase 24b; measure `facet_plan` over seven positions | Row 27(a) | Exit 6, item A2 |
| Forced bitmap lookup, row table, 1 % at 1.196 × | Row 27(b) | Exit 6 (`p25-pre` repeats it), exit 5 (post) |
| Count gates per operation; equal-work comparisons | Row 23 | Every e-shop latency gate is paced, the analytics thread included; counts are deterministic or per operation |
| Spend reported from billing, estimates at ≈ $0.06 a run | Row 25 | ["Budget"](#budget) |
| D4: "retired if the Phase 18 and Phase 25 measurements support it" | `docs/p2-plan.md`, "Decisions" | Exit 5's precondition; Part B starts only if it is met |

## Design

### Where the current code changes

| Today | Phase 25 | Item |
| --- | --- | --- |
| Column blocks, ≤ 1 024 entries or 16 KiB, one CRC per block (`crates/rizzdb-lsm/src/colblock.rs:9–27`) | Row groups of chunks, one CRC per chunk; run header byte 17 = 2 | A4 |
| FOR and Text/Json dictionary or plain (C5, C7) | `encoding.rs`: FOR, FLOAT, BOOL, DICT (`I64`, `Text`, `Json`), PLAIN with offsets, RLE; random access, typed decode with a fused check, gather, filter | A3, A8 |
| Zone block per block (footer bytes 24–28) | Group directory in the same place | A4 |
| Open check `props.entries ≤ blocks × MAX_BLOCK_ENTRIES` (`crates/rizzdb-lsm/src/run.rs:1733`) | Format 2: `props.entries = Σ entries`, the `distinct` sum rule | A4 |
| `RunCursor` over blocks; `block_for_scan` (`run.rs:1840`) | `RunCursor` over one decoded group per run for format 2; `block_for_scan` unchanged for entries runs | A4 |
| `LsmConfig::max_block_entries`, `column_block_bytes` (`crates/rizzdb-txn/src/lsm.rs:148–152`) | `group_entries: [4 096, 65 536]`, `group_bytes: [64 KiB, 512 KiB]` (shallow, deep); tiny `[16, 64]`, `[1 KiB, 4 KiB]` | A4 |
| Cached column `Block`, charged at its decoded upper bound (Phase 15 decision 9) | Cached `CheckedChunk`, encoded, charged by variant (finding M3) | A5 |
| Point reads on column runs: one row of a cached block | Galloping search in the FOR-packed sequences, random access per needed slot | A5 |
| `LsmColumnScan`: per-entry merge of every source (`crates/rizzdb-txn/src/lsm/colscan.rs`) | Lazy heads; zone skip, bulk and local slices for format-2 runs; per-entry typed merge elsewhere; `merge_all` kept as the oracle (adapted to format 2 in A4) | A4, A6a, A6b, A7 |
| `BatchStream::pull` copies each chunk row by row (`crates/rizzdb-txn/src/batch_stream.rs:189–203`) | Bulk append per column with `Column::append` when no own write falls in the chunk's id range | A6b |
| `ChunkedRead` "examines at most `max` row chains" (`crates/rizzdb-txn/src/table.rs:102–121`) | Units: a row chain, or one skipped group; `examined_through` as an overlay point | A6a |
| `Aggregator`'s global groups in `BTreeMap<Vec<Value>, u32>` (`crates/rizzdb-query/src/exec.rs:225`) | Typed index for one `I64` key | A9 |
| Recovery deletes orphans only when it wrote a manifest (`crates/rizzdb-log/src/recovery.rs:1188–1194`) | Plus a frozen, deferred set deleted at the first install | A1 |
| `facet_plan` clones the `TableDef` and each `IndexDef` (`txn.rs:310`, `facets.rs:239`) | Borrowed, if item A2's rule fires | A2 |
| The e-shop's analytics thread loops unpaced | `--analytics-rate R`; the paced run uses 5/s in pre and post | A0 |
| Projections across `rizzdb-txn`, `rizzdb-column`, `rizzdb-query`, `rizzdb-log`, the bench and the README | Deleted, if D4's precondition holds | B1–B5 |
| `latency` creates `items_p` and an index (`crates/rizzdb-bench/src/workload.rs:622`); `--representations 0` or `1` | `--representations index`, used by the gated latency run | A0 |
| `facet-sel` builds `sel_proj` with a projection (`crates/rizzdb-bench/src/experiments.rs:3305`) | Kept in 25a (D4's evidence); in 25b the same row table without the projection | A0, B5 |

### Types and interfaces

#### Encodings (`crates/rizzdb-lsm/src/encoding.rs`, new; item A3, RLE in A8)

```rust
/// The encoding byte of a value chunk (ADR-0034 decision 4; rule G6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Encoding { For = 1, Float = 2, Bool = 3, Dict = 4, Plain = 5, Rle = 6 }

/// How much of a chunk has been checked (ADR-0034 decision 5; finding H4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    /// G1 and the header rules: CRC, encoding byte, widths ≤ 64, every length and offset
    /// within bounds, validity popcount, the last offset or run end. Every access is in bounds.
    Structural,
    /// Every rule G6–G13 (UTF-8 and canonical JSON included).
    Full,
}

/// One slot's values in one group, ready for random access. Immutable, and shared (`Arc`): its
/// `Checked` level is fixed at construction and never changes (finding R2-L3).
pub struct ValueChunk { /* raw bytes, spec, puts, encoding, parsed headers, validity rank, Checked */ }

/// The fused check of one chunk across a scan's contiguous slices (findings R2-H1, R3-M1),
/// held by the scan per (source, group, slot), never by the chunk. It is folded **inside**
/// `decode_range` and `select`, in their decode loops, from the raw encoded values (R4-M4):
/// - FOR deltas give the minimum and maximum, before the base is added;
/// - FLOAT values give the minimum and maximum in the canonical total order;
/// - BOOL values give whether any false and any true occurred;
/// - DICT codes give the dictionary-use bitset (`select` reads every code of its range). The
///   minimum and maximum are the smallest and largest used entries, free because the entries
///   are sorted;
/// - RLE gives the index and value of the last run the slice touched, so equal adjacent runs
///   are detected across slice boundaries;
/// - PLAIN gives the last offset. **PLAIN Text and Json are exempt from the fused G13**: their
///   zone (16-byte truncated, rounded-up bounds) is left to the Full check at cache insert;
/// - validity gives the NULL count.
pub struct FusedCheck { /* next slot expected, min, max, nulls, any-false/any-true, dictionary-use bitset, last run index and value, last offset */ }

impl FusedCheck {
    pub fn new(chunk: &ValueChunk) -> Self;
    /// Whether the check is still alive (no slice has skipped slots).
    pub fn alive(&self) -> bool;
    /// After the slice that ends the chunk, it verifies (finding R3-M2):
    /// - G7: base = minimum, width minimal, padding 0;
    /// - G8: every dictionary entry used, and the entries sorted (R4-M4);
    /// - G9: offsets non-decreasing to the byte count;
    /// - G10: adjacent runs differ;
    /// - G13: the group's zone equals the folded minimum, maximum and NULL count (free), for every
    ///   encoding but PLAIN Text and Json.
    pub fn finish(self, chunk: &ValueChunk, zone: Option<&Zone>) -> Result<(), String>;
}

impl ValueChunk {
    /// The structural check of `bytes` (the chunk with its CRC) as slot `spec` of a group with
    /// `puts` puts; builds the validity rank (one `u32` per 512 slots). Total on any input; the
    /// error names the rule.
    pub fn structural(bytes: Arc<[u8]>, spec: ColumnSpec, puts: u32) -> Result<Self, String>;
    /// `structural` plus every per-value rule (cache insert).
    pub fn full(bytes: Arc<[u8]>, spec: ColumnSpec, puts: u32) -> Result<Self, String>;
    pub fn checked(&self) -> Checked;
    pub fn len(&self) -> usize;
    pub fn is_valid(&self, i: usize) -> bool;
    /// Slot `i`'s value: O(1) for FOR, FLOAT, BOOL, DICT and PLAIN; O(log runs) for RLE. The
    /// value itself is checked (type range, UTF-8, canonical JSON, code < k).
    pub fn get(&self, i: usize) -> Result<Value, String>;
    /// Appends slots `r` to `out`, typed, with validity (a memset when `nulls = 0`). Every value
    /// is checked as it is decoded (V rules, a checked `base + delta`). With `fused`, the slice
    /// is folded into it in the same loop. A slice that does not start at the check's next
    /// expected slot abandons it.
    pub fn decode_range(&self, r: std::ops::Range<usize>, out: &mut Column,
        fused: Option<&mut FusedCheck>) -> Result<(), String>;
    /// Appends the slots `sel` (strictly ascending) to `out`; each gathered value is checked.
    pub fn gather(&self, sel: &[u32], out: &mut Column) -> Result<(), String>;
    /// Appends to `sel` the slots of `within` whose value `range` matches (NULL never matches).
    /// DICT evaluates `range` once per dictionary entry, RLE once per run; returns the number of
    /// `ValueRange::matches` evaluations. Values are checked as in `decode_range`. Item A3
    /// evaluates per decoded value; per-entry DICT and per-run RLE evaluation land in A7 and A8.
    /// With `fused`, the slice is folded into it as in `decode_range` (R3-M1).
    pub fn select(&self, range: &ValueRange, within: std::ops::Range<usize>, sel: &mut Vec<u32>,
        fused: Option<&mut FusedCheck>)
        -> Result<u64, String>;
    pub fn encoded_len(&self) -> usize;
}

/// Encodes one slot of a group (`values` holds its puts in entry order, NULLs by validity),
/// choosing the smallest admissible encoding with ties FOR, FLOAT, BOOL < RLE < DICT < PLAIN.
/// Writes `encoding u8 | nulls u8 | [validity] | data | crc u32`. Dispatch by `PhysicalType`.
pub fn encode_slot(spec: ColumnSpec, values: &Column, out: &mut Vec<u8>) -> Encoding;

/// A FOR-packed `u64` array read in place (key chunks): `get(i)`, and the galloping and binary
/// searches of the sorted sequences.
pub struct PackedU64 { /* bytes, base, width, n */ }
```

**Invariants:**
- for every `c` built by `full(encode_slot(spec, v))`, `c.get(i) == v.get(i)` for every `i`;
- the bytes are canonical for their encoding (G7–G11);
- a structural chunk never reads out of bounds, on any input;
- every `Value` that a structural chunk hands out has been checked.

**Trusted under the CRC until a full or fused check:** the per-value canonical form of values
never accessed, namely the minimum as the base, every dictionary entry used, sorted entries, and
the zone's tightness.

#### Row groups (`crates/rizzdb-lsm/src/colblock.rs`, rewritten; item A4)

```rust
/// One group's directory entry (ADR-0034 decision 2), pinned in the `RunHandle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMeta {
    pub first_seq: u64,
    /// The last sequence (from the index entry's `last_key`).
    pub last_seq: u64,
    pub entries: u32,
    /// Distinct sequences.
    pub distinct: u32,
    pub puts: u32,
    /// `distinct == entries == puts` (set if and only if, G2).
    pub clean: bool,
    /// The group's first sequence continues from the previous group (flag bit 1).
    pub continues: bool,
    /// The group's last sequence continues into the next group (flag bit 2).
    pub continued: bool,
    pub min_ts: Timestamp,
    pub max_ts: Timestamp,
    /// Slots the group holds (≤ the run's: Phase 16).
    pub slots: u16,
    /// Each chunk's byte length, CRC included: sequences, timestamps, kinds (0 if clean), slots.
    pub chunk_lens: Box<[u32]>,
    /// One zone per zoned slot (Phase 15's `Zone`, Json excluded).
    pub zones: Box<[Zone]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChunkId { Sequences, Timestamps, Kinds, Slot(u16) }

/// A checked chunk, held encoded (finding M3).
pub enum CheckedChunk {
    /// Sequences or timestamps: a FOR array read in place.
    Keys(PackedU64),
    /// The kinds bitmap with its rank (4 bytes per 512 bits).
    Kinds(PutBits),
    Slot(ValueChunk),
}

/// Builds one group (`RunWriter`, format 2).
pub struct GroupBuilder { /* ... */ }
```

`ColumnBlockBuilder`, `RawColumnBlock`, `CheckedBlock` and `BlockKeys` are replaced. `Zone`,
`ColumnSpec`, `zoned` and `BlockFormat` stay; `BlockFormat::Columns` is written as tag 2.

#### Run handle, cursor, writer, cache (`crates/rizzdb-lsm/src/run.rs`, `cache.rs`; items A4–A5)

```rust
impl RunHandle {
    /// The group directory (format 2 only; empty otherwise).
    pub fn groups(&self) -> &[GroupMeta];
    /// Chunk `c` of group `g`, cached or read, fully checked and inserted (point reads,
    /// `multi_get`, fetches, `RunCursor`).
    pub fn chunk(&self, g: usize, c: ChunkId) -> Result<Arc<CheckedChunk>>;
    /// Without inserting: the cached chunk through `peek`, else read and structurally checked
    /// (scans; Phase 15 decision 8).
    pub fn chunk_for_scan(&self, g: usize, c: ChunkId) -> Result<Arc<CheckedChunk>>;
    /// Debug checks only: read and fully checked, no cache, no counters (finding M8).
    #[cfg(debug_assertions)]
    pub fn read_chunk_unaccounted(&self, g: usize, c: ChunkId) -> Result<CheckedChunk>;
}

pub struct RunOptions {
    // ...as today, with `max_block_entries` and `column_block_bytes` replaced by:
    /// Format 2: a group closes at this many entries, at the next sequence boundary.
    pub group_entries: usize,
    /// Format 2: a group closes when its estimate reaches this (see "Writing a group").
    pub group_bytes: usize,
    /// Format 2: a group closes **inside** a sequence when its entries reach this (≤ the format
    /// bound 2^20, which G2 checks; default 2^20, 128 under `RIZZDB_LSM_TINY`, never below the deep `group_entries`; also an `LsmConfig` field; findings R2-M2,
    /// R2-M3).
    pub max_group_entries: usize,
}
```

- **Cache key:** `(FileId, offset, part)`. `part` is 0 for an entries block and `1 + chunk index`
  for a chunk of the group at `offset`.
- **Charges, fixed at insert** (finding M3):
  - `Keys`: `size_of::<CheckedChunk>() + encoded_len`;
  - `Kinds`: that, plus `4 × ⌈entries / 512⌉`;
  - `Slot`: that, plus `4 × ⌈puts / 512⌉`.

  Nothing is held decoded. `tests/block_charge.rs` checks the charges against real allocations.
  `cold_column_table_fits_the_cache_at_encoded_size` (finding R2-H3) holds a 1 M-row table of
  `sel_col`'s schema, Text `pad` included, in deep groups. It checks two bounds:
  - the chunks a lookup reads (sequences, `id`, `f`) total ≤ 8 MiB (estimate ≈ 4.1 MB);
  - all chunks total ≤ 48 MiB (estimate ≈ 34 MB, mostly `pad`).

  Both fit the bench's 128 MiB cache.
- **`LsmConfig`** (`crates/rizzdb-txn/src/lsm.rs:115`): `group_entries: [usize; 2]` and
  `group_bytes: [usize; 2]`, shallow then deep, and `max_group_entries: usize` (default 2^20,
  tiny 128; validated ≥ the deep `group_entries`, R3-M5). Shallow covers flush, spill and level-0
  outputs; deep covers rewrites into level ≥ 1.

#### Scan (`crates/rizzdb-txn/src/lsm/colscan.rs`; items A6–A7)

The **`ChunkedRead` contract**, as amended by item A6a (`crates/rizzdb-txn/src/table.rs:102–121`):

> `next_chunk(max)` examines at most `max` **units** under at most one lock hold. A unit is one
> row chain examined, or, in a column-primary scan, one group skipped whole by its zone.
> `examined_through` is the last sequence examined or skipped. It is non-decreasing across
> calls, at or above every row returned so far, and below every row a later call returns; the
> stream overlays own writes up to it. Two implementations of one read may cut chunks
> differently: only the concatenated rows and the final `more = false` are defined.

The Phase 15 scan is kept as `LsmColumnScan::merge_all` (`#[doc(hidden)]`), the oracle of exit 2.

Counters, added to `ColumnScanStats` and summed into `LsmStats` (Relaxed, measurement only):

| Counter | Counts |
| --- | --- |
| `groups_total` | format-2 groups in the scan's root at creation |
| `groups_skipped`, `rows_skipped` | groups skipped by their zone (no chunk read), and their `distinct` |
| `groups_loaded` | groups loaded by the scan: their sequences chunk is read unless the group is dense (R4-L2) |
| `groups_bulk`, `rows_bulk` | groups with at least one bulk slice; **sequences** in bulk slices, before the filter |
| `groups_local`, `rows_local` | groups with at least one local slice; **sequences** in local slices, before visibility and the filter |
| `rows_merged` | sequences decided by the cross-source merge, every memtable and entries-format sequence included, and continued sequences |
| `rows_examined` | `rows_bulk + rows_local + rows_merged + rows_skipped` (checked in debug builds) |
| `rows_emitted` | rows returned (after visibility and the filter) |
| `chunks_read` | chunks read from the cache or the file |
| `values_decoded`, `values_skipped` | value slots decoded or skipped, exact per decoded position |
| `values_boxed`, `mem_values` | `Value`s built for run cells (merge path; 0 by design), and for memtable cells |
| `filter_evaluations` | `ValueRange::matches` calls by `select` |
| `stream_rows_moved`, `stream_rows_bulk`, `stream_rows_per_row` | rows `BatchStream` passed by move-through, by bulk append, and by today's per-row path (R4-M5). They land in A0 on today's code, which counts every row as per-row, so the A6b test fails on an assertion before |
| `values_checked_fused`, `values_checked_cached`, `fused_abandoned`, `chunks_checked_structural`, `crc_bytes` | the scan's check work: values (puts) covered by a completed fused check; values (puts) of cache-peeked `Full` chunks decoded to their end (R4-L3); fused checks abandoned on a non-contiguous slice or a dropped stream (findings H4, R2-H1, R3-M2) |

#### Stream append (`crates/rizzdb-core/src/batch.rs`, `crates/rizzdb-txn/src/batch_stream.rs`; item A6b)

```rust
impl Column {
    /// Appends `src[r]` to `self`, data and validity, by `extend_from_slice`, where both columns
    /// have one logical type (R4-L1). For `Dict`, the codes are extended directly only when
    /// `Arc::ptr_eq(&self.dict, &src.dict)` and every code of `src[r]` is below `dict.len()` (no
    /// extras); otherwise per value with `code_of`. A `Text` target from a `Dict` source, and the
    /// reverse, append per value. An empty `r` is a no-op.
    pub fn append(&mut self, src: &Column, r: std::ops::Range<usize>);
}
```

`BatchStream::pull` uses it only for `Fetched::Columns` chunks. `Fetched::Rows` chunks keep
today's per-row path. A chunk "has no own write" when the next unmerged own write's `RowId` is
above the chunk's `examined_through` (not only its last row id). Every own write at or below it
is merged by today's rules first. The three cases (move-through, bulk append, per row) are under
["Cost model of the analytics queries"](#cost-model-of-the-analytics-queries).

#### Executor (`crates/rizzdb-query/src/exec.rs`, `kernels.rs`; item A9)

`Aggregator`'s global index takes one of two forms:
- `GroupIndex::I64`, for one group column of physical type `I64`. A batch whose keys span at most
  65 536 values uses a direct array of local slots; other batches use an Fx hash map `i64 → u32`.
  NULL has one slot.
- `GroupIndex::Values`, today's map, for every other key.

`finish` orders groups by key, as today. MIN and MAX of `I64` and `F64` accumulate typed. No
public signature changes; results and `explain` are unchanged.

**The per-batch typed aggregation kernel** (coordinator, A0 escalation; mandatory, not on the cut
list; implementation note 1). Item A0 measured today's fold at 5.3–6.2 ns a row without grouping:
every row updates the one group's count and sum through memory, a store-to-load chain. For
`COUNT`, `SUM` and `AVG` over `I64` (and `F64`) inputs, the fold becomes a kernel per batch:
- **Typed state per group slot.** A `GroupIndex::I64` key's slot is `key − base` into typed
  arrays of sums and counts, grown when a key falls outside them (a predictable branch, no
  pre-pass over the batch). No `Vec<usize>` of rows and no `group_of` vector is built when the
  batch has no residual filter.
- **Independent accumulators.** Each slot holds `L` lanes (row `i` goes to lane `i mod L`; `L`
  between 4 and 8, fixed by A9's measurement), so consecutive rows of one group do not chain
  through one counter. Sums accumulate in `i64` lanes and are merged into the group's `i128`
  state before they could overflow. **The bound comes from the input's type, with no pre-pass
  over the batch** (A0 measured a min/max pass at 1.35 ns a row): a `Decimal(p, s)` input has
  `|units| < 10^p`, so its lanes are flushed every `⌊2^62 / 10^p⌋` rows; an `Int64` input has
  no type bound, so its lane adds are `checked_add`, and an add that would overflow flushes
  that lane into the `i128` state and retries (a predictable branch). Counts accumulate in
  `u32` lanes, flushed with the sums.
- **One NULL rule:** a batch with a residual filter, or with a NULL in its key or in an
  aggregated column, takes today's per-row path over `rows`; every other batch takes the
  kernel. With one group (no `GROUP BY`) the kernel counts by batch length (`rows += len`).
  Other key types also keep today's path.
- Tests: `typed_kernel_equals_value_fold` (a property test over keys, NULL patterns, filters,
  batch sizes 1–8 192 and overflowing `Int64` sums, against today's fold kept as the oracle) and
  `group_key_values` as above.

Test-only counter `GROUP_KEY_VALUES` (thread-local): the `Vec<Value>` keys built. It is at most
the number of groups for a typed key (finding M12; fails before, where it is batches × local
groups).

#### Checkpointer (`crates/rizzdb-log/src/checkpoint.rs`; item A1; finding H1)

```rust
impl Checkpointer {
    /// Recovery kept `names` as orphans because it wrote no manifest and saw no newer manifest:
    /// delete exactly these at this process's first successful `install` (never recomputed).
    pub fn defer_orphans(&mut self, names: BTreeSet<String>);
}
pub struct CheckpointStats { /* ... */ pub runtime_orphans_deleted: u64 }
```

`recovery::finish` calls `defer_orphans(orphans_kept)` exactly when `wrote_manifest == false`,
`!newer_manifest_exists` and the set is non-empty. The algorithm is under
["The runtime orphan scan"](#the-runtime-orphan-scan). The probe gains
`Phase::RuntimeOrphanScan`.

#### Bench (`crates/rizzdb-bench`; items A0, A10)

- `latency --representations index`: `LatencyMode::IndexOnly` creates the index and no
  projection.
- `eshop --analytics-rate R`: the analytics thread schedules its queries at `R` per second from
  a fixed start, with service and scheduled-start latency as for the other operations. Without
  it, the thread loops as today. The paced suite command passes `--analytics-rate 5`.
- `lsm-reads` gains `RowStorage::Column` (point by key cold and warm, `RowId` range of 10 000,
  reported except exit 8's warm point by key). It also gains, on every storage, "key range of
  100, ids only" (`scan_range` projected to the key column).
- `eshop-analytics` and the e-shop report print, per query, the scan counters above, values
  decoded per row, Q3's selected fraction and the group-size histogram.
- `rizzdb-experiment facet-plan --ops N` (local only): item A2's measurement.
- Suites `columns` and `analytics-50m` in `scripts/bench/gce-startup.sh`.

### Data formats

#### Run file, format 2 (Phase 25a)

These parts are unchanged (`crates/rizzdb-lsm/src/run.rs:1–24`): the envelope, the 32-byte
header, the index, the filter, the properties and the 64-byte footer.
- **Header byte 17** is the format: **2** marks a run of row groups.
- **Footer bytes 24–28** hold the **directory block**'s length. The block lies between the
  properties and the footer and is covered by `meta_crc`.
- **Index entry per group**, in today's layout: `last_key` is the row key of the group's last
  sequence, `last_ts` is its last entry's timestamp, then `offset` and `len`.
- **`block_count`** counts groups.

```text
group g (at index entry g's offset, len bytes; len = Σ chunk_len):
  chunk 0, sequences:   1u8 (FOR) | FOR_u64(entries)                         | crc32c u32
  chunk 1, timestamps:  1u8 (FOR) | FOR_u64(entries)                         | crc32c u32
  chunk 2, kinds:       absent (chunk_len 0, no CRC) if clean, else bitmap(entries) | crc32c u32
  chunk 3 + c, slot c:  encoding u8 | nulls u8 (0 none, 1 bitmap follows)
                        | [validity bitmap(puts)] | data over the q non-NULL puts | crc32c u32

FOR_u64(n) = base u64 | width u8 | packed(n values of v − base, width bits each)
FOR_i64(n) = FOR_u64(n) of (v XOR 2^63)                      // order-preserving, as Phase 15
packed     = LSB first, bit i of value j at bit j × width + i, padding bits 0
bitmap(n)  = ⌈n / 8⌉ bytes, bit i = 1 for a put (kinds) or not-NULL (validity), padding 0
crc32c     = over the chunk's bytes before it; chunk_len counts the 4 CRC bytes

directory block:
  group_count u32                                            // = footer block_count
  per group g:
    first_seq u64 | entries u32 | distinct u32 | puts u32
    flags u8 (bit 0 clean, bit 1 continues, bit 2 continued; bits 3–7 zero)
    min_ts u64 | max_ts u64 | slots u16
    (3 + slots) × chunk_len u32                              // contiguous from the group's start
    zone entry: per zoned slot c < slots, Phase 15's Zone (flags, nulls, min, max)
```

Slot data by encoding (`q` = non-NULL puts):

| Byte | Encoding | Physical types | Data |
| --- | --- | --- | --- |
| 1 | FOR | `I64` | `FOR_i64(q)` |
| 2 | FLOAT | `F64` | `q × u64`, canonical bits |
| 3 | BOOL | `Bool` | `bitmap(q)` |
| 4 | DICT | `I64`, `Text`, `Json` | `k u32` \| entries \| `width u8` \| `packed(q codes)`; entries are `FOR_i64(k)` (`I64`) or `FOR_u64(k + 1)` offsets then the bytes (`Text`, `Json`) |
| 5 | PLAIN | `Text`, `Json` | `FOR_u64(q + 1)` offsets \| bytes |
| 6 | RLE | `I64`, `Bool` | `r u32` \| `FOR_u64(r)` run ends (exclusive) \| `FOR_i64(r)` (`I64`) or `bitmap(r)` (`Bool`) run values |

**Special cases:**
- **`q = 0`:** the slot uses its type's base encoding (FOR, FLOAT, BOOL, PLAIN) with empty data.
  `FOR_u64(0)` is `base 0 | width 0`, and PLAIN holds the one offset 0.
- **Mixed `slots` (Phase 16; finding M7):** a group's `slots` is the slot count of the definition
  its writer encoded with, at most the run's `schema_columns`. Groups of one run may differ, as
  Phase 15 blocks may today. The read rules are unchanged: a slot at or beyond `slots` reads the
  column's default, and a dropped slot reads NULL.

**Open checks** (replacing `run.rs:1733` for format 2; finding M1):
- `props.entries = Σ entries`;
- `props.distinct_keys = Σ distinct − (number of groups with continues)`;
- `group_count = block_count`;
- the filter's bits at least `distinct_keys`, as today.

**Decode rules.** Every failure is `StorageCorrupted { file, offset, reason }`, and the reason
starts with the rule's name. "Mode" says when a rule runs: **O**pen, **S**tructural (every chunk
read), **F**ull (cache insert; and the **fused** check, which `FusedCheck::finish` completes
after a scan's contiguous slices of the chunk have been read by `decode_range` or `select`; R3-M2),
**V**alue (every value handed out).

| Rule | Mode | Requirement |
| --- | --- | --- |
| G0 | O | format byte 2 for a column-primary row tree; byte 1 refused ("format 1 column run") |
| G1 | S | the chunk's CRC; `len = Σ chunk_len`; chunk 2's length is 0 iff `clean` |
| G2 | O | `group_count = block_count`; `first_seq ≤` the index's `last_key` and `last_key − first_seq + 1 ≥ distinct` (R4-L7); `1 ≤ entries ≤ 2^20` (the format bound; the writer's `max_group_entries` is at most it); `distinct ≤ entries`, `puts ≤ entries`; `clean` set **iff** `distinct = entries = puts`; `clean` excludes `continues` and `continued`; `slots ≤` the run's slots; `first_seq` above the previous group's last sequence, or equal to it iff this group `continues` iff the previous one is `continued`; `min_ts ≤ max_ts`; the open checks above; zone entries well formed (C11's form) |
| G3 | S (sequences read) | non-decreasing; first = `first_seq`, last = the index's `last_key`; `distinct` distinct values |
| G4 | S (timestamps read) | strictly descending within one sequence, and across a continuation; min and max = `min_ts`, `max_ts`; last = the index's `last_ts` |
| G5 | S (kinds read) | popcount = `puts`; `(sequence, ts)` order (C4, C10) |
| G6 | S | encoding byte admissible for the slot's physical type; `q = 0` ⇒ the base encoding |
| G7 | S widths, F the rest | FOR: width ≤ 64 and the data length is `packed_len` (S); base = the minimum, width minimal, padding 0, no overflow (F; C5) |
| G8 | S `k`, F the rest | DICT: `1 ≤ k ≤ q` and lengths in bounds (S); entries strictly ascending, every entry used, code width `width_of(k − 1)` (F); each code `< k` (V) |
| G9 | S | PLAIN and DICT offsets: first 0, last = the byte count; non-decreasing (F, including the fused `finish`; and V per accessed value) |
| G10 | S ends, F values | RLE: `1 ≤ r ≤ q`, last end = `q` (S); ends strictly ascending (S, needed for the search); adjacent run values differ (F) |
| G11 | S | validity: `nulls = 0` ⇒ `q = puts`; `nulls = 1` ⇒ bitmap popcount `q < puts`, padding 0; a NOT NULL column has `nulls = 0` (C8) |
| G12 | V | `I64` integers are values of the column's type (C9); Text is UTF-8; Json is canonical; floats are canonical |
| G16 | V | on a chunk not fully checked, `base + delta` in `get`, `gather`, `decode_range` and `select` uses checked addition (FOR, DICT `I64` entries, RLE values), and an overflow is G7 (finding R2-L4) |
| G13 | F | the slot's zone equals the zone of its put values (tight minimum and maximum, NULL count, Text rounded up as C11); the fused `finish` checks it from its folded minimum, maximum and NULLs |
| G14 | S | every chunk consumed exactly; no trailing bytes |
| G15 | S (debug F) | the directory fields that a skip or bulk read used without decoding (`clean`, `max_ts`, `first_seq`, flags, zones) equal the chunks, and **G3 for a dense group whose sequences chunk the scan did not read** (`seq[i] = first_seq + i`; R3-H2). Release builds check this only when those chunks are decoded (G3–G5, G13); debug builds always do, through `read_chunk_unaccounted` |

**What is trusted.** The fast path reads `clean`, `max_ts`, `first_seq`, the flags and the zones
**without decoding** the chunks they describe. They are trusted under `meta_crc` (decision 5).
A gather-only read trusts what the structural check does not cover, under the chunk's CRC
(the trust boundary above). For a **dense** group the scan and the fetch also trust
`seq[i] = first_seq + i` without reading the sequences chunk (G3 moved to G15; R3-H2).

#### Format generations and old files

| Generation | Phase | Manifest | WAL segment | Record payload | Run file | Index file |
| --- | --- | --- | --- | --- | --- | --- |
| Phase 24b (today) | | v5 | 6 | 5 | header byte 17: 0 or 1 | v2 |
| **A** | 25a | **v6** (`NXMAN\0\0\x06`, format 2's layout) | 6 | 5 | byte 17: 0 or **2**; 1 refused (G0) | v2 |
| **B** | 25b | **v7** | 6 | **6** (catalog tags 1 and 7 invalid) | as A | v2 |

- **No migration** (decision D2). A database of an older generation is refused at open with
  `Unsupported`, the message names the phase that wrote it, and nothing is deleted. This is
  Phase 24b item 2's pattern: the refusal fixtures move one generation, and `MANIFEST_V5`/`V6`
  and payload `FORMAT_5` join the old-format lists.
- **A newer generation** is refused with `Unsupported`. A WAL segment counts as newer only with a
  valid header CRC (Phase 24b's torn-header rule, unchanged).
- **Bump only what changes** (decision 13). Generation A changes the manifest magic and the
  column runs. Generation B changes the manifest magic and the record payload, because the
  catalog changes `CreateProjection` (tag 1) and `DropProjection` (tag 7,
  `crates/rizzdb-log/src/codec.rs:869, 908`) are removed with the manifest's projection key
  (`RepKey::Projection`, `manifest.rs:443`).
- **Leftover files.** A format-1 column run can exist only under a v5 manifest, which is refused
  first; under a v6 manifest it is corruption (G0). After generation B, `FileKind::Segment`
  (`.seg`) is deleted and `parse_file_name` no longer recognizes it, so a leftover `.seg` file is
  neither read nor deleted.

### Algorithms

#### Writing a group

`RunWriter` (format 2) feeds entries in entry order to a `GroupBuilder`. The builder keeps the
group's sequences, timestamps, kinds and, per slot, a typed `Column` of the puts' values.

**The estimate** (finding M7; deterministic, so the goldens pin it):

```text
est = ⌈entries × (width_of(seq_max − seq_min) + width_of(ts_max − ts_min)) / 8⌉ + 18
                                                        // key chunks at their FOR widths
    + (not clean so far ? ⌈entries / 8⌉ + 4 : 0)        // kinds
    + Σ_I64 slots   ⌈q × width_of(max − min) / 8⌉ + 9   // FOR at the running minimum and maximum
    + Σ_F64 slots   8q        + Σ_Bool slots ⌈q / 8⌉
    + Σ_Text/Json   (string bytes + 4q)                 // PLAIN at most
    + Σ_nullable    ⌈puts / 8⌉
```

The real encoding may be smaller (DICT, RLE). The keys are estimated at their FOR widths
(coordinator, finding R2-H3). The first draft's 17 bytes an entry would have closed every deep
group at about 30 000 entries on the keys alone.

**Group sizes it gives** (used by every cost model below):

| Table | Bytes a row (est.) | Shallow group | Deep group | Groups |
| --- | --- | --- | --- | --- |
| `order_lines` (analytics, e-shop) | ≈ 13.6 (keys 2.4, slots 11.2) | 4 096 entries (56 KB) | ≈ 38 500 (byte target) | 10 M deep: ≈ 260; e-shop ≈ 0.6 M shallow: ≈ 150 |
| `sel_col` (`facet-sel`) | ≈ 35.2–35.9 by the estimate (keys 2.6, ints 2.6–3.3, `pad` 26 + 4 = 30 as the estimator counts PLAIN; the encoded `pad` is ≈ 28.4) | ≈ 1 830 (byte target) | ≈ 14 600–14 900 (byte target) | 1 M deep: ≈ 67–69; shallow: ≈ 550 |

`estimate_closes_groups_deterministically` pins these group sizes for `order_lines`'s and
`sel_col`'s schemas, and the goldens follow (R3-L1).

**Closing a group.** `max_group_entries` is a **hard cap**: no group holds more entries (R3-M5).
`LsmConfig` and `RunOptions` require `max_group_entries ≥` the deep `group_entries` (65 536 ≤
2^20 by default; tiny 64 ≤ 128), and an open with a smaller value is refused.
1. Before a new sequence's first entry, the builder closes the group if `entries ≥ group_entries`,
   `est ≥ group_bytes`, or `entries = max_group_entries`. That is an ordinary boundary close.
2. Inside a sequence, it closes only when **the group's entries reach `max_group_entries`**,
   whatever share of them that sequence holds (findings M6, R2-M2). It then sets `continued`,
   opens the next group with `continues`, and goes on with the same sequence.

So a group can exceed `group_entries` only by the entries of its last sequence (R3-L2), and never
exceeds `max_group_entries`. Closing a
group:
1. computes `distinct`, `puts`, `clean`, `min_ts`, `max_ts`, the flags and the zones from the kept
   arrays;
2. encodes the key chunks (FOR) and each slot with `encode_slot`;
3. writes the chunks, each followed by its CRC, then the directory entry and the index entry.

In debug builds `finish` re-decodes every group and asserts the directory.

**The writer's memory bound** is one group, at most `max_group_entries` entries (R3-L2):

`max_group_entries × (17 + 8 × slots) + text and JSON heap` bytes.

- In practice a group closes at `group_entries` or the byte target plus the rest of its last
  sequence: ≤ 5.3 MB at the deep target for eight fixed slots, `order_lines` ≈ 3.1 MB and
  `sel_col` ≈ 1.6 MB.
- The bound itself, at 2^20 entries, is about 85 MB for eight slots. It is reached only when one
  sequence's versions fill groups: more than 65 536 versions of one row above the version horizon
  under a long-held pin.

**Steps** (finding M1). A flush or compaction step consumes at most `MAX_BLOCK_ENTRIES` input
entries, but the step that reaches a new input group decodes that group's keys and needed slots.
The step that closes an output group encodes it. So a step's work is bounded by **one input
group per source plus one output group**: ≤ 65 536 entries each at the deep target, and ≤ 2^20
for a continued sequence. Steps hold no engine lock (the `rizzdb-lsm` crate takes none; ADR-0019
is unaffected). The bound affects maintenance pacing only, and `StepWork` reports the groups.

The flush (`crates/rizzdb-lsm/src/flush.rs`) and the compaction (`compact.rs`) both write through
`RunWriter`, so the memtable flush and the runs share one encoding. The compaction passes the
output level, which selects the shallow or deep targets. A **trivial move** rewrites nothing, so
the moved run keeps its groups (known limit; finding M5).

#### Row cursors over format 2 (finding M1)

`RunCursor` (compaction and GC inputs, `MergeCursor` for `LsmRowScan`'s `RowId`-range and
whole-row reads, debug full scans) walks a format-2 run group by group. It holds **one decoded
group**: the key arrays (17 bytes an entry) and, decoded on first use, the slots its caller asks
for. A compaction asks for every slot, and a row read for its projection. `EntryRef` exposes an
entry's values by index into those columns. The compaction's output builder copies them with
`Column::push_from`, without `Row`s. A row read builds its `Row` from them, as today's lazy block
does.

**Memory per cursor** is one decoded group, as for the writer: ≤ 5.3 MB at the deep target for
eight fixed slots and ≈ 330 KB for a shallow group of `order_lines`. A continued sequence is
bounded as above.

**A compaction holds** one cursor per level-0 input (shallow) and one per deeper level (one run at
a time). With `l0_stop` = 12 that is ≤ 12 shallow groups (≈ 4 MB) and 2 deep ones (≈ 10.6 MB),
**≈ 15 MB of cursors**, plus one output builder of ≤ 5.3 MB: **≈ 20 MB in all** at the defaults
(finding R2-L8). The figure is reported in the run's `StepWork`. **The cursors read without
the cache** (coordinator, after the review of A3–A4, M3): compaction and GC inputs, like
scans, never fill it; a format-2 cursor reads its group from the file, checked whole, and
neither looks it up nor inserts it (note 6). `block_for_scan` is unchanged for entries runs.

The debug full-scan check of `props.entries` (today in `RunCursor`) becomes the open check
`Σ entries = props.entries`, plus G3 at each group.

#### Point reads, `multi_get` and fetches

**A point read** of sequence `s` at `T` in a column run:
1. finds the group through the index (`last_key ≥ s`), as today, and checks `first_seq ≤ s`;
2. binary-searches `s` in the sequences chunk read in place (`PackedU64`, cached), at
   O(log entries) `unpack_one`s. **In a dense group the position is `s − first_seq`** (R4-L5),
   and the sequences chunk is not read. G3 for that group is then checked in release builds
   only when something reads its sequences chunk (a `RunCursor`: compaction, GC, `RowId`-range
   and whole-row reads), and always in debug builds (G15);
3. if `clean` and `max_ts ≤ T`, takes that entry: it is the row's only version in the run, a
   put, visible. **The timestamps and kinds chunks are not read** (finding L2);
4. otherwise, reads the timestamps chunk and takes the first of `s`'s adjacent entries with
   `ts ≤ T`. A non-clean group's kinds chunk decides put or tombstone, and the put index is the
   kinds rank. **Continuation** (finding R2-M3): if `s` is the last sequence of a `continued`
   group and none of its entries there is `≤ T`, the read goes on at the next group's position
   0, whose `first_seq` is `s` (`continues`). It does so for as many groups as are continued.
   A group with a continuation flag is never clean, so step 3 never applies to it;
5. per needed slot, calls `ValueChunk::get(put index)`. A slot at or beyond `slots` reads the
   default, and a dropped slot reads NULL.

Sources are probed newest first, as today (`multi_point_read_projected`); the first source
holding `s` at `≤ T` decides.

**`multi_get` and the bitmap fetch path** (finding M4) sort their ids, as today, and walk each
source's groups in order. In a group touched by `k_g` ids:
- if `k_g < distinct / 16`, each id is found by **galloping** from the previous id's position in
  the in-place sequences (O(log gap) `unpack_one`s);
- otherwise, one linear merge pass decodes the sequences;
- in a **dense** group, an id's position is `s − first_seq`, and the sequences chunk is not read
  (R3-H2). The cost model below keeps the galloping figures as an upper bound;
- an id that is the last sequence of a `continued` group is resolved as in step 4 of the point
  read, into the following groups. The galloping position then resumes in the last group the id
  reached (finding R2-M3).

**Per touched group** (finding R2-H2) the fetch holds the group's needed chunk `Arc`s while it
serves that group's ids, and drops them before the next group. It reads each chunk once. On a
clean group with `max_ts ≤ T` that is the sequences and the needed slots, so at most **3
chunks** for `facet-sel`'s `id, f` lookup (2 in a dense group). `fetch_reads_at_most_three_chunks_per_touched_group` counts
`chunks_read` per touched group, on settled and on shallow layouts.

Each needed slot is then read with `ValueChunk::gather`. Values decoded = ids found × needed
slots (exit 2's counter test).

#### The scan

The scan has today's sources (`colscan.rs:126–158`): each memtable (active and frozen), each
level-0 run, and one per deeper level (its disjoint runs in order). A **format-2 run source** is
either:
- **at a group boundary:** its head is the next group's `first_seq`, read from the directory,
  with nothing read from the file; or
- **in a group:** its head is the sequence at its position. That sequence is taken from the
  loaded sequences chunk, or computed for a dense group.

**Dense clean groups** (finding R3-H2). A group is *dense* if it is clean and
`last_seq − first_seq + 1 = entries`. Then `seq[i] = first_seq + i`: one put per sequence, no gaps.
- **Not read:** for a dense group the scan (and the fetch) **does not read the sequences chunk**.
  Positions, the slice bounds `q`, `examined_through` and the row ids are computed from
  `first_seq`, and no row-ids flag is needed.
- **Trust:** G3 for a dense group moves to G15. It is checked in debug builds, and in release
  builds whenever something else reads the chunk (a point read or a cursor). It is listed under
  "What is trusted".
- **Who is dense:** an insert-only table whose `RowId`s were not consumed by aborted inserts:
  `eshop-analytics`, `sel_col`, and most of the e-shop's `order_lines`.
- **Who is not:** a clean group with gaps (deleted rows compacted away) reads its sequences
  (test `non_dense_clean_group_reads_its_sequences`).

A memtable source's head is its cursor's sequence. An entries-format run source's head is its
current entry, as today. Memtable and entries-format sources **always use the per-entry merge**
(step 5): they have no directory, and in a row-primary table they hold full rows (finding M2).

Each call of `next_chunk(max)` repeats these steps until `max` units are examined or every
source is exhausted:

1. Let `s` be the smallest head and `S` the source holding it. Go to step 5 if:
   - several sources hold `s`;
   - `S` is not a format-2 run;
   - `s` is a **continued** sequence of `S`: the last sequence of a `continued` group, or the
     first of a `continues` group (finding R2-M1).
2. Let `b` be the smallest head among the **other** sources (`∞` if there are none). Every entry
   another source has not consumed has a sequence `≥` its head, so `≥ b`. Every entry it has
   consumed has a sequence `< s`, because the merge consumes sequences in order. Hence **no other
   source holds a version of any sequence `x` with `s ≤ x < b`.**
3. If `S` is at a group boundary, its next group `g` has `last_seq < b`, and `g` has neither
   continuation flag, the whole group is isolated:
   - **Zone skip.** The filter is a constant for `g` (a dropped slot, or a slot at or beyond
     `g.slots` that reads its default) or `g`'s zone excludes it, and the constant or the zone
     says no put matches. Then `g` is skipped: no chunk is read, `groups_skipped += 1`,
     `rows_skipped += g.distinct`, `examined_through = g.last_seq`, and **one unit** is examined.
     *Correct:* the rows in `g` have no version elsewhere, and none of `g`'s puts passes the
     filter, so whatever version is visible at `T`, the row is filtered out or hidden.
   - Otherwise, load `g` (`groups_loaded += 1`; its sequences chunk is read unless `g` is
     dense) and continue with step 4.

   **A boundary group that is not isolated** (its `last_seq ≥ b`, or a continuation flag) is
   also loaded, and goes to step 4, which bounds its slice at `b`. When step 1 sends its first
   sequence to step 5, the group is loaded there (finding R3-L3).
4. `S` is in a group `g` at position `p` (`seq[p] = s`). Let `q` be the first position with
   `seq[q] ≥ b`: for a dense group `q = min(entries, b − first_seq)`, otherwise a binary search in
   the loaded sequences. It is bounded by `p + (max − examined)` sequences. If `g.continued`, `q` is also at most the start of `g`'s last
   sequence, which step 5 resolves across the boundary. The slice `[p, q)` is isolated (step 2).
   Then:
   - **Excluded slice** (finding L1). If `g`'s zone or constant excludes the filter, the slice
     emits nothing, and no further chunk of `g` is read. Its **sequences**, the distinct values
     in `seq[p..q)`, count to `rows_skipped` and as units (finding R2-L6).
   - **Bulk.** If `g.clean` and `g.max_ts ≤ T`, every entry in `[p, q)` is its row's only version,
     a put, visible at `T`. The slice is emitted by late materialization; `rows_bulk += q − p`.
   - **Local.** Otherwise, the timestamps and kinds chunks are read. For each sequence in
     `[p, q)`, its newest entry with `ts ≤ T` decides: a put is visible, and a tombstone or no
     such entry hides it. The visible puts form the candidates; `rows_local += distinct
     sequences in [p, q)`.
   - `S` advances to `q`. At the group's end, `S` moves to its next boundary.
5. **Merge.** At `s`, the sources holding `s` are merged as in Phase 15: the newest entry with
   `ts ≤ T` across them decides, and every source advances past `s`. A format-2 source at a
   boundary whose group starts at `s` loads it first. A continued sequence is read across its
   groups. The winner is recorded as `(source, group, put index)` (finding R2-M6). At the end of
   the chunk, each output slot gathers its recorded puts with `ValueChunk::gather`, one call per
   `(source, group)`, into the output's typed columns. **A (source, group)'s recorded winners are
   also flushed (gathered) when the source leaves that group**, so its chunk `Arc`s can be
   released at once (finding R3-M3). **No slot is decoded whole for the merge.** Winners from a
   memtable (`mem_values`) or an entries block are pushed by value. `rows_merged += 1` per
   sequence, and `values_boxed` stays 0 for format-2 cells.

**Scan memory** (findings R2-M6, R3-M3). Per source, a scan holds at most **one group's needed
chunks**. Their bytes are at most `group_bytes` (the estimate's target) plus the encoded bytes of
the group's last sequence, which may run past the target up to `max_group_entries`. The scan also
holds the source's `FusedCheck`s and its unflushed winners (positions only).

Beyond the sources, the scan holds one output chunk: `max` rows × (8 × output slots + 16 for the
row id), plus the heap of its Text and JSON values. The bound is therefore:

`Σ_sources (group_bytes_deep + last-sequence overflow) + output heap`.

That is ≈ 10.5 MB plus the output at the defaults with 21 sources, often shared with the cache.
`scan_memory_is_bounded` checks it with the counting allocator in three cases:
- 21 sources of deep groups;
- a group whose last sequence runs far past the target, with a lowered `max_group_entries`;
- tiny groups (16 entries), where per-group overhead dominates.

#### Late materialization of a slice

The terms (finding M9):
- `n`, the **candidates**: the slice's sequences for a bulk slice, and its visible puts for a
  local slice;
- `R`, the **put range**: the contiguous put indices the slice covers. For a bulk slice
  `R = n`; for a local slice `R ≥ n`;
- `k`, the **kept** rows.

With a pushed-down filter on slot `f`:
1. If `n ≥ R / 8`, `select` runs over the put range (`F = R` values decoded, fused-checked for a
   whole chunk) and is intersected with the candidates. Otherwise the candidates' `f` values are
   gathered and tested (`F = n`).
2. Each other output slot: if `k ≥ R / 8`, `decode_range` over the put range (`R` values) and
   gather; otherwise `gather` at the `k` kept rows (`k` values). (Coordinator, review of A7:
   the draft's `k ≥ n / 8` decoded `R ≫ n` values for a local slice of many versions a row,
   such as a hot row of 1 000 versions. For a bulk slice `R = n`, so nothing changes there.)
3. If `f` is also an output slot, its kept values come from step 1's decoded values (not counted
   again). If step 1 gathered, they come from that gather.
4. Row ids are the sequences at the kept positions (not value slots).

Without a filter: `k = n`, so an output slot is decoded over `R` if `n ≥ R / 8` (always for a
bulk slice) and gathered at the `n` candidates otherwise (review of A7).

Batches are cut at `stream_batch_rows` (8 192), so a large group yields several batches. The
filter is applied exactly once per row; the executor's residual does not repeat the pushed-down
conjunct (unchanged plan).

#### Checks on the scan's chunks (finding H4)

A scan reads chunks through `chunk_for_scan`. A cached chunk is already fully checked. A chunk
read from the file is structurally checked, and stays so: chunks are immutable (finding R2-L3).
- **Every value handed out is checked** by `decode_range`, `select`, `gather` and `get`: G8 codes,
  G9 offsets, G12 and G16's checked addition. That includes a partial `decode_range` or `select`
  of one slice (finding R2-H1).
- **The fused check spans slices** (finding R2-H1). At `work_batch` = 1 024 a slice is at most
  1 024 sequences, so a whole chunk is never decoded in one call, and the first draft's fused
  check would never have run.
  - **Per slice.** The scan keeps one `FusedCheck` per (source, group, decoded slot) and passes it
    to `decode_range` and `select`. They fold the slice into it **inside their decode loops**, from
    the raw encoded values (R3-M1): FOR deltas, DICT codes (`select` too), RLE run values, PLAIN
    offsets and NULLs. That works across `next_chunk` calls, because the source keeps its group
    between calls.
  - **At the end of the chunk.** When the slice that ends the chunk is folded, `finish` verifies:
    - G7: base and width, and the padding;
    - G8: every dictionary entry used, entries sorted;
    - G9: offsets to the byte count;
    - G10: adjacent runs differ, including across slices through the last run's index (R4-M4);
    - G13: the zone equals the folded minimum, maximum and NULLs (R3-M2). This covers FOR,
      FLOAT, BOOL, DICT and RLE. PLAIN Text and Json are exempt and left to the Full check
      (R4-M4).

    `values_checked_fused` then counts the chunk's values (puts) (R4-L3).
  - **Cached chunks.** A chunk peeked from the cache is already `Full`. It needs no fused check,
    and its values (puts) count in `values_checked_cached` when the scan decodes them contiguously to the
    end (R3-M2). Exit 3 gates the sum of the two counters.
  - **A dropped stream.** A scan dropped before a chunk's last slice counts each live check as
    abandoned (`fused_abandoned`), in its `Drop`.
  - A slice that skips slots (a `gather`, an excluded slice, or a local selection that leaves
    puts out) abandons that chunk's check (`fused_abandoned += 1`), and the chunk stays
    structurally checked.
  - A bulk scan without a filter decodes every slot of every needed chunk in order, so Q1–Q3's
    decoded chunks all complete their checks (exit 3's `values_checked_fused` gate).
- **The test `scan_fuses_the_check_across_slices`** (R3-M2) runs at the default `work_batch`, on a
  chunk spanning at least two `next_chunk` calls. It checks four cases:
  - a non-minimal FOR base under a valid CRC: the earlier slices return `Ok`, and the call that
    reads the chunk's last slice fails with G7;
  - a DICT chunk with an unused entry fails G8;
  - a planted error in the **filter** column, read through `select`, fails;
  - a chunk that is gathered rather than decoded ends with `fused_abandoned = 1` and no error.

  `fused_check_folds_contiguous_slices` covers `select` slices, mixed `select` and `decode_range`
  slices, DICT, and NULLs (R3-M1).

So a scan never returns an unchecked value. It trusts the canonical form of values it never
touched, under the chunk's CRC, until a full decode or a cache insert.

#### Equivalence argument (README invariant 1)

For every sequence `x`, the new scan emits `x` with the values of the newest entry `≤ T` across
all sources, if that entry is a put that passes the filter, and does not emit it otherwise. This
is the Phase 15 merge's result:
- Step 2 shows that in steps 3–4 only `S` holds versions of `x`, so the newest entry `≤ T` across
  all sources is the newest in `S`'s group. A continued sequence is excluded from the slices, so
  "the group" holds all of `S`'s entries of `x`.
- Bulk uses `clean ∧ max_ts ≤ T` to know that this entry is the only one and is visible. Local
  resolution computes it. The skip and the excluded slice use the zone to know that it fails the
  filter.
- Step 5 is the old merge.

The amended `ChunkedRead` contract asks for the concatenated rows and a valid overlay point. The
first holds by the above. The second holds because `examined_through` is the last sequence of the
last unit, and every later unit starts above it. The property test of exit 2 checks both against
`merge_all`.

#### Typed grouping (executor)

For each batch, `fold` computes the group column's `min` and `max` (typed):
- if `max − min < 65 536`, each row maps to a local slot `key − min` in a reused array;
- otherwise keys are hashed with the existing `FxHasher`.

Local slots map to global groups through `GroupIndex::I64`, NULL keys to one NULL slot. Typed
`i128` sums (`accumulate`, unchanged) and typed MIN and MAX run over the group ids. At `finish`,
typed keys become `Value`s once per group. Q1 has no group column.

#### The runtime orphan scan (finding H1)

**At recovery** (`recovery::finish`, step 6.4): when `wrote_manifest` is false, no newer manifest
exists and `orphans_kept` is non-empty, the names are reported as today and handed to
`defer_orphans`. The set is **frozen**. It is the set of id-named files below the chosen
manifest's bound that no manifest of this process has referenced, and no in-memory owner holds
them, because recovery loaded only the chosen manifest's files.

**The hook** (findings R2-M4, R3-M4) is in `Checkpointer::install`. It runs after
`write_manifest` returns `Ok` and before `install` returns. It covers engine checkpoints and the LSM installs: flushes and
compactions reach `install` through `install_edit` (`crates/rizzdb-txn/src/lsm.rs:2144`,
`m.install(next)`). It does not cover `extend_lease`, a manifest copy written on allocation and
recovery paths, which calls `write_manifest` directly. On the first successful install:
1. a **failed install keeps the set**: the hook does not run. A successful install lifts any
   suspension of deletions first, as today, so the scan always runs at the first success.
   **A checkpoint with nothing else to install** (the no-op rule) installs a copy of the current
   manifest while frozen names wait (`Checkpointer::install_for_deferred`; review of A1–A2,
   M2), so a quiet reopen's orphans go at the process's first checkpoint;
2. for each frozen name: delete it only if it is still absent from the current manifest's files,
   not `stranded`, still id-named, and its id is below `min(current.next_file_id, first_id,
   chosen_next_file_id)`. Names that fail a check are dropped from the set without deletion.
   (A stranded id was allocated by this checkpointer, so it is at or above `first_id` and the
   bound excludes it already; the check stays as defense in depth.);
3. `sync_dir`; clear the set; add the count to `runtime_orphans_deleted`;
4. **the scan is attempted once** (review of A1–A2, M1): a failed remove drops the names from
   it on, and a failed `sync_dir` leaves the removed ones uncounted; the next recovery reports
   whatever is still on disk again. It does **not** suspend the general deletions: the frozen
   names belong to no manifest a restart could choose, so the cleanup's guarantees do not rest
   on them (a persistently unremovable name would otherwise stop every cleanup for good).
   **The hook's errors are swallowed** (R3-M4): the manifest is installed, so `install` (and
   `install_edit`) return `Ok` and the version is swapped. Tests
   `deferred_scan_drops_names_after_a_failed_remove` (`install`) and
   `an_unremovable_frozen_orphan_does_not_stop_cleanup` (`install_edit`, then cleanup under
   the persistent fault) assert it.

**Why not rescan** (the defect of the first draft). This process's compactions retire runs of the
chosen manifest. The next manifest does not reference them, but live readers' roots still hold
them until their retire callbacks run. A fresh `orphans()` at the install would list them, with
ids below `chosen_next_file_id`, and delete them under the readers. That breaks README invariant
6, ADR-0015's readable old roots and ADR-0018 amendment 2. The frozen set cannot contain them:
they were referenced by the chosen manifest, so recovery did not report them. LevelDB's
obsolete-file removal likewise spares `pending_outputs_` and every file of every live version.

A crash during the deletions leaves a subset of the frozen names on disk. The next recovery
reports them again: it deletes them if it writes a manifest, and otherwise defers them again.
Crash points: before the first remove, between removes, before `sync_dir`.

#### Phase 25b: what goes, in order

1. **B1, query layer:** the planner's `Scan::Column`, `column_scan` and `AccessPath::Column`; the
   projection fetch source in `bitmap_fraction` (`plan.rs:383–405`); `Reader::projections_of`,
   `projection_covers`, `scan_projection_columns` and `try_scan_projection_columns`; the explain
   lines. Query tests that forced `AccessPath::Column` on a projection force `TableColumns` on a
   column-primary table instead.
2. **B2, engine:** DDL, the catalog's projection map, `ProjectionDef`/`ProjectionId` (core), the
   projection writer, its task, generation swaps, persistence (kind 5 projection entries,
   `loaded.rs`'s segments, checkpoint capture), recovery, stats and accessors. The handover and
   the synchronous framework stay for indexes.
3. **B3, `rizzdb-column`:** `Segment` becomes `MemSchema` in `DeltaRoot`, `DeltaWriter` and the
   LSM (`crates/rizzdb-txn/src/lsm.rs:973–990`). Deleted: `file.rs` and its tests,
   `generation.rs`, `merge.rs`, the segment's blocks, encoders and zone maps, and `view.rs`'s scan
   and fetch over segment rows. The delta log's tests and loom models stay.
4. **B4, formats:** generation B; the `CatalogChange` variants, `RepKey::Projection` and
   `FileKind::Segment`; the refusal fixtures.
5. **B5, tests, bench and README:** exit 12's rewiring.
   - The bench's `latency` loses `items_p`, so its default mode is index only. `facet-sel` keeps
     `sel_proj` as a row table without the projection (decision 15).
   - `ltm`, `memory`, the P0 experiments `v1`–`v3` and the crash loop lose their projection
     parts and keep their index parts.
   - The saturation test is replaced; the check-disallowed rule is added; the README and P1
     criterion 3's restatement land (exit 10).

### Concurrency

- **Scans** hold their root `Arc` for their life (unchanged), and chunks are immutable `Arc`s. A
  scan never inserts into the cache; each peek takes one shard lock (the shards stay untimed
  leaves outside ADR-0019). No lock is held across `next_chunk` calls. The commit section never
  reads runs.
- **Point reads, fetches and cursors** insert chunks under one shard lock each, as blocks today.
  A chunk inserted twice by two readers is a benign race: the charge is reconciled as today.
- **Writers** (flush, compaction, spill) build groups privately and install runs through the
  manifest switch, as today. Group sizes change no publication point.
- **The runtime orphan scan** runs under the manifest mutex inside `install`. It deletes only
  frozen names that pass the re-check. A run retired at runtime is never in the set (H1 above),
  so a reader's root can never lose a file.
- **No new loom model.** The scan, the encodings, the cursors and the group builder are
  single-threaded over immutable data. Phase 25b deletes `projection_loom.rs` and
  `loom_read_guard/projection.rs`. The `rizzdb-column` delta-log loom models stay, so the loom
  command keeps its three crates.

### Measurement

- **Suite `columns`** (`scripts/bench/gce-startup.sh`, item A0), the same in pre and post:

  | Command | Output | Purpose |
  | --- | --- | --- |
  | `lsm-reads --rows 1000000 --ops 20000` (Reference, Lsm, Column) | `lsm-reads.txt` | exit 8; the ids-only kind (exit 6); column-primary kinds |
  | `latency --seconds 60 --storage lsm --representations index` | `latency-lsm.txt` | exit 8 (decision 8) |
  | `eshop --dir /mnt/nvme/eshop` | `eshop-nvme.txt` | exit 4, closed loop |
  | `eshop --rate 180 --seconds 120 --analytics-rate 5` | `eshop-paced-nvme.txt` | exit 4, paced |
  | `facet-sel --rows 1000000 --iterations 5` | `facet-sel.txt` | exits 5 and 6 |
  | `latency --seconds 600 --storage lsm --commit-rate 100` | `wa-lsm-100.txt` | exit 13 (reported in both phases) |
  | `eshop-analytics --lines 10000000 --csv …`, then `duckdb_side` | `eshop-analytics.txt`, `duckdb.txt` | exit 3 |

  **Suite `analytics-50m`:** `suite_analytics` with `RIZZDB_LINES=50000000`, set inside the suite,
  because the gateway passes no environment (decision log row 26).
- **Runs:**
  - `p25-pre-1..3` at item A0's commit, before any engine change;
  - `p25-post-1..3` at item A10's commit, then `p25-analytics-50m-1` at the same commit;
  - Phase 25b: `p25b-post-1..3` at item B5's commit, against `p25-post-1..3` (decision 15).

  A paced run with fewer than 2 000 facet or history samples is repeated with a longer
  `--seconds`.
- **Kernel:** recorded per run. If a post run's kernel differs from its pre runs', one control
  run of the pre commit is made before the gates are read (decision log row 16).
- **DuckDB** stays v1.1.3 (`DUCKDB_VERSION`), loaded from the same CSV in the same run.
- **Results** go to `docs/archive/experiments/phase-25-results.md` (Phase 25a) and
  `phase-25b-results.md` (Phase 25b), with Phase 24b's post medians alongside for context.

#### Cost model of the analytics queries

**The data** is 10 M lines, 8 columns, after `lsm_compact_all`.
- **Layout.** `lsm_compact_all` rewrites every run once (`crates/rizzdb-txn/src/lsm.rs:2311–2315`).
  So exit 3 reads **deep groups**: by the estimate (["Writing a group"](#writing-a-group)), about
  260 of ≈ 38 500 lines (finding R2-H3). The histogram confirms it. (A table that only flushes and
  trivially moves, like the e-shop's, keeps shallow groups.)
- **FOR widths per group:** `category` 9 bits, `amount` 18, `day` 9, sequences 16, timestamps
  about 3.
- **Work.** `work_batch` = 1 024 gives ≈ 9 800 `next_chunk` calls under the read guard, each
  about 1.5 µs of fixed work (heads, slice bounds, the chunk's batch).
- **Stream: move-through and bulk append, both mandatory in A6b** (R3-H1, R4-H1).
  - **Today.** `BatchStream::pull` copies each chunk row by row (`push_from` per column, plus
    `merge_own` and `written` per row; `crates/rizzdb-txn/src/batch_stream.rs:189–203`). The
    reviewer's replica measured 10–21 ns a row.
  - **Move-through.** If `current` is empty, the chunk has no own write in its id range, and the
    chunk holds at least `stream_batch_rows / 8` rows (1 024 at the defaults), the chunk's
    `Batch` is handed over as the next batch without copying, split only if it exceeds
    `stream_batch_rows`. The size condition is mine: it keeps chunks with few kept rows from
    becoming thousands of tiny batches.
  - **Bulk append.** Otherwise, and still with no own write in range, `pull` appends the chunk
    column by column with `Column::append` (data and validity by `extend_from_slice`, row ids
    included) up to `stream_batch_rows`, at ≈ 1.2 ns a value (A0's replica).
  - **Per-row path.** A chunk with an own write in range keeps today's path.
  - Neither of the first two is a lever, and neither is on the cut list.
  - **Which case Q1–Q3 hit.** Q1 and Q2 return every row, so their chunks carry `work_batch` =
    1 024 rows and **move through**: no copy, but ≈ 9 800 batches of 1 024 rows reach the
    executor. Q3 keeps ≈ 19 rows a chunk, so its chunks are **bulk-appended** into 8 192-row
    batches (≈ 24 batches).
  - **The copy case for Q1 and Q2** (if a chunk does not move through) costs ≈ 1.2 ns a value:
    Q2 copies 2 slots plus the row ids, 3 × 10 M values ≈ **36 ms**; Q1 copies 2 × 10 M ≈
    **24 ms**. In exchange the executor sees ≈ 1 220 batches instead of ≈ 9 800. Both cases are
    in the tables below.
- **Executor.** A9's per-batch typed kernel (A0 escalation, coordinator): about 1.5 ns a row with
  grouping (the replica's 1.0–1.3 ns plus ≈ 0.2 ns for the no-NULL and no-filter checks) and
  about 0.6 ns without (0.3–0.5 ns plus the checks). Today's fold measured 5.3–6.2 ns without
  grouping (note 1). Per batch: about 1.5 µs with grouping, about 0.5 µs without (Q1 measured
  0.24–0.43 µs).
- **Constants** (R3-H1, R4-M3). A0's local measurements updated the tables below (note 1): the
  executor per row (with A9's kernel), the bulk append at 1.2 ns a value, and the per-call cost
  kept at 1.5 µs (not resolvable on today's code; ≈ 0.31 µs measured at `work_batch` 64).
- **Checks.** Warm means the OS page cache: scans do not fill the block cache (decision 5). Every
  chunk read is structurally checked, and contiguous slices complete the fused check.

**Dense groups are baseline** (coordinator, R4-H2; A5 and A6a). The analytics groups are dense
(an insert-only load), so the sequences chunk is neither read, nor CRC'd, nor unpacked.
Positions, slice bounds, `examined_through` and row ids are computed from `first_seq`, the row
ids at ≈ 0.3 ns each.

**The one lever** (R4-H2, R4-L8) is word-wise unpacking, 8 values per step, at ≈ 0.4 ns a value
instead of 1. A10 applies it above 2.6 × on its protocol and escalates above 2.8 × after it.

**Q2** (`SUM(amount) GROUP BY category`; `category` 9 bits and `amount` 18 bits, ≈ 34 MB read):

| Step | Baseline (dense, move-through) | With word-wise unpacking |
| --- | --- | --- |
| `pread` from the page cache | 5 ms | 5 ms |
| CRC32C | 4.5 ms | 4.5 ms |
| unpacking 2 × 10 M values (1 ns; 0.4 ns word-wise) | 20 ms | 8 ms |
| fused checks, 2 × 10 M at ≈ 0.5 ns | 10 ms | 10 ms |
| validity fill (memset) and the chunk's batch | 5 ms | 5 ms |
| row ids computed (dense), 10 M at ≈ 0.3 ns | 3 ms | 3 ms |
| executor per row: A9's per-batch typed kernel (≈ 1.5 ns) | 15 ms | 15 ms |
| executor per batch: ≈ 9 800 batches at ≈ 1.5 µs | 15 ms | 15 ms |
| per-group work: 260 groups × 2 chunks | 1 ms | 1 ms |
| ≈ 9 800 `next_chunk` calls at ≈ 1.5 µs | 15 ms | 15 ms |
| stream: move-through, ≈ 9 800 batch moves | 0.5 ms | 0.5 ms |
| **Total** | **94 ms, 2.6 ×** | **82 ms, 2.3 ×** |

- **The copy case** changes two rows: the stream becomes 36 ms (the bulk append at 1.2 ns a value,
  R4-H1, note 1), and the executor per batch becomes ≈ 1 220 × 1.5 µs ≈ 2 ms. That gives
  **116.5 ms (3.2 ×)** and **104.5 ms (2.9 ×)**: the move-through is what keeps Q2 under the gate.
- **Sensitivity** (note 1): the kernel's noisy runs (≈ 2.0 ns a row) add 5 ms (99 and 87 ms, 2.75 ×
  and 2.4 ×); a `next_chunk` at today's 0.31 µs would save 12 ms.
- The gate is 3 × DuckDB's 36 ms (108 ms).
- Today's per-row copy (10–21 ns a row) would add 100–210 ms.

**Q3** (`day ≥ from_day`, 7 of 365 days, `f ≈ 0.019`; the bulk-append case):

| Step | Baseline (dense) | With word-wise unpacking |
| --- | --- | --- |
| decode and fused-check `day`, 10 M (1 + 0.5 ns; 0.4 + 0.5 ns) | 15 ms | 9 ms |
| compare | 5 ms | 5 ms |
| read, CRC and structurally check `category` and `amount` (≈ 34 MB) | 9 ms | 9 ms |
| gather 2 × 190 000 values; row ids computed | 1.5 ms | 1.5 ms |
| group 190 000 rows | 1 ms | 1 ms |
| ≈ 9 800 `next_chunk` calls | 15 ms | 15 ms |
| stream: bulk append of 3 × 190 000 values at 1.2 ns and ≈ 24 executor batches | 0.7 ms | 0.7 ms |
| selection vectors, per-group work (260 groups × 3 chunks) | 3 ms | 3 ms |
| **Total** | **50 ms, 1.6 ×** | **44 ms, 1.4 ×** (DuckDB 32 ms; 50.2 and 44.2 ms with the measured bulk append) |

`day` is random per line, so zones skip nothing. The previous draft's Q3 column was mis-summed
(its rows totalled 61 ms, not the stated 55; R4-M1). It also read the sequences, which dense
groups no longer do.

**Q1** (`SUM(amount)`; `amount` 18 bits, ≈ 22.5 MB read; the move-through case):

| Step | Baseline (dense, move-through) | With word-wise unpacking |
| --- | --- | --- |
| `pread` | 3.5 ms | 3.5 ms |
| CRC32C | 3 ms | 3 ms |
| unpacking 10 M values | 10 ms | 4 ms |
| fused checks | 5 ms | 5 ms |
| validity fill and the chunk's batch | 3 ms | 3 ms |
| row ids computed (dense) | 3 ms | 3 ms |
| executor per row: A9's kernel, one group, counted by batch length (≈ 0.6 ns) | 6 ms | 6 ms |
| executor per batch: ≈ 9 800 at ≈ 0.5 µs | 5 ms | 5 ms |
| per-group work | 0.5 ms | 0.5 ms |
| ≈ 9 800 `next_chunk` calls | 15 ms | 15 ms |
| stream: move-through | 0.5 ms | 0.5 ms |
| **Total** | **54.5 ms, 5.5 ×** | **48.5 ms, 4.9 ×** (DuckDB 10 ms) |

The copy case changes two rows: the stream becomes 24 ms (1.2 ns a value), and the executor per
batch becomes ≈ 1 220 × 0.5 µs ≈ 0.6 ms. That gives **73.6 ms** and **67.6 ms**. Q1 is reported,
not gated. Without A9's kernel (today's fold, 5.3–6.2 ns a row) Q1 would be ≈ 100–110 ms.

**What the model assumes:** no merge (exit 3's deterministic lines check it); scalar unpacking at
about 1 ns a value (0.4 ns word-wise); a fused check at about 0.5 ns a value. If Q2 misses, the
counters say where: values decoded, `values_checked_fused`, `crc_bytes`, groups and
`chunks_read`.

#### Cost model of the e-shop analytics thread

**The layout.** The e-shop's `order_lines` holds the load's lines (the initial orders,
`eshop.rs:622`; about 0.6 M) plus the checkouts' lines. It is insert-only, and new `RowId`s are
always the highest. So flushes and trivial moves keep **shallow groups** (about 150 groups of
4 096 lines; R2-H3). The levels hold disjoint ranges, and the memtable's lines lie above all of
them. Every run group is isolated and clean. Only the memtable's lines are merged: paced, about
54 lines/s since the last flush, a few thousand.

**`(rows_bulk + rows_skipped) / rows_examined` ≈ 0.99 (gate 0.9),** from the analytics queries'
per-query captures. The counters count sequences before the filter, so the query's
`day ≥ today − 6` does not lower the ratio (finding H3).

**Latency.**
- Pre's p50 of ≈ 118 ms is about 195 ns a line.
- In post, the initial orders span 30 days, so `f ≈ 7 / 30 ≈ 0.23 ≥ 1/8`. Every slot is decoded
  in full: `day`, `category`, `amount` and sequences at ≈ 1.5 ns each plus grouping, ≈ 4.5 ms.
  Then about 150 groups × 10 µs (1.5 ms), about 600 `next_chunk` calls (1 ms), and the memtable's
  few thousand lines at ≈ 1 µs each (≈ 5 ms).
- **≈ 12 ms alone, 10–20 ms under the paced run's contention: 0.08–0.17 × (gate 0.3 ×).** At 5
  queries/s the thread is idle about 90–95 % of the time in post and about 40 % in pre.

#### Cost model of `facet-sel` on the column-primary table

**The layout** (findings R2-H2, R2-H3). `sel_col` has 1 M rows: `id`, `sel`, `half`, `f` and
`r` (`Int64`) and `pad` (Text, `"row {id:>9} of the sweep"`, 26 bytes, distinct per row,
`crates/rizzdb-bench/src/experiments.rs:3343`).
- **Size.** The estimator counts a row at ≈ 35.2–35.9 bytes, of which `pad` is 30 (26 bytes plus
  4 per value for PLAIN at most); encoded, `pad` is ≈ 28.4 (R3-L1). Item A0's `lsm_compact_all`
  gives ≈ 67–69 deep groups of ≈ 14 600–14 900 rows (without it, ≈ 550 shallow groups of
  ≈ 1 830).
- **Dense.** The load inserts consecutive `RowId`s, so every group is dense: positions are
  computed and the sequences chunk is not read (R3-H2). The figures below keep the galloping
  costs as an upper bound.
- **What a lookup reads.** `SELECT id, f WHERE cond` reads the sequences, `id` and `f` chunks,
  ≈ 4.1 MB in all; `pad` is never read.
- **Pre:** the cache holds about 2 160 of the table's 5 445 decoded blocks, so from 1 % every
  bitmap pass misses all of them (row 20).
- **Post:** the lookup's chunks fit the 128 MiB cache after the untimed pass.

**Per id** (finding M4):
- one memtable `RowSet` probe (≈ 5 ns);
- a galloping search in the group's in-place sequences: ≈ 3 ns a probe × log2 of the gap;
- the table is static after its load, so its groups are clean with `max_ts ≤ T`, and no
  timestamps or kinds are read;
- `gather` of `id` and `f`, ≈ 5 ns each.

**Per touched group,** about 1 µs: up to three chunk `Arc`s (two if dense) and the setup. Per
query, about 7 µs.

| Point | ids per group | Post | Against pre | Against the projection (pre) |
| --- | --- | --- | --- | --- |
| 0.1 % (1 000 ids) | ≈ 15 (gap ≈ 1 000: 10 probes) | ≈ 0.09–0.12 ms | ≈ 0.08–0.12 × of 1.06 ms (gate 0.5 ×) | 96 µs: **0.9–1.3 ×** |
| 1 % | ≈ 150 (gap ≈ 100) | ≈ 0.45–0.6 ms | ≈ 0.002 × of 316 ms | 0.835 ms: **0.55–0.75 ×** |
| 3 % | ≈ 450 (gap ≈ 33) | ≈ 1.1–1.4 ms | ≈ 0.003 × | 1.91 ms: **0.6–0.75 ×** |
| 50 % | ≈ 7 350 (linear pass) | ≈ 9–12 ms | ≈ 0.01 × of 940 ms | |

The "against pre" column is against `p24b-pre`'s uncompacted figures, as context. The gates read
`p25-pre` (R3-L8).

**D4 precondition (≤ 3 ×): expected met** at 0.55–1.3 ×. These are the figures used everywhere
(R2-L1). The tightest point is 0.1 %, where per-group work is about half of the total. With the
shallow layout it would be ≈ 0.6 ms, ≈ 6 × the projection: this is why A0 compacts, and why A10
measures the 0.1 % ratio locally before `p25-post-1`.

**Table-columns lookup.** It decodes and fuse-checks `sel` (3 bits) for 1 M rows (≈ 2 ms), with
≈ 980 `next_chunk` calls (≈ 1.5 ms). It then gathers `id` and `f` at the kept rows, or decodes
them in full from 1/8 on (≈ 3 ms at 50 %). It builds the output with A6b's bulk append (R3-H1):
the chunks' batches are appended column by column, 3 × 500 000 values at ≈ 0.5 ns, ≈ 1 ms at
50 %. Total **≈ 3–8 ms: ≤ 0.1 × pre (gate 0.5 ×)**. Against the `sel_proj` projection scan (Phase 24: about
48–86 ms at 50 %) that is ≈ 0.1–0.2 ×, reported per point (R2-M7).

#### Budget

At row 25's ≈ $0.06 per gateway run (`c3-standard-4-lssd` Spot at $0.08–0.09 an hour, for runs
of up to about 45 minutes):

| Runs | Duration each | Estimate |
| --- | --- | --- |
| `p25-pre-1..3`, `p25-post-1..3` (suite `columns`) | ≈ 44 min (lsm-reads ≈ 4, latency 1, e-shop 2 × 2.6, facet-sel 6.5, WA 11, analytics with DuckDB ≈ 17) | 6 × ≈ $0.065 ≈ $0.39 |
| `p25-analytics-50m-1` | ≈ 85 min (load ≈ 75) | ≈ $0.12 |
| Phase 25a contingency: one control run, one repeat, and decision 9's fraction re-set re-run (finding L6) | ≈ 44 min | ≈ $0.20 |
| `p25b-post-1..3` (pre = `p25-post`, decision 15) | ≈ 44 min | ≈ $0.20 |
| Phase 25b: one control run, budgeted outright (finding M11) | ≈ 44 min | ≈ $0.07 |
| **Total** | | **≈ $1.0; cap $2.0** |

That is well under the delegation's $5 at once. A run beyond the cap is stopped and asked about.
Spend is reported from the billing console at each close (row 25), not from this estimate.

### References

Read for this draft:
- **DuckDB** (`refs/duckdb`, at `b678afa`):
  - `src/include/duckdb/storage/storage_info.hpp`: `DEFAULT_ROW_GROUP_SIZE` 122 880.
  - `src/storage/table/row_group.cpp`, `RowGroup::ProcessPreparedScan`: the full-vector path when
    the version manager reports no changes and there are no filters; otherwise filter columns
    first into a selection vector and `Select` for the others. That is this phase's bulk slice
    and late materialization.
  - `CheckZonemap` and `CheckZonemapSegments` skip row groups and segments before any version
    check. `RowVersionManager::GetSelVector` returns the full count when a vector has no version
    info: the analogue of `clean ∧ max_ts ≤ T`.
  - `src/storage/table/column_data_checkpointer.cpp`, `DetectBestCompressionMethod`: at each
    row group's checkpoint, every applicable compression method is analyzed **per column**, and
    the lowest score wins. This phase's writer chooses per slot chunk the same way. (Corrected
    in round 1: the draft said "per column segment".)
  - DuckDB stores a column as `ColumnSegment`s in 256 KiB blocks. Its 2 048-value vectors are
    its processing unit, not a storage unit (corrected in round 1).
  - The shallow clone holds no compression function sources, so the RLE, bit-packing and
    dictionary layouts follow the general technique, not DuckDB's code.
- Phase 24b's format generation (`docs/archive/phases/phase-24b-multi-column-facets-and-bands.md`,
  exit 4) as the pattern for generations A and B and their fixtures.

Cited from general knowledge, not in the local `refs/` (only `duckdb` is cloned); the reviewer
should check them against the sources:
- **Parquet**'s data pages and dictionary page, as the alternative of pages inside chunks
  (ADR-0034).
- **LevelDB** `db/db_impl.cc`, `DBImpl::RemoveObsoleteFiles` (listed in `docs/references.md`).
  Obsolete files are removed after compactions install a version, and the live set is
  `pending_outputs_` plus every file of every live version. That is why item A1 deletes only the
  frozen names and never files that a live root holds (finding H1).

## Test plan

Each exit's tests are listed with the item that adds them.
- **Oracles are independent of the new code:** the scan oracle is the Phase 15 merge
  (`merge_all`), the encodings are checked against the decoded `Column`, and golden bytes are
  written by hand.
- **(fails before):** the test must fail on the parent commit of its item. The item's review
  checks this.

Tests by area:

- **Encodings** (`crates/rizzdb-lsm/src/encoding/tests.rs`, A3, with A7's per-entry DICT and A8's RLE; exit 1):
  - property tests: `round_trip_every_encoding` (per physical type and encoding, with NULL
    patterns and `q = 0`), `random_access_equals_decode`, `gather_equals_decode_then_gather`,
    `select_equals_matches_on_values` (open, closed and NULL bounds);
  - `dict_select_evaluates_each_entry_once` (A7) and `rle_select_evaluates_each_run_once` (A8)
    (`filter_evaluations`);
  - `structural_reads_use_checked_addition` (G16: a planted overflowing base is G7, not a
    panic or a wrapped value);
  - `fused_check_folds_contiguous_slices` (**A6b**, with its planted violations; R4-L4,
    review of A3–A4 L1): `FusedCheck` over slices of 1, 7 and 1 024 slots equals a
    whole-chunk full check, and a gap abandons it. A3 has the folds over slices of 1, 7 and
    the rest in `round_trip_every_encoding`, and `a_failed_slice_abandons_the_fused_check`
    (L6);
  - review of A3–A4: `gallop_equals_partition_point` (L3), `plain_offsets_need_the_minimal_width`
    and `dict_wins_a_tie_with_plain` (L4);
  - `writer_chooses_the_smallest_encoding`;
  - `check_modes` (one case per G6–G13 rule and mode);
  - `structural_check_bounds_every_access` (a fuzz test: random bytes under a valid CRC never
    panic or read out of bounds);
  - `gather_only_read_trusts_the_base_under_the_crc` (documents the trust boundary);
  - golden bytes per encoding.
- **Groups and runs** (`crates/rizzdb-lsm/tests/run_format.rs`, `column_runs.rs`, A4; exit 1):
  - formats: `row_group_golden_bytes` (clean, tombstones, versions, NULLs, short slots, a
    continuation); `group_rules_reject` (one case per G1–G5, G14 and G13, with the
    continuation pairing, a continued last group and G7 on a key chunk; G0 is
    `format_1_column_run_is_corrupt_under_v6`; G15 has no separate case, since every field it
    covers is checked by G3–G5 or G13 at decode and `clean` follows from G2: review of A3–A4,
    L1); the open-check cases of finding M1 (`open_checks_reject_the_sums`, L1);
    `a_full_span_does_not_overflow` (L5); `group_estimate_is_constant_per_entry` (H1);
  - group boundaries: `groups_split_between_sequences` (fails before);
    `a_hot_sequence_stays_in_one_group`; `a_sequence_above_the_bound_continues` (with
    a lowered `max_group_entries` = 64 with `group_entries` 16/64; R3-M5);
    `continuation_starts_when_the_group_reaches_the_bound` (a hot sequence after other entries;
    R2-M2); `tiny_settings_continue_at_128`, `max_group_entries_below_the_deep_target_is_refused`, `no_group_exceeds_max_group_entries` (R2-M3);
  - group sizes and the writer: `deep_rewrites_use_the_deep_target`;
    `trivial_moves_keep_shallow_groups`; `estimate_closes_groups_deterministically`;
    `directory_is_exact_after_flush_compaction_and_spill` (through the engine, in
    `crates/rizzdb-txn/tests/column_tables.rs`; L1);
  - cursors (**moved to A5**, coordinator, review of A3–A4 M3; required before A6b's crash
    campaign): `run_cursor_holds_one_group` (memory bound by the counting allocator) and
    `compaction_copies_values_without_rows`;
  - `format_1_column_run_is_corrupt_under_v6`.
- **Format generation A** (`crates/rizzdb-log`, `crates/rizzdb-txn/tests/recovery_v2.rs`, A4):
  `manifest_v5_is_refused_and_nothing_deleted`, `manifest_v7_is_refused`, and the refusal
  fixtures moved.
- **Cache and point reads** (`crates/rizzdb-lsm/tests/block_charge.rs`, `lazy_blocks.rs`,
  `crates/rizzdb-txn/tests/column_tables.rs`, A5):
  - `chunk_charge_matches_its_allocation`, per variant;
  - `point_read_on_a_clean_group_reads_no_timestamps`: `chunks_read` = 1 + needed slots on a
    non-dense clean group (the sequences chunk), and = needed slots on a dense one (R4-L5);
  - `point_read_reads_the_needed_chunks_only`, for groups that are not clean;
  - `multi_get_decodes_only_found_ids` (values decoded = found × slots; fails before);
  - `galloping_and_linear_fetch_agree`;
  - `fetch_equals_the_scan_oracle` (a property test over random ids and snapshots, **with
    continued sequences**; R2-M3);
  - `fetch_reads_at_most_three_chunks_per_touched_group` (settled and shallow layouts; R2-H2);
  - `dense_fetch_reads_no_sequences_chunk` (A5; R4-L5). Per touched dense group, `chunks_read`
    = needed slots when `max_ts ≤ T`, and 1 + needed slots when the timestamps must be read;
  - `rowid_range_across_a_continuation` (`LsmRowScan` through `RunCursor`; R2-M3);
  - `compaction_and_gc_copy_a_continued_sequence` (R2-M3);
  - `run_cursor_holds_one_group` and `compaction_copies_values_without_rows`, moved from A4
    (coordinator, review of A3–A4 M3): a `RunCursor` over a format-2 run holds one decoded
    group (the counting allocator), and a compaction copies values by index with
    `Column::push_from`, building no `Row` (fails before);
  - `compaction_inputs_do_not_fill_the_cache` (coordinator): compaction and GC input cursors
    read without the cache; over cold runs the cache stays empty, over warm ones its resident
    set, inserts, hits and misses are unchanged;
  - `cold_column_table_fits_the_cache_at_encoded_size`.
  - Locations as implemented (note 6): `crates/rizzdb-lsm/tests/chunk_reads.rs` (point reads,
    fetches, compactions), `block_charge.rs` (charges, the cursor bound), `row_groups.rs` (the
    cold table), `crates/rizzdb-txn/tests/column_tables.rs` (`multi_get`, the `RowId` range).
- **Scan** (`crates/rizzdb-txn/src/lsm/colscan_tests.rs`, A6–A7; exit 2):
  - `scan_equals_merge_all`: exit 2's property test, with entries-format and memtable-only
    roots, three thousand cases, seed printed;
  - `compacted_table_scans_without_merge`;
  - `memtable_entry_inside_a_deep_group_merges_one_row`;
  - `zone_excluded_isolated_group_reads_no_chunk` (fails before);
  - `excluded_slice_reads_no_filter_chunk` (finding L1; fails before);
  - `zone_excluded_group_with_an_older_overlap_is_merged`;
  - `versions_above_the_snapshot_resolve_locally`;
  - `tombstones_in_an_isolated_group_hide_rows`;
  - `continued_sequence_is_merged_across_groups`;
  - `continued_last_sequence_at_max_1_over_one_source` (R2-M1);
  - `scan_fuses_the_check_across_slices` (R2-H1; fails before: it reads with the default
    `work_batch`);
  - `scan_memory_is_bounded` (counting allocator; R2-M6): 21 deep sources, a long last sequence,
    and tiny groups (R3-M3);
  - `dense_group_reads_no_sequences_chunk` and `non_dense_clean_group_reads_its_sequences`
    (R3-H2);
  - `bulk_append_equals_per_row_pull` (A6b; R3-H1, R4-M5). Its oracle is the overlay
    `txn.rows`, read through the per-row path. It asserts `stream_rows_bulk + stream_rows_moved`
    equals the rows of chunks with no own write, and 0 for chunks with one (fails before).
    Cases:
    - an own write exactly at a chunk's last id;
    - an own write in `(last id, examined_through]`;
    - an own delete in range;
    - an own write below the chunk's first id, not yet merged;
    - a partly full `current` pushed past `stream_batch_rows`;
    - NULLs;
    - an empty chunk;
    - a chunk below the move-through size (bulk-appended), and a full chunk into an empty
      `current` (moved);
  - `dropped_stream_counts_live_fused_checks_as_abandoned` and
    `cached_full_chunks_count_as_values_checked_cached` (R3-M2);
  - `excluded_slice_counts_sequences` (R2-L6);
  - `row_primary_lsm_table_merges_every_entry`;
  - `skipped_group_is_one_unit`;
  - `examined_through_is_a_valid_overlay_point`;
  - `own_writes_over_bulk_slices`;
  - `dropped_and_added_slots_skip_as_constants`;
  - `late_materialization_decodes_the_kept_rows` (both sides of each 1/8 rule, with the filter
    column also as an output; fails before);
  - `typed_merge_builds_no_value_per_run_cell` (`values_boxed = 0`; fails before);
  - `counters_sum_to_rows_examined`;
  - `debug_checks_move_no_counter` (finding M8).
- **Executor** (`crates/rizzdb-query/tests/query.rs`, `differential.rs`, A9):
  - `typed_grouping_equals_value_grouping`: a property test over `I64` keys with small and large
    ranges, NULL keys, MIN/MAX/SUM/COUNT/AVG and several batches;
  - `typed_grouping_builds_one_key_per_group` (`GROUP_KEY_VALUES ≤ groups`; fails before);
  - `q1_q3_explain_unchanged`;
  - the query differential, unchanged.
- **Orphans** (A1; exit 6; locations as implemented, note 2):
  - `crates/rizzdb-log/src/checkpoint/v2_tests.rs`:
    - `frozen_orphans_are_removed_after_the_first_install` (fails before: to compile, as
      `defer_orphans` is new; the assertion-level "fails before" is the `tests/lsm.rs` test);
    - `extend_lease_does_not_run_the_deferred_scan`;
    - `deferred_scan_rechecks_each_name` (a referenced name, one at or above the bound and one
      not id-named are dropped undeleted; a stranded id is covered by the bound, so no
      stranded case is constructed);
    - `deferred_scan_survives_a_failed_install` (R2-M4; replaces the vacuous suspended case);
    - `deferred_scan_drops_names_after_a_failed_remove`: `install` returns `Ok`, the version is
      swapped, deletions are not suspended, ten more installs under the persistent fault delete
      the old manifests, and the next recovery reports the name (R3-M4; review of A1–A2, M1);
    - `install_for_deferred_runs_the_scan_without_other_changes` (review of A1–A2, M2);
    - `deferred_scan_runs_once`;
  - `crates/rizzdb-log/tests/recovery_v2.rs`:
    - `quiet_reopen_defers_its_orphans_to_the_first_install`;
    - `deferred_scan_waits_when_a_newer_manifest_was_seen` (recovery's rule);
    - `crash_during_the_runtime_orphan_scan`, with a crash at every operation of the scan's
      install: the next recovery opens with the committed state, and every frozen name the
      crash left is in its `orphans_kept` or `orphans_deleted`;
  - `crates/rizzdb-txn/tests/lsm.rs`:
    - `retired_compaction_inputs_are_kept_orphans_until_a_recovery_writes_a_manifest`
      (formerly at line 179) is rewritten as
      `retired_compaction_inputs_are_deleted_at_the_first_install_after_a_quiet_reopen`
      (fails before; R2-M4);
    - `runtime_orphan_scan_spares_runs_a_reader_holds` (fails on the first draft's design);
    - `deferred_scan_runs_at_an_lsm_install` (an `install_edit` is the first install; R2-M4);
    - `a_checkpoint_without_commits_deletes_the_frozen_orphans` (review of A1–A2, M2);
    - `an_unremovable_frozen_orphan_does_not_stop_cleanup` (`install_edit`'s `Ok`; review of
      A1–A2, M1, L2);
    - `checkpoints_flushes_and_compactions_run_concurrently`, tightened: no frozen orphan
      survives the next install.
- **`facet_plan`** (A2; exit 6): if the rule fires, `facet_plan_allocates_at_most_four` (counting
  allocator; fails before). The facet tests are unchanged.
- **Correctness suites** (exit 7):
  - the model differential on three storages, under `RIZZDB_LSM_TINY=1` (groups of 16 and 64
    entries) and `RIZZDB_STORAGE=column`;
  - the crash loop's 1 200-run campaign after item A6b and its 300-run campaign at item A10, with
    `check_skipped`, `check_bulk` and the directory assertion on.
- **Bench** (A0, A10):
  - `facet_sel_completes_at_small_scale`;
  - `eshop_analytics_completes_at_small_scale` (counters printed; Q1–Q3 equal a scan oracle);
  - `eshop_paced_analytics_runs_at_its_rate`;
  - `latency_index_only_creates_no_projection`;
  - a dry run of suites `columns` and `analytics-50m`.
- **Phase 25b** (exits 10–12):
  - the check-disallowed rule (a fixture naming a removed identifier without a marker fails the
    script);
  - format: `manifest_v6_is_refused_and_nothing_deleted`,
    `catalog_tags_1_and_7_are_corrupt_in_payload_6`, `payload_5_record_under_v7_is_corrupt`;
  - `seg_file_is_left_alone`;
  - `forced_table_columns_at_visible_ts_is_covered`;
  - `prune_installs_under_saturation`, with 50 consecutive local runs (note);
  - every rewired test.

## Decisions

These are taken by agent judgment under the P2 delegation, unless marked as the coordinator's.
They are to be summarized in a P2 decision-log row on approval.

1. **The scan's fast path is defined by overlap, not by levels.** A slice is merged only where two
   sources hold the same sequences. "No overlapping source" is decided by heads, and the
   directory makes a format-2 source's head known without reading it.
2. **Groups split only between sequences** (G2), except when a group's entries reach
   `max_group_entries` inside a sequence (≤ 2^20 and ≥ the deep `group_entries`; tiny 128). The sequence then continues across
   groups with flags, and is always merged (findings M6, R2-M2, R2-M3). This keeps one group's
   memory bounded.
3. **Group targets by output level:** shallow 4 096 entries or 64 KiB, deep 65 536 or 512 KiB,
   with the deterministic **FOR-width estimate** (coordinator, R2-H3).
   - *Coordinator, with finding M5:* trivial moves keep shallow groups at deep levels. That is a
     known limit, and the group-size histogram is reported in exits 3, 4 and 9.
   - Each cost model uses the layout its run actually has: deep for `eshop-analytics` and the
     compacted `sel_col` (`lsm_compact_all` rewrites every run), and shallow for the e-shop's
     `order_lines`.
4. **The encoding choice is a writer policy** (smallest, with fixed ties). Within an encoding,
   canonical form is a decode rule, as in Phase 15.
5. **Cache unit and checks.** *Coordinator, with findings M3 and H4:*
   - the cache holds chunks encoded, key chunks included (searched in place), charged by variant;
   - scans only peek;
   - a scan's chunk is structurally checked. Every value handed out is checked, with checked
     addition (G16). Contiguous slices complete a per-scan **fused check** across `next_chunk`
     calls (R2-H1). The rest is trusted under the chunk's CRC, and chunks stay immutable
     (R2-L3);
   - the directory is trusted under `meta_crc` and checked against chunks whenever they are
     decoded, always in debug builds (G15).
6. **The row-build carry-overs are re-deferred to P3** (coordinator). Rows 14(a), 16 and 18 name
   the row tree's materialization (`get_row` into `Vec<Value>` per row, JSON included) and the
   query layer's fixed cost. Neither is part of the column format.
   - The gateway figures (Reference 19 µs against LSM 108 µs for the same 90 rows,
     `p24b-post-1`) point at the row-image decode.
   - Phase 23 item 13b's local 21 % instruction cut did not move the gateway figure.
   - Item A0's ids-only kind records the decode's share on the gateway for P3.
7. **The 50 M comparison is one reported run here; Phase 27 gates it** (coordinator).
8. **The gated latency run is index-only in pre and post** (coordinator). `wa-lsm-100` keeps the
   default workload on purpose, to show the deletion's effect.
9. **`BITMAP_MAX_FRACTION_COLUMN` is re-set from a local sweep on the post code**, in a note
   committed before `p25-post-1` (coordinator). *With finding L6:* if a post run shows the
   automatic choice above 1.25 ×, the fraction may be re-set **once** from that run's sweep, in a
   note, with one re-run of the suite. Both are budgeted. A second miss is recorded, not chased.
10. **Projections are deleted, not migrated** (D2, D4; ADR-0035), and only if decision 11's
    precondition holds.
11. **D4's precondition gates Phase 25b** (coordinator, reversing the draft; finding H5). Exit 5's
    gate: column-primary forced bitmap lookup ≤ 3 × the projection's at 0.1 %, 1 % and 3 %. If it
    is missed, Phase 25b goes back to the user.
12. **The runtime orphan scan deletes a frozen set** at the first install, re-checked, and only
    when recovery saw no newer manifest (coordinator, with finding H1). It never recomputes
    orphans at runtime.
13. **Bump only what changes** (coordinator, with finding L3). Generation A: manifest v6 and
    column runs. Generation B: manifest v7 and payload 6, with the WAL segment format unchanged.
14. **Phase 25a's cut rule**, in 24b's form (coordinator, with finding L4). See
    [Work items](#work-items).
15. **Phase 25b's pre is Phase 25a's post** (coordinator, with finding M11). The accepted
    differences between the `columns` suites of `p25-post` and `p25b-post` are:
    - (a) `wa-lsm-100`'s workload loses `items_p` (intended; reported only);
    - (b) `facet-sel`'s `sel_proj` table has no projection (its row table stays, so the shared
      cache sees the same tables; the projection rows are dropped from the report);
    - (c) the binary's formats (generation B; not a suite difference).

    No other command changes. One control run is budgeted outright, and it is made if the kernel
    differs.
16. **The paced e-shop paces its analytics thread at 5 queries/s in pre and post** (finding M10),
    60 % of pre's measured capacity. A late query skips to the next slot and never bursts
    (R2-L10). The closed loop keeps the unpaced thread and is reported separately.
17. **`facet-sel` compacts `sel_col` and `sel_proj`'s row tree** in pre and post (coordinator,
    R2-H2). `sel_row` is left as Phase 24b measured it, for row 27(b)'s repeat. The fetch path's
    per-group cost is also bounded by `chunks_read ≤ 3` per touched group, and A10 measures the
    0.1 % D4 ratio locally and escalates if it is above 3 ×.
18. **A10's one lever** (coordinator, R2-M5, R3-H1, R4-H2, R4-L8). Word-wise unpacking is the
    only lever. A10 runs Q2 and Q3 locally (median of 5 warm runs against DuckDB 1.1.3 on one
    thread on the same CSV), applies the lever above 2.6 ×, and escalates above 2.8 × after it.
    - The baseline is expected at 2.6 × for Q2, so the lever is expected to apply.
    - **Dense groups are baseline, not a lever** (A5 and A6a). Their ≈ 80 lines moved from A10
      to A6a, and A5 keeps only its dense positions (+10), so nothing is counted twice.
    - **`BatchStream`'s move-through and bulk append are not levers.** Both are mandatory, in
      A6b, and not on the cut list. A6b holds it rather than A10, because it changes how own writes are merged into the
    stream (exit 2's `own_writes_over_bulk_slices`), which belongs under A6's `ultra` review
    with the scan.
19. **Phase 25b's analytics gate is ≤ 1.1 ×** (coordinator, R2-L12).
20. **A0's escalation: the executor's fold is fixed in A9, the scan is unchanged** (coordinator,
    2026-11-19; note 1). A9 gains a mandatory per-batch typed aggregation kernel (+≈ 120 lines,
    not on the cut list). The replica gate (Q2 shape ≤ 1.6 ns a row, and Q2 with word-wise
    unpacking ≤ 2.6 × DuckDB on the recomputed model) was met; below 2.8 × but above 2.6 × would
    have gone back to the coordinator, above 2.8 × to the user. The four measurement-only
    additions of note 1 are accepted. The per-call `next_chunk` constant stays 1.5 µs.

## Open questions

None. The draft's twelve were decided by the coordinator on 2026-11-19:
- 1 (split): accepted;
- 2–10 and 12: accepted as recommended, with the reviewer's amendments: M5 on 2, M3 and H4 on 3,
  M11 on 4, L6 on 8, H1 on 9, L4 on 10, L3 on 12. They are recorded as decisions 3, 5, 6, 7, 8,
  9, 12, 13, 14 and 15;
- 11 (retirement not gated): **reversed** (finding H5). It is decision 11.

## Work items

**Process.**
- Status goes `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-25a/<#>`
  or `phase-25b/<#>`.
- Each item is meant to stay within about 500 changed lines, mechanical lines counted separately
  and deletions not counted.
- Review rounds follow items A0–A2, A3–A4, A5, A6a, A6b, A7–A9, A10, and B1–B5.
- Items marked **deep** are reviewed at `ultra`, the others at `high`.
- Each round checks that every acceptance test exists, and that the tests marked "fails before"
  fail on the item's parent commit (Phase 24's retro).

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| A0 | Bench pre: suites `columns` and `analytics-50m`; `latency --representations index`; `eshop --analytics-rate` (skip, not burst); `facet-sel` calling `lsm_compact_all` on `sel_col` and `sel_proj`'s row tree; column-primary `lsm-reads` kinds; ids-only key range; **every new counter on today's code** (`values_boxed`, `rows_*`, `groups_*`, `GROUP_KEY_VALUES`, `capture_scan_stats`; R2-L11); histogram lines; local RSS check at 5 M lines; **local measurement of today's per-row `BatchStream::pull`, the executor's per-row `rows`/`group_of`, the per-`next_chunk` cost (excluding per-row work: `work_batch` 1 024 against 65 536) and an `extend_from_slice` replica (`i64` plus `Vec<bool>`); the cost model updated from them in a note before A3 starts, and escalation before A3 if it then exceeds 2.8 × with word-wise unpacking** (R3-H1, R4-M3); runs `p25-pre-1..3` | Bench tests and dry runs; pre runs in the bucket with kernels; the 1 % repeat read (exit 6); RSS projection noted; the cost-model note | Phase 24b closed | Implemented (note 1; pre runs pending) | `2738aa4` |
| A1 | **deep** Runtime orphan scan over a frozen set (row 22; H1) | Item A1's tests in the test plan; DoD | A0 | Implemented (note 2) | `01cc135` |
| A2 | `facet_plan` measurement and, if the rule fires, the trim; the 1 % profile if `p25-pre` keeps it above 1.15 × | The rule's numbers in a note; the allocation test if trimmed | A0 | Implemented (note 3; the rule does not fire; the 1 % profile waits for `p25-pre`) | `357c4a8` |
| A3 | Encodings FOR, FLOAT, BOOL, DICT, PLAIN; `PackedU64`; structural and full checks, value checks with checked addition (G16); the `FusedCheck` type and its fold for each encoding: FOR, FLOAT and BOOL minimum and maximum; DICT code use, with the minimum and maximum from the used entries; PLAIN offsets; NULLs; RLE's last run index; PLAIN Text is exempt from the fused G13 (R4-M4); `get`, `decode_range`, `gather`, `select` (per decoded value); `encode_slot` (pure module) | Encoding tests (except per-entry DICT and RLE), goldens, the fuzz test | A0 | Implemented (note 4) | `203cdb6` |
| A4 | **deep** Run format 2: `GroupBuilder` with the FOR-width estimate and continuations at `max_group_entries` (a hard cap, ≥ the deep target; tiny 128; in `LsmConfig`), directory, G0–G16, open checks, group targets by level, `RunCursor` over groups (memory bound), compaction copying by index; `LsmConfig`; generation A (manifest v6) and fixtures (≈ 200 mechanical); **the interim adaptation of today's scan (`merge_all`) to format 2** (≈ 120 lines: it decodes whole slots per group, with no `FusedCheck`, so `scan_fuses_the_check_across_slices` fails at A6b's parent commit; R3-L5) | Group, run, cursor and format-gate tests; exactness assertion; the existing scan tests pass through the interim scan; DoD with tiny and column storage | A3 | Implemented (note 5; two tests deferred, see note) | `d68c23c` |
| A5 | Chunk cache (encoded, per-variant charge); point reads (L2), `multi_get` and fetches with galloping (M4), across continuations (R2-M3), holding chunk `Arc`s per touched group (R2-H2); **dense positions in point reads and fetches, as baseline** (R4-H2) | Cache, point-read and fetch tests; `fetch_reads_at_most_three_chunks_per_touched_group`; `dense_fetch_reads_no_sequences_chunk` (`chunks_read` per touched dense group = needed slots, or 1 + needed slots when `max_ts > T` makes it read the timestamps; R4-L5); **`run_cursor_holds_one_group` and `compaction_copies_values_without_rows`, moved from A4 and required here** (compaction copying by index, cursors holding one group's chunks; coordinator, review of A3–A4 M3); **`compaction_inputs_do_not_fill_the_cache`: a compaction and a GC rewrite over cold runs leave the cache empty, over warm runs its resident set unchanged** (coordinator) | A4 | Implemented (note 6) | `703a2f3`, `92f1186`, `10f5d1e`; review `67650f3` |
| A6a | **deep** Scan core: lazy heads, **dense groups as baseline** (computed positions, bounds, `examined_through` and row ids, no sequences chunk; ≈ 80 lines moved here from A10; R4-H2), zone skip, excluded slices, bulk, local, the gathered typed merge for every other source and continued sequences (output positions reserved at the merge and filled at the flush when a source leaves a group or at chunk end; R4-L9), counters, `merge_all` as the oracle, debug checks without counters; the `ChunkedRead` amendment | Scan tests; property test; model differential (tiny, column); `scan_memory_is_bounded`'s tiny-group case (R4-L9) | A5 | Implemented (note 7) | `21d2d58`, `ff47611` |
| A6b | **deep** Fused checks inside `decode_range`/`select` across slices (R2-H1, R3-M1, R3-M2); the per-source scan memory bound (R3-M3); **`BatchStream`'s move-through and bulk append with `Column::append`, both mandatory** (R3-H1, R4-H1), with `stream_rows_moved` and `stream_rows_bulk`; **the cut checkpoint**; 1 200-run crash campaign | `scan_fuses_the_check_across_slices`; `fused_check_folds_contiguous_slices` (the R3-M1 cases, plus one planted violation per F rule: G7, G8 use and sort, G9, G10, and G13 including a non-tight zone; R4-L4); `scan_memory_is_bounded`'s deep and long-last-sequence cases; `bulk_append_equals_per_row_pull` (R4-M5); campaign, run only once A5's `run_cursor_holds_one_group` and `compaction_copies_values_without_rows` pass (review of A3–A4 M3); projected total in a note | A6a | Implemented (note 8; the cut rule fires: the coordinator decides) | `65e85d5` |
| A7 | Late materialization and vectorized pushdown in slices (selection vectors, the 1/8 rules); **DICT `select` per dictionary entry** (the one item that owns it; R2-L7) | `late_materialization_decodes_the_kept_rows`, `dict_select_evaluates_each_entry_once`, and a fold case of the per-entry `select` into `FusedCheck` (R4-L4) | A6b | Implemented (note 10; its per-entry DICT `select` cut, note 9) | `1420a28` |
| A8 | RLE encoding (`I64`, `Bool`), writer choice, `select` per run (cut first) | RLE tests and goldens; RLE fold cases: a run straddling a slice boundary, and equal adjacent runs across the boundary failing G10 (R4-L4) | A7 | Cut (P3; note 9) | |
| A9 | Executor: typed grouping (direct array, Fx map), typed MIN/MAX; **the per-batch typed aggregation kernel** (lanes, `i64` sums merged before overflow, counts by batch length; coordinator, A0 escalation; mandatory, not on the cut list) | Executor tests, including the key counter and `typed_kernel_equals_value_fold`; Q1–Q3 explain unchanged; the kernel's local per-row cost in a note (Q2 shape ≤ 1.6 ns, else escalation before A10) | A7 | Implemented (note 11; typed MIN/MAX and the Fx-map fallback cut, note 9; Q2 median 2.37 ns locally: the gate is A10's DuckDB ratio) | `b6ae042`, `756e8a0` |
| A10 | Bench post: the column-fraction note (decision 9); report lines; local dry measurement of the counters of exits 2–4; **A10's protocol** (R4-L8): Q2 and Q3 locally, median of 5 warm runs, against DuckDB 1.1.3 on one thread on the same CSV; above 2.6 ×, **word-wise unpacking, the only lever** (≈ 120 lines; R4-H2); above 2.8 × after it, escalation before `p25-post-1`; **local 0.1 % D4 ratio, escalated if above 3 ×** (R2-H2); **300-run crash campaign** (M12) | Note committed before `p25-post-1`; counters as expected locally; the Q2/Q3 medians and whether the lever was applied, in a note; the 0.1 % ratio in a note; campaign passes | A9 (A8 unless cut) | Escalated (note 12: Q2 8.15 ×, Q3 7.19 × after the lever; D4 at 0.1 % 5.54 ×; the column fraction proposed, not applied) | `6f1828a` |
| A11 | Measurement: `p25-post-1..3`, `p25-analytics-50m-1`; `docs/archive/experiments/phase-25-results.md`; **D4's precondition read** | Exits 3–6, 8 and 9 met, or each miss recorded and taken back to design; the precondition's outcome in the decision log | A10 | Done (D4 met on `p25-post-5`; Q3 and two automatic-choice points missed, decision log row 34; the bench and stall fixes for the 50 M run, Review log) | `52ce6d3..944890d`, results |
| B1 | Planner and query: projections out of `rizzdb-query` | **Precondition met (exit 5)**; query tests rewired; goldens; DoD | A11 | Implemented (note 15) | `c523f29` |
| B2 | **deep** Engine: projections out of `rizzdb-txn`; handover and sync framework for indexes only | DoD; persisted-recovery and checkpoint tests rewired to indexes; crash loop passes | B1 | Implemented (note 16; DoD, column run and 300-run campaign pass) | `988be73`, spec |
| B3 | `rizzdb-column` reduced to the delta log (`Segment` → `MemSchema`) | Delta-log tests and loom pass; DoD | B2 | Implemented (note 17) | `269d5fd` |
| B4 | Generation B (manifest v7, payload 6); catalog tags 1 and 7 invalid; `FileKind::Segment` gone; fixtures (≈ 200 mechanical) | Format-gate and `.seg` tests | B3 | Implemented (note 18; review of B3–B4: Review log) | `fa01db6` |
| B5 | Tests, bench and README rewired; P1 criterion 3 restated (M13); the saturation test replaced (row 26); check-disallowed rule; a 600-run local crash campaign | Exits 10 and 12; the 50-run note | B4 | Implemented (note 19) | `7d5cf1d`, `cab8eaa`, spec |
| B6 | Measurement: `p25b-post-1..3` (plus the control run if needed); `docs/archive/experiments/phase-25b-results.md` | Exit 13 met, or each miss recorded | B5 | Done (same kernel, so no control run; every no-regression gate met; criterion 4's Q3 missed at 3.14 ×, as in 25a, decision log row 40; `wa-lsm-100` explained by in-window compactions and the segment files, results) | `3ae6c65` measured, results |

**Size.** Non-mechanical estimates per item (code and the main tests, as in 24b), with mechanical
lines separate.
- Round 1 added about 300 lines across A1, A3, A4, A5 and A6: the frozen set, the check modes,
  cursors and continuations, galloping, and the counters.
- Round 2 added about 540: A0's counters, compaction and pacing; A1's hook; A4's continuation
  bound; A5's continuations and per-group bound; A6's fused accumulator, gathered merge and memory
  bound; A7's DICT `select`; and A10's levers.
- Round 4 moved A10's dense-group lever (≈ 80) into A6a and added about 90 (R4-H1, R4-M3, R4-M4,
  R4-M5): A0's replica and per-call measurement (+30), A3's fold types (+20), and A6b's
  move-through and stream counters (+40).
- Round 3 added about 280 (R3-H1, R3-H2, R3-M1, R3-M3, R3-L5):
  - A0's local per-row measurements (+60);
  - A3's `fused` parameter (+20);
  - A4's interim scan (+120);
  - A5's dense positions (+10);
  - A6 split, with the bulk append (+120), the flush on group exit (+30) and the fused fold
    inside the loops (+20);
  - A10 losing the pass-through (−60) and lever 2 shrinking to the dense-group path (−40, so
    lever 2 is now ≈ 80).

| Item | A0 | A1 | A2 | A3 | A4 | A5 | A6a | A6b | A7 | A8 | A9 | A10 | B1 | B2 | B3 | B4 | B5 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Lines | 530 | 200 | 120 | 700 | 940 (+200) | 500 | 730 | 340 | 320 | 250 | 500 | 270 | 150 | 400 | 250 | 250 (+200) | 650 |

A4 and A6a are above the 500-line item guide. A4 holds the format and its interim scan, which
must land together; A6a is the scan core, reviewed at `ultra`. Splitting either further would
separate a format from its reader.

- **Phase 25a: ≈ 5 280 non-mechanical plus 200 mechanical** (≈ 5 400 with A9's kernel, decision
  20; the cut rule's figures below are left as approved, since A9 lands after its checkpoint). Phases 23, 24 and 24b inserted 3.1 ×,
  2.6 × and 2.1 × their estimates; 24b's figure is 8 368 inserted lines in `b0a9849^..2574915`
  against ≈ 3 800 non-mechanical plus 300 mechanical. At 2.1–3.1 ×, Phase 25a inserts **≈ 11 300–16 570
  lines**: above L, and 1.35–2.0 × 24b's 8 368 (finding R2-L13).
- **Phase 25b: ≈ 1 700 non-mechanical plus 200 mechanical inserted,** at 1.5–2.5 × (much of the work
  is deletion): **≈ 2 750–4 450 inserted.** Deleted lines are estimated at **≈ 9 000–14 000**:
  projection-only files account for about 9 300 (`projection*.rs`, `tests/projection.rs`,
  `rizzdb-column`'s `file.rs` with its tests, `generation.rs`, `merge.rs`, most of `segment.rs`
  and `view.rs`), plus projection branches in about 60 other files.

**Cut rule (decision 14), in the form of 24b's decision 10.**
- **Measurement.** At the review checkpoint after item A6b, `A` is the insertions in
  `git diff --shortstat <A0's last commit>..<A6b's last commit> -- crates/`, review fixes
  included. The honest estimate of items A1–A6b is ≈ 3 530 non-mechanical × 2.6 + 200 mechanical
  ≈ **9 380**. The projection is `A ÷ 9 380 × 16 570`.
- **The bias is intended** (finding L4). The baseline uses the middle ratio (2.6 ×), and the
  total uses the upper end (3.1 ×): `16 570 / (5 280 × 2.6 + 200) ≈ 1.19`. The rule therefore
  projects as if the remaining items ran at the upper ratio. This is conservative, and it is
  stated so that the reviewer does not read it as an error.
- **Rule** (one threshold, **18 500**; coordinator, R3-M6). If the projection exceeds 18 500
  (that is, `A` above about 10 470), the following are cut, in order. Each cut lowers the
  projection by the cut item's estimate × 3.1 (R2-L7). Cutting stops once the projection is at
  most 18 500:
  1. item A8 (RLE; −250 × 3.1 ≈ −775) moves to a later phase named by the coordinator in the
     decision log. Exit 1's RLE goldens and tests are recorded as cut, not missed. The measured
     data barely uses RLE (`day` and `category` are random per line);
  2. A7's per-entry DICT `select` (≈ 120 of A7's 320; ≈ −370). `select` stays per decoded value,
     and late materialization of the other columns stays. `dict_select_evaluates_each_entry_once`
     is recorded as cut;
  3. A9's typed MIN/MAX and its Fx-map fallback (≈ 120 of A9's 500; ≈ −370; coordinator, R3-L7).
     A9's per-batch typed kernel is not on the list (A0 escalation).
     MIN/MAX keep the `Value` path, and a batch whose keys span more than 65 536 values uses
     today's map. Q1–Q3 use neither.

  - **Not on the list:** A2's trim (it lands before the checkpoint), the 50 M run (it costs no
    lines), A6b's move-through and bulk append (mandatory, R3-H1, R4-H1), the dense groups
    (baseline, R4-H2) and A10's word-wise unpacking (the criterion-4 model depends on it). Exit 3's gates are not cut by this rule.
  - **If the list is not enough:** if the projection is still above 18 500 after the whole list,
    **the coordinator decides** (R3-M6). The count and the outcome go in an implementation note.
- **Expected outcome, stated before the data.** The rule fires at a ratio above about 2.91 ×,
  and the cut list (≈ −1 520) is enough up to about 3.15 ×.
  - At Phases 24 and 24b's 2.1–2.6 ×, `A` is about 7 610–9 380 and the projection about
    13 450–16 570: **the rule does not fire**.
  - At Phase 23's 3.1 ×, `A` is about 11 140 and the projection about 19 690. The rule fires, and
    the list brings it to about 18 170.

## Risks

- **Criterion 4 depends on A6b's stream and A10's lever.**
  - Today's per-row stream copy alone (10–21 ns a row in the reviewer's replica) would take
    100–210 ms.
  - With dense groups and A6b's move-through as baseline, Q2's model is 94 ms (2.6 ×), and
    82 ms (2.3 ×) with word-wise unpacking. The copy case is 116.5 and 104.5 ms (R4-H1, R4-H2;
    A0's measured bulk append, note 1), so the move-through carries Q2.
  - Both rest on A9's per-batch typed kernel (decision 20): today's fold would add ≈ 45–50 ms.
  - The margin to the 3 × gate (108 ms) is 14–26 ms.
  - The constants are provisional. A0's local measurement updates the model before A3, and
    escalates if it is then above 2.8 × with the lever (R4-M3).
  - A10 checks the ratio locally before any post run, on its protocol (decision 18). Exit 3's deterministic lines locate a miss: values decoded per row,
  `values_checked_fused`, `crc_bytes`, `rows_merged`, groups and `chunks_read`. Further levers,
  outside this plan:
  - SIMD unpacking;
  - a cheaper fused check for NOT NULL `I64` chunks (minimum and maximum only);
  - a column-scan `work_batch` above 1 024, which needs an ADR-0019 decision.

  A gateway miss is recorded and taken back to design with the counters, not chased inside A11.
- **D4's tightest point is 0.1 %.** There the per-group work is about half the fetch. The
  compacted layout puts it at 0.9–1.3 × the projection, while a shallow layout would be about
  6 ×. A10's local measurement escalates before any post run (decision 17).
- **The fast path's metadata.** A wrong `clean`, `max_ts` or continuation flag gives wrong
  answers. Mitigations:
  - one writer, and the debug exactness assertion;
  - G15 checks in debug builds, and release checks whenever chunks are decoded;
  - the property test against `merge_all`;
  - the model differential under tiny settings and `RIZZDB_STORAGE=column`;
  - two crash campaigns;
  - `ultra` reviews of A4, A6a and A6b.
- **The structural-only trust boundary.** A gather-only read can return correct values from a
  chunk whose canonical form is broken (for example a non-minimal base). Such a chunk is a writer
  bug or a corruption that the CRC missed. Every value handed out is checked. A non-canonical
  chunk is caught at the next full decode or cache insert.
- **Compaction memory.** Cursors hold about one group per source (≈ 15 MB at the defaults) and
  the builder one output group (≤ 5.3 MB): **≈ 20 MB in all** (R2-L8), against one 16 KiB block
  today. `run_cursor_holds_one_group` checks the per-cursor bound. A scan holds ≤ 21 groups'
  encoded chunks (≈ 10.5 MB; `scan_memory_is_bounded`).
- **Cold point reads on column-primary tables** read whole chunks (≤ 512 KiB per group). A known
  limit, reported (exit 8). The e-shop does no such reads.
- **D4 may stop Phase 25b.** If exit 5's precondition misses, the work of B1–B6 waits for the user,
  and Phase 26 can proceed (it does not depend on 25b).
- **Format churn.** Two generations touch every format fixture of Phases 22–24b. Items A4 and B4
  land them, each before the behaviour that needs it.
- **The deletion's reach** (Phase 25b). Projections are wired through recovery, checkpoints, the
  crash loop and the differentials. Item B2 is deep. B5's crash campaign and the differential
  coverage count check that nothing generic was deleted with them.
- **The 50 M run's memory and time.** Phase 18's 10 M load peaked at 2.3 GiB and took 879 s. Item
  A0 measures RSS at 5 M lines locally, and the run falls back to 25 M if the projection exceeds
  12 GiB. The gateway's 4-hour limit allows for a 75-minute load.
- **No-regression noise** (Phase 24's 1.045 ×, Phase 24b's 1.196 ×). A miss on an untouched path
  is checked against a control run before it is read as a regression.
- **Harness changes under a gate.** Item A0 lands every bench change a gate reads (including the
  paced analytics thread) before the pre runs.

## Known limits

- A cold point read on a column-primary table reads one whole chunk per needed column of its
  group: up to 512 KiB per group in all at the deep target.
- Trivial moves keep shallow groups at deep levels; nothing regroups on push-down.
- Scans do not fill the block cache, nor do run cursors over format 2 (compactions, GC
  rewrites, `RowId`-range and whole-row reads; item A5). Warm scans read the OS page cache and check every chunk's
  CRC on each scan.
- A gather-only scan read trusts the canonical form of values it does not touch, under the
  chunk's CRC.
- Only one pushed-down conjunct is evaluated in the scan. The others stay residual in the
  executor (typed, not encoded).
- Typed grouping covers one `I64` key. Text keys and multi-column keys keep the `Value` path.
- A zone skip needs an isolated group. A table under random updates merges more and skips less,
  and the counters show it.
- Memtable and entries-format sources are always merged per entry. Row-primary LSM tables gain
  only the typed merge.
- A sequence that is still open when its group reaches `max_group_entries` continues into the next group, and is always merged (R2-M2).
- **A width change fragments groups** (review of A3–A4, M2; coordinator: the format is not
  changed in Phase 25a). A group's puts have one slot count (note 5), so a put of another
  width closes the group: inside a sequence as a continuation, between sequences as a boundary
  close. After `ADD COLUMN` plus random updates (the reviewer's scenario), a run holds, for
  each updated row, its new version (the new width) above the old one (the old width), and
  the rows between them only the old width. Each updated row then costs a boundary close
  before its new version and a continuation after it, so the run's groups shrink towards one
  updated row each until a compaction below the version horizon drops the old versions. Each
  group pays its directory entry and per-chunk overhead, and a group holding a continuation is
  not clean. **`continued` therefore no longer implies a
  full group** (`entries = max_group_entries`): a continuation also follows a width change, at
  any size. Items A5 and A6a must not rely on it (the point read's and the fetch's step across
  `continued` groups, the scan's continued-sequence routing and its memory bound take a
  continued group of any size).
- After Phase 25b, a row-primary table has no column copy. Column-primary storage at creation is
  the only way to get a column layout, and conversion stays deferred.
- RLE (if not cut) applies to `I64` and `Bool` only; Text runs use DICT.
- A fused check is abandoned for a chunk that a scan reads non-contiguously (gathers, excluded or
  locally resolved slices). Such a chunk stays structurally checked (`fused_abandoned`).

## Implementation notes

Clarifications made during implementation (added by implementation commits).

1. **Item A0: the bench, the counters, and the cost model's constants measured locally; an
   escalation resolved by the coordinator** (exit 3, R3-H1, R4-M3; decision 20).
   - **Counters on today's code** (`crates/rizzdb-txn/src/scan_stats.rs`). `ScanStats` holds the
     whole counter table of "Scan", summed into `LsmStats::scan`; `capture_scan_stats` captures
     the scans and streams that end on the calling thread (captures nest). Today every sequence
     is merged (`rows_merged = rows_examined`), a "chunk" is one column or entries block, run
     cells count in `values_boxed` and memtable cells in `mem_values`, every stream row is
     `stream_rows_per_row`, and `filter_evaluations` counts the merge's `matches` calls. The
     format-2 and check counters stay 0. `GROUP_KEY_VALUES` (`rizzdb_query::group_key_values`)
     counts the keys of each batch's local groups and one per new global group.
   - **Additions the spec did not name, accepted by the coordinator:**
     - `LsmStats::point_values_decoded` and `CacheStats::column_values_decoded`: values of
       column blocks decoded on the cached read path (today a block's puts × slots), for A5's
       `multi_get_decodes_only_found_ids`;
     - `Engine::lsm_group_histogram`: the row tree's groups by entries in powers of two (one
       block is one group before format 2), measurement only;
     - `Txn::scan_range_columns` (`#[doc(hidden)]`, measurement only): the ids-only key range;
       it applies no overlay and refuses a transaction that wrote the table;
     - `BatchStream::replay` (`#[doc(hidden)]`, measurement only): a stream over given chunks.
   - **Bench.** `latency --representations index` (`LatencyMode::IndexOnly`: the index without
     the projection; the readers' forced column aggregate, which needs the projection, becomes a
     point read). `eshop --analytics-rate R` (skip, not burst; `analytics skipped`, per-query
     captures, the `order_lines` histogram). `facet-sel` compacts `sel_col` and `sel_proj`.
     `lsm-reads` runs a column-primary table (its point by key, `RowId` range of 10 000 and
     ids-only kinds) and the ids-only kind on every storage. `eshop-analytics` prints the
     per-query counters, values decoded per row, Q3's selected fraction, the histogram and the
     peak RSS (`VmHWM`). Suites `columns` and `analytics-50m`.
   - **Measurements** (`rizzdb-experiment scan-costs`, `crates/rizzdb-bench/src/scan_costs.rs`,
     local only): release build, 4 vCPU at 2.1 GHz, the `eshop-analytics` table at 2 M lines
     (compacted, reopened, page cache warm). Two runs, medians of 7 and 9; ranges are the two
     runs.
     - **Today's per-row `BatchStream::pull`** (`BatchStream::replay` over the scan's own
       chunks, no storage read): 7.9–10.5 ns a row for `[amount]`, 14.2–17.2 ns for
       `[category, amount]`. The reviewer's 10–21 ns is confirmed. The whole stream (today's
       merge plus pull) is 105–144 and 159–179 ns a row.
     - **The per-`next_chunk` cost is not resolvable at `work_batch` 1 024 against 65 536** on
       today's code: −0.96 and −12.5 µs a call, because the effect (≈ 1 920 calls, ≈ 3 ms at
       1.5 µs) is below the single runs' spread (267–453 ms). At 64 against 65 536 (sixteen
       times the calls) it is **≈ 0.31 µs** for today's call, a floor for the new scan's. The
       model keeps 1.5 µs (coordinator).
     - **The executor** (the real `execute` over recorded batches of 8 192 and 1 024 rows):
       Q1 (no grouping) 5.3–6.2 ns a row and 0.24–0.43 µs a batch; Q2 today 12.7–20.1 ns a row
       and 32–48 µs a batch (the global `BTreeMap<Vec<Value>>`; 116 298 group keys over 245
       batches). A replica of the fold attributes Q1's cost to the counts and sums loops (2.2
       and 2.4 ns a row): every row updates the one group's counters through memory.
     - **`extend_from_slice` replica** (`i64` plus `Vec<bool>`, chunks of 1 024 into batches of
       8 192): 1.18–1.23 ns a value. The model's bulk-append and copy rows now use 1.2 ns.
     - Q1–Q3 end to end on today's code at 2 M lines, warm: 223–288, 390–411, 308–465 ms.
   - **Escalation and its resolution.** With the measured executor (a post-A9 replica of today's
     fold structure, 3.7 ns a row for Q2), Q2 came to ≈ 116 ms (3.2 ×) and ≈ 104 ms (2.9 ×)
     with word-wise unpacking, above 2.8 ×: A0 escalated. The coordinator decided to fix the
     fold in A9 with a mandatory per-batch typed kernel and to leave the scan as it is
     (decision 20), gated on a replica.
   - **The kernel replica** (scratchpad `a0rep/k5.rs`, safe Rust, the release build's baseline
     x86-64 target; Q2's shape: ≈ 10 M rows, `category` Zipf(500, 1.1) with the top category at
     19 %, an `i64` sum; batches cycled over a 64 Ki-row working set, as a just-decoded batch is
     cache resident; checked against an oracle). A persistent typed state per key slot
     (`key − base`, grown on a branch), `L` lanes per slot, `i64` sums flushed into `i128`
     before they could overflow (the `Decimal(14, 2)` bound), counts in `u32` lanes:
     - **Q2, 1 024-row batches, with per-group counts: 1.1–1.3 ns a row in quiet runs** (lanes
       1–8; minima 1.0–1.2), up to ≈ 2.0 ns in the VM's noisy runs; 0.9–1.3 ns at 8 192 rows;
       without per-group counts 1.0–1.3 ns;
     - **Q1** (one group, counts by batch length): 0.3–0.5 ns a row;
     - the pre-passes it avoids: a min/max and largest-|v| pass costs 1.35 ns a row on this
       target (no 64-bit vector min/max), so the key range comes from the growing state, and
       the overflow bound from the type (or, for `Int64`, from the batch);
     - variants that did not pay: a per-batch merge over the 500-slot span (7.4 ns a row at
       1 024 rows), `i128` lanes (2.3–4.5 ns), and the min/max pre-pass (+1.35 ns).

     **The gate (≤ 1.6 ns a row for Q2) is met**: ≈ 1.3 ns, plus ≈ 0.2 ns for the no-NULL and
     no-filter checks, gives the model's 1.5 ns.
   - **Model, recomputed** (the cost-model tables above):
     - **Q2:** executor per row 15 ms (1.5 ns), the rest as before: **94 ms (2.6 ×), 82 ms
       (2.3 ×) with word-wise unpacking**, at most 2.6 ×, so the work proceeds. The copy case
       with the measured 1.2 ns a value: 116.5 and 104.5 ms (3.2 × and 2.9 ×), so the
       move-through is what keeps Q2 under the gate. Sensitivity: kernel at 2.0 ns, +5 ms
       (2.75 ×, 2.4 ×); `next_chunk` at 0.31 µs, −12 ms.
     - **Q3:** bulk append at 1.2 ns, +0.2 ms: 50 ms (1.6 ×) and 44 ms (1.4 ×).
     - **Q1:** executor per row 6 ms (0.6 ns): 54.5 ms (5.5 ×) and 48.5 ms (4.9 ×); copy case 73.6
       and 67.6 ms.
   - **The local RSS check at 5 M lines** (`eshop-analytics --lines 5000000`, this machine):
     peak RSS **1 178 MiB** (`VmHWM`); load 849 s, compaction 7.9 s; 25 382 groups (blocks) of
     128–255 entries; warm Q1–Q3 450, 997 and 704 ms, cold 807, 847 and 849 ms; values decoded
     per row 1.00, 2.00 and 2.93, Q3's selected fraction 0.0193, `rows_bulk` 0 (today's
     counters). Linear in the lines (Phase 18's 10 M peaked at 2.3 GiB, the same slope), 50 M
     projects to **≈ 11.5 GiB, below the 12 GiB threshold**, so the run stays at 50 M (Risks),
     with a margin of about 0.5 GiB on the 16 GB machine.
   - **The ids-only kind's caveat** (review of A0, L1). On an LSM row table it does not isolate
     the row-image decode: the projected decode (`value_columns`) is not memoized in the
     cached block, while the whole-row kind's lazy decode is, so a warm whole-row pass reuses
     decoded rows the ids-only pass decodes again. The results read the pair with that caveat:
     the difference bounds the decode's share from below on warm passes.
   - **Bytes per row on disk** (review of A0, M1): `eshop-analytics` reports `order_lines`'
     run-file bytes after the compaction per line, the row tree's and every tree's
     (`LsmStatus::row_run_bytes`, `run_bytes`); `suite_analytics` also records `du -sb` of the
     database directory (`analytics-du.txt`).
   - **`CheckpointStats::runtime_orphans_deleted`** lands here (always 0), so A1's
     `frozen_orphans_are_removed_after_the_first_install` fails on an assertion.
   - **`point_values_decoded`** counts only the point path (`RunHandle::block`: point reads,
     `multi_get`, fetches), not the eager reads of scan cursors and compactions
     (`block_for_scan`), so A5's `multi_get_decodes_only_found_ids` reads only its own work.
   - **The 50 M run's memory** is rechecked on A10's code (a local 5 M-line `eshop-analytics`
     and its peak RSS, in A10's note) before `p25-analytics-50m-1`, which falls back to 25 M if
     the projection exceeds 12 GiB. The run requests `hours: 4` from the gateway (about
     85 minutes expected, the VM's 4-hour limit).
   - **A9's spec** gains the kernel ("Executor", the A9 row, the size table at 500 lines, the cut
     list's note), decision 20 and a review-log row.

2. **Item A1: the runtime orphan scan over a frozen set** (exit 6, row 22; finding H1; the ADR-0018
   amendment note).
   - **Checkpointer** (`crates/rizzdb-log/src/checkpoint.rs`): `defer_orphans(names)` adds to a
     frozen `deferred` set (`deferred_orphans()` reads it, for tests). `install` calls the scan
     after `write_manifest` returned `Ok` (which lifted any suspension) and before it returns;
     `extend_lease` calls `write_manifest` directly and does not run it. The scan marks
     `Phase::RuntimeOrphanScan`, takes the set, drops each name that is not id-named, is
     referenced by the current manifest, is stranded, or is at or above
     `min(current.next_file_id, first_id, chosen_next_file_id)`, removes the rest
     (`remove_tolerant`), then `sync_dir`, and adds the count to `runtime_orphans_deleted` and
     `deleted`. The scan is attempted once (review of A1–A2, M1): it removes up to the first
     failed remove and drops the rest, does not suspend deletions, and counts nothing when the
     `sync_dir` fails; the next recovery reports what is left. The error is swallowed, so
     `install` and `install_edit` return `Ok`. The set is never refilled at runtime.
   - **Recovery** (`recovery::finish`): it reports `orphans_kept` as before, and calls
     `defer_orphans` exactly when it wrote no manifest, saw no newer manifest and the list is
     non-empty.
   - **A checkpoint with nothing else to name** installs a copy of the current manifest while
     frozen names wait (`Checkpointer::install_for_deferred`, called from the engine's no-op
     rule; review of A1–A2, M2), so a quiet reopen's orphans go at the first checkpoint even
     without a commit. Before this fix the first install was the first checkpoint after a
     commit, or an LSM flush or compaction, and the tightened concurrent test failed about once
     in 300 tiny runs.
   - **Tests and where they are.** `crates/rizzdb-log/src/checkpoint/v2_tests.rs`:
     `frozen_orphans_are_removed_after_the_first_install`,
     `extend_lease_does_not_run_the_deferred_scan`, `deferred_scan_rechecks_each_name` (a
     referenced name, one above the bound and one not id-named are dropped undeleted; a stranded
     id is always at or above `first_id`, so the bound covers it), `deferred_scan_survives_a_failed_install`,
     `deferred_scan_keeps_names_after_a_failed_remove` (`install`'s `Ok` and the swapped
     version), `deferred_scan_runs_once`. `crates/rizzdb-log/tests/recovery_v2.rs`:
     `quiet_reopen_defers_its_orphans_to_the_first_install`,
     `deferred_scan_waits_when_a_newer_manifest_was_seen` (here rather than in `v2_tests.rs`:
     the newer-manifest rule is recovery's) and `crash_during_the_runtime_orphan_scan` (a crash
     at every operation of the first checkpoint after a quiet reopen, two seeds: the next
     recovery opens with the committed state). `crates/rizzdb-txn/tests/lsm.rs`:
     `retired_compaction_inputs_are_deleted_at_the_first_install_after_a_quiet_reopen` (the
     rewritten row-22 test; it fails on its assertion at the parent commit),
     `runtime_orphan_scan_spares_runs_a_reader_holds` (a planted orphan below the lease; a stream
     holds the chosen root across the first install, a compaction merging both trees' level-0
     runs, which keeps the retired inputs while the stream lives and deletes them after),
     `deferred_scan_runs_at_an_lsm_install` (a flush is the first install; here rather than in
     `v2_tests.rs`, which has no LSM components), and
     `checkpoints_flushes_and_compactions_run_concurrently`, which again requires that no frozen
     orphan survives the next install (`assert_no_kept_orphan_survives`). The `v2_tests.rs`
     tests use `defer_orphans`, new in this item, so at the parent commit they fail to compile;
     the `tests/lsm.rs` test is the assertion-level "fails before".
3. **Item A2: `facet_plan` measured; the trim rule does not fire** (exit 6, row 27(a); findings
   M14, L7). `rizzdb-experiment facet-plan --ops N [--rounds K]` (`eshop::facet_plan_measure`,
   local only): the e-shop at 200 000 products on `SimVfs`, one read-only transaction,
   `facet_counts_filtered` in `facet_global`'s shape (one counted position, `color`, no filter)
   over the seven-position `products_facets` and over a one-position `products_color` index
   created for the measurement (both answer the same counts, checked), and `facet_plan` alone
   (`Txn::facet_plan_only`, `#[doc(hidden)]`, measurement only). 20 000 operations per case and
   round, 7 rounds interleaved, medians, release build:

   | Run | whole, 7 / 1 positions | `facet_plan`, 7 / 1 | `D` | `P` | Rule |
   | --- | --- | --- | --- | --- | --- |
   | seed 1 | 3.08 / 3.02 µs | 0.64 / 0.55 µs | +60 ns | +86 ns | `P` < 1 µs: does not fire |
   | seed 2 | 3.58 / 3.96 µs | 0.93 / 0.70 µs | −385 ns | +232 ns | `D` ≤ 0: does not fire |

   - **The trim does not land**, so there is no allocation test. `facet_plan` itself costs
     0.55–0.93 µs locally, of which the seven positions add 0.09–0.23 µs: far below the
     gateway's 4.7 µs gap (34.4 → 39.1 µs). The whole local operation (3–4 µs) is also an order
     below the gateway's paced p50 (the e-shop's operation adds a `begin_read_only` per
     operation and runs under the paced load), so the gap does not reproduce locally.
   - **Row 27(a)** is read on the gateway as exit 6 says: closed if post's paced `facet_global`
     p50 is ≤ 37.8 µs on the same kernel; otherwise it stays open for Phase 27 with this
     breakdown and, since the rule did not fire, is re-deferred to P3's query engine (D3).
   - **The 1 % profile** (A2's second part) waits for `p25-pre-1..3`'s repeat of the 1 % row
     lookup point (exit 6): it runs only if their median is above 16.74 ms.

4. **Item A3: the encodings** (`crates/rizzdb-lsm/src/encoding.rs`, a pure module; exit 1).
   - **What it holds:** `Encoding` (RLE's byte 6 is refused as G6 until item A8), `Checked`,
     `PackedU64` (key chunks: `encode`, `structural`, `full`, `get` with checked addition, and
     `gallop`, a galloping lower bound for the sorted sequences), `ValueChunk` (`structural`,
     `full`, `check_zone`, `get`, `decode_range`, `gather`, `select`, the validity rank of one
     `u32` per 512 slots), `FusedCheck` (`new`, `alive`, `complete`, `finish`), `encode_slot`,
     and `candidate_lengths` (test support).
   - **G13 at the full check.** `ValueChunk::full(bytes, spec, puts)` has no zone, so it checks
     G6–G12 and the fold's per-chunk rules; `check_zone(zone)` checks G13 against the
     directory's zone (item A5's cache insert calls both). The fused `finish` checks G13 from its
     folded minimum, maximum and NULLs, PLAIN Text and Json exempt (R4-M4).
   - **The fold** keeps FOR deltas' extremes, FLOAT and BOOL extremes, DICT code use (with the
     extremes taken from the used entries), and the NULL count. G9 is checked per decoded value
     (each pair of offsets), so a completed fold covers every pair; `finish` adds the offsets'
     canonical FOR. RLE's last-run fields come with item A8. `finish` on an incomplete fold is
     an error (`fused check incomplete`); `complete()` tells the caller first.
   - **Values out:** typed into the output `Column` (`Int64`, `Float64` and `Bool` vectors
     directly; Text and Json through `Column::push`, so a Text slot decodes to `ColumnVec::Text`).
     `select` evaluates per decoded value (per-entry DICT is A7's).
   - **Tests** (`crates/rizzdb-lsm/src/encoding/tests.rs`): `round_trip_every_encoding` (seven
     types, NULL patterns, `q = 0`, with the full check, `check_zone` and a fold over slices of
     1, 7 and the rest), `random_access_equals_decode`, `gather_equals_decode_then_gather`,
     `select_equals_matches_on_values`, `writer_chooses_the_smallest_encoding`,
     `structural_check_bounds_every_access` (random bytes) and
     `structural_check_bounds_every_mutated_access` (valid chunks with one byte changed, the
     CRC recomputed), `structural_reads_use_checked_addition`,
     `gather_only_read_trusts_the_base_under_the_crc`, `check_modes` (G1, G6–G9, G11–G14 by
     mode; G10 is A8's) and `golden_bytes_per_encoding` (FOR, FOR with NULLs, `q = 0`, FLOAT,
     BOOL, DICT `I64` and Text, PLAIN Text and Json, by hand).

5. **Item A4: run format 2** (`crates/rizzdb-lsm/src/group.rs`, new; `run.rs`, `colblock.rs`,
   `compact.rs`; `rizzdb-txn`'s `LsmConfig` and the interim scan; generation A in `rizzdb-log`).
   - **Groups are the run's blocks.** A format-2 run keeps the 13b layout: one index entry per
     group (`last_key`, `last_ts`, offset, length), `block_count` groups, and the directory block
     where Phase 15's zone block was (footer bytes 24–28). So every reader of blocks (point reads,
     `multi_get`, `RunCursor`, `MergeCursor`) works on groups unchanged. Until item A5's chunk
     cache, a group is cached decoded whole (`Block::decode_group`: `CheckedGroup`, every slot
     decoded with every check, rows materialized on first access, charged at decode), and the
     interim scan reads it raw (`RunHandle::read_raw` → `RawGroup`, whole slots per group:
     `decode_keys`, `decode_column`). `merge_all`'s adaptation is that interim scan: colscan's
     types changed from `RawColumnBlock` to `RawGroup` and nothing else, so it decodes whole slots
     per group with no per-scan `FusedCheck` (R3-L5).
   - **The checks.** Open: G0 (header byte 17 = 1 under a column format is "G0: format 1 column
     run"), G2 per entry and against its neighbour and index entry, G1's group length = Σ
     `chunk_len`, `Σ entries = props.entries` and `Σ distinct − continues = props.distinct_keys`;
     the 13b check `props.entries ≤ blocks × MAX_BLOCK_ENTRIES` stays for entries runs only.
     Decode: G3–G5 in `RawGroup::decode_keys` (and G4 across groups, a continuation included, by
     the index bounds of `RunHandle::check_keys`), the chunk rules through `crate::encoding`, and
     G13/G15 for zones at every decode: `decode_column` completes a fused check over the whole
     chunk with the directory's zone (PLAIN Text and Json through `check_zone`).
   - **`clean` with continuation flags** (a clarification): a group whose counts are equal but
     that continues or is continued is not clean, since G2 says "`clean` excludes `continues` and
     `continued`" (such a group has a kinds chunk). So `clean` is set iff `distinct = entries =
     puts` and neither flag is set.
   - **Phase 16 widths inside a sequence** (a clarification): a group's puts have one slot count,
     as Phase 15's blocks did. A put of another width closes the group: at a sequence boundary as
     an ordinary close, and inside a sequence (versions of one row written before and after an
     `ADD COLUMN`) with the continuation flags, like the hard cap.
   - **Writer and bounds.** `RunOptions` has `group_entries`, `group_bytes` and
     `max_group_entries` in place of `max_block_entries` and `column_block_bytes`; `RunWriter::new`
     refuses a bound outside `[group_entries, 2^20]` before creating the file. `LsmConfig` has
     `group_entries: [4 096, 65 536]`, `group_bytes: [64 KiB, 512 KiB]` and `max_group_entries:
     2^20` (tiny `[16, 64]`, `[1 KiB, 4 KiB]`, 128), and `LsmConfig::validate` (called by
     `Engine::create` and `Engine::open`) refuses an engine with `max_group_entries` below the
     deep target or above 2^20. Flushes, spills and backfills use the shallow bounds;
     `Compaction::with_format` takes both and picks the deep ones for an output level ≥ 1. The
     debug check of the directory runs in `GroupBuilder::finish` (every group re-decoded and
     checked against its entry), not in `RunWriter::finish`.
   - **The estimate on the bench's schemas** (`estimate_closes_groups_deterministically`, with
     the bench's value generators replicated): `order_lines` shallow 4 096, deep 39 939 (spec ≈
     38 500; ≈ 250 groups at 10 M lines); `sel_col` shallow 1 926 and deep 15 086 (spec ≈ 1 830
     and 14 600–14 900: the replica's `sel` and `f` are a little narrower than the spec's
     assumption).
   - **Generation A:** `MANIFEST_V6_MAGIC`; a v5 manifest is refused with `Unsupported` ("manifest
     v5, a database written before Phase 25a"), nothing deleted; v7 and newer are refused as a
     newer binary's. The WAL segment and the payload formats are unchanged.
     `refuses_older_generation` takes an optional segment format.
   - **Crash campaign:** the spec asks for none at A4, so a 300-run local `release-checked`
     campaign was run (`crash --rows 300 --iterations 2`, seeds 1000–1049 × reference, LSM and
     column-primary storage × 0 % and 50 % async): 300 passed, 0 failed.
   - **Not done in A4 (for the review):** compaction copying by index (`Column::push_from`
     without `Row`s) and its test `compaction_copies_values_without_rows`: compactions still copy
     through the materialized rows of the cached group, as Phase 15 blocks did. Also
     `run_cursor_holds_one_group` (the memory bound by the counting allocator): a cursor holds one
     `Block`, which is one group, but no allocator test was written. **Coordinator (review of
     A3–A4, M3): both move to A5 and are required there, before A6b's crash campaign.**
     Until A5, two stated properties did not hold: the compaction's ≈ 20 MB bound ("Row
     cursors over format 2"), since a cursor's `Block` held the group with its rows
     materialized, and cache isolation, since `RunCursor` inserted every compaction input
     group into the block cache (`block_for_scan`). **Both hold since item A5** (note 6): a
     compaction copies by index and builds no row, a cursor holds one decoded group
     (`run_cursor_holds_one_group`: its peak live heap is one group's), so the ≈ 20 MB bound
     at the defaults stands; and compaction and GC inputs read without the cache
     (`compaction_inputs_do_not_fill_the_cache`).
   - **Decision (review of A3–A4, M2; coordinator): the width-change fragmentation is
     deferred.** The format is unchanged in Phase 25a: a put of another width still closes its
     group (a continuation inside a sequence). The scenario and its consequence, that
     `continued` no longer implies a full group, are in Known limits, for items A5 and A6a.
   - **Review fixes of A3–A4.** The estimate keeps running extremes of the sequences and
     timestamps, so it costs O(slots) a call instead of a fold over the group's entries
     (H1): 262 144 one-version entries at the deep bounds took 6.46 s to write (13.67 s with
     `RunWriter::bytes` per entry, as a compaction calls it) and take 0.115 s (0.112 s) after,
     release, with unchanged goldens; debug builds count the estimate's work
     (`GroupBuilder::estimate_work`, `group_estimate_is_constant_per_entry`). G2 refuses a
     continued last group (M1). The cache path's `CheckedGroup::check` decodes the key chunks
     with `PackedU64::full` (`RawGroup::decode_keys_full`; the scan's `decode_keys` stays
     structural; L2). The span checks of G2 and `GroupMeta::dense` use checked arithmetic
     (L5). A `FusedCheck` moves its next expected slot only after a slice has been folded
     whole, and a slice that fails abandons it (L6). `small_column_blocks` in the engine
     tests sets `max_group_entries` to 16 (L7). On its own that produced no continuation:
     counted at `GroupBuilder::finish`, the column model differential and the crash tests
     using the helper (`checkpoint.rs`, `lsm_campaign.rs`, `lsm_storage.rs`) write no row
     with more than 16 versions into one run, since without a reader the flush keeps one
     version per row. So `a_column_compaction_of_a_continued_sequence_crashed_at_every_operation`
     (`lsm_campaign.rs`) pins a reader through two flushes, writes 40 versions of one row
     (continued at 16) and crashes the compaction at each of its 21 operations. The bench's
     `crash` loop keeps its own bounds (standard groups; its seeds are tuned), so the local
     300-run campaign after these fixes (seeds 1000–1049 × reference, LSM and column-primary
     storage × 0 % and 50 % async, `release-checked`) ran the same workload as A4's: 300
     passed, 0 failed. `CheckedGroup::recomputed_meta` (test support)
     is the directory oracle of `no_group_exceeds_max_group_entries` and
     `directory_is_exact_after_flush_compaction_and_spill`; `Engine::lsm_row_runs` (test only)
     hands the latter the row tree's runs.
   - **Tests:** `crates/rizzdb-lsm/tests/row_groups.rs` (`groups_split_between_sequences`,
     `a_hot_sequence_stays_in_one_group`, `a_sequence_above_the_bound_continues`,
     `continuation_starts_when_the_group_reaches_the_bound`, `tiny_settings_continue_at_128`,
     `max_group_entries_below_the_deep_target_is_refused`, `no_group_exceeds_max_group_entries`
     with the directory recomputed from every group's chunks, `estimate_closes_groups_deterministically`,
     `row_group_golden_bytes` (the directory of a clean group, a continued one with a tombstone
     and its continuation, by hand), `format_1_column_run_is_corrupt_under_v6`,
     `group_rules_reject` (G1, G2 ×7, G3, G4, G5, G13 by the directory's zone; with the review
     of A3–A4: the continuation pairing ×2, a continued last group, G13 for a PLAIN Text slot,
     G14, G7 on a key chunk on the cache path), `open_checks_reject_the_sums`,
     `a_full_span_does_not_overflow`, `group_estimate_is_constant_per_entry`);
     `crates/rizzdb-txn/tests/column_tables.rs`
     (`deep_rewrites_use_the_deep_target_and_trivial_moves_keep_shallow_groups`,
     `max_group_entries_below_the_deep_target_is_refused`); `crates/rizzdb-txn/tests/recovery_v2.rs`
     (`manifest_v5_is_refused_and_nothing_deleted`, `manifest_v7_is_refused`). The Phase 15
     column-block tests that tested format 1 only were removed with it; the shared zone and
     packing tests stay. The existing scan, column-table and run tests pass through format 2.

6. **Item A5: the chunk cache, point reads and fetches** (`crates/rizzdb-lsm/src/cache.rs`,
   `group.rs`, `run.rs`, `compact.rs`; exit 2's point and fetch counters; findings L2, M3, M4,
   R2-H2, R2-M3, R4-L5).
   - **The cache** holds entries blocks and, for format 2, checked chunks (`CheckedChunk`:
     `Keys(PackedU64)`, `Kinds(PutBits)` with its rank, `Slot(ValueChunk)`), keyed by `(file,
     offset, part)` (part 0 an entries block, `1 + chunk index` a chunk; a group's parts share a
     shard). A chunk's charge is fixed at insert: the struct plus its encoded bytes, plus 4
     bytes per 512 entries or puts of rank (`chunk_charge_matches_its_allocation`: within the
     two `Arc` headers, ≤ 64 bytes, of the measured allocation for every variant). No decoded
     group is cached any more.
   - **`RunHandle`:** `chunk(g, c)` (get, else read, fully checked and inserted),
     `chunk_for_scan(g, c)` (peek, else read structurally, never inserted) and, in debug builds,
     `read_chunk_unaccounted`. A chunk read checks its rules: G3 on the sequences; G4 on the
     timestamps (the extremes; within a sequence against the sequences chunk, read for itself
     and not counted, when `distinct < entries`; the last against the index; across a
     continuation against the previous group's last); G5 and the padding on the kinds; G6–G13
     on a slot (`ValueChunk::full` and `check_zone` when inserted). `CacheStats::chunks_read`
     counts the point path's chunk reads, hits included; `column_values_decoded` (the engine's
     `point_values_decoded`) now counts one per value handed out.
   - **Point reads and fetches** (`get`, `get_sorted`): the index search on `(s, T)` names the
     group holding `s`'s first entry at or below `T`, so a continued sequence needs no explicit
     step into the next group (R2-M3's result, by the index's `last_key` and `last_ts`). Per
     touched group the chunks are held while it serves its keys and dropped at the next group
     (R2-H2). Positions: `s − first_seq` in a dense group (in debug builds its sequences chunk is
     read once per touched group, unaccounted: G15); else galloping from the previous key's
     position when `k_g < distinct / 16` or `k_g = 1`, otherwise one linear pass over the
     decoded sequences (M4; `FetchSearch` forces either way for tests). A clean group with
     `max_ts ≤ T` reads no timestamps and no kinds. **Clarification** (amended, review of A5,
     8): a read that reports its version's timestamp (`RunHandle::get`, `get_sorted` without
     `slots`, so `Projection::Rows`) still reads the timestamps of such a group unless
     `min_ts = max_ts`. A read that drops it reads none: `RunHandle::get_value` (through
     `Levels::get_value` and `point_read_value`), which `TableReader::get` and `get_by_key`
     now use, and a projected read (`Projection::Columns`), which reports the group's `max_ts`
     in its place (documented on `multi_point_read_projected`). A non-clean group's kinds give put or tombstone and the put index (the rank).
     Values come from `ValueChunk::get`; a slot at or beyond the group's reads as absent (the
     default), as before.
   - **Cursors** (coordinator, after the review of A3–A4 M3). A run cursor over format 2 has
     two modes:
     - **isolated** (`RunCursor::seek_isolated`; every cursor of `MergeCursor::over_runs`:
       compaction and GC inputs, and the backfill's spill merge): it reads its group from the
       file in one read, checks it whole and neither looks it up nor inserts it. It does not
       peek the chunk cache: it needs every chunk of its group, and a partly cached group would
       need a second assembly path. Its entries expose the group's columns and the put index
       (`EntryRef::columns`); a compaction copies them with `RunWriter::push_columns` /
       `GroupBuilder::push_columns` (`Column::push_from`; the `data_bytes` property from
       `value_len` per value), so no `Row` is built (`rows_materialized`, a test counter, stays
       0);
     - **row reads** (`RunCursor::seek`: `LsmRowScan`, the debug order check): the group is
       built from the cached checked chunks (`chunk`, not counted in `chunks_read`). Only the
       row keys are unpacked (`PackedU64::to_vec`, one sequential pass: 8 bytes an entry); the
       timestamps, kinds and slots are read in place from the cached chunks, and the cursor
       builds its current entry's row on first use and drops it at the next move (review of
       A5, 3: `row_read_cursor_holds_17_bytes_an_entry` measures 8.01 bytes an entry over a
       group of 65 536, within the spec's 17). A value of a fully checked chunk always reads,
       so the build `expect`s it with that invariant, as `EntryRef::value` does for a group
       checked whole (review of A5, 7: no error is read as NULL or as a tombstone).
     - **`Levels::versions`** (GC's `retained_values`) reads a format-2 run by the point path,
       `RunHandle::versions_of` (review of A5, 2): the key's first entry at its computed or
       galloped position, its entries read in place, into each group it continues into; no
       cursor and no group rebuilt per key (`versions_read_the_point_path`: 6 chunks a key for
       groups of 64 and of 4 096 alike).

     A first draft read every cursor's group from the file. Row reads then decoded and checked
     a whole group at every seek, so `workload_matches_the_shadow_oracle` under
     `RIZZDB_STORAGE=column` slowed from ≈ 5 s to 48–136 s and missed its coverage in 60 s
     (the DoD's column run). With the two modes it took 5–11.5 s; with the versions point
     path and the in-place row-read cursors (review of A5, 2 and 3) it takes 5.0, 6.1, 6.4,
     7.2 and 8.1 s locally (median 6.4 s) against 7.1, 5.3, 6.1, 5.1, 6.1 and 5.8 s on the
     parent `5b2cc11` (median 6.0 s), measured back to back. `EntryRef::value` is now a method. `read_raw` (the interim scan) always reads
     the file. Entries runs are unchanged.
   - **Measured:** `cold_column_table_fits_the_cache_at_encoded_size` holds 1 M `sel_col` rows
     in 67 deep groups: the lookup chunks 4.17 MB (bound 8 MiB, estimate ≈ 4.1 MB) and all
     chunks 33.3 MB (bound 48 MiB, estimate ≈ 34 MB). `run_cursor_holds_one_group`: a cursor
     over 22 groups peaks at 195.7 KB live against one group's 195.2 KB.
   - **Tests:** `crates/rizzdb-lsm/tests/chunk_reads.rs` (new):
     `point_read_on_a_clean_group_reads_no_timestamps`, `point_read_reads_the_needed_chunks_only`,
     `fetch_equals_the_scan_oracle` (property, continued sequences, whole and projected, under
     each `FetchSearch`), `galloping_and_linear_fetch_agree`,
     `fetch_reads_at_most_three_chunks_per_touched_group` (deep and shallow layouts; exactly 3
     where an id is found), `dense_fetch_reads_no_sequences_chunk`,
     `compaction_copies_values_without_rows`, `compaction_and_gc_copy_a_continued_sequence`,
     `compaction_inputs_do_not_fill_the_cache` (with an L0 plan over a non-empty level 1,
     review of A5, 4); review of A5: `compaction_outputs_pass_the_chunk_rules` (1),
     `versions_read_the_point_path` (2), `untimed_point_read_reads_no_timestamps` (8),
     `dropping_a_run_evicts_its_chunks` (6); `block_charge.rs`:
     `chunk_charge_matches_its_allocation` (a group of 65 536 entries, slack ≤ 48 bytes, review
     of A5, 5), `run_cursor_holds_one_group`, `row_read_cursor_holds_17_bytes_an_entry` (3);
     `row_groups.rs`: `cold_column_table_fits_the_cache_at_encoded_size`,
     `chunk_reads_check_every_rule` (1);
     `crates/rizzdb-txn/tests/column_tables.rs`: `multi_get_decodes_only_found_ids` (fails
     before: 9 ids decoded whole groups), `rowid_range_across_a_continuation`.
   - **Also fixed:** `filtered_counts_over_an_index_built_online` (`crates/rizzdb-txn/tests/
     facets.rs`) hung when its main closure panicked (a `wait_for_index` timeout under load in
     the A3–A4 review DoD): the writer thread looped forever and the scope waited. A drop guard
     now sets the stop flag, so the panic fails the test (checked with a planted failure: it
     fails in 0.4 s). The 60 s bound is unchanged.
   - **Crash campaign** (the read and compaction paths changed): 300 local `release-checked`
     runs at `10f5d1e` (`crash --rows 300 --iterations 2`, seeds 1000–1049 × reference, LSM and
     column-primary storage × 0 % and 50 % async): 300 passed, 0 failed. Rerun after the
     review of A5 at `67650f3`: 300 passed, 0 failed.
   - **Two bench tests followed the read path's change** (found by the DoD):
     - `handover_builds_stream_within_two_chunks` (under `RIZZDB_STORAGE=column`): the
       `rizzdb-memory build-transient` self-test warmed the cache so that the scan's blocks were
       not counted in a build's transient. A format-2 cursor now holds its decoded group
       outside the cache, by design ("Row cursors over format 2"), so the bound gains a
       measured term (tightened, review of A5, 10): the cursors a merge holds (one per level-0
       run and one per non-empty deeper level) times the largest peak a real `RunCursor::seek`
       walk over one run reached, every row touched, its chunks already cached; 0 for entries
       runs. At 25 000 and 100 000 rows the term is 38 and 77 KiB, the builds' transients 276
       and 284 KiB (projection) and 200 and 205 KiB (index), within bounds and flat.
     - `crashes_in_every_build_step`: the column storage's operation counts moved, and seed 23
       left the flag step without a halt (the sweep is sensitive to them). A first fix moved to
       seed 24; the review rejected seed hopping (review of A5, 9). Now
       `build_crash_points` seeds the workload's interleaving with `seed` alone (`seed ^ k` only
       picks the crash's survivors), so every run is the same up to its halt, and follows every
       step that enters a phase with a commit, so the flag step (no I/O of its own) holds
       operations too. The test runs seed 23 again (`RIZZDB_SEED` overrides) and asserts every
       step and the flag (scan 1 238, install 72, flag 5, validation 13, `IndexReady` 7); seeds
       23 to 28 all pass, and seed 23 under `RIZZDB_LSM_TINY=1`.

7. **Item A6a: the scan core** (`crates/rizzdb-txn/src/lsm/colscan.rs`; the oracle in
   `colscan/merge_all.rs`; exit 2).
   - **Structure.** `LsmColumnScan` keeps three source kinds: memtables and entries-format
     runs (row-primary tables), always merged per entry, and format-2 runs (one per level-0
     run, one per deeper level), each at a group boundary (its head the directory's
     `first_seq`, nothing read) or in a loaded group. Each step of `next_chunk` takes the
     smallest head and routes it to exactly one path, each its own method and counter:
     `merge` (step 5), `try_skip` (step 3), and `slice` (step 4) with its three cases,
     excluded, bulk and local. `continued_head` is step 1's continuation rule (the last
     sequence of a `continued` group, the first of a `continues` one, including a group whose
     first sequence is also its last). Dense groups read no sequences chunk (positions
     `seq − first_seq`; in debug builds their sequences chunk is read unaccounted, G15).
   - **The merge** decides by the newest entry `≤ T` across the holders. A format-2 winner
     reserves its output row (a NULL placeholder in each output column, constants pushed at
     once) and its put index waits in the source's group; `flush` gathers the group's waiting
     puts with one `ValueChunk::gather` per output slot and writes them in place with the new
     `Column::set_from` (typed, no `Value`), when the source leaves the group (`settle`, or
     before a continuation moves on) and at the chunk's end. **Deviation:** a continued
     sequence's winner found in a group the source then leaves is *captured* (gathered typed
     into one-row columns) instead of waiting, since its group is released before the
     cross-source decision. A first draft dropped a non-put winner (a tombstone or an
     excluded put) at that point; `continued_last_sequence_at_max_1_over_one_source` covers it.
   - **Bulk and local emission in A6a** (A7 owns late materialization's 1/8 rules): a bulk
     slice evaluates the filter by `select` over its contiguous put range, a local slice
     gathers its candidates' filter values and tests them; the kept puts are then gathered
     for each output slot. Phase 16 constants (a dropped slot reads NULL, a slot at or beyond
     the group's its default) are pushed as values and decide the filter for the whole group.
   - **Checks:** values are checked as they are handed out (structural chunks through
     `chunk_for_scan`, which peeks the cache and never fills it). The fused check is A6b's.
     Debug builds run `check_skipped` (a skipped group's filter values, read unaccounted) and
     the dense-group G15 read; there is no separate `check_bulk` (a bulk slice's premise,
     `clean ∧ max_ts ≤ T`, is the directory's, checked against the chunks when they are read).
   - **Counters:** `groups_total` at creation; `groups_loaded`, `groups_skipped`,
     `rows_skipped` (a skipped group's `distinct`, an excluded slice's sequences),
     `groups_bulk`/`rows_bulk`, `groups_local`/`rows_local` (a group counted once however many
     slices), `rows_merged`, `rows_examined` (their sum, asserted by every counter test),
     `rows_emitted`, `chunks_read`, `values_decoded`, `values_boxed` (0 for format-2 cells),
     `mem_values`, `filter_evaluations`. `RunHandle::chunk_for_scan` no longer counts in
     `CacheStats::chunks_read` (the point path's counter, as its documentation says).
   - **The oracle and the contract.** The Phase 15 scan is `MergeAllScan`, built by
     `LsmColumnScan::merge_all`; `rizzdb_txn::testing::with_merge_all_scan` runs a closure's
     scans on it. `scan_counters_on_todays_merge` (column_tables.rs) now runs on it. The
     `ChunkedRead` documentation (`table.rs`) carries the amended contract.
   - **Tests** (`crates/rizzdb-txn/src/lsm/colscan_tests.rs`, a module of `lsm::tests` for its
     fixture): `scan_equals_merge_all` (property, 16 cases × 40 steps: inserts, updates,
     deletes, delete and reinsert, hot rows continued at `max_group_entries`, freezes,
     flushes, level-0 compactions, GC prunes; at three snapshots per step, three column sets,
     four filters and chunk sizes 1, 2, 3, 7 and 1 000, the scan equals the reference's row
     scan and the LSM's own row scan, `merge_all` equals it too, and the chunk contract holds:
     `more`, `examined_through` a valid overlay point, at most `max` rows),
     `compacted_table_scans_without_merge`, `memtable_entry_inside_a_deep_group_merges_one_row`
     (with `typed_merge_builds_no_value_per_run_cell`'s `values_boxed = 0`),
     `zone_excluded_isolated_group_reads_no_chunk` (with `skipped_group_is_one_unit`),
     `zone_excluded_group_with_an_older_overlap_is_merged`,
     `versions_above_the_snapshot_resolve_locally`, `tombstones_in_an_isolated_group_hide_rows`,
     `continued_sequence_is_merged_across_groups`,
     `continued_last_sequence_at_max_1_over_one_source`, `dense_group_reads_no_sequences_chunk`,
     `non_dense_clean_group_reads_its_sequences`,
     `excluded_slice_reads_no_filter_chunk_and_counts_sequences` (finding L1 and R2-L6 in one
     test), `row_primary_lsm_table_merges_every_entry`, `debug_checks_move_no_counter`;
     `counters_sum_to_rows_examined` is asserted in every counter test. `crates/rizzdb-txn/
     tests/column_scan.rs`: `own_writes_over_bulk_slices`,
     `dropped_and_added_slots_skip_as_constants`, `scan_memory_is_bounded_with_tiny_groups`
     (the A6a case: 21 sources, tiny groups, 8 slots, chunks of 16; the heap the stream holds
     between batches, sampled with `stats_alloc` after each batch, at most 9 108 bytes against
     the limit 153 450; `rizzdb-txn` gains `stats_alloc` as a dev-dependency, since unsafe code
     stays confined to `peak.rs`). The bench's `eshop` tests asserted today's merge (every
     sequence merged); they now assert the compacted table's bulk slices (nothing merged, no
     run cell boxed, Q3's values decoded `n + 3 × kept`) and the paths' sum identity.
   - **Mutation check** (each applied alone, the scan tests run): bulk without `max_ts ≤ T`;
     local deciding by an older entry; a skip that ignores `b`; a slice not bounded at `b`;
     no continuation rule; a lost non-put winner at a continuation; no flush; the zone ignored;
     a slice past `max` units; a continued group's slice past its last sequence; the merge
     taking an older entry; a wrong dense position: each fails at least one test.
   - **Crash campaign** (the read path changed): 300 local `release-checked` runs at `ff47611`
     (`crash --rows 300 --iterations 2`, seeds 1000–1049 × reference, LSM and column-primary
     storage × 0 % and 50 % async): 300 passed, 0 failed.
   - **Observed, not caused by A6a, and fixed (review of A6a, 5):**
     `representations_load_after_crash` (differential.rs, an LSM table) sometimes ran for
     minutes (545 s and 905 s in the DoD): after the simulated halt every device operation
     fails, so a commit stalled on a flush that cannot succeed waited `stall_timeout` (60 s,
     the real clock) per commit. It was pre-existing: 4 of 30 runs above 20 s on the parent
     `d386939`, 2 of 30 with this item's scan replaced by the Phase 15 merge. The fix (the
     coordinator's root cause and patch): `admit_storage` returns `Poisoned` at once inside
     its stall loop when the engine is poisoned (its commit section would fail the commit
     with `Poisoned` anyway; test `a_stalled_commit_of_a_poisoned_engine_fails_at_once`,
     which fails before), and the crash suites `representations_load_after_crash` and
     `projections_rebuild_after_crash` run with a 50 ms `stall_timeout` (`crash_config`), as
     a commit after the halt is not durable either way. The two reproducers
     (`RIZZDB_SEED=3991809560650445925`, not poisoned; `18430923578672164719`, poisoned) now
     take 0.04–0.27 s; 20 runs each with and without `RIZZDB_LSM_TINY=1`: none above 6 s.
   - **After the review of A6a:** the DoD and the column run at `01560a3` pass, except one
     pre-existing, seed-dependent failure of `a_banded_index_equals_single_indexes_over_derived_columns`
     in the column run (`facet_cross_check.rs`, seed `8670737701857386876`): its vacuity
     check "prunes without snapshots" found none, on the reference, LSM and column storages
     alike (1 of 40 random-seed runs locally); it does not involve the scan. The 300-run
     campaign at `01560a3`: 300 passed, 0 failed.

8. **Item A6b: fused checks, the memory bound, the stream's move-through and bulk append**
   (`crates/rizzdb-txn/src/lsm/colscan.rs`, `batch_stream.rs`; `crates/rizzdb-core/src/batch.rs`;
   `crates/rizzdb-lsm/src/group.rs`, `run.rs`).
   - **Fused checks in the scan.** Each slot chunk of a loaded group carries a `Fold`: a chunk
     read from the file (structural) holds its `FusedCheck`; a chunk peeked from the cache
     (`Checked::Full`) holds the put its next contiguous decode must start at. `emit_puts` reads
     a bulk slice without a filter with `decode_range` over the slice's contiguous puts (in
     place of A6a's gather) and a bulk slice's filter with `select`, both through `folded`,
     which passes the slot's check and, at the slice that ends the chunk, calls `finish` with
     the directory's zone (`values_checked_fused += puts`; an error is `StorageCorrupted`), or
     for a cached chunk counts `values_checked_cached += puts`. Gathers (merge winners, local
     candidates, a filter's kept rows), excluded slices and merges leave a gap. **Deviation
     (equivalent):** a gather does not abandon the check by itself; the next contiguous slice
     meets the gap (`FusedCheck::begin` abandons it), or the group ends with the check
     incomplete. Either way a check that did not complete counts once in `fused_abandoned`,
     when the source leaves the group (`GroupSource::next_group` returns the count) or the scan
     drops. `chunks_checked_structural` and `crc_bytes` count the scan's chunk reads from the
     file (`RunHandle::chunk_for_scan_read` says whether the chunk was read or peeked). The
     sequences chunk that `read_chunk` reads for itself to check a non-dense group's
     timestamps is not counted (A5's read path, unchanged), so `crc_bytes` understates the
     CRC work by that read (review of A6b, 4e).
   - **For A7** (review of A6b, 4f): a DICT chunk's sorted entries (G8) are verified only at
     `finish`, after its last slice; until then nothing may rely on the order (a per-entry
     `select` that binary-searches the dictionary must still be correct on unsorted entries,
     or wait for the check).
   - **`Column::append`** as specified, with the A6a lesson on `Dict` NULL slots: the direct
     code copy requires every **valid** slot's code below `dict.len()` (a NULL slot's junk code
     is copied as is), and the per-value path is `push(&src.get(j))`, which reads validity first.
     `collect` (`scan_table_columns`) appends whole batches with it.
   - **`BatchStream::pull`.** A column chunk with no own write in range (the next unmerged own
     write's `RowId` above its `examined_through`; `None` only qualifies with nothing left)
     moves through when `current` is empty and it holds at least `max(1, stream_batch_rows / 8)`
     rows: it is pushed to `ready` as the next batch, and only a chunk above `stream_batch_rows`
     is split (its parts copied with `append`). Otherwise it is appended column by column up to
     `stream_batch_rows` a batch. A chunk with an own write in range, and every row chunk, keeps
     the per-row path. So Q1 and Q2's 1 024-row chunks reach the executor as 1 024-row batches,
     as the cost model has it.
   - **`GroupBuilder::last_sequence_bytes`:** `L`, the last sequence's bytes as the estimate
     counts them at the group's current widths (its entries' keys and kinds bits, its puts'
     values and validity), from a snapshot of the running counts taken when the sequence's first
     entry is pushed (O(slots) per sequence). `last_sequence_bytes_is_the_estimate_of_the_last_sequence`
     (`row_groups.rs`) checks it against the estimate's growth.
   - **Tests.** `fused_check_folds_contiguous_slices` (`encoding/tests.rs`: every type, narrow
     and wide, with and without NULLs, over 2 100 slots; slices of 1, 7 and 1 024 by
     `decode_range`, `select` and both alternating, equal to the full check and the decoded
     values; a gap abandons; planted G7 base, width and padding, G8 use, sort and code width, G9
     and G13 (a loose zone, a wrong NULL count) fail the fold at every slice size and the full
     check with the same rule. G10 is A8's. **Deviation:** G9 is folded per value, so planted
     decreasing offsets fail the slice that reaches them, not `finish`).
     `colscan_tests.rs`, on one dense group of 3 000 entries (three `next_chunk` calls at the
     default `work_batch`), the run file rewritten on the fixture's `SimVfs`
     (`Fixture::sim`, `RunHandle::chunk_offset`, test support):
     `scan_fuses_the_check_across_slices` (a sound table completes both slots' checks; a
     non-minimal FOR base returns two `Ok` chunks, then G7; G13 by a lowered maximum under a
     valid CRC; G8 by unused DICT entries; G7 in the filter column through `select`; a gathered
     DICT chunk with unused entries: no error, `fused_abandoned = 1`, the filter's 3 000 values
     checked), `scan_rejects_a_chunk_that_fails_its_crc` (structural mode),
     `cache_insert_runs_the_full_check` (full mode: a point read of the planted G7 fails),
     `dropped_stream_counts_live_fused_checks_as_abandoned`,
     `cached_full_chunks_count_as_values_checked_cached`. `column_scan.rs`:
     `bulk_append_equals_per_row_pull`, `scan_memory_is_bounded_with_deep_sources` and
     `..._with_a_long_last_sequence`; `batch.rs`: `append_equals_pushing_values` (property),
     `append_copies_dict_codes_only_within_the_shared_dictionary`,
     `append_panics_beyond_the_source`. The bench's `eshop` test gates exit 3's
     `values_checked_fused + values_checked_cached` (Q1 `n`, Q2 `2n`, Q3 within `[n, 1.01 n]`,
     Q3's gathered slots abandoned) and the stream's counters (no row per row).
   - **`bulk_append_equals_per_row_pull`** (deviations): it is an engine test, since it needs a
     `Txn`, over `BatchStream::replay_through` (test support: replayed chunks of the committed
     rows, each with its `examined_through`), with `stream_batch_rows` 16 (move-through from 2
     rows). Its oracle is `txn.rows`. Seven cases: an own write at a chunk's last id; one in
     `(last id, examined_through]` and one below the next chunk's first id (both built by
     leaving the own-updated row out of the replayed chunk: the overlay hides its committed
     version either way); an own delete; a partly full `current` appended past 16; an empty
     chunk, a one-row chunk (below the move-through size: appended) and a full chunk into an
     empty `current` (moved); an own insert inside the last chunk's examined range. Each asserts
     the rows, `moved + bulk` = the rows of chunks with no own write, `per_row` = the others'
     unwritten rows, and where pinned the split between moved and bulk; batches ≤ 16 rows.
   - **The memory bound** (deviations). The long last sequence uses narrow values (about a byte
     a slot), 5 000 rows below the 64 KiB target and 4 000 versions of the last row (kept by a
     pinned snapshot): `L` = 51 000 bytes (the spec's ≈ 36 KB assumed other widths), computed by
     a `GroupBuilder` fed the same entries (sequences and timestamps reproduced, not read from
     the writer); the scan held 64 064 bytes at most against 214 906. The deep case's 21
     sources hold 1 500 entries each (≈ 100 KB of 8 wide slots, below the 512 KiB target, which
     only bounds the test from above, so the debug build takes seconds); 39 492 bytes held
     against 11 109 738. **A correction of A6a's tiny case:** it sampled the heap only after the
     scan had ended (60 rows never filled an 8 192-row batch) and the load's point reads had put
     the chunks in the cache, outside the count (the A6a figure, 9 908 bytes, measured neither).
     All three cases now run without a block cache (the deep one reopens without it after its
     load) and with batches small enough to be returned while the sources hold their groups:
     the tiny case holds 25 916 bytes against 153 450. With A6b's move-through a 1 024-row chunk
     is returned at once, so the deep case samples mid-scan too. (The review of A6b, item 1,
     reshaped the three cases, with several groups per source, rows every source decides and a
     bound from the real chunk sizes; the figures above are superseded by the Review log's.)
   - **Mutation check** (each applied alone): `finish` skipped; no fused check passed to the
     reads; `finish` without the zone; the CRC check removed (structural); `ValueChunk::full`
     replaced by the structural check at cache insert; `values_checked_cached` not counted; the
     drop not counting live checks; leaving a group not counting them; `append`'s direct code
     copy ignoring validity, or the dictionary bound; the stream's own-write test at `≥`, or on
     the last row id instead of `examined_through`; no move-through; move-through into a
     non-empty `current`; move-through below the size: each fails at least one of the tests
     above (15 of 15).
   - **`BatchStream` contract.** The Phase 21 test `streams_are_bounded_and_equal_the_overlaid_scan`
     asserted that every batch but the last is full; a moved chunk is a batch of its own, so
     it now asserts the documented bound (at most `stream_batch_rows`, at least one row but in
     the last). (Review of A6b, 2: the row path's batches before the last stay full, and a
     column stream's hold at least `max(1, max / 8)` rows.) The debug assertion that a column
     chunk with rows has an `examined_through` stays (review of A6b, 4a: `BatchStream` never
     reads a `KeyCursor`; the draft's claim that it did was wrong).
   - **Observed once:** `filtered_counts_over_an_index_built_online::column` (`facets.rs:131`)
     failed in 1 of about 135 local runs. It is pre-existing and fixed in the review of A6b
     (item 3, Review log).
   - **The cut checkpoint (decision 14).** A0's last commit is `aba5f69` (its review fixes; the
     spec commit `12a8c46` touches no crate). `git diff --shortstat aba5f69..65e85d5 --
     crates/`: **A = 12 973** insertions (63 files, 2 513 deletions), so the projection is
     12 973 ÷ 9 380 × 16 570 ≈ **22 917**, above 18 500 (a ratio of about 3.67 × against the
     approved estimate's 2.6 ×). Without the two commits marked pre-existing (`01560a3`, 71
     insertions; `59afa52`, 11), A = 12 891 and the projection ≈ 22 772. A6b itself inserted
     1 620 lines against its estimate of 340. The whole cut list (A8 −775, A7's per-entry DICT
     `select` −370, A9's typed MIN/MAX −370) brings the projection to about 21 400, still above
     18 500: under the rule **the coordinator decides**. No cut is applied in this item.
   - **DoD, column run and crash campaign** at `65e85d5`: the full definition of done passes
     (nextest 1 257 passed, 1 skipped; doc tests, loom, docs, fmt, clippy, disallowed; the tiny
     run 1 257 passed), and so does the `RIZZDB_STORAGE=column` run (1 257 passed). No rerun was
     needed. The **1 200-run** local `release-checked` campaign (`crash --rows 300 --iterations
     2`, seeds 1000–1199 × reference, LSM and column-primary storage × 0 % and 50 % async; A5's
     `run_cursor_holds_one_group` and `compaction_copies_values_without_rows` pass): 1 200
     passed, 0 failed.

9. **The cut checkpoint after A6b** (decision 14; coordinator, after the review of A6b).
   - **Count.** `git diff --shortstat aba5f69..65e85d5 -- crates/`: A = 12 973 insertions,
     6 132 of them in test files (`tests/`, `tests.rs`, `*_tests.rs`), mostly tests the deep
     reviews asked for. The projection is 12 973 ÷ 9 380 × 16 570 ≈ 22 917, above 18 500.
   - **Outcome: the whole cut list applies.**
     1. Item A8 (RLE) moves to P3. Exit 1's RLE goldens and tests, A8's RLE fold cases, and
        `rle_select_evaluates_each_run_once` are recorded as **cut**, not missed.
     2. A7's per-entry DICT `select` is cut: `select` stays per decoded value, and
        `dict_select_evaluates_each_entry_once` and A7's per-entry fold case are recorded as
        cut. A7's late materialization stays.
     3. A9's typed MIN/MAX and its Fx-map fallback are cut: MIN and MAX keep the `Value` path,
        and a batch whose keys span more than 65 536 values uses today's map. A9's per-batch
        typed kernel and typed grouping stay.
   - The projection after the list is about 21 400, still above 18 500. Under "if the list is
     not enough" the coordinator decides **no further cuts**: A7's late materialization, A9's
     kernel and grouping, A10 and A11 carry exit 3's gates. The decision log's row 30 is the
     coordinator's.

10. **Item A7: late materialization of a slice** (`crates/rizzdb-txn/src/lsm/colscan.rs`,
    `emit_puts`; the per-entry DICT `select` cut, note 9).
    - **The rules, per slice** (bulk: the slice's puts; local: its visible puts, each row's
      deciding entry). With `n` candidates, put range `R` (the first candidate's put to the
      last's) and `k` kept rows, the comparisons are exact in integers: step 1 decodes the
      filter slot over `R` when `8n ≥ R` (`F = R`, folded into the slot's fused check, then
      every decoded non-NULL value tested, as `select` does, and intersected with the
      candidates), else gathers it at the candidates (`F = n`); step 2 decodes every other
      output slot over `R` when `8k ≥ R` (`R` values, folded) and takes the kept rows from it,
      else gathers the `k` kept rows (amended by the coordinator in the review of A7, item 2;
      first implemented as `8k ≥ n`); step 3 takes the filter slot's output from step 1's
      values (`Decoded::Range` or `Decoded::Candidates`), not counted again; `k = 0` decodes
      nothing for the output slots. Without a filter (`k = n`) an output slot is decoded over
      `R` if `8n ≥ R`, else gathered at the candidates.
    - **`select` per decoded value.** The scan decodes the filter's range with
      `decode_range` and evaluates each value (the counts of A6a's `ValueChunk::select`), so
      step 3 can reuse the values; nothing depends on a DICT chunk's entry order, which is
      verified only at `finish` (note 8).
    - **Tests.** `late_materialization_decodes_the_kept_rows` (`colscan_tests.rs`, on one
      group of one run: `H::single_run`): a bulk slice keeping 100 of 800 rows
      (`8k = n`: decoded) and 99 (gathered); local slices with 2 and 9 versions a row on both sides of step 2;
      step 1 at its edge (`8n = R`: decoded; `8n + 1 = R`: gathered); each with the filter
      column read only for the filter and as an output (the same count), the exact
      `values_decoded`, and the fold cases (a slot decoded over its whole chunk completes its
      check, `values_checked_fused`; one gathered or decoded over part of the chunk is
      abandoned). After the review of A7: step 2's amended edge on local slices (8 rows of 9
      versions, `R = 64`: 8 kept decoded, 7 gathered; `R = 159`: 20 kept decoded, 19 and 10
      gathered), the exact `filter_evaluations`, a filter on the nullable text column whose
      newest versions are NULL for some rows, through both branches of step 1, and the
      unfiltered scan decoding over `R` only when `8n ≥ R`. The eshop Q3 pin is now
      `n + 2f` (the output `day` reuses the filter's values; `category` and `amount` are
      gathered, fewer than an eighth of each slice kept). Two A6b tests
      (`scan_fuses_the_check_across_slices`' gathered case,
      `cached_full_chunks_count_as_values_checked_cached`) now use a filter keeping 100 of the
      first slice's 1 024 rows, so their output slot is still gathered.
    - **Mutation check** (each applied alone): step 1 at `>`; step 1 always decoding; always
      gathering; step 2 at `>`; always decoding; always gathering; no reuse of the filter's
      values; the range values indexed by candidate instead of put offset; the candidates'
      values indexed by put offset; the selection not intersected with the candidates; the
      decoded output picked by candidate index; the whole-range shortcut on `k = n` instead of
      `k = R`: each fails `late_materialization_decodes_the_kept_rows` or the local-slice
      tests (12 of 12).
    - **DoD, column run and crash campaign** at `1420a28`: the full definition of done passes
      (nextest and the tiny run 1 260 passed, 1 skipped; doc tests, loom, docs, fmt, clippy,
      disallowed), the `RIZZDB_STORAGE=column` run 1 260 passed, no rerun. The read path
      changed, so the 300-run local `release-checked` campaign (seeds 1000–1049 × three
      storages × 0 % and 50 % async): 300 passed, 0 failed.

11. **Item A9: the executor's typed aggregation kernel** (`crates/rizzdb-query/src/exec.rs`,
    `kernels.rs`; typed MIN/MAX and the Fx-map fallback cut, note 9).
    - **Shape.** `Aggregator` keeps a `Kernel` when the query has no key or one key of
      physical type `I64` and only `COUNT` (of anything) and `SUM`/`AVG` of `I64` inputs.
      `fold_all` runs it on a batch whose key and aggregated columns hold no NULL (checked by a
      branch-free fold per 64 slots: an early-exit `all` cost about 0.3 ns a row); every other
      batch, and the rows the kernel leaves, take today's fold (`fold_rows`, the oracle).
      `finish` merges the kernel's slots into the groups first: each typed key becomes a
      `Vec<Value>` once (`group_key_values` = groups; `typed_keys_build_one_value_key_per_group`
      and `group_key_values_counts_one_key_per_group` in `streaming.rs`, both failing before).
    - **The kernel.** A key's slot is `key − base` in arrays grown (doubling) to cover the keys
      seen, at most 65 536 values (the Fx-map fallback was cut). **Re-base at batch granularity**
      (coordinator, review of A9, 1): when a key leaves the slots and they cannot grow, the key
      range of the rest of the batch (a min/max computed only then, not a pre-pass over every
      batch) decides for those rows: wider than 65 536 values, or a re-base not yet amortized
      (fewer rows folded since the last re-base than the slots), sends them to today's path;
      otherwise the slots' integer totals are merged into the groups (as at `finish`) and new
      slots cover that range. The flush costs O(1) a row and cannot thrash. So the kernel can
      still hand the rest of a batch to today's path part-way (review of A9, 4), but only by a
      decision over those rows' whole range. Timestamp keys, whose spans are wide, benefit only
      per batch: a batch whose own keys span at most 65 536 microseconds. Each slot has 8 lanes (row `i` in lane `i mod 8`) of `u64` counts and `i64`
      sums. Without a key there is one slot and the counts are the batch lengths. **Overflow:**
      every lane add is `checked_add`; one that would overflow moves the lane into the slot's
      `i128` spill and restarts it at the value. **Deviation:** `Decimal` inputs use the same
      `checked_add` instead of a flush every `⌊2^62 / 10^p⌋` rows (one predictable branch,
      exact, and one code path).
    - **Deviations in scope.** `F64` sums keep today's per-row path (lanes would change the
      order of float additions, and results must equal today's exactly). A batch whose rows are
      all selected uses the kernel even when the plan has a residual (the spec routes residual
      batches to the per-row path): the results are the same, and Q3, whose residual repeats
      the pushed-down filter and keeps every row, runs on the kernel. A stream without a residual
      folds each batch without building a selection vector.
    - **Tests** (`crates/rizzdb-query/src/exec_kernel_tests.rs`): `typed_kernel_equals_value_fold`
      (property, 64 cases: keys of a small span, around 65 536, beyond it and at the `i64`
      extremes; small, near `i64::MAX` and near `i64::MIN` values; NULLs in none, some or many
      rows; filtered and unfiltered batches of 0–8 192 rows, 1–4 batches; five queries, three
      outside the kernel's shape; a sum beyond `i64` is the same error on both),
      `kernel_sums_overflow_exactly_across_lanes_and_batches`,
      `nulls_filters_and_empty_batches_take_todays_path`,
      `the_typed_array_spans_at_most_65_536_keys` (65 536 keys by the kernel, 65 537 stops it at
      the row, growing down too, the extremes), `typed_keys_build_one_value_key_per_group`;
      after the review of A9: `the_kernel_rebases_at_batch_granularity` (one outlier key, then
      100 batches of keys 0..9: 100 001 of 100 001 rows by the kernel; alternating far-apart
      ranges: every row, equal to the oracle; not amortized: today's path),
      `growth_is_clamped_at_the_i64_extremes`, `decimal_and_date_keys_run_on_the_kernel`, the
      property test with key modes near each extreme and Decimal and Date keys and `AVG` of a
      Decimal.
      Q1–Q3's `explain` is unchanged (`analytics_plans_are_unchanged`, `eshop.rs`).
    - **Mutation check** (each applied alone): a lane overflow that drops the spill (no key;
      with a key), wrapping lane adds, the span bound at `≥`, the span bound four times wider,
      no NULL check of the aggregated columns, none of the key, counts one short of the batch
      length, the merge counting half the rows, the lanes' remainder dropped: each fails at
      least one of the tests (10 of 10). After the review: no amortization condition, never
      re-basing, the condition at `≤`, the flush not merged, either `i64` clamp removed: each
      fails (6 of 6; the `i64::MAX` clamp only through a debug assertion that every slot's key
      is an `i64`, since a window past `i64::MAX` holds no row), and the 10 again.
    - **The kernel's local per-row cost** (`scan-costs --lines 2000000 --reps 15`, release,
      the executor over the recorded batches regrouped into 8 192- and 1 024-row sets; the
      bench's `regroup` replaces `rechunk`, whose two sets were the same since A6b's
      move-through): Q1 (`SUM`, no key) **0.46–0.57 ns a row** (A0: 5.3); Q2 (`GROUP BY
      category`, 500 keys) **1.43, 1.93 and 2.66 ns a row** in three runs (A0: 12.7), above the
      1.6 ns of decision 20 in two of three. The same kernel loop over Q2's recorded columns in
      isolation takes 1.0 ns a row (median of 30); the gap, and the run-to-run spread, were not
      resolved. Two code forms measured about twice as slow and were avoided (an
      `enumerate().skip(from)` loop; the loop inlined into `Kernel::fold`). Escalated before
      A10, as decision 20 asks.
    - **The investigation** (coordinator, time-boxed): 9 runs of `scan-costs --reps 15` pinned
      with `taskset -c 0`, nothing else running (load average 4.0 falling to 2.0 over the runs,
      left from the preceding builds): Q2 **median 2.37 ns a row**, IQR 2.27–2.43 (runs 1.97,
      2.14, 2.27, 2.35, 2.37, 2.43, 2.43, 2.72, 2.76); Q1 median 0.65 (0.48–0.69). `perf` is not
      available here (no package, and the VM exposes no hardware PMU: no `cpu` event source),
      so in-process timers split the in-engine cost: the per-batch setup and NULL checks
      0.2–0.3 ns a row at 8 192-row batches (0.4–0.7 at 1 024), the kernel call 1.3–3.2 ns a row,
      falling over the reps of one process, against 1.0 for the same loop over Q2's recorded
      columns in isolation (1.1 with the columns in separate per-batch allocations). Tried: a
      min/max pre-check per batch with an unchecked loop (slower, 3.0 ns, reverted: the pre-pass
      costs more than the per-row bound check it removes); kept: the per-query setup moved out
      of the batch loop. Bounds checks in slot indexing, regrouping (outside the timed window)
      and growth (5 doublings per query) were ruled out. **Gate missed locally, median 2.37 ns;
      the authoritative check is A10's DuckDB ratio on GCP (lever above 2.6×, escalate above
      2.8×)** (coordinator).
    - **DoD** at `b6ae042` (after the review: Review log): the full definition of done passes (nextest and the tiny run
      1 265 passed, 1 skipped; doc tests, loom, docs, fmt, clippy, disallowed), the
      `RIZZDB_STORAGE=column` run 1 265 passed, no rerun. No storage path changed: no campaign.

12. **Item A10: the local protocol, the lever, D4 at 0.1 %, the column fraction** (local, no
    GCP; `crates/rizzdb-lsm/src/encoding.rs`, `crates/rizzdb-bench/src/eshop.rs`).
    **Escalated before `p25-post-1`: Q2 and Q3 above 2.8 × after the lever, and D4's 0.1 %
    ratio above 3 ×** (decisions 17 and 18). Nothing below is a post run.
    - **A10's protocol.** `eshop-analytics --lines 10000000 --csv`, release, under
      `taskset -c 0`, nothing else running (load average 1.0, the run itself); DuckDB 1.1.3
      (`pip install duckdb==1.1.3`, `PRAGMA threads=1`) on the same CSV, under `taskset -c 0`.
      Q1's sum and the Q2 and Q3 checksums equal DuckDB's. The bench now reports the median of
      5 warm runs (`Q1-Q3 warm median of 5`) next to the best of the first 3, and
      `eshop-analytics --reuse` times the queries over an earlier run's database (local only).
      | | RizzDB warm median of 5 | DuckDB 1.1.3, 1 thread | Ratio |
      | --- | --- | --- | --- |
      | Q2, baseline | 370.8 ms | 37.2 ms | **9.97 ×** |
      | Q3, baseline | 311.0 ms | 36.7 ms | **8.47 ×** |
      | Q2, with the lever | 303.2 ms (reuse runs 295.7, 303.2, 322.5) | 37.2 ms | **8.15 ×** |
      | Q3, with the lever | 264.0 ms (225.1, 264.0, 299.4) | 36.7 ms | **7.19 ×** |
      | Q1 (reported), with the lever | 258.4 ms | 12.6 ms | 20.5 × |
    - **The lever was applied** (above 2.6 ×): word-wise unpacking. A FOR slot without NULLs
      decodes each value with one unaligned 8-byte load, a shift and a mask (widths up to 56;
      the last values of a chunk, and wider widths, byte-wise as before), folding the fused
      check in the same loop. **Deviation:** one load per value rather than 8 values per step
      (the same work per value without a block loop). `word_wise_unpacking_equals_byte_wise`
      (every width 0–64, lengths around the window's end, slices of 1, 3, 8 and the whole
      chunk, the fused check completing); mutations of the window bound, the mask and the fold
      fail it, and a width bound of 57 instead of 56 is equivalent (57 + 7 bits fit a word).
    - **Where the time goes** (for the escalation). `scan-costs --lines 2000000 --reps 9`
      under `taskset -c 0`: the table-columns stream (scan and pull) costs **27.4 ns a row** for
      Q2's two slots, the executor 1.67 ns a row, the pull 0.64 ns. A release micro-measurement
      of `decode_range` with the fused check over a 65 536-value chunk: **2.2 ns a value for
      `Int64`, 10.3 for `Decimal(14, 2)`, 5.8 for `Date`**: `i64_ok` builds a `Value`
      (`Value::try_from_physical`) per value of every `I64` type but `Int64`. `amount` is a
      decimal, so about 8 ns of Q2's row is that check; the remaining ≈ 15 ns a row are the
      scan's per-slice work outside decoding (positions and candidates vectors, row ids from
      the sequences, the decoded column appended into the chunk's, the stream), which the cost
      model put at a few ns. Neither is a listed lever: the coordinator decides.
    - **Exit 3's counters, locally** (10 M lines, as expected): Q1–Q3 `rows_merged =
      rows_local = 0`, `groups_bulk = groups_total = 258`; values decoded per row 1.0000,
      2.0000 and 1.0384 (≤ 1 + 2f + 0.01 = 1.0484, `f` = 0.0192);
      `values_checked_fused + values_checked_cached` per row 1, 2 and 1 (Q3's gathered slots
      abandoned, 516); `values_boxed = 0`; the histogram 257 groups of 2^15..2^16 entries and
      one of 2^13..2^14; 14.75 bytes a row on disk (row tree). Exit 4's analytics-thread ratio
      and exit 2's counters are covered by `eshop_analytics_completes_at_small_scale`,
      `eshop_paced_analytics_runs_at_its_rate` and the scan tests; no local paced e-shop run.
    - **The 50 M run's memory** (note 1): peak RSS 1 069 MiB at 5 M lines and 2 106 MiB at 10 M
      (linear: ≈ 10.5 GiB at 50 M; the bench VM's 15 GiB holds it, so no fall back to 25 M).
    - **D4 at 0.1 %** (`facet-sel --rows 1000000 --iterations 5`, `taskset -c 0`): the
      column-primary forced bitmap lookup p50 704.6 µs against the row-with-projection table's
      127.1 µs: **5.54 ×, above 3 ×** (1 %: 7.61 / 1.51 ms = 5.03 ×; 3 %: 13.49 / 2.61 ms =
      5.16 ×). The cost model expected 0.9–1.3 ×.
    - **The column fraction (decision 9).** The same sweep on the post code: the column
      table's bitmap lookup beats its table-columns scan through 3 % (0.57 × there) and loses
      from 7 % (1.01 ×); the `counts+residual` sweep crosses at the same points. With today's
      `BITMAP_MAX_FRACTION_COLUMN = 0.002` the automatic choice is above 1.25 × the fastest at
      1 % (3.38 ×) and 3 % (1.76 ×). **Proposed: 0.05** (between 3 % and 7 %, on no point's
      boundary). Not applied yet: it changes the planner's choice and six test files' pins, and
      the D4 escalation concerns the same bitmap path; it lands with the coordinator's decision,
      before `p25-post-1`.
    - **DoD, column run and crash campaign** at `6f1828a`: the full definition of done passes
      (nextest and the tiny run 1 269 passed, 1 skipped; doc tests, loom, docs, fmt, clippy,
      disallowed), the `RIZZDB_STORAGE=column` run 1 269 passed, no rerun. The 300-run local
      `release-checked` campaign (M12; seeds 1000–1049 × three storages × 0 % and 50 % async):
      300 passed, 0 failed.

13. **Item A10b: the typed fused check, the scan's per-slice work, D4 at 0.1 %, the column
    fraction** (coordinator's bounded fix item before `p25-post-1`; local, no GCP;
    `crates/rizzdb-core/src/{batch,types}.rs`, `crates/rizzdb-lsm/src/{encoding,colblock,run}.rs`,
    `crates/rizzdb-txn/src/lsm/colscan.rs`). **Q2 and Q3 meet ≤ 2.8 ×; D4 at 0.1 % does not
    (≤ 3 ×): reported, not fixed.** Nothing below is a post run.
    - **The typed fused check.** `DataType::i64_range` gives every `I64` type's G12 range
      (`Int64` all of `i64`, `Decimal(p, s)` ±(10^p − 1), `Date` and `Timestamp` their ends), so
      `i64_ok` no longer builds a `Value` per value; the word-wise path hoists the range.
      `ValueRange::i64_bounds(t)` turns a filter into inclusive raw bounds once: a bound of
      `t`'s own type (a `Decimal` of the same scale) is its raw value, a strict one moved by
      one (`checked_add` / `checked_sub`: past the end of `i64` the range is empty); a bound is
      of `t` when `Value::try_from_physical(t, ..)` of its integer gives it back (no typed
      variant named: ADR-0026's dispatch check). Any other bound (another type or scale, NULL,
      a value of the type outside `t`'s range) is decided once: the derived order ranks the
      type (and a decimal's scale) first, and an out-of-range bound lies beyond every value,
      so one sample decides every value of `t`. The
      scan's step 1 tests the raw `i64`s (no `Value` per value). Tests
      `i64_range_equals_try_from_physical`, `typed_fused_check_equals_value_check` (every
      `I64` type, values and bounds at the type's ends, `<`, `≤`, `=`, `>`, `≥`, `BETWEEN`,
      cross-type and cross-scale bounds), `i64_bounds_are_for_i64_types_only` (now also the
      `i64` extremes) and `typed_filter_never_passes_a_null` (a nullable `Int64` filter slot,
      whose stored placeholder lies inside every bound, on bulk slices and around a memtable
      entry, against the row oracle and the Phase 15 merge). Mutations: each strict
      adjustment dropped, each saturated instead of checked, each inclusive bound adjusted,
      the type test dropped (in both forms of it), the typed `≤`s made strict, the NULL test of the bulk path
      dropped, `filter_evaluations` counted over the range: all fail. `sample > b` → `≥`
      (and `<` → `≤`) in the cross-type branch are equivalent (a bound of another type or
      scale never equals a value of `t` in the derived order).
    - **The scan's per-slice work** (`scan-costs --lines 2000000`, `taskset -c 0`; Q1–Q3 ms,
      each step on top of the previous):
      | Step | Q1 | Q2 | Q3 |
      | --- | --- | --- | --- |
      | A10, with the lever | 50.3 | 63.1 | 57.0 |
      | `i64_ok` without a `Value` | 24.7 | 38.4 | 39.7 |
      | a dense group's row ids in bulk (`first_seq + position`); a slice kept whole decoded straight into the output column | 19.1 | 27.3 | 29.8 |
      | a clean group's slice counted without walking its sequences (`q = min(q, p + units)`) | 10.7 | 19.5 | 26.0 |
      | the chunk's columns sized once; the typed filter check; a bulk slice's candidates without a mask | 8.4 | 14.7 | 14.7 |
      The table-columns stream went from 27.4 to 11.3 ns a row for Q2 (6.3 for Q1); the
      executor is 0.46 (Q1) and 1.58 ns (Q2) a row. Timers and isolated release measurements
      (`perf` is not available here: no package, no PMU). Mutations of the clean-slice end,
      its last sequence, both bulk row-id paths and the whole slice's `values_decoded` fail
      the colscan tests and `scan_equals_merge_all`. `merge_all.rs` and the property tests are
      unchanged and green.
    - **A10's protocol, after** (10 M lines, `taskset -c 0`, median of 5 warm runs; the fresh
      run and two `--reuse` runs, their median; DuckDB 1.1.3, 1 thread, rerun today; Q1's sum
      and the Q2 and Q3 checksums equal DuckDB's):
      | | A10 (note 12) | A10b runs | A10b | DuckDB today | Ratio | Against A10's DuckDB |
      | --- | --- | --- | --- | --- | --- | --- |
      | Q2 | 303.2 ms | 88.9, 93.0, 78.5 | 88.9 ms | 33.4 ms | **2.66 ×** | 2.39 × |
      | Q3 | 264.0 ms | 90.7, 72.9, 75.9 | 75.9 ms | 32.4 ms | **2.34 ×** | 2.07 × |
      | Q1 (reported) | 258.4 ms | 52.5, 52.4, 47.6 | 52.4 ms | 10.3 ms | 5.1 × | 4.2 × |
      Exit 3's counters are unchanged (values decoded per row 1, 2 and 1.0384, `groups_bulk =
      groups_total = 258`, `rows_merged = rows_local = 0`, `values_boxed = 0`); peak RSS 2 106
      MiB; 14.75 bytes a row on disk.
    - **D4 at 0.1 %** (`facet-sel --rows 1000000 --iterations 5`, `taskset -c 0`): the column
      table's forced bitmap lookup p50 **705.7 µs** (A10: 704.6 µs; in-session runs 629–785
      µs). The row-with-projection table's p50 was 421.7 µs in this run (min 277.0 µs; 1 % at
      1.07 ms, below A10's 1.51 ms), against 99–135 µs in every earlier run: 1.67 × against
      this run, **5.55 × against A10's 127.1 µs**; the goal is not met. Where the 0.1 % lookup
      goes (timers in the engine, 1 010 ids): the bitmap's sets 15–20 µs; the projected point
      read of the row tree (`rows_in`: `multi_point_read_projected` → `get_sorted_groups`,
      slots `[0, 3]`) 450–550 µs; `chunked::shape` 50–100 µs. Not the cache (misses 0), not a
      chunk decoded per id (every group is dense and clean: a computed position, no sequences,
      timestamps or kinds chunk), not the memtables (empty). In isolation (one run, groups of
      16 384 entries, 1 011 ids) `get_sorted` costs 144 ns an id with the two slots, 84 with
      none and 545 with whole rows; at 3 ids a group 227 ns. In the engine an id costs 2–3 ×
      that, consistent with memory latency (two FOR values read at random positions of ≈ 100 KB
      chunks, in a 128 MB cache shared by three tables). Fixed here: the per-value
      intermediate column of `ValueChunk::get` (a FOR value is read directly), the `Arc` clone
      per value and the second allocation of the sparse row. The dominant cause is the
      row-at-a-time point read itself (per id a filter probe, an index search, a `Row`, then
      `shape`'s `Value` pushes): the fix is a batched column fetch that gathers each touched
      group's positions into typed columns (no `Row`, no `shape`), larger than the item's
      time box. **D4 missed locally; decision deferred to A11's GCP reading and the user**
      (coordinator: the `p25-post` medians on GCP are authoritative, the local projection
      numbers unstable at 99–422 µs; no batched column fetch now, it goes to the user as the
      proposed fix with the GCP numbers).
    - **The column fraction (decision 9), re-swept** (same run): the column table's bitmap
      lookup beats its table-columns scan through 1 % (0.78 ×) and loses from 3 % (1.27 ×);
      `counts+residual` crosses at the same points (0.62 ×, 1.57 ×). The faster scan moved the
      crossover down from A10's 3–7 %. **Proposed: 0.02** (between 1 % and 3 %, on no point's
      boundary; A10's 0.05 would now pick the bitmap at 3 %, 1.27 × the scan). With the old
      0.002 the automatic choice was above 1.25 × the fastest at 1 % (lookup 1.28 ×,
      `counts+residual` 1.59 ×). **Decision (coordinator, decision 9): 0.02, applied** before
      `p25-post-1` (`crates/rizzdb-query/src/plan.rs`). The pins follow: the rule tables gain
      a value of 20 rows of 1 000 (`a = 8`, taken from `a = 4`, now 27 rows), and
      `the_selectivity_rule_chooses_by_fraction_and_alternative` checks the boundary (20
      candidates the bitmap scan, 21 the table-columns scan, on `tc` and on `tcp` without
      covering); `a_column_primary_table_takes_the_automatic_fetch` keeps its 10 candidates at
      the fraction on 500 rows (`a = id % 100`) instead of 5 000. ADR-0032's 0.002 is Phase
      24's value; the ADR is not edited.
    - **Deviations.** D4's goal is missed (above). The proptest regressions file of
      `rizzdb-core` gains five cases found while mutating `i64_bounds` (they pass on the real
      code and pin edge inputs). The first DoD run failed `check-disallowed` (the typed
      variants named in `i64_bounds`); fixed in its own commit before the DoD below.
    - **DoD, column run and crash campaign** at `3b86118`: the full definition of done passes
      (nextest 1 273 passed, 1 skipped; the tiny run the same; doc tests, loom, docs, fmt,
      clippy, disallowed), the `RIZZDB_STORAGE=column` run 1 273 passed, 1 skipped, no rerun.
      The 300-run local `release-checked` campaign (seeds 1000–1049 × three storages × 0 % and
      50 % async): 300 passed, 0 failed.

14. **Item A10c: the batched column fetch** (approved by the user after the GCP `p25-post`
    medians missed D4's precondition and after the spike below; `crates/rizzdb-lsm/src/iter.rs`, `crates/rizzdb-txn/src/lsm.rs`,
    `crates/rizzdb-query/src/plan.rs`). Local only; D4 is read by one GCP `p25-post` run after
    this item.
    - **The D4 miss on GCP** (`p25-post-1` and `-2`, `facet-sel` lookup medians): the column
      table's bitmap lookup 390–419 µs, 3.54–4.71 ms and 8.87–10.2 ms at 0.1, 1 and 3 %
      against the row-with-projection table's 100–105 µs, 823–851 µs and 1.80–2.09 ms:
      3.9–4.0 ×, 4.3–5.5 × and 4.9 ×.
    - **The spike** (patch kept in the scratchpad, not committed): a typed gather for the
      compacted, clean and dense case behind an environment switch, in `multi_get`;
      `facet-sel --rows 1000000 --iterations 5` under `taskset -c 0`, before / after / before /
      after, load 1.1–2.3: the column lookup 736 / 172 / 470 / 150 µs at 0.1 %, 7.98 / 0.88 /
      5.06 / 1.00 ms at 1 %, 13.3 / 1.84 / 10.4 / 1.70 ms at 3 % (projection 89–245 µs, 1.1–1.8
      ms, 2.0–2.8 ms). It confirmed the estimate of 100–150 ns an id: 57–150 ns an id whole
      call, against 300–500 before. The old path's cost was the per-key layering (a `Seek`, a
      `RunValue`, a `Row` per id, then `shape`), not memory misses.
    - **Design.** `rizzdb_lsm::multi_point_read_columns(mems, levels, seqs, at, slots, types)`
      probes each sequence newest first: the non-empty memtables (`newest_at`: an entry there
      decides), level 0's runs in order, then each deeper level's covering run (a run cursor
      and a group cursor per source, since the sequences ascend). In a run with groups, a
      sequence no group's range holds is absent from the run and the next source decides; one
      in a dense group (dense implies clean: one put per sequence, no continuation) with
      `max_ts ≤ at` and every requested slot within the group's is gathered at its computed
      position; anything else (a memtable entry, a run without groups, a non-dense or unclean
      group, `max_ts > at`, a slot past the group's) goes to `multi_point_read_projected` in
      one batched call. A touched group's batch is the last one its source opened (group
      cursors only advance), so each group's slot chunk is read once (`chunks_read` as on the
      per-key path) and gathered by `ValueChunk::gather` (the per-value G checks), counted in
      `column_values_decoded`; batches touched in key order are gathered straight into the
      output, interleaved ones (a level-0 group inside a deeper one) per batch and appended
      stretch by stretch. Debug builds check a gathered group's density once (G15), as the
      per-key path does. A tree without runs with groups takes the per-key path for every key.
      `LsmAuthority::multi_get` with `Projection::Columns` builds the batch from the answer
      (`columns_in`): gathered values appended, other rows pushed as `Row::slot` reads them (a
      short row's default), a slot the definition drops NULL; no `Row` and no `shape` for a
      gathered row. It is the only path; `multi_get_per_key` (test only) keeps the old one as
      the oracle. Both the lookup (`fetch_from_store`) and the `Fetch` counts go through it.
    - **Deviation:** a gathered key probes no Bloom filter, so `CacheStats::filter_probes`
      (and its negatives and false positives) count only the per-key keys; `chunks_read` and
      `column_values_decoded` count as before (asserted).
    - **Tests.** `column_fetch_equals_the_per_key_path` (proptest over `run_history`'s random
      histories: memtables, level 0, tombstones, hot rows' versions in unclean and continued
      groups, prunes; three snapshots a step; all, half and every third id, with deleted and
      never-allocated ones; four column sets: the batch equals the per-key path's and the
      reference's, typed); `a_compacted_table_fetch_gathers_with_the_per_key_counters` (no
      filter probe, the per-key path's `chunks_read` and `column_values_decoded`, then a
      memtable entry and older snapshots); `a_slot_past_the_groups_reads_the_default_and_a_dropped_slot_null`
      (`schema_changed`: an added column's default, a row rewritten under it in the memtable,
      a dropped slot NULL); `interleaved_groups_and_a_tombstone_group_fetch_in_id_order` (a
      level-0 group inside a level-1 group: two stretches of one batch; a group of consecutive
      sequences with a tombstone: per-key, its id absent). `column_authority_equals_the_reference`,
      `facet_paths` and `bitmap_planner` pass. Mutations, all failing the tests: memtables not
      probed; level 0 not probed; deeper levels probed after level 0 decided; an absent
      source stopping the probe; the density test dropped; `max_ts ≤ at` dropped; the slot
      width test dropped; the second stretch of a batch read from its first offset; the
      per-key answers dropped; their merge left unsorted; the batch taken as in key order
      when interleaved; a new batch for every key of a group (`chunks_read`); the txn side's
      flush before a per-key row dropped, and its stretch start reset per key. Dropping the
      `clean` test is equivalent (dense implies clean) and the test was removed.
    - **Measurement** (`facet-sel --rows 1000000 --iterations 5`, `taskset -c 0`, before /
      after / before / after, load 1.1–2.9; lookup p50):
      | Point | Column before | Column after | Projection (same runs) | After ÷ projection |
      | --- | --- | --- | --- | --- |
      | 0.1 % | 644 / 622 µs | **206 / 241 µs** | 123, 104 / 305, 216 µs | 0.67 / 1.11 × (1.7–2.3 × against the before runs' 104–123 µs) |
      | 1 % | 7.05 / 6.66 ms | **1.04 / 0.99 ms** | 1.24, 1.16 / 1.08, 1.44 ms | 0.96 / 0.69 × |
      | 3 % | 13.66 / 13.25 ms | **3.82 / 2.19 ms** | 2.62, 5.02 / 3.03, 2.66 ms | 1.26 / 0.82 × |
      The `Fetch` counts: 0.90 / 0.94 → 0.37 / 0.33 ms, 7.3 / 7.8 → 1.40 / 1.14 ms, 18.3 / 18.1 →
      3.55 / 3.55 ms. The row table's lookup is unchanged (1.6–2.1 ms at 0.1 %). Against the
      spike the full fetch costs about 10–15 ns more an id at 1 and 3 % (the general probe and
      the merge); the first version (a hash map of batches, an enum per key, every batch
      gathered apart and appended) cost 30–60 % more and was replaced before these runs. A
      further local run showed 0.1 % at 658 µs while every id was gathered (a diagnostic run:
      all 126 column-table calls gathered every id): the 0.1 % point is noisy locally.
    - **The column fraction, decision 9's last re-set** (the same after runs): the column
      table's lookup beats its table-columns scan through 50 % (0.26–0.45 × at 3 %, 0.60–0.77 ×
      at 50 %); the `Fetch` counts beat it through 7 % (0.51–0.54 ×), are even at 15 % (0.90–
      1.01 ×) and 25 % (0.91–1.24 ×), and lose at 50 % (1.82–1.92 ×). One fraction serves both:
      above 50 % the `Fetch` counts would be chosen at 1.8 ×, below it the lookup's scan at 50 %
      (1.3–1.6 ×). **Applied: 0.35** (between 25 % and 50 %, on no point's boundary; the
      coordinator confirms it): every automatic choice within 1.25 × the fastest but the lookup
      at 50 %. The pins: the rule tables' `a in (0, 1, 5)` holds 350 rows (the boundary: 350
      candidates the bitmap scan, 351 the scan, on `tc` and `tcp` without covering); the one
      condition of `a = 2 OR a = 5` (440) stays above it; the known limit's disjoint conditions
      are `a in (2, 3)` and `a in (0, 1, 4, 5, 8)` (600 and 397 rows); the automatic `Fetch`
      test runs on 60 rows with `a = id % 6` (20 candidates within 21). Separate fractions for
      the lookup and the `Fetch` counts would remove the 50 % miss; not done (one constant,
      decision 9).
    - **DoD, column run and crash campaign** at `95efd95`, run one after another: the full
      definition of done passes (nextest and the tiny run 1 278 passed, 1 skipped; doc tests,
      loom, docs, fmt, clippy, disallowed), the `RIZZDB_STORAGE=column` run 1 278 passed, 1
      skipped, no rerun. The 300-run local `release-checked` campaign (seeds 1000–1049 × three
      storages × 0 % and 50 % async): 300 passed, 0 failed.

15. **Item B1: projections out of the query layer** (`crates/rizzdb-query`, `AccessPath` in
    `crates/rizzdb-core/src/query.rs`; ADR-0035 decisions 1 and 6; exit 10).
    - **Deleted:** `Scan::Column`, `column_scan`, `AccessPath::Column`, the `ColumnScan` explain
      line, the forced `Column` arm, and from `Reader` `projections_of`, `scan_projection_columns`,
      `try_scan_projection_columns` and `projection_covers` with their `Txn` forwards.
      `bitmap_fraction` is keyed by the alternative alone: the table-columns scan takes
      `BITMAP_MAX_FRACTION_COLUMN`, every other alternative (a row path) the row fraction; the
      automatic planner's alternative is the table-columns scan of a column-primary table, else
      the row path. The constants are unchanged (0.7 and 0.35).
    - **A choice the spec left open:** `Reader::scan_projection` is deleted too. The spec's list
      names its three siblings; it has no other caller in the query layer, and only the bench's
      scan-cost recorder implemented it.
    - **Tests rewired** (`crates/rizzdb-query/tests`):
      - `query.rs`: the `items` fixture has no projection. `check_all_paths` and the per-path
        loops force `TableColumns` where they forced `Column`. Goldens: rule 3 is the row scan
        of a row table plus a forced `TableColumnsScan … pushdown=value in (1.0, +∞) (forced)`;
        `only_top_level_usable_conjuncts_narrow` expects `RowScan items` and `RowRangeScan items
        range=(5, +∞)`. `selection_rules_and_explain` runs on the row table: without the
        projection, a column-primary `items` takes the column fraction, and 3 of 6 rows exceed
        it. In `forced_paths_fail_instead_of_falling_back`, the forced `Column` refusal is deleted
        (`TableColumns` answers on every table). With the index rebuilt, the automatic plan is
        the row path without a fallback, since the selectivity rule leaves an uncovered index out.
      - `bitmap_planner.rs`: the `tp` and `tcp` tables and their assertions are deleted, and so is
        `a_projection_that_does_not_cover_now_takes_the_column_fraction` (projection-only
        behaviour). The row and column-primary fraction boundaries are unchanged.
      - `differential.rs`: the forced `Column` path, its counts and the projection scan counters
        are deleted; `projection_ratio` is 0 (the histories after item B2). Most minimums stay as
        they were. The bitmap-fallback bound is 630, a quarter of the 2 527 observed locally (382
        before): the plans that took the projection's scan are now bitmap plans or row scans. The
        column-primary suite counts forced index answers in place of forced `Column` ones. The
        columnar-authority suite gets the facet-capture hook of the first suite, because its
        automatic fallbacks were projection fallbacks (519 bitmap fallbacks locally).
      - `streaming.rs`: the synthetic reader loses the deleted methods.
    - **The bench, by compilation** (B5's rewiring starts here). `AccessPath::Column` is replaced
      by `AccessPath::TableColumns` in `crates/rizzdb-bench`: the latency readers, the crash
      loop's aggregate, V1–V3 and `facet-sel`'s `row+projection` scan path. The projection
      experiments and the `items_p` creation lose their projections with the engine API in item
      B2 (note 16). The bench's 45 tests pass.

16. **Item B2: projections out of the engine** (`crates/rizzdb-txn`, the model `tests/model`, and
    the bench by compilation; ADR-0035 decisions 1 and 4; exits 10 and 12).
    - **Deleted files:** `projection.rs`, with the writer, `ProjectionShared`, `ProjectionRoot`,
      `ProjectionStats`, the task step, both generation swaps (compaction and rewrite), the
      `Txn` read paths, `fetch_from_projections` and `projection_covers`. Also
      `projection_tests.rs`, which held `swaps_install_under_saturation`: its index half
      returns in item B5 as `index::tests::prune_installs_under_saturation`. Also
      `projection_loom.rs`, `loom_read_guard/projection.rs` and `tests/projection.rs`.
    - **Deleted API:**
      - `Engine`: `create_projection`, `drop_projection`, `rebuild_projection`,
        `rewrite_projection`, `compact`, `wait_for_coverage`, `projection_coverage`,
        `projection_lifecycle`, `projection_delta_len`, `projection_delta_runs` and
        `projection_stats`.
      - `Txn`: `projection`, `projections_of`, `scan_projection`, `scan_projection_columns`,
        `try_scan_projection_columns`, `scan_projected` and `projection_covers`.
      - Types and their variants: `RepId::Projection`, `LockClass::Projection` (eight classes),
        `MaintenancePurpose::Compaction` with `PinAges::compaction`,
        `SnapshotRegistry::pin_at_or_above_horizon`, the GC's compaction cancellation with
        `RetentionStats::cancelled_compactions`, the catalog's projection entries with
        `Lifecycle::DropProjection`, `RepShared::coverage` (no other user), and
        `EngineInner::chunk_entries`.
      - Statistics: `IndexStats::projection_fetches` and `fetch_fallbacks`;
        `RepresentationBytes::segments` and `deltas`; the swap, follower, registration, seal
        and run-merge fields of `SyncStats`. Its per-kind `applies`, `apply_mutations` and
        `apply_nanos` become one counter each.
      - Configuration: `EngineConfig::block_rows` and `compaction_threshold`, which only
        projections read. `run_merge_policy` stays: the LSM memtables use it.
    - **Kept for indexes:** the handover, `SyncWriter`/`SyncReps`, `RepShared`/`RepControl`,
      the failure semantics, `RepPersist` and the checkpoint decisions, and the loaded writers.
      `Txn::bitmap_scan` and `index_scan` fetch from the table's store only (ADR-0035
      decision 6).
    - **Choices the spec left open** (by the ADR):
      - `RepId` stays an enum with the one variant `Index`. This is the smallest change; a later
        kind of representation adds a variant.
      - **Interim refusal until item B4:** `recovery::refuse_projections` refuses a database
        with `Unsupported` if its catalog history holds `CreateProjection` or `DropProjection`,
        or its manifest names a `RepKey::Projection` component. The check runs right after the
        plan, over the checkpointed history and the WAL tail's catalog records (read without
        writing by `rizzdb_log::wal::catalog_records_after`), before the pre-replay lease's
        manifest, a replay spill or any other write: a refused open adds, removes and changes
        no file (decision 5, D2; the review of B1–B2 found the first version, which checked
        the tail after replay, adding a manifest per refused open). `rizzdb-log` still decodes those records and keys until B4, and
        the engine's `RepKey::Projection` arms are `unreachable!`.
      - **`ProjectionDef` and `ProjectionId` stay in `rizzdb-core` until item B4.** The spec lists
        them under B2, but `rizzdb-log`'s `CatalogChange::CreateProjection`/`DropProjection` (B4)
        and `rizzdb-column`'s `file.rs` (B3) still carry them. `rizzdb-txn` no longer names them.
        Exit 10's identifier rule is checked at B5.
      - `testing::check_derived_files(_with)` lose `block_rows`, and `content_fallbacks` loses
        its `recovered` argument. The designed rebuild of a projection at a patch in its
        derived-only replay (Phase 22 decision 10) is deleted with `PATCH_IN_DERIVED_REPLAY`
        and `RecoveredManifest::projection_tables`. Indexes replay such patches by the patch
        rule.
    - **The model** (`tests/model/src/history.rs`, `model.rs`): `HistoryConfig::projection_ratio`,
      `Op::ScanProjection`, `Op::Compact`, `Op::DropItemsProjection`, `OpResult::Projected` and
      the targets' projection methods are deleted, and `Pump` is driven by `index_ratio`. A
      history with `projection_ratio` 0 draws the same numbers as before. The histories of the
      suites that had it above 0 change; their coverage asserts are re-checked by the DoD.
    - **Tests rewired** (exit 12's list; persisted, recovery, crash, maintenance, work-bound and
      drop tests to a second bitmap index, usually on `k`; column paths to the table-columns
      scan):
      - `src/`: `checkpoint_capture_tests.rs`, `lib_tests.rs`, `recovery.rs`, `synchronous.rs`,
        `handover.rs` and `registry.rs` (generic representations are an index or test writers
        at `RepId::Index(100 + n)`).
      - `tests/persisted_{crash,decisions,recovery,writes}.rs`, `checkpoint.rs`,
        `recovery_v2.rs` (fixtures with a second `CreateIndex` in place of `CreateProjection`),
        `lsm_storage.rs`, `process_kill.rs`, `touched_apply.rs`, `carry_forward.rs`,
        `maintenance.rs`, `work_bound.rs` (no follower tails, seals or run-merge installs),
        `drops.rs` (`dropping_two_bitmap_indexes`), `read_errors.rs`, `index.rs`,
        `schema_evolution.rs` (the added column read by the table-columns scan), `engine.rs`
        and `stress.rs` (`index_reads_at_fresh_snapshots_under_concurrency`).
      - `differential.rs`: `indexes_rebuild_after_crash` takes the place of
        `projections_rebuild_after_crash`. The ordered-index coverage set has ten kinds (no
        `drop projection`).
      - **Deleted as projection-only:** `tests/projection.rs`;
        `differential.rs::projection_scans_match_model_on_10k_histories` and
        `fresh_snapshots_are_covered_projection` (the index variant stays);
        `engine.rs::create_projection_rules_and_recovery`; and
        `read_errors.rs::a_failed_projection_compaction_backs_off`.
    - **The bench, by compilation** (B5's rewiring, forced here because the engine API is gone).
      - V1 (the projection's delta fraction) is deleted. V2 reports the index's lag only. V3
        compares the index with the forced table-columns scan.
      - The latency run is index-only in every mode (decision 15(a)). `Representations::Both`
        is deleted, and the heavy mode loses its forced rewrites and compactions. `SyncLine`
        and `Latencies` lose the projection fields.
      - `facet-sel`'s `sel_proj` is a row table without its projection: loaded, indexed and
        compacted, but not swept (decision 15(b)).
      - `ltm`'s third reader runs index lookups only. `rizzdb-memory build-transient`,
        `rep-bytes` and V4 measure the index only.
      - The crash loop checks the index and the forced table-columns aggregate, and
        `capture_bound.rs` uses two indexes.
      - **Pinned seeds moved** (`tests/crash_loop.rs`, each the first of a `release-checked`
        search covering its paths): `SEED_LSM` 737 → 897, `PIN_REFERENCE` 22 → 3,
        `PIN_REFERENCE_PREALLOCATED` 9 → 17, `PIN_LSM` 62 → 132 and `PIN_LSM_PREALLOCATED`
        32 → 22. `crash_loop_recovers_every_time` (seed 31) still covers its paths.
    - **New test:** `recovery_v2.rs::a_database_with_a_projection_is_refused`. It covers a
      projection in the checkpointed history and one created (and dropped) in the WAL tail, on
      the reference, LSM and column storages, each opened three times: every open is
      `Unsupported`, and no file is added, removed or changed.
    - **DoD, column run and crash campaign** at `988be73` (items B1 and B2 together), run one
      after another: the full definition of done passes (nextest and the tiny run 1 251 passed,
      1 skipped; doc tests, loom, docs, fmt, clippy, disallowed), the `RIZZDB_STORAGE=column` run
      1 251 passed, 1 skipped, no rerun. The 300-run local `release-checked` campaign (seeds
      1000–1049 × three storages × 0 % and 50 % async): 300 passed, 0 failed. During the pinned
      seed search, seed 808 (LSM) once ended in `WriteStalled` under heavy local CPU load; it
      passes alone and at `c523f29`: the crash driver's one-second stall timeout is wall-clock.
      (Fixed in the review of B1–B2: the driver's stall timeout is 60 s, and its `HaltClock`
      runs 200 times as fast once the device halted; Review log.)

17. **Item B3: `rizzdb-column` reduced to the delta log** (`crates/rizzdb-column`, the LSM's
    `SchemaSnapshot` in `crates/rizzdb-txn/src/lsm.rs`; ADR-0035 decision 3; exit 10).
    - **Deleted files:** `file.rs` with `file/tests.rs` (segment files), `generation.rs`
      (`GenerationBuild`, `SwapKind`, `Stale`), `merge.rs` (`Overlay`, `ScanStats`, the
      segment merge) and `segment.rs` (`Segment`, `SegmentBuilder`, `BLOCK_ROWS`, the blocks,
      encoders, `ZoneMap` and `BlockFilter`), and `proptest-regressions/view.txt` (its seeds
      were of inputs with a segment). `rizzdb-column` no longer depends on `rizzdb-log` or
      `crc32c`, and the bench's unused dependency on `rizzdb-column` is dropped.
    - **Deleted API:** `DeltaRoot::merge_scan`, `fetch` and `merge_cursor` with `MergeCursor`
      (`view.rs`'s scan and fetch over segment rows), `DeltaWriter::copy_entry` (generation
      builds only) and `DeltaWriter::segment`; from the oracle `DeltaStore`, `for_segment`,
      `after`, `fetch` and `merge_scan`.
    - **`Segment` becomes `MemSchema`** (`schema.rs`, column types only): `DeltaWriter::new`
      takes an `Arc<MemSchema>`, `DeltaRoot::segment` is `DeltaRoot::schema` and
      `DeltaWriter::segment` is `DeltaWriter::schema`; the LSM's `SchemaSnapshot::segment`
      is `mem_schema`.
    - **Choices the spec left open** (by the ADR):
      - A `Text` value's code is its index in the generation's string arena. The memtable's
        segment was empty, so it had no dictionary and every code was already an overflow
        code: the stored values and their reads do not change.
      - The `t0` bound of the reads (`newest_at`, `versions_of`, `cursor`) is dropped. The
        LSM's segment was built at `t0 = 0` and commit timestamps start at 1, so it never
        excluded an entry. `DeltaCursor` loses its visit count, which only `MergeCursor` read.
      - The oracle keeps `new`, `apply`, `versions`, `prune`, `prune_step`, `compact_slots` and
        `version_count`, and gains `visible_at` (the rows visible at a snapshot), the read its
        tests and the loom model compare.
    - **Tests** (the delta log's tests and loom models stay, rewired from the segment merge to
      the LSM reads):
      - `view.rs`: `delta_log_equals_the_oracle` checks `newest_at`, `values`, `versions_of`,
        `cursor`, the rows visible at every snapshot and the counts (`version_count`,
        `entries_at_or_below`, `reclaimable_at`) on histories with run merges installed at
        once, later or never, from the final root and from earlier ones; it absorbs
        `lsm_reads_equal_the_oracle` and its `heap_bytes` check. `sparse_rows_equal_the_oracle`
        and `reads_in_any_order_and_row_set_growth` (was `fetch_in_any_order_and_row_set_growth`)
        read with `newest_at`; `a_root_does_not_change_when_the_writer_moves_on` and
        `strings_are_interned` (was `overflow_strings_are_interned`) read the visible rows
        through a cursor. `heap_bytes_is_proportional`, `row_set_heap_follows_rows_touched`,
        `stale_merges_are_refused` and `reclaimable_entries_follow_the_horizon` are unchanged
        but for the schema.
      - `delta.rs`: `prune_keeps_the_version_visible_at_the_horizon`,
        `prune_steps_equal_the_full_prune` and `prune_compacts_dead_slots` compare
        `visible_at`.
      - **Deleted as segment-only:** `merge_cursor_calls_are_bounded_by_max`,
        `merge_replaces_hides_and_adds_by_row_id`, `zone_maps_prune_segment_rows_only`,
        `merge_scan_equals_row_by_row_merge`, `all_null_text_and_empty_segments`, and the
        segment, generation and segment-file tests with their files.
      - Loom: `loom_root_publishes_whole_commits` reads through a cursor and
        `loom_reads_see_the_row_set_of_their_root` (was `loom_fetch_sees_the_row_set_of_its_root`)
        with `newest_at`; `rizzdb-txn`'s `loom_excluded_reader_never_sees_pruned_representations`
        reads the oracle's `visible_at` in place of a projection's merge scan.
    - **Until item B4,** `testing::write_derived_file` gives a projection entry (a fixture of
      a refused database) `rizzdb_log::testing::write_placeholder_derived_file`, since the
      segment file writer is deleted.

18. **Item B4: format generation B** (`crates/rizzdb-log`, `crates/rizzdb-core`, the engine's
    recovery in `crates/rizzdb-txn`; decision 13; ADR-0035 decisions 1 and 5; exits 10 and 11).
    - **Manifest v7** (`MANIFEST_V7_MAGIC`, format 2's layout). A CRC-valid v6 manifest is
      `Unsupported` with `MANIFEST_V6_UNSUPPORTED` ("manifest v6, a database written before
      Phase 25b, …"), named by its file, and recovery never falls back past it; `bootstrap`
      (`Engine::create`) counts it as a database (`DatabaseExists`). A v8 or newer manifest is
      a newer binary's (`Unsupported`, "manifest format 8").
    - **Record payload format 6** (`FORMAT_VERSION = 6`); `PAYLOAD_FORMAT_5` is written by the
      fixtures only and refused by `decode_record` ("payload format 5 (before Phase 25b) is no
      longer read"). `SEGMENT_FORMAT` stays 6. A CRC-valid frame of payload 7 or newer is a
      newer binary's (`Unsupported`, as in Phase 24b). The system component's catalog history
      is encoded in the payload format, so it changes with it.
    - **Catalog change tags 1 and 7** are a decode error in payload 6 ("invalid catalog change
      tag 1 (a column projection, before Phase 25b)"). `CatalogChange::CreateProjection` and
      `DropProjection` are deleted with `put_`/`get_projection_def`, the catalog's projection
      map (`DurableMeta`, `DurableState`, `CatalogView`), `CatalogLifecycle::projection_dropped`,
      `live_projections`, `validate_projection` and the P0 state encoding's projection fields
      (written by tests only). `DROP COLUMN` of an indexed column says "is used by an index".
    - **`RepKey::Projection` is deleted.** `RepKey` stays an enum with the one variant `Index`
      (as `RepId`, note 16), so the engine's `let RepKey::Index(i) = key` bindings replace the
      `unreachable!` arms. `FileKind::Segment` (`.seg`) is deleted: `FileKind::ALL` has four
      kinds, `parse_file_name` no longer recognizes `.seg`, and `CheckpointStats::segment_bytes`
      is deleted.
    - **`rizzdb-core`:** `ProjectionDef`, `ProjectionId`, `Error::UnknownProjection` (no user)
      and `DataType::is_projectable` are deleted; so are `rizzdb-log`'s `p0_type_tag` and
      `p0_type_from_tag` (segment files' type tags; `index_file_tests.rs` gets a local helper).
      None of exit 10's identifiers is left in `crates/`, comments included (they are named in
      words in the refusal messages and the tests' documentation).
    - **The interim refusal is replaced** (note 16, decision-log row 35(c)):
      `recovery::refuse_projections` and `rizzdb_log::wal::catalog_records_after` are deleted.
      A database that could hold a projection has a v6 manifest and is refused by the plan, at
      the manifest, before anything past it is read or anything is written.
    - **Choices the spec left open** (by the ADR):
      - A v7 manifest whose derived entry has `rep = 1` (a projection's key before Phase 25b) is
        **invalid** (a broken rule: "derived entry: rep 1 (a column projection, before Phase
        25b)"), so recovery falls back to an older manifest as for any broken rule, and not
        `Unsupported` as an unknown, newer binary's `rep` is. Only corruption can write one.
      - **A CRC-valid WAL frame that does not decode is corruption** (`WalCorrupted`, naming the
        decode reason), never a torn tail. Before, it fell through to the tear rules, so a
        payload-5 record or a tag 1 or 7 as the last frame would have been taken as a torn
        tail and dropped. A torn frame fails its CRC, so the tear rules are unchanged; a newer
        payload format is still `Unsupported`. Under `InvalidRecordPolicy::StopBefore` such a
        frame still fails recovery: the policy covers records that decode and fail a meta,
        catalog-history or row-level rule, while frame faults (this decode error among them)
        are storage faults that the reader reports before any policy applies, as its
        documentation says. This is intended: the operator option truncates at a record it can
        name, and a frame that does not decode is not one (the same holds for any other invalid
        frame before a valid one).
    - **Tests and fixtures** (the item changes 33 files in `crates/`, 616 insertions and 888
      deletions; the mechanical part was smaller than the estimate of about 200 because item B2
      had already moved the engine's fixtures to indexes):
      - `rizzdb-log`: the codec's strategies and golden bytes are payload 6, tags 1 and 7 are
        refused, payload 5 joins the refused formats; the manifest tests use index keys 1 and 2
        in place of the projection's (key order and entry numbers unchanged), refuse v6 and v8,
        and reject `rep = 1` as invalid; `files.rs`'s `index_kind_and_no_segment_kind` (a
        `.seg` name is not an id-named file); the checkpointer's persisted-entry test uses
        index 2 in place of the projection and a table file named by an index entry for the
        kind check; the state, history and meta tests use indexes; the recovery matrix
        (`tests/recovery_v2.rs`) has index 1 on `t1` in place of the projection; new
        `wal::tests::crc_valid_frames_that_do_not_decode_are_corruption`.
      - `rizzdb-txn` (`tests/recovery_v2.rs`): `a_database_written_before_phase_25b_is_refused`
        replaces `a_database_with_a_projection_is_refused`: a v6 database, without and with a
        payload-5 `CreateProjection` (tag 1) planted in its WAL tail, is `Unsupported` naming the
        manifest and "a database written before Phase 25b" on the reference, LSM and column
        storages, three opens each, and no file is added, removed or changed, nor by
        `Engine::create` (`DatabaseExists`); `manifest_v6_is_refused_and_nothing_deleted`
        (`refuses_older_generation(6, …)`); `manifest_v8_is_refused` (was `…_v7_…`); new
        `a_payload_5_record_or_a_projection_change_under_a_v7_manifest_is_corruption` (a
        payload-5 commit, a tag 1 and a tag 7 planted above the checkpoint: `WalCorrupted`
        naming the segment, nothing deleted or rewritten) and `a_leftover_segment_file_is_left_alone`
        (two `.seg` files, below and above `next_file_id`, survive two opens and checkpoints
        unchanged and are never in the frozen orphan set).
    - **Review of B3–B4** (Review log; `crates/rizzdb-log/src/wal.rs`, `checkpoint.rs`):
      - **A directory without a valid manifest** (`holds_data`, `legacy_database`; M1). In a
        format 6 segment, every CRC-valid frame holds data whatever its payload byte: the
        pre-filter (`plausible_frame`) accepts payload format 5 (Phases 24b and 25a), 6 and
        anything newer with format 6's payload prefix, and `valid_frame_after` no longer
        decodes (a CRC-valid frame of this format that does not decode is corruption, which
        `read_wal` reports). `legacy_database` refuses a format 6 segment whose first CRC-valid
        frame is of payload format 5 (`PAYLOAD_5_UNSUPPORTED`, "WAL payload format 5, a
        database written before Phase 25b, …") or newer ("record payload format 7, written by a
        newer binary"). A leftover `<id:020>.seg` with an id above 1 counts toward
        `holds_data`, as an id-named file did before. So `Engine::create` refuses such a
        directory (`DatabaseExists`) and removes nothing, where it removed every file, and
        `open` reports `Unsupported` (or `ManifestMissing` for a `.seg` or an undecodable
        current frame) instead of `NotADatabase`.
      - **A CRC-valid frame after a tear** (`torn_group`; L1, predates B4). The torn-group
        scan uses `checked_frame` and the same checks as the frame position: a frame of a newer
        payload format is `Unsupported`, one that does not decode (tag 1 or 7, payload 5)
        breaks the torn group (`WalCorrupted` at the torn frame), where it was skipped and
        the tail accepted with `lost_after_tear = 0`.
      - **Tests** (`wal::review_b4_tests`): the reviewer's torn-tail cases as regression tests
        (a last frame cut at every byte, with and without a zero tail; every non-zero byte of
        a frame zeroed, and a torn length; the same tear in an earlier segment; a frame of
        another salt; an unknown kind or kind version as the last frame);
        `crc_valid_frame_after_a_tear_that_does_not_decode`;
        `format_6_frames_hold_data_whatever_their_payload`;
        `a_manifestless_phase_25a_wal_is_refused_and_kept` and
        `a_manifestless_newer_payload_wal_is_refused_and_kept` (a junk `<1>.sys`, a CRC-invalid
        `MANIFEST-1`: `bootstrap` refuses and changes no file, the plan names the segment);
        `manifestless_undecodable_wal_and_seg_files_hold_data`. `pre_filter_offsets_per_format`
        checks the format 6 payload bytes 5, 7 and 9 pass and 4 does not.
    - **DoD, column run and crash campaign** (items B3 and B4). At `269d5fd` (B3) the workspace
      nextest run passed (1 210). On B4's tree, run one after another: the full definition of
      done passes (nextest and the tiny run 1 213 passed, 0 skipped; doc tests, loom with the
      two `rizzdb-column` models, docs, fmt, clippy, disallowed), the `RIZZDB_STORAGE=column` run
      1 213 passed, no rerun. Recovery's open path changed, so the 300-run local
      `release-checked` campaign (`crash --rows 300 --iterations 2`, seeds 1000–1049 ×
      reference, LSM and column-primary storage × 0 % and 50 % async): 300 passed, 0 failed.

19. **Item B5: tests, bench and README rewired; the saturation test, the identifier rule, P1
    criterion 3** (`crates/rizzdb-txn/src/index.rs`, `crates/rizzdb-query/tests/differential.rs`,
    `scripts/check-disallowed.sh`, `README.md`, and comments across `crates/`; ADR-0035; exits
    10 and 12; decision-log rows 26, 35 and 37).
    - **The bench** was rewired in items B1 and B2 (row 35(a); notes 15 and 16). B5 checked it
      against "Phase 25b: what goes, in order": `latency` is index-only in every mode
      (`Standard` and `IndexOnly` are the same run), `facet-sel` keeps `sel_proj` as a row
      table without its projection and drops its `row+projection` points, and `ltm`,
      `rizzdb-memory` (`build-transient`, `rep-bytes`, V4), V1–V3 and the crash loop keep their
      index parts only. What remained was prose: the e-shop report's `representation_bytes`,
      `ltm`'s range and version-check comments, the latency flag's comment, the `rep-bytes`
      test's documentation, and the file-kind classifier's `.seg` arm (no such file is written
      since item B4) are rewritten or deleted.
    - **The saturation test** (row 26, row 35(d), exit 12).
      `index::tests::prune_installs_under_saturation` is the index half of the deleted
      `swaps_install_under_saturation`: 16 unpaced writers of 100-row updates and one of
      300-row updates on the reference authority with `work_batch` 64; under that load an
      index on `t.k` and one on `u.g` attach through the handover; two churn writers then
      change `g` of the same 100 rows of `u` on every commit while GC's prune installs run.
      It asserts at most 10 000 rounds per phase (a `maintain()` round per attach, a `gc()`
      round to the first prune install), a 60-s wall clock as a hang guard only, both
      attaches, no disconnect, a forced attach within 4 N mutations, and each index's lookup
      equal to its scan at the end. **Choices the spec left open:**
      - **A `gc()` round is one `gc()` call after a newly visible commit** (the round waits
        for `visible_ts` to move, under the hang guard). Counted as bare calls, the first
        prune install took 6 500–9 400 rounds locally and over 10 000 in about half of the
        runs: a row is a prune candidate only once the version horizon passes the commit that
        dirtied it, and the horizon is the oldest open read-write transaction, so the first
        install waits until every writer has committed once after the attach. That takes a
        number of commits, not of calls; the spinning thread's call rate set the count.
        Counted per commit, the first install came after 25–346 rounds locally.
      - **The first index stays on `t.k`**, as in the deleted test, although under the
        dirty-on-change rule (Phase 24) the writers' updates never put a row of it into D, so
        its prune work is nil and the first prune install comes from the churned `u.g`. A
        first version put it on `t.v`, which every commit changes, so that the 17 saturating
        writers' commits would contend with its prune installs. Under the load of a full
        workspace run that version stalled in one of 49 runs (and in 4 of about 300 runs of the
        test looped beside a workspace run): one `maintain()` call ran for over 190 s in the
        handover's catch-up (the thread's stack was in the debug-build row check of each
        applied mutation). Each catch-up round applies what was queued when it started, so
        when the applying thread is slower than the 19 writers commit, the rounds grow
        geometrically; `CATCH_UP_ROUNDS` bounds their number, not their size (a finding for
        the coordinator, decision-log row 37(d); no engine change in this item). On `t.k` the
        catch-up skips the writers' mutations, and 642 looped runs beside a workspace run had
        no stall (the slowest 14 s).
      - **The 50-run note** (exit 12): at `cab8eaa`, 50 consecutive local runs of `cargo
        nextest run --workspace` with the default test threads (4 cores), one after another,
        each 1 225 passed, 0 failed; the test took 0.55–3.21 s (median 1.01 s). The 49 runs
        before the switch back to `t.k` (above) had one failure, in run 47.
    - **The identifier rule** (exit 10). `scripts/check-disallowed.sh` fails on any of exit
      10's fifteen identifiers, as a whole word, in any `.rs`, `.toml`, `.md` or `.txt` file
      under `crates/` and `tests/model` (code, comments and test code alike, which is stricter
      than the slot rule, since note 18 removed every mention from `crates/`), except on a line
      marked `// legacy: <why>` or the line after such a marker. Its fixture
      `tests/fixtures/removed/identifiers.rs` holds 18 lines marked `// VIOLATION:` (each
      identifier, a braced import, a comment, test code, a marker that covers one line only)
      and lines that must pass (longer names, `AccessPath::TableColumns`, both marker forms);
      the script requires exactly the marked lines. **A choice the spec left open:** the
      model crate (`tests/model`) is included, since it is part of the engine's test surface
      and held projection operations until item B2. No line needs a marker today.
    - **P1 exit criterion 3, restated** (finding M13; decision-log row 37). New test
      `forced_table_columns_at_visible_ts_is_covered` (`rizzdb-query`'s differential): after
      every step of 60 model histories with GC, storage work and index rebuilds, on the
      reference and LSM row tables and on column-primary tables, a fresh `begin_read_only()`
      snapshot (asserted equal to `visible_ts`) answers the forced `TableColumns` `SELECT *`
      (ordered by `id`) and `COUNT(*)` without an error, equal to the model at that snapshot
      (about 19 000 snapshots per storage locally, at least 10 000 asserted). The forced-index
      coverage test `fresh_snapshots_are_covered_index` is unchanged.
    - **README** (exit 10, M13): "Authority and redundancy" describes secondary indexes as
      what can lag and the table's storage (row- or column-primary, ADR-0015 and ADR-0034) as its
      only column layout, with the retirement (ADR-0035); the SQL sketch creates a
      column-primary table with an ordered and a bitmap index in place of `CREATE PROJECTION`;
      the first end-to-end experiment runs row- and column-primary tables with the category
      index; the workspace tree's `rizzdb-column` is the delta log. The vision sections on
      column segments describe a column representation in general and stay.
    - **Prose in `crates/`.** Comments that still described projections as existing are
      rewritten: the maintenance section's install list (`EngineInner::maintenance_section`:
      the handover's subscription and attach, run-merge installs and freezes, prune installs,
      checkpoint captures), `EngineConfig::maintenance_priority_wait`, the schema-evolution
      test's documentation. The remaining mentions name projections in the past (`Phase 25b:
      … deleted`), in the refusal messages of old formats, or mean a relational projection
      (`table::Projection`, the columns a read returns).
    - **Fate of every test file that used a projection** (exit 12; the details are in notes
      15–18):
      - **Deleted as projection-only:** `rizzdb-txn`'s `src/projection_tests.rs` (its
        saturation test's index half is `prune_installs_under_saturation`, above),
        `src/projection_loom.rs`, `src/loom_read_guard/projection.rs` and `tests/projection.rs`;
        `rizzdb-column`'s `src/file/tests.rs` with the segment, generation and merge tests and
        `proptest-regressions/view.txt`. Single tests deleted in kept files are listed in notes
        15 (`bitmap_planner.rs`), 16 (`differential.rs`, `engine.rs`, `read_errors.rs`) and 17
        (`rizzdb-column`'s `view.rs`).
      - **To a bitmap index** (persisted decisions, recovery, crash, maintenance, work bound,
        drops): `rizzdb-txn`'s `tests/persisted_{crash,decisions,recovery,writes}.rs`,
        `checkpoint.rs`, `recovery_v2.rs`, `lsm_storage.rs`, `process_kill.rs`,
        `touched_apply.rs`, `carry_forward.rs`, `maintenance.rs`, `work_bound.rs`, `drops.rs`,
        `read_errors.rs`, `index.rs`, `engine.rs`, `stress.rs`, `differential.rs`,
        `common/mod.rs`, and in `src/` `checkpoint_capture_tests.rs`, `lib_tests.rs`,
        `recovery.rs`, `synchronous.rs`, `handover.rs`, `registry.rs` and the loom models'
        oracle; `rizzdb-log`'s `manifest/tests.rs`, `checkpoint/v2_tests.rs`, the codec, state,
        history and meta tests and `tests/recovery_v2.rs` (index keys and `CreateIndex` in
        place of the projection's); the model (`tests/model`: `history.rs`, `model.rs`,
        `tests/history.rs`); the bench's `crash.rs`, `tests/crash_loop.rs`,
        `tests/capture_bound.rs`, `ltm.rs`, `bin/memory.rs` and `tests/experiments.rs`.
      - **To a column-primary table or the table-columns scan** (column access paths):
        `rizzdb-query`'s `tests/query.rs`, `differential.rs`, `streaming.rs` and
        `bitmap_planner.rs`; `rizzdb-txn`'s `tests/schema_evolution.rs` and `columnar.rs`;
        the bench's V3, latency readers, the crash loop's aggregate, `facet-sel` and
        `tests/correctness.rs`.
      - **Schema only** (`Segment` → `MemSchema`): `rizzdb-lsm`'s `tests/tree.rs` and the
        LSM's memtable tests; `index_file_tests.rs` (a local type-tag helper).
    - **Deleted lines** (exit 10): `git diff --shortstat c523f29~1 cab8eaa -- crates/` (Part B,
      items B1–B5): 111 files changed, 3 325 insertions, 13 762 deletions.
    - **DoD, column run, crash campaign** at `cab8eaa`, run one after another: fmt, clippy,
      disallowed (the new rule included), the 50 nextest runs above (the first is the DoD's),
      doc tests, loom (47 tests), docs, the tiny run (1 225 passed, 0 skipped) and the
      `RIZZDB_STORAGE=column` run (1 225 passed), no rerun. The 600-run local
      `release-checked` campaign (`crash --rows 300 --iterations 2`, seeds 1000–1099 ×
      reference, LSM and column-primary storage × 0 % and 50 % async): 600 passed, 0 failed.
      During the investigation of run 47, a second workspace nextest ran beside the load run
      for a while, as load only; a leftover of it was stopped in the first seconds of the
      first counted run.

## Outcome (Phase 25a)

| Exit | Outcome |
| --- | --- |
| 1 Run format 2 | Met by items A3–A5 (notes 4–6): goldens, round-trip and random-access property tests, the writer's choice, a corruption test per rule and mode, continuations, directory exactness, generation A. **Cut, not missed** (decision 14): RLE (A8, moved to P3) with its goldens and tests. |
| 2 Overlap-only scan | Met by A6a–A7, A10b and A10c (notes 7–8, 10, 13–14): the equivalence property test against `merge_all`, the exact counters, late materialization, `values_boxed` 0, and the memory bound. **Cut:** `dict_select_evaluates_each_entry_once` (A7's per-entry DICT `select`). |
| 3 Analytics, 10 M lines | Q2 met at 2.73 × DuckDB (one thread); **Q3 missed at 3.02 ×** (gate ≤ 3 ×; every run 3.01–3.04 ×). Results equal DuckDB's, and every deterministic counter is exact in every post run. Decision log row 34(a), coordinator's decision pending. |
| 4 E-shop | Met: paced analytics p50 0.116 × pre, the bulk ratio 0.9944 in every run, the other p50s 0.864–0.943 ×, facet p99 0.928 ×, closed-loop ops/s 1.048 ×, facet p99 ≤ 14.9 ms. |
| 5 `facet-sel`, D4 | The column-primary forced paths are far within their gates, and the row table's paths are within 0.869–1.058 ×. **D4's precondition is met** on `p25-post-5`: 1.66 ×, 0.86 ×, 0.92 ×. **The automatic choice missed at two points**: the column lookup at 50 % (1.436 ×, accepted in row 33(c)) and the row counts+residual at 1 % in `p25-post-2` (1.327 ×, the same path as the forced one). |
| 6 Carry-overs | Met: the orphan scan (A1); `facet_plan`'s rule did not fire and facet_global is 0.893 ×, so row 27(a) is closed (34.9 ≤ 37.8 µs); row 27(b) is closed as spread (`p25-pre` 1 % median 15.85 ≤ 16.74 ms); the row build is re-deferred to P3, and the ids-only kind is reported. |
| 7 Correctness | Met: the full DoD with loom, tiny and column runs at every item (last at `944890d`); crash campaigns of 1 200 runs (A6b) and 300 runs at A10, A10b and A10c, plus 100 after A10b's review fix. None failed. |
| 8 No regression | Met: every `lsm-reads` gate (0.900–1.041 ×), column-primary point by key warm 0.268 ×, commit p50 0.917 ×, `explain` unchanged. |
| 9 50 M lines | Reported. `p25-analytics-50m-1` failed on EMFILE (row 33(d)). `p25-analytics-50m-2` at `1840cde`: Q2 2.84 ×, Q3 3.20 × DuckDB on one thread warm (6.1 × and 6.8 × on four threads); load 276 s, peak RSS 317 MiB. |

**What differed from the design.**
- The cut list of decision 14 applied whole (row 30).
- Three bounded items were added after escalations: A9's typed kernel (row 29), A10b (the typed
  fused check and the per-slice work, row 32) and A10c (the batched column fetch, which the user
  chose, row 33).
- `BITMAP_MAX_FRACTION_COLUMN` is 0.35, re-set twice (decision 9's budget was one re-set).
- The open-files limit, the stall reason and the loader's executor and GC were fixed for the
  50 M run.

## Outcome (Phase 25b)

Measured on `p25b-post-1..3` at `3ae6c65` (item B5's code, `cab8eaa`, plus docs) against
`p25-post-1..3` (decision 15). `p25-post-5` is the pre for the paths A10c changed. Every run used
the same kernel, so no control run was made. See
[phase-25b-results.md](../experiments/phase-25b-results.md).

| Exit | Outcome |
| --- | --- |
| 10 Removal | Met by items B1–B5 (notes 15–19): the fifteen identifiers are gone from `crates/` and `tests/model`, and `check-disallowed.sh`'s rule enforces it; `rizzdb-column` is the delta log (`MemSchema`); the README and P1 criterion 3 are restated (row 37(a)); deleted lines: 111 files, 3 325 insertions, 13 762 deletions over `c523f29~1..cab8eaa`. |
| 11 Generation B | Met by item B4 (note 18): manifest v7, payload 6, tags 1 and 7 invalid, v6 refused with nothing deleted, `.seg` files left alone (rows 36(a)–(d)). |
| 12 Tests rewired | Met by items B1–B5 (notes 15–19): the fate of every test file in note 19; `prune_installs_under_saturation` replaces the saturation test and passed 50 consecutive workspace runs at `cab8eaa` (row 37(b)). |
| 13 No regression | Met: paced p50s 0.844–0.993 ×, closed-loop ops/s 0.998 ×, every `lsm-reads` kind 0.941–1.002 × (column-primary point by key 0.844 ×, 1.000 × against `p25-post-5`), commit p50 0.967 ×, `facet-sel` forced paths on `sel_row` 0.819–1.041 × and `sel_col` 0.901–1.031 ×, Q2 and Q3 warm 1.015 × and 1.014 ×. **Missed: "criterion 4 still met"**, Q3 at 3.14 × DuckDB (3.02 × in 25a; Q2 met at 2.77 ×). Most of the rise is DuckDB's 1 ms timer (33 → 32 ms in two runs). The miss is carried by row 34(a) and needs the coordinator's confirmation (row 40). **Reported:** `wa-lsm-100` 124.9 and 148.4 with debt, against 120.8 and 147.2. The spread comes from in-window push-downs (≈ 10.5 each, 4–6 on both commits) and level-1 merges (≈ 3.5 each, 0 in 25a, 1–2 in 25b), net of the segment files removed (−2.75, or −5.6 with debt). Peak RSS is unchanged, except `wa-lsm-100`'s harness samples (1.30 ×) and the analytics loader's row 33(d) fixes (0.055 ×). |

**What differed from the design.**
- The bench was rewired in B1–B2 instead of B5 (row 35(a)). This also removed `wa-lsm-100`'s
  column-aggregate reader, which made its readers 30 × busier. Decision 15(a) named only `items_p`.
- The exit 12 saturation test counts `gc()` rounds per commit, not per call (row 37(b)).
- The catch-up liveness defect found in B5 moved to P3 (row 37(d)).

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review round 1 (H1, high) | The runtime orphan scan recomputed orphans at the first install and would delete runs that this process's compactions retired from the chosen manifest while live readers' roots still hold them (README invariant 6, ADR-0015, ADR-0018 amendment 2) | Frozen set of recovery's `orphans_kept` names, deleted only at the first `install` (not `extend_lease`) after a per-name re-check against the current manifest, `stranded` and the id bound; kept while deletions are suspended or after a failed remove ("The runtime orphan scan", Checkpointer API `defer_orphans`). ADR-0018 amendment note added (proposed). Test `runtime_orphan_scan_spares_runs_a_reader_holds`; LevelDB's live set cited |
| spec | agent review round 1 (H2, high) | "Equal `examined_through` after every chunk" cannot hold once a skipped group is one unit | `ChunkedRead` contract amended (`table.rs:102–121`, ADR-0019's work bound named): units, `examined_through` as a valid overlay point. Property: equal concatenated rows, final `more`, every `examined_through` monotone and a valid overlay point (exit 2) |
| spec | agent review round 1 (H3, high) | Counter definitions were ambiguous; `groups` undefined; the bulk gate was unreadable under the e-shop's filter | `rows_bulk`/`rows_local` count sequences before visibility and the filter; `rows_examined` with the sum rule, `rows_skipped`, `rows_emitted`; `groups_total`, `groups_loaded`, `groups_reached`. Exit 4's gate is `(rows_bulk + rows_skipped) / rows_examined ≥ 0.9`; exit 3 uses `groups_bulk + groups_skipped = groups_total` |
| spec | agent review round 1 (H4, high) | Checks on chunks a scan reads were unspecified; their cost was missing from the cost model | Three modes: structural (every read), fused into `decode_range`/`select` over a whole chunk, full at cache insert; gathered values checked individually; the trust boundary documented (`Checked`, rule table with modes, G15). Counters `values_checked_fused`, `chunks_checked_structural`, `crc_bytes`. Cost model: Q2 85–100 ms (2.4–2.8 ×), Q3 ≈ 35 ms; Risks list the levers |
| spec | agent review round 1 (H5, high) | Decision 11 contradicted D4's text ("retired if the Phase 18 and Phase 25 measurements support it"); ADR-0035 cited an unsourced user agreement | Coordinator reversed decision 11: exit 5's D4 precondition (column-primary forced bitmap lookup ≤ 3 × the projection's at 0.1/1/3 %) gates B1; a miss returns Phase 25b to the user. ADR-0035 cites D4 verbatim and gains decision 0; the sentence is removed |
| spec | agent review round 1 (M1, medium) | Row cursors, row scans, compaction/GC inputs and `block_for_scan` over format 2 were unspecified; the step bound and the open check at `run.rs:1733` were out of date | "Row cursors over format 2" (one decoded group per cursor, memory bound ≈ 5 MB deep, ≈ 15 MB per compaction at the defaults); step bound restated as one input group per source plus one output group (no lock held); open checks `Σ entries = props.entries` and the `distinct` rule; `block_for_scan` unchanged for entries runs |
| spec | agent review round 1 (M2, medium) | The scan over entries-format runs (row-primary LSM tables) and memtables was unstated | They always use the per-entry typed merge (step 1); added to the property test and a counter test (`row_primary_lsm_table_merges_every_entry`) |
| spec | agent review round 1 (M3, medium) | The cache charge of decoded key chunks contradicted the 16 MiB test bound | Key chunks held encoded and searched in place (`PackedU64`); charge defined per `CheckedChunk` variant; the bound holds (≈ 6 + 3 MB) |
| spec | agent review round 1 (M4, medium) | The fetch cost model ignored the per-group walk | Galloping in the in-place sequences when `k_g < distinct / 16`, else a linear pass; cost model recomputed; 0.1 % gate ≤ 0.5 × pre (≈ 0.07–0.12 × of 1.06 ms) |
| spec | agent review round 1 (M5, medium) | Trivial moves keep shallow groups at deep levels | Known limit (decision 3); group-size histogram reported in exits 3, 4 and 9; the analytics cost model uses the shallow case |
| spec | agent review round 1 (M6, medium) | Writer behaviour above the per-group bound, and the true memory bound, were unspecified | A sequence reaching 2^20 entries continues into the next group (flags `continues`/`continued`, G2, G4), is never sliced and is always merged; the writer's bound is one group of ≤ 2^20 entries, stated with its formula |
| spec | agent review round 1 (M7, medium) | Format gaps: CRC in `chunk_len`, empty kinds chunk, G2 canonical form, mixed `slots`, the estimator, `Σ entries` | `chunk_len` includes the CRC; a clean group's kinds chunk is length 0 without a CRC; `clean` set iff `distinct = entries = puts`; mixed `slots` as Phase 15/16; estimator given exactly; `Σ entries = props.entries` at open |
| spec | agent review round 1 (M8, medium) | Debug `check_skipped`/`check_bulk` would move counters | `RunHandle::read_chunk_unaccounted` (no cache, no counters); test `debug_checks_move_no_counter` |
| spec | agent review round 1 (M9, medium) | Late materialization's `n` was undefined for local slices and for a filter column that is also an output; Q3's model counted two chunks | Terms `n`, `R`, `k`, `F` defined; the filter column's kept values come from its decode; Q3 model with three gathered chunks, ≈ 35 ms |
| spec | agent review round 1 (M10, medium) | The paced run was not equal work (the analytics thread ran about 10 × more often in post) | `eshop --analytics-rate`; paced runs use 5 queries/s in pre and post (decision 16); closed loop reported separately |
| spec | agent review round 1 (M11, medium) | Decision 15's "suite unchanged" fails by construction | The accepted differences listed (wa workload, `sel_proj` without its projection, formats); a control run budgeted outright |
| spec | agent review round 1 (M12, medium) | Some tests would pass without their change; no crash campaign after RLE | `typed_grouping_builds_one_key_per_group` (`GROUP_KEY_VALUES`) and `typed_merge_builds_no_value_per_run_cell` (`values_boxed`), both "fails before"; a 300-run crash campaign at A10 |
| spec | agent review round 1 (M13, medium) | Phase 25b must update the README and restate P1 criterion 3 (required by P2 criterion 7) | Exit 10 lists the README sections; P1 criterion 3 restated for `TableColumns` and bitmap indexes, with test `forced_table_columns_at_visible_ts_is_covered`; recorded in Phase 25b's decision-log row |
| spec | agent review round 1 (M14, medium) | The `facet_plan` latency gate (1.05 ×) was below the noise; no rule closed row 27(a) | Deterministic gate: ≤ 4 allocations per `facet_plan` call; latency ≤ 1.1 ×; row 27(a) closed if post ≤ 1.1 × `p24b-pre`'s 34.4 µs on the same kernel, else left open for Phase 27 |
| spec | agent review round 1 (L1, low) | An isolated zone-excluded slice should emit nothing without decoding the filter | Step 4 "Excluded slice"; test `excluded_slice_reads_no_filter_chunk` |
| spec | agent review round 1 (L2, low) | Point read on a clean group with `max_ts ≤ T` | Skips the timestamps and kinds chunks; test `point_read_on_a_clean_group_reads_no_timestamps` |
| spec | agent review round 1 (L3, low) | Generation B bumped the WAL segment format without a layout change | Generation B is manifest v7 and payload 6 only; `SEGMENT_FORMAT` stays 6 (decision 13; ADR-0035 decision 5 updated) |
| spec | agent review round 1 (L4, low) | The cut rule's 1.19 × bias; cutting the 50 M run saves no lines | The bias is stated as intended (conservative); the 50 M run is removed from the cut list |
| spec | agent review round 1 (L5, low) | "Row table code unchanged" was wrong | Reworded: not meant to change; touched through the cache key and the colscan restructure; gated at ≤ 1.15 × |
| spec | agent review round 1 (L6, low) | Decision 9's fraction re-set had no budget for a re-run | One re-set from a post run and one re-run, budgeted (decision 9, Budget) |
| spec | agent review round 1 (L7, low) | A2's rule lacked a case for a zero or negative local difference | `D ≤ 0`: the rule does not fire, the numbers are recorded, and row 27(a) is read on the gateway (exit 6) |
| spec | agent review round 1 (external, DuckDB compression) | `DetectBestCompressionMethod` chooses per column per row-group checkpoint, not "per column segment" | Corrected in References |
| spec | agent review round 1 (external, DuckDB vectors) | DuckDB's 2 048-value vectors are its processing unit; storage is `ColumnSegment` in 256 KiB blocks | Corrected in References and ADR-0034's alternatives |
| spec | agent review round 1 (external, LevelDB) | LevelDB's live set is `pending_outputs_` plus all live versions | Cited under H1 (References, "The runtime orphan scan", ADR-0018 note) |
| spec | agent review round 2 (R2-H1, high) | The fused check never ran: at `work_batch` = 1 024 no `decode_range` covers a whole chunk | Every value handed out is checked, a partial slice included. A per-scan `FusedCheck` per (source, group, slot) folds contiguous slices across `next_chunk` calls and verifies G7, G8, G10 and padding at the chunk's last slice; a gap abandons it (`fused_abandoned`). Test `scan_fuses_the_check_across_slices`; exit 3 gates `values_checked_fused` per row (Q1 1, Q2 2, Q3 1). The ≈ 9 800 `next_chunk` calls (15 ms) and the stream copy (10 ms) are in the Q2/Q3 models |
| spec | agent review round 2 (R2-H2, high) | D4's 0.1 % point fails on a shallow `sel_col` layout; the per-group fetch cost was only modelled | Coordinator: A0 makes `facet-sel` call `lsm_compact_all` on `sel_col` and `sel_proj`'s row tree in pre and post (`sel_row` untouched for row 27(b)); the fetch holds chunk `Arc`s per touched group, with `fetch_reads_at_most_three_chunks_per_touched_group`; the model is re-derived from `sel_col`'s real layout, `pad` included (≈ 66 deep groups); A10 measures the 0.1 % ratio locally and escalates above 3 × (decision 17) |
| spec | agent review round 2 (R2-H3, high) | The 17-bytes-an-entry key estimate closed deep groups at about 30 000 entries; the group counts and models built on it were wrong | Coordinator: FOR-width key estimator. Group counts recomputed (table in "Writing a group"), together with Q2, Q3, the e-shop, `facet-sel`, the cache test (≤ 8 MiB lookup chunks, ≤ 48 MiB in all) and the writer, cursor and scan memory. `lsm_compact_all` rewrites every run (`lsm.rs:2311–2315`), so exit 3 runs deep groups (≈ 260) |
| spec | agent review round 2 (R2-M1, medium) | Step 1 did not route a continued last sequence to the merge | Step 1 goes to step 5 for a sequence of `S` that is continued (the last of a `continued` group or the first of a `continues` group). Test `continued_last_sequence_at_max_1_over_one_source` |
| spec | agent review round 2 (R2-M2, medium) | Continuation fired only when one sequence alone reached 2^20, not when the group did | The writer closes inside a sequence when the group's entries reach `max_group_entries`; test `continuation_starts_when_the_group_reaches_the_bound` |
| spec | agent review round 2 (R2-M3, medium) | The continuation bound was not configurable, and `multi_get`, galloping, range scans and compaction across a continuation were unspecified | `RunOptions::max_group_entries` (≤ 2^20; tiny 32); point read and fetch step across `continued` groups; tests for the fetch oracle with continuations, a `RowId` range across one, and compaction/GC copying |
| spec | agent review round 2 (R2-M4, medium) | The orphan hook's place, and the failed-install case, were unclear; the suspended test was vacuous | Hook in `Checkpointer::install` after a successful `write_manifest`, which covers checkpoints and `install_edit` (`lsm.rs:2144`), not `extend_lease`. A failed install keeps the set. New tests `deferred_scan_survives_a_failed_install` and `deferred_scan_runs_at_an_lsm_install`; `tests/lsm.rs:179`'s test is rewritten and renamed |
| spec | agent review round 2 (R2-M5, medium) | Q2's 2.8 × and 2.9 × figures disagreed and left no margin | Coordinator: A10 checks Q2/Q3 locally against DuckDB 1.1.3; above 2.6 × it applies word-wise unpacking and no sequences without row ids (≈ 240 lines budgeted, plus the cuttable pass-through ≈ 60). One figure set: 2.8–3.2 × without the levers, 2.0–2.3 × with them |
| spec | agent review round 2 (R2-M6, medium) | Scan memory was unbounded with up to 21 sources decoding whole slots for the merge | The merge records `(source, group, put index)` and gathers at chunk end, so no slot is decoded whole. Bound `21 × 512 KiB + 2 × max × slots × 16 B` (≈ 10.5 MB), checked by `scan_memory_is_bounded` |
| spec | agent review round 2 (R2-M7, medium) | The table-columns lookup against the projection scan was not reported; no rationale for 3 × | Reported at every point (exit 5). Rationale: the projection is a resident, decoded, merge-free upper bound; within 3 × of it the column table still beats the row store by an order of magnitude, and 3 × is P2's own factor for analytics |
| spec | agent review round 2 (R2-L1, low) | The D4 ratios disagreed across sections | One set everywhere: 0.9–1.3 × (0.1 %), 0.55–0.75 × (1 %), 0.6–0.75 × (3 %) |
| spec | agent review round 2 (R2-L2, low) | ADR-0034 decision 2 adjusted the `distinct` sum per sequence | Per group with `continues` (ADR-0034 and the open checks) |
| spec | agent review round 2 (R2-L3, low) | `ValueChunk` was immutable but marked `Full` | Its `Checked` level is fixed at construction; the fused result is held in the scan's `FusedCheck` |
| spec | agent review round 2 (R2-L4, low) | Structural chunks lacked an overflow-safe addition | New rule G16 (V): checked `base + delta` on chunks not fully checked; an overflow is G7; test `structural_reads_use_checked_addition` |
| spec | agent review round 2 (R2-L5, low) | Q3's model missed G3's structural pass | Added (≈ 10 ms without lever 2, 0 with it) |
| spec | agent review round 2 (R2-L6, low) | The excluded slice counted positions | It counts the slice's distinct sequences, as units and in `rows_skipped`; test `excluded_slice_counts_sequences` |
| spec | agent review round 2 (R2-L7, low) | The cut list's A2 entry could not apply after A6; no re-estimate rule; DICT per-entry `select` was split across items | A2 dropped from the list; each cut lowers the projection by its estimate × 3.1; DICT per-entry `select` belongs to A7 only, and A10's pass-through lever is the new third entry |
| spec | agent review round 2 (R2-L8, low) | Compaction memory figures were inconsistent | ≈ 15 MB of cursors plus ≤ 5.3 MB of builder, ≈ 20 MB in all, everywhere |
| spec | agent review round 2 (R2-L9, low) | ADR-0019's compaction-block item had no amendment | An amendment note (proposed) in ADR-0019: compaction counted in groups, outside the per-hold invariant; a skipped group is one read-hold unit |
| spec | agent review round 2 (R2-L10, low) | The analytics pacing rule when behind was unstated; exit 4's ratio could include `check_stock` | A late query skips to the next slot (`analytics skipped` reported); exit 4 reads per-query captures (`capture_scan_stats`) |
| spec | agent review round 2 (R2-L11, low) | New counters landing with their items make "fails before" a compile error | Every counter lands in A0 on today's code, so each test fails on an assertion at its parent commit |
| spec | agent review round 2 (R2-L12, low) | Exit 13's Q2/Q3 gate of 1.05 × was below the noise | ≤ 1.1 × (coordinator) |
| spec | agent review round 2 (R2-L13, low) | "The size of 24b" was wrong | Phase 25a's 10 500–15 400 inserted lines are 1.3–1.8 × 24b's 8 368 |
| spec | agent review round 3 (R3-H1, high) | `BatchStream::pull` copies row by row (the reviewer's replica: 10–21 ns a row against 0.4–0.7 ns for a bulk extend), which the cost models missed | Coordinator: the bulk append (`Column::append` per column, row ids included, when no own write falls in the chunk's id range) is mandatory, in A6b (own-write merging belongs under the scan's `ultra` review), and off the cut list. Q1, Q2 and the table-columns lookup's output re-derived. A0 measures `pull`, the executor's `rows`/`group_of` and the per-call cost locally, and the model is updated before A3. A10 escalates if local Q2 or Q3 is above 2.8 × after the levers. Test `bulk_append_equals_per_row_pull` |
| spec | agent review round 3 (R3-H2, high) | Lever 2 could not apply: slices are bounded at `work_batch`, and bounds, `examined_through` and row ids need sequences | Lever 2 redefined via dense clean groups (`clean ∧ last_seq − first_seq + 1 = entries` ⇒ `seq[i] = first_seq + i`). Bounds and ids are computed, the sequences chunk is not read, and there is no `row_ids` flag. G3 for dense groups moves to G15 and is listed under "What is trusted" (ADR-0034 decision 5). Tests `dense_group_reads_no_sequences_chunk` and `non_dense_clean_group_reads_its_sequences`; fetches use dense positions too |
| spec | agent review round 3 (R3-M1, medium) | `FusedCheck::fold(…, out: &Column)` could not fold `select` or DICT | `decode_range` and `select` take `Option<&mut FusedCheck>` and fold inside their decode loops from the raw values (FOR deltas, DICT codes, RLE runs, offsets, NULLs). `fused_check_folds_contiguous_slices` covers `select` slices, mixed slices, DICT and NULLs |
| spec | agent review round 3 (R3-M2, medium) | The F-mode definition was stale; `finish` lacked G9 and G13; the fused test was too narrow; dropped streams and cached chunks were unaccounted | F mode now names the fused completion. `finish` adds G9 and G13 (from the folded minimum, maximum and NULLs). `scan_fuses_the_check_across_slices` covers a chunk spanning ≥ 2 calls with earlier `Ok`s, DICT with an unused entry (G8), a filter-column error through `select`, and a gathered chunk ending with `fused_abandoned = 1`. A dropped stream counts live checks as abandoned. Cached `Full` chunks count in `values_checked_cached`, and exit 3 gates the sum |
| spec | agent review round 3 (R3-M3, medium) | Scan memory: winners were held to chunk end, and the per-source bound ignored long last sequences and the output's heap | Winners are flushed when a source leaves a group and at chunk end. Per source: one group's needed chunks (≤ `group_bytes` plus the last sequence's encoded bytes), plus the output's heap, text included. `scan_memory_is_bounded` adds a long last sequence and tiny groups; ADR-0034 decision 8 updated |
| spec | agent review round 3 (R3-M4, medium) | The orphan hook's position and error handling were ambiguous | Runs after `write_manifest` returns `Ok` and before `install` returns ("after `retire_replaced`" removed). Errors are swallowed: deletions suspended, names kept, `install` returns `Ok`. `deferred_scan_keeps_names_after_a_failed_remove` asserts `Ok` from `install` and `install_edit` and the swapped version |
| spec | agent review round 3 (R3-M5, medium) | `max_group_entries` was not a hard cap, could be below the deep target, and was missing from `LsmConfig` | A hard cap (a boundary close, or continuation flags inside a sequence); validated ≥ the deep `group_entries`; tiny 128; an `LsmConfig` field. Tests `no_group_exceeds_max_group_entries`, `max_group_entries_below_the_deep_target_is_refused`; `a_sequence_above_the_bound_continues` kept at a lowered bound (64 with targets 16/64) |
| spec | agent review round 3 (R3-M6, medium) | Exit 3 kept a stale "Q2 2.4–2.9 ×, Q3 ≈ 1.1 ×"; the cut rule had two thresholds | Stale figures removed; one figure set (≈ 2.8 × / 1.7 × without the levers, ≈ 1.8 × / 1.3 × with them). One threshold, 18 500; above it, after the list, the coordinator decides |
| spec | agent review round 3 (R3-L1, low) | The estimator and the `sel_col` table disagreed on `pad` | `pad` counted at 30 bytes (26 + 4 for PLAIN at most), giving ≈ 14 600–14 900 rows and ≈ 67–69 deep groups; the text, the model and the goldens follow |
| spec | agent review round 3 (R3-L2, low) | Writer memory wording | A group can exceed `group_entries` only by its last sequence; the bound is `max_group_entries` (spec and ADR-0019 note) |
| spec | agent review round 3 (R3-L3, low) | Step 3 left a non-isolated boundary group unhandled | Such a group is loaded and goes to step 4, which bounds its slice at `b` |
| spec | agent review round 3 (R3-L4, low) | Wrong test location | `checkpoints_flushes_and_compactions_run_concurrently` is at `crates/rizzdb-txn/tests/lsm.rs:499` |
| spec | agent review round 3 (R3-L5, low) | The interim scan over format 2 between A4 and A6 was unlisted | A4 adapts `merge_all` to format 2 (≈ 120 lines; whole slots, no `FusedCheck`), so `scan_fuses_the_check_across_slices` fails at A6b's parent commit |
| spec | agent review round 3 (R3-L6, low) | Q3's fused gate was exact although Q3 gathers two slots | `rows ≤ values_checked_fused + values_checked_cached ≤ 1.01 × rows`, with `fused_abandoned` reported |
| spec | agent review round 3 (R3-L7, low) | A9's typed MIN/MAX and the Fx fallback were not cuttable | Third entry of the cut list (≈ −370) (coordinator); the pass-through left the list (now mandatory, R3-H1) |
| spec | agent review round 3 (R3-L8, low) | Exit 5 compared with `p24b-pre`'s figures although pre is now compacted | Gates read `p25-pre`; the `p24b-pre` ratios in the cost model are context only |
| spec | agent review round 4 (R4-H1, high) | The bulk-append cost was 10 × too low (1.5 ms for 3 × 10 M values at 0.5 ns) | Re-derived at 0.5 ns a value: the copy case is 15 ms for Q2 and 10 ms for Q1. A6b adds a mandatory move-through (an empty `current`, no own write, a chunk of ≥ `stream_batch_rows / 8` rows: the batch is handed over, capped at `stream_batch_rows`). Both cases are modelled: Q1 and Q2 move through, and Q3 is bulk-appended. Q2: 94 / 82 ms (copy case 95.5 / 83.5). Q1: 58.5 / 52.5 ms (copy 63.6 / 57.6). Propagated to exit 3, Risks, decision 18 and A10 |
| spec | agent review round 4 (R4-H2, high) | Dense groups were both baseline (ADR-0034) and A10's lever 2 | Coordinator: dense groups are baseline in A5/A6a, and their ≈ 80 lines moved from A10 to A6a (A5 keeps only the +10 for positions, so nothing is counted twice). Word-wise unpacking is the only lever. Decision 18, A10, the size table and the cost tables are restated |
| spec | agent review round 4 (R4-M1, medium) | Q3's rows summed to 61 ms, not the stated 55 | Rows re-derived with dense groups (no sequences read): 15 + 5 + 9 + 1.5 + 1 + 15 + 0.5 + 3 = **50 ms** (1.6 ×); 44 ms (1.4 ×) with word-wise unpacking. Exit 3 updated; the R3-M6 row's figures are superseded by this one |
| spec | agent review round 4 (R4-M2, medium) | Stale Q1 figures in exit 3's Reported bullet; the R2 memory formula in exit 2 | Q1 is 58.5 ms (5.9 ×) and 52.5 ms (5.3 ×). Exit 2 states the R3-M3 bound, with numeric limits per case: ≈ 11.11 MB (21 deep sources), ≈ 200 KB (long last sequence), ≈ 153 KB (tiny groups, with the tiny `group_bytes` 4 KiB) |
| spec | agent review round 4 (R4-M3, medium) | Escalation rules and the per-call measurement were undefined | A0 escalates before A3 if the updated model exceeds 2.8 × with the lever. The per-call cost is measured as the time difference between `work_batch` 1 024 and 65 536, divided by the call difference, which excludes per-row work. A0 times an `extend_from_slice` replica (`i64` plus `Vec<bool>`) |
| spec | agent review round 4 (R4-M4, medium) | `FusedCheck` folding gaps: Text G13, FLOAT and BOOL extremes, RLE across slices, entries sorted | PLAIN Text and Json are exempt from the fused G13 (left to Full); DICT's minimum and maximum come free from the used entries. FLOAT and BOOL extremes are listed; RLE keeps the last run's index and value; `finish` checks that the entries are sorted |
| spec | agent review round 4 (R4-M5, medium) | `bulk_append_equals_per_row_pull` lacked counters, an oracle and edge cases | Counters `stream_rows_moved`, `stream_rows_bulk` and `stream_rows_per_row` land in A0 (fails before). The oracle is `txn.rows`. Cases: an own write at the last id; one in `(last id, examined_through]`; an own delete; an unmerged own write below the first id; a partly full `current` past the cap; NULLs; an empty chunk; both stream cases |
| spec | agent review round 4 (R4-L1, low) | `Column::append` was unspecified | Signature and rules given: the Dict fast path only with `Arc::ptr_eq` and no extras; Text and Dict append per value; `Fetched::Columns` only; an empty range is a no-op |
| spec | agent review round 4 (R4-L2, low) | `groups_loaded`'s definition | "The sequences chunk is read unless the group is dense" |
| spec | agent review round 4 (R4-L3, low) | "Slots" was used for values | `values_checked_fused`, `values_checked_cached` and `finish` count values (puts) |
| spec | agent review round 4 (R4-L4, low) | The fold tests were unpinned | `fused_check_folds_contiguous_slices` is in A6b, with the R3-M1 cases and one planted violation per F rule (G7, G8 use and sort, G9, G10, G13 including a non-tight zone). RLE fold cases are in A8 and a per-entry `select` fold case is in A7 |
| spec | agent review round 4 (R4-L5, low) | Dense fetches and point reads | A5 asserts `chunks_read` = needed slots for a dense group (or 1 + needed slots when timestamps are read; the "1 +" of the finding is the non-dense or `max_ts > T` case). Point reads compute dense positions; in release builds G3 is then checked when a `RunCursor` decodes the sequences, and always in debug builds |
| spec | agent review round 4 (R4-L6, low) | The memory bound's chunk overhead, and its figure | `≤ group_bytes + 6 × (3 + slots) + L` per source. 21 × 512 KiB is 10.5 MiB, about 11.0 MB; with the per-chunk overhead and the output, the deep case's limit is ≈ 11.11 MB (the finding's 11.3 MB is not reproduced by this arithmetic) |
| spec | agent review round 4 (R4-L7, low) | ADR-0034 gaps | Decision 5 adds the release check on decode; Consequences lists density's trusted fields; G2 (and ADR decision 2) add `first_seq ≤ last_key` and `last_key − first_seq + 1 ≥ distinct` |
| spec | agent review round 4 (R4-L8, low) | A10's protocol was loose | The median of 5 warm runs against DuckDB 1.1.3 on one thread on the same CSV; word-wise unpacking above 2.6 ×; escalation above 2.8 × after it |
| spec | agent review round 4 (R4-L9, low) | The tiny-group memory case and the merge's output positions | The tiny case moves to A6a with the flush. The merge reserves output positions (a placeholder value and its validity), and the flush fills them |
| A0 | A0 escalation (coordinator) | A0's measured executor fold (5.3–6.2 ns a row without grouping, 3.7 ns in a post-A9 replica for Q2) put Q2 at ≈ 2.9 × DuckDB with word-wise unpacking, above A0's 2.8 × escalation line (note 1) | Coordinator: the scan is unchanged; A9 gains a mandatory per-batch typed aggregation kernel (lanes, `i64` sums merged before overflow, counts by batch length), not on the cut list (decision 20). Its replica reached ≈ 1.3 ns a row on Q2's shape (gate 1.6 ns), so the model is back at 94 / 82 ms (2.6 × / 2.3 ×); the bulk append is 1.2 ns a value, the copy case 116.5 / 104.5 ms; `next_chunk` stays 1.5 µs. The four measurement-only additions are accepted |
| A0 | review of A0 (M1, medium) | Exit 3's "bytes per row on disk" was never reported | `AnalyticsReport::run_bytes` and `bytes_per_row` (row tree and every tree, `LsmStatus` after the compaction), printed in the counter lines; `du -sb` of the analytics directory in `suite_analytics`; asserted in `eshop_analytics_completes_at_small_scale` (note 1) |
| A0 | review of A0 (L1, low) | The ids-only kind does not isolate the row-image decode on LSM (the projected decode is not memoized, the lazy whole-row one is) | Caveat in note 1; results read the pair with it |
| A0 | review of A0 (L2, low) | The skip path was untested | `eshop_paced_analytics_skips_above_its_capacity`: at 20 000/s, queries + skipped within 5 % of rate × window, skipped > 0, latency p50 ≤ service p50 + 1 ms |
| A0 | review of A0 (L3, low) | The histogram tests did not check the bins (`column_tables.rs`, `tests/eshop.rs`) | Both tests check Σ n_k 2^k ≤ entries < Σ n_k 2^(k+1) against the known entry count, the empty high bins, and (tiny) the block count and full blocks of 16 |
| A0 | review of A0 (L4, low) | No test of the column-primary `lsm-reads` kinds or the ids-only kind; facet-sel's compaction unasserted | `item_8_harnesses_complete_at_small_scale` checks the ids-only kind on every storage and the column table's three kinds; `FacetSelPoint::compactions_after_load`, asserted > 0 for `sel_col` and `sel_proj` and 0 for `sel_row` |
| A0 | review of A0 (L5, low) | `point_values_decoded` counted scan-cursor and compaction reads | Counted in `RunHandle::block_as` for non-eager reads only (note 1) |
| A0 | review of A0 (L6, low) | A9's kernel text implied a pre-pass for the bound and had two NULL rules | "Executor": the bound from the type (`checked_add` and a lane flush for `Int64`), one NULL rule |
| A0 | review of A0 (L7, low) | `record()` could panic during thread-local destruction | `try_with` |
| A0 | review of A0 (L8, low) | The 50 M run's RSS projection was taken on pre code | Note 1: rechecked on A10's code before the run; the run requests `hours: 4` |
| A0 | review of A0 (L9, low) | A1's fails-before test would fail on a compile error | `CheckpointStats::runtime_orphans_deleted` lands in A0 (always 0) |
| A1 | review of A1–A2 (M1, medium) | A persistently unremovable frozen name suspended every deletion for good (`checkpoint.rs` `remove_deferred` with the engine's cleanup): 10 checkpoints left 12 manifests, `deleted = 0` | The scan is attempted once: a failed remove drops the remaining names (left to the next recovery) and never suspends the general deletions. Spec "The runtime orphan scan" step 4, exit 6, the ADR-0018 note and note 2 amended; `deferred_scan_drops_names_after_a_failed_remove` (ten installs under the fault, old manifests deleted, the next recovery reports the name) and `an_unremovable_frozen_orphan_does_not_stop_cleanup` |
| A1 | review of A1–A2 (M2, medium) | The tightened concurrent test failed about 1 in 300 tiny runs: a quiet reopen's orphans waited for a real install, which a checkpoint with nothing dirty never made (also L1) | The engine's no-op rule calls `Checkpointer::install_for_deferred`: with frozen names waiting it installs a copy of the current manifest; spec step 1 and note 2; tests `install_for_deferred_runs_the_scan_without_other_changes` and `a_checkpoint_without_commits_deletes_the_frozen_orphans`; 300 tiny runs of the concurrent test, 0 failures (note 2) |
| A1 | review of A1–A2 (L2, low) | The `!stranded` check is dead under the bound; `install_edit`'s `Ok` unasserted; the crash test's assertion was tautological; test locations differed from the plan | The check stays as defense in depth with a comment, and the test plan records why no stranded case is built; `an_unremovable_frozen_orphan_does_not_stop_cleanup` asserts the flush's `Ok` and swap; the crash test requires every surviving frozen name in the reopen's `orphans_kept` or `orphans_deleted`; the test plan lists the tests where they are |
| A2 | review of A1–A2 (L3, low) | `facet_plan_only` could let the plan be optimized away and skipped the guard silently | The plan is `black_box`ed; the doc says it skips the read guard and is measurement only |
| A2 | review of A1–A2 (L4, low) | `facet_plan_measure_completes_at_small_scale` asserted a timing order | Replaced by non-timing checks (every figure measured, the rule's formula) |
| A4 | review of A3–A4 (H1, high) | Group building was quadratic: `GroupBuilder::estimate` folded every sequence and timestamp, and ran per new sequence from `close_before` and again from `RunWriter::bytes` (`group.rs:416–447`, `run.rs:843`, `compact.rs:712`); 262 144 deep entries took 6.9 s | Running sequence and timestamp extremes, updated in `push`, make the estimate O(slots); goldens unchanged. 262 144 one-version entries at the deep bounds: 6.46 s → 0.115 s to write, 13.67 s → 0.112 s with `bytes()` per entry (release). Debug builds count the estimate's work (`GroupBuilder::estimate_work`); `group_estimate_is_constant_per_entry` bounds it at `1 + slots` a call (note 5) |
| A4 | review of A3–A4 (M1, medium) | G2 accepted a last group flagged `continued` (`decode_directory`, `group.rs:271–319`) | Refused after the loop ("G2: the last group is continued"); a case in `group_rules_reject` (fails before) |
| A4 | review of A3–A4 (M2, medium) | A width change closes a group inside a sequence, so `ADD COLUMN` plus random updates fragments groups | Coordinator: the format is not changed now. Known limits states the scenario and that `continued` no longer implies a full group, for A5 and A6a; note 5 records the deferral |
| A4 | review of A3–A4 (M3, medium) | `compaction_copies_values_without_rows` and `run_cursor_holds_one_group` were deferred without an owner | Coordinator: both move to A5 and are required there, before A6b's crash campaign (work items A5 and A6b, test plan). Note 5 says that until then the ≈ 20 MB compaction bound and cache isolation do not hold, since `block_for_scan` inserts compaction inputs into the cache (`run.rs:1871–1888`) |
| A4 | review of A3–A4 (L1, low) | Missing tests: the directory's exactness after flush, compaction and spill; G14 and G15 in `group_rules_reject`; the open checks' sums; `fused_check_folds_contiguous_slices` unpinned | `directory_is_exact_after_flush_compaction_and_spill` (`column_tables.rs`, through `Engine::lsm_row_runs` and `CheckedGroup::recomputed_meta`, with continuations, tombstones and a replay's spills); a G14 case; G15 documented as unable to fail after G2 (its fields are checked by G3–G5 and G13; `clean` follows from G2), in the test's doc and the test plan; `open_checks_reject_the_sums` (Σ entries and Σ distinct at open and through `decode_directory`); the fold test pinned to A6b in the test plan |
| A4 | review of A3–A4 (L2, low) | The cache path decoded key chunks structurally although `CheckedGroup` claims every check (`RawGroup::decode_keys`, `group.rs:708–710`) | `RawGroup::decode_keys_full` (`PackedU64::full`) on the cache path; the scan's `decode_keys` stays structural. A `group_rules_reject` case: a key chunk whose base is not the minimum decodes for the scan and is G7 on the cache path (fails before) |
| A3 | review of A3–A4 (L3, low) | No property test of `PackedU64::gallop` | `gallop_equals_partition_point`: random non-decreasing arrays, any start, probes at, between and beyond the values |
| A3, A4 | review of A3–A4 (L4, low) | Untested: PLAIN offsets' minimal width (`encoding.rs:1055`), the DICT/PLAIN tie-break (`encoding.rs:1336`), the continues/continued pairing (`group.rs:250`), the PLAIN Text G13 zone check at decode | `plain_offsets_need_the_minimal_width` (full check and fused `finish`), `dict_wins_a_tie_with_plain` (a tie found by search, then encoded); two pairing cases and a PLAIN Text zone case in `group_rules_reject` |
| A4 | review of A3–A4 (L5, low) | The span `last_seq − first_seq + 1` could overflow (`group.rs:101`, `:242`) | Checked arithmetic in `GroupMeta::dense` and G2; `a_full_span_does_not_overflow` (fails before: a debug overflow panic) |
| A3 | review of A3–A4 (L6, low) | `FusedCheck::begin` advanced `next` before decoding, so a slice that failed part-way left the check looking complete (`encoding.rs:478`) | `next` moves after the slice is folded whole; a failed slice abandons the check. `a_failed_slice_abandons_the_fused_check` (fails before) |
| A4 | review of A3–A4 (L7, low) | The engine tests' `small_column_blocks` kept `max_group_entries` at the default, so no continuation ran end to end | `max_group_entries` 16. That alone produced none (the workloads keep one version per row and run), so `a_column_compaction_of_a_continued_sequence_crashed_at_every_operation` adds a pinned reader and 40 versions of one row; the 300-run local campaign was rerun (note 5) |
| A5 | coordinator (after the review of A3–A4, M3) | Cache isolation: compaction inputs entered the block cache (`block_for_scan`) | Compaction and GC input cursors read without the cache; acceptance test `compaction_inputs_do_not_fill_the_cache` (cold runs leave it empty, warm runs leave its resident set, inserts, hits and misses unchanged); the ≈ 20 MB bound restored in note 5 (note 6) |
| A5 | A3–A4 review DoD (tiny step) | `filtered_counts_over_an_index_built_online` hung 828 s after a `wait_for_index` timeout: its writer never stopped when the main closure panicked (`crates/rizzdb-txn/tests/facets.rs`) | A drop guard sets the stop flag, so the timeout fails the test; the 60 s bound is unchanged (note 6) |
| A5 | review of A5 (1, high) | `read_chunk`'s rules were untested: removing G3, G4, G4 against the index, `check_zone`, `check_timestamps` or the full slot check left every test passing (`run.rs` ≈ 2237–2330) | `chunk_reads_check_every_rule` (`row_groups.rs`): through `RunHandle::chunk` and through a `get_sorted` fetch, G3, G4 within a sequence, against the index and across a continuation, G5, and on a slot G7 (also an overflowing base, G16), G8, G9, G11, G12 and G13, each by `starts_with(rule)`; `compaction_outputs_pass_the_chunk_rules` (G13 and the directory on a compaction's outputs with NULLs and a nulled slot). Mutation check: each of the seven checks removed in turn fails the test; a zone that counts NULL placeholders fails the compaction test. The continuation check now runs before the last-against-index one, and a value error's reason starts with its rule (`… (slot c)`) |
| A5 | review of A5 (2, high) | `Levels::versions` seeked a row-read cursor per key, which rebuilt the key's group (`group_from_chunks`, O(group)) for every key of GC's `retained_values` | `RunHandle::versions_of`, the point path into continued groups, used by `Levels::versions` for format 2; `versions_read_the_point_path` (6 chunks a key for groups of 64 and 4 096). `workload_matches_the_shadow_oracle` (column): median 6.4 s against the parent's 6.0 s (note 6) |
| A5 | review of A5 (3, medium) | A row-read cursor held ≈ 60 bytes an entry, above the spec's 17 | The cursor keeps only the row keys (8 bytes an entry) and reads timestamps, kinds and slots in place; its current row is built on first use. `row_read_cursor_holds_17_bytes_an_entry`: 8.01 bytes an entry |
| A5 | review of A5 (4, medium) | The level cursor's isolation was untested | `compaction_inputs_do_not_fill_the_cache` adds an L0 plan with a non-empty level 1; flipping `LevelCursor::new_as(.., true)` in `over_runs` fails it |
| A5 | review of A5 (5, low) | `chunk_charge_matches_its_allocation`'s slack hid the rank terms | A group of 65 536 entries and a slack of 48 bytes (measured 33–39); dropping either rank term fails it |
| A5 | review of A5 (6, low) | Eviction at drop was untested | `dropping_a_run_evicts_its_chunks`: bytes and entries back to 0; leaving out the last slot's part fails it |
| A5 | review of A5 (7, low) | A failed value read as NULL (`Values::Chunks`) or as a tombstone (`EntryRef::value`) | Both `expect` with the invariant stated (fully checked chunks and a group checked whole read every value); the row build itself returns the error |
| A5 | review of A5 (8, low) | Single-key point reads always read the timestamps; their row-tree callers drop them | `RunHandle::get_value`, `Levels::get_value`, `point_read_value`, used by `TableReader::get` and `get_by_key`; `untimed_point_read_reads_no_timestamps`; note 6 amended; the `max_ts` exception documented on `multi_point_read_projected` |
| A5 | review of A5 (9, low) | `crashes_in_every_build_step` hopped seeds | The interleaving is seeded by `seed` alone and a commit follows each step entering a phase, so the stride-1 sweep covers every step by construction; seed 23 restored, every step and the flag asserted; seeds 23–28 and tiny pass |
| A5 | review of A5 (10, low) | The build-transient term counted every format-2 run and measured `read_block` | Cursors = level-0 runs + non-empty deeper levels, each charged the peak of a real `RunCursor::seek` walk with every row touched (38 / 77 KiB at 25 000 / 100 000 rows); the flatness check stays meaningful (`rizzdb-bench` now depends on `rizzdb-lsm`) |
| A6a | review of A6a (1, medium) | `Column::set_from` decoded a `Dict` source's code before checking its validity: the junk code of a NULL slot panicked (`batch.rs:307`) | Only a valid slot is decoded (a NULL writes NULL); the logical-type check is documented as debug-only and the panic names the variants; `set_from_copies_every_type_and_null_slots` (every type, a NULL source, the `Dict` junk code; fails before) and `set_from_panics_out_of_range_and_into_dict` |
| A6a | review of A6a (2, medium) | Some rules were caught only by the property test | Deterministic tests, each mutation-checked: `a_zone_excluded_continued_group_is_not_skipped` (M13: a skip ignoring `continued`), `a_group_ending_at_another_head_is_merged_there` (M14: `last_seq > b`), `a_continued_single_sequence_group_is_merged_at_its_boundary` (M1), `group_winners_are_gathered_into_their_rows_before_a_continuation` (M6: no flush before the continuation; M7: `set_from` from the wrong source row), `a_local_slice_filters_its_candidates_only` (M17: a local slice treated as contiguous) |
| A6a | review of A6a (3, low) | `scan_memory_is_bounded_with_tiny_groups` never merged (disjoint keys) | The rounds update one key set: every level-0 run holds every row, the scan merges all 60 rows across the 21 sources (asserted), and holds at most 9 908 bytes between batches |
| A6a | review of A6a (4, low) | `own_writes_over_bulk_slices` ran at one chunk size; the `continues` clauses of `try_skip` and `continued_head` are unreachable; the generator's hot rows were always the smallest key | The test runs at `work_batch` 1, 3, 17 and the default; the clauses are `debug_assert!(!continues)` with the reason (a `continues` group is entered by the merge that crosses into it); hot rows are any live row |
| A6a | review of A6a (5, pre-existing) | `representations_load_after_crash` occasionally ran for minutes: after the halt each stalled commit waited the 60 s `stall_timeout`, also for a poisoned engine | `admit_storage` fails a poisoned engine's stalled commit with `Poisoned` at once (`a_stalled_commit_of_a_poisoned_engine_fails_at_once`, fails before); the two crash suites use a 50 ms `stall_timeout`. The reproducer seeds take under 0.3 s; 40 runs, none slow (note 7) |
| A6a | A6a review DoD (pre-existing) | `a_banded_index_equals_single_indexes_over_derived_columns`'s coverage check failed for seeds whose random history had no prune without snapshots (`facet_cross_check.rs`; seed `8670737701857386876`, about 1 run in 40, every storage) | The history forces each prune kind once if it has none by then (with pins at commit 19, without at commit 39); the assertion is unchanged. The seed passes; 40 random runs pass |
| A6a | A6b implementation | A6a's `scan_memory_is_bounded_with_tiny_groups` measured neither the scan's chunks nor a mid-scan state: its 60 rows never filled an 8 192-row batch, so the heap was sampled only after the scan ended, and the load's point reads had put the chunks in the block cache, outside the count (the recorded 9 908 bytes) | The test runs without a block cache and with 16-row batches: 25 916 bytes held against 153 450; the deep and long-last-sequence cases (A6b) run the same way (note 8) |
| A6b | review of A6b (1, medium) | The memory-bound tests were blind to leaks: a scan that never released a group (`mem::forget` in `next_group`) passed all three cases; the deep and long-sequence cases had one group per source, only the newest source read slot chunks, and the limits came from the spec's formulas (`column_scan.rs`) | Each case gives the sources several groups (tiny: run 0 has 10; deep: groups of 256 entries, 15 or more runs with several; long: three groups, the last holding the hot sequence) and rows every source decides (round `r` updates the keys with `k % 20 ≥ r`), and asserts besides the spec's limit a bound from the runs' real chunks (`chunk_bound`: per run, its largest group's sequences, timestamps, kinds and output slot chunks, plus 256 bytes a chunk and 24 KiB of scan state). Held/bound: tiny 36 172 / 51 919, deep 87 652 / 103 695, long 51 836 / 66 606. The forget mutation now fails each (148 844, 497 236 and 85 156 bytes) |
| A6b | review of A6b (2, low) | `collect_checked` was relaxed for every stream | The row path (`txn.rows`, `rows_columns`) keeps every batch but the last full; a column stream's batches before the last hold at least `max(1, max / 8)` rows (its chunks of 50 are below `max`, so no split remainder) |
| A6b | review of A6b (3, pre-existing) | `filtered_counts_over_an_index_built_online` failed about 1 run in 150 on column and LSM storage, origin/main too: the online build takes its snapshot after the writer's first commits, so the `visible_ts()` sampled when `create_index` returns can lie below the index's coverage (`maintenance.rs:345`), and `wait_for_index` returns `false` at once | `index_on` retries with a fresh `visible_ts()` (up to 10 times). 300 runs of the test (three storages each): 0 failures |
| A6b | review of A6b (4, low) | (a) a correct debug assertion was removed on a wrong claim; (b) no test of a cached chunk decoded with a gap; (c) the `append` property test never took the `Dict` fast path; (d) no chunk at exactly the move-through size, no test of `begin_sequence` in `push_columns`; (e) `crc_bytes` understates; (f) A7 must not rely on the DICT order before `finish` | (a) restored, note 8 corrected; (b) `a_cached_chunk_decoded_with_a_gap_counts_nothing` (a point read fills the cache, a memtable entry inside the group: nothing counted); (c) the property test builds a `Dict` target over the source's dictionary `Arc`; (d) a 2-row chunk case in `bulk_append_equals_per_row_pull` (moved), `last_sequence_bytes_is_the_same_through_push_columns`; (e), (f) in note 8. Mutations, each caught: a cached chunk advancing past a gap, cached chunks counted as abandoned, no `begin_sequence` in `push_columns`, move-through at `>` instead of `≥`, `append` copying extra codes and a wrong validity in the fast path (both through the property test) |
| A6b | review of A6b, DoD | The DoD and the column run after the fixes | At `cc68559`/`a5ed391`: nextest 1 259 passed (1 skipped), doc tests, loom, docs, fmt, disallowed pass; clippy failed on two conversions in the new long-sequence test (fixed in `a5ed391`, then clean); the tiny run stopped at `swaps_install_under_saturation` (`projection_tests.rs:625`, its 10 s deadline under saturation: load-sensitive, unrelated) and passed on the one rerun (1 259 passed); the `RIZZDB_STORAGE=column` run 1 259 passed. No campaign: the format, the scan and the stream are unchanged beyond the restored debug assertion |
| A7 | review of A7 (1, medium) | Step 1's gather branch was untested for NULL filter values: a mutation letting a NULL pass survived every `rizzdb-txn` test (`colscan.rs`, the `else` of step 1) | `late_materialization_decodes_the_kept_rows` filters the nullable text column, version `v` of key `k` written as `row(k, 9k + v)` so some newest versions are NULL, with 9 versions a row (gathered) and 2 (decoded): the rows are the non-NULL newest versions. The mutation now fails |
| A7 | review of A7 (2, coordinator decision) | Rule 2's `8k ≥ n` decoded `R ≫ n` values for a local slice of many versions a row (a hot row, or no filter at all) | Rule 2 is `8k ≥ R` (spec rule text, the exit-2 formula and note 10 amended); without a filter a local slice with `R > 8n` gathers at the candidates. Bulk slices are unchanged and the eshop pin stays `n + 2f`. Cases on both sides of the new edge (`R = 64`: 8 and 7 kept; `R = 159`: 20, 19 and 10); mutations `>` for `≥` and `n` for `R` fail |
| A7 | review of A7 (3, low) | The two A6b tests switched to sparse filters lost their dense cases | Kept as extra cases: a dense filter reports the planted G8 through step 2 (`scan_fuses_the_check_across_slices`) and counts both cached chunks (`cached_full_chunks_count_as_values_checked_cached`) |
| A7 | review of A7 (4, low) | `filter_evaluations` was not asserted | Asserted exactly: the non-NULL values of `R` when step 1 decodes, of the `n` candidates when it gathers; mutations counting NULLs in either branch fail |
| A7 | review of A7 (5, optional) | A redundant `k > 0 &&` | Dropped: `8k ≥ R` excludes `k = 0` (commented). Mutation check after the review: 16 of 16 caught (the 12 of note 10 with step 2's new form, NULLs passing, NULLs counted in each branch, step 2 at `n`) |
| A7 | review of A7, DoD | The DoD, the column run and the campaign after the fixes | At `97cf732`: nextest and the tiny run 1 260 passed (1 skipped), doc tests, loom, docs, fmt, clippy, disallowed pass; the `RIZZDB_STORAGE=column` run 1 260 passed; no rerun. The read path changed (rule 2), so the 300-run `release-checked` campaign: 300 passed, 0 failed |
| A9 | A9 escalation (coordinator) | Q2's kernel above 1.6 ns a row locally (1.43–2.66 ns in three runs) | Time-boxed investigation: median of 9 pinned runs 2.37 ns (IQR 2.27–2.43); no `perf` or PMU on the VM, in-process timers instead; a per-batch min/max pre-check was slower and reverted; the per-query setup left the batch loop. Gate missed locally, recorded in note 11; A10's DuckDB ratio on GCP decides |
| A9 | review of A9 (1, medium) | The first keys fixed the slots for the whole query: an outlier first key left 1 of 100 001 rows to the kernel; Date keys spanning more than 65 536 days and Timestamp keys rarely reached it | Re-base at batch granularity (coordinator): the rest of a batch whose range fits 65 536 values and whose re-base is amortized (rows since the last ≥ slots) flushes the slots' totals into the groups and re-bases; otherwise today's path. `the_kernel_rebases_at_batch_granularity` (outlier first: 100 001 of 100 001; alternating ranges; not amortized); the condition and the flush mutation-checked (note 11) |
| A9 | review of A9 (2, low) | Removing the `i64::MIN` clamp of the growth passed every test | Key modes near each extreme in the property test (40 000 values from it, so windows reach the clamp; 140 000 rarely fit one), `growth_is_clamped_at_the_i64_extremes`, and a debug assertion that every slot's key is an `i64` (a window past `i64::MAX` holds no row, so that clamp was otherwise unobservable): both clamps' removals fail |
| A9 | review of A9 (3, low) | No Decimal, Date or Timestamp key, no AVG of a Decimal | Decimal (`d`) and Date (`dt`) keys and `avg("d")` in the property test's queries (small Decimal keys with the small key span), and `decimal_and_date_keys_run_on_the_kernel` (both keys on the kernel path, equal to the oracle). Timestamp keys share the `I64` path |
| A9 | review of A9 (4, info) | The kernel stopped part-way through a batch | The decision for the rest of a batch is now made over its whole key range (re-base or today's path); a part-way hand-over remains when that range is wider than 65 536 or the re-base is not amortized (note 11) |
| A9 | review of A9, DoD | The DoD and the column run after the fixes | At `756e8a0`: nextest and the tiny run 1 268 passed (1 skipped), doc tests, loom, docs, fmt, clippy, disallowed pass; the `RIZZDB_STORAGE=column` run 1 268 passed; no rerun. No storage path changed: no campaign |
| A10b | review of A10/A10b (`6f1828a..3b86118`; 1, medium) | `crates/rizzdb-txn/src/lsm/colscan.rs:1322`: a clean slice ended at `q.min(p + units)`, and `units = max - examined`: `next_chunk(usize::MAX)` after a chunk ending inside a clean group overflowed (debug: panic; release: wrapped, dropping the rest of the table, 3 of 50 rows) | The slice ends at `p + units.min(q - p)` (no addition of `units`; `44b0e84`). `a_huge_max_after_a_partial_clean_group_keeps_every_row` (the reviewer's case; debug and release, both fail on the old bound). No other addition in the new fast paths takes `max` or `units` (`p..p + 1` has `p` below the group's length; the row ids add positions to `first_seq`) |
| A10b | review of A10/A10b (2, minor) | `Out` reserves `max.min(8 192)` per `next_chunk` | Left as is (coordinator: fine; an estimate by the rows left would need the slice before the reservation) |
| A10b | review of A10/A10b, DoD | The DoD, the column run and a campaign after the fix and the column fraction (`9fbbecd`) | At `44b0e84`: nextest and the tiny run 1 274 passed (1 skipped), doc tests, loom, docs, fmt, clippy, disallowed pass; the `RIZZDB_STORAGE=column` run 1 274 passed; no rerun. The scan path changed: a 100-run `release-checked` campaign (seeds 1000–1016 for reference and LSM, 1000–1015 for column, × 0 % and 50 % async): 100 passed, 0 failed. An earlier DoD of `9fbbecd` failed three load- and timing-sensitive bench tests (`eshop_paced_analytics_*`, `a_backfill_stays_within_its_buffer_plus_8_mib`: "File exists") and `swaps_install_under_saturation` because two nextest runs of the same target overlapped (a run started before the column run had ended, sharing `CARGO_TARGET_TMPDIR`) next to the review's worktree tests; not counted, superseded by this run |
| A10c | review of A10c (`d9c696b..56d066a`; no findings) | An independent review checked version resolution (memtables, L0 in order, deeper levels; Absent only outside every group of a grouped run), cursors, id order and stretch assembly, schema widths (default and NULL), counters and the G checks, and panics; nothing reproduced. Gaps: the commit's proptest never reaches level 2 or runs without groups; `bitmap_plans_equal_the_row_path` requires no automatic bitmap plan on column tables | The reviewer's proptest is adopted as `crates/rizzdb-lsm/tests/column_gather_equals_per_key.rs` (L0, levels 1–3 split into runs, runs without groups, narrower rows, versions, tombstones, snapshots; 3 000 cases in review). The planner gap is left: the rule tests pin the column fraction and results are still checked against the row path |
| A11 | review of item 11 (`52ce6d3..944890d`; 1, cosmetic) | The own-write key count (`own_keys`) was checked against every change of `writes` (insert, update, update_columns, delete; no savepoints or reuse), failed operations (counts change only after every check), key changes (rejected), the key encoding (the snapshot's catalog version; canonical values) and secondary unique indexes (a separate path); a temporary test on all three storages and the model test for seeds 0–60 passed. Cosmetic: `admit_storage`'s `help_error` is not cleared after a later successful help step, so a later timeout may name an older error | Left as is (coordinator: it is still the last help error; the reason is diagnostic only) |
| A11 | item 11, DoD | The DoD and the column run at `944890d` | nextest, the tiny run and the `RIZZDB_STORAGE=column` run 1 281 passed (1 skipped); doc tests, loom, docs, fmt, clippy, disallowed pass. No campaign: the read and storage paths are unchanged (the uniqueness check is a lookup over the same semantics; `admit_storage` changes only its reason text) |
| B2 | review of B1–B2 (`c523f29..88469e6`; 1, defect, reproduced) | `crates/rizzdb-txn/src/recovery.rs:647-680`: `refuse_projections` ran after the plan and after replay, but between them `extend_lease_before_replay` (`Checkpointer::extend_lease`) writes `MANIFEST-(n+1)` and LSM replay may spill runs: a pre-25b database with `CreateProjection`/`DropProjection` in the WAL tail was refused with `Unsupported`, yet each refused open added a manifest (five opens added `MANIFEST-…02..06`; reference, LSM/tiny and column) | The refusal runs once, right after the plan, over the checkpointed history and the WAL tail's catalog records, read by the new `rizzdb_log::wal::catalog_records_after` (CRC-valid frames of the segments replay would read, only catalog payloads decoded, nothing written; a superset of what replay applies); the post-replay call is a debug assertion. `a_database_with_a_projection_is_refused` covers the create checkpointed or in the tail and a tail drop, on the reference, LSM and column storages, three opens each, and asserts that no file is added, removed or changed (fails before: "files added or removed"). Doc comment, module docs and note 16 amended |
| B2 | review of B1–B2 (2a, coverage) | `persisted_recovery.rs::check` probed 7 keys of index `P` where the projection check compared the whole table | Every key from 0 to the model's largest (at least 40) plus one, and every value to the largest (at least 9) plus one, for both indexes |
| B2 | review of B1–B2 (2b, coverage) | Histories with a projection share and no index share have no representation and no `Pump` | Every suite that had a projection share was checked: `indexes_rebuild_after_crash` already took `index_ratio` 0.3 and the others kept an index share; the model's `execute_steps_calls_back_after_every_op` (projection 0.2 only) takes `index_ratio` 0.2 and asserts a `Pump`. New `HistoryConfig::id_index` (default `false`: histories unchanged, no random number drawn) starts a history with `Op::CreateIdIndex`, a bitmap index `items_id` on `items(id)` that the model records as other DDL, so timestamps stay aligned and seeds reproducible |
| B2 | review of B1–B2 (2c, coverage) | `differential.rs::representations_load_after_crash` went from projection plus index to one index | `id_index: true`: both `items` indexes; the loaded `items_id` is compared with the model at every key up to the largest plus one. Locally 300 representations checked and 150 of 150 seeds loading both on every storage (minimums 200 and 100) |
| B2 | review of B1–B2 (2d, coverage) | The crash loop's `items` had one persisted representation: two decisions of one checkpoint on one table were no longer covered | `crash.rs`: `items_id`, a bitmap index on `id` banded at a quarter, half and all of the load, created after the setup; after every recovery it equals a fresh build (`check_bitmap_index_fresh`) and its band counts equal the recovered keys'; `CrashStats::items_both_loaded`, asserted `≥ 1` with the Phase 23 paths. Pinned seeds moved (`release-checked` searches, `tests/crash_loop.rs`): `crash_loop_recovers_every_time` 31 → 33, `PIN_REFERENCE` 3 → 20, `PIN_REFERENCE_PREALLOCATED` 17 → 3, `PIN_LSM_PREALLOCATED` 22 → 32; `SEED_LSM` 897 and `PIN_LSM` 132 still cover their paths |
| B2 | review of B1–B2 (3, robustness) | The crash driver's one-second wall-clock stall timeout ended LSM seed 808 in `WriteStalled` under heavy CPU load (note 16) | The driver's `stall_timeout` is 60 s (`DRIVER_STALL_TIMEOUT`): a stall before the halt that never clears still fails the run. Its `HaltClock` is the system clock until the device halts, then runs 200 times as fast from the moment it first saw the halt (monotonic), so a commit stalled after the halt, whose help steps fail for good, times out in 0.3 s (the read-write pin limit is 4.5 s away). Seed 897 (LSM, 5 000 rows, 8 iterations) took 9.4 s instead of 13.4 s (the post-halt waits) |
| B2 | review of B1–B2, DoD | The DoD, the column run and a campaign after the fixes | At `bc9e8d3`, one after another: fmt, clippy, disallowed, doc tests, loom and docs pass; nextest and the tiny run 1 251 passed (1 skipped); the `RIZZDB_STORAGE=column` run 1 251 passed; no rerun. The recovery and crash-driver paths changed: the 300-run local `release-checked` campaign (`crash --rows 300 --iterations 2`, seeds 1000–1049 × reference, LSM and column-primary storage × 0 % and 50 % async): 300 passed, 0 failed |
| B4 | review of B3–B4 (`dddbadc..fa01db6`; M1, medium, reproduced) | `crates/rizzdb-log/src/wal.rs:251-326` (`segment_holds_data`, `plausible_frame`, `valid_frame_after`), `checkpoint.rs:110-117` (`legacy_database`): payload 6 under `SEGMENT_FORMAT` 6 left a Phase 25a segment (payload-5 frames) with no plausible or decodable frame, so in a directory without a valid manifest (manifests CRC-invalid or missing, `<1>.sys` and the WAL left) `Engine::create` removed every file and `open` said `NotADatabase`; payload-7 frames did not count either, nor `.seg` files above id 1 once `parse_file_name` dropped them | In format 6 every CRC-valid frame holds data whatever its payload byte (5, 6 or newer, format 6's prefix); `legacy_database` refuses a format 6 segment whose first CRC-valid frame is payload 5 (`PAYLOAD_5_UNSUPPORTED`, "a database written before Phase 25b") or newer (a newer binary's); a leftover `.seg` above id 1 counts toward `holds_data` (note 18). Tests: `a_manifestless_phase_25a_wal_is_refused_and_kept`, `a_manifestless_newer_payload_wal_is_refused_and_kept` (`bootstrap` refuses with no file removed or changed; the plan's `Unsupported` names the segment), `manifestless_undecodable_wal_and_seg_files_hold_data` (`ManifestMissing`), `format_6_frames_hold_data_whatever_their_payload` |
| B4 | review of B3–B4 (L1, low, reproduced, predates B4) | `crates/rizzdb-log/src/wal.rs:341-362` (`torn_group`): a CRC-valid frame after the tear with `synced_through` covering it that did not decode (a tag 1 catalog record, a payload-5 or payload-7 record) was skipped, so the tail was accepted as torn with `lost_after_tear = 0`; a decodable one gave `WalCorrupted` | `torn_group` uses `checked_frame`: a newer payload is `Unsupported`, a frame that does not decode breaks the torn group (`WalCorrupted` at the torn frame). `crc_valid_frame_after_a_tear_that_does_not_decode` (decodable, tag 1, tag 7, payload 5, payload 7, and a frame not covered by a sync still a torn group); the reviewer's torn-tail tests adopted as regression tests (`wal::review_b4_tests`) |
| B4 | review of B3–B4 (note) | Under `InvalidRecordPolicy::StopBefore` the new decode error still fails recovery: reader errors propagate before the policy | Kept: the policy covers records that decode and fail a rule; frame faults are storage faults (the policy's documentation). A sentence in note 18 |
| B4 | review of B3–B4, DoD | The DoD, the column run and a campaign after the fixes | At `f2bf7da`, one after another: fmt, clippy, disallowed, doc tests, loom and docs pass; nextest and the tiny run 1 223 passed, 0 skipped; the `RIZZDB_STORAGE=column` run 1 223 passed; no rerun. Recovery's open and WAL-reading paths changed: the 300-run local `release-checked` campaign (`crash --rows 300 --iterations 2`, seeds 1000–1049 × reference, LSM and column-primary storage × 0 % and 50 % async): 300 passed, 0 failed |

## Retro

### Phase 25a

- **Measure the gate's ratio where the gate is read, before the post runs.** A10's local
  protocol settled Q3 at 2.34 ×, and GCP measured 3.02 ×. Locally, D4 swung with the
  projection's own figure (99–422 µs). One GCP dry run of the gated commands after A10 would
  have caught both before the three post runs.
- **Escalations worked better than levers.** Each local miss (A0's model, A9's kernel, A10's
  ratio, D4 on GCP) was traced to a named cost and fixed in a bounded item. That kept the design
  but more than doubled Part A's items after A6b.
- **A single constant serving two paths leaves a known miss.** The 50 % lookup point misses
  the automatic-choice gate by construction. The spec should either allow per-path fractions or
  state the expected miss as an accepted difference before the run.
- **Long loads need an fd and memory check at the target scale.** The first 50 M run failed after
  50 minutes on an inherited open-files limit. A local check of the open fds at the 5 M RSS
  check would have projected it.

### Phase 25b

- **Name every workload difference a deletion causes, not only the deleted object.** Decision
  15(a) named `items_p`. The rewiring also removed the reader that scanned it, so `wa-lsm-100`'s
  readers made 30 × more operations and its peak RSS rose 1.30 × in harness sample vectors. Both
  were explainable, but only after the run.
- **Do not read a quantized figure from single runs.** `wa-lsm-100` moves ≈ 10.5 per in-window
  push-down. Comparing one post run with one pre run suggested a 16 % rise where the medians differ
  by 0.9 %. Report reported figures by source (WAL, flush, compaction kind, representation files),
  as here, and gate them on equal work (Phase 26, row 38).
- **A ratio to a millisecond-resolution timer needs its resolution stated in the gate.** Q3 is
  within 1.4 % of 25a's RizzDB time, but its DuckDB ratio moved 0.12 because DuckDB printed 32
  instead of 33 ms.
- **Deletion phases are cheap to measure and costly to test.** B6 took three runs and no
  re-runs. The 50-consecutive-runs rule took about 10 h (row 37's process note).
