# Phase 24 — Facets v2: dirty on change, facet indexes with bands, filtered counts, index selection

- **Status:** Draft (the four draft open questions decided by the coordinator, 2026-11-18:
  decisions 13–16; agent review round pending)
- **Plan section:** [`docs/p2-plan.md#phase-24--facets-v2`](../p2-plan.md)
- **ADRs:** [0031](../adr/0031-facet-indexes-bands-and-dirty-on-change.md) (new, Proposed:
  multi-column bitmap indexes with numeric bands, one dirty set per column, a row enters it
  only when its indexed value changes), [0032](../adr/0032-filtered-facet-counts-and-bitmap-selection.md)
  (new, Proposed: filtered facet counts with disjunctive semantics as one engine call, exact
  through the dirty sets and the write set; bitmap intersection and the selectivity rule of
  the planner); relies on 0008 (bitmap index as candidate superset with recheck, unchanged in
  kind), 0016 (synchronous maintenance in the commit section), 0022 (persisted index files),
  0024 (table traits, `multi_get`), 0026 (one type-dispatch point), 0027 (patches), 0029
  (ordered indexes; their planner rule keeps priority)
- **Problems:** architecture review P6 (facets); Phase 18 emulation `facet` ("no filtered facet
  counts and no index intersection"); P2 exit criterion 3 (filtered facet p99 ≤ 338 ms as one
  engine call; a price or stock change leaves unrelated facets clean); V3 (index against column
  scan by selectivity, open since P0, [p0-review.md](../p0-review.md))
- **Depends on:** Phase 23 closed (2026-11-18, P2 decision log row 18); Phase 20 and 22 (plan)
- **Size:** L

## Goal and exit criteria

A bitmap index can cover several columns of its table, and a column can be indexed by numeric
bands (price ranges, "in stock"). A row enters an index's dirty set only when the value (or
band) it holds in that column changes. One engine call returns facet counts for any number of
facet columns under a conjunction of filters (OR within one column), with each column's own
selection excluded from its counts (disjunctive facets), exactly at the snapshot and with the
transaction's own writes. The planner intersects bitmap conditions and chooses between them and
a scan by the candidates' cardinality, which re-runs V3 with a rule instead of a forced path.
The e-shop drops its facet emulation, and the query layer's fixed per-query cost, Phase 23's
one miss, gets its own measure.

The targets below are fixed in this draft, before the `p24-pre` runs (P2 decision log row 6).

1. **Dirty on change (ADR 0031 decision 3).**
   - A put (full row or patch) whose value in an indexed column, or its band, equals the row's
     latest value there leaves that column's dirty set, its codes and `dirty_inserts`
     unchanged. A delete and an insert always change it. A row already dirty in the column is
     applied as today. Phase 22's patch rule (`IndexWriter::affected_by`,
     `crates/nexdb-txn/src/index.rs:927`) is the fast case of this rule, decided without the
     image, and no separate rule remains.
   - Unit test: per storage, updates that keep the value, patches that name the column and keep
     it, patches that change only another column of a multi-column index, a band-keeping
     change, and a band-crossing change; the dirty sets equal a model of the rule exactly, and
     reads at every covered snapshot stay exact (the existing row-rule debug checks,
     `IndexWriter::check_rules`, pass after every commit).
   - **E-shop (deterministic shape):** in every post run, `facet dirty inserts` of brand,
     category, color, size and material is **0**; price band post median **≤ 0.85 ×** pre
     median (cost model ≈ 0.74 ×: about a quarter of the random new prices keep the band, see
     ["Cost model of the dirty counts"](#cost-model-of-the-dirty-counts)); the new stock band
     (in stock or not) is reported.
2. **Facet index definitions (ADR 0031 decisions 1–2).** `create_facet_index(name, table,
   columns)` with 1–16 distinct live NOT NULL columns of an index type, each optionally banded
   by 1–255 strictly ascending bounds of the column's type (`Int64`, `Decimal`, `Date`,
   `Timestamp`). A value's band is the number of bounds `≤` it (as the e-shop's `price_band`,
   `crates/nexdb-bench/src/eshop.rs:292`). `create_index(name, table, column)` keeps its
   signature (one unbanded column). Validation, codec goldens and the format gate are tested;
   index files round-trip a multi-column banded root (proptest), and the decode rules X1–X10 of
   `crates/nexdb-txn/src/index_file.rs` hold per column.
3. **Filtered facet counts (ADR 0032).** `Txn::facet_counts_filtered(&FacetRequest)`:
   - property test over random histories, filters (0–4 selected columns, 1–3 values each,
     bands included), counted columns and own writes, on reference, LSM and column-primary
     storage: the result equals the counts computed from a filtered scan of the snapshot with
     the write set overlaid, column by column under every selection except the column's own;
     `matched` equals the row count under all selections;
   - **rows fetched:** a request over clean columns with no own writes fetches **0** rows; with
     `k` rows of the union of the involved dirty sets and the write set inside the candidate
     set, it fetches exactly `k` (counter test);
   - the model differential covers it (exit 7).
4. **Planner (ADR 0032 decisions 4–6).**
   - Equality conjuncts and `OR`s of equalities on one column of a bitmap index become one
     `Scan::Bitmap` over their intersection (any number of columns, of one or several
     indexes of the table). A range conjunct on a banded column contributes the overlapping
     bands as candidates and stays in the residual. The result equals the residual plan's
     (property test).
   - The planner takes the bitmap scan only if the candidates' upper bound (the smallest
     condition's cardinality, from the captured roots) is at most `BITMAP_MAX_FRACTION` of the
     table's rows (default 0.1), else the projection, table-columns or row scan as today. The
     ordered-index and primary-key rules keep their priority, and a query they answer captures
     no bitmap root (counter test).
   - `nexdb_query::facets(&reader, &FacetQuery)` plans a facet query: `FacetPath::Bitmap`
     when every filter is bitmap-answerable, `FacetPath::Fetch` (bitmap candidates, then the
     residual on fetched columns) when the candidates are within the fraction, else
     `FacetPath::Scan`. All three give equal counts (property test); `explain_facets` names the
     path.
   - **Selectivity sweep (V3 re-run, `facet-sel`):** at selectivities 0.1, 1, 5, 10, 20 and
     50 %, the automatic choice's p50 is **≤ 1.25 ×** the faster of the two forced paths, for
     the lookup and for the counts, in every post run. The forced figures and the crossover are
     reported against Phase 7c's V3 (8.2 × at 1 %).
5. **E-shop facets** (gateway host, suite `facets`, post median of three against pre median
   of three; ["Measurement"](#measurement)):
   - `products` gets one facet index `products_facets` over brand, category, color, size,
     material, `price` banded at the `price_band` bounds, and `stock` banded at `[1]` (out of
     stock, in stock), in place of the six bitmap indexes. The facet operation (v2 shape,
     ["E-shop facet v2"](#e-shop-facet-v2)) is one `nexdb_query::facets` call on the bitmap
     path; `facet_global` is one `facet_counts_filtered` with no filter. `EMULATIONS` has no
     `facet` entry.
   - **Deterministic, the main gate:** the new line `facet rows fetched/op` has a post mean
     **≤ 0.05 ×** the pre mean in every post run (pre: every row of the more selective filter;
     post: the dirty and own candidates only; cost model ≈ 0.005 ×).
   - **Paced at 180 ops/s** (as Phase 23), service time from execution start, ≥ 2 000 facet
     samples per run (≈ 7 500 expected at 35 % of 180 ops/s over 120 s):
     - facet service-time p50 **≤ 0.3 ×** pre and p99 **≤ 0.3 ×** pre (cost model 0.04–0.15 ×,
       ["Cost model of the facet operation"](#cost-model-of-the-facet-operation));
     - facet_global p50 ≤ 1.5 × pre (the planner-free engine call, rechecking only the counted
       column's dirty set and the request's validation; cost model ≈ 1.0–1.3 ×);
     - checkout, cart and price_stock p50 ≤ 1.1 × pre (one writer of seven columns replaces six
       writers; stock patches now reach the index and are mostly skipped by the band rule);
     - **history p50 ≤ 1.1 × pre** (the carried miss must not grow; exit 6).
   - **Closed loop:** ops/s ≥ 0.95 × pre; **facet p99 ≤ 338 ms** in every post run (P2 exit
     criterion 3's absolute target, now as one engine call). Other latencies reported.
6. **The fixed per-query cost, measured** (open item from Phase 23; decision 9: measured
   here, not reduced). Item 0 adds to `lsm-reads`, warm and cold, pre and post:
   - `query point by key`: `Query::table("items").filter(col("id").eq(lit(k)))` through
     `nexdb_query::execute`, against the same run's `point by key` (`Txn::get_by_pk`); the
     difference is the fixed cost of plan, bind, batch build and result;
   - `query first entry of a category`: `category = c ORDER BY id LIMIT 1` through the ordered
     index `items_category_id`, against the direct `Txn::index_range_keep` with `First { n: 1 }`;
   - `plan only`: `nexdb_query::plan` of the point query;
   - the same `query point by key` on a copy of `items` with a bitmap index on `category`
     (whose point query must capture no bitmap root, exit 4).

   Gates (no regression): each query kind's warm p50 ≤ 1.1 × pre and `plan only` ≤ 1.1 × pre.
   The three differences, their ratios to the direct calls and a per-stage breakdown (plan,
   scan, execute, from `Trace` timings recorded by item 0 in the bench only) are reported and
   carried to the end-of-P2 review as P3 query-engine input.
7. **Correctness:**
   - the full definition of done, including loom and `NEXDB_LSM_TINY`;
   - the model differential with facet indexes (multi-column, banded), facet DDL in histories,
     `FacetCounts` with filters and own writes, and bitmap-scan queries, on all three
     storages;
   - the crash loop, 200 seeds per storage, sync and 50 % async, in a `release-checked`
     campaign, with the side table's index `side_v` as a facet index with a banded column; after
     every recovery its lookups and filtered counts equal the row store's;
   - recovery tests: an index file of each column count and band layout reloads, replays and
     settles to the same root as a fresh build;
   - a database of the previous format is refused with `Unsupported` at open, and nothing is
     deleted.
8. **No regression** (same runs as exit 5):
   - `lsm-reads`: point by key cold and warm p50 ≤ 1.05 × pre; key range of 100 blocks per op
     ≤ pre + 0.5; the Phase 23 index kinds warm p50 ≤ 1.1 × pre;
   - `latency --storage lsm --seconds 60`: commit p50 ≤ 1.1 × pre;
   - analytics: not re-run on the gateway (decision 11). `explain` of Q1–Q3
     (`crates/nexdb-bench/src/eshop.rs:1329`) is unchanged (golden test), and the e-shop's
     analytics thread p50 is reported.

## Scope

**In:** exits 1–8; ADRs 0031 and 0032; facet indexes on every storage that has bitmap indexes
today; `facet_counts_filtered`, `nexdb_query::facets` and `Scan::Bitmap`; the selectivity rule;
the e-shop facet v2 and its emulation removal; the suite `facets` and the `facet-sel`
experiment; the fixed-cost kinds in `lsm-reads`; the carried review lows and the flaky coverage
count (item 1).

**Out:**
- **Reducing the fixed per-query cost** (decision 9): measured here; the planner, binding and
  row build it consists of are rebuilt by Phase 25 (late materialization) and P3 (the query
  engine). Decision 14; Phase 23's history p50 miss stays open until then.
- **Moving representation maintenance off the commit section's path copy.** The plan asks for
  it "where measurement shows it matters". Phase 23's commit p50 gate passed (1.095 ×), and this
  phase reduces the section's bitmap work (one writer instead of six for the e-shop, most
  product writes skipped by exit 1). Item 0 reports the section's index work per commit
  (`IndexStats::apply_nodes`, `apply_containers`), pre and post, as the measurement; no move.
- **Facets over ordered indexes** and counts per value tuple of several columns (a composite
  facet). Counts are per column.
- **Range filters on unbanded columns in a facet request** (a residual filter answers them on
  the fetch or scan path), bands on `Float64` or `Text`, nullable facet columns.
- **Composite-primary-key pushdown** (Phase 23 decision 13 named it a Phase 24 follow-up): no
  e-shop query needs it (checkout reads `order_lines` by `get_by_pk`), so it stays a P3 planner
  item; ADR 0025's leading-column rule is unchanged.
- **Statistics and a cost model in the planner** beyond the bitmap cardinality rule (P3).
- Phase 22's warm point-by-key regression and Phase 21's row materialization (carried to
  Phase 25, decision log row 18). This phase does not touch the point path; exit 8 checks it.

### Open items carried into this phase

| Item | Source | Where handled |
| --- | --- | --- |
| Paced history p50 2.15 × pre service time: the query layer's fixed per-query cost (plan, index seek, batch build) on light queries | Phase 23 exit 8, results; P2 decision log row 18; Phase 23 retro | Exit 6 (measured with its own kinds), exit 5 (history p50 ≤ 1.1 × pre); decision 9 (not reduced here) |
| `facet` emulation: "no filtered facet counts and no index intersection: one index lookup on the more selective filter, the other filter and all counts in the client over fetched rows" (`EMULATIONS`, `crates/nexdb-bench/src/eshop.rs:25`) | Phase 18 results, emulation list | Exit 5, item 10 |
| P2 exit criterion 3: filtered facet p99 ≤ 338 ms as one engine call; price/stock leaves five facets clean | Phase 18 targets | Exits 1 and 5 |
| V3: index against column scan by selectivity; "falsified narrowly" at 0.97 % (8.2 ×) | P0 review; P1 review brief | Exit 4's sweep and rule, items 8–9 |
| L1: a limited ordered-index read doubles its ask after a short chunk and never shrinks it after a full one (`crates/nexdb-txn/src/ordered.rs:537–549`) | Phase 23 review of items 12–13 (low) | Item 1 |
| L2: `verify_ordered`'s doc says "every version, stale entries included", but `Txn::index_entries` (`ordered.rs:421`) returns the visible entries only (`crates/nexdb-bench/src/ltm.rs:808–809`) | Phase 23 review (low) | Item 1 |
| L3: `Arena::with` (`crates/nexdb-column/src/log.rs:326`) is unused outside its test | Phase 23 review (low) | Item 1 |
| `lines_histories_match_the_model_on_every_storage` once failed "every kind seen ≥ 5 times" under `NEXDB_LSM_TINY=1`, passed on rerun | Phase 23 close | Item 1; cause below |
| Phase 22's warm point-by-key regression; Phase 21's row materialization | Decision log rows 14, 16, 18 | Not carried: Phase 25; exit 8 guards the point path |

**The flaky coverage count.** The test (`crates/nexdb-txn/tests/differential.rs:181`) runs 300
histories per storage from `seed::history_seeds` (`tests/model/src/seed.rs:37`), which derives
them from a fresh random master seed on every run and prints a seed only when a history fails.
The kind counts are computed from the generated ops and the **model's** results, so they do not
depend on the storage or on `NEXDB_LSM_TINY`; the failure under tiny settings was a draw of the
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
| `IndexKind::Bitmap { column }` (`crates/nexdb-core/src/schema.rs:422`), `validate` (`:525`), `bitmap_column()` (`:487`) | `IndexKind::Bitmap { columns: Vec<BitmapColumn> }`, `BitmapColumn { column, bands: Option<Bands> }`; `validate` per column; `bitmap_column()` kept for the single unbanded column (the legacy reads), `bitmap_columns()` for the rest | Call sites mechanical (item 3) |
| `IndexRoot { bitmaps, dirty, dirty_by_ts, lower, rows }` (`crates/nexdb-txn/src/index.rs:55`); `IndexWriter { column, codes, latest, dirty_since, dirty_values, .. }` (`:463`) | `IndexRoot { columns: Vec<ColumnRoot>, lower, rows }` with `ColumnRoot { bitmaps, dirty, dirty_by_ts }`; the writer holds one `ColumnState` (today's per-column fields) per position | One root swap per commit for all columns; prune per position |
| `apply_mutation` (`index.rs:663`): every put or delete enters D, a patch only if it names the column (`affected_by`, `:927`) | per position: unchanged value or band → skip; else as today | Exit 1; `replay_exact` (`:945`) keeps its rule for loaded writers |
| `IndexShared::dirty_inserts` (one counter) | one counter per position; `Engine::index_dirty_inserts(i)` returns a `Vec<u64>` | Bench reads per column |
| Index file body (`index_file.rs:8–16`): one column | `column_count u16`, then per position `column u32 | type u8 | bands | values+bitmaps | dirty`; magic `NXIDX\0\0\x02` | X1–X10 per position |
| `CatalogChange::CreateIndex` kind tag 1 = one column (`crates/nexdb-log/src/codec.rs`) | tag 1: `count u8`, per column `column u16 | band_count u8 | bands (codec values)` | Payload `FORMAT_VERSION = 5` |
| `Txn::facet_counts` (`txn.rs:762`, body `index.rs:2183`): one index, no filter | plus `facet_counts_filtered(&FacetRequest) -> FacetCounts` | `facet_counts` stays (single unbanded column) |
| `Txn::index_lookup`, `index_scan` (bitmap; `index.rs:2078`, `:2109`), `committed_matches` (`:1972`), `dirty_matches` (`:2017`) | plus `bitmap_scan(&BitmapScan, columns) -> Batch` (intersection with recheck) and `bitmap_estimate(&BitmapScan) -> Option<u64>` | Shared candidate code with the facet call |
| `PBitmap` (`crates/nexdb-txn/src/pbitmap.rs`): `and_len` (`:120`), `iter_and` (`:133`) | plus a transient `Candidates` (chunk → `RoaringBitmap`) with `and`, `or`, `and_not`, `len`, `and_len` against a `PBitmap` | No persistent result needed |
| `plan.rs`: `Scan::Index { index, value }` (`:44`), `index_scan` (`:221`), `plan` (`:449`), `residual` (`:498`) | `Scan::Bitmap { conds: Vec<BitmapCond>, estimate }` replaces `Scan::Index`; the selectivity rule; `residual` drops the exactly answered conjuncts | `explain`: `BitmapScan {index}.{col} in (…) ∧ … est=N` |
| `Reader` (`crates/nexdb-query/src/reader.rs`): `index_scan`, `try_index_scan` | plus `bitmap_scan`, `try_bitmap_scan`, `bitmap_estimate`, `facet_counts_filtered` | Defaults `Unsupported` |
| `eshop.rs`: six `create_index` (`:550–562`), `facet` (`:747`), `facet_global` (`:795`), `EMULATIONS` (`:25`) | item 0: facet v2 emulated; item 10: one facet index, one call | ["E-shop facet v2"](#e-shop-facet-v2) |

### Types and interfaces

#### Facet index definitions (`crates/nexdb-core/src/schema.rs`, ADR 0031)

```rust
/// ADR 0031 decision 2: 1..=255 strictly ascending bounds of the column's type; the band of
/// `v` is the number of bounds `<= v` (0..=bounds.len()), reported as `Value::Int64`.
pub struct Bands { bounds: Vec<Value> }
impl Bands {
    pub fn new(data_type: DataType, bounds: Vec<Value>) -> Result<Self>; // InvalidSchema
    pub fn band_of(&self, v: &Value) -> i64;   // partition_point(|b| b <= v)
    pub fn bounds(&self) -> &[Value];
}

pub struct BitmapColumn { pub column: ColumnId, pub bands: Option<Bands> }

pub enum IndexKind {
    /// ADR 0008 as extended by ADR 0031: 1..=16 distinct live NOT NULL columns of an index
    /// type; a banded column is `Int64`, `Decimal`, `Date` or `Timestamp`.
    Bitmap { columns: Vec<BitmapColumn> },
    Ordered { columns: Vec<ColumnId>, unique: bool },
}
```

`IndexDef::bitmap(id, name, table, column)` builds the one-column unbanded form. A column may
appear once per index; two indexes may index the same column. `drop_column` of any indexed
column is `ColumnInUse` (as today). `IndexDef::position(column) -> Option<usize>` finds a
column's position.

#### Engine and transaction API (`crates/nexdb-txn`)

```rust
impl Engine {
    /// ADR 0031: a bitmap index over several columns, built through the lifecycle handover
    /// like `create_index` (Phase 11), which keeps its signature.
    pub fn create_facet_index(&self, name: &str, table: TableId, columns: Vec<BitmapColumn>)
        -> Result<(IndexId, Timestamp)>;
    /// Measurement: rows that entered each position's dirty set (exit 1).
    pub fn index_dirty_inserts(&self, i: IndexId) -> Option<Vec<u64>>;
    /// Measurement: puts skipped per position because the value or band was unchanged.
    pub fn index_unchanged_skips(&self, i: IndexId) -> Option<Vec<u64>>;
}

/// One selected column: rows whose value (a band number for a banded column) is any of
/// `values` (OR). An empty `values` selects nothing.
pub struct FacetSelect { pub index: IndexId, pub column: ColumnId, pub values: Vec<Value> }

pub struct FacetRequest {
    pub table: TableId,
    /// AND across selections; at most one per (index, column).
    pub selections: Vec<FacetSelect>,
    /// The columns to count, each `(index, column)`.
    pub counts: Vec<(IndexId, ColumnId)>,
}

pub struct FacetCounts {
    /// Rows under every selection.
    pub matched: usize,
    /// Per counted column, in request order: (value or band, rows) in value order, no zeros,
    /// under every selection except one on this column (disjunctive, ADR 0032 decision 1).
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Rows fetched for rechecks (dirty or own candidates; exit 3).
    pub rows_fetched: usize,
}

/// A conjunction of bitmap conditions on one table (ADR 0032 decision 4).
pub struct BitmapScan { pub table: TableId, pub conds: Vec<BitmapCond> }
pub struct BitmapCond { pub index: IndexId, pub column: ColumnId, pub values: Vec<Value>,
    /// Banded candidates: the condition is a superset, its conjunct stays residual.
    pub exact: bool }

impl Txn<'_> {
    pub fn facet_counts_filtered(&self, r: &FacetRequest) -> Result<FacetCounts>;
    /// Rows whose values satisfy every exact condition (and may satisfy the inexact ones), as a
    /// batch of `columns`, `RowId` order, own writes overlaid.
    pub fn bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch>;
    pub fn try_bitmap_scan(&self, s: &BitmapScan, columns: &[ColumnId]) -> Result<Batch>;
    /// The candidates' upper bound: the smallest condition's cardinality in the captured roots;
    /// `None` if an index does not cover the snapshot (no wait).
    pub fn bitmap_estimate(&self, s: &BitmapScan) -> Option<u64>;
}
```

Errors: an index of another table, an ordered index, a column the index does not hold, a value
the column's type does not admit (a non-`Int64` value for a banded column) are
`InvalidQuery`; a dropped or uncovered index `NotCovered` (the forced call waits
`reattach_wait`, as `facet_counts` does). `facet_counts`, `index_lookup` and `index_scan` refuse
a multi-column or banded index with `Unsupported` (their single-column contract).

#### Query layer (`crates/nexdb-query`)

```rust
pub struct FacetQuery {
    pub table: String,
    /// Residual filter (any `Expr`); its bitmap-answerable conjuncts become conditions.
    pub filter: Option<Expr>,
    /// Facet selections by column name: (column, values); OR within, AND across.
    pub selections: Vec<(String, Vec<Value>)>,
    /// Columns to count.
    pub counts: Vec<String>,
    pub force: Option<FacetPath>,
}
pub enum FacetPath { Bitmap, Fetch, Scan }
pub fn facets(reader: &impl Reader, q: &FacetQuery) -> Result<(FacetCounts, FacetPath)>;
pub fn explain_facets(reader: &impl Reader, q: &FacetQuery) -> Result<String>;
```

Selections and counts on columns name a bitmap index column; the planner picks, per column,
the lowest-id index holding it. A selection on a column no index holds is refused on
`FacetPath::Bitmap` and `Fetch` (it is a residual on `Scan`).

### Data formats

One format generation, gated as in Phases 22 and 23: `MANIFEST_V5_MAGIC`, WAL
`SEGMENT_FORMAT = 6`, record payload `FORMAT_VERSION = 5`, index file magic `NXIDX\0\0\x02`. A
v4 manifest or a format 5 segment is refused with `Unsupported` at open, and nothing is
deleted.

- **`CreateIndex` kind 1 (bitmap)**: `count: u8` (1..=16), then per column `column: u16 |
  band_count: u8 | band_count × value` (codec-tagged values of the column's type, strictly
  ascending). Golden-bytes tests for one column, three columns and a banded column.
- **Index file body** (little-endian):

  ```text
  written_at u64 | index u32 | table u32 | next_sequence u64 | schema_columns u32
  lower u64 | rows u64 | column_count u16
  column_count × { column u32 | type u8 | band_count u8 | bands
                   | value_count u32 | value_count × { value | bitmap } | dirty bitmap }
  ```

  A banded column's values are `Int64` band numbers in `0..=band_count`. The decode rules
  X1–X10 apply per position, plus X11: positions and bands equal the index definition at the
  file's catalog state.
- **Manifest:** the bitmap index entry is unchanged in layout; only the generation changes.

### Algorithms

#### Apply with dirty on change (ADR 0031 decision 3)

For each mutation of the indexed table, per position `p` with column `c`:

1. A patch whose slots do not name `c` is unchanged (no image read).
2. Otherwise the new code is the after-image's value of `c` (`Applied::row`, a patch's resolved
   image), mapped through the bands if `p` is banded; a delete has none.
3. If the row is not in `D_p` and `latest_p(seq)` is known and equals the new code, skip `p`:
   no bit, no `D_p` entry, no `dirty_by_ts` move, no `dirty_inserts`; count an unchanged skip.
4. Otherwise apply as `apply_mutation` does today for that position.

Why the skip is exact: outside `D_p` the row's bit in `p` is exactly its latest value for every
covered snapshot (ADR 0008 as amended by Phase 7c). A version with the same value (band) keeps
that true for snapshots below and above its timestamp, so the row stays outside `D_p`. A row
already in `D_p` keeps today's handling, so the prune's keep-set rules are unchanged. An
`UNKNOWN` latest value (a loaded writer before its settle, `index.rs:375`) is never equal.

#### Filtered counts (ADR 0032 decisions 1–3)

Given the captured roots (one per index involved, each covering `read_ts`, captured lock-free as
`index_capture` does) and the write set's rows of the table `W`:

1. Per selection `s` on position `(i, p)`: `S_s = ⋃_{v ∈ values} bitmaps_{i,p}[v]` (a
   `Candidates`, transient).
2. `X = W ∪ ⋃ D_{i,p}` over every involved position (selected and counted).
3. Per counted position `c`: `G_c = (⋂_{s not on c} S_s) − X` (all rows when no other
   selection: then counts use `bitmaps_c[v].len() − and_len(bitmaps_c[v], X)`).
   Count `|bitmaps_c[v] ∧ G_c|` for every value `v` of `c`. `matched` starts at
   `|⋂_s S_s − X|`.
4. **Rechecks:** `R = X ∩ ⋃_c (⋂_{s not on c} S_s)` (with no selection, `R = X`). Rows of `R − W`
   are read with one projected `multi_get` of every involved column at `read_ts` (Phase 21);
   rows of `W` take their own image (none if deleted). Each such row is evaluated exactly
   against every selection and adds to each counted column whose other selections it meets,
   and to `matched` if it meets all. `rows_fetched = |R − W|`.
5. Values with a zero count are dropped; values are in value order (band numbers ascending).

Correctness rests on ADR 0008's superset rule per position: a row whose visible value meets a
selection has the bit, so `R` holds every row whose count could differ from the bitmaps', and
every row outside `X` is counted exactly by the bitmaps. Work: O(selections × counted columns)
container operations plus O(values of the counted columns × containers) `and_len`s, plus
`|R|` row reads; nothing proportional to `matched`.

#### Bitmap scan and the selectivity rule (ADR 0032 decisions 4–6)

- **Conditions.** From the top-level conjuncts (`usable_conjuncts`, `plan.rs:111`, extended to
  `OR` trees of `col = lit` on one column): an equality or an `OR` of equalities on an unbanded
  bitmap column is an exact condition; a range (or equality) on a banded column becomes the
  overlapping bands' condition, inexact. Float64 is never a bitmap column (ADR 0008).
- **Candidates:** `C = ⋂ conds` (each cond the union of its values' bitmaps), then the rows of
  `C ∩ (⋃ D) ∪ W` rechecked as in `committed_matches` (`index.rs:1972`) with one `multi_get`,
  then the needed columns fetched as `index_scan_unguarded` does today (`index.rs:2109`).
- **Estimate:** `min` over conditions of `Σ_v bitmaps[v].len()` from the captured roots, at plan
  time, through `Reader::bitmap_estimate` (O(conditions × values)). Table rows from the root's
  `rows`.
- **Rule** (in `plan`, `plan.rs:449`, automatic selection): primary-key point, then (column
  tables) key range, then the ordered-index rule (Phase 23), then the bitmap scan **if** some
  condition exists and `estimate ≤ BITMAP_MAX_FRACTION × rows`, else the projection, the
  table-columns scan or the row path as today. `BITMAP_MAX_FRACTION = 0.1` (decision 6; item 9
  may set it from the local sweep, recorded in an implementation note and committed before
  `p24-post-1`, decision 15; exit 4's fixed 1.25 × gate then checks it on the gateway). A forced `AccessPath::Index` takes the bitmap
  scan whatever the estimate. `NotCovered` falls back as today (`Trace::fallback`).
- **Residual:** exact conditions' conjuncts are dropped where `Value` equality is SQL equality
  (`Int64`, `Text`, `Bool`, as `residual` does today, plus `Decimal`, `Date`, `Timestamp`,
  whose `Value` equality is their SQL equality, ADR 0026); inexact ones stay.
- **Facet paths:** `Bitmap` when the filter has no residual conjunct and every selection and
  counted column is a bitmap column: `facet_counts_filtered`. `Fetch` when a residual exists
  and the estimate of the bitmap conditions (filter conditions plus, per counted column, the
  other selections; the union's bound is the sum) is within the fraction: candidates as above,
  needed columns fetched, the residual evaluated by the kernels (`kernels::select`), counts per
  column in the executor. `Scan` otherwise: the table's stream (`Reader::rows` or
  `table_columns`) of the needed columns, every selection and the residual evaluated per batch,
  disjunctive counts per column.

#### E-shop facet v2

The facet operation keeps the Phase 18 base (a category by Zipf, a brand by Zipf in half the
queries) and adds the selections an e-shop's sidebar makes, drawn independently:
in stock (`stock ≥ 1`) in 50 %; one or two colors in 30 %; two or three adjacent price bands in
20 %; one size in 15 % (a benchmark choice, not derived from data; decision 16). Counts per color, size, material and price band, each without its own
selection (disjunctive). `matched` is returned.

- **Item 0 (pre, emulated):** `index_scan` on the more selective of category and brand (as
  today) fetching brand, category, color, size, material, price_band and stock; the other
  filter, the selections and the disjunctive counts in the client. The report line
  `facet rows fetched/op` counts the fetched rows. A unit test checks the emulation against a
  scan-based oracle on a small catalog.
- **Item 10 (post):** `nexdb_query::facets` with selections on `products_facets`
  (category, brand, stock band 1, colors, price bands, size), counts of color, size, material
  and price band; the bench asserts `FacetPath::Bitmap` (as history asserts its path,
  Phase 23 review of items 12–13, M1). `facet_global` is `facet_counts_filtered` with no
  selection counting color. A test checks that post equals the emulation on a small run.
- The `price_band` column and its write in `price_stock` stay, so pre and post write the same
  bytes; the facet index bands `price` at the same bounds (`eshop.rs:293–295`), so band
  numbers equal `price_band` values.

### Concurrency

- Apply stays in the commit section (ADR 0016). Per commit, one writer per facet index; the
  skip removes path copies, so section work per commit can only fall for an index that covers
  the same columns as before. No new lock or publication point.
- Readers capture each involved root once, lock-free (ADR 0008 atomic capture per index);
  several indexes in one request are captured one after another, each at its own root covering
  `read_ts`, which the superset rule makes sufficient (ADR 0032 decision 3). The recheck reads
  run under the read guard (`Txn::guarded`).
- The prune runs per position under the index's maintenance mutex, as today; the install's
  bounds (`work_batch` codes, `PRUNE_INSTALL_CONTAINERS`) apply per install across positions.
- Loom: the existing index models are unchanged in kind; one new model checks that a reader
  capturing two indexes' roots across a commit that writes both counts exactly.

### Measurement

- **Item 0** (bench only, no engine change; pre runs at its commit):
  - the facet v2 operation emulated, the `facet rows fetched/op` line (mean, max);
  - the fixed-cost kinds of exit 6 in `lsm-reads` (after the Phase 23 index kinds, on the
    same reopened engine), and the bench-side stage timings (plan, scan, execute) for
    `query point by key`;
  - the experiment `facet-sel` (`nexdb-experiment facet-sel --rows 1000000`, `SimVfs`, LSM
    row table plus a column-primary copy, a bitmap index on a column whose values select
    0.1–50 %): forced bitmap and forced scan lookups and counts; post adds the automatic choice;
  - the section's index work per commit (`apply_nodes`, `apply_containers` per commit) in the
    e-shop report;
  - the suite `facets` in `scripts/bench/gce-startup.sh`: `lsm-reads --rows 1000000 --ops
    20000`, `latency --seconds 60 --storage lsm`, `eshop` closed loop, `eshop --rate 180
    --seconds 120`, `facet-sel`. No `eshop-analytics` (decision 11).
- **Runs:** `p24-pre-1..3` at item 0's commit; `p24-post-1..3` at item 10's commit. Gated
  figures are medians of three against medians of three; the deterministic lines hold in each
  post run.
- **Sample counts:** a paced run with fewer than the samples a gate needs (≥ 2 000 facet
  samples, exit 5; ≥ 2 000 history samples for the history p50) is repeated with a longer
  `--seconds`, as in Phase 23, and the repeat counts toward the budget.
- **Kernel** (Phase 22 retro, decision log row 16): the host file records `uname -r` per run
  (`gce-startup.sh:223`); the results list it per run. If any post run's kernel differs from
  the pre runs', one control run of the pre commit on the new image is made before the gates
  are read, and the gates stay post against pre.
- **Cost:** Phase 23's `indexes` runs took about 25 minutes each (≈ $0.4); 16 of them were
  `eshop-analytics`. Suite `facets` drops it and adds `facet-sel` (≈ 2 min) and the new kinds
  (≈ 1 min): about 12–15 minutes with the build, ≈ $0.25–0.3 per run. Six runs ≈ $1.5–1.8, one
  control run ≈ $0.3, under the $3 budget with room for one repeat. A run beyond that budget is
  stopped and asked about.
- **Results** in `docs/experiments/phase-24-results.md`, with Phase 23's post medians alongside.

#### Cost model of the facet operation

Data (`eshop.rs:443`): 200 000 products; categories Zipf 1.1 over 500, brands Zipf 1.1 over 200.
A query's category holds on average `N · Σ p_i² ≈ 200 000 · ζ(2.2)/H² ≈ 11 000` products
(`H ≈ 5.2`); the more selective of category and brand averages several thousand rows.

- **Pre:** a bitmap lookup of those rows and a projected `multi_get` of 7 columns at ≈ 1.2 µs a
  row (Phase 23 cost model) ≈ 8–14 ms, plus the client's counts. Phase 23's closed-loop facet
  p50 was 13.8 ms.
- **Post:** the universe is 4 chunks of 2^16. Selections: up to six unions and intersections
  (≈ 4 × 6 container operations). Per counted column `c`, `G_c` (≤ 5 intersections × 4
  chunks), then `and_len` for its values: 20 + 12 + 30 + 11 = 73 values × 4 containers ≈ 290
  container `and_len`s of arrays of a few thousand entries (≈ 2–5 µs each) or bitmap containers
  (≈ 0.3 µs) ≈ 0.4–1.5 ms. Rechecks: post-22 only price changes (and now stock crossing zero)
  dirty the index; `X` holds a few hundred rows, of which the query's candidates hold ≈ 5 %:
  tens of rows at ≈ 1.2 µs. Total ≈ 0.5–2 ms, a ratio of ≈ 0.04–0.15 × pre. Gates 0.3 × for
  p50 and p99; rows fetched ≈ 0.005 ×, gate 0.05 ×.
- **facet_global:** pre counts one column's 20 values with that column's `D` (≈ empty since
  Phase 22: 26 µs at `p22-post`). Post the same, with `X` the union over the counted column's
  position only (the request has no selection), so ≈ the same work plus the request's
  validation: ≈ 1.0–1.3 ×. Gate 1.5 ×.

#### Cost model of the dirty counts

`price_stock` draws a new price uniformly in `300..80 000` cents (`eshop.rs:708`), and prices at
load are drawn the same way. The band widths over that range are 700, 1 000, 1 000, 2 000,
2 500, 2 500, 5 000, 10 000, 25 000 and 30 000 cents, so the chance that the new price keeps
the band is `Σ (w_i / 79 700)² ≈ 0.26`. Price-band dirty inserts therefore fall to ≈ 0.74 × (a
row already in `D` is counted by neither side). Gate 0.85 ×, for run-to-run spread (Phase 22's
three post runs: 421, 469, 502). Stock-band inserts happen only when a decrement reaches zero
or a restock leaves zero; they are reported.

#### Cost model of the fixed per-query cost

Phase 23 gateway figures: warm point by key 4.17 µs; the light-customer history 184 → 396 µs
service time, paced on four busy vCPUs. The query path adds `bind`, `usable_conjuncts`, clones
of the table, index and projection definitions (`Txn::table_def`, `indexes_of`,
`projections_of`, `txn.rs:318–342`), the row-to-batch build (`exec.rs:44`) and the result's
columns. Locally these are a few µs on a point query; the paced figure is stretched by CPU
sharing. Exit 6 measures it unloaded and paced so the end-of-P2 review has the split, and its
gate only keeps it from growing. Phase 24's new plan-time step (the bitmap estimate) runs only
when the primary-key and ordered rules do not answer, which a counter test checks.

### References

Read upstream for this draft (not in `refs/`); the reviewer should check the citations:

- **Disjunctive facets:** Lucene `DrillSideways` (`lucene/facet/src/java/org/apache/lucene/facet/DrillSideways.java`:
  each dimension's counts under the other dimensions' drill-downs); Solr's tagged filters with
  `{!ex=tag}` exclusion; Elasticsearch `post_filter` with per-aggregation filters.
- **Bitmap intersection and its costing:** PostgreSQL `src/backend/executor/nodeBitmapAnd.c`,
  `nodeBitmapOr.c`, and `cost_bitmap_and_node` in `src/backend/optimizer/path/costsize.c`
  (selectivity of an AND as the product, chosen against a sequential scan).
- **Roaring operations:** `refs/roaring-rs` (`roaring/src/bitmap/ops.rs`, `RoaringBitmap`'s
  `&`, `|`, `-` and `intersection_len`).

## Test plan

- **Schema and codec** (exit 2): `Bands::new` (order, type, count limits), `band_of` at every
  bound and between; `IndexDef::validate` for multi-column and banded definitions (repeated
  column, nullable, `Float64`, too many bounds); goldens for `CreateIndex` kind 1; format-gate
  fixtures (v4 manifest, format 5 segment, old index file magic).
- **Apply** (`crates/nexdb-txn/src/index.rs` tests, exit 1): the dirty-on-change cases of
  exit 1 on a writer, with `check_rules` after each; a model of D per position over random
  mutation sequences (proptest); band crossings up and down; delete and re-insert of a row.
- **Engine, per storage** (`crates/nexdb-txn/tests/facets.rs`, new; `on_storages!`): the
  filtered-count property test of exit 3 (random histories, open read-write transactions with
  own inserts, updates, patches and deletes); rows-fetched counter cases; a multi-index request;
  errors; `bitmap_scan` equals a filtered scan; `bitmap_estimate` ≥ the true candidates;
  reopen with a facet index (file load, replay, settle) answering the same counts;
  `NEXDB_LSM_TINY`.
- **Index files** (`index_file_tests.rs`): round-trip of multi-column banded roots (proptest),
  X11 refusals.
- **Query** (`nexdb-query`, exit 4): the condition extraction (`OR` of equalities, bands from
  ranges); the selectivity rule's choices at estimates around the fraction; the counter test
  that primary-key and ordered plans capture no bitmap root; a property test that the bitmap
  plan equals the residual plan; the three facet paths equal (property test); `explain` and
  `explain_facets` goldens; `explain` of Q1–Q3 unchanged (exit 8).
- **Model differential** (`tests/model`, exit 7): ops `CreateFacetIndex { columns, bands }`,
  `FacetCounts { selections, counts }`, `BitmapQuery { conds }` on `items`; the model computes
  counts from its rows with the disjunctive rule. All three storages and `NEXDB_LSM_TINY`.
- **Crash loop** (`crates/nexdb-bench/src/crash.rs`, exit 7): the side table's index
  `side_v` (`crash.rs:358`, today one bitmap on `v`) becomes a facet index over `v` and a new
  `Int64` column `w` of the side table (written with `v`), banded with bounds drawn per seed; after every recovery, lookups and filtered counts
  equal the row store's (the main workload's `category` index, `Text`, stays single-column).
- **Loom:** the two-index capture model (["Concurrency"](#concurrency)).
- **E-shop** (`tests/eshop.rs`): item 0's emulation against a scan oracle; item 10's engine
  call equal to the emulation on a small run; `check_stock` passes.
- **Item 1:** a test that a limited read's ask returns to its need after a full chunk (a
  work counter); the deterministic coverage count.

## Decisions

Taken by agent judgment under the P2 delegation; to be summarized in a P2 decision log row on
approval.

1. **Dirty on change per column** (ADR 0031 decision 3), folding Phase 22's patch rule into it
   as its image-free case, as the plan asks.
2. **One facet index over several columns, one dirty set per column** (ADR 0031 decision 1).
   One shared dirty set would make every column recheck every other column's changes: the
   e-shop's `facet_global` (color) would recheck each price change's row.
3. **Bands as part of the index definition** (ADR 0031 decision 2), so the engine derives the
   band from the stored value and the band rule of decision 1 applies; the e-shop's `stock`
   band gives "in stock" without a client-maintained column.
4. **Disjunctive semantics** for every request (ADR 0032 decision 1): a column's counts
   exclude its own selection, the standard e-shop sidebar. A caller wanting conjunctive counts
   passes the selection as a residual of `facets` or a separate request.
5. **Exactness through `X = W ∪ ⋃ D`** (ADR 0032 decision 3), with no row fetched for clean
   candidates; the count's work is independent of the matched rows.
6. **The selectivity rule is one fraction of the bitmap cardinality bound** (ADR 0032
   decision 5), default 0.1, checked by the sweep's 1.25 × gate; no statistics (P3).
7. **`Scan::Bitmap` replaces `Scan::Index`**: one bitmap path for one or several conditions.
8. **The e-shop's facet operation gets the v2 shape in item 0**, emulated, so the pre runs
   measure the same logical work the post runs answer in one call.
9. **The fixed per-query cost is measured, not reduced** (open item; decision 14): it is
   the generic executor's (bind, definition clones, row-to-batch build, result columns), which
   Phase 25 (late materialization) and P3 (the query engine) rebuild; reducing it now would be
   done twice. Phase 24's own facet operation avoids the row build (counts come from bitmaps),
   so its gates do not depend on it. The guard is exit 5's history p50 ≤ 1.1 × pre and exit
   6's no-regression gates.
10. **No move of maintenance off the commit section** (Scope): the measurement the plan asks
    for is item 0's per-commit index work, and the phase reduces it.
11. **Suite `facets` without `eshop-analytics`**: no column-scan or aggregate code changes;
    the plan of Q1–Q3 is checked by a golden. It saves ≈ 16 minutes per run, which pays for a
    control run within the budget.
12. **Format generation bump** for the catalog record and the index file, refusing older
    databases (P2 decision D2), as Phases 22 and 23.
13. **Multi-column indexes and bands stay in Phase 24** (draft open question 1; coordinator,
    2026-11-18). Items 3–5 carry them (≈ 1 100 of the phase's ≈ 3 300 non-mechanical lines).
    The fallback, if the agent review finds the phase above L, is a Phase 24b with items 3–5
    and the stock band of exit 1; exits 3–5 then run over six single-column indexes.
14. **The fixed per-query cost is measured only, gated for no regression** (draft open
    question 2; coordinator, 2026-11-18). Decision D3 puts the query engine in P3, and Phase 25
    rebuilds the scan path, so removing the planner's definition clones or the ordered-index
    path's row build now would be thrown away. **Phase 23's paced history p50 miss (2.15 × pre
    service time, decision log row 18) stays open** until Phase 25 and P3; Phase 24 only keeps
    it from growing (exit 5's history p50 ≤ 1.1 × pre) and measures it (exit 6).
15. **`BITMAP_MAX_FRACTION` may be set by item 9 from the local sweep** (draft open question 3;
    coordinator, 2026-11-18). The default before data is 0.1. If item 9 changes it, the value
    and the sweep figures behind it are recorded in an implementation note and committed
    before the first post run (`p24-post-1`); it does not change after that. Exit 4's 1.25 ×
    gate is fixed now and is not moved.
16. **The e-shop facet v2 selection rates are accepted** (draft open question 4; coordinator,
    2026-11-18): in stock 50 %, one or two colors 30 %, two or three adjacent price bands 20 %,
    one size 15 %. They are **a benchmark choice, not derived from data**: they exist to
    exercise the disjunctive counts. Pre and post run the same shape, emulated in the client
    in the pre runs (item 0) and one engine call in the post runs (item 10).

## Open questions

None. The draft's four were decided by the coordinator on 2026-11-18 (decisions 13–16).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry `Work-Item: phase-24/<#>`. Each
item is meant to stay within about 500 changed lines, mechanical renames counted separately. A
review round after items 1–4, 5–7 and 8–10 (Phase 23 retro).

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 0 | Bench: e-shop facet v2 emulated, `facet rows fetched/op`, per-commit index work line; `lsm-reads` fixed-cost kinds and stage timings; `facet-sel` (forced paths); suite `facets`; runs `p24-pre-1..3` with kernels | Dry run of the suite; emulation-vs-oracle test; the lines in a developer-VM run; pre runs in the bucket | Phase 23 closed | Pending | |
| 1 | Carried lows and the flaky count: L1 (ask shrinks to the need after a full chunk), L2 (doc), L3 (`Arena::with` removed with its test line); deterministic coverage set in `lines_histories_match_the_model_on_every_storage` | Work-counter test for L1; coverage test deterministic (fixed master), master printed on failure; full DoD with and without `NEXDB_LSM_TINY` | — | Pending | |
| 2 | Dirty on change on today's single-column writer: the skip, the folded patch rule, `index_unchanged_skips` | Exit 1's unit tests; `check_rules` after each commit; full DoD | 1 | Pending | |
| 3 | Schema and format: `Bands`, `BitmapColumn`, `IndexKind::Bitmap { columns }`, `validate`, codec of kind 1, the format generation and refusals, `create_facet_index` (DDL only; the writer refuses more than one column until item 4) | Schema and codec tests, goldens, format-gate fixtures | 1 | Pending | |
| 4 | Per-position writer and root: `ColumnRoot`, `ColumnState`, build, apply (with item 2's rule per position), prune per position, per-position `dirty_inserts`; legacy reads on the single-column form | Writer and prune tests per position; facet DDL on every storage; full DoD | 2, 3 | Pending | |
| 5 | Index files and recovery for multi-column banded roots: body, X11, load, replay, settle | Round-trip proptest; reopen tests of exit 7; crash-loop smoke | 4 | Pending | |
| 6 | `Candidates`; `facet_counts_filtered` with rechecks and own writes; `bitmap_scan`, `bitmap_estimate`; `Reader` methods | Exit 3's property and counter tests on three storages; loom two-index model | 4 | Pending | |
| 7 | Model and crash loop: facet DDL and ops in histories, the crash loop's facet index | Exit 7's differential and campaign | 5, 6 | Pending | |
| 8 | Planner: condition extraction, `Scan::Bitmap` (replacing `Scan::Index`), the selectivity rule, residual, `explain`; no root capture on point and ordered plans | Exit 4's query tests; Q1–Q3 golden | 6 | Pending | |
| 9 | `nexdb_query::facets`: the three paths, `explain_facets`; `facet-sel` automatic choice; `BITMAP_MAX_FRACTION` from the local sweep (decision 15) | Path-equality property test; the sweep locally within 1.25 × at every selectivity; the fraction's value in an implementation note, committed before `p24-post-1` | 8 | Pending | |
| 10 | E-shop: `products_facets`, facet and facet_global as engine calls, `EMULATIONS` without `facet` | Post-equals-emulation test; `check_stock`; exit 5's deterministic line locally | 9, 7 | Pending | |
| 11 | Measurement: runs `p24-post-1..3` (plus a control if the kernel changed); `docs/experiments/phase-24-results.md` | Exits 1, 4, 5, 6 and 8 met, or the miss recorded and taken back to design | 10 | Pending | |

Size estimates (non-mechanical lines): 0 about 350; 1 about 120; 2 about 150; 3 about 350; 4
about 500; 5 about 300; 6 about 450; 7 about 350; 8 about 400; 9 about 350; 10 about 150. Item
3's `bitmap_column()` call sites and item 4's move of today's writer fields into `ColumnState`
are mechanical and counted separately. Every item that introduces a persisted form (3: the
record; 5: the file) lands its recovery rule and test in the same item.

## Implementation notes

None yet.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
