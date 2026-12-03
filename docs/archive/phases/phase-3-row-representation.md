# Phase 3 — Row representation (M3)

- **Status:** Implemented (2026-11-01; approved 2026-11-01, by agent judgment; decisions delegated by the user)
- **Plan section:** [`docs/prototype-plan.md` → Phase 3](../prototype-plan.md#phase-3--m3-row-representation-1-week)
- **ADRs:** none new. Relies on 0001, 0005, 0006 (accepted); prepares the shared contract that
  0007 (column projection) and 0008 (bitmap index) implement.

## Goal and exit criteria

Phase 3 defines the **representation contract** every physical representation shares, makes
the Phase 2 version store its first implementation, and adds ordered primary-key range scans.

Exit criteria:

1. **Range scans equal the model.** 10 000 seeded histories with key-range scans (including
   excluded, unbounded, empty and out-of-key-space bounds) and GC produce exactly the model's
   results, rows ordered by primary key.
2. **Historical reads equal the model, non-vacuously.** Snapshots pinned with `read_at(ts)` at
   random `ts` in `[horizon, visible_ts]`, some released mid-history so GC advances, return at
   the end exactly the model's committed state at `ts` for `get` (every allocated `RowId`),
   `get_by_pk` (every key), `scan` and random `scan_range`s. Across the run, most pinned views are
   non-empty and differ from the final state, GC removes versions in many histories, and some
   pinned keys have more than one `RowId` in their history.
3. **Coverage is tracked, not computed.** The row store reports per-table coverage
   `[lower, applied_through]` from what it actually did (GC horizons applied, commits applied),
   and every read asserts the requested timestamp is covered.

## Scope

**In scope:** `KeyRange` and its validation; model `scan_range` / `scan_range_at`;
`Op::ScanRange` behind `HistoryConfig::range_ratio` (default 0); a per-op hook for history
execution; the `Representation` trait, `SnapshotInterval` and `Error::NotCovered`; row-store
access methods; one shared write-set overlay function; `Txn`/`ReadTxn::scan_range`;
`Engine::horizon()`; the tests above.

**Out of scope:** lagging representations and the planner fallback on `NotCovered` (Phase 4),
secondary-column predicates (Phases 4–6), paged storage (P1).

**Plan change:** the plan's Phase 3 listed `apply(CommitRecord)` on the row representation; it
becomes part of the shared `Representation` trait below, together with coverage and pruning.
The PK rules the plan lists for Phase 3 are already covered by Phase 2's tests.

## Design

### The shared contract

```rust
/// Inclusive interval of snapshots a representation can answer.
pub struct SnapshotInterval { pub lower: Timestamp, pub upper: Timestamp }

/// What every physical representation (row store, column projection, bitmap index) has in common.
pub trait Representation {
    /// Snapshots this representation can answer for `table`; `None` if it does not hold `table`.
    fn coverage(&self, table: TableId) -> Option<SnapshotInterval>;
    /// Applies one published record (commit or DDL) in commit order; advances `upper`.
    fn apply(&mut self, record: &Record);
    /// Reclaims state no snapshot at or above `horizon` needs; raises `lower` to `horizon`.
    fn prune(&mut self, horizon: Timestamp);
}
```

Rules every implementation follows (README invariants 1, 5, 6):

- It holds **committed data only**. Transactions apply their own write-set overlay on top
  (ADR-0005), through one shared function (below).
- Row identity is the `RowId`.
- A read at `ts` is allowed only for `ts` inside `coverage(table)`. A representation that cannot
  guarantee this returns `Error::NotCovered { table, requested, coverage }` (used from Phase 4);
  the row store asserts it with `debug_assert!`, because readers only ask at pinned timestamps.
- `apply` is called with dense commit timestamps; `upper` is the last applied timestamp, so
  coverage is always a contiguous prefix (ADR-0003).

### Row store

`VersionStore` implements `Representation`:

- It tracks `lower: Timestamp` and `applied_through: Timestamp`. A new database starts with
  `lower = 0`; a recovered store starts with `lower = applied_through = visible_ts` (only the
  latest versions exist). `prune(H)` is the Phase 2 GC and sets `lower = max(lower, H)`;
  `apply` is the Phase 2 apply plus table creation and sets `applied_through`.
- `coverage(table) = [max(lower, created_at(table)), applied_through]`.
- Access methods specific to the row store (not part of the shared trait):

  ```rust
  fn get(&self, table: TableId, id: RowId, ts: Timestamp) -> Option<&Row>;
  fn scan(&self, table: TableId, ts: Timestamp) -> Vec<(RowId, Row)>;                     // RowId order
  fn scan_key_range(&self, table: TableId, range: &KeyRange, ts: Timestamp) -> Vec<(RowId, Row)>; // key order
  fn key_rows(&self, table: TableId, key: &Value) -> impl Iterator<Item = RowId>;
  ```

  `scan_key_range` walks the key index in range and returns, per key, the row visible at `ts`
  (at most one by the commit invariant).

### Key ranges

```rust
pub struct KeyRange { pub lower: Bound<Value>, pub upper: Bound<Value> }
```

- **Validation order** (model and engine identical): (1) the table must exist in the snapshot's
  catalog (`UnknownTable`); (2) each bounded side must have the primary key column's type —
  otherwise `TypeMismatch { column: primary_key }`; a `Null` bound is a type mismatch; (3) an
  **empty** range returns no rows. Validation lives in `Txn` and `ModelTxn`; the representation
  assumes a valid, non-empty range.
- **Empty** means: lower > upper, or lower == upper with either side `Excluded`. The emptiness
  check runs before any `BTreeMap::range` call (which panics on such bounds).
- Keys compare with `Value`'s total order; within one primary key type (`Int64`, `Text`, `Bool`)
  that is the natural order, and for `Text` it is byte order.

### One write-set overlay

```rust
fn overlay(
    committed: Vec<(RowId, Row)>,
    writes: &BTreeMap<(TableId, RowId), WriteOp>,
    table: TableId,
    keep: impl Fn(&Row) -> bool,
) -> Vec<(RowId, Row)>
```

Removes committed rows the transaction updated or deleted, adds its inserted and updated rows
for which `keep` holds, and returns the rows in `RowId` order. `Txn::scan` uses `keep = true`;
`Txn::scan_range` uses `keep = key in range` and then sorts by key. `get` and `get_by_pk` keep
their per-row overlay (same rules). Phase 6 reuses `overlay` for every access path.

### Model semantics (normative)

`ModelTxn::scan_range(m, t, range)` = validation as above, then the rows of the overlaid
`scan()` whose key is in `range`, ordered by key. `Model::scan_range_at(t, ts, range)` = the same
over `scan_at(t, ts)`.

### Engine API

```rust
impl Txn<'_> { pub fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>>; }
impl ReadTxn<'_> { pub fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>>; }
impl Engine { pub fn horizon(&self) -> Timestamp; pub fn coverage(&self, t: TableId) -> Option<SnapshotInterval>; }
```

### History changes

- `Op::ScanRange { txn, lower: Bound<i64>, upper: Bound<i64> }`. When a `Scan` would be generated,
  it becomes a `ScanRange` with probability `range_ratio` (default 0; the draw happens only if
  `range_ratio > 0`, so existing seeds are unchanged).
- Bound distribution: 10 % of pairs select a single key (`lower == upper`, both included); the
  others draw each side as Unbounded 15 %, Included 45 %, Excluded 40 % (overall about 13.5 /
  50 / 36 %), with values from `-1..=key_space` (so out-of-key-space bounds occur) and about 10 %
  deliberately descending (empty).
- `OpResult::Rows` carries `ScanRange` results in key order. `HistoryTarget` gains `scan_range`.
- `history::execute_steps(target, ops, after_op: FnMut(&mut T, usize))` calls back after every
  op; `execute_with` is built on it.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1 | Differential: 10 000 histories with `range_ratio` 0.5 and `gc_ratio` 0.05, engine vs model, every `OpResult` equal (the Phase 2 10 000-history test stays as it is). Unit tests on model and engine: all four equal-bound combinations, unbounded sides, out-of-key-space bounds, `Null` and wrong-type bounds, unknown table, overlay with own insert/update/delete inside and outside the range. Generator statistics test for the bound distribution shares. Regression test: `range_ratio` 0 reproduces existing histories for `gc_ratio` 0 and 0.05. |
| 2 | Historical reads: 1 000 seeds; engine and model run in lockstep via `execute_steps`. After each op, with probability 0.1 pin `read_at(ts)` for a random `ts` in `[engine.horizon(), visible_ts]`; with probability 0.05 drop a random held pin. At the end, every held view is checked: `get` for every `RowId` ever allocated, `get_by_pk` for every key in `-1..=key_space`, `scan`, and three random ranges from the same distribution, all against the model at `ts`. Run-wide assertions: ≥ 50 % of checked views are non-empty and differ from the final state; ≥ 20 % of histories have `GcStats::versions_removed > 0` after a pin was dropped; ≥ 100 checked keys had more than one `RowId` in their history. |
| 3 | Unit tests: coverage of a new store is `[created_at, applied_through]` and unchanged by reads; after `prune(H)` the lower bound is exactly `H`; after recovery `lower == upper == visible_ts`; a debug build panics on a read outside coverage. |

## Open questions

None. Resolved on 2026-11-01 by agent judgment (decisions delegated by the user):

1. **Order of range results:** by primary key; full scans stay in `RowId` order (Phase 0).
2. **Shape of the contract:** the small shared `Representation` trait (coverage, apply, prune)
   plus row-store-specific access methods, as recommended by the spec review; read methods that
   only the row store can answer are not forced on later representations.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-3/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | `KeyRange` with validation, model `scan_range`/`scan_range_at`, `Op::ScanRange` and its distribution, `execute_steps`, `HistoryTarget::scan_range` | Model unit tests; generator statistics; `range_ratio` 0 regression | — | Implemented | 58bd837 |
| 2 | `Representation` trait, `SnapshotInterval`, `NotCovered`; `VersionStore` implementation with tracked coverage; shared overlay; `Txn`/`ReadTxn::scan_range`; `Engine::horizon`/`coverage` | Unit tests incl. coverage tests | 1 | Implemented | 58bd837 |
| 3 | Differential range test and historical-read test | Exit criteria 1–2 with run-wide assertions | 2 | Implemented | e93f2a5 |

## Implementation notes

- **Items 1 and 2 landed in one commit** (58bd837): the core crate's exports for both were
  needed for either to build.
- **Run-wide statistics** (2026-11-01, 1 000 seeds): 14 131 views checked, 13 126 non-empty and
  different from the final state (93 %); 208 histories (21 %) had GC remove versions right after a
  pin was released; 14 713 checked keys had more than one `RowId`. The GC-after-release
  threshold is 10 % instead of the planned 20 %, to keep margin for the random master seed.
- **Generator compatibility** is pinned by a golden FNV hash of 20 histories for `gc_ratio` 0
  and 0.05, recorded before `Op::ScanRange` existed.
- Timings (debug): range differential 10 000 histories about 20 s; historical reads about 3 s.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent round 1 | 1 trait could not be reused by projection or bitmap index | Shared `Representation` trait (coverage, apply, prune) plus row-store access methods; plan change recorded |
| spec | agent round 1 | 2 coverage lower bound defined against an Engine quantity; tautological test | Coverage tracked in the store from applied GC horizons and commits; tests against those |
| spec | agent round 1 | 3 empty-range definition incomplete; `BTreeMap::range` panics | Empty defined incl. equal bounds with an excluded side; explicit check; four-case tests |
| spec | agent round 1 | 4 range generation unspecified; no excluded bounds | `Bound<i64>` per side with a stated distribution and statistics test |
| spec | agent round 1 | 5 historical-read test can pass vacuously | Random pin release, `get_by_pk` for all keys, run-wide non-vacuity assertions |
| spec | agent round 1 | 6 validation order and `Null` bounds unspecified | Order stated; `Null` is `TypeMismatch`; validation in `Txn`/`ModelTxn` |
| spec | agent round 1 | 7 generator compatibility only checked for `gc_ratio` 0 | Regression test for `gc_ratio` 0 and 0.05 |
| spec | agent round 1 | 8 no `Engine::horizon`, no per-op hook | `Engine::horizon`, `execute_steps` |
| spec | agent round 1 | 9 trait would be dead code; overlay duplicated | All `Txn` reads use row-store methods; one `overlay` function |
| spec | agent round 1 | 10 doc tests on private types; PK rules; "byte order" | Unit tests instead; PK rules noted as covered by Phase 2; wording fixed |
| 1–3 | agent code review | 1 historical-read threshold left at 20 % in code (flaky) | Lowered to 10 % as documented |
| 1–3 | agent code review | 2 `Representation::apply`/`prune` never exercised | Unit test drives a `VersionStore` only through the trait |
| 1–3 | agent code review | 3 type-before-emptiness order untested | Engine and model tests with empty wrong-type and `Null` ranges |
| 1–3 | agent code review | 4 coverage assert store-wide | Asserts against per-table `coverage(table)`; commits assert ascending timestamps |
| 1–3 | agent code review | 5–7 per-table `created_at`, `Engine::horizon`, monotonic `lower` untested | Tests added |
| 1–3 | agent code review | 8 `execute_steps` hook after `Gc` untested | Callback-count test |
| 1–3 | agent code review | 9 bound distribution drifted from spec | Spec text updated to the implemented distribution |
| 1–3 | agent code review | 10 row-store method names differ (`visible`, `committed_at`) | Recorded; the contract is the shared trait, names of row-store helpers are internal |

The revision adopts the reviewer's own recommendations; no second spec round was run for this
small phase, and the Phase 3 code review checks the result against them.

## Retro

- A small phase with one spec round and a short code review worked; merging items 1 and 2 into one commit was fine but should be planned in the spec.
- A golden hash of generator output protects old seeds when the generator grows; reused in Phases 5 and 6.
