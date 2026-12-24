# Phase 24 — Facets v2: dirty on change, filtered counts, bitmap selection

- **Status:** Done (2026-11-18): post runs `p24-post-1..3` at `4077092`; every gate of exits
  1, 3, 4, 5 and 7 met except exit 1's price-band dirty inserts in the closed-loop run
  (4.28 × pre, with 8.2 × the price changes; 0.80 × in the paced run, where both sides do the
  same work), recorded as a miss ([results](../experiments/phase-24-results.md), note 13).
  Approved (2026-11-18, agent judgment under the P2 delegation, two review rounds):
  round 1 on `1067300`, 14 findings (1 high, 5 medium, 8 low), with the draft's four open
  questions decided by the coordinator (decisions 13–16) and round 1's M1 and M4 decided by the
  coordinator (M4 took decision 13's fallback: multi-column indexes and bands move to Phase 24b,
  [below](#deferred-to-phase-24b)); round 2 on `5652f90`, 15 findings (0 high, 4 medium, 11
  low), local fixes, so no third round. All resolved in the Review log
- **Plan section:** [`docs/p2-plan.md#phase-24--facets-v2`](../p2-plan.md)
- **ADRs:** [0031](../../adr/0031-bitmap-dirty-only-on-change.md) (new, Accepted: a row enters a
  bitmap index's dirty set only when its indexed value changes),
  [0032](../../adr/0032-filtered-facet-counts-and-bitmap-selection.md) (new, Accepted: filtered
  facet counts with disjunctive semantics as one engine call, exact through the dirty sets and
  the write set; bitmap intersection and the per-storage selectivity rule of the planner);
  relies on 0008 (bitmap index as candidate superset with recheck, unchanged in kind), 0016
  (synchronous maintenance in the commit section), 0024 (table traits, `multi_get`), 0027
  (patches), 0029 (ordered indexes; their planner rule keeps priority)
- **Problems:** architecture review P6 (facets); Phase 18 emulation `facet` ("no filtered facet
  counts and no index intersection"); P2 exit criterion 3 (filtered facet p99 ≤ 338 ms as one
  engine call; a price or stock change leaves unrelated facets clean); V3 (index against column
  scan by selectivity, open since P0, [p0-review.md](../p0-review.md))
- **Depends on:** Phase 23 closed (2026-11-18, P2 decision log row 18); Phases 20 and 22 (plan)
- **Size:** L (≈ 2 900 non-mechanical lines estimated, ≈ 8 500 inserted lines in `crates/`
  realistically; see [Work items](#work-items))

## Goal and exit criteria

A row enters a bitmap index's dirty set only when the value it holds in the indexed column
changes. One engine call returns facet counts for any number of facet columns of one table,
over its single-column bitmap indexes, under filters (applied to every column) and selections
(AND across columns, OR within one, each column's own selection excluded from its counts:
disjunctive facets), exactly at the snapshot and with the transaction's own writes. The
planner intersects bitmap conditions and chooses between them and a scan by the candidates'
cardinality, with one fraction per storage, which re-runs V3 with a rule instead of a forced
path. The e-shop drops its facet emulation, and the query layer's fixed per-query cost, Phase
23's one miss, gets its own measure.

The targets below are fixed in this draft, before the `p24-pre` runs (P2 decision log row 6).

1. **Dirty on change (ADR-0031).**
   - A put (full row or patch) whose value in the indexed column equals the row's latest value
     there leaves the index's dirty set D, its codes and `dirty_inserts` unchanged. A delete and
     an insert always change it. A row already in D is applied as today. Phase 22's patch rule
     (`IndexWriter::affected_by`, `crates/rizzdb-txn/src/index.rs:927`) is the image-free case of
     this rule, and no separate rule remains.
   - Unit test, per storage: updates that keep the value, patches that name the column and keep
     it, patches of another column, value changes, deletes and re-inserts; D equals a model of
     the rule exactly, and the row-rule debug checks (`IndexWriter::check_rules`) pass after
     every commit, so reads at every covered snapshot stay exact.
   - **E-shop:** `price_band` is a stored column that `price_stock` patches with the price
     (`crates/rizzdb-bench/src/eshop.rs:719–722`), so the rule applies to it: price-band
     `facet dirty inserts` post median **≤ 0.85 ×** pre median (cost model ≈ 0.74 ×, ["Cost model
     of the dirty counts"](#cost-model-of-the-dirty-counts)). Brand, category, color, size and
     material stay at **0** in every post run: they are already 0 since Phase 22 (Phase 22
     results), so this is a no-regression gate.
2. **Filtered facet counts (ADR-0032).** `Txn::facet_counts_filtered(&FacetRequest)`:
   - property test over random histories, filters and selections (0–4 columns, 1–3 values
     each), counted columns and own writes (inserts, updates moving a row into and out of a
     selection, patches, deletes), on reference, LSM and column-primary storage: each counted
     column's counts equal those computed from a scan of the snapshot with the write set
     overlaid, under every filter and every selection except the column's own; `matched`
     equals the rows under every filter and selection;
   - a filter on a counted column is never excluded: `filters: [color = red]`, `counts:
     [color]` counts only red, on all three paths of exit 3 (test);
   - **rows fetched:** `rows_fetched = |R − W|` (["Filtered counts"](#filtered-counts)): a
     request over clean indexes fetches **0** rows whatever its own writes (own rows are
     evaluated from their images, never read); with `k` committed dirty rows inside the
     candidate set it fetches exactly `k` (counter test);
   - several indexes per request (one per column); the model differential covers it (exit 6).
3. **Planner (ADR-0032 decisions 4–6).**
   - Equality conjuncts and `OR`s of equalities on one column of a bitmap index become one
     `Scan::Bitmap` over their intersection (several indexes of the table). The result equals
     the residual plan's (property test).
   - Automatic selection takes the bitmap scan only if the candidates' upper bound (the
     smallest condition's cardinality, from the captured roots) is at most the fraction of the
     table's rows for the path it replaces: `BITMAP_MAX_FRACTION_ROW` (default 0.3) against the
     row path, `BITMAP_MAX_FRACTION_COLUMN` (default 0.1) against a projection or
     table-columns scan (["Cost model of the crossover"](#cost-model-of-the-crossover)).
     **Amended by item 9** (decision 15, note 11; the gate below is unchanged): the fraction
     is chosen by the bitmap path's fetch source, `BITMAP_MAX_FRACTION_ROW = 0.7` when the
     bitmap scan reads its rows from the row store or from a projection covering the snapshot
     now, `BITMAP_MAX_FRACTION_COLUMN = 0.002` when it reads them from a column-primary
     table's store (against the table-columns scan, or a projection that does not cover the
     snapshot now).
     Otherwise the plan is as today. The primary-key and ordered-index
     rules keep their priority, and a query they answer captures no bitmap root (counter test
     on `IndexStats::estimate_captures`, a new counter).
   - `rizzdb_query::facets(&reader, &FacetQuery)` plans a facet query: `FacetPath::Bitmap` when
     every filter conjunct and selection is bitmap-answerable, `FacetPath::Fetch` (bitmap
     candidates, then the residual on fetched columns) when the candidates are within the
     fraction (`Txn::facet_candidates`), else `FacetPath::Scan`; a counted or selected column
     without a bitmap index makes the automatic choice `Scan`. All three give equal counts
     (property test, filters on counted columns included); `explain_facets` names the path.
   - **Selectivity sweep (V3 re-run, `facet-sel`)**, on an LSM row table without a projection
     (alternative: the row scan, `BITMAP_MAX_FRACTION_ROW`) and on a column-primary table
     (alternative: the table-columns scan, `BITMAP_MAX_FRACTION_COLUMN`), both gated; a row
     table with a covering projection is reported, not gated. Selectivities 0.1, 1, 3, 7, 15,
     25 and 50 %, none on a fraction's boundary (review round 2, M2). Three sweeps per table:
     the lookup (forced bitmap, forced scan, automatic); the counts without a residual (forced
     `Bitmap`, forced `Scan`, automatic); the counts with a residual on an unindexed column
     that keeps half the rows (forced `Fetch`, forced `Scan`, automatic; review round 2, M2).
     In every post run the automatic choice's p50 is **≤ 1.25 ×** the fastest forced path at
     every point. The forced figures and each storage's crossover are reported against the
     expected ones (["Cost model of the crossover"](#cost-model-of-the-crossover)). The 50 %
     point of the row table may miss (the cost model's crossover lies near it); a miss is
     recorded, not moved.
4. **E-shop facets** (gateway host, suite `facets`, post median of three against pre median
   of three; ["Measurement"](#measurement)):
   - The six bitmap indexes stay (`eshop.rs:550–562`). The facet operation (v2 shape, ["E-shop
     facet v2"](#e-shop-facet-v2)) is one `rizzdb_query::facets` call on the bitmap path;
     `facet_global` is one `facet_counts_filtered` with no filter or selection. `EMULATIONS`
     has no `facet` entry.
   - **Deterministic, the main gate:** the new line `facet rows fetched/op` has a post mean
     **≤ 0.05 ×** the pre mean in every post run (pre: every row of the more selective filter;
     post: the committed dirty candidates only; cost model ≈ 0.005 ×).
   - **Paced at 180 ops/s** (as Phase 23), service time from execution start, ≥ 2 000 facet
     samples per run (≈ 7 500 expected at 35 % of 180 ops/s over 120 s):
     - facet service-time p50 **≤ 0.3 ×** pre and p99 **≤ 0.3 ×** pre (cost model 0.04–0.15 ×,
       ["Cost model of the facet operation"](#cost-model-of-the-facet-operation));
     - facet_global p50 ≤ 1.5 × pre (the same bitmaps and dirty set through the new call;
       cost model ≈ 1.0–1.3 ×);
     - checkout, cart and price_stock p50 ≤ 1.1 × pre (the writers gain one comparison per
       put of the indexed table and lose the path copies of unchanged price bands);
     - **history p50 ≤ 1.1 × pre** (the carried miss must not grow; decision 14).
   - **Closed loop:** ops/s ≥ 0.95 × pre; **facet p99 ≤ 338 ms** in every post run (P2 exit
     criterion 3's absolute target, now as one engine call). Phase 23's post closed-loop facet
     p99 was already 243 ms (the emulation), so this is a no-regression gate, and the criterion
     is met as one engine call. Other latencies are reported.
5. **The fixed per-query cost, measured** (open item from Phase 23; decision 14: measured,
   not reduced). Item 0 adds to `lsm-reads`, warm and cold, pre and post:
   - `query point by key`: `Query::table("items").filter(col("id").eq(lit(k)))` through
     `rizzdb_query::execute`, against the same run's `point by key` (`Txn::get_by_pk`);
   - `query first entry of a category`: `category = c ORDER BY id LIMIT 1` through the ordered
     index `items_category_id`, against the direct `Txn::index_range_keep` with `First { n: 1 }`;
   - `plan only`: `rizzdb_query::plan` of the point query;
   - the bench times `rizzdb_query::plan` and `rizzdb_query::run` separately for `query point by
     key` (no change to `rizzdb-query`; review round 1, L3);
   - the same `query point by key` on a copy of `items` with a bitmap index on `category`
     (which captures no bitmap root, exit 3).

   Gates (no regression): each query kind's warm p50 ≤ 1.1 × pre and `plan only` ≤ 1.1 × pre.
   The differences, their ratios to the direct calls and the plan/run split are reported and
   carried to the end-of-P2 review as P3 query-engine input. **Phase 23's paced history p50
   miss stays open** until Phase 25 and P3 (decision 14).
6. **Correctness:**
   - the full definition of done, including loom and `RIZZDB_LSM_TINY`;
   - the model differential with `FacetCounts` (filters, selections, several indexes, own
     writes) and bitmap-scan queries, on all three storages; the second and third bitmap
     indexes are `lines(sku)` and `lines(day)` on the model's `lines` table
     (`tests/model/src/history.rs:626`, NOT NULL `Text` and `Date`), so no schema change;
   - the crash loop, 200 seeds per storage, sync and 50 % async, in a `release-checked`
     campaign: after every recovery, `facet_counts_filtered` over the side table's index
     `side_v` (`crates/rizzdb-bench/src/crash.rs:358`) and the main workload's `category` index,
     each with a random filter and a random selection on its own index, equals the row
     store's;
   - loom: the per-row prune model with a same-value commit (["Concurrency"](#concurrency)).
7. **No regression** (same runs as exit 4):
   - `lsm-reads`: point by key cold and warm p50 ≤ 1.05 × pre; key range of 100 blocks per op
     ≤ pre + 0.5; the Phase 23 index kinds warm p50 ≤ 1.1 × pre;
   - `latency --storage lsm --seconds 60`: commit p50 ≤ 1.1 × pre;
   - analytics: not re-run on the gateway (decision 11). `explain` of Q1–Q3
     (`crates/rizzdb-bench/src/eshop.rs:1329`) is unchanged (golden test), and the e-shop's
     analytics thread p50 is reported.

## Scope

**In:** exits 1–7; ADR-0031 and ADR-0032; dirty on change for every bitmap index;
`facet_counts_filtered`, `bitmap_scan`, `rizzdb_query::facets` and `Scan::Bitmap`; the per-storage
selectivity rule; the e-shop facet v2 and its emulation removal; the suite `facets` and the
`facet-sel` experiment; the fixed-cost kinds in `lsm-reads`; the carried review lows and the
flaky coverage count (item 1). No persisted format changes, so no format generation.

**Out:**
- **Multi-column bitmap indexes and numeric bands** (the plan's "multi-column definitions,
  plus numeric bands"): Phase 24b ([below](#deferred-to-phase-24b); review round 1, M4).
- **Reducing the fixed per-query cost** (decision 14): the planner, binding and row build are
  rebuilt by Phase 25 (scan path) and P3 (query engine, decision D3).
- **Moving representation maintenance off the commit section's path copy.** The plan asks for
  it "where measurement shows it matters". Phase 23's commit p50 gate passed (1.095 ×), and this
  phase reduces the section's bitmap work (unchanged values are skipped). Item 0 reports the
  section's index work per commit (`IndexStats::apply_nodes`, `apply_containers`), pre and
  post, as the measurement; no move (decision 10).
- **Facets over ordered indexes**, counts per value tuple, range selections in a facet request
  (a residual filter answers ranges on the fetch or scan path), nullable facet columns.
- **Composite-primary-key pushdown** (Phase 23 decision 13 named it a Phase 24 follow-up): no
  e-shop query needs it (checkout reads `order_lines` by `get_by_pk`), so it stays a P3 planner
  item; ADR-0025's leading-column rule is unchanged.
- **Statistics and a cost model in the planner** beyond the cardinality rule (P3).
- Phase 22's warm point-by-key regression and Phase 21's row materialization (carried to
  Phase 25, decision log row 18). This phase does not touch the point path; exit 7 checks it.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| Paced history p50 2.15 × pre service time: the query layer's fixed per-query cost (plan, index seek, batch build) on light queries | Phase 23 exit 8, results; P2 decision log row 18; Phase 23 retro | Exit 5 (own measure), exit 4 (history p50 ≤ 1.1 × pre); decision 14: not reduced, stays open until Phase 25 and P3 |
| `facet` emulation: "no filtered facet counts and no index intersection: one index lookup on the more selective filter, the other filter and all counts in the client over fetched rows" (`EMULATIONS`, `crates/rizzdb-bench/src/eshop.rs:25`) | Phase 18 results, emulation list | Exit 4, item 10 |
| P2 exit criterion 3: filtered facet p99 ≤ 338 ms as one engine call; price/stock leaves five facets clean | Phase 18 targets | Exits 1 and 4 |
| V3: index against column scan by selectivity; "falsified narrowly" (lookup 8.2 × at 0.97 %, 12 × at 0.5 %, 55 × at 0.1 %) | P0 review (`docs/p0-review.md:18`); P1 review brief | Exit 3's sweep and rule, items 8–9 |
| L1: a limited ordered-index read doubles its ask after a short chunk and never shrinks it after a full one (`crates/rizzdb-txn/src/ordered.rs:537–549`) | Phase 23 review of items 12–13 (low) | Item 1 |
| L2: `verify_ordered`'s doc says "every version, stale entries included", but `Txn::index_entries` (`ordered.rs:421`) returns the visible entries only (`crates/rizzdb-bench/src/ltm.rs:808–809`) | Phase 23 review (low) | Item 1 |
| L3: `Arena::with` (`crates/rizzdb-column/src/log.rs:326`) is unused outside its test | Phase 23 review (low) | Item 1 |
| `lines_histories_match_the_model_on_every_storage` once failed "every kind seen ≥ 5 times" under `RIZZDB_LSM_TINY=1`, passed on rerun | Phase 23 close | Item 1; cause below |
| Phase 22's warm point-by-key regression; Phase 21's row materialization | Decision log rows 14, 16, 18 | Not carried: Phase 25; exit 7 guards the point path |

**The flaky coverage count.** The test (`crates/rizzdb-txn/tests/differential.rs:181`) runs 300
histories per storage from `seed::history_seeds` (`tests/model/src/seed.rs:37`), which derives
them from a fresh random master seed on every run and prints a seed only when a history fails.
The kind counts are computed from the generated ops and the **model's** results, so they do not
depend on the storage or on `RIZZDB_LSM_TINY`; the failure under tiny settings was a draw of the
master seed with fewer than five histories of one kind, and it cannot be reproduced because the
master is not printed. Item 1 makes the coverage count deterministic: the test counts kinds
over a fixed set of 300 histories per storage (`seed::fixed_seeds(count, master)` with a
constant master), checks the bound for that set once, and keeps the random histories for the
differential itself (`history_seeds`), printing the master seed when the coverage assertion
fails.

## Design

### Where the current code changes

| Today | Phase 24 | Notes |
| --- | --- | --- |
| `apply_mutation` (`crates/rizzdb-txn/src/index.rs:663`): every put or delete enters D, a patch only if it names the column (`affected_by`, `:927`) | an unchanged value is skipped; else as today | Exit 1. `replay_exact` (`:945`) is unchanged (["Apply"](#apply-with-dirty-on-change)) |
| `IndexShared::dirty_inserts` | plus `unchanged_skips` (Relaxed counter); `Engine::index_unchanged_skips(i)` | Measurement |
| `Txn::facet_counts` (`txn.rs:762`, body `index.rs:2183`): one index, no filter | plus `facet_counts_filtered(&FacetRequest) -> FacetCounts` | `facet_counts` stays |
| `Txn::index_lookup`, `index_scan` (`index.rs:2078`, `:2109`), `committed_matches` (`:1972`), `dirty_matches` (`:2017`), `own_matches` (`:2058`) | plus `bitmap_scan(&BitmapScan, columns) -> Batch`, `try_bitmap_scan`, `bitmap_estimate(&BitmapScan) -> Option<u64>`, `facet_candidates`, `facet_candidates_estimate`; `IndexStats::estimate_captures` | Candidate code shared with the facet call |
| `PBitmap` (`crates/rizzdb-txn/src/pbitmap.rs`): `and_len` (`:120`), `iter_and` (`:133`) | plus a transient `Candidates` (chunk → `RoaringBitmap`) with `or_of`, `and`, `and_not`, `len`, `and_len` against a `PBitmap`, `iter` | No persistent result |
| `plan.rs`: `Scan::Index { index, value }` (`:44`), `index_scan` (`:221`), `plan` (`:449`), `residual` (`:498`) | `Scan::Bitmap { conds, estimate }` replaces `Scan::Index`; the selectivity rule; `residual` drops exactly answered conjuncts | `explain`: `BitmapScan {index} in (…) ∧ … est=N` |
| `Reader` (`crates/rizzdb-query/src/reader.rs`): `index_scan`, `try_index_scan` | plus `bitmap_scan`, `try_bitmap_scan`, `bitmap_estimate`, `facet_counts_filtered`, `try_facet_counts_filtered`, `facet_candidates`, `facet_candidates_estimate` | Defaults `Unsupported` / `None` |
| `eshop.rs`: `facet` (`:747`), `facet_global` (`:795`), `EMULATIONS` (`:25`) | item 0: facet v2 emulated; item 10: one call each | ["E-shop facet v2"](#e-shop-facet-v2) |

### Types and interfaces

#### Engine and transaction API (`crates/rizzdb-txn`)

```rust
impl Engine {
    /// Measurement: puts the writer skipped because the value was unchanged (exit 1).
    pub fn index_unchanged_skips(&self, i: IndexId) -> Option<u64>;
}

/// One column's condition: rows whose value is any of `values` (OR). An empty `values`
/// selects nothing.
pub struct FacetSelect { pub index: IndexId, pub values: Vec<Value> }

pub struct FacetRequest {
    pub table: TableId,
    /// Applied to every counted column, its own included (review round 1, M2).
    pub filters: Vec<FacetSelect>,
    /// AND across selections, at most one per index; a counted column's counts exclude a
    /// selection on its own index (disjunctive).
    pub selections: Vec<FacetSelect>,
    /// The indexes whose values are counted.
    pub counts: Vec<IndexId>,
}

pub struct FacetCounts {
    /// Rows under every filter and selection.
    pub matched: usize,
    /// Per counted index, in request order: (value, rows) in value order, no zeros.
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Committed rows read for rechecks, `|R − W|` (exit 2).
    pub rows_fetched: usize,
}

/// A conjunction of bitmap conditions on one table (ADR-0032 decision 4).
pub struct BitmapScan { pub table: TableId, pub conds: Vec<FacetSelect> }

impl Txn<'_> {
    pub fn facet_counts_filtered(&self, r: &FacetRequest) -> Result<FacetCounts>;
    /// The same without the re-attach wait: `NotCovered` at once (the automatic `Bitmap` path
    /// of `rizzdb_query::facets`, which then falls back to `Scan`).
    pub fn try_facet_counts_filtered(&self, r: &FacetRequest) -> Result<FacetCounts>;
    /// Review round 2, M1: the visible rows of `⋃_c E_c ∪ E_all` (every row once, a superset of
    /// the rows any count or `matched` can take), as a batch of `columns`, `RowId` order, with
    /// the committed versions of `W` left out and `W`'s own images added; no recheck (the
    /// caller evaluates every filter, selection and residual on the fetched columns). The
    /// `Fetch` facet path.
    pub fn facet_candidates(&self, r: &FacetRequest, columns: &[ColumnId]) -> Result<Batch>;
    /// The bound of `facet_candidates`' rows: `min(rows, Σ over E_c and E_all of the smallest
    /// condition's cardinality) + |W|`; `None` if an index does not cover the snapshot now.
    pub fn facet_candidates_estimate(&self, r: &FacetRequest) -> Option<u64>;
    /// Rows whose values meet every condition, as a batch of `columns`, `RowId` order, own
    /// writes overlaid (each own image evaluated against the conditions).
    pub fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch>;
    pub fn try_bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch>;
    /// The candidates' upper bound (the smallest condition's cardinality in the captured
    /// roots); `None` if an index does not cover the snapshot now (no wait).
    pub fn bitmap_estimate(&self, s: &BitmapScan) -> Option<u64>;
}
```

Errors: an index of another table, an ordered index, a value the column's type does not admit
are `InvalidQuery`; two selections on one index, and two indexes on one column in one
request, are `InvalidQuery` (review round 2, low 2: the disjunctive exclusion is then keyed by
column and by index alike); a dropped or uncovered index is `NotCovered` (the forced calls wait
`reattach_wait`, as `facet_counts` does; the `try_` forms and the estimates do not).

#### Query layer (`crates/rizzdb-query`)

```rust
pub struct FacetQuery {
    pub table: String,
    /// Any `Expr`; its bitmap-answerable conjuncts become `FacetRequest.filters`, the rest is
    /// the residual (fetch and scan paths).
    pub filter: Option<Expr>,
    /// (column, values): OR within, AND across, disjunctive.
    pub selections: Vec<(String, Vec<Value>)>,
    /// Columns to count.
    pub counts: Vec<String>,
    pub force: Option<FacetPath>,
}
pub enum FacetPath { Bitmap, Fetch, Scan }
pub fn facets(reader: &impl Reader, q: &FacetQuery) -> Result<(FacetCounts, FacetPath)>;
pub fn explain_facets(reader: &impl Reader, q: &FacetQuery) -> Result<String>;
```

Selections and counts name columns; the planner uses the lowest-id bitmap index on each. A
selection or count on a column without a bitmap index is refused on a forced `Bitmap` or
`Fetch`, and makes the automatic choice `Scan`, which accepts any column (review round 2, low
4). On the automatic `Bitmap` path `facets` calls `try_facet_counts_filtered`; `NotCovered`
falls back to `Scan`, and the returned path says so.

### Algorithms

#### Apply with dirty on change

For each mutation of the indexed table, in `IndexWriter::apply_mutation`:

1. A patch whose slots do not name the column is unchanged (no image read; today's rule).
2. Otherwise the new code is the after-image's value of the column (`Applied::row`, a patch's
   resolved image; `IndexShared::default` for a short row, `index.rs:104`); a delete has none.
3. If the row is not in D and `latest(seq)` is known and equals the new code, skip: no bit, no
   D entry, no `dirty_by_ts` move, no `dirty_inserts`; count an unchanged skip.
4. Otherwise apply as today.

Why the skip is exact: outside D the row's bit is exactly its latest value at every covered
snapshot (ADR-0008 as amended by Phase 7c). A version with the same value keeps that true for
snapshots below and above its timestamp, so the row stays outside D. A row already in D keeps
today's handling, so the prune's keep-set rules (`row_keeps_bounded`, `index.rs:227`) are
unchanged.

**Replay and the loaded writer** (review round 1, L6). A writer loaded from an index file
replays with `replay_exact` (`index.rs:945`), which adds bits and sets latest values without
touching D (Phase 14), and its rows of the loaded D carry `UNKNOWN` latest values until
`settle_loaded` (`:1015`). The skip rule is not applied there: before the settle, the loaded
writer's D is the file's D, not the live rule's, and an `UNKNOWN` latest never equals. After
the settle, D is empty and every row's bit is exact, so the live rule starts from rows that
satisfy its premise. A live writer built by the handover (`IndexBuild`) catches up through
`apply_mutation` and takes the rule from its first commit.

#### Filtered counts

Given the captured roots (one per index involved, each covering `read_ts`, captured lock-free
as `index_capture` does) and the write set's rows of the table `W`:

1. Per filter or selection `s` on index `i`: `S_s = ⋃_{v ∈ values} bitmaps_i[v]` (a transient
   `Candidates`). `F = ⋂_{filters} S_f` (all rows when there is none).
2. `X = W ∪ ⋃ D_i` over every involved index (filtered, selected and counted).
3. Per counted index `c`: `E_c = F ∩ ⋂_{selections s not on c} S_s` (filters are never
   excluded); `E_all = F ∩ ⋂_s S_s`. Clean counts: `|bitmaps_c[v] ∧ (E_c − X)|` for every value
   `v` of `c`; with no filter and no other selection, `bitmaps_c[v].len() −
   and_len(bitmaps_c[v], X)`. `matched` starts at `|E_all − X|`.
4. **Rechecks** (review round 1, H1; round 2, low 1): `R = ((X − W) ∩ (⋃_c E_c ∪ E_all)) ∪ W`,
   so `matched` is exact also for a request with no counted column (with no filter and no
   selection, `R = X`).
   - Rows of `R − W` are read with one projected `multi_get` of every involved column at
     `read_ts` (Phase 21), as `dirty_matches` does (`index.rs:2017`); a row not visible there is
     skipped.
   - Rows of `W` take their own image (none if deleted, so they count nowhere), as
     `own_matches` (`index.rs:2058`) does. An own insert has no committed bit and an own
     update can move a row into a selection (committed blue, own red, selection color = red);
     both are counted only through this pass. Today's `facet_counts_unguarded` reaches the
     same result differently (review round 2, low 11): it counts `W`'s committed versions from
     the bitmaps, then reads those versions with a `multi_get` and subtracts them
     (`index.rs:2202–2224`) before adding the own images (`:2225`); here `W` is in `X`, so its
     committed versions are never counted and never read.
   - Each row of `R` is evaluated exactly against every filter and selection: it adds to each
     counted index `c` whose filters and other selections (those not on `c`'s column) it meets,
     with its value of `c`, and to `matched` if it meets all.
   - `rows_fetched = |R − W| = |(X − W) ∩ (⋃_c E_c ∪ E_all)|`.
5. Values with a zero count are dropped; values are in value order.

Correctness rests on ADR-0008's superset rule per index: a committed row whose visible value
meets a condition has the bit, so `(X − W) ∩ (⋃_c E_c ∪ E_all)` holds every committed row whose count
could differ from the bitmaps', every row outside `X` is counted exactly by the bitmaps, and
`W` is excluded from the bitmap counts and counted only from its images. Work: O(conditions ×
counted indexes) container operations plus O(values of the counted indexes × containers)
`and_len`s, plus `|R|` row evaluations; nothing proportional to `matched`.

#### Bitmap scan

- **Conditions.** From the top-level conjuncts (`usable_conjuncts`, `plan.rs:111`, extended to
  `OR` trees of `col = lit` on one column): an equality or an `OR` of equalities on a column
  with a bitmap index. `Float64` is never a bitmap column (ADR-0008).
- **Result:** `C = ⋂ conds` (each the union of its values' bitmaps). The rows of `C − ⋃D − W`
  are exact; the rows of `(C ∩ ⋃D) − W` are rechecked with one `multi_get` of the condition
  columns (as `committed_matches`, `index.rs:1972`); the rows of `W` are taken from their
  images if they meet every condition. The recheck set is therefore `(C ∩ ⋃D) ∪ W`. The needed
  columns are fetched as `index_scan_unguarded` does (`index.rs:2109`).
- **Estimate** (amended by items 6c and 8b, notes 7 and 10): `bitmap_estimate` returns
  `Estimate { candidates, rows }`: `candidates` is `min` over conditions of `Σ_v
  bitmaps[v].len()` from the captured roots, O(conditions × values), plus `|W|` of the
  table; `rows`, the table's rows, is the smallest total of a captured root's bitmap lengths
  (every row visible at a covered snapshot has a bit in every index) plus `|W|`, not the
  largest captured root's `rows` (the rows that exist now, below an older snapshot's when
  the table shrank since).

#### The selectivity rule

In `plan` (`plan.rs:449`), automatic selection:

1. primary-key point; then, on column-primary tables, the key range; then the ordered-index
   rule (Phase 23). A plan chosen here captures no bitmap root;
2. otherwise, if any bitmap condition exists, the alternative `A` is what today's rule would
   choose without the bitmap index: a covering projection, the table-columns scan, the row
   path's range or the full row scan;
3. each bitmap condition is estimated on its own (`bitmap_estimate` of a one-condition scan,
   no wait); the covered conditions form the scan, which is chosen if the smallest of their
   `candidates` is at most `fraction(A) × rows`, `rows` the smallest of their `rows`, with
   `fraction(A) = BITMAP_MAX_FRACTION_COLUMN` (default 0.1) for a projection or table-columns
   scan and `BITMAP_MAX_FRACTION_ROW` (default 0.3) for the row path; else `A` (item 9 keys the
   fraction on where the bitmap scan fetches its rows: the row fraction also against a covering
   projection, from which the bitmap scan fetches; note 11). Each root an estimate captures
   counts one `IndexStats::estimate_captures`.

A forced `AccessPath::Index` takes the bitmap scan whatever the estimate. `NotCovered` falls
back as today (`Trace::fallback`). Item 9 may set both fractions from the local sweep; the
values are recorded in an implementation note and committed before `p24-post-1` (decision 15).
**Item 9 set them** from the `p24-pre` sweep's crossovers (note 11):
`BITMAP_MAX_FRACTION_ROW = 0.7` (against the row path and a covering projection) and
`BITMAP_MAX_FRACTION_COLUMN = 0.002` (against the table-columns scan).

**Residual:** exact conditions' conjuncts are dropped where `Value` equality is SQL equality
(`Int64`, `Text`, `Bool` as `residual` does today, plus `Decimal`, `Date`, `Timestamp`, whose
`Value` equality is their SQL equality, ADR-0026).

**Known limits** (review round 1, L4), recorded, not fixed here:
- `bitmap_estimate` is `None` when an index does not cover the snapshot now: that condition is
  dropped from the bitmap scan and its conjunct goes to the residual (review round 2, low 3);
  with no covered condition the plan is `A` (no wait, as the automatic path does today).
- A row table's primary-key range is retained as `A`: when the bitmap is rejected, the plan is
  the range, as today; when accepted, the range conjunct stays in the residual (today's
  behavior for the bitmap rule, `plan.rs:470–479`).
- The estimate is the smallest condition's cardinality, an upper bound that overestimates an
  intersection of several unselective conditions (two 15 % conditions may intersect to 2 %
  and still be rejected). Statistics are P3.
- The ordered-index rule keeps precedence even where a bitmap intersection would be more
  selective (Phase 23's rule, unchanged).
  - *Amendment 2026-12-02 (Phase 59, ISS-0032):* lifted for an ordered read that is an equality
    prefix alone (no range, no `ORDER BY ... LIMIT` pushdown) when the bitmap can estimate the
    prefix's rows: the cost model then compares it with the bitmap scan and the full scan. It
    still holds for a bounded ordered read and when no estimate exists (this section's test).

**Facet paths:** `Bitmap` when the filter has no residual conjunct and every selection and
counted column has a bitmap index: `facet_counts_filtered`. `Fetch` when a residual exists and
`facet_candidates_estimate` is within the fraction of the path `Scan` would use:
`facet_candidates` returns the rows of `⋃_c E_c ∪ E_all` once each with the needed columns
(review round 2, M1), the residual and every filter and selection are evaluated by the kernels
(`kernels::select`), and the counts per column follow the disjunctive rule in the executor. `Scan`
otherwise: the table's stream (`Reader::rows` or `table_columns`) of the needed columns, every
filter, selection and the residual evaluated per batch, counts per column.

#### E-shop facet v2

The facet operation keeps the Phase 18 base (a category by Zipf, a brand by Zipf in half the
queries) and adds sidebar selections, drawn independently: one or two colors in 30 %, two or
three adjacent price bands in 20 %, one size in 15 %. The rates are **a benchmark choice, not
derived from data** (decision 16): they exist to exercise the disjunctive counts. Counts per
color, size, material and price band, each without its own selection. `matched` is returned.
Category and brand are filters (applied to every count). The in-stock selection of the
decided rates needs the stock band and moves to Phase 24b with it (decision 16, amended by
M4).

- **Item 0 (pre, emulated):** `index_scan` on the more selective of category and brand (as
  today, `eshop.rs:751–772`) fetching brand, category, color, size, material and price_band;
  the other filter, the selections and the disjunctive counts in the client. The report line
  `facet rows fetched/op` counts the fetched rows. A unit test checks the emulation against a
  scan-based oracle on a small catalog.
- **Item 10 (post):** `rizzdb_query::facets` with filters on `f_category` (and `f_brand`),
  selections on `f_color`, `f_price_band`, `f_size`, counts of color, size, material and price
  band; the bench asserts `FacetPath::Bitmap` (as history asserts its path, Phase 23 review of
  items 12–13, M1). `facet_global` is `facet_counts_filtered` with no filter or selection,
  counting `f_color`. A test checks that post equals the emulation on a small run.
- Pre and post run the same client-side shape and the same writes.

### Concurrency

- Apply stays in the commit section (ADR-0016). The skip removes path copies and adds one code
  lookup per put of the indexed table. No new lock or publication point.
- Readers capture each involved root once, lock-free (ADR-0008 atomic capture per index).
  Several indexes in one request are captured one after another, each at a root covering
  `read_ts`, which the superset rule makes sufficient (ADR-0032 decision 3); no cross-index
  publication point is needed, so no new loom model of the capture (review round 1, L5).
- The prune is unchanged. **Loom:** `loom_per_row_prune_skips_rows_changed_after_capture`
  (`index.rs:3358`) gains a variant whose concurrent commit puts the row's current value
  (a skipped put) while the prune installs: the superset invariant and the row's exact-or-dirty
  state hold at every covered snapshot.

### Measurement

- **Item 0** (bench only, no engine change; pre runs at its commit):
  - the facet v2 operation emulated, the `facet rows fetched/op` line (mean, max);
  - the fixed-cost kinds of exit 5 in `lsm-reads` (after the Phase 23 index kinds, on the same
    reopened engine), with `plan` and `run` timed separately in the bench;
  - the experiment `facet-sel` (`rizzdb-experiment facet-sel --rows 1000000`, `SimVfs`): an LSM
    row table without a projection (gated; alternative the row scan), the same with a covering
    projection (reported), and a column-primary table (gated; alternative the table-columns
    scan), each with a bitmap index on a column whose values select 0.1, 1, 3, 7, 15, 25 and
    50 %, and an unindexed column for the residual; the three sweeps of exit 3, every path
    forced (pre: the forced paths the pre code has, the bitmap lookup and the scan; post adds
    the facet paths and the automatic choice);
  - the section's index work per commit (`apply_nodes`, `apply_containers` per commit) and the
    unchanged-skip count (post) in the e-shop report;
  - the suite `facets` in `scripts/bench/gce-startup.sh`: `lsm-reads --rows 1000000 --ops
    20000`, `latency --seconds 60 --storage lsm`, `eshop` closed loop, `eshop --rate 180
    --seconds 120`, `facet-sel`. No `eshop-analytics` (decision 11).
- **Runs:** `p24-pre-1..3` at item 0's commit; `p24-post-1..3` at item 10's commit (after item
  9's fraction note, decision 15). Gated figures are medians of three against medians of
  three; the deterministic lines hold in each post run.
- **Sample counts:** a paced run with fewer than the samples a gate needs (≥ 2 000 facet
  samples, exit 4; ≥ 2 000 history samples for the history p50) is repeated with a longer
  `--seconds`, as in Phase 23, and the repeat counts toward the budget.
- **Kernel** (Phase 22 retro, decision log row 16): the host file records `uname -r` per run
  (`gce-startup.sh:223`); the results list it per run. If any post run's kernel differs from
  the pre runs', one control run of the pre commit on the new image is made before the gates
  are read, and the gates stay post against pre.
- **Cost:** Phase 23's `indexes` runs took about 25 minutes each (≈ $0.4), of which about 16
  were `eshop-analytics`. Suite `facets` drops it and adds `facet-sel` (≈ 2 min) and the new
  kinds (≈ 1 min): about 12–15 minutes with the build, ≈ $0.25–0.3 per run. Measured on the
  developer VM at item 0b's review (release build, the suite's arguments): `lsm-reads
  --rows 1000000 --ops 20000` 113 s and `facet-sel --rows 1000000 --iterations 5` 273–321 s
  (≈ 26 s of it load, builds and settle), so `facet-sel` is ≈ 5 min, not 2; with `latency`
  (60 s plus its load) and the two e-shop runs (130 s each plus the load) the commands take
  ≈ 15 min, ≈ 20 min with the build. The suite should stay under ≈ 35 minutes per run; a
  run above that is looked at before the next. Six runs
  ≈ $1.5–1.8, one control run ≈ $0.3, under the $3 budget with room for one repeat. A run
  beyond that budget is stopped and asked about.
- **Results** in `docs/archive/experiments/phase-24-results.md`, with Phase 23's post medians alongside.

#### Cost model of the facet operation

Data (`eshop.rs:443`): 200 000 products; categories Zipf 1.1 over 500, brands Zipf 1.1 over 200.
A query's category holds on average `N · Σ p_i² ≈ 200 000 · ζ(2.2)/H² ≈ 11 000` products
(`H ≈ 5.2`); the more selective of category and brand averages several thousand rows.

- **Pre:** a bitmap lookup of those rows and a projected `multi_get` of 6 columns at ≈ 1.2 µs a
  row (Phase 23 cost model) ≈ 8–14 ms, plus the client's counts. Phase 23's closed-loop facet
  p50 was 13.8 ms.
- **Post:** the universe is 4 chunks of 2^16. Filters and selections: up to five unions and
  intersections (≈ 4 × 5 container operations). Per counted index `c`, `E_c − X` (≤ 4
  intersections × 4 chunks), then `and_len` for its values: 20 + 12 + 30 + 10 = 72 values × 4
  containers ≈ 290 container `and_len`s of arrays of a few thousand entries (≈ 2–5 µs each) or
  bitmap containers (≈ 0.3 µs) ≈ 0.4–1.5 ms. Rechecks: since Phase 22 only price changes dirty
  a facet index (price_band), and now only band-changing ones; `X` holds a few hundred rows, of
  which the query's candidates hold ≈ 5 %: tens of rows at ≈ 1.2 µs. Total ≈ 0.5–2 ms, a ratio
  of ≈ 0.04–0.15 × pre. Gates 0.3 × for p50 and p99; rows fetched ≈ 0.005 ×, gate 0.05 ×.
- **facet_global:** pre counts `f_color`'s 20 values with its D (≈ empty since Phase 22: 26 µs
  at `p22-post`). Post the same, with `X = W ∪ D_color`, plus the request's validation:
  ≈ 1.0–1.3 ×. Gate 1.5 ×.

#### Cost model of the dirty counts

`price_stock` draws a new price uniformly in `300..80 000` cents (`eshop.rs:708`), and prices at
load are drawn the same way. The band widths over that range are 700, 1 000, 1 000, 2 000,
2 500, 2 500, 5 000, 10 000, 25 000 and 30 000 cents (`eshop.rs:293–295`), so the chance that
the new price keeps the band is `Σ (w_i / 79 700)² ≈ 0.26`. Price-band dirty inserts therefore
fall to ≈ 0.74 × (a row already in D is counted by neither side). That holds because a row is
rarely changed twice between prunes: about 450 rows enter D per 120-s window out of 200 000
products, so a second price change of a row still in D is rare on both sides. Gate 0.85 ×,
for run-to-run spread (Phase 22's three post runs: 421, 469, 502; about a 2.5 σ margin,
review round 1, L2).

#### Cost model of the crossover

Review round 1, M1: the fraction is per storage because the alternative's cost per row differs.
Review round 2, M3: the bitmap path's cost per row falls with the candidates' density.

- **Bitmap path:** a projected `multi_get` of the candidates. Scattered ids cost ≈ 1.3 µs a row
  warm on the gateway (`multi_get` of 100 random `RowId`s out of 1 M: 130 µs, Phase 21; 153 µs,
  Phase 23), because each id touches its own block. Ids that share blocks cost ≈ 0.54 µs a row
  (100 clustered ids in a 1 000-`RowId` window, 16 blocks: 54 µs warm, Phase 21 results). A
  row block holds about 20–25 rows (a key range of 100 touches 4.3 blocks), so at a
  selectivity `s` a block holds ≈ 20 s candidates: below ≈ 2 % nearly every candidate has its
  own block (≈ 1.3 µs), above ≈ 10 % most share one (≈ 0.54 µs and falling toward the block's
  decode cost per row). The bitmap work itself is negligible against the fetch above 0.1 %.
- **Row path** (the row table's alternative, `BITMAP_MAX_FRACTION_ROW`): a full row scan streams
  every row at ≈ 0.33 µs a row warm (`RowId` range of 10 000: 3.27 ms, Phase 21 results). With
  the scattered cost the crossover would be `0.33 / 1.3 ≈ 25 %`; at that density the clustered
  cost applies, so the crossover is `0.33 / 0.54 ≈ 60 %`, and with the block decode shared by
  the candidates of one block it may lie higher. **Expected row crossover ≈ 40–60 %.** Default
  `BITMAP_MAX_FRACTION_ROW = 0.3`, below it because the estimate is an upper bound. At the
  sweep's 50 % point the automatic choice takes the scan; if the crossover is near 60 %, the
  forced bitmap path is up to ≈ 1.2 × faster there, close to the 1.25 × gate, so that point may
  miss; the gate stays, and a miss is recorded, not moved.
- **Column path** (the column-primary table's alternative, `BITMAP_MAX_FRACTION_COLUMN`): V3
  after Phase 7c (`docs/p0-review.md:18`) measured the index lookup 8.2 × faster than the
  column path at 0.97 %, 12 × at 0.5 %, 55 × at 0.1 %, all in the scattered regime. Extrapolated
  with a constant cost per candidate, the crossover is ≈ 6–8 %; the density effect lowers the
  cost per candidate by up to ≈ 2.4 × above a few per cent, which moves it to ≈ 10–15 %.
  **Expected column crossover ≈ 8–15 %.** Default `BITMAP_MAX_FRACTION_COLUMN = 0.1`.
- **Projection on a row table:** the alternative is the projection scan, whose cost per row is
  the column path's; the column fraction applies. It is reported in the sweep, not gated.
  (Item 9, note 11: the bitmap scan fetches from the projection, and the pre sweep measured
  it faster through 50 %, so the row fraction applies.)
- **Counts** favor the bitmap more (V3 counts 51–214 ×): `Bitmap` fetches no clean row, so it
  should win at every point of the sweep without a residual; with a residual, `Fetch` against
  `Scan` follows the lookup's crossover, with the candidates of `facet_candidates` as `s`.

#### Cost model of the fixed per-query cost

Phase 23 gateway figures: warm point by key 4.17 µs; the light-customer history 184 → 396 µs
service time, paced on four busy vCPUs. The query path adds `bind`, `usable_conjuncts`, clones
of the table, index and projection definitions (`Txn::table_def`, `indexes_of`,
`projections_of`, `txn.rs:318–342`), the row-to-batch build (`exec.rs:44`) and the result's
columns. Locally these are a few µs on a point query; the paced figure is stretched by CPU
sharing. Exit 5 measures it unloaded so the end-of-P2 review has the split, and its gate only
keeps it from growing. Phase 24's new plan-time step (the bitmap estimate) runs only when the
primary-key and ordered rules do not answer, which a counter test checks.

### References

Read upstream for this draft (not in `refs/`); the reviewer should check the citations:

- **Disjunctive facets:** Lucene `DrillSideways`
  (`lucene/facet/src/java/org/apache/lucene/facet/DrillSideways.java`: each dimension's counts
  under the other dimensions' drill-downs); Solr's tagged filters with `{!ex=tag}` exclusion;
  Elasticsearch `post_filter` with per-aggregation filters.
- **Bitmap intersection and its costing:** PostgreSQL `src/backend/executor/nodeBitmapAnd.c`,
  `nodeBitmapOr.c`, and `cost_bitmap_and_node` in `src/backend/optimizer/path/costsize.c`.
- **Roaring operations:** `roaring-rs` (`roaring/src/bitmap/ops.rs`, `RoaringBitmap`'s `&`, `|`,
  `-` and `intersection_len`); `refs/` currently holds only DuckDB, so fetch it with
  `./scripts/fetch-refs.sh`.

## Test plan

- **Apply** (`crates/rizzdb-txn/src/index.rs` tests, exit 1): the dirty-on-change cases on a
  writer, with `check_rules` after each; a model of D over random mutation sequences (proptest);
  delete and re-insert of a row; `a_loaded_writer_replays_unchanged_puts_then_skips_after_settle`
  (review round 1, L6).
- **Engine, per storage** (`crates/rizzdb-txn/tests/facets.rs`, new; `on_storages!`): the
  filtered-count property test of exit 2 (random histories, open read-write transactions with
  own inserts, updates moving rows into and out of selections, patches and deletes); the
  rows-fetched counter cases; a filter on a counted column; errors; `bitmap_scan` equals a
  filtered scan, own writes included; `bitmap_estimate` ≥ the true candidates; reopen with
  indexes answering the same counts; `RIZZDB_LSM_TINY`.
- **Query** (`rizzdb-query`, exit 3): condition extraction (`OR` of equalities); the selectivity
  rule's choices at estimates around each fraction, per alternative; the counter test that
  primary-key and ordered plans capture no bitmap root (`IndexStats::estimate_captures`
  unchanged); a dropped estimate's conjunct in the residual; a counted column without a bitmap
  index choosing `Scan`; `NotCovered` on the automatic `Bitmap` path falling back to `Scan`; the known limits as tests of today's
  behavior; a property test that the bitmap plan equals the residual plan; the three facet
  paths equal (property test, filters on counted columns included); `explain` and
  `explain_facets` goldens; `explain` of Q1–Q3 unchanged (exit 7).
- **Model differential** (`tests/model`, exit 6): ops `FacetCounts { filters, selections,
  counts }` and `BitmapQuery { conds }` over the history's bitmap indexes: `items(category)` as
  today and two new ones, `lines(sku)` and `lines(day)` (`tests/model/src/history.rs:626`;
  NOT NULL columns, no schema change), so `lines` requests span two indexes; requests with no
  counted column check `matched`; the model computes counts from its rows with the disjunctive
  rule. All three storages
  and `RIZZDB_LSM_TINY`.
- **Crash loop** (`crates/rizzdb-bench/src/crash.rs`, exit 6): after every recovery,
  `facet_counts_filtered` over `side_v` and over the `category` index, each with a random
  filter and a random selection on its own index, equals the row store's counts.
- **Loom:** the same-value variant of the prune model (["Concurrency"](#concurrency)).
- **E-shop** (`tests/eshop.rs`): item 0's emulation against a scan oracle; item 10's engine call
  equal to the emulation on a small run; `check_stock` passes.
- **Item 1:** a work-counter test that a limited read's ask returns to its need after a full
  chunk; the deterministic coverage count.

## Decisions

Taken by agent judgment under the P2 delegation unless marked; to be summarized in a P2
decision log row on approval.

1. **Dirty on change** (ADR-0031), folding Phase 22's patch rule into it as its image-free
   case, as the plan asks.
2. *(Moved to Phase 24b: one facet index over several columns, one dirty set per column.)*
3. *(Moved to Phase 24b: bands in the index definition.)*
4. **Disjunctive semantics for selections; filters are never excluded** (ADR-0032 decision 1;
   review round 1, M2): a column's counts exclude its own selection, the standard e-shop
   sidebar; a filter applies to every count, so conjunctive counts are a filter.
5. **Exactness through `X = W ∪ ⋃ D` and `R = ((X − W) ∩ ⋃_c E_c) ∪ W`** (ADR-0032 decision 3;
   review round 1, H1): no clean row fetched, every own image evaluated.
6. **The selectivity rule is a fraction of the bitmap cardinality bound per alternative
   storage path** (ADR-0032 decision 5; review round 1, M1, decided by the coordinator): row
   0.3, column 0.1 (review round 2, M3: from the density-aware cost model), both checked by the
   sweep's 1.25 × gate on both storages; no statistics (P3).
7. **`Scan::Bitmap` replaces `Scan::Index`**: one bitmap path for one or several conditions.
8. **The e-shop's facet operation gets the v2 shape in item 0**, emulated, so the pre runs
   measure the same logical work the post runs answer in one call.
9. *(Superseded by decision 14.)*
10. **No move of maintenance off the commit section** (Scope): the measurement the plan asks
    for is item 0's per-commit index work, and the phase reduces it.
11. **Suite `facets` without `eshop-analytics`** (kept after review round 1, L7): the analytics
    queries read `order_lines`, a column-primary table with no bitmap index, so neither the
    dirty rule nor the selectivity rule can reach their plans; the column scan and aggregate
    code is unchanged; a golden checks the plans of Q1–Q3. It saves ≈ 16 minutes per run,
    which pays for a control run within the budget.
12. *(Moved to Phase 24b: the format generation, needed only by the multi-column record and
    index file.)*
13. **Multi-column indexes and bands: decision 13's fallback taken** (draft open question 1
    decided "keep" by the coordinator; review round 1, M4, then decided the fallback). They
    move to Phase 24b ([below](#deferred-to-phase-24b)) with the stock band and the
    multi-column crash-loop index.
14. **The fixed per-query cost is measured only, gated for no regression** (draft open
    question 2; coordinator, 2026-11-18). Decision D3 puts the query engine in P3, and Phase 25
    rebuilds the scan path, so removing the planner's definition clones or the ordered-index
    path's row build now would be thrown away. **Phase 23's paced history p50 miss (2.15 × pre
    service time, decision log row 18) stays open** until Phase 25 and P3; Phase 24 only keeps
    it from growing (exit 4's history p50 ≤ 1.1 × pre) and measures it (exit 5). Phase 24's own
    facet operation builds no rows (counts come from bitmaps), so its gates do not depend on it.
15. **The fractions may be set by item 9 from the local sweep** (draft open question 3;
    coordinator, 2026-11-18; per storage after M1). The defaults before data are 0.3 (row) and
    0.1 (column). If item 9 changes them, the values and the sweep figures behind them are
    recorded in an implementation note and committed before `p24-post-1`; they do not change
    after that. Exit 3's 1.25 × gate is fixed now and is not moved.
16. **The e-shop facet v2 selection rates are accepted** (draft open question 4; coordinator,
    2026-11-18): one or two colors 30 %, two or three adjacent price bands 20 %, one size 15 %;
    the in-stock selection (50 %) moves to Phase 24b with the stock band (M4; amendment confirmed by
    the coordinator, 2026-11-18); category and brand are filters. They are **a
    benchmark choice, not derived from data**. Pre and post run the same shape, emulated in the
    client in the pre runs (item 0) and one engine call in the post runs (item 10).

## Open questions

None. The draft's four were decided by the coordinator on 2026-11-18 (decisions 13–16), and
review round 1's M1 and M4 by the coordinator.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-24/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately.
Review rounds after items 0a–2, 6a–6c, 7–8b and 9–10 (Phase 23 retro; review round 2, low 9).
Items 3–5 of the first draft moved to Phase 24b; the numbers are kept so the review log stays
traceable. Review round 2 (M4) split item 0 into 0a and 0b, item 6a into 6a and 6b (the first
draft's 6b is now 6c), and item 8 into 8a and 8b.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0a | Bench lines and emulation: e-shop facet v2 emulated, `facet rows fetched/op`, per-commit index work line; `lsm-reads` fixed-cost kinds with `plan`/`run` timed separately | Emulation-vs-oracle test; the lines in a developer-VM run | Phase 23 closed | Implemented (note 1) | `9109f85` |
| 0b | `facet-sel` (forced paths the pre code has; row table, row table with projection, column-primary table; residual column); suite `facets`; runs `p24-pre-1..3` with kernels | Dry run of the suite; a local `facet-sel` run; pre runs in the bucket | 0a | Implemented (note 2; pre runs pending) | `f4633c3`, `eba6f9d` |
| 1 | Carried lows and the flaky count: L1 (ask shrinks to the need after a full chunk), L2 (doc), L3 (`Arena::with` removed with its test line); deterministic coverage set in `lines_histories_match_the_model_on_every_storage` | Work-counter test for L1; coverage test deterministic (fixed master), master printed on failure; full DoD with and without `RIZZDB_LSM_TINY` | — | Implemented (note 3) | `7172d7a` |
| 2 | Dirty on change: the skip, the folded patch rule, `index_unchanged_skips`; the loom same-value variant | Exit 1's unit tests; `check_rules` after each commit; `a_loaded_writer_replays_unchanged_puts_then_skips_after_settle`; loom; full DoD | 1 | Implemented (note 4) | `610200a`, `1746700` |
| 6a | `Candidates` (transient chunked roaring sets): `or_of`, `and`, `and_not`, `len`, `and_len` against a `PBitmap`, `iter` | Unit and proptests against `BTreeSet` | 1 | Implemented (note 5) | `93ed76c` |
| 6b | `facet_counts_filtered` and `try_facet_counts_filtered`: filters, selections, `E_all`, rechecks of `R`, own images, the request checks | Exit 2's property and counter tests on three storages | 2, 6a | Implemented (note 6) | `b00ec1c` |
| 6c | `bitmap_scan`, `try_bitmap_scan`, `bitmap_estimate`, `facet_candidates`, `facet_candidates_estimate`, `IndexStats::estimate_captures`; the `Reader` methods | `bitmap_scan` and `facet_candidates` equal filtered scans with own writes; estimate bound tests | 6b | Implemented (note 7) | `7aab945`, `321f2f0` |
| 7 | Model and crash loop: `FacetCounts` and `BitmapQuery` ops, `lines(sku)` and `lines(day)` bitmap indexes; the crash loop's filtered-count check after recovery | Exit 6's differential and campaign | 6c | Implemented (note 8) | `38f9caa` |
| 8a | Planner: condition extraction (`OR` of equalities), `Scan::Bitmap` replacing `Scan::Index`, residual, `explain` | Bitmap plan equals the residual plan (property test); `explain` goldens; Q1–Q3 golden | 6c | Implemented (note 9) | `448a816` |
| 8b | The per-storage selectivity rule, the alternative `A`, no root capture on point and ordered plans, the known-limit tests | Exit 3's rule tests | 8a | Implemented (note 10) | `6de108d`, `9e433d0` |
| 9 | `rizzdb_query::facets`: the three paths, `explain_facets`; `facet-sel` automatic choice and facet paths; both fractions from the local sweep, in a note committed before `p24-post-1` | Path-equality property test; the sweep locally within 1.25 × at every point on both gated tables | 8b | Implemented (note 11) | `83a3cc6`, `2c26d10`, `412cd30` |
| 10 | E-shop: facet and facet_global as engine calls, `EMULATIONS` without `facet` | Post-equals-emulation test; `check_stock`; exit 4's deterministic line locally | 9, 7 | Implemented (note 12) | `56ed16e`, `2d7abd5` |
| 11 | Measurement: runs `p24-post-1..3` (plus a control if the kernel changed); `docs/archive/experiments/phase-24-results.md` | Exits 1, 3, 4, 5 and 7 met, or the miss recorded and taken back to design | 10 | Implemented (note 13; one miss recorded) | `phase-24/11` (the results commit) |

**Size** (review round 1, M4; restated after round 2, M4). Non-mechanical estimates: 0a about
250; 0b about 250; 1 about 120; 2 about 150; 6a about 200; 6b about 300; 6c about 350 (with
`facet_candidates`, review round 2, M1); 7 about 300; 8a about 250; 8b about 200; 9 about 350;
10 about 150: ≈ 2 900 lines. Phase 23 estimated ≈ 3 400 such lines and inserted 10 432 lines in
`crates/` (tests, review fixes and moved code included), ≈ 3 × its estimate. At that ratio
Phase 24 inserts about 8 500 lines in `crates/`, below Phase 23, so L. With multi-column indexes
and bands (≈ 1 100 more estimated, ≈ 3 300 more inserted) it would have reached about 11 800,
above Phase 23, which is why they are split off.

## Deferred to Phase 24b

A stub, not a spec (review round 1, M4). Phase 24b gets its own spec after Phase 24 closes,
with its own pre and post runs. Its ADR (multi-column bitmap indexes and bands) is written then;
ADR-0031 covers only the dirty rule, which Phase 24b extends per column.

**Scope:**
- **Multi-column bitmap indexes:** `IndexKind::Bitmap { columns: Vec<BitmapColumn> }` (1–16
  distinct live NOT NULL columns), one root and one writer for all positions, **one dirty set
  per position** (one shared set would make `facet_global` recheck every price change's row),
  per-position `dirty_inserts`; the single-column form and its reads unchanged.
- **Numeric bands:** `Bands` of 1–255 strictly ascending bounds of `Int64`, `Decimal`, `Date`
  or `Timestamp`; the band number (bounds `≤` the value) is the position's value; dirty on
  change compares bands.
- **E-shop:** one `products_facets` index over brand, category, color, size, material, `price`
  banded at the `price_band` bounds and `stock` banded at `[1]`; the in-stock selection (50 %,
  decision 16); stock-band dirty inserts reported.
- **Model and crash loop:** facet DDL with several columns and bands; the crash loop's
  `side_v` as a two-position index with a banded column (the side table gains an `Int64`
  column `w`, since a column appears once per index); the two-position variant of
  `loom_per_row_prune_skips_rows_changed_after_capture` (review round 1, L5).
- **Format generation:** `CreateIndex` kind 1 with `count u8` and per column `column u16 |
  band_count u8 | bands`; the index file body per position with `column u32 | type u8` (the
  codec's `DataType` tag, as today's file, `index_file.rs:8–16`) `| band_count u8 | bands |
  values | dirty` and a rule X11 (positions and bands equal the definition); new manifest
  magic, segment format and payload version, older databases refused (review round 1, L8).

**Carried rules** (from review round 1):
- **M3, persistence order:** the schema item refuses multi-column and banded DDL with
  `Unsupported` **before** the `CreateIndex` append (or offers it only through a test-only
  entry that never logs); the writer item keeps multi-column indexes unpersisted (no index
  file written; rebuilt by the handover at open), with a test that a reopen rebuilds them; the
  index-file item lifts that and lands the file format with its recovery tests. No persisted
  form exists before its recovery rule (Phase 23 review round 1, finding 6).
- **M5, every site that reads an indexed value takes the band:** `replay_exact`'s patch slot
  (`index.rs:964`), `settle_loaded` (`:1015`), `row_keeps_bounded` (`:227`), `dirty_matches`
  (`:2039`), the handover build (`IndexBuild`), `own_matches` (`:2058`), and
  `IndexShared::default` (`:104`, the default's band for a short row). Tests: a band-crossing
  patch replayed through a loaded writer equals the live apply, and a prune over rows whose
  versions cross bands keeps exactly the bands of its keep-sets.

## Implementation notes

1. **Item 0a.** No engine change.
   - **Facet v2, emulated** (`crates/rizzdb-bench/src/eshop.rs`): `draw_facet` draws a
     `FacetDraw` (category by Zipf; brand by Zipf in half the queries; one or two distinct
     colors in 30 %; two or three adjacent price bands in 20 %; one size in 15 %, in that fixed
     order of draws, so item 10 reuses it unchanged), and `facet_of` answers it as the
     emulation: `index_scan` on the more selective of category and brand fetching brand,
     category, color, size, material and price band, then the other filter, the selections
     and the disjunctive counts in the client. It returns a `FacetResult` (`matched`, counts
     per color, size, material and price band in value order without zeros, `rows_fetched` =
     the scan's rows). **`facet rows fetched/op` at pre counts the rows the index scan
     returns, that is, the visible rows of the filter value after the index's recheck of its
     dirty candidates** (`index_scan` drops candidates that fail it), not the bitmap's
     candidates before the recheck; exit 4's 0.05 × gate compares post's `rows_fetched`
     (`|R − W|`, the committed rows read for rechecks) with this. The client counts into arrays indexed by value instead of Phase 23's
     hash maps (cheaper client work; the pre runs are taken at this commit, so pre and post
     compare the same client). `EMULATIONS`' facet text names the selections. Test
     `facet_emulation_equals_a_scan_oracle` (`tests/eshop.rs`): 300 drawn queries and 12 with
     every selection at once, after a run whose price changes dirtied the price-band index,
     equal counts computed from a scan of the products; it also checks the draws' shape (at
     most two distinct colors in range, none or two or three adjacent price bands in range,
     at most one size). Review of items 0a–0b: `facet_emulation_matches_hand_computed_counts`
     sets six products by hand and checks literal counts for a query with selections on
     colors and sizes at once.
   - **Report lines:** `facet rows fetched/op: mean M, max X` after the history line (the
     per-operation fetched counts are now kept per `Op`), and `index apply/commit (applies,
     nodes, containers)`: the deltas of `IndexStats::apply_commits`, `apply_nodes` and
     `apply_containers` over the measured window per committed write transaction (the
     workload's commits; the analytics thread does not write). **Definition, kept for item 2
     and the post runs:** one *apply* is one `IndexStats::apply_commits` count, which the
     writer adds once per commit record it is handed, that is, per attached bitmap index
     and per commit that touches the index's table (`touches`: any mutation of the table),
     handover catch-up and attach tail included, whatever the commit's mutations do to the
     index. A products commit is six applies (the six facet indexes), a commit of carts,
     orders or order lines only is none, and the ordered index `orders_customer_created`
     is not a bitmap writer. Item 2's skip of unchanged values does not change the count
     (the record is still applied); it lowers `nodes` and `containers` per commit.
   - **`lsm-reads` fixed-cost kinds** (`fixed_cost_kinds` in `experiments.rs`), after the
     Phase 23 index kinds, each on an engine reopened like the others, with their cache and
     Bloom counts outside the run's totals (as the index kinds'): `query point by key`
     (`rizzdb_query::execute`), `index first entry of a category` (the direct
     `Txn::index_range_keep` with `First { n: 1, tie: 1..2 }`, the comparator exit 5 names;
     a kind of its own), `query first entry of a category` (asserted once per engine, untimed,
     to be answered through `items_category_id` without a fallback), `plan only`, and
     `query point by key, bitmap copy`. **Deviation (plan/run split):** `execute` cannot be
     split from outside, so the split is a separate kind, `query point by key, plan + run`,
     which calls `rizzdb_query::plan` and `rizzdb_query::run` as two timed steps and reports
     them as `query point by key: plan` and `query point by key: run`; `query point by key`
     itself stays one `execute` call as exit 5 says. **The copy** `items_bitmap` is loaded by
     regenerating `items`' rows from the same seed (every tenth key left out, as in
     `items`), with the bitmap index `items_bitmap_category`. Review of items 0a–0b: the
     copy is built only before the last kind, `query point by key, bitmap copy`, and its
     index is waited for after that kind's reopen; before, it existed for every fixed-cost
     kind and each reopen rebuilt its bitmap index next to that kind's cold pass. Each run prints one summary line per storage
     and pass, `fixed per-query cost (<run>, p50): …`, with the differences and ratios to
     the direct calls and the split.
   - **Developer-VM run** (release build): `eshop --products 20000 --seconds 10 --rate 180`
     printed `facet rows fetched/op: mean 766.3, max 3689` and `index apply/commit (applies,
     nodes, containers): 2.12, 0.23, 0.07`; `lsm-reads --rows 100000 --ops 2000`, LSM warm:
     query point by key 4.70 µs against point by key 1.96 µs (2.39 ×), plan 1.20 µs + run
     3.00 µs, query first entry 5.28 µs against the direct read 2.98 µs, bitmap copy 4.62 µs.
     After the review fixes, `lsm-reads --rows 1000000 --ops 20000` (the suite's command)
     took **113 s** wall locally, both storages; LSM warm: query point by key 6.94 µs against
     point by key 4.40 µs (1.58 ×), plan 1.22 µs + run 5.34 µs, query first entry 5.80 µs
     against 3.04 µs direct, bitmap copy 7.11 µs (1.03 × the point query).
2. **Item 0b.** No engine change in behavior; one measurement field (review of items 0a–0b,
   below).
   - **`facet-sel`** (`rizzdb-experiment facet-sel --rows N [--iterations K]`, default 5;
     `experiments::facet_sel`, `SimVfs`, one engine with the bench's LSM settings): three
     tables of `N` rows, `sel_row` (LSM row table, no projection; scan path `Row`),
     `sel_proj` (the same with a projection of `id, sel, half, f, r`, compacted; scan path
     `Column`; reported) and `sel_col` (column-primary through `column_primary_tables`; scan
     path `TableColumns`), with the same rows: `sel` (bitmap; values 0–5 select 0.1, 1, 3, 7,
     15 and 25 %, value 6 the rest), `half` (bitmap, 0/1), the counted `f` (bitmap, 20
     values), the residual `r` (unindexed, 0/1) and a 25-byte `pad` text, values drawn
     independently per row. **Deviation:** the seven points cannot be disjoint values of one
     column (they sum to 101.1 %), so the 50 % point is `half = 0` on a second bitmap
     column; the other six are `sel = k`. **Deviation:** each table therefore has three
     bitmap indexes, `sel`, `half` and `f`, where the spec names one; `half` serves the
     50 % point only, and `f` is the counted column, indexed so that item 9's `Bitmap`
     facet path can count it (a counted column without a bitmap index makes the automatic
     choice `Scan`). Neither is read by the pre paths' queries except through `sel` or
     `half` as the condition. The selected rows are each index's count of the
     value (`Txn::facet_counts`) and are printed with the point. Sweeps per point: the
     lookup `SELECT id, f WHERE cond`, the counts `… GROUP BY f, COUNT(*)` (the pre code
     has no filtered facet call, so the counts are the group-by query), and the counts
     with `AND r = 0`; paths forced `Index` (`bitmap`) and the table's scan path (`scan`).
     Each query runs once per path untimed (results checked equal, the trace's path checked
     and no fallback), then per path one warm-up pass and `K` timed passes back to back.
     **Timing choice:** an interleaved first version let each full scan evict the blocks the
     next bitmap pass read (row table at 0.1 %: 8.2 ms against 1.25 ms back to back), which
     the warm cost model does not describe. Each line also reports the block-cache misses and
     the values decoded per timed pass, and each sweep ends with a `crossover` line (the last
     point where `bitmap` is faster, the first where `scan` is). Item 9 adds the facet paths
     and the automatic choice. Test `facet_sel_completes_at_small_scale` (20 000 rows).
   - **Suite `facets`** (`scripts/bench/gce-startup.sh`): `lsm-reads --rows 1000000 --ops
     20000`, `latency --seconds 60 --storage lsm`, `eshop` closed loop, `eshop --rate
     ${RIZZDB_RATE:-180} --seconds ${RIZZDB_PACED_SECONDS:-120}` into `eshop-paced-nvme.txt`,
     and `facet-sel --rows 1000000 --iterations 5` into `facet-sel.txt`; no `eshop-analytics` (decision 11).
     `RIZZDB_SUITE_DRY=1 bash scripts/bench/gce-startup.sh facets` lists the five commands;
     each ran locally at short durations (`lsm-reads --rows 100000 --ops 2000`, `latency
     --seconds 10 --rows 100000`, both `eshop` runs with `--products 20000 --seconds 10`,
     `facet-sel --rows 100000 --iterations 2`) and printed its lines.
   - **Local `facet-sel --rows 1000000`** (developer VM, release; 321 s wall, 26 s of it the
     load, the builds and the settle). Lookup p50, bitmap against scan:

     | Point | Row table | Row + projection | Column-primary |
     | --- | --- | --- | --- |
     | 0.1 % | 1.87 ms / 823 ms | 0.084 / 5.79 ms | 1.57 / 96.9 ms |
     | 1 % | 27.8 ms / 1 172 ms | 0.83 / 8.51 ms | 330 / 148 ms |
     | 3 % | 73.3 ms / 878 ms | 2.02 / 10.2 ms | 411 / 164 ms |
     | 7 % | 282 ms / 853 ms | 6.52 / 15.4 ms | 463 / 140 ms |
     | 15 % | 379 ms / 897 ms | 8.80 / 20.6 ms | 859 / 151 ms |
     | 25 % | 513 ms / 848 ms | 15.4 / 28.8 ms | 792 / 173 ms |
     | 50 % | 724 ms / 966 ms | 28.3 / 43.7 ms | 1 253 / 180 ms |

     The counts sweeps take 0.5–1.3 × the lookup's time on the same path and point and
     have the same crossover on every table. The forced crossover is above
     50 % on the row table (expected 40–60 %) and on the row table with a projection
     (whose bitmap path fetches from the projection), and **between 0.1 and 1 % on the
     column-primary table, against the expected 8–15 %**. The work counters locate it at
     the block cache (`LsmConfig::cache_bytes` = 128 MiB of the standard 256 MiB budget):
     from 1 % every column-primary bitmap pass reads 4 546–5 445 blocks from the `Vfs`
     (none at 0.1 %), and from 7 % every row-table bitmap pass reads 24 094–25 652 of the
     table's 25 652 blocks, while at 100 000 rows (everything cached, no misses) the
     column-primary crossover lies between 25 and 50 %. The cost model assumed cached
     fetches. This is pre data for exit 3; the gate, the defaults and the targets are not
     changed here (decision 15 leaves the fractions to item 9; reported to the coordinator).
   - **Review of items 0a–0b.** **Coordinator decision:** the sweep keeps its table size and
     the bench's 128 MiB cache (the e-shop's), so the misses are realistic; item 9 sets both
     fractions from the measured crossovers under decision 15, the column fraction expected
     below 1 %; no default changes now. Changes:
     - Each table's line after the load gives its row-tree blocks, run bytes, the average
       block's file bytes and the cache capacity in such blocks, from a new
       measurement-only field **`LsmStatus::row_blocks`** (the row tree's data blocks, the
       sum of `RunHandle::block_count`; `crates/rizzdb-txn/src/lsm.rs`). **Deviation:** item
       0b was to change no engine code; this field changes no behavior. After each table's
       sweeps a line gives what the cache holds: blocks, bytes and the charge per held
       block, and the evictions and misses so far.
     - The `crossover` line prints the faster path at every point, marked `NOT
       MONOTONIC`, when some point where the scan is faster lies before one where the
       bitmap path is.
     - The suite passes `--iterations 5` explicitly.
     - **The cache explanation, measured** (1M rows, 273 s wall): by file bytes every
       table fits (`sel_row` 25 652 blocks of 4 186 bytes, 107 MB; `sel_col` 5 445 blocks
       of 6 840 bytes, 37 MB; cache 134 MB), but the cache charges a held block's decoded
       size: about 9 976 bytes a row-format block (13 448 held at capacity) and about 61 994
       bytes a column block (2 161 held). A bitmap pass touching more blocks than that, in
       the same order every pass, misses every block under LRU: from 1 % on `sel_col`
       (4 546–5 445 misses a pass) and from 7 % on `sel_row`; at 0.1 % the candidates touch
       fewer blocks than the capacity and every pass hits. The row scan misses every
       block in every pass too (25 652), so on `sel_row` both paths pay the misses; the
       table-columns scan of `sel_col` and the projection scan read with no block-cache
       misses, so on `sel_col` only the bitmap path pays them. The crossovers are unchanged (column between 0.1 and 1 %; row and row with
       projection above 50 %), and every sweep was monotonic.
3. **Item 1.**
   - **L1** (`crates/rizzdb-txn/src/ordered.rs`, `index_read`): after a chunk that came back
     full the ask is reset, so the next chunk asks for the entries the read still needs;
     after a short one it doubles as before. A full chunk needs more chunks only when its
     entries are filtered after the storage (rows of this transaction's write set). **New
     counter** `IndexStats::ordered_entries_asked` (the sum of every chunk's `max`, Relaxed),
     the work counter the acceptance asks for; nothing reads it but tests. Test
     `a_limited_read_asks_for_its_need_after_a_full_chunk` (`tests/ordered_indexes.rs`,
     reference storage, whose walk is exact): five dead entries, then ten rows the
     transaction rewrote, then committed rows, `limit 5`: 5 + 10 + 5 = 20 entries asked; with
     the ask left at 10 after the full chunk (the old code) it is 25, and the test fails.
   - **L2** (`crates/rizzdb-bench/src/ltm.rs`, `verify_ordered`): the doc says the pages are
     the entries visible at the snapshot (`Txn::index_entries` leaves out stale ones), one
     per present key.
   - **L3** (`crates/rizzdb-column/src/log.rs`): `Arena::with` and its assertion in
     `borrowed_reads_equal_get` removed (no other caller).
   - **The coverage count** (`lines_histories_match_the_model_on_every_storage`,
     `crates/rizzdb-txn/tests/differential.rs`): per storage the test runs a fixed set of
     300 histories, `seed::fixed_seeds(300, COVERAGE_MASTER)` with the constant master
     `0x24`, and counts the kinds over it only; the bounds (every kind on every storage, each
     at least 5) are asserted for that set, with the master in the message. It then runs 300
     random histories of `history_seeds` for the differential, uncounted. With `RIZZDB_SEED`
     only that history runs (the fixed pass and the bounds are skipped), and a failing
     history of either set prints its own seed (`seed::for_seeds`, which `for_each_seed` now
     calls). The fixed set's counts are the same on all three storages (they come from the
     model); the rarest kind occurs 10 times. **Deviation:** the spec's wording leaves open
     whether the fixed set also runs the differential; it does (the counts are of kinds the
     engine ran and matched), so the test runs 600 histories per storage instead of 300
     (about 18 s against 9 s). `seed::fixed_seeds` has a unit test.
4. **Item 2.**
   - **The rule** (`crates/rizzdb-txn/src/index.rs`): `IndexWriter::unchanged(&Applied)`, which
     `apply_mutation` asks first. Step 1 is Phase 22's patch rule, now
     `IndexWriter::names_column` (a patch whose slots do not hold the column is unchanged,
     no image read). Step 2: a delete always changes; a put (a full row, or a patch's
     resolved image) is unchanged only if the row is outside D (`dirty_values`, which equals
     D), its latest code is known, and `ValueCodes::code_of` of the after-image's value
     (`IndexShared::default` for a short row) is that code; an insert's row has no latest
     code, so it always changes. A skipped mutation sets no bit, adds no D entry, moves
     nothing in `dirty_by_ts` and adds no `dirty_inserts`. `affected_by` is gone: the rule
     is one function, and `replay_exact` calls only its step 1 (`names_column`), as the spec
     says (a loaded writer's D is the file's; ADR-0031 decision 3).
   - **Counter:** `IndexShared::unchanged_skips` (Relaxed), read by
     `Engine::index_unchanged_skips(i)` (`#[doc(hidden)]`, measurement, as
     `index_dirty_inserts`). It counts step-2 skips only: a patch of another column is not
     counted. The e-shop report gains `facet unchanged skips (brand, category, color, size,
     material, price_band): [...]` over the measured window (the Measurement section's
     "unchanged-skip count (post)"; the pre runs have no such line). A local paced run
     (20 000 products, 20 s at 180 ops/s) printed price-band skips 18 against dirty inserts
     35; the other five indexes 0 and 0.
   - **Tests:** `dirty_on_change_matches_a_model_on_every_storage` (reference, LSM and
     column-primary; four seeds per storage per run, 200 steps each): full-row updates and
     patches that keep or change `cat`, patches of another column, deletes, re-inserts and
     complete prune passes; after every commit D, `dirty_inserts` and `unchanged_skips`
     equal the model exactly, `check_writer` (with the full `check_rules`) and the superset
     check pass, and each history holds at least three kept, three changed and three
     other-column updates. `unchanged_puts_leave_the_dirty_set_alone` steps through the
     listed cases (keep outside D: skipped and counted; change: enters D; keep inside D:
     applied as before, the row moves to its newest `dirty_since`; delete and re-insert:
     enter D). `a_loaded_writer_replays_unchanged_puts_then_skips_after_settle`
     (`index_file_tests.rs`): an index file written with D = {row 0}; after it, a put
     keeping row 0's value (in D), one keeping row 1's (outside D) and a change of row 2;
     the loaded writer replays them with no skip counted and the file's D unchanged, its
     settle equals a fresh build, and two commits applied to the settled writer then skip
     the kept put (counted, D stays empty) and put the changed row in D. Loom:
     `loom_per_row_prune_with_a_same_value_commit`, the prune at 3 against a commit at 4 of
     row 0's current value "b" (exact or dirty at 3 and 4, the bit of "b" kept).
   - **Existing tests that encoded the old rule:**
     `patches_skip_indexes_on_other_columns` (`tests/patch.rs`) asserted that a full-row
     update dirties every index; the update writes row 9 back unchanged, so it now dirties
     none and counts one skip per index, and a second update that changes `a` dirties the
     index on `a` only. `swaps_install_under_saturation` (`projection_tests.rs`) indexed `k`,
     which its writers never change, so with the rule D stayed empty and the GC prune it
     waits for never installed (a 10 s timeout); the test now commits 100 new keys after the
     attach (inserts always change), so the prune installs run while the writers do (the
     index stays on `k`; `v` is nullable and cannot be bitmap-indexed).
   - **Review of items 1–2.**
     - M1: `dirty_on_change_history` now commits one to three rows per transaction, holds up
       to three read-only transactions pinned at past snapshots across commits and prunes,
       and prunes at the oldest pin (the visible snapshot without one). After a prune the
       writer's D must lie within the model's and keep every row changed after the horizon
       (with no pin it must be empty); the model then takes the writer's D. After every
       commit, at the visible snapshot and at every pinned one the root still covers, the
       superset check passes and each value's `index_lookup` equals a filtered scan at that
       snapshot. Each history needs at least 10 kept, 10 changed and 10 other-column
       updates, 50 multi-row commits and 5 pinned checks (over 72 local histories the
       minimums were 41, 82, 52, 114 and 28).
     - M2: `swaps_install_under_saturation` lost its install-against-commit contention on
       the same rows with the first fix (new keys are inserted once, so no commit touches
       a row the prune installs). The test now also creates a table `u (k, g NOT NULL)`
       with 100 rows and, after the index on `t.k` attaches under the load, a bitmap index
       on `u.g` and two churn writers that patch `g` of the same 50 rows each to a new
       value on every commit. The starvation deadline on the prune installs is unchanged;
       the test prints `prune_rows_skipped` (rows changed after their keep-set), which was
       32–50 in five local runs. Not asserted, as it depends on the interleaving. (A
       delete-and-re-insert churn, tried first, gives the keys new `RowId`s and skipped no
       row.)
     - L3: `patches_skip_indexes_on_other_columns` checks the lookups after the kept update
       (`a = 9`: 1, `a = 10`: 1, `k = 9`: 1, `c = 0`: 15, `c = 7`: 5) and after the change
       of row 9's `a` to 10 (`a = 9`: 0, `a = 10`: 2, the others unchanged).
     - L4, **deviation:** the D model runs seeded histories through
       `rizzdb_model::seed::for_each_seed` (four seeds per storage per run, 200 steps each,
       `RIZZDB_SEED` reproduces one), not proptest as the test plan says; shrinking is not
       needed to read a failing history, which prints its seed.
     - L5: `unchanged_skips` counts only while the index is `Attached`
       (`IndexShared::rep.lifecycle()`): a handover's private catch-up and attach tail
       re-apply commits to build a writer, and their skips are not skips of the live index,
       so they do not count; a loaded writer counts once it is installed.
5. **Item 6a.** `Candidates` in `crates/rizzdb-txn/src/pbitmap.rs`: a `BTreeMap` from chunk
   key (`seq >> 16`) to one owned `RoaringBitmap`, never empty, built per read and never
   shared or published (so no `Arc`, unlike `PBitmap`). Operations: `or_of` (the union of
   persistent bitmaps, one condition's values), `insert`, `contains`, `and`, `and_not`, `or`
   (the union of two sets; needed for `X = W ∪ ⋃ D` and `⋃_c E_c ∪ E_all`, which the spec's
   list leaves implicit), `len`, `is_empty`, `and_len` against a `PBitmap` (walking the side
   with fewer chunks) and `iter` in ascending order. Results drop emptied chunks. Tests:
   the proptest `candidates_match_btreeset` (256 cases: random `PBitmap`s, one a clone of
   another with more values so chunks are shared, every operation against `BTreeSet`) and
   `candidates_drop_emptied_chunks`. Until item 6b uses it, the type carries
   `#[cfg_attr(not(test), allow(dead_code))]`, which 6b removes.
6. **Item 6b.** `crates/rizzdb-txn/src/facets.rs` (new): `FacetSelect`, `FacetRequest`,
   `FacetCounts` (exported from `rizzdb_txn`), `Txn::facet_counts_filtered` and
   `Txn::try_facet_counts_filtered` (the read guard on the request's table; the forced form
   waits `reattach_wait` in `index_capture`, the `try_` form does not).
   - **Algorithm**, as "Filtered counts": one root captured per involved index (filters,
     selections and counts, each once); each condition's set `S` is `Candidates::or_of` of
     its values' bitmaps; `F` is their intersection over the filters (`None`, "every row",
     without one); `W` the write set's rows of the table; `X = W ∪ ⋃ D`; `E_c` per counted
     index (`F` and the selections not on its column) and `E_all`. Clean counts per value
     are `|bitmaps_c[v] ∩ (E_c − X)|`, or `|bitmaps_c[v]| − |bitmaps_c[v] ∩ X|` when `E_c` is
     every row; `matched` starts at `|E_all − X|`, or, with no condition at all, the clean
     rows of any involved index (each clean visible row has exactly one bit there). The rows
     of `(X − W) ∩ (⋃_c E_c ∪ E_all)` (every row of `X − W` when some `E` is every row) are
     read with one projected `multi_get` of the involved columns at `read_ts` (invisible ones
     are skipped), then each fetched row and each own image (inserts, updates, patches;
     deletes count nowhere) is evaluated: if it meets every filter, it counts toward `matched`
     when every selection holds, and toward counted column `c` when every failing selection
     is on `c`'s column. `rows_fetched` is the number of ids asked, `|R − W|`. The read counts
     one `IndexStats::index_scans` and its rechecks in `rechecked`.
   - **Errors** as spec "Errors", all `InvalidQuery`: an ordered index, an index of another
     table, a value its column's type does not admit, two selections on one index, two
     indexes on one column (checked over every involved index). **Deviation:** a request
     that names no index at all (no filter, selection or count) is also `InvalidQuery`: there
     is no bitmap to count from, and the spec leaves the case open. An empty value list is
     allowed and selects nothing. A dropped index is `NotCovered` (from `index_capture`).
   - **Tests** (`crates/rizzdb-txn/tests/facets.rs`, new; every test on the reference, LSM and
     column-primary storages). The oracle is independent of the bitmap path: it counts
     `Txn::scan` (the overlaid view, own writes included) with plain loops, per counted
     column under every filter and the selections on other columns. A 4-column table (`a`,
     `b` Text, `c`, `d`, each with a bitmap index, values from small domains plus one value
     no row holds) and an unindexed `e`.
     - `filtered_counts_equal_a_scan_oracle`: six seeds per storage per run
       (`for_each_seed`, **not proptest**, as in note 4), each a random history of 110
       commits (inserts, full updates, patches of an indexed column and of `e`, deletes,
       some GC and maintenance passes) checked in 8 rounds; per round a read-only snapshot
       pinned before 10 more commits, the current snapshot, and a read-write transaction
       with up to 11 own writes (inserts, updates and patches moving rows into and out of
       selections, deletes) each answer 12 random requests (0–2 filters, 0–4 selections on
       distinct columns, 1–3 values each, 0–4 counted columns; a request naming no index gets
       one counted column), compared with the oracle, and the `try_` form equals the forced
       one. Each seed must have more than 10 requests with rechecks, more than 50 with
       `matched > 0`, and more than 3 rounds with own writes. Checked by mutation: counting a
       column under its own selection, or skipping the recheck pass, fails it on all three
       storages.
     - `a_filter_on_a_counted_column_applies_to_its_counts` (review round 1, M2).
     - `rows_fetched_counts_only_committed_dirty_candidates`: clean indexes with own writes
       (an insert, an update into the filter, a delete) fetch 0; three committed dirty rows
       inside the filter and two outside fetch 3; with no condition all five are fetched.
     - `invalid_requests_are_refused`: the six refusals, and an empty value list selecting
       nothing.
7. **Item 6c.** In `crates/rizzdb-txn/src/facets.rs`: `BitmapScan { table, conds }`
   (exported), `Txn::bitmap_scan`, `try_bitmap_scan`, `bitmap_estimate`, `facet_candidates`,
   `facet_candidates_estimate`; `IndexStats::estimate_captures`; and in
   `crates/rizzdb-query/src/reader.rs` the `Reader` methods `bitmap_scan`, `try_bitmap_scan`,
   `bitmap_estimate`, `facet_counts_filtered`, `try_facet_counts_filtered`,
   `facet_candidates`, `facet_candidates_estimate` (defaults `Unsupported`, `None`, or the
   forced form for a `try_`), implemented for `Txn`. A scan's conditions are validated as a
   facet request's filters (so a scan with no condition is `InvalidQuery`); the counts and the
   candidates share the captured roots and sets (`Sets`, `facet_sets`).
   - **`bitmap_scan`:** `C = ⋂ conds`; the rows of `C − ⋃D − W` are exact, those of
     `(C ∩ ⋃D) − W` are rechecked with one projected `multi_get` of the condition columns,
     and the own images that meet every condition are merged in (`merge_batch`); the values
     come from a covering projection, else the row store (as `index_scan`). It counts one
     `index_scans` with its candidates, rechecks and false positives.
   - **`bitmap_estimate`:** the smallest condition's cardinality (the sum of its values'
     bitmap lengths) plus `|W|`; `None` if an index does not cover the snapshot now (the
     capture does not wait) or the scan is invalid.
   - **`facet_candidates`:** the committed rows of `(⋃_c E_c ∪ E_all) − W` read with one
     projected `multi_get` (a candidate not visible at `read_ts` is skipped), and **every**
     own image of the table (insert, update, patch) merged in, not only those in the union:
     the result is a superset either way, and the caller evaluates every condition on the
     fetched columns. When some `E` has no condition, the candidates are the union of one
     involved index's bitmaps (every visible row has a bit there).
   - **`facet_candidates_estimate`, deviation:** `min(rows, Σ over the E_c and E_all of their
     smallest condition's cardinality) + |W|` as specified, but `rows` is the smallest total
     of an involved index's bitmap lengths, not "the largest captured root's `rows`": a root's
     `rows` counts the rows that exist now, so for a snapshot pinned before deletes it was
     below the candidates (found by the bound test: 48 against 50 fetched). Every row
     visible at a covered snapshot has a bit in every index, so the bitmap total bounds the
     rows at any covered snapshot. Item 8b's planner rule, which needs the table's rows for
     its fraction, should take the same bound.
   - **`estimate_captures`** counts one per root an estimate captures (a request over three
     indexes counts three), not one per estimate call.
   - `Candidates::contains` is now `#[cfg(test)]` (only its tests use it).
   - **Tests** (`tests/facets.rs`, all three storages):
     `bitmap_scans_and_candidates_equal_a_scan_oracle` (four seeds per storage per run, six
     rounds, at a pinned snapshot, the current one and in a transaction with own writes):
     `bitmap_scan` and `try_bitmap_scan` of 1–3 random conditions equal the scan's rows that
     meet every condition, projected to random columns; `bitmap_estimate` is at least that
     count, and `estimate_captures` grows by the number of distinct indexes; the
     candidates of a random request are visible rows, each once in `RowId` order, with the
     scan's values, holding every row that can count (every filter holds, and every
     selection holds or the one that fails is on a counted column), and the candidates
     estimate is at least their number. `estimates_are_none_for_an_uncovered_index`: at a
     snapshot pinned before a drop the estimates are `None` and the `try_` reads
     `NotCovered`. Checked by mutation: a `bitmap_scan` that accepts every dirty candidate
     without its recheck fails on all three storages.
   - **Item 6b's test, a flaky coverage bound:** `filtered_counts_equal_a_scan_oracle`
     required more than 3 of 8 rounds with own writes, each round drawing 0–11; one seed
     (`13490364926667947289`, LSM) drew three, and the test failed with every count
     correct. Each round now makes 1–11 own writes (the current read-only snapshot is the
     case without any), and the bound is all 8 rounds; 80 nextest runs of the file found
     it, 60 more after the fix found nothing.
   - **Review of items 6a–6c.**
     - M1: `Txn::try_facet_candidates`, the no-wait form (`NotCovered` at once), beside the
       waiting `facet_candidates`, and `Reader::try_facet_candidates` (default: the forced
       form). **Item 8a's automatic `Fetch` path must call the `try_` form.**
     - M2, **chosen: documented, not restructured.** An estimate is a bound against the
       roots its own call captures; the read that follows captures its own roots, which can
       hold a row that took a selected value in between, so its candidates can exceed the
       estimate. The estimates are plan-time figures for the selectivity rule, never a hard
       cap or a buffer size (stated on `facet_candidates_estimate`). Letting a plan keep the
       captured roots and run on them (which would also save the second capture) is left to
       item 8a, where the plan type is shaped; noted there as an option, not done here.
     - L1: five more oracle tests, each on the three storages:
       `filtered_counts_over_an_index_built_online` (one of four indexes built while a
       writer thread commits; requests over all four at fresh snapshots while it still
       does); `a_commit_between_per_index_captures_keeps_counts_exact` (a new
       `TestHooks::facet_capture`, a `testing::FacetCaptureHook` that `facet_sets` runs after
       each root it captures, commits after the first index's capture of every request; at
       pinned and current snapshots and with own writes the counts equal the oracle, over
       more than 50 interleaved commits per seed); `a_request_covered_for_one_index_only_is_not_covered`
       (the hook drops the second index after the first is captured: both forms are
       `NotCovered`); `an_index_on_a_column_added_later_reads_the_default` (an index on a
       column added after rows were stored, some old rows patched, new rows inserted, own
       patches; five requests filtering, selecting and counting on it equal the oracle, and
       the default 7 is counted for the short rows); `filtered_counts_after_a_reopen_equal_the_oracle`
       (checkpoint, a WAL tail, reopen, then requests at the current snapshot and with own
       writes). The loaded writer before its settle is not reachable through reads (the open
       settles it before the index attaches), so that state is left to item 7's crash loop.
       The `check` helper now compares the `try_` form's counts and `matched` with the
       forced form's, not `rows_fetched`: with a commit between the two calls the second can
       recheck more rows.
     - L2: `facet_candidates` asserts in debug builds that every condition column is among
       the fetched columns (the caller evaluates the conditions) rather than adding columns
       to the batch the caller shaped, and counts one `index_scans` with its candidates.
     - L3: both estimates keep their `Option` and assert in debug builds that the request or
       scan is valid.
     - L4: `bitmap_scan` counts its committed candidates (`C − W`) in `index_scans`'
       candidates, not `|C|`.
8. **Item 7.**
   - **Model** (`tests/model/src/history.rs`): `HistoryConfig::facet_ratio` (default 0, no
     extra draw), and two ops generated from `Scan` steps: `Op::FacetCounts { table, filters,
     selections, counts }` and `Op::BitmapQuery { table, conds }` over a `FacetTable`, `Items`
     (`category`) or, with `lines_ratio`, `Lines` (`sku` and `day`; positions 0 and 1, so
     `lines` requests span two indexes). Values come from the generated domains plus one no
     row holds; 0–2 filters, a selection on each position with probability 1/2, some counted
     positions (none in some requests, which then check `matched`), at least one index
     involved. The model answers from its own visible rows (`ModelTxn::scan`, own writes
     included) with `facet_counts_of`, a plain-loop disjunctive count, and filters them for
     `BitmapQuery`; results are `OpResult::FacetCounts { matched, columns }` and
     `OpResult::Rows`. `HistoryTarget` gains `create_lines_indexes`,
     `facet_counts_filtered` and `bitmap_query` (defaults panic); `execute` creates the
     `lines` indexes, after the `items` one, when the history uses them. The model records
     each index's DDL as `create_items_index` does.
   - **Engine target** (`crates/rizzdb-txn/tests/common/mod.rs`): the lines index ids are
     kept (`lines_indexes`); a facet op runs `Txn::facet_counts_filtered` or
     `Txn::bitmap_scan` (every slot of the snapshot's definition) when every involved index
     covers the snapshot (waiting for maintenance, as the index lookup does), else it is
     answered from the scan with the model's function, as `Facets` falls back to
     `facets_by_scan` (`facet_fallbacks`; snapshots below a rebuilt index's coverage).
   - **Differential** `facet_histories_match_the_model_on_every_storage`
     (`crates/rizzdb-txn/tests/differential.rs`): 150 histories per storage (reference, LSM,
     column-primary) with `lines_ratio` 0.4, `facet_ratio` 0.4, `index_ratio` 0.05 (index
     rebuilds), GC, and `items` DDL in a third; every result equals the model's. It must see
     each of five kinds at least 20 times (lines counts over one index and over two, counts
     with selections, `matched`-only requests with rows, bitmap scans with rows) and at least
     ten engine answers per scan fallback. A local run: 881 counts with selections, 95 lines
     requests over two indexes, 74 over one, 70 `matched`-only, 296 bitmap scans with rows;
     2 194 engine answers, 53 fallbacks. Checked by mutation: counting a column under its own
     selection fails it.
   - **Crash loop** (`crates/rizzdb-bench/src/crash.rs`): after every recovery,
     `check_filtered_counts` runs `facet_counts_filtered` over the `items` category index
     and over `side_v`, each with a random filter and a random selection on that index (1–3
     values each, one of them a value no row holds, drawn from a generator seeded by the
     recovered timestamp, so the driver's own draws and the pinned seeds are unchanged), and
     compares `matched` and the counts with counting the row store's scan. Each check is a
     request over **one index** (its filter, selection and count on the same index); requests
     over several indexes are covered by the model differential.
   - **Review of items 7–8b (L6):** `RebuildIndex` also rebuilds `lines(sku)` in the engine
     target, and the differential requires at least 12 `lines` requests over both indexes
     answered while exactly one of them had a non-empty dirty set (one index rechecks, the
     other does not; 50–59 in three local runs), at least one `lines(sku)` rebuild, and at
     least 140 `lines` reads answered by the engine after one (584–616). The rebuilds raise
     the scan fallbacks to about 120 a run, still below a tenth of the engine answers.
   - **Campaign (exit 6, local, `release-checked`):** seeds 1000–1199 of `rizzdb-experiment
     crash --rows 300 --iterations 2` per storage, `--async-percent 0` and `50`: 1 200 runs, all pass (each recovery checks both indexes' filtered counts).
9. **Item 8a** (`crates/rizzdb-query/src/plan.rs`, `exec.rs`).
   - **`Scan::Bitmap { conds, estimate }`** replaces `Scan::Index`: per condition its index
     and values (OR), and the candidates' bound when the planner asked for one (item 8b;
     `None` here). `Scan::bitmap_scan(table)` builds the engine's `BitmapScan`; the executor
     calls `Reader::bitmap_scan` on a forced plan and `try_bitmap_scan` otherwise, and the
     automatic plan falls back to the row plan on `NotCovered` as before (`execute_traced`).
   - **Conditions:** each top-level conjunct that is an equality, or an `OR` tree of
     equalities on one column, with non-NULL literals its column's type admits, on a column
     with a bitmap index (the lowest-id one; never `Float64`). All of them form one scan
     (their intersection). A forced `Index` plan takes the bitmap scan if there is a
     condition, else the ordered-index rule, else `AccessPathUnavailable`; the automatic
     choice is today's order (primary key, then on column-primary tables the key range,
     then the ordered-index rule, then the bitmap scan, then a covering projection, the
     table-columns scan, the row path) until item 8b's selectivity rule.
   - **Residual:** a conjunct is dropped when its condition is one the scan holds (same
     column and values) and the column's type is `Int64`, `Text`, `Bool`, `Decimal`, `Date`
     or `Timestamp`, tested as `DataType::is_key_type` (the key types, whose `Value` equality
     keys rely on as SQL equality; naming the three newer variants in the planner would break
     ADR-0026's one dispatch point, which `check-disallowed.sh` enforces); every other
     conjunct stays (ranges, `OR`s across columns, `NOT`, other columns, `Float64`).
   - **`explain`:** `BitmapScan {index} in (v, …) ∧ {index} in (…)`, plus ` est=N` when the
     plan carries an estimate.
   - **Tests:** `crates/rizzdb-query/tests/bitmap_planner.rs` (new):
     `bitmap_plans_equal_the_row_path` on the three storages (four seeds per storage, a table
     with bitmap indexes on `Int64`, `Text`, `Date` and `Decimal` columns, an unindexed
     `Int64` and a nullable `Float64`; random histories with patches and deletes, GC; at a
     pinned snapshot, the current one and with own writes, 1–3 random conjuncts mixing
     equalities, `OR`s of equalities, ranges, `OR`s across columns, `NOT` and `Float64`
     predicates, as rows, a projection or a `GROUP BY`): the automatic plan, the forced
     `Index` plan and the forced table-columns plan equal the forced row path, and each
     seed must produce more than 50 bitmap plans. `bitmap_conditions_and_the_residual_in_explain`:
     goldens for two intersected conditions, the residual of the conjuncts a scan cannot
     answer, `Date` and `Decimal` conditions answered exactly, the primary-key point's
     priority, and no bitmap condition making a forced `Index` path unavailable. Checked by
     mutation: a condition that keeps only its first value fails both. The existing goldens
     in `tests/query.rs` read `BitmapScan items_category in ('books')`.
   - **Q1–Q3 golden:** `analytics_plans_are_unchanged` (`crates/rizzdb-bench/tests/eshop.rs`)
     with the plans recorded on the planner before this item; the queries are now
     `eshop::analytics_query_defs`, which `analytics_queries` runs.
10. **Item 8b** (`crates/rizzdb-query/src/plan.rs`; `crates/rizzdb-txn/src/facets.rs`).
    - **The rule:** after the primary-key point, a column-primary table's key range and the
      ordered-index rule (each answers before any bitmap root is captured), the planner
      takes `A`, the path the rules choose without the bitmap index (a covering projection,
      the table-columns scan, the row path's range or full scan), and `select_bitmap`
      estimates each bitmap condition on its own (`Reader::bitmap_estimate`, no wait). The
      covered conditions form the scan; it is chosen if their smallest candidates bound is
      at most `fraction(A) × rows`, with `BITMAP_MAX_FRACTION_COLUMN = 0.1` for a projection
      or the table-columns scan and `BITMAP_MAX_FRACTION_ROW = 0.3` for the row path
      (exported from `rizzdb_query`; the defaults, unchanged until item 9's note, decision
      log row 20). Otherwise the plan is `A`. A forced `Index` plan takes the bitmap scan
      without estimating. The automatic bitmap plan runs `try_bitmap_scan`, and a
      `NotCovered` there falls back to the row plan as before.
    - **The table's rows** (the coordinator's instruction for 8b): the smallest total of a
      captured index's bitmap lengths plus the write set's rows, the bound of item 6c's
      candidates estimate, not "the largest captured root's rows". Each condition's estimate
      carries its own root's bound; the rule takes the smallest. **Deviation (API):**
      `Txn::bitmap_estimate` and `Txn::facet_candidates_estimate` (and the `Reader` methods)
      return `Option<Estimate { candidates, rows }>` instead of `Option<u64>`, so the rule
      (and item 9's `Fetch` rule) gets both figures from one capture.
    - **Known limits** as specified, each a test: a condition whose index does not cover the
      snapshot now is left out of the scan and its conjunct stays residual (with no covered
      condition the plan is `A`); a row table's key range is `A` (rejected: the range plan
      with the bitmap conjunct residual; accepted: the range conjunct residual); the bound
      is the smallest condition's cardinality, so two disjoint 15 % conditions keep a
      column-primary table's scan; the ordered-index rule keeps precedence.
    - **M2 (review of items 6a–6c), decided: documented, not kept in the plan.** The plan
      records the estimate (`Scan::Bitmap::estimate`, shown by `explain`) but not the
      captured roots; `run` captures again through `try_bitmap_scan`. `Plan` stays a plain
      value (`Clone`, `PartialEq`, no engine state), and the estimate only chooses the path:
      a row changed between the plan's capture and the run's is answered exactly by the
      run's own roots, and only the choice can be stale, which costs time, not correctness.
      The plan-time cost is one extra capture per condition, lock-free.
    - **Tests** (`crates/rizzdb-query/tests/bitmap_planner.rs`; an LSM engine with three
      tables of the same 1 000 rows, row, row with a covering projection and column-primary,
      clean bitmap indexes on `a` and `b`, so the rows bound is 1 000):
      `the_selectivity_rule_chooses_by_fraction_and_alternative` (95 and 105 candidates
      around 0.1 × 1 000 against the table-columns scan and the projection; 290 and 310
      around 0.3 × 1 000 against the row path; an `OR` condition of 200 accepted on the row
      table and rejected on the column-primary one; a forced plan whatever the estimate);
      `key_and_ordered_plans_capture_no_bitmap_root` (a primary-key point, an ordered-index
      plan and a column-primary key range leave `IndexStats::estimate_captures` unchanged;
      a two-condition bitmap plan captures one root per condition per planning);
      `the_selectivity_rules_known_limits` (the four limits above, the uncovered case by
      an index dropped after a pinned snapshot). Each plan's result equals the forced row
      path's. Checked by mutation: using the row fraction against a projection fails the
      rule tests.
    - **Existing tests that encoded the old rule** (the index whenever it had an equality):
      `selection_rules_and_explain` (`tests/query.rs`): on its 6-row table `'books'` holds
      3 rows, above a projection's fraction, so the automatic plan is the projection; the
      exact-answer golden now uses the forced path (`BitmapScan items_category in ('books')
      (forced)`). `forced_paths_fail_instead_of_falling_back`: after the catch-up the
      automatic path is the projection (4 of 7 rows). `bitmap_conditions_and_the_residual_in_explain`
      (item 8a) runs on an empty table, so its automatic goldens now show `est=0`.
      `queries_match_the_reference_on_every_path` (`tests/differential.rs`): its coverage
      bound on automatic fallbacks was 340 and is now 12. The rule estimates without
      waiting and takes the bitmap scan only while its indexes cover the snapshot, so a
      run-time `NotCovered` has become rare (49 and 61 fallbacks in two local runs); every
      other bound holds (for example 4 866 automatic index plans against a bound of 3 200).
    - **The rows bound is an upper bound too** (review of items 7–8b, L7): a dirty row may hold
      bits for several values, and committed rows the snapshot does not see still hold bits,
      so `rows` can exceed the snapshot's rows. A large `rows` raises `fraction × rows`, which
      leans the rule toward the bitmap scan when D is large; it never makes the result wrong.
    - **Review of items 7–8b.**
      - M1: the run-time `NotCovered` of an automatic bitmap plan is tested again. The
        facet-capture hook now runs before and after each capture (`FacetCapture::Before`,
        `After`). `an_automatic_bitmap_plan_falls_back_on_not_covered_at_run`
        (`tests/bitmap_planner.rs`) plans a bitmap scan of two conditions whose residual
        keeps only `e <> 7`, rebuilds the index just before the run's capture, and checks
        `Trace::fallback`, the fallback's path (the row path; the table-columns scan on the
        column-primary table) and the result against the forced row path, which applies the
        two dropped conjuncts. In `queries_match_the_reference_on_every_path` a hook armed
        around the automatic run only rebuilds the index before every third capture, and
        fallbacks are counted by the plan's first path: bitmap plans' fallbacks have their own
        bound, 95 (382 in a local run); the other plans' fallbacks keep a bound of 12 (44, 49
        and 61 in three runs, all projection fallbacks). **Why 340 → 12:** before the rule an
        automatic index plan was chosen whatever the index's coverage and fell back when the
        run found it not covered; the rule now estimates without waiting and picks a bitmap
        scan only while its index covers the snapshot, so without the hook almost no bitmap
        plan meets `NotCovered`, and the old count's bitmap share disappeared.
      - M2: `bitmap_plans_equal_the_row_path` counts automatic and forced bitmap plans apart,
        at least 13 and 29 per history (the smallest of 96 local histories: 53 automatic on
        column-primary tables, 117 forced); the indexed columns now draw from 12 values, so a
        value holds about 8 % of the rows and automatic plans occur against the column
        fraction too.
      - L3: `forced_paths_fail_instead_of_falling_back` checks again that after the catch-up
        an automatic plan is a bitmap scan without a fallback, with 20 more rows so that
        'café' (1 of 27) is within both fractions.
      - L4: the 8a `explain` goldens use forced plans (`(forced)`, no estimate), so they do
        not depend on the rule's `≤` on an empty table.
      - L5: the normative text of "Bitmap scan" and "The selectivity rule" states the
        smallest-bitmap-total rows bound and the per-condition estimates.
11. **Item 9** (`crates/rizzdb-query/src/facets.rs`, new; `plan.rs`; `crates/rizzdb-txn/src/facets.rs`;
    `crates/rizzdb-bench/src/experiments.rs`).
    - **`rizzdb_query::facets`**, `explain_facets`, `FacetQuery` (with builder methods `table`,
      `filter`, `select`, `count`, `force`) and `FacetPath`, as specified. The filter is bound
      as a query's; each top-level conjunct that is an equality or an `OR` of equalities on a
      column with a bitmap index (the planner's `equality_condition` and lowest-id index) and
      a key type (`is_key_type`, whose `Value` equality is SQL equality) becomes a request
      filter, every other conjunct the residual. Selections and counts name columns; a
      selection value its column's type does not admit, and two selections on one column, are
      `InvalidQuery` on every path. The automatic choice: `Scan` when a selected or counted
      column has no bitmap index (or the request names no index at all), `Bitmap` without a
      residual, else `Fetch` when `facet_candidates_estimate` is within the fraction of the
      path `Scan` uses (`BITMAP_MAX_FRACTION_COLUMN` on a column-primary table, whose `Scan`
      is the table-columns stream; `BITMAP_MAX_FRACTION_ROW` otherwise, whose `Scan` is the
      row stream, a covering projection included), else `Scan`. A run-time `NotCovered` of
      the automatic `Bitmap` (`try_facet_counts_filtered`) or `Fetch`
      (`try_facet_candidates`) falls back to `Scan`, and the returned path is `Scan`. A
      forced `Bitmap` or `Fetch` with a selected or counted column without a bitmap index,
      and a forced `Bitmap` with a residual, are `InvalidQuery`. `Fetch` and `Scan` evaluate
      the whole filter (`kernels::select`, so `facet_candidates`' rows need no recheck), then
      each selection by `Value` equality, and count per column with the disjunctive rule.
      **Choice:** `FacetCounts::rows_fetched` is the engine's `|R − W|` on `Bitmap`, and the
      rows the path read and evaluated on `Fetch` (the candidates) and `Scan` (every visible
      row). **Choice:** `Scan` streams `Reader::rows` or `Reader::table_columns` as the spec
      says, never a projection. `explain_facets` returns a `String`: `Facets <path> <table>
      counts=[…]` with `est=N` when the automatic choice estimated and `(forced)`, then
      `Conditions` (the request filters, on `Bitmap` and `Fetch`), `Selections` and `Filter`
      (the residual on `Fetch`, the whole filter on `Scan`). `plan.rs`'s expression printer
      is now `expr_text(def, e)`, shared with it.
    - **Deviation (`facet_candidates_estimate`, item 6c):** the sum runs over the distinct
      `E`s: an `E_c` whose column has no selection has `E_all`'s conditions, so it adds no
      term. The bound stays an upper bound of `⋃_c E_c ∪ E_all`. Without it a request with
      one counted column and no selection, the sweep's `counts+residual`, estimates twice its
      candidates, and on the column-primary table the 0.1 % point (1 010 candidates, 2 020
      estimated) would cross the column fraction below and take the `Scan`, 53 × slower on
      the gateway.
    - **Tests** (`crates/rizzdb-query/tests/facet_paths.rs`, new):
      `facet_paths_equal_the_oracle` on the reference, LSM and column-primary storages (four
      histories each: random filters with bitmap-answerable and residual conjuncts, 0–3
      selections, counts, rarely on the unindexed column; at a pinned snapshot, the current
      one and with own inserts, updates, patches and deletes): the automatic choice and each
      forced path equal an oracle that counts the forced row path's filtered rows in the test
      (no code shared with `facets`; review of items 9–10, L1: the oracle scans the snapshot
      with `Txn::scan` and evaluates the filter with its own three-valued evaluator, and the
      table gains the nullable unindexed `g`, selected and counted with its NULLs, and `h`,
      filtered with comparisons, `NOT` and `IS NULL`; a bitmap index on a nullable column is
      refused by the schema, `InvalidSchema`, checked there), and each automatic path occurs at least five times a
      history (`Fetch` not required on column-primary tables, whose fraction admits no
      candidates on tables of 40 rows); `a_filter_on_a_counted_column_is_never_excluded` (exit
      2's case on the three paths, with a selection on the same column for contrast);
      `unindexed_columns_and_request_errors`;
      `a_column_primary_table_takes_the_automatic_fetch` (review of items 9–10, L2: 5 000
      rows, residual queries of 10 estimated candidates take `Fetch`, 20 a run, bound 15;
      with own writes or three values, `Scan`, bound 40);
      `not_covered_on_an_automatic_bitmap_path_falls_back_to_scan` (the facet-capture hook
      rebuilds the index before the capture; `Bitmap` and `Fetch` fall back with equal
      counts); `explain_facets_names_the_path` (goldens of the three paths, the estimate of
      distinct `E`s included).
    - **`facet-sel`, post shape.** The lookup runs `bitmap` (forced `Index`), `scan` (forced,
      the table's alternative) and `auto` through the planner. **Deviation:** the counts
      sweeps run through `rizzdb_query::facets` (the counts of `f` under the condition): `bitmap`
      (forced `Bitmap`), `scan` (forced `Scan`) and `auto`; with the residual `r = 0`, `fetch`
      (forced `Fetch`), `scan` and `auto`. The pre runs measured both counts sweeps as the
      group-by query on the planner's forced paths (the pre code has no facet call), so pre
      and post counts lines are different queries; only the lookup lines compare directly.
      Each line adds the automatic choice's path, its estimate's cost per call (the mean of
      1 000 `bitmap_estimate` or `facet_candidates_estimate` calls; none on `counts`, whose
      `Bitmap` path does not estimate) and `auto/fastest`, the gate's ratio, marked `ABOVE
      1.25x` beyond it; each crossover line lists the points above 1.25 ×. **Timing
      (deviation from item 0b's order):** a first version timed `auto` after the scan's
      passes, so at the row table's 3 % point its one warm-up pass did not refill the cache
      (468 misses a pass, 1.38 × the forced bitmap path on the same plan). Now the untimed
      checks run the scan first; then `auto` alternates pass by pass with the forced path it
      takes (its partner), after a warm-up pass each, so neither gains from running second.
      When `auto` takes the index path, the scan's warm-up and passes come after, back to
      back, so the scan does not evict the blocks the index path reads; when it takes the
      scan, the index path's passes come first. **The method changed after a run showed
      1.255 × on the same plan** (review of items 9–10, M3): `83a3cc6` paired `auto` with the
      index path whatever it took, and after the refinement below the column-primary
      lookup's `auto` at 1 % (the table-columns scan) was timed between bitmap passes, which
      miss every block, against the forced scan's passes back to back: 1.255 × on one plan.
      **Why the new method is conservative for the gate:** `auto` and its partner run the
      same plan alternately, so a difference between them is the passes' spread, not an
      order or cache effect in either's favour; the gate's other operand, the faster forced
      path, is the minimum of the partner and the other forced path, so `auto/fastest` is at
      least `auto/partner` and is never lowered by the pairing. Each line also reports
      `partner/other`, the forced path `auto` took over the other forced path, so a point
      above 1.25 × can be read as a wrong choice (`partner/other` above 1) or as spread
      (`partner/other` at most 1, `auto/partner` above 1). Test `facet_sel_completes_at_small_scale` checks the three
      paths, the reported path and the estimates. **Run time:** 538 s locally for the
      suite's command (273–321 s before), so the suite's `facet-sel` takes ≈ 9 min.
    - **The fractions (decision 15, decision log row 20), set before `p24-post-1`:
      `BITMAP_MAX_FRACTION_ROW = 0.7` (default 0.3) and `BITMAP_MAX_FRACTION_COLUMN = 0.002`
      (default 0.1), keyed by where the bitmap path fetches its rows (refinement below:
      the row fraction against the row path and a covering projection, the column fraction
      against the table-columns scan).** Data: the gateway pre runs `p24-pre-1..3`
      (`docs/experiments/raw/p24-pre-*/facet-sel.txt`), medians of the three runs' p50s. The
      condition's estimate is its bitmap's cardinality over the rows bound of 1 000 000
      (clean indexes, no own writes): 0.101, 0.993, 2.997, 6.988, 15.035, 25.003 and 50.019 %
      of the rows at the seven points (the same rows in every table and run). Lookup, ms,
      bitmap / scan, and the automatic choice under the new fractions:

      | Point (estimate) | Row table | auto | Column-primary | auto |
      | --- | --- | --- | --- | --- |
      | 0.1 % (0.101 %) | 1.14 / 788 | bitmap, 1.00 × | 1.18 / 63.2 | bitmap, 1.00 × |
      | 1 % (0.993 %) | 16.2 / 841 | bitmap, 1.00 × | 322 / 131 | scan, 1.00 × |
      | 3 % (2.997 %) | 40.5 / 830 | bitmap, 1.00 × | 406 / 146 | scan, 1.00 × |
      | 7 % (6.988 %) | 265 / 808 | bitmap, 1.00 × | 465 / 149 | scan, 1.00 × |
      | 15 % (15.035 %) | 344 / 821 | bitmap, 1.00 × | 569 / 156 | scan, 1.00 × |
      | 25 % (25.003 %) | 419 / 820 | bitmap, 1.00 × | 703 / 166 | scan, 1.00 × |
      | 50 % (50.019 %) | 568 / 836 | bitmap, 1.00 × | 1 030 / 183 | scan, 1.00 × |

      "1.00 ×" is the automatic choice's predicted p50 over the faster forced path's: the
      rule takes the faster path at every point, so the prediction is the forced figure plus
      the estimate (below), within the 1.25 × gate at every point on both gated tables. The
      `counts+residual` sweep's forced figures (pre: the group-by on the forced bitmap path
      and on the scan) have the same crossovers (row: bitmap faster through 50 %, 0.66 × at
      50 %; column: bitmap 1.18 against 62.9 ms at 0.1 %, 2.4–5.4 × slower from 1 %), and
      the `Fetch` rule's estimate equals the lookup's (one counted column, no selection;
      deviation above), so the same choices follow. The `counts` sweep's `Bitmap` path does
      not depend on a fraction (chosen whenever it applies). Calculation of the bounds:
      - **Column-primary.** The automatic choice must take the bitmap path at 0.101 %
        (1.18 against 63.2 ms; the scan would be 54 × the fastest) and the scan from 0.993 %
        (the bitmap path is 2.45 × at 1 %), so the fraction lies in `[0.00101, 0.00993)`.
        Where in it: the bitmap path's cost jumps where its fetches stop fitting the block
        cache (item 0b's review). `sel_col` has 5 445 row-tree blocks of about 184 rows, and
        the cache holds about 2 160 of its blocks (the gateway's `cache after table=column`
        line: 2 160 blocks held); at a share `s` the candidates touch about `5 445 × (1 −
        (1 − s)^184)` blocks, 915 at 0.1 %, 1 672 at 0.2 % and 2 160 at 0.27 %, so the
        crossover lies near 0.27 %. 0.002 sits below it, with the 0.1 % point at half the
        fraction: an estimate twice the candidates (own writes, a dirty set) still takes the
        cached bitmap path there. Near the cache limit any fraction errs on one side: between
        0.2 and 0.27 % the automatic choice takes the scan where the cached bitmap path would
        be faster (no sweep point lies there), and above 0.27 % a larger fraction would take a
        bitmap path that misses every block (2.5–5.6 × slower). The fraction is specific to
        a table larger than the block cache's share for it, which is the e-shop's case
        (decision log row 20); at 100 000 rows (all cached) the crossover lies between 25 and
        50 % (item 0b).
      - **Row table.** The bitmap path is faster at every point through 50 % (0.68 × the
        scan there, against the cost model's 40–60 % crossover), so a fraction above
        0.50019 keeps every point within the gate, and the anticipated miss at 50 % (the
        default 0.3 takes the scan there: 836 against 568 ms, 1.47 ×) does not occur; the
        gate is unchanged. Above 50 % the data are extrapolated: the bitmap path grows by
        about 6 ms a percent between 25 and 50 % (419 → 568 ms), which reaches the scan's
        ≈ 830 ms near 95 %. With a fraction `F` below the crossover the worst point is just
        above `F`, where the automatic choice takes the scan: 0.7 gives a bitmap path of
        ≈ 688 ms there, 836 / 688 = 1.22 × (within 1.25 ×); 0.6 would give 1.33 ×. Not 1.0:
        the row path's alternative can be a primary-key range of fewer rows than the
        table's, against which the rule still compares the table's rows (known limit), and
        the data beyond 50 % are not measured.
      - **The projection on a row table** (reported, not gated). With the column fraction
        (the spec's "Cost model of the crossover" and this note's first version, `83a3cc6`)
        its lookup took the projection scan from 1 %, where the gateway's bitmap path, which
        fetches from the projection without misses, is faster through 50 %: the automatic
        choice was 12.3, 6.0, 3.7, 2.6, 2.2 and 1.7 × the bitmap path at 1–50 % (pre
        medians; locally 4.1, 3.2, 1.9, 1.5 and 1.5 × at 1–25 %), a regression against pre,
        whose planner took the index first. **Refinement of decision 15 (coordinator, review
        of items 9–10): the fraction is per storage by the bitmap path's fetch source.**
        `Txn::bitmap_scan` fetches from a projection covering the snapshot and the needed
        columns when there is one, else from the table's store. So against a covering
        projection (`Scan::Column`, a projection with every needed column, on a row table or
        a column-primary one) the rule takes `BITMAP_MAX_FRACTION_ROW`, against the
        table-columns scan (a column-primary table's store, no covering projection)
        `BITMAP_MAX_FRACTION_COLUMN`, and against the row path `BITMAP_MAX_FRACTION_ROW`.
        **Review of items 9–10 (M1):** the plan's projection comes from the catalog
        (`column_scan` checks no coverage), while the bitmap scan fetches from a projection
        only if it covers the snapshot at run time, so a lagging or partial projection, or an
        old snapshot it does not cover, would have taken the row fraction and fetched from the
        column store (≈ 7 × slower at 50 %). The rule now asks the executor's question:
        `Reader::projection_covers` (`Txn::projection_covers`, now public, no wait; default
        `false`), and on a column-primary table the column fraction applies unless a
        projection holding the plan's needed columns covers the snapshot now (on a row table
        an uncovered projection's fetches fall back to the row store, whose fraction is the
        row one anyway). The check runs only when a bitmap condition was estimated. Test
        `a_projection_that_does_not_cover_now_takes_the_column_fraction`: while `tcp`'s
        projection is rebuilt, 695 candidates take the projection plan and 2 the bitmap scan;
        covered again, 695 take the bitmap scan.
        The facet `Fetch` rule is already keyed so: `facet_candidates` reads the table's
        store, and its fraction is the column one on a column-primary table and the row one
        otherwise. Calculation from the pre medians (lookup, bitmap / projection scan, ms):
        0.078 / 7.04, 0.802 / 9.89, 1.94 / 11.6, 4.21 / 15.8, 8.98 / 23.0, 14.4 / 31.3 and
        27.4 / 47.8 at 0.1–50 %, ratios 0.011–0.573: the bitmap path is faster at every point,
        so any fraction above 0.50019 takes the faster path at every point (1.00 ×), and 0.7,
        the row value, does. **No third constant:** between 25 and 50 % the bitmap path
        grows by 0.52 ms a percent and the projection scan by 0.66, so by extrapolation they
        do not cross below 100 % (≈ 53 against ≈ 81 ms there); a third constant could only
        raise the fraction above 0.7, which no sweep point needs, and just above 0.7 the
        extrapolated scan would be ≈ 61 against ≈ 38 ms (1.6 ×; not measured, not a sweep
        point; recorded for the post sweep's reading). The `counts+residual` `Fetch` rule on
        this table uses the row fraction (its `Scan` is the row stream) and takes `Fetch` at
        every point. Test: `the_selectivity_rule_chooses_by_fraction_and_alternative` checks
        695 candidates (bitmap) and 705 (projection scan) against `tp`'s covering projection,
        the same on a new rule table `tcp` (column-primary with a projection of `id, a, b`),
        and on `tcp` a query reading `e`, which the projection lacks, against the column
        fraction (2 candidates bitmap, 3 the table-columns scan).
      - **What the automatic choice pays for its estimate.** Locally (the run below) one
        `bitmap_estimate` of one condition costs 0.6–2.0 µs and one
        `facet_candidates_estimate` 0.86–1.6 µs at every point (O(conditions × values), no row
        read; one root capture per condition, counted by `IndexStats::estimate_captures`).
        Against the fastest path at each point that is at most 0.1 % (0.1 %: 1–2 µs against
        ≈ 1.2 ms on the gateway; from 1 % the fastest path takes ≥ 16 ms); the `counts`
        sweep's `Bitmap` choice estimates nothing. The gateway pre code has no estimate, so
        this is the local figure.
    - **Local runs after the refinement** (the same command, 474–509 s): in the last run every
      point of all three tables is within 1.25 ×: row table lookup 0.98–1.18 ×, counts
      0.62–1.04 ×, counts with the residual 0.95–1.00 × (`Index`, `Bitmap`, `Fetch` at every
      point); row table with a projection lookup 0.95–1.01 × (`Index` at every point, the
      projection scan never), counts 0.96–1.04 ×, counts with the residual 0.95–1.10 ×
      (`Fetch`); column-primary lookup 0.95 × at 0.1 % (`Index`) and 0.94–1.11 × from 1 %
      (`TableColumns`), counts 0.99–1.11 ×, counts with the residual 0.98 × at 0.1 % (`Fetch`)
      and 0.99–1.10 × from 1 % (`Scan`). The run before it (with the partner timing too) had
      one point above, the projection table's `counts+residual` at 3 %: 1.344 ×, `auto` and
      the forced `Fetch` on the same plan with no misses either (min 56.9 against 55.7 ms,
      p50 77.2 against 57.5 ms), the spread of five passes; the next run put it at 0.945 ×.
      The forced crossovers are unchanged.
    - **Local run before the refinement** (`facet-sel --rows 1000000 --iterations 5`, release,
      538 s), `auto/fastest` at the seven points: row table, lookup 0.93–1.06 ×, counts 0.97–1.04 ×, counts with the
      residual 0.95–1.02 × (automatic `Index`, `Bitmap`, `Fetch` at every point); column-primary
      table, lookup 0.90 × at 0.1 % (`Index`) and 0.75–1.12 × from 1 % (`TableColumns`),
      counts 0.96–1.06 × (`Bitmap`), counts with the residual 1.00 × at 0.1 % (`Fetch`) and
      0.71–1.11 × from 1 % (`Scan`). Every point of both gated tables is within 1.25 ×; the
      projection table's lookup is above it at 1–25 % (4.1, 3.2, 1.9, 1.5 and 1.5 ×), as
      calculated. The forced crossovers match the pre runs': the column-primary lookup and
      `Fetch` between 0.1 and 1 %, every row-table path faster than the scan through 50 %,
      and the `Bitmap` counts faster than the scan at every point on every table (0.7–4.2 ms
      against 0.16–1.4 s).
    - **Existing tests that encoded the defaults:** the rule tables
      (`tests/bitmap_planner.rs`) gain values of 2 and 1 rows in 1 000 (`a = 6`, `a = 7`) for
      the column fraction; `the_selectivity_rule_chooses_by_fraction_and_alternative` checks 2
      candidates (bitmap) and 3 (scan) against the projection and the table-columns scan, 695
      (bitmap) and 705 (row scan) against the row path; the known limits' range case uses 705
      candidates; the dropped-index case and the run-time fallback test use `a = 6`.
      `bitmap_plans_equal_the_row_path` requires at least 31 automatic bitmap plans a history
      on row tables (126–189 in 48 local histories per storage, every one the forced plan's)
      and none on column-primary tables (0–8). `decimal_literals_beyond_the_column_precision`
      checks the `Decimal` index plan forced (1 row of 40 on the column-primary table is
      above its fraction). `forced_paths_fail_instead_of_falling_back` inserts 500 rows instead
      of 20, so 'café' (1 of 507) is within the column fraction. The query differential's
      bound on automatic index plans was 880 (3 544 and 3 554 in two local runs, 4 866
      before); its bitmap fallbacks were 220–232 against a bound of 95. After the refinement
      (review of items 9–10, L2) the automatic index plans are 9 947–10 069 in three runs,
      bound 6 000 (0.6 ×), and the bitmap fallbacks 2 494–2 575 (bound 95 kept). With the refinement
      (fetch source): `selection_rules_and_explain`'s automatic golden is the bitmap scan
      again (`BitmapScan items_category in ('books') est=3`, 3 of 6 rows against the covering
      projection's 0.7), and `forced_paths_fail_instead_of_falling_back` expects the
      caught-up automatic plan on the index path (4 of 7 rows).
12. **Item 10** (`crates/rizzdb-bench/src/eshop.rs`, `tests/eshop.rs`).
    - **The facet operation** draws its query with the unchanged `draw_facet`, so pre and
      post do the same work, and answers it with `eshop::facet_of`, now one
      `rizzdb_query::facets` call: filters `category = c` (and `brand = b`), selections on
      color, price band and size when drawn, counts of color, size, material and price band
      (the bitmap indexes `f_category`, `f_brand`, `f_color`, `f_price_band`, `f_size`,
      `f_material`, chosen as the lowest-id bitmap index of each column). It asserts
      `FacetPath::Bitmap` and maps the counts to the same `FacetResult`; `rows_fetched` is
      the engine's `|R − W|`, the line `facet rows fetched/op`. The emulation is kept as
      `eshop::facet_emulated` (unchanged) for the post-equals-emulation test, and
      `EMULATIONS` has no `facet` entry. **`facet_global`** is one `facet_counts_filtered`
      with no filter or selection, counting `f_color`. Because the facet asserts
      `FacetPath::Bitmap`, a run-time `NotCovered` fallback to `Scan` aborts the bench (review
      of items 9–10, L4), as history's path assertion already does (Phase 23): a run whose
      facet indexes stop covering is not measured as one.
    - **Tests** (`tests/eshop.rs`): `facet_emulation_equals_a_scan_oracle` now checks, for
      the 312 drawn and all-selection queries after a run whose price changes dirtied the
      price-band index, that the emulation and the engine call both equal the scan oracle,
      that `EMULATIONS` has no facet entry, and that the engine call's `rows_fetched` is at
      most the facet indexes' dirty rows; `facet_emulation_matches_hand_computed_counts`
      checks the engine call against the emulation on its six hand-set products. `check_stock`
      passes (`eshop_runs_every_operation_and_loses_no_stock_update`).
    - **Local runs** (developer VM, release, the suite's defaults of 200 000 products but 30
      s measured; pre built from `d7a1ced`, the pre runs' commit, in a temporary worktree, and
      run back to back with post on the same VM):

      | Line | Pre | Post | Post / pre |
      | --- | --- | --- | --- |
      | paced 180 ops/s: facet rows fetched/op (mean) | 7 594.9 | 1.3 | 0.0002 × |
      | paced: facet service p50 / p99 | 6.67 / 117.3 ms | 1.23 / 7.48 ms | 0.18 × / 0.064 × |
      | paced: facet_global p50 | 50.4 µs | 48.4 µs | 0.96 × |
      | paced: checkout, cart, price_stock p50 | 0.868, 0.636, 0.613 ms | 0.835, 0.581, 0.616 ms | 0.96, 0.91, 1.00 × |
      | paced: history p50 | 0.415 ms | 0.288 ms | 0.69 × |
      | closed loop: ops/s | 425 | 4 275 | 10.1 × |
      | closed loop: facet rows fetched/op (mean) | 7 780.4 | 23.2 | 0.003 × |
      | closed loop: facet p99 | 266 ms | 14.1 ms | 0.053 × |

      Exit 4's deterministic line (≤ 0.05 × pre) holds in both runs; the paced facet p50 and
      p99 are within 0.3 ×, facet_global within 1.5 ×, the writers and history within 1.1 ×,
      and the closed loop's facet p99 is within 338 ms (local figures, 1 962 paced facet
      samples in 30 s; the gates are read on the gateway's post runs). In the closed loop
      the writers' p50 rise (checkout 0.91 → 1.21 ms, cart 0.58 → 2.04, price_stock 0.57 →
      1.92) with 10 × the operations and 9.5 × the commits per second (166 → 1 585); the
      closed loop gates only ops/s and the facet p99, and reports the rest.
    - **Definition of done:** the first `RIZZDB_LSM_TINY=1` run failed once in
      `checkpoints_flushes_and_compactions_run_concurrently` (`crates/rizzdb-txn/tests/lsm.rs`,
      Phase 13b; real threads: "unreferenced run 00000000000000000023.run" after the crash and
      reopen), which this item does not touch; the test passed 30 times in a row on its own
      under the same settings and in the full rerun. Reported to the coordinator as a
      possible run-cleanup race, not investigated here. The coordinator's `2d7abd5` explains
      it (a compaction installing after the last checkpoint's cleanup leaves its inputs; a
      reopen that writes no manifest keeps them as `orphans_kept`) and fixes the test; the
      review of items 9–10 (L3) narrows it: orphans are accepted only when the reopen wrote
      no manifest (`!checkpointed && replayed == 0`), and must be empty otherwise.

13. **Item 11, the measurement** ([results](../experiments/phase-24-results.md)). Post runs
    `p24-post-1..3` at `4077092` (`412cd30` plus the decision-log rows), all on kernel
    `6.1.0-56` like the pre runs, so no control run.
    - **Met:** facet rows fetched/op 3.2 paced and 47.6 closed loop in every post run (pre
      7 714 and 7 781; gate 0.05 ×); paced facet p50 and p99 0.19 × and 0.069 × (7 662
      samples a run); facet_global 1.00 ×; checkout, cart, price_stock 0.96 / 0.94 / 1.02 ×;
      history p50 0.63 ×; closed loop 8.13 × the ops/s, its facet p99 14.6–14.8 ms (≤ 338
      ms); price-band dirty inserts 0.80 × paced and the other five facet indexes at 0 in
      every run; `facet-sel` within 1.25 × at every point of both gated tables (≤ 1.032 ×
      medians, ≤ 1.063 × in any run) and on the projection table (≤ 1.073 ×), with
      `partner/other` below 1 everywhere, so the automatic choice took the faster path at
      every point, the row table's 50 % point included; the forced crossovers as in the pre
      runs (row tables above 50 %, column-primary between 0.1 and 1 %); the fixed-cost
      kinds 0.97–1.01 ×; point by key cold and warm 1.00 / 1.045 ×; key range blocks 4.27;
      the Phase 23 index kinds 0.97–1.02 ×; commit p50 0.78 ×.
    - **Missed:** exit 1's price-band dirty inserts in the closed-loop run, 2 618 against
      612 (4.28 ×), gate 0.85 ×. The gate compares absolute counts over 120 s, and the closed
      loop's work grew 8.2 × (22 087 price changes against 2 707) because the facet stopped
      bounding it; per price change the inserts are 0.52 ×. In the paced run, where both
      sides make 1 055 price changes, they are 0.80 × (cost model 0.74 ×). Recorded, not
      moved; for the coordinator's close row.
    - **Measurement note:** post's `facet-sel` lookup passes time `ResultSet::to_rows` too
      (`SelQuery::run`), which pre's did not, so the forced lookup figures carry about
      0.1–0.3 µs a result row on every path; ratios and crossovers keep their side, absolute
      lookup figures are not compared with pre (results, "The selectivity sweep").
    - **Phase 23's carried miss:** paced history p50 197 µs, 1.07 × Phase 23's pre; still
      open until Phase 25 and P3 (decision 14).
    - Cost: six runs, 95 minutes of run time, about $1.6–1.8.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review round 1 (H1, high) | The recheck set dropped own writes with no committed bit (an own insert; an own update moving a row into a selection, committed blue → own red with color = red): `R` was `X ∩ ⋃ …` over committed bitmaps only (cf. `index.rs:2058`, `:2183–2236`); exit 3's counter wording and the bitmap scan's recheck set were ambiguous | `R = ((X − W) ∩ ⋃_c E_c) ∪ W`, every `W` image (none if deleted) evaluated against every filter and selection; `rows_fetched = |R − W|`, own writes fetch nothing (exit 2); bitmap scan's recheck set `(C ∩ ⋃D) ∪ W` ("Filtered counts" step 4, "Bitmap scan"; ADR-0032 decision 3) |
| spec | agent review round 1 (M1, medium; decided by the coordinator) | One fraction for both storages ignored that the alternative's cost per row differs | `BITMAP_MAX_FRACTION_ROW` (0.2) and `_COLUMN` (0.05) (revised to 0.3 and 0.1 by round 2, M3), chosen by the alternative path; both set by item 9's note before `p24-post-1`; `facet-sel` on both storages, both gated; expected crossovers ≈ 25 % (row scan 0.33 µs/row against 1.3 µs/row fetched) and ≈ 6–8 % (V3, `docs/p0-review.md:18`) ("Cost model of the crossover", exit 3, decision 6) |
| spec | agent review round 1 (M2, medium) | No way to filter on a counted column without excluding it: `color = red` with counts `[color]` counted every color | `FacetRequest.filters`, applied to every count and never excluded; `FacetQuery.filter`'s bitmap conjuncts map to it; test that all three paths agree (exit 2, exit 3) |
| spec | agent review round 1 (M3, medium) | Item 3 logged multi-column `CreateIndex` before item 5 could persist or recover it | Moved with the items to Phase 24b (M4); carried there as a rule: refuse before the append (or test-only, never logged), unpersisted and rebuilt at open until the file item, with a reopen test |
| spec | agent review round 1 (M4, medium; decided by the coordinator) | The phase was above L: Phase 23 inserted 10 432 lines in `crates/` against ≈ 3 400 estimated | Decision 13's fallback: multi-column indexes, bands, the stock band, the format generation and the multi-column crash-loop index go to the "Deferred to Phase 24b" stub; item 6 split into 6a and 6b; the price-band gate kept (`price_band` is a stored column, so dirty on change applies); sizes re-estimated (≈ 2 500 estimated, ≈ 7 500 inserted at Phase 23's ratio) |
| spec | agent review round 1 (M5, medium) | Bands were applied only in `apply_mutation`; other sites read the raw value | Bands are in Phase 24b; the sites (`index.rs:964`, `settle_loaded`, `row_keeps_bounded`, `:2039`, the build, `own_matches`, `IndexShared::default`) and the band-crossing replay and prune tests are listed there |
| spec | agent review round 1 (L1, low) | The zero dirty inserts of five columns and the closed-loop 338 ms p99 were already met in pre | Stated; kept as no-regression gates (exit 1, exit 4) |
| spec | agent review round 1 (L2, low) | The price-band cost model (`Σ (w_i / 79 700)² ≈ 0.263`) and its "counted by neither side" assumption | Verified by the reviewer, no change to the model or the 0.85 × gate (about a 2.5 σ margin); the assumption (a row is rarely changed twice between prunes: ≈ 450 inserts in 200 000 rows) is now stated in "Cost model of the dirty counts" |
| spec | agent review round 1 (L3, low) | A "scan" stage timing would need a `Trace` field in `rizzdb-query`, which item 0 (bench only) cannot add | The bench times `rizzdb_query::plan` and `rizzdb_query::run` separately; "scan" dropped (exit 5, item 0) |
| spec | agent review round 1 (L4, low) | The planner rule's known limits were unstated | "Known limits": `None` estimate, retained key range, upper-bound overestimate, ordered-rule precedence, each with a test of today's behavior |
| spec | agent review round 1 (L5, low) | A new two-index capture loom model added nothing over per-index capture | Dropped; `loom_per_row_prune_skips_rows_changed_after_capture` (`index.rs:3358`) gains a same-value variant here; its two-position variant is carried to Phase 24b |
| spec | agent review round 1 (L6, low) | The replay path's D differs from the live rule's before the settle | Stated in "Apply": `replay_exact` and the loaded D are untouched by the rule, `UNKNOWN` never equals, the live rule starts after `settle_loaded`; test of a loaded writer replaying unchanged puts |
| spec | agent review round 1 (L7, low) | Decision 11 (no `eshop-analytics`) needed its rationale | Kept, with the rationale: `order_lines` is column-primary with no bitmap index, so neither rule reaches Q1–Q3; plan golden |
| spec | agent review round 1 (L8, low) | The index file's type field and column width were unstated | Moved with the format to Phase 24b; stated there (`column u32 | type u8`, the codec's `DataType` tag) |
| spec | agent review round 2 (M1, medium; decided by the coordinator) | `Fetch` had no candidate API for `⋃_c E_c`: `BitmapScan` is a conjunction only | `Txn::facet_candidates` (the visible rows of `⋃_c E_c ∪ E_all`, each once, own images added, no recheck) and `facet_candidates_estimate`; `Fetch` uses them ("Facet paths", item 6c) |
| spec | agent review round 2 (M2, medium) | The counts sweep had no residual, so `Fetch` against `Scan` was never measured; not every path was forced; sweep points sat on the fraction boundaries | Three sweeps per table (lookup; counts without a residual; counts with a residual on an unindexed column), every path forced; points 0.1, 1, 3, 7, 15, 25, 50 %, none on a boundary (exit 3, "Measurement") |
| spec | agent review round 2 (M3, medium) | The crossover model used the scattered fetch cost at every density | Density-aware model: 1.3 µs a row scattered, ≈ 0.54 µs clustered (Phase 21); row crossover ≈ 40–60 %, column ≈ 8–15 %; defaults 0.3 and 0.1; each sweep table's alternative named; a row table with a projection reported, not gated; the 50 % row point may miss, the gate is kept and a miss recorded ("Cost model of the crossover", exit 3, decisions 6 and 15) |
| spec | agent review round 2 (M4, medium) | Items 0, 6a and 8 were above the item size | Split into 0a/0b, 6a/6b/6c (the old 6b is 6c), 8a/8b; sizes restated (≈ 2 900 estimated, ≈ 8 500 inserted) |
| spec | agent review round 2 (low 1) | With no counted column, `R` omitted rows only `matched` needs | `E_all = F ∩ ⋂_s S_s`; `R − W = (X − W) ∩ (⋃_c E_c ∪ E_all)`; `matched` starts at `|E_all − X|`; model requests with no counted column |
| spec | agent review round 2 (low 2) | The own-image disjunctive exclusion was keyed by index, which two indexes on one column would break | A request with two indexes on one column is `InvalidQuery`; the exclusion is by column |
| spec | agent review round 2 (low 3) | A condition dropped from the estimate (`None`) was not said to go to the residual | Stated in "Known limits"; test |
| spec | agent review round 2 (low 4) | The `Bitmap` path's `NotCovered` behavior and a count column without a bitmap index were unstated | `try_facet_counts_filtered`; the automatic `Bitmap` path falls back to `Scan` on `NotCovered`; a column without a bitmap index makes the automatic choice `Scan` (exit 3, "Query layer"; tests) |
| spec | agent review round 2 (low 5) | The crash-loop check had nothing to filter on | Each check has a random filter and a random selection on its own index (exit 6, test plan) |
| spec | agent review round 2 (low 6) | The model's second index was unnamed | `lines(sku)` and `lines(day)` on the model's `lines` table, no schema change (exit 6, test plan, item 7) |
| spec | agent review round 2 (low 7) | The capture counter of the "no bitmap root" test was unnamed | `IndexStats::estimate_captures`, counted by every `bitmap_estimate` that captures a root (exit 3, rule, item 6c) |
| spec | agent review round 2 (low 8) | Item 2's acceptance did not name the loaded-writer replay test | `a_loaded_writer_replays_unchanged_puts_then_skips_after_settle` in item 2's acceptance and the test plan |
| spec | agent review round 2 (low 9) | Item 0 was outside the review cadence | Rounds after 0a–2, 6a–6c, 7–8b and 9–10 |
| spec | agent review round 2 (low 10) | `docs/p2-plan.md` still listed multi-column definitions and bands under Phase 24 | Phase table and Phase 24 section updated; a Phase 24b row and section after Phase 24 |
| spec | agent review round 2 (low 11) | Step 4 cited `facet_counts_unguarded` as doing the same own-write handling | Reworded: today's call counts `W`'s committed versions and subtracts them after a `multi_get` (`index.rs:2202–2224`); here `W` is in `X`, so they are never counted or read |

## Retro

- **What worked:** the deterministic gates. Rows fetched per facet (0.0004 × pre) and the
  dirty set's arithmetic were fixed before any code, and the post runs met them by margins
  no run-to-run spread could produce. The one-call facet moved the e-shop's bottleneck: the
  closed loop runs 8 × the operations, and the paced history p50 fell back near Phase 23's
  pre without touching the planner.
- **A gate should name its normalization.** Exit 1's dirty-insert gate counted absolute
  inserts over a fixed window, which assumed the work stays equal. The same phase made the
  closed loop 8 × faster, so the gate missed while the rule did exactly what its cost model
  said per price change. The paced run showed the intended comparison. Count gates should
  say "per operation" or name the paced run.
- **Measure the cliff, not the model.** The column-primary crossover sat at the block cache's
  capacity (0.1–1 %), not at the cached cost model's 8–15 %, and the pre sweep showed it
  before item 9 set the fraction. Keying the fraction on where the bitmap scan reads its rows
  (row store, covering projection, column store), at run-time coverage, was what made one
  rule right on all three tables; a fraction per table storage was not.
- **Reviews found plan/run disagreements.** The rounds after items 7–8b and 9–10 found the
  same kind of bug twice: the plan deciding on one fact (catalog projection, estimate-time
  coverage) and the run on another. Asking the run's own no-wait question at plan time
  fixed both. A benchmark harness also changed under a gate (the timing order and
  `to_rows` in the timed pass); harness changes need the same review as engine changes.
- **For next phases:** time only the operation in `facet-sel`; Phase 24b's multi-column
  indexes and bands should state their count gates per operation; the query layer's fixed
  cost (1.67 × a point read, 1.86 × a direct ordered read) remains P3 input.
