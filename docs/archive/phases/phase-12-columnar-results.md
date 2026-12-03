# Phase 12 — Columnar query results; V3 re-run

- **Status:** Implemented (2026-11-03; approved 2026-11-03, agent judgment; P1 delegated by the user 2026-11-02)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 12; P1 exit criterion 7 (the V3 part)
- **ADRs:** 0021 (columnar query results; accepted with this spec), which amends ADR-0009 for
  results only; relies on 0009 (batch type, `Dict`, logical `Column` equality) and 0010 (value
  order, float semantics), both accepted
- **RFC:** [0001](../rfcs/0001-storage-engine.md) section 8.7 (decision 1)
- **Inputs:** [P0 review](../p0-review.md), review decision 1 (V3 stays "falsified narrowly";
  building `ResultSet` as `Vec<Vec<Value>>` costs about 400 µs at 1 % on both paths);
  [Phase 7 results](../experiments/phase-7-results.md), V3 and its 7b/7c re-runs;
  [Phase 7 findings](../experiments/phase-7-findings.md) F2; specs of Phases 6, 7, 7b, 7c and 11
  (current read paths)
- **Size:** S

## Goal and exit criteria

`ResultSet` stops being a row vector. A query's result is a list of typed column batches (ADR
0009 `Column`, text possibly as `Dict` codes), built by the executor without a `Value` or a
`Vec` per row; rows are assembled only when a caller asks for them through a row view. The
reference evaluator produces the same kind of result, and results compare logically,
independent of batch boundaries and of text's physical form. V3 is then re-run with the
Phase 7 method and threshold.

Exit criteria:

1. **Columnar result type.** `rizzdb_core::query::ResultSet` holds output column metadata and
   `Vec<ResultBatch>`; a `ResultBatch` is a list of `Column`s of equal length without
   `row_ids`. There is no `Vec<Vec<Value>>` in the type. Invariants (checked by the
   constructors): every batch has one column per output column, of the output column's type;
   all columns of a batch have the same length; no batch is empty.
2. **No per-row work in the executor's output.** For a non-aggregate query, `exec.rs` builds
   the result by moving the scan's columns (when the selection is every scanned row, in scan
   order, and nothing is truncated) or by one typed gather per output column; it builds no
   `Value` and no `Vec<Value>` per output row. ORDER BY sorts a permutation with typed
   comparators; LIMIT truncates the permutation before the gather. Aggregates keep their
   kernels and emit typed output columns. Checked by code review against the named functions
   (`project`, `order_rows`, `aggregate`), by the zero-copy unit test (test plan U5), and by
   the `Trace` output counters asserted on both forced V3 lookup paths (test plan B1).
3. **Row view at the API boundary.** `ResultSet::rows()` iterates borrowed row views without
   allocating per row; `RowView::get(c)` builds one `Value`; `ResultSet::to_rows()` builds the
   former `Vec<Vec<Value>>` shape. Every caller in the workspace (bench, tests, model) uses
   these or the batches; none reads a removed field.
4. **Reference evaluator produces batches.** `rizzdb_model::query::evaluate` returns an
   `Expected` whose `result` is a `ResultSet` of batches of at most `REFERENCE_BATCH_ROWS` (3)
   rows with plain `Text` columns. The engine emits one batch (possibly `Dict` text), so the
   chunking exercises `ResultSet` iteration and equality across boundaries and physical forms
   on the expected side; it does not test engine batching. `matches` compares through the row
   view with the existing per-cell float tolerance and checks that both row iterators end
   together.
5. **Logical equality.** `ResultSet: PartialEq` is logical: same output columns, same number of
   rows, and equal values row by row in order (`Column` equality per cell), regardless of batch
   boundaries. Every existing `assert_eq!` on results keeps its meaning.
6. **No regression.** The definition-of-done commands pass; every differential, history,
   property and bench test passes in what it asserts; the ten-minute correctness run
   (`rizzdb-experiment correctness --rows 1000000 --seconds 600 --commit-rate 2000`,
   `release-checked`) reports 0 divergences (P1 exit criterion 8).
7. **V3 re-run recorded** (P1 exit criterion 7, V3 part) with the protocol in "V3 re-run":
   same command, parameters, categories, timing method and threshold as Phase 7; a baseline at
   the commit before this phase on the same machine, with count medians as the noise control;
   lookups and counts reported, plus the client row-assembly cost (`to_rows()`); verdict
   stated whatever it is. The phase passes on the recorded measurement, not on a confirmed V3;
   a still-falsified V3 becomes a joint-review item.

## Scope

In:

- `ResultBatch`, the new `ResultSet`, the row view, `Column::gather` and `Column::data_type`
  (`rizzdb-core`).
- Result construction in the executor: projection, ORDER BY, LIMIT, aggregate output
  (`rizzdb-query/src/exec.rs`, a typed comparator in `kernels.rs`).
- The reference evaluator's output and `matches` (`tests/model/src/query.rs`).
- Migration of every caller (`rizzdb-bench`, `rizzdb-query` tests, `rizzdb-model`).
- The V3 harness additions (reported-only figures) and the re-run; results in
  `docs/archive/experiments/phase-7-results.md`.

Out:

- **Scan batches and the `Reader` trait**: unchanged. Scans keep returning `Batch` with
  `row_ids` (ADR-0009, as amended by ADR-0021: results only). No change in `rizzdb-txn` or
  `rizzdb-column`.
- **Streaming results**: a `Vec`, not a stream (ADR-0021: the stream comes with the wire
  protocol).
- **Arrow**: no dependency; the mapping stays mechanical (ADR-0009).
- **Aggregation internals**: grouping, accumulation and the group-key sort are unchanged; only
  their output becomes columnar.
- **Row-store scan input** (`rows_to_batch`): unchanged; it builds the scan batch, not the
  result.
- **Re-running V1, V2, V4**: Phase 17 (P1 exit criterion 7). V1's result has at most 1 000
  rows, so this phase does not move it.

## References studied

- **DataFusion** (`refs/datafusion`): `physical-plan/src/execution_plan.rs` and `common.rs`,
  `collect` returns `Vec<RecordBatch>` — the shape adopted here (column metadata once, then
  batches). `physical-plan/src/sorts/sort.rs`, `sort_batch`: `lexsort_to_indices(columns,
  fetch)` then `take_arrays` — sort a permutation with the limit applied, then gather once;
  adopted for ORDER BY / LIMIT.
- **DuckDB** (`refs/duckdb`): `src/include/duckdb/main/query_result.hpp` (a result is a
  collection of chunks) and `src/include/duckdb/common/types/column/column_data_collection.hpp`
  (`GetValue(column, index)`, `GetRows()` materializing rows on request) — the row view at the
  boundary: values built per cell when asked, rows only when the caller wants rows.

## Design

### Types and interfaces

`rizzdb-core/src/batch.rs` (beside `Batch`):

```rust
impl Column {
    /// The column's logical type (`Dict` is `Text`).
    pub fn data_type(&self) -> DataType;

    /// A new column with the values at `rows`, in that order (repeats allowed). Typed copy:
    /// `Int64`/`Float64`/`Bool` copy values, `Text`/`Json` clone `Arc`s, `Dict` gathers codes
    /// and shares `dict` (the `Arc`), with `extra`/`extra_codes` cloned. Logically equal to
    /// pushing `self.get(r)` for each `r`. Known cost: O(distinct extras) per gather of a
    /// `Dict` column (the extras are cloned whole, also when `rows` uses none of them); extras
    /// are rare (text outside the segment dictionary: delta and own-write rows).
    ///
    /// # Panics
    /// If an index is out of bounds.
    pub fn gather(&self, rows: &[usize]) -> Column;
}

/// Rows of a query result, stored by column (ADR-0021). Unlike `Batch`, it has no `row_ids`:
/// projections and aggregates have no row identity.
///
/// Invariant: at least one column; all columns have the same length.
#[derive(Clone, Debug)]
pub struct ResultBatch {
    columns: Vec<Column>,
}

impl ResultBatch {
    /// # Panics
    /// If `columns` is empty or the lengths differ.
    pub fn new(columns: Vec<Column>) -> Self;
    /// Number of rows.
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn columns(&self) -> &[Column];
    pub fn column(&self, i: usize) -> &Column;
    pub fn into_columns(self) -> Vec<Column>;
}
```

`rizzdb-core/src/query.rs` (replacing the current `ResultSet`):

```rust
/// A query result: named, typed output columns and the rows in the defined output order,
/// stored as column batches (ADR-0021). Equality is logical (see `PartialEq`).
///
/// Invariants: every batch has `columns.len()` columns, column `i` of type `columns[i].1`;
/// no batch is empty (an empty result has no batches).
#[derive(Clone, Debug)]
pub struct ResultSet {
    columns: Vec<(String, DataType)>,
    batches: Vec<ResultBatch>,
}

impl ResultSet {
    /// Drops empty batches.
    ///
    /// # Panics
    /// If a batch's column count or a column's type does not match `columns`.
    pub fn new(columns: Vec<(String, DataType)>, batches: Vec<ResultBatch>) -> Self;
    /// One batch built with `Column::push` (plain `Text`); for tests and small results.
    ///
    /// # Panics
    /// As `new`, or if a value does not fit its column's type.
    pub fn from_rows(columns: Vec<(String, DataType)>, rows: Vec<Vec<Value>>) -> Self;
    pub fn columns(&self) -> &[(String, DataType)];
    pub fn batches(&self) -> &[ResultBatch];
    pub fn into_batches(self) -> Vec<ResultBatch>;
    /// Total rows over all batches.
    pub fn row_count(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    /// Borrowed row views in output order (no allocation per row).
    pub fn rows(&self) -> Rows<'_>;
    /// Every row as values: the P0 shape, one `Vec` per row (the API-boundary cost).
    pub fn to_rows(&self) -> Vec<Vec<Value>>;
}

/// One row of a result, borrowed.
#[derive(Clone, Copy, Debug)]
pub struct RowView<'a> { batch: &'a ResultBatch, index: usize }

impl<'a> RowView<'a> {
    /// Number of values (output columns).
    pub fn len(&self) -> usize;
    /// The value of output column `c` (one `Value`; text and JSON clone an `Arc`).
    pub fn get(&self, c: usize) -> Value;
    /// The row's values.
    pub fn to_vec(&self) -> Vec<Value>;
}

/// Iterator over a result's rows, batch by batch (`ExactSizeIterator`).
pub struct Rows<'a> { /* batches, batch position, row position, remaining */ }
impl<'a> Iterator for Rows<'a> { type Item = RowView<'a>; /* … */ }

impl PartialEq for ResultSet { /* logical, below */ }
impl Eq for ResultSet {}

/// Logical rows, not batches: the column metadata, `row_count()`, then the first 20 rows as
/// value lists and `… (N more rows)` (so `assert_eq!` failures read like P0's row results).
impl fmt::Debug for ResultSet { /* … */ }
```

`rizzdb-query/src/exec.rs`, `Trace` gains two fields (still `Copy`), a test-visible signal of
the zero-copy path:

```rust
pub struct Trace {
    pub path: AccessPath,
    pub fallback: bool,
    /// Output columns moved out of the scan or aggregate batch without a copy.
    pub moved_columns: u32,
    /// Output columns produced by `Column::gather`.
    pub gathered_columns: u32,
}
```

`moved_columns + gathered_columns` equals the number of output columns for a non-empty
result and is 0 for an empty one (aggregate output columns built by the kernels count as moved
when the group permutation is the identity, else as gathered).

Exports: `rizzdb_core::ResultBatch` (from `batch`), `rizzdb_core::query::{ResultSet, RowView,
Rows}`. The doc comments of `ResultSet` and `execute` reference Invariant 1 (snapshot
equivalence is stated over the logical result, which this type's equality defines).

**Equality.** `a == b` iff `a.columns == b.columns`, `a.row_count() == b.row_count()`, and for
every logical row `r` and column `c`, `a`'s value equals `b`'s (per `Column` equality: valid
flags equal, valid values equal; `Dict` equals `Text` with the same strings). Fast path: when
both have the same sequence of batch lengths, compare batch columns with `Column::eq`;
otherwise walk both row views in lockstep and compare `get(c)`. Float values compare as
`Value` (`F64`: NaN equals NaN, −0.0 equals 0.0, ADR-0010), as today.

**Row-view cost.** `rows()` and `RowView` are two words per step, no allocation. `get` costs
one `Value` construction: a copy for `Int64`/`Float64`/`Bool`, an `Arc` clone (one atomic
increment) for `Text`/`Json`, a dictionary index plus an `Arc` clone for `Dict`. `to_vec`
adds one `Vec` allocation per row; `to_rows` is exactly the P0 result-building cost, paid only
by callers that want rows (the V3 re-run measures it, "Reported only"). Random access by
logical row is not offered: callers iterate, or index a batch.

**Public API changes.**

| Crate | Change | Callers |
| --- | --- | --- |
| `rizzdb-core` | `ResultSet` fields private; `rows: Vec<Vec<Value>>` replaced by batches; new `ResultBatch`, `RowView`, `Rows`, `Column::gather`, `Column::data_type` | all below |
| `rizzdb-query` | Signatures of `execute`, `execute_traced`, `run`, `explain`, `plan`, `Reader` unchanged; results are columnar (one batch per non-empty result in P1, not guaranteed) | — |
| `rizzdb-query` | `Trace` gains `moved_columns`, `gathered_columns` (struct literals in tests, if any, add them) | `rizzdb-bench` V3 test |
| `rizzdb-model` | `Expected { result: ResultSet, tolerance }` keeps its shape; `result` is batched; `tolerance` stays indexed by logical row and column; the doc comment of `tolerance` (`tests/model/src/query.rs:17`, "same shape as `result.rows`") becomes "one entry per logical row of `result`, one per output column" | `history.rs` (`result_matches`, unchanged) |
| `rizzdb-bench` | `crash.rs` (aggregate check), `experiments.rs` (V3 category shares), `workload.rs` (aggregate and facet observations) read through `rows()` | — |
| tests | `rizzdb-query/tests/query.rs` (3 reads of `.rows`), `tests/model/src/query.rs` unit tests (read `to_rows()`; `result.columns` → `columns()`) | — |

Consumers must not rely on batch boundaries: the engine emits one batch per non-empty result
today (the scan is one batch), the reference emits batches of at most 3 rows.

### Data formats

In memory only; nothing is persisted. A result `Dict` column shares the scanned segment's
dictionary `Arc`, so a result held after a compaction swap keeps that dictionary (not the
segment) alive; its size is the number of distinct values, which is acceptable for an owned
result.

### Algorithms

`run(reader, plan)` in `exec.rs`, after this phase:

1. **Scan** (unchanged): `scan(reader, plan) -> Batch` with `row_ids`, columns in
   `plan.needed` order.
2. **Filter** (unchanged): `select(plan.residual, &batch, &layout) -> Vec<usize>`, ascending
   positions where the filter is `TRUE`.
3. Non-aggregate queries: `project(batch, layout, select, order_by, limit, sel) ->
   Option<ResultBatch>`:
   1. `order = order_rows(&batch, &output_columns, &order_by, sel)`: if `order_by` is empty,
      `sel` unchanged; else a **stable** sort of `sel` by the sort keys (output position `k`
      → batch column `layout.column(select[k])`), comparing with `kernels::cmp_slots`.
   2. `order.truncate(limit)` if a limit is set.
   3. If `order` is empty: no batch. Else if `order.len() == batch.len()` and `order[i] == i`
      for every `i` (identity): move each output column out of `batch.columns` (`mem::take`
      by its layout position; `select` has no duplicates, `bind` rejects them) — no copy.
      Otherwise `column.gather(&order)` per output column.
   4. `ResultBatch::new(columns)`; the `Trace` counters record moved and gathered columns.

   **Assumption (pushdown exactness):** the identity case is what makes the V3 lookups
   zero-copy. On the index path the planner drops the exact `=` conjunct (Phase 7c), so `sel`
   is every scanned row. On the column path the residual keeps the conjunct, and every row
   passes it only because the pushed-down `ValueRange` is exact for `=` (the scan returns only
   matching non-NULL rows; Phase 4/7b `ValueRange::matches` on the merged rows). If pushdown
   ever becomes a superset filter (zone maps only), the column path gathers instead, still
   correctly; B1 would then fail and flag the cost change.
4. Aggregate queries: `aggregate(plan, &batch, &sel) -> Option<ResultBatch>`:
   1. Grouping, counts, `accumulate`, MIN/MAX: unchanged kernels.
   2. Output columns, one per output position, each with one slot per group: group key
      column `k` built by `Column::push(&keys[g][k])` (`keys` is per group, not per row);
      `COUNT` as `ColumnVec::Int64` from the counts; `SUM`/`AVG` typed from `Sums` (the same
      `Value`-level rules as today: NULL when `non_null == 0`, overflow → `NumericOverflow`);
      MIN/MAX by `push` of the chosen value.
   3. `perm`: group indices sorted by key (`Vec<Value>` order, unchanged rule), then stable by
      `order_by` with `cmp_slots` on the output columns; truncate to `limit`; gather every
      output column by `perm` (identity → move). Without `GROUP BY` there is exactly one group,
      as today.
5. `ResultSet::new(q.output.clone(), batch.into_iter().collect())`.

**Typed comparator** (`kernels.rs`):

```rust
/// Compares slot `i` with slot `j` of one column in the total value order (NULL first),
/// equal to `col.get(i).cmp(&col.get(j))` without building values.
pub(crate) fn cmp_slots(col: &Column, i: usize, j: usize) -> Ordering;
```

Validity first: if either slot is NULL, the result follows from the validity flags alone (both
NULL → `Equal`, NULL < any value) and no code or value of a NULL slot is read (a NULL slot's
code is unspecified, possibly out of range, `Dict` doc). Then `Int64` by `i64`; `Float64` by
`F64::cmp` (ADR-0010 total order); `Bool` by `bool`; `Text` by `str`; `Dict`: if both codes
are below `dict.len()` compare codes, else compare `d.string(a)` with `d.string(b)`. `Json`
never reaches it (`bind` rejects ORDER BY on JSON). `Desc` reverses the result, so NULL sorts
last, as today.

Code comparison relies on the `Dict` type invariant that `dict` is sorted and distinct, not on
a recheck: `Dict` fields are private except `dict`/`codes`, every `Dict` is built through
`Dict::new`, which `debug_assert`s the invariant, and no code assigns `dict` afterwards. The
producers: segment dictionaries (`rizzdb-column/src/segment.rs`, "the sorted dictionary of
column `c`", built sorted at segment build), the delta and generation paths reusing a
segment's `dict` (`rizzdb-column/src/delta.rs`), the index fetch reusing the projection's
(`rizzdb-txn/src/index.rs`), and empty dictionaries (`rizzdb-txn/src/columnar.rs`,
`delta.rs`). `cmp_typed` already relies on the same invariant for `=`/`<` filters. U6 runs in
debug builds, so an unsorted producer fails there.

**`execute_traced`**: unchanged (row-path fallback on `NotCovered` for automatic plans).

**Reference evaluator** (`tests/model/src/query.rs`): evaluation stays row at a time and
independent of the engine's kernels. After ORDER BY and LIMIT, the output rows are split into
consecutive chunks of at most `REFERENCE_BATCH_ROWS = 3` rows; each chunk becomes a
`ResultBatch` of `Column::empty(t)` columns filled with `Column::push` (plain `Text`);
`ResultSet::new(q.output.clone(), batches)`. `tolerance` is unchanged (`Vec<Vec<f64>>` by
logical row). The chunking tests the expected side's `ResultSet` iteration and equality
across boundaries (the engine emits one batch); ties under ORDER BY + LIMIT are covered as
today by the history generator's queries, not by the chunking. `matches(expected, actual)`:
same `columns()` and `row_count()`, then the two row views in lockstep, counting iterated
rows and asserting both iterators end together (a `Rows` length bug cannot hide behind
`row_count()`), cell rule unchanged (exact when the tolerance is 0, any float when
infinite, else `|x − y| ≤ tol` with a finite expected value). Error messages keep naming the
logical row and column.

### Concurrency

No new concurrency. A `ResultSet` is an owned value (`Send + Sync`: `Arc`s and `Vec`s), built
after the scan returned, under no lock; it outlives the transaction. The read paths' locking
and publication rules (Phase 11, ADR-0016, ADR-0019) are untouched.

### V3 re-run

**Method (unchanged from Phase 7 / 7c):** `rizzdb-experiment v3` with defaults (`--rows
1000000 --seed 1`), `release` profile, `SimVfs`; `setup` loads the table, builds the
projection (`id, category, value`) and the index on `category`, compacts and collects; one
pinned read-only view at `visible_ts`; categories chosen by measured counts closest to 5 %,
1 %, 0.5 %, 0.1 %; per category a lookup (`category = c` selecting `id, category, value`) and
a count (`COUNT(*)` with the same filter), each forced to the index and to the column path,
equality of both results asserted first, then 2 warm-up pairs and 9 interleaved pairs, medians.
A timed call is `execute(&view, &query)` including dropping its result, as before; the result
is now columnar, which is the change being measured. The reported-only dirty variant (1 %
category after 5 % of rows updated, before and after GC) stays.

**Threshold (unchanged):** confirmed iff index ≥ 10× faster than column at every category with
selectivity ≤ 1 %, for lookups and for counts (the Phase 7 rule as applied in the 7c verdict).

**Baseline.** The engine changed in Phases 8–11 (delta log, persistent index roots, read
guard) and the 7c figures come from another session. So the re-run measures both builds in the
same session on the same machine, and the two builds differ only by this phase:

- **before** = `S`, the parent of item 1's first commit (row results, the state at Phase 11
  close);
- **after** = the commit with item 4's harness change (not the later results commit). If
  `git log S..after` contains only commits with a `Work-Item: phase-12/*` trailer, it is used
  as is; otherwise (another phase's commits landed in between on `main`) the run uses a
  local branch from `S` with the `phase-12/*` commits cherry-picked in order (`git log
  --grep 'Work-Item: phase-12/' --reverse S..after`), and the results name that branch's head
  and the commits it contains.

Each build lives in its own worktree with its own target directory. Three runs of each,
alternating before/after, nothing else running. Per category and figure, the verdict uses the
median of the three per-run speedups; all runs are reported.

**Noise control.** Count queries return one row, so this phase does not change their cost.
For every category, the before and after count medians (index and column, median of the three
runs) must agree within ±10 %. If any does not, the session is too noisy: the six runs are
discarded and repeated (up to three sessions; all sessions are reported, and if none passes
the run is recorded as inconclusive with the figures).

**Harness additions (item 4).** `V3Point` gains, per path, the lookup's `Trace` (one
`execute_traced` call per path after the equality check, outside the timing) and the result
row count; for every category at ≤ 1 %, a `to_rows()` median (9 calls on one pre-built result
per path, after the timed pairs). The timed calls stay `execute(&view, &query)` as in Phase 7.

**Reported (in `docs/archive/experiments/phase-7-results.md`, new section "Phase 12 re-run", and a new
column of the verdict table for V3; V1, V2, V4 "not re-run"):**

- per category: selectivity, result rows, lookup index / column medians and speedup, count
  index / column medians and speedup, before and after;
- per category at ≤ 1 % (after only): `to_rows()` on the index and on the column result, and
  the lookup speedup with it included (`(column + to_rows_column) / (index + to_rows_index)`),
  beside the official figure;
- the noise-control comparison of count medians;
- the index counters line (candidates, rechecked, projection fetches, store fetches) and the
  lookup traces (moved / gathered columns);
- reported only: the dirty variant;
- verdict, stating that the official figure excludes client row assembly (ADR-0021: rows are
  assembled only at an API boundary that needs them), and the remaining gap if V3 is still
  falsified; a still-falsified V3 is named as an item for the P1 joint review (Phase 7
  findings F2 gets a "Phase 12 update" line).

Expectation (not a criterion): at 1 % the 7c split was about 355 µs to find and fetch rows
through the index and 400 µs to build the result; with the result built by moving columns,
the index lookup should drop by most of the 400 µs and the column path by the same absolute
amount, which would move 8.2× above 10× if the Phase 8–11 read paths kept their cost.

## Test plan

| # | Test | Kind | Proves |
| --- | --- | --- | --- |
| U1 | `Column::gather` equals pushing `get(r)` for random `rows` (repeats, empty) over every variant, with NULLs, `Dict` with extras; `Dict` result shares `dict` (`Arc::ptr_eq`) | proptest (`rizzdb-core`) | EC 2 |
| U2 | `Column::data_type` for every variant; `ResultBatch::new` panics on no columns and on unequal lengths; `ResultSet::new` drops empty batches, panics on wrong column count and type | unit | EC 1 |
| U3 | `Debug` prints logical rows, truncated after 20 with the remaining count. Logical equality: the same rows split at two random sets of boundaries are equal; one changed cell, one extra row or different column names are unequal; `Dict` vs `Text` with the same strings equal; NULL slots with different payloads equal; both the fast and the lockstep path are hit | proptest | EC 5 |
| U4 | Row view: `rows()` yields `row_count()` views with `ExactSizeIterator` length; `to_rows()` of `from_rows(c, r)` is `r`; `RowView::get` across batch boundaries | proptest | EC 3 |
| U5 | `project` zero-copy path: for an identity selection without ORDER BY/LIMIT, the output `Int64` column's buffer is the scan column's (`as_ptr` equal); with a filter, ORDER BY or LIMIT the output equals the gather of the expected permutation | unit (`exec.rs`) | EC 2 |
| U6 | `cmp_slots` equals `Value::cmp` of `get` for random columns of every orderable variant (NaN, ±0.0, ±inf, NULL, `Dict` codes and extras), including NULL slots whose code is out of range (`u32::MAX`) and a `Dict` over an empty dictionary (extras only) | proptest (`kernels.rs`) | EC 2 |
| D1 | Existing `rizzdb-query/tests/query.rs` (`check_all_paths`: every path vs the reference) and `differential.rs` (forced and automatic paths vs the row path, every path vs the reference, with maintenance, swaps, rebuilds, GC) — unchanged assertions, now comparing single-batch engine results with 3-row reference batches | differential | EC 4, 5, Invariant 1 |
| D2 | New `reference_batches_cross_boundaries` (`tests/model/src/query.rs`): a 7-row result has batches of 3, 3, 1 rows and `matches` an engine-shaped single batch of the same rows; it fails on one changed cell in the last batch. `matches` counts the rows it iterates on both sides and asserts both iterators end together (defensive: the constructors make a mismatch with `row_count()` impossible, and U4 proves the `Rows` length) | unit | EC 4 |
| D3 | History runs with `Op::Query` (`rizzdb-query/tests/differential.rs`, through the `rizzdb-txn` test harness's query hook) via `result_matches`, unchanged | differential | EC 4, 6 |
| B1 | `rizzdb-bench` tests (`experiments.rs` V3 at 3 000 rows, `correctness.rs`, `crash_loop.rs`) unchanged in what they assert; the V3 test additionally asserts, for every category, that both forced lookup traces have `moved_columns == 3` and `gathered_columns == 0` (the zero-copy path under the pushdown-exactness assumption) | integration | EC 3, 6 |
| R1 | Ten-minute correctness run, `release-checked`, 0 divergences | long run | EC 6 |
| M1 | V3 re-run protocol | measurement | EC 7 |

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **Own `ResultBatch` type, not `Batch` with empty `row_ids`.** `Batch::len()` and every scan
   consumer rely on one `RowId` per row; a separate type keeps that invariant for scans and
   makes "results have no row identity" (ADR-0021) a type fact.
2. **`Vec<ResultBatch>`, no stream** (ADR-0021): the executor produces one batch today; a
   stream needs the wire protocol's flow control.
3. **No guaranteed batch size.** The engine emits one batch per non-empty result; re-chunking
   would cost a copy for no consumer. Callers must not depend on boundaries; the reference's
   3-row chunks enforce that in every differential test.
4. **No empty batches; an empty result has none.** One representation of "no rows"; column
   types live in the metadata.
5. **Private fields and checked constructors that panic.** A shape mismatch is a programming
   error, not a query error; the metadata cannot drift from the batches.
6. **Logical `PartialEq` on `ResultSet`** rather than a separate comparison function: the bench
   and differential tests compare results with `assert_eq!` and keep working unchanged;
   ADR-0009's logical `Column` equality already ignores physical text form.
7. **Borrowed row view with per-cell `Value`s and an explicit `to_rows()`**, no `Index` impl
   and no random access by logical row: the cost of rows stays visible at the call site.
8. **Move when the selection is the identity, gather otherwise; LIMIT before the gather**
   (DataFusion `sort_batch` with `fetch`): the common lookup (an exact index scan or a pushed
   down column scan whose residual keeps every row) copies nothing.
9. **Typed slot comparator for ORDER BY** with codes compared directly inside the sorted
   dictionary; extras by string. Same order as `Value::cmp`, proven by U6.
10. **Aggregation internals unchanged** (group keys stay `Vec<Value>` per group, the group sort
    stays): aggregate results are per group, not per row, and V1/V3 do not depend on them; a
    typed group-key path is later work if a measurement asks for it.
11. **The reference keeps evaluating row at a time** and only packs its output into batches,
    using `Column::push` from `rizzdb-core` (a shared but trivial dependency; the shared
    `Column` equality is covered by U3 and the existing `batch.rs` tests).
12. **Scans, the `Reader` trait, `rizzdb-txn` and `rizzdb-column` unchanged**: the measured cost
    is in result building, and keeping the phase out of the read paths keeps it size S.
13. **Result `Dict` columns share the segment dictionary** (retention of one dictionary per
    held result is accepted; see Data formats).
14. **V3 baseline re-measured** at the pre-phase commit on the same machine, three alternating
    runs each, verdict on the median speedup; method and threshold unchanged and applied to
    lookups and counts. "After" differs from "before" only by `phase-12/*` commits
    (cherry-picked branch if needed), and the count medians, which this phase does not touch,
    must agree within ±10 % or the session is repeated (agent review 1, findings 1 and 2).
15. **Results recorded in `phase-7-results.md`** beside the 7b and 7c re-runs, so V3's history
    stays on one page; P1 exit criterion 7's remaining parts (V1, V2, V4, and V3 again) run in
    Phase 17.
16. **The official V3 figure excludes client row assembly** (ADR-0021); `to_rows()` on both
    paths and the speedup including it are reported beside it, so the reader sees both
    (review 1, finding 3). A still-falsified V3 is a joint-review item, not a phase blocker.
17. **`Trace` carries moved/gathered column counts** as the test-visible zero-copy signal,
    rather than a global debug counter: it is per query, needs no synchronization and is
    already returned by `execute_traced` (review 1, finding 4).
18. **`cmp_slots` relies on the `Dict` sorted-dictionary invariant** instead of rechecking
    once per column: every producer goes through `Dict::new` (debug-asserted) and
    `cmp_typed` already relies on it; U6 runs in debug builds (review 1, finding 5).
19. **Logical `Debug` for `ResultSet`** (20 rows, then a count), so test failures stay
    readable (review 1, finding 6).

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-12/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Core result types: `Column::gather`, `Column::data_type`, `ResultBatch`, new `ResultSet` (private fields, `new`, `from_rows`, accessors, `rows()`/`RowView`/`Rows`, `to_rows`, logical `PartialEq`, logical `Debug`); exports. Mechanical migration so the workspace builds: `exec.rs` returns `ResultSet::from_rows` of its current rows (behavior-equal, temporary), the reference returns `from_rows`, `matches` (lockstep with the end-together check) and every caller read through `rows()`/`to_rows()`/`columns()`; the `tolerance` doc comment. Tests U1–U4 | EC 1, 3, 5; all existing tests pass | — | Reviewed | 886f9d5, 28b03ee |
| 2 | Columnar execution in `exec.rs`/`kernels.rs`: `project` (move or gather), `order_rows` with `cmp_slots`, LIMIT before gather, columnar `aggregate` output; no `Vec<Value>` per output row; `Trace::moved_columns`/`gathered_columns`. Tests U5, U6; D1 and D3 pass | EC 2; D1, D3 | 1 | Reviewed | c2e250a, 28b03ee |
| 3 | Reference evaluator packs output into 3-row batches (`REFERENCE_BATCH_ROWS`); test D2 | EC 4 | 1 | Reviewed | 834a149, 28b03ee |
| 4 | V3 harness: per-path lookup `Trace`s and result row counts in `V3Point`, `to_rows()` medians on both paths for every category at ≤ 1 %, the B1 trace assertions; then the measurement from a separate commit: before/after worktrees (cherry-picked branch if needed), three alternating runs, count-median noise control; ten-minute correctness run (R1); "Phase 12 re-run" section and V3 verdict column in `docs/archive/experiments/phase-7-results.md`; F2 update in `phase-7-findings.md`; ADR-0009 amendment note pointing to ADR-0021 (accepted with this spec) | EC 6, 7; B1 | 2, 3 | Reviewed | a8ea3e4 (harness), 428d1f5 (results), item 4 review commit (after 428d1f5) |

**Order:** 2 and 3 are file-disjoint (`rizzdb-query/src` vs `tests/model/src/query.rs`), but
both commit to `main`; they run sequentially in one working tree, or in parallel only in
separate worktrees. The review gate reviews them in table order. Item 4's harness commit is
the "after" build of the V3 re-run; its results commit comes after the measurement.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

**Review order.** Items 2 and 3 were implemented before item 1 was reviewed: under the P1
delegation, items 1–3 were reviewed together as one batch (agent code review of
886f9d5..834a149) instead of one item at a time. The implementation commits did not update
this table or these notes; the review commit does (review log, finding 1).

**Item 1** (decided by agent judgment (delegated 2026-11-02)):

- `RowView` has a hand-written `Debug` printing its values (a derived one would print the
  whole batch) and an `is_empty` (clippy `len_without_is_empty`); `Rows` is `Clone` without
  `Debug`.
- `ResultSet::from_rows` also asserts that each row has one value per output column (a silent
  `zip` truncation would hide a shape bug).
- Random test columns live in a shared `#[cfg(test)]` module, `rizzdb_core::batch::testing`,
  used by the batch and the result tests.

**Item 2** (decided by agent judgment (delegated 2026-11-02)):

- `project` and `aggregate` take the bound query and the layout instead of the plan (the
  Algorithms sketch), so U5 runs them on a hand-built batch without a reader. The counters
  travel in a private `Moves` through a private `run_counted`; `run` keeps its signature.
- LIMIT alone (a strict prefix) gathers: the identity test is the spec's
  (`order.len() == batch.len()`), so a prefix is not moved.
- `cmp_slots` also orders `Json` like `Value` (unreachable through `bind`), so the comparator
  is total over every variant.
- `proptest` (already a workspace dependency) is a dev-dependency of `rizzdb-query`, for U6.

**Item 3** (decided by agent judgment (delegated 2026-11-02)):

- `REFERENCE_BATCH_ROWS` is a public constant of `rizzdb_model::query` so tests and docs can
  name it; the chunking helper stays private.

**Item 4, harness** (decided by agent judgment (delegated 2026-11-02)):

- "Categories at ≤ 1 %" are the categories chosen for the 1 %, 0.5 % and 0.1 % targets (at 1M
  rows, seed 1, their measured shares are below 1 %; at 3 000 rows the 1 % one measures exactly
  1.000 %), so the B1 test sees `to_rows` on the same three categories as the measurement.
- A timed `to_rows()` call includes dropping the rows (as a timed `execute` includes dropping
  its result), behind `std::hint::black_box`.
- The traced lookups run after the timed pairs and before `to_rows`; their four index-path
  calls add to the index counters line (the 7c line's 48 projection fetches become 52).
- B1 also asserts the traces' `path` (forced, no fallback) and equal, non-empty result row
  counts on both paths.

**Item 4, measurement** (decided by agent judgment (delegated 2026-11-02)):

- `git log 514d209..main` also holds 1b407b9 (`Work-Item: phase-11/review`, a stress-test fix),
  so "after" is the local branch `phase12-v3-after` (head 53aa93a, not pushed): 514d209 plus
  886f9d5, c2e250a, 834a149, 28b03ee, a8ea3e4 cherry-picked in order. Both builds in
  `release`, separate worktrees and target directories.
- The noise control passed in the first session (count medians within −3.6 … +0.4 %), so one
  session of six runs is recorded.
- Official verdict **confirmed** (13.5× at 0.97 %); with `to_rows()` the 0.97 % lookup is 7.4×.
  The spec makes only a still-falsified V3 a joint-review item; the gap between the two
  figures is flagged for the P1 joint review anyway, since it decides what V3 means.
- The R1 run and the crash loop ran on `main` at a8ea3e4 (the harness commit; evidence as
  stated in the results: the run script's `git rev-parse` output and the `/usr/bin/time`
  command line; the crash log itself records neither). Later runs record `git rev-parse HEAD`
  and the command in each log.
- After the item 4 review (finding 1), a second session ran the 7c build 846e95f against
  before, three alternating runs each: 846e95f reproduces 7c (8.1× at 0.97 %, dirty 4.4×),
  before gives 5.7× and 1.1×, so the slowdown is Phase 8–11 code, not the machine; the
  causing change is not bisected (Phase 17).

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 The V3 baseline could differ from "after" by other phases' commits, and "after" was the results commit | "After" is item 4's harness commit; `S..after` must contain only `phase-12/*` commits, else a cherry-picked branch (V3 re-run, "Baseline"; decision 14) |
| spec | agent review 1 | 2 No noise control between the before and after sessions; outcome if V3 stays falsified unstated | Count medians (unchanged by this phase) must agree within ±10 %, else the session is repeated; a still-falsified V3 is a joint-review item (EC 7, "Noise control") |
| spec | agent review 1 | 3 The official figure hides the row-assembly cost that ADR-0021 moves to the client | `to_rows()` on both paths for every category ≤ 1 % and the speedup including it reported beside the official figure; verdict states the exclusion (decision 16) |
| spec | agent review 1 | 4 The zero-copy path is only unit-tested; nothing shows the V3 lookups take it; pushdown exactness is implicit | `Trace::moved_columns`/`gathered_columns`, asserted on both forced lookup paths in the 3 000-row V3 test (B1); pushdown exactness stated as an assumption (Algorithms; decision 17) |
| spec | agent review 1 | 5 `cmp_slots` could read a NULL slot's unspecified code; sorted-dictionary assumption uncited | Validity checked before any code; U6 adds out-of-range NULL codes and an empty dictionary; producers cited, invariant relied on (decision 18) |
| spec | agent review 1 | 6 Derived `Debug` prints batches, making `assert_eq!` failures unreadable | Custom logical `Debug`, truncated after 20 rows (Types; U3; decision 19) |
| spec | agent review 1 | 7 `matches` could accept results whose iterators end at different points | Lockstep walk counts iterated rows and asserts both end together (Algorithms; D2) |
| spec | agent review 1 | 8 The reference's 3-row chunking was presented as testing engine batching | Restated: it tests `ResultSet` iteration and equality on the expected side; ties under ORDER BY + LIMIT are covered by the history generator (EC 4, Algorithms) |
| spec | agent review 1 | 9 Item 3 duplicated item 1's `matches` change; items 2 and 3 "in parallel" on `main` unsafe; ADR-0021 acceptance placement | Item 3 narrowed to chunking and D2; 2 and 3 sequential or in separate worktrees; ADR-0021 accepted with this spec, item 4 keeps only the ADR-0009 note (Work items) |
| spec | agent review 1 | 10 API table missed the `tolerance` doc comment (`tests/model/src/query.rs:17`) | Added to the API table and item 1 |
| spec | agent review 1 | 11 `Column::gather` clones `Dict` extras whole | Documented as a known O(distinct extras) cost (Types) |
| 1–3 | agent code review | 1 (note) Spec bookkeeping: the implementation commits left items 1–3 `Pending` without commits and did not copy their agent-judgment decisions into Implementation notes; items 2–3 were implemented before item 1 was reviewed | Fixed in 28b03ee: statuses and commits recorded, decisions copied to Implementation notes, the batched review recorded there |
| 2 | agent code review | 2 (low) U5 had no aggregate whose input is all NULL: NULL SUM/AVG output under ORDER BY untested (`crates/rizzdb-query/src/exec.rs`, `aggregate_output_moves_or_gathers`) | Fixed in 28b03ee: `f` is NULL in the only `zz` row; GROUP BY cat ORDER BY `sum(f)` and `avg(f)`, asc (NULL first) and desc (NULL last) |
| 3 | agent code review | 3 (low) `batched` zipped each row with the columns, so a too-short or too-long reference row was silently truncated or padded short (`tests/model/src/query.rs:246`) | Fixed in 28b03ee: asserts each row's width equals the column count |
| 1 | agent code review | 4 (low) U3's changed cell turned a text value into NULL only, never into another string, so equality's string comparison was not tested (`crates/rizzdb-core/src/query.rs:1066-1078`) | Fixed in 28b03ee: `Int64` and `Text` cells change `k` to `k ^ 1` (always another value); floats keep `Some → None` (−0.0 and 0.0 are equal) |
| 4 | agent code review | 1 (medium) The attribution of 8.2× → 5.4× and of the dirty-variant drop 4× → 1.1× to Phases 8–11 / the delta-log projection fetch was unmeasured (`phase-7-results.md`, Phase 12 re-run; F2 update; retro) | Fixed in the item 4 review commit: session 2 ran 846e95f (7c) against 514d209, three alternating runs: 8.1× vs 5.7× at 0.97 %, dirty 4.4× vs 1.1×; the slowdown is Phase 8–11 code, not the machine; the causing change is stated as not bisected, the delta-log fetch as a hypothesis; Phase 17 item |
| 4 | agent code review | 2 (low) "The same absolute amount, as expected" holds only at 0.97 %; the 0.87 ms saved is about 2× the measured `to_rows()` | Fixed in the item 4 review commit: savings per category on both paths; the 2× gap flagged as unexplained with one hypothesis (warm `to_rows()` on a pre-built result) |
| 4 | agent code review | 3 (low) The "Lookup with `to_rows()`" cell is median + median while the speedup uses per-run sums | Fixed in the item 4 review commit: column relabelled "median + median", speedup labelled "per-run sums" |
| 4 | agent code review | 4 (low) Only the after build runs traced lookups and `to_rows()` between categories | Fixed in the item 4 review commit: noted in the results, effect bounded by the noise control |
| 4 | agent code review | 5 (low) "release-checked" for the crash loop and "on a8ea3e4" were not shown by the logs | Fixed in the item 4 review commit: the evidence is stated (run script's `git rev-parse`, `/usr/bin/time` command line), the crash log's gap named; the forced-index refusals are no longer attributed to rebuilds (not checked); later runs log `git rev-parse HEAD` and the command (session 2 does) |
| 4 | agent code review | 6 (nit) Count-median difference at c0025 is −3.55 %, not "within 3.5 %" | Fixed in the item 4 review commit: −3.6 % / "within 3.6 %" |

## Retro

- The implementation commits of items 1–3 did not update the spec (statuses, commits,
  agent-judgment decisions); the review had to copy them from commit messages. Implementation
  commits should update the work-item table and Implementation notes themselves.
- Batching the review of items 1–3 under the delegation worked (four small findings, one fix
  commit), but it relaxes the one-item-at-a-time gate of the process; record it in the spec
  when it is done, as here.
- The same-session baseline paid off: the before build was 5.4× (7c: 8.2×), so comparing
  against the 7c figures would have credited this phase with a Phase 8–11 slowdown. That the
  slowdown is code, not machine, was first only assumed; re-running the 7c build 846e95f in the
  same session showed it (8.1× vs 5.7× at 1 %; dirty 4.4× vs 1.1×). Cause not bisected: a
  Phase 17 item. Count medians as noise control were cheap and decisive (all within 3.6 %).
- Reporting `to_rows()` beside the official figure exposed that the verdict depends on where
  rows are assembled (13.5× vs 7.4× at 1 %); hypotheses whose cost moves across an API boundary
  should state which side of it they measure before measuring.
- The dirty-delta variant (reported only) fell from 4× (7c) to 1.1× between 846e95f and
  514d209 (measured); reported-only variants should be compared with their previous run at
  every phase close, or such regressions go unnoticed between phases.
- Attributions in results need a measurement or the word "hypothesis"; the first write-up
  stated two unmeasured causes as facts (item 4 review, findings 1 and 5).
