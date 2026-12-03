# Phase 7b — Column execution over encoded segments

- **Status:** Implemented (2026-11-01; approved 2026-11-01, agent judgment; fix requested by the user at the P0 review)
- **Plan section:** `docs/prototype-plan.md` (P0 addendum after Phase 7; requested at the P0
  review, 2026-11-01)
- **ADRs:** 0007 (column projection, delta merge), 0009 (batches; extended here, see "ADR-0009
  extension")

## Goal and exit criteria

Phase 7 falsified V1 (column path 0.61–0.67× the row path) for a reason unrelated to the column
representation ([findings F1](../experiments/phase-7-findings.md#f1-the-column-path-materializes-rows)):
the column path decodes every cell into a `Value`, builds a `Vec<Value>` per row, merges rows in
a `BTreeMap`, transposes them back with `Batch::from_rows`, and the aggregation hashes a
`Vec<Value>` group key per row. The Phase 6 spec already required "no per-row `Value`
construction, so Phase 7 measures representations, not boxing"; the scan side broke that.

Exit criteria:

1. The column path reads segments block by block into typed batch columns. Structurally:
   `Segment::decode`/`decode_part` and the segment part of `DeltaStore::merge_scan` neither
   take nor return `Value` for `Int64`, `Float64`, `Bool` and `Text` columns. Exempt: delta and
   write-set overlay rows (bounded by the change since `T0` and by the transaction), and
   pushdown filters on `Float64`/`Bool` columns, which compare a stack `Value` (no
   allocation). Measurable proxy: at 0 % delta, the column path takes at most 2× the typed
   micro-measurement (exit criterion 5).
2. Only the columns a query needs are decoded.
3. `GROUP BY` on a single `Int64` or `Text` column, and `COUNT`/`SUM`/`AVG`, run without a
   per-row `Value` or `Vec<Value>` key, on both the row and the column path (structurally:
   the typed grouping functions in `rizzdb-query::kernels` read typed slices only).
4. Results are unchanged: every existing differential, property and stress test passes
   unmodified in what it asserts (column results equal row-store results, `RowId` order,
   NULL semantics, float sums in `RowId` order).
5. V1 is re-run with the Phase 7 method and thresholds unchanged. The speedup uses only
   row/column pairs of the same build; the new row-path medians are reported next to the
   Phase 7 ones, since the row path changes too. The micro-measurement is reported twice: the
   Phase 7 `Value`-based one and a typed one on the new API. Results and the verdict are
   recorded whatever they are; V3 is re-run (its column side changes); the 10-minute
   correctness run (C2 configuration) shows 0 divergences.

## Scope

In: segment block decoding, a dictionary-encoded text batch column, a block-wise merge scan with
the overlay folded in, column subsets for projection scans, typed grouping, the row path's batch
construction (shared by both paths, so V1 stays a fair comparison).

Out (P1, recorded in F2–F7): the index path's row materialization, bitmap-cardinality counts,
fresh-snapshot coverage, lock discipline, Arrow, SIMD or bulk bit-unpacking beyond a simple
loop, multi-column typed grouping, typed `MIN`/`MAX`.

## Design

### ADR-0009 extension

ADR-0009 defines `ColumnVec` as an enum of typed vectors and expects a mechanical mapping to
Arrow. A dictionary variant (Arrow's `DictionaryArray`) is a new member of that enum, not a new
decision, so no new ADR; a dated amendment note in ADR-0009 records that `Text` now has two
physical forms and that `Column` equality is logical. The ADR's consequences are unchanged.

### Batch columns (`rizzdb-core::batch`)

```rust
pub enum ColumnVec {
    Int64(Vec<i64>), Float64(Vec<F64>), Bool(Vec<bool>), Text(Vec<Arc<str>>), Json(Vec<Json>),
    /// Text as codes into `dict` (codes < dict.len()) or `extra` (codes - dict.len()).
    Dict(Dict),
}
pub struct Dict {
    pub dict: Arc<[Arc<str>]>,   // shared with the segment, sorted, distinct
    pub extra: Vec<Arc<str>>,    // strings not in `dict`, distinct, in first-use order
    pub codes: Vec<u32>,         // NULL slots hold 0 (or any valid code)
}
```

- Invariant: within one column, equal codes ⇔ equal strings (`extra` holds no string of `dict`
  and no duplicates). Codes below `dict.len()` keep string order; `extra` codes do not. Codes
  fit in `u32` (`Segment::build` and `push` assert it).
- A NULL slot's code is unspecified (it may not index anything, e.g. in an all-NULL column
  with an empty dictionary): every kernel checks validity before resolving a code.
- `Column::get`, `Column::push` (`Value::Text` looks the string up: binary search in `dict`,
  then a hash map of `extra` kept in the `Dict`; appends to `extra` if absent), `Batch::rows`
  handle `Dict` like `Text`.
- `Column`'s `PartialEq` becomes logical: same length, same validity, equal values in valid
  slots (a `Dict` column equals a `Text` column with the same strings; NULL slots may hold
  anything). `ColumnVec` and `Dict` have no equality; tests compare `Column` or `Batch`.
- `Column::with_capacity(data_type, n)` and `Column::push_from(&Column, i)` (typed copy of one
  slot; for `Dict` sources into a `Dict` target with the same `dict` it copies the code,
  otherwise it falls back to `push(&get(i))`).

### Segment access (`rizzdb-column::segment`)

- The text dictionary is stored as `Arc<[Arc<str>]>`.
- `Segment::position(id: RowId) -> Option<usize>`: binary search in `row_ids`.
- `Segment::insertion_point(id, from) -> usize`: the number of rows with a smaller `RowId`,
  galloping forward from `from`, so a merge walking ascending ids pays about the log of each
  gap.
- `Segment::empty_column(c, capacity) -> Column`: an empty batch column for projection column `c`; for
  `Text` a `Dict` sharing the segment's dictionary.
- `Segment::decode(c, b, keep: &[bool], out: &mut Column)`: appends the values of column `c` at
  the positions of block `b` where `keep` is true (`keep.len() == block(b).len()`), typed:
  `Int64` unpacks `base + offset`, `Text` copies codes, `Float64`/`Bool`/`Json` copy.
  Validity comes from the stored validity. No `Value` is built except for `Json`.
  `Segment::decode_part(c, b, keep, part, out)` does the same for block offsets `part`.
- `Segment::prepare_filter(c, range) -> BlockFilter` and `Segment::filter_block(&f, b, keep)`
  evaluate a pushdown range on the encoded column directly (no decode into the batch, so the
  filter column need not be an output column): `Int64` compares `base + offset` with the
  bounds converted once to inclusive `i128`; `Text` maps the range to a code interval of the
  sorted dictionary by two binary searches; other types compare `Value`s.
- `Segment::value` and `Segment::row` stay (tests, builds).

### Merge scan (`rizzdb-column::delta`)

```rust
pub type Overlay = BTreeMap<RowId, Option<Vec<Value>>>;   // projected; None = removed
impl DeltaStore {
    pub fn merge_scan(
        &self, segment: &Segment, ts: Timestamp,
        columns: &[usize],                         // projection positions to output, in order
        filter: Option<(usize, &ValueRange)>,      // projection position, range
        overlay: &Overlay,
    ) -> (Batch, ScanStats);
}
```

1. **Replacements.** `changed`: for each delta row, its newest version in `(T0, ts]` if any,
   in `RowId` order, with its segment insertion point (`insertion_point`, galloping from the
   previous one). Statistics come from this delta-only list, before the overlay:
   `delta_rows` counts `Some` versions, `hidden_by_tombstone` counts tombstones of segment
   rows; own writes never count. Then every overlay entry replaces its row's entry (the
   transaction's own write wins).
2. **Hidden positions.** Every `changed` row the segment holds hides that segment position
   (a sorted position list consulted per block).
3. **Extra rows.** The `Some(values)` entries of `changed` that pass the filter, in `RowId`
   order, each with its insertion point.
4. **Blocks.** For each block: `keep[j] = !hidden`; if a filter is given and the zone map
   excludes the block, `keep` is all false (`pruned_blocks`), else `filter_block` clears
   non-matching rows. The block is decoded in parts: up to the insertion point of the next
   extra row inside the block, then that extra row is pushed (`Column::push`), and so on;
   extra rows after the last segment row are appended at the end. There is no second pass
   over the output, and it is in `RowId` order, so order-sensitive results (float sums, ties
   in `ORDER BY`) are unchanged.

The result equals today's merge scan followed by today's overlay, by construction: a row is
output iff its newest visible version (overlay, then delta in `(T0, ts]`, then segment) exists
and passes the filter.

### Transaction API (`rizzdb-txn`)

- `Txn::scan_projection_columns(p, columns: &[ColumnId], filter)` and the same on `ReadTxn`:
  returns a `Batch` with exactly `columns` in the given order (a repeated id is returned twice;
  an empty list gives `row_ids` only); a column not in the projection is
  `Error::InvalidSchema`, like a filter column outside it today. `scan_projection(p, filter)`
  is the same with all projection columns.
- The overlay is built from the write set: for each write on the projection's table, `None`
  for a delete, `Some(project(row))` for an insert or update. A read-only transaction passes an
  empty overlay.
- Coverage, `NotCovered`, statistics and locking are unchanged: the projection's read lock is
  held for the merge scan, as today.
- `scan_projected` (the row-store reference) is unchanged.

### Query execution (`rizzdb-query`)

- `Reader` gains `scan_projection_columns`; the `Column` scan asks for `plan.needed` only.
- Row-path batches: `rows_to_batch` keeps its sort by `RowId` (range scans return key order,
  index lookups no fixed order, and float sums depend on row order) and pushes each needed
  value directly into typed columns (`Column::push`), without an intermediate `Vec<Value>`
  per row.
- `cmp_typed` handles `Dict`: the literal's position in the sorted dictionary is found by two
  binary searches, which gives every dictionary code's ordering; `extra` strings are compared
  one by one; rows map through their codes (valid slots only).
- Grouping computes `group_of: Vec<u32>` per selected row and one key `Vec<Value>` per group:
  - single `GROUP BY` column of type `Dict`: a dense table indexed by code when the code count
    is at most `2 × selected rows + 64`, else a hash map of codes; plus one slot for NULL;
  - single `Int64` column: a hash map of `i64` plus a NULL slot;
  - single `Text` column: a hash map of `&str` plus a NULL slot;
  - otherwise a hash map of `Vec<Value>` keys (as today).
  Hash maps use an in-crate FxHash-style hasher (no new dependency).
  Per-group row lists are built only when a `MIN`/`MAX` aggregate needs them. `COUNT(*)` uses
  per-group counts. Group output order (sorted by key) is unchanged.

### Concurrency

Unchanged. The merge scan runs under the projection's read lock, as before; it takes no other
lock. The overlay is computed from the transaction's private write set before the lock is
taken.

## Test plan

- `rizzdb-core`: `Dict` push/get round trip with NULLs and extras; logical `Column` equality
  (`Dict` vs `Text`); `push_from` across variants.
- `rizzdb-column`: property test — for random segments (all five types, NULLs, block sizes 1, 4,
  1024), random delta chains, random overlays, random snapshots, random column subsets and
  random filters, `merge_scan` equals a reference computed row by row from `Segment::row`,
  the delta chains and the overlay (the current algorithm, kept as a test oracle). The existing
  merge tests are kept, adapted to the new signature.
- `rizzdb-txn`: the existing projection, differential and stress tests (column path equals the
  row-store path, with and without write sets, across compactions) pass unchanged; new tests
  for `scan_projection_columns` (subset, order, unknown column).
- `rizzdb-query`: the differential test against the reference evaluator passes unchanged; new
  unit tests for typed grouping (NULL group, `Dict` extras equal to dictionary strings via the
  delta path, `Int64` and `Text` keys, MIN/MAX with grouping).
- Measurement: V1 re-run (`rizzdb-experiment v1`) with both micro-measurements, V3 re-run (its
  column side changes), the 10-minute correctness run with the automatic path.

## Open questions

None. Decided by agent judgment (user approved the fix, 2026-11-01):

1. Dictionary variant in `ColumnVec` rather than a separate code column: keeps one column type
   per projection column and matches Arrow's dictionary arrays.
2. Overlay folded into the merge scan rather than applied afterwards on rows: one pass, and the
   rule "newest visible version wins" stays in one place.
3. Row-path batch construction and grouping are improved too, so V1 compares representations
   rather than one improved path against an unimproved one.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-7b/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `Dict` batch column, segment block decoding, block-wise merge scan with overlay and column subsets, txn and reader API | Exit criteria 1, 2, 4; `rizzdb-core`, `rizzdb-column`, `rizzdb-txn` tests | — | Reviewed | a719b96 |
| 2 | Typed grouping and row-path batch construction | Exit criteria 3, 4; `rizzdb-query` tests | 1 | Reviewed | a719b96 |
| 3 | V1 / V3 / C2 re-runs, results and findings update | Exit criterion 5 | 2 | Implemented | `git log --grep phase-7b/3` |

## Implementation notes

- Merge design change found while measuring (before the code review): the first version
  merged extra rows in a second pass over the whole output and looked up each changed row by
  binary search three times; with 50 000 changed rows the column path took 35 ms instead of
  12 ms at 0 %. Interleaving extra rows during the block loop and galloping insertion points
  (spec "Merge scan", as now written) brought it to 20 ms. Not tuned further: the remaining
  cost per changed row is the row-shaped delta store (`Vec<Value>` per version), which this
  phase leaves as is.
- Item 3 results ([phase-7-results.md](../experiments/phase-7-results.md#phase-7b-re-run)):
  V1 7.57× / 6.43× / 4.62× / 2.66× at 0 / 1 / 5 / 20 % delta: **falsified** at 5 % (rule
  unchanged); row path 151.5 → 91.0 ms at 0 %; micro-measurements 73.4 ms (values) and 8.0 ms
  (typed), so the column path at 0 % (12.0 ms) is 1.5× the typed bound (proxy ≤ 2× met). V3
  flips to **falsified** at 0.5 % and 1 % (2.5× / 1.4×; 20.1× at 0.1 %). C2 re-run: 6 806
  observations, 0 divergences.
- Item 3 had no separate code review: its code is the typed micro-measurement in
  `experiments::v1` (reviewed in this commit's diff by the author only) and documents.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 `extra` lookup is linear: quadratic for many new strings | Hash map of `extra` in `Dict` |
| spec | agent review 1 | 2 NULL code cannot be valid with an empty dictionary | NULL codes unspecified; kernels check validity; all-NULL test |
| spec | agent review 1 | 3 overlay changes `delta_rows` / `hidden_by_tombstone` | Statistics from the delta-only list; own writes never count |
| spec | agent review 1 | 4 per-entry dictionary evaluation is O(dictionary) | Code interval by binary search (filters and `cmp_typed`) |
| spec | agent review 1 | 5 "no `Value` per row" untestable | Structural criterion naming the functions, plus a 2× micro proxy |
| spec | agent review 1 | 6 row path changes too; baseline shifts | Same-build pairs only; old and new row medians and both micro-measurements reported |
| spec | agent review 1 | 7 `Bool` filter through `Value` contradicts criterion 1 | Exempted (`Float64`/`Bool` filters compare a stack `Value`) |
| spec | agent review 1 | 8 where the filter column is decoded | Filters read the encoded column directly (`filter_block`) |
| spec | agent review 1 | 9 duplicate and empty column lists | Duplicates returned twice; empty gives `row_ids` only; tested |
| spec | agent review 1 | 10 code overflow | Asserted in `Segment::build` and `Dict::code_of` |
| spec | agent review 1 | 11 `rows_to_batch` sort | Kept and stated |
| spec | agent review 1 | 12 structural vs logical equality | `ColumnVec`/`Dict` have no equality; tests compare `Column`/`Batch` |
| spec | agent review 1 | 13 ADR-0009 not amended | Dated amendment note in ADR-0009 |
| spec | agent review 1 | 14 dense group table per query | Dense only up to `2 × rows + 64` codes, else hashed |
| 1–2 | code review | 1 FxHasher has no final mix: keys that are multiples of 2^k cluster (`kernels.rs`) | Fixed: `finish` rotates the mixed high bits down; grouping test uses multiples of 1024 |
| 1–2 | code review | 2 logical `Column` equality ignores type for empty / all-NULL columns (`batch.rs`) | Fixed: different types are unequal (`Dict` ≡ `Text`); tested |
| 1–2 | code review | 3 `Dict::extra` public, could desync from its map; `dict` sortedness unchecked | Fixed: `extra` private with an accessor; `debug_assert` in `Dict::new` |
| 1–2 | code review | 4 `codes` doc says NULL holds 0 | Fixed: unspecified, check validity |
| 1–2 | code review | 5 work items not updated | Fixed |
| 1–2 | code review | 6 statistics under an overlay untested | Fixed: merge property test checks `delta_rows` and `hidden_by_tombstone` |
| 1–2 | code review | 7 duplicate column ids untested in `rizzdb-txn` | Fixed: test added |
| 1–2 | code review | 8 dense/hashed boundary and hasher untested | Fixed: randomized `group` vs `group_values` test plus the exact boundary |
| 1–2 | code review | 9 spec names `empty_column(c)` | Fixed: `empty_column(c, capacity)` |

## Retro

- The Phase 6 spec stated the right requirement ("no per-row `Value`"), but no test or
  measurement checked it until V1. A structural criterion naming the functions, plus a
  measurable proxy against a typed micro-measurement, made this phase's criterion checkable.
- Fixing one path changed another hypothesis: V3's Phase 7 confirmation depended on the slow
  column path. Hypotheses that compare two representations should be re-run whenever either
  side changes.
- Measuring before the code review exposed a merge design flaw (a second pass and three
  binary searches per changed row) that the tests could not see; the fix went into the spec
  before review.

