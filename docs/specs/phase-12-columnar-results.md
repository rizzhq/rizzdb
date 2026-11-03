# Phase 12 — Columnar query results; V3 re-run

- **Status:** Draft (2026-11-03)
- **Plan section:** [P1 plan](../p1-plan.md), Phase 12; P1 exit criterion 7 (the V3 part)
- **ADRs:** 0021 (columnar query results; accepted with this spec), which amends 0009 for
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

1. **Columnar result type.** `nexdb_core::query::ResultSet` holds output column metadata and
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
   (`project`, `order_rows`, `aggregate`) and by the zero-copy unit test (test plan U5).
3. **Row view at the API boundary.** `ResultSet::rows()` iterates borrowed row views without
   allocating per row; `RowView::get(c)` builds one `Value`; `ResultSet::to_rows()` builds the
   former `Vec<Vec<Value>>` shape. Every caller in the workspace (bench, tests, model) uses
   these or the batches; none reads a removed field.
4. **Reference evaluator produces batches.** `nexdb_model::query::evaluate` returns an
   `Expected` whose `result` is a `ResultSet` of batches of at most `REFERENCE_BATCH_ROWS` (3)
   rows with plain `Text` columns, so every differential comparison against the engine (one
   batch, possibly `Dict` text) crosses batch boundaries and physical forms. `matches` compares
   through the row view with the existing per-cell float tolerance.
5. **Logical equality.** `ResultSet: PartialEq` is logical: same output columns, same number of
   rows, and equal values row by row in order (`Column` equality per cell), regardless of batch
   boundaries. Every existing `assert_eq!` on results keeps its meaning.
6. **No regression.** The definition-of-done commands pass; every differential, history,
   property and bench test passes in what it asserts; the ten-minute correctness run
   (`nexdb-experiment correctness --rows 1000000 --seconds 600 --commit-rate 2000`,
   `release-checked`) reports 0 divergences (P1 exit criterion 8).
7. **V3 re-run recorded** (P1 exit criterion 7, V3 part) with the protocol in "V3 re-run":
   same command, parameters, categories, timing method and threshold as Phase 7; a baseline at
   the commit before this phase on the same machine; lookups and counts reported; verdict
   stated whatever it is. The phase passes on the recorded measurement, not on a confirmed V3.

## Scope

In:

- `ResultBatch`, the new `ResultSet`, the row view, `Column::gather` and `Column::data_type`
  (`nexdb-core`).
- Result construction in the executor: projection, ORDER BY, LIMIT, aggregate output
  (`nexdb-query/src/exec.rs`, a typed comparator in `kernels.rs`).
- The reference evaluator's output and `matches` (`tests/model/src/query.rs`).
- Migration of every caller (`nexdb-bench`, `nexdb-query` tests, `nexdb-model`).
- The V3 harness additions (reported-only figures) and the re-run; results in
  `docs/experiments/phase-7-results.md`.

Out:

- **Scan batches and the `Reader` trait**: unchanged. Scans keep returning `Batch` with
  `row_ids` (ADR 0009, as amended by ADR 0021: results only). No change in `nexdb-txn` or
  `nexdb-column`.
- **Streaming results**: a `Vec`, not a stream (ADR 0021: the stream comes with the wire
  protocol).
- **Arrow**: no dependency; the mapping stays mechanical (ADR 0009).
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

`nexdb-core/src/batch.rs` (beside `Batch`):

```rust
impl Column {
    /// The column's logical type (`Dict` is `Text`).
    pub fn data_type(&self) -> DataType;

    /// A new column with the values at `rows`, in that order (repeats allowed). Typed copy:
    /// `Int64`/`Float64`/`Bool` copy values, `Text`/`Json` clone `Arc`s, `Dict` gathers codes
    /// and shares `dict` (the `Arc`), with `extra`/`extra_codes` cloned. Logically equal to
    /// pushing `self.get(r)` for each `r`.
    ///
    /// # Panics
    /// If an index is out of bounds.
    pub fn gather(&self, rows: &[usize]) -> Column;
}

/// Rows of a query result, stored by column (ADR 0021). Unlike `Batch`, it has no `row_ids`:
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

`nexdb-core/src/query.rs` (replacing the current `ResultSet`):

```rust
/// A query result: named, typed output columns and the rows in the defined output order,
/// stored as column batches (ADR 0021). Equality is logical (see `PartialEq`).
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
```

Exports: `nexdb_core::ResultBatch` (from `batch`), `nexdb_core::query::{ResultSet, RowView,
Rows}`. The doc comments of `ResultSet` and `execute` reference Invariant 1 (snapshot
equivalence is stated over the logical result, which this type's equality defines).

**Equality.** `a == b` iff `a.columns == b.columns`, `a.row_count() == b.row_count()`, and for
every logical row `r` and column `c`, `a`'s value equals `b`'s (per `Column` equality: valid
flags equal, valid values equal; `Dict` equals `Text` with the same strings). Fast path: when
both have the same sequence of batch lengths, compare batch columns with `Column::eq`;
otherwise walk both row views in lockstep and compare `get(c)`. Float values compare as
`Value` (`F64`: NaN equals NaN, −0.0 equals 0.0, ADR 0010), as today.

**Row-view cost.** `rows()` and `RowView` are two words per step, no allocation. `get` costs
one `Value` construction: a copy for `Int64`/`Float64`/`Bool`, an `Arc` clone (one atomic
increment) for `Text`/`Json`, a dictionary index plus an `Arc` clone for `Dict`. `to_vec`
adds one `Vec` allocation per row; `to_rows` is exactly the P0 result-building cost, paid only
by callers that want rows (the V3 re-run measures it, "Reported only"). Random access by
logical row is not offered: callers iterate, or index a batch.

**Public API changes.**

| Crate | Change | Callers |
| --- | --- | --- |
| `nexdb-core` | `ResultSet` fields private; `rows: Vec<Vec<Value>>` replaced by batches; new `ResultBatch`, `RowView`, `Rows`, `Column::gather`, `Column::data_type` | all below |
| `nexdb-query` | Signatures of `execute`, `execute_traced`, `run`, `explain`, `plan`, `Reader` unchanged; results are columnar (one batch per non-empty result in P1, not guaranteed) | — |
| `nexdb-model` | `Expected { result: ResultSet, tolerance }` keeps its shape; `result` is batched; `tolerance` stays indexed by logical row and column | `history.rs` (`result_matches`, unchanged) |
| `nexdb-bench` | `crash.rs` (aggregate check), `experiments.rs` (V3 category shares), `workload.rs` (aggregate and facet observations) read through `rows()` | — |
| tests | `nexdb-query/tests/query.rs` (3 reads of `.rows`), `tests/model/src/query.rs` unit tests (read `to_rows()`; `result.columns` → `columns()`) | — |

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
   4. `ResultBatch::new(columns)`.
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

NULL < any value; `Int64` by `i64`; `Float64` by `F64::cmp` (ADR 0010 total order); `Bool`
by `bool`; `Text` by `str`; `Dict`: if both codes are below `dict.len()` compare codes (the
dictionary is sorted and distinct), else compare `d.string(a)` with `d.string(b)`. `Json`
never reaches it (`bind` rejects ORDER BY on JSON). `Desc` reverses the result, so NULL sorts
last, as today.

**`execute_traced`**: unchanged (row-path fallback on `NotCovered` for automatic plans).

**Reference evaluator** (`tests/model/src/query.rs`): evaluation stays row at a time and
independent of the engine's kernels. After ORDER BY and LIMIT, the output rows are split into
consecutive chunks of at most `REFERENCE_BATCH_ROWS = 3` rows; each chunk becomes a
`ResultBatch` of `Column::empty(t)` columns filled with `Column::push` (plain `Text`);
`ResultSet::new(q.output.clone(), batches)`. `tolerance` is unchanged (`Vec<Vec<f64>>` by
logical row). `matches(expected, actual)`: same `columns()` and `row_count()`, then the two
row views in lockstep, cell rule unchanged (exact when the tolerance is 0, any float when
infinite, else `|x − y| ≤ tol` with a finite expected value). Error messages keep naming the
logical row and column.

### Concurrency

No new concurrency. A `ResultSet` is an owned value (`Send + Sync`: `Arc`s and `Vec`s), built
after the scan returned, under no lock; it outlives the transaction. The read paths' locking
and publication rules (Phase 11, ADR 0016, ADR 0019) are untouched.

### V3 re-run

**Method (unchanged from Phase 7 / 7c):** `nexdb-experiment v3` with defaults (`--rows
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
same session on the same machine: **before** = the parent of item 1's first commit (row
results, the state at Phase 11 close), built in a separate worktree with its own target
directory; **after** = the item 4 commit. Three runs of each, alternating before/after,
nothing else running. Per category and figure, the verdict uses the median of the three
per-run speedups; all runs are reported.

**Reported (in `docs/experiments/phase-7-results.md`, new section "Phase 12 re-run", and a new
column of the verdict table for V3; V1, V2, V4 "not re-run"):**

- per category: selectivity, result rows, lookup index / column medians and speedup, count
  index / column medians and speedup, before and after;
- the index counters line (candidates, rechecked, projection fetches, store fetches);
- **reported only:** the row-view cost at the boundary, `to_rows()` on the 1 % lookup result
  (median of 9, after item 4's harness change), and the dirty variant;
- verdict, and the remaining gap if V3 is still falsified (Phase 7 findings F2 gets a
  "Phase 12 update" line).

Expectation (not a criterion): at 1 % the 7c split was about 355 µs to find and fetch rows
through the index and 400 µs to build the result; with the result built by moving columns,
the index lookup should drop by most of the 400 µs and the column path by the same absolute
amount, which would move 8.2× above 10× if the Phase 8–11 read paths kept their cost.

## Test plan

| # | Test | Kind | Proves |
| --- | --- | --- | --- |
| U1 | `Column::gather` equals pushing `get(r)` for random `rows` (repeats, empty) over every variant, with NULLs, `Dict` with extras; `Dict` result shares `dict` (`Arc::ptr_eq`) | proptest (`nexdb-core`) | EC 2 |
| U2 | `Column::data_type` for every variant; `ResultBatch::new` panics on no columns and on unequal lengths; `ResultSet::new` drops empty batches, panics on wrong column count and type | unit | EC 1 |
| U3 | Logical equality: the same rows split at two random sets of boundaries are equal; one changed cell, one extra row or different column names are unequal; `Dict` vs `Text` with the same strings equal; NULL slots with different payloads equal; both the fast and the lockstep path are hit | proptest | EC 5 |
| U4 | Row view: `rows()` yields `row_count()` views with `ExactSizeIterator` length; `to_rows()` of `from_rows(c, r)` is `r`; `RowView::get` across batch boundaries | proptest | EC 3 |
| U5 | `project` zero-copy path: for an identity selection without ORDER BY/LIMIT, the output `Int64` column's buffer is the scan column's (`as_ptr` equal); with a filter, ORDER BY or LIMIT the output equals the gather of the expected permutation | unit (`exec.rs`) | EC 2 |
| U6 | `cmp_slots` equals `Value::cmp` of `get` for random columns of every orderable variant (NaN, ±0.0, ±inf, NULL, `Dict` codes and extras) | proptest (`kernels.rs`) | EC 2 |
| D1 | Existing `nexdb-query/tests/query.rs` (`check_all_paths`: every path vs the reference) and `differential.rs` (forced and automatic paths vs the row path, every path vs the reference, with maintenance, swaps, rebuilds, GC) — unchanged assertions, now comparing single-batch engine results with 3-row reference batches | differential | EC 4, 5, Invariant 1 |
| D2 | New `reference_batches_cross_boundaries` (`tests/model/src/query.rs`): a 7-row result has batches of 3, 3, 1 rows and `matches` an engine-shaped single batch of the same rows, and fails on one changed cell in the last batch | unit | EC 4 |
| D3 | History runs with `Op::Query` (`nexdb-query/tests/differential.rs`, through the `nexdb-txn` test harness's query hook) via `result_matches`, unchanged | differential | EC 4, 6 |
| B1 | `nexdb-bench` tests (`experiments.rs` V3 at 3 000 rows, `correctness.rs`, `crash_loop.rs`) unchanged in what they assert | integration | EC 3, 6 |
| R1 | Ten-minute correctness run, `release-checked`, 0 divergences | long run | EC 6 |
| M1 | V3 re-run protocol | measurement | EC 7 |

## Open questions

None. Decided by agent judgment (P1 delegated by the user, 2026-11-02):

1. **Own `ResultBatch` type, not `Batch` with empty `row_ids`.** `Batch::len()` and every scan
   consumer rely on one `RowId` per row; a separate type keeps that invariant for scans and
   makes "results have no row identity" (ADR 0021) a type fact.
2. **`Vec<ResultBatch>`, no stream** (ADR 0021): the executor produces one batch today; a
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
   ADR 0009's logical `Column` equality already ignores physical text form.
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
    using `Column::push` from `nexdb-core` (a shared but trivial dependency; the shared
    `Column` equality is covered by U3 and the existing `batch.rs` tests).
12. **Scans, the `Reader` trait, `nexdb-txn` and `nexdb-column` unchanged**: the measured cost
    is in result building, and keeping the phase out of the read paths keeps it size S.
13. **Result `Dict` columns share the segment dictionary** (retention of one dictionary per
    held result is accepted; see Data formats).
14. **V3 baseline re-measured** at the pre-phase commit on the same machine, three alternating
    runs each, verdict on the median speedup; method and threshold unchanged and applied to
    lookups and counts.
15. **Results recorded in `phase-7-results.md`** beside the 7b and 7c re-runs, so V3's history
    stays on one page; P1 exit criterion 7's remaining parts (V1, V2, V4, and V3 again) run in
    Phase 17.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-12/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Core result types: `Column::gather`, `Column::data_type`, `ResultBatch`, new `ResultSet` (private fields, `new`, `from_rows`, accessors, `rows()`/`RowView`/`Rows`, `to_rows`, logical `PartialEq`); exports. Mechanical migration so the workspace builds: `exec.rs` returns `ResultSet::from_rows` of its current rows (behavior-equal, temporary), the reference returns `from_rows`, `matches` and every caller read through `rows()`/`to_rows()`/`columns()`. Tests U1–U4 | EC 1, 3, 5; all existing tests pass | — | Pending | |
| 2 | Columnar execution in `exec.rs`/`kernels.rs`: `project` (move or gather), `order_rows` with `cmp_slots`, LIMIT before gather, columnar `aggregate` output; no `Vec<Value>` per output row. Tests U5, U6; D1 and D3 pass | EC 2; D1, D3 | 1 | Pending | |
| 3 | Reference evaluator packs output into 3-row batches; `matches` through the row view; test D2 | EC 4 | 1 | Pending | |
| 4 | V3 harness: reported-only `to_rows()` timing on the 1 % lookup result and result row counts per category; baseline worktree at the parent of item 1; three alternating before/after runs; ten-minute correctness run (R1); "Phase 12 re-run" section and V3 verdict column in `docs/experiments/phase-7-results.md`; F2 update in `phase-7-findings.md`; ADR 0009 amendment note pointing to ADR 0021 | EC 6, 7 | 2, 3 | Pending | |

**Parallelism:** 2 and 3 are file-disjoint (`nexdb-query/src` vs `tests/model/src/query.rs`)
and can be implemented in parallel after 1; the review gate still reviews them in table order.

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

One row per finding from `/code-review` or human review. Every row needs a resolution before
the work item becomes `Reviewed`.

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
