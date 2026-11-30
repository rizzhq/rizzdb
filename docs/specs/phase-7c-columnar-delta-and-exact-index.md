# Phase 7c — Columnar delta and exact index answers

- **Status:** Implemented (2026-11-01; approved 2026-11-01, agent judgment; fix requested by the user)
- **Plan section:** `docs/prototype-plan.md` (P0 addendum after Phase 7b; requested at the P0
  review, 2026-11-01)
- **ADRs:** 0007 (column projection, delta merge), 0008 (bitmap index, candidate superset with
  recheck; amended here, see "ADR 0008 amendment")

## Goal and exit criteria

After Phase 7b, V1 and V3 each miss their threshold for one reason
([results](../experiments/phase-7-results.md#phase-7b-re-run)):

- **F9:** the delta store keeps each projected version as a `Vec<Value>`. A changed row costs
  about 170 ns in a column scan (segment rows about 12 ns), so V1 is 4.6× at 5 % delta.
- **F2:** the index path rechecks every candidate against the row store (`store.visible`, a
  `BTreeMap` lookup per candidate under the store lock), clones the row, rebuilds the result in
  a `BTreeMap` for the overlay, and the executor copies values out of rows. About 0.5 µs per
  candidate, so V3 is 1.4× at 1 % selectivity against the fast column scan.

Exit criteria:

1. The delta store holds projected values in typed columns (text as dictionary codes over the
   current segment's dictionary, sharing its `Arc`). The merge copies delta values with
   `Column::push_from`; no `Value` is built per changed row except for `Json` columns, text
   outside the segment's dictionary (extras), and filter evaluation on a delta row
   (structural; named functions: `DeltaStore::apply`, `DeltaStore::merge_scan`).
2. The index knows which rows' bits may be inexact (the *dirty set*). A candidate outside the
   dirty set is answered without touching the row store; dirty candidates are rechecked as
   today. Results are unchanged.
3. The query executor's index scan returns a `Batch` of the needed columns. It fetches
   columns from a projection that covers the snapshot and contains them, else from the row
   store under one read lock, without cloning rows or rebuilding a `BTreeMap`.
4. `facet_counts` uses bitmap cardinalities for clean rows (algorithm in "Facet counts").
5. Results unchanged: all differential, property, stress and loom tests pass in what they
   assert; new property tests for the delta and for dirty-set exactness.
6. V1 and V3 are re-run with Phase 7 methods and thresholds, V2 and V4 (maintenance and memory
   change) and the C2 correctness run are re-run; all results are recorded whatever they are.
   V3 runs on a quiescent, collected table, so the dirty set is empty: the best case. A
   reported-only V3 variant measures the 1 % category after 5 % of rows were updated and
   pumped (dirty set non-empty), before and after a GC, with `rechecked / candidates` and the
   dirty-set size. The C2 run reports `rechecked / candidates`, `prunes_skipped`,
   `dirty_clones` and `fetch_fallbacks` (expected 0).

## Scope

In: the delta store's layout and merge; the index's dirty set, its maintenance and pruning;
exact candidate selection; an index scan returning a `Batch`; fetching columns for index rows
from a projection or the row store; cardinality-based facet counts.

Out: compaction policy, lock discipline (F3), fresh-snapshot coverage (F5), persistence of
representations, any planner change beyond calling the new scan.

## Design

### ADR 0008 amendment

ADR 0008 keeps bitmaps a candidate superset and requires a recheck of every candidate. This
phase keeps the superset rule and narrows the recheck: the index tracks a dirty set D such that
**for every snapshot `ts` in the index's coverage and every row `r ∉ D`: `r ∈ bits[v]` iff the
committed version of `r` visible at `ts` exists and has value `v`** (exactness invariant).
Rows in D are rechecked. A dated amendment note in ADR 0008 records this.

### Dirty set (`rizzdb-txn::index`)

`IndexState` gains:

```rust
dirty_since: BTreeMap<u64, Timestamp>,              // row sequence → last pumped commit ts
pub dirty: std::sync::Arc<RoaringTreemap>,          // the same keys, captured with the bitmaps
```

- **Build** (install at `Tb`): bitmaps are exact at `Tb` (built from `committed_at(Tb)`),
  coverage starts at `Tb`, so D is empty.
- **Pump** of a commit at `ts`: every mutation of the table (put *and* delete) inserts its row
  into D with `dirty_since[r] = ts` (copy-on-write on `dirty`, like the bitmaps). A put also
  sets its bit, as today. Rationale: snapshots in `[lower, ts)` still see the old version, so
  the old bit stays and the row is not exact.
- **Prune** at horizon `H` (applied only if not skipped, as today): `KeepSets` also records,
  per row, whether it has exactly one retained version at `H` (`single`). After filtering the
  bits, a row `r` with `dirty_since[r] <= H` leaves D only if it is absent from the keep-sets
  (fully reclaimed: no bits survive) or `single`. Proof sketch: a single retained version is
  the one visible at `H` and there is no newer version in the store, pumped or not; the filter
  keeps only bits of values among retained versions, so exactly the bit of that value
  survives (none for a tombstone), which is the visible value for every `ts` in
  `[H, complete_through]`, the new coverage. A row with versions newer than `H` stays dirty
  even if they are not pumped yet: their values keep old bits alive (agent review finding 1:
  `a` at `Tb`, `b` at 8 pumped, `a` again at 11 applied but not pumped, prune at 8 keeps
  `bits[a]`, and `r` must stay dirty). A later pump re-marks a row dirty before its next
  version becomes coverable.
- **Reset** clears both.
- **Capture** returns `(bitmaps, dirty)` under the same read lock (ADR 0008 atomic capture).
- Copy-on-write of `dirty` while a query holds it is counted (`IndexStats::dirty_clones`).
  D shrinks only on applied prunes: a long-pinned snapshot or repeatedly skipped prunes grow
  it, and lookups degrade toward today's full recheck (never toward wrong results).

### Exact candidates (`rizzdb-txn::txn`)

For a lookup of `value`:

1. Capture `(bitmaps, dirty)`.
2. The committed rows are `bits[value]` minus rows the transaction wrote, in ascending order;
   a candidate in `dirty` must pass a recheck (`store.visible(...)` holds `value`). Rechecks
   happen in the same store read-lock pass as the store fetch (below), or, on the projection
   path, in one store pass that only compares the value (no row clone). Statistics:
   `candidates` counts `|bits[value]|`; a new counter `rechecked` counts dirty candidates;
   `false_positives` counts failed rechecks.
3. Own rows: the transaction's inserts and updates on the table whose value equals `value`,
   in `RowId` order. The result is the two-way merge of committed and own rows by `RowId`.

`index_lookup(i, value) -> Vec<(RowId, Row)>` keeps its signature and semantics (fetches rows
from the store for the result ids, one read lock); it is the full-row API used by tests and
the harness.

### Index scan returning a batch

```rust
impl Txn {
    pub fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch>;
}
```

- Rows: as in "Exact candidates", in `RowId` order, own writes overlaid.
- Columns (table columns, in the given order; empty gives `row_ids` only):
  - committed rows, projection path: the projections of the table in the snapshot's catalog,
    in `ProjectionId` order, that contain every requested column; the first whose coverage
    contains `read_ts` (checked under its read lock, in the same acquisition as the fetch)
    answers with `DeltaStore::fetch(segment, ts, ids, positions)`. If none covers, or `fetch`
    returns `None`, the store path answers (`fetch_fallbacks` counts the latter; it means the
    index and the projection disagree and is asserted 0 in tests and C2);
  - committed rows, store path: one store read lock for rechecks and values, `store.visible`
    per row and `Column::push` of the needed values (no row clone);
  - own rows push their values (`Column::push`), merged by `RowId` with the committed batch
    (`push_from` / `push`).
- Statistics: `IndexStats` gains `projection_fetches`, `store_fetches`, `fetch_fallbacks`.
- `Reader` gains `index_scan`; the executor's `Index` scan calls it with `plan.needed`.

### Facet counts

Per value: `|bits[v]| − |bits[v] ∩ dirty|` (cardinalities) plus the dirty candidates of `v`
that pass the recheck. Then, in the same store pass, for each row the transaction wrote on the
table: if a committed version is visible at `read_ts`, decrement its value's count; if the own
write is an insert or update, increment its value's count. Values with count 0 are dropped.

### Columnar delta store (`rizzdb-column::delta`)

```rust
pub struct DeltaStore {
    versions: BTreeMap<RowId, Vec<(Timestamp, Option<u32>)>>,   // slot into `values`, None = delete
    values: Vec<Column>,                                        // one per projection column
    dead: usize,                                                // slots no version refers to
}
impl DeltaStore {
    pub fn new(types: &[DataType]) -> Self;                     // text: Dict over an empty dictionary
    pub fn for_segment(segment: &Segment) -> Self;              // text: Dict over the segment's dictionary
    pub fn apply(&mut self, id: RowId, ts: Timestamp, values: Option<&[Value]>);
    pub fn after(&self, t0: Timestamp, segment: &Segment) -> Self;   // compaction: re-encoded for the new segment
    pub fn prune(&mut self, horizon: Timestamp);                // drops versions; compacts `values` when dead > max(1024, live)
    pub fn fetch(&self, segment: &Segment, ts: Timestamp, ids: &[RowId], columns: &[usize]) -> Batch;
    pub fn merge_scan(...) -> (Batch, ScanStats);               // signature unchanged
}
```

- `apply` appends one slot per put (each value pushed into its typed column; text through
  `Dict::code_of` against the segment dictionary).
- `merge_scan`: as in Phase 7b, with extra rows referring to delta slots; the filter on a delta
  row evaluates `range.matches(&column.get(slot))`; extra rows are pushed with `push_from`
  (codes copied when both share the segment dictionary). Overlay rows still push `Value`s.
- `fetch(segment, ts, ids, columns)`: `ids` ascending, each visible at `ts` (the index has
  already decided the row set). For each id: if its newest delta version in `(T0, ts]` exists,
  copy that slot (`push_from`); if it is a tombstone, or the row is in neither the delta nor
  the segment (galloping `insertion_point`), `fetch` returns `None`. A typed single-slot copy
  `Segment::copy_slot(c, i, out)` is added (no `Value` except `Json`).
- Dead-slot compaction and `after` rebuild the text columns' `extra` strings, so extras do
  not accumulate.
- The projection's pump, `reset`, registration and compaction finish switch to
  `for_segment`/`after(t0, segment)`.

### Concurrency

- Index: `dirty`/`dirty_since` live in `IndexState` under its lock; the pump and prune change
  them where they change the bitmaps; capture clones both `Arc`s under one read lock. The
  existing loom models are extended so the captured `dirty` is checked together with the
  bitmaps (exactness for clean rows at the captured snapshot).
- Index scan: the index lock, then (released) the store lock for dirty rechecks, then
  (released) either the projection lock or the store lock for fetching. Never two at once, as
  the module rule requires. The projection may advance between the steps; `fetch` reads at
  `read_ts`, which is pinned, so the result is the same.

## Test plan

- `rizzdb-column`: the merge property test (Phase 7b) runs on the columnar delta unchanged; a
  property test for `fetch` (random segment, delta, snapshot, visible id subset, columns)
  against `Segment::row` / delta versions; `prune` compaction of dead slots keeps every scan
  result (scan before and after `prune` with a high horizon equal).
- `rizzdb-txn`: the superset invariant test is extended to check exactness for every clean row
  at pinned snapshots inside the index's coverage (bit set ⇔ visible value; each clean
  visible row in exactly one bitmap); deterministic tests for review finding 1 (prune between
  store apply and pump), a delete-only commit, and a row reclaimed by GC (its dirty entry
  removed); loom models check `dirty` with the bitmaps; `index_scan` equals `lookup_by_scan`
  projected, with and without own writes, with a covering projection and without; facet
  counts unchanged against `facets_by_scan`; `fetch_fallbacks` is 0.
- `rizzdb-query`: differential and path tests unchanged.
- Measurement: V1, V3, V2, V4, C2.

## Open questions

None. Decided by agent judgment (the user asked to fix the delta and the index, 2026-11-01):

1. Dirty set rather than per-version timestamps on bits: reuses the prune protocol and keeps
   the bitmaps unchanged.
2. Columns for index results come from a projection when one covers the snapshot: the index
   decides *which* rows, the column representation supplies *values*; the row store remains
   the fallback.
3. Dead delta slots are compacted on prune (threshold `max(1024, live)`), so a projection that
   is never compacted does not grow without bound.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-7c/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Columnar delta store and `fetch` | Exit criteria 1, 5; `rizzdb-column`, `rizzdb-txn` projection tests | — | Reviewed | 425f1f9 |
| 2 | Dirty set, exact candidates, `index_scan`, cardinality facets | Exit criteria 2–5; index, loom, query tests | 1 | Reviewed | 02985a1, `git log --grep phase-7c/2` |
| 3 | Re-runs and documents | Exit criterion 6 | 2 | Implemented | `git log --grep phase-7c/3` |

## Implementation notes

- Deviations found while measuring V3 (before the code review), recorded here as scope
  changes:
  - **Residual filter** (`rizzdb-query::plan`): an exact index scan answers its `=` conjunct, so
    the plan drops that one conjunct from the filter evaluated after the scan and computes the
    needed columns from the rest (`Plan::residual`); only for `Int64`, `Text`, `Bool` columns,
    where `Value` equality is SQL equality. `on_rows` restores the full filter. `COUNT(*)` with
    only the indexed conjunct then reads no column; `explain` prints the residual. Without it,
    the executor re-fetched and re-compared the indexed column for every result row.
  - **Interpolation probe** in `Segment::insertion_point`: one probe at
    `from + (id.sequence − row_ids[from].sequence)` before galloping, returning only on exact
    equality (same partition). Positions cost about 45 ns per row before (cache misses of the
    galloping search over the 8 MB `row_ids`), about 12 ns after.
  - `index_scan` with no columns returns the exact ids without any fetch.
- Item 3 results ([phase-7-results.md](../experiments/phase-7-results.md#phase-7c-re-run)):
  V1 7.80× / 6.60× / 5.56× (**confirmed**); V3 lookups 8.2× / 12.2× / 55.4×, counts 51× /
  89× / 214× (**falsified narrowly** at 0.97 % for lookups); V2 confirmed (p99 6.6 / 4.6 ms);
  V4 1.069; C2 7 560 observations, 0 divergences, 1.5 % of candidates rechecked. The V3
  harness change (recheck statistics and the dirty variant) had no separate code review.
- Phase 7c review fix 6 not taken: a clean index row that is not visible in the row store is an
  invariant violation; `index_lookup` and the store fetch panic (`expect`) rather than return a
  result that silently differs from the store. The projection fetch counts and falls back
  because there the row store, which is authoritative, can still answer.

## Review log

| Item | Source | Finding (file:line) | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | 1 (high) prune can clean a row whose unpumped newer version keeps an old bit alive | Row leaves D only if reclaimed or `single` at `H`; deterministic test of the scenario |
| spec | agent review 1 | 2 facet algorithm and own-write overlay unspecified | "Facet counts" section; `candidates` defined by cardinality |
| spec | agent review 1 | 3 D growth, best-case V3/V4, COW cost | Degradation stated; V3 dirty variant, counters in C2; `dirty_clones` |
| spec | agent review 1 | 4 extras fall back to `Value`; dictionary sharing; extras growth | Criterion 1 scoped to dictionary strings; `Arc` shared; extras rebuilt on compaction |
| spec | agent review 1 | 5 `fetch` tombstone, silent fallback, lock scope, projection choice, catalog | Specified; `fetch_fallbacks` asserted 0 |
| spec | agent review 1 | 6 two store locks, row clones, own-row merge | One store pass; no clones; two-way merge specified |
| spec | agent review 1 | 7 test plan gaps | Pinned snapshots; delete-only, reclaimed-row and finding-1 tests; one-bitmap check |
| 1–2 | code review | 1 projection fetch path barely tested | Stress test with a projection, compactions and `index_scan` checks, `fetch_fallbacks == 0` and ≥ 50 projection fetches; differential tests check `index_scan` |
| 1–2 | code review | 2 loom prune model does not check the dirty set | Model run at horizons 2 and 3; asserts row 0 dirty or exact |
| 1–2 | code review | 3 ADR 0008 amendment missing | Written |
| 1–2 | code review | 4 residual filter and interpolation probe not in the spec, untested | Implementation notes; residual and insertion-point tests |
| 1–2 | code review | 5 explain shows the full filter | Prints the residual |
| 1–2 | code review | 6 invariant violation panics in release | Not taken: fail loudly rather than answer differently from the store (implementation notes) |
| 1–2 | code review | 7 `merge_batch` decodes committed text | Output keeps `Dict` columns |
| 1–2 | code review | 8 two store passes | Coverage checked first; one pass when no projection covers |
| 1–2 | code review | 9 bookkeeping | Updated |

## Retro

- The spec review found a real exactness bug in the first dirty-set design (a prune between
  the store applying a commit and the pump). The deterministic test written for it fails with
  the buggy rule, as does the randomized superset test. Reviewing invariants before code paid
  off more here than anywhere in P0.
- Two of the largest wins (the residual filter and the interpolation probe) came from
  profiling after the planned design was in; both were recorded as scope changes. Profiling
  before the spec would have put them in the design.
- V3's remaining gap is result materialization that both paths share; whether the threshold
  should be judged on lookups returning ~10 000 rows is a question for the human review, not
  something to tune toward.

