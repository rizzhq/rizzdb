# Phase 6 — Query core (M6 slice)

- **Status:** Implemented (2026-11-01; approved 2026-11-01, agent judgment; decisions delegated by the user)
- **Plan section:** [`docs/prototype-plan.md` → Phase 6](../prototype-plan.md#phase-6--m6-slice-query-core-2-weeks)
- **ADRs:** 0005 (read path and overlay, amended below), 0007, 0008, 0009 (own batch type),
  0010 (types and aggregate semantics)

## Goal and exit criteria

A small query layer over the three access paths: a builder API, batch operators, rule-based
access-path selection with a forced override, and plan printing. The question it answers is
whether one logical query gives the same answer through the row store, a column projection and
the bitmap index, at the same snapshot, with and without the transaction's own writes.

Exit criteria:

1. **Equivalence.** Every generated query in the differential suite returns the reference
   evaluator's result under every *applicable and covered* forced access path and under automatic
   selection, at the same snapshot, in read-only and read-write transactions. Float `SUM`/`AVG`
   are compared with the tolerance below; everything else exactly (including errors).
2. **Not vacuous.** At least 90 % of forced column and index executions are covered, and absolute
   minimums hold for answered column and index executions per query shape (plain, aggregate,
   with own writes), for applicability, and for the representation counters that prove the real
   machinery ran (merged and pruned column scans, post-compaction scans, index false positives).
3. **Semantics.** Unit tests for ADR-0010: three-valued filters, NULL groups, NaN ordering,
   `SUM(Int64)` overflow, empty inputs, `AVG(Int64)`, ordering under `Asc`/`Desc`.
4. **Plans.** Automatic selection follows the rules below (unit tests per rule); `explain`
   prints the chosen plan; a forced path that is not applicable fails with
   `AccessPathUnavailable`, one that is not covered with `NotCovered`.

## Scope

**In scope:** logical query types in `rizzdb-core` (`query` module); a reference evaluator in
`rizzdb-model`; a new crate `rizzdb-query` with typed batch kernels, planner, executor and
`explain`; a `Reader` trait implemented for `Txn` and `ReadTxn`; a history op `Query`; the tests
above.

**Out of scope:** SQL text, joins, subqueries, expressions in projections or aggregates other
than a column, `HAVING`, `DISTINCT`, cost-based planning, statistics, parallel execution,
index-assisted facets through `facet_counts`, a separate operator-vs-reference property test (the
differential covers it).

## Design

### Logical query (`rizzdb-core::query`)

```rust
pub enum Expr { Column(String), Literal(Value), Cmp(CmpOp, Box<Expr>, Box<Expr>),
                And(..), Or(..), Not(Box<Expr>), IsNull(Box<Expr>) }
pub fn col(name: &str) -> Expr; pub fn lit(v: impl Into<Value>) -> Expr;  // floats canonicalized
impl Expr { fn eq/ne/lt/le/gt/ge/and/or/is_null } impl std::ops::Not for Expr
pub enum AggFunc { Count, Sum, Min, Max, Avg }
pub struct Agg { pub func: AggFunc, pub column: Option<String> }   // None only for COUNT(*)
pub enum AccessPath { Row, Column, Index }
pub struct Query { table, filter, select, group_by, aggs, order_by: Vec<(String, Order)>,
                   limit, force: Option<AccessPath> }               // with builder methods
pub struct ResultSet { pub columns: Vec<(String, DataType)>, pub rows: Vec<Vec<Value>> }
```

- **Binding** (`Query::bind(&TableDef) -> Result<BoundQuery>`): names resolve to `ColumnId`
  (`UnknownColumnName`). No implicit casts (ADR-0010); violations are `InvalidQuery`:
  - comparison operands have the same type, or one side is a `NULL` literal (the comparison is
    then `NULL`); `Json` supports only `=`/`<>`;
  - `And`/`Or`/`Not` operands and the filter are `Bool` or a `NULL` literal (`filter(lit(NULL))`
    keeps no rows);
  - `Sum`/`Avg` need `Int64` or `Float64`; `Min`/`Max` any type except `Json`;
  - `GROUP BY` and `ORDER BY` on `Json` are rejected; duplicate output names are rejected;
  - with aggregates `select` must be empty; `order_by` names an output column (group columns and
    aggregate outputs named `count(*)`, `sum(value)`, …).
- **Semantics** (ADR-0010): three-valued logic, filters keep only `TRUE`; values compare with the
  total `Value` order within one type (NaN after `+inf`, `-0.0 = 0.0` after canonicalization).
  `COUNT(*)` counts rows, `COUNT(c)` non-NULL values; `SUM`/`MIN`/`MAX`/`AVG` ignore NULLs and are
  `NULL` over no values. `SUM(Int64)` in `i128`, `NumericOverflow` if it leaves `i64`, raised
  even if `LIMIT` would drop that group. `AVG(Int64)` = `(sum as f64) / (count as f64)` with the
  exact `i128` sum (one rounding each, pinned so paths agree exactly). A query with aggregates
  and no `GROUP BY` returns one row, also over zero input rows; with `GROUP BY`, one row per
  group, NULL forming one group.
- **Output order** (defined so results are comparable): the comparator is the total `Value` order
  (NULL lowest), reversed per key for `Desc`; ties are broken by ascending `RowId`
  (non-aggregate) or ascending group key (aggregate); without `ORDER BY` that tie-break is the
  order. `LIMIT` applies last. Every scan's output is normalized to `RowId` order before the
  operators (the range scan returns key order).

### Reference evaluator (`rizzdb-model::query`)

Row at a time over the bound query and the rows the transaction sees (taking the `TableDef`
through the bound query, so Phase 7 reuses it). Per output cell a tolerance:

- exact (`0`) for everything except float `SUM`/`AVG`;
- float `SUM`/`AVG` with only finite inputs: exact if every input is integral and `Σ|x| < 2^53`
  (the sum is exact in any order); otherwise `1e-9 * Σ|x| + 1e-12` (divided by the count for
  `AVG`); unchecked if `Σ|x| > f64::MAX / 2` (some order can overflow);
- with infinite or NaN inputs: the result is order-independent (NaN if any NaN or both
  infinities, else the infinity), so exact — unless the finite part can overflow (unchecked).

`matches(expected, actual)` compares shape, then cells by `Value` equality (canonical bits) or
within tolerance.

### Execution (`rizzdb-query`)

- **Conjunct extraction** (shared by every rule): flatten top-level `And` only (never under `Not`
  or `Or`); a usable conjunct is `Column op Literal` or `Literal op Column` (mirrored), with
  `op ∈ {=, <, <=, >, >=}` (never `<>`) and a non-NULL literal.
- **Scans** produce rows in `RowId` order with the transaction's write-set overlay, then `Batch`es
  (ADR-0009) of the needed columns:
  - `Row`: point lookup (`get_by_pk`) for a pk `=` conjunct; range scan (`scan_range`) for pk
    range conjuncts with their bounds intersected (an empty intersection returns no rows);
    otherwise a full `scan`.
  - `Column`: `scan_projection` on a projection containing every needed column, with a
    `ValueRange` pushdown from the first usable range conjunct on a projected non-`Json` column.
  - `Index`: `index_lookup` on an index whose column has a usable `=` conjunct.
  - Narrowing (pk, pushdown, index) only selects candidates; the full filter is always
    re-evaluated after the scan.
- **Operators** over `Batch`: `filter` produces a selection vector, which downstream operators
  consume (materialized only at the output); `project`, `hash_aggregate`, `sort`, `limit`.
  **Typed kernels** are required for `Cmp(column, literal)` on `Int64`/`Float64`/`Text` and for
  `COUNT`/`SUM` on `Int64`/`Float64` over `ColumnVec` (no per-row `Value` construction), so
  Phase 7 measures representations, not boxing. Other expressions may evaluate through `Value`.
- **Selection rules** (no statistics in P0), first applicable wins:
  1. pk `=` conjunct → `Row` (point lookup);
  2. index with a usable `=` conjunct → `Index` (any `=` counts as selective in P0; under Zipf
     the top category also takes it — Phase 7 measures V3 with forced paths);
  3. projection containing every needed column → `Column`;
  4. otherwise `Row` (range scan if a pk range conjunct exists, else full scan).
  No coverage check at planning. Execution tries the chosen secondary path; on `NotCovered` it
  re-runs on `Row` and records the fallback (shown by `explain_analyze` as `(fallback: Row)`).
- **Forced path:** `Index` and `Column` need an applicable index or projection
  (`AccessPathUnavailable` otherwise); `NotCovered` is returned, never a fallback. `Row` is always
  applicable.
- **Explain:** `explain(reader, &query) -> Plan`, `impl Display for Plan`, one operator per line,
  for example:

  ```text
  Limit 10
    Sort [count(*) desc]
      HashAggregate group=[category] aggs=[count(*), sum(value)]
        Filter (value > 10.0)
          ColumnScan items_p pushdown=(value > 10.0)
  ```

- **`Reader` trait** (in `rizzdb-query`, implemented for `Txn` and `ReadTxn`): table definition,
  projections and indexes of a table at the snapshot's catalog version, and the scans above.

### ADR-0005 amendment

The write-set overlay lives in the `Txn` access methods (row scan, range scan, point lookup,
projection scan, index lookup), each with the path's narrowing predicate as the overlay's `keep`;
the query executor always re-evaluates the full filter on their output. This replaces "the
executor applies one overlay"; the differential checks that all paths agree with own writes.

### History changes

- `Op::Query { txn, query: Box<Query> }` behind `HistoryConfig::query_ratio` (default 0, no
  draws). With `query_ratio > 0`, 70 % of generated `value`s are small integers (`-1000..1000`)
  so float sums are compared exactly; the rest keep the special and random-bit values.
- Generated queries on `items` (projection `(id, category, value)`, index on `category`):
  - filters: 50 % have a top-level `category = c` conjunct; further conjuncts or disjunctions of
    `value cmp v`, `id = k`, `id` ranges, `value IS NULL`, `NOT`, and occasionally a `NULL`
    literal;
  - plain selects draw columns mostly from the projected ones (`payload` in 10 %);
  - aggregates: `count(*)`, `count(value)` (always with `sum`/`avg(value)`), `sum/min/max/avg`
    of `value` and `id`, grouped by nothing, `category`, `value` or `category, value`;
  - `ORDER BY` only on non-tolerant outputs (never on float `sum`/`avg`), optional `LIMIT`.
- The history config of the differential sets `projection_ratio` and `index_ratio` too, so
  pumps, compactions, rebuilds and resets interleave with queries.
- The engine target runs every query under `Row`, `Column`, `Index` (each after
  `wait_for_coverage`/`wait_for_index` where applicable) and automatic selection; every answered
  result, and every error, must match the reference. `OpResult::Query(Result<ResultSet, Error>)`
  holds the `Row` result; the others are checked inside the target and counted.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1, 2 | Differential: 5 000 histories (`query_ratio` 0.3, `projection_ratio` 0.2, `index_ratio` 0.2, `gc_ratio` 0.05, stream capacity 3); per path applicable / answered / not-covered counts per shape; ≥ 90 % covered; minimums for column merged, pruned and post-compaction scans during queries, index false positives, own-write queries per path, auto fallbacks. |
| 3 | Unit tests in `rizzdb-core` (binding) and `rizzdb-model` (reference) for each ADR-0010 rule; kernel unit tests in `rizzdb-query` against the reference on hand-made batches. |
| 4 | Planner unit tests per rule and per conjunct shape (`NOT(category = c)`, `category = c OR id = 1`, `id = NULL`, `id <> 5`, `5 < id`, intersected and empty pk ranges); forced unavailable / not-covered paths; `explain` strings. |

## Open questions

None; resolved by agent judgment (decisions delegated by the user): output order and tolerance
rules above; logical types in `rizzdb-core` so the model evaluates them without depending on the
engine; no plan-time coverage check; ADR-0005 amended.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-6/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Logical query types, binding, errors; reference evaluator and `matches` | ADR-0010 unit tests | — | Reviewed | |
| 2 | `rizzdb-query`: `Reader`, conjunct extraction, scans, typed kernels, operators, planner, forced paths, `explain` | Planner, conjunct and kernel tests | 1 | Reviewed | |
| 3 | History `Query` op and differential | Exit criteria 1–2 | 2 | Reviewed | |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

- Item 2: kernels are tested through the cross-path tests in `crates/rizzdb-query/tests/query.rs`
  (every applicable forced path and auto against the reference evaluator on hand-made data,
  with own writes and through a read-only view) instead of separate batch-level tests.
- Item 2: groups are collected in a hash map and emitted sorted by key; float sums accumulate in
  `RowId` order on every path, like the reference, so in practice they agree bit for bit — the
  tolerance is kept for robustness, not relied upon.
- Item 2: `explain` prints the plan without executing; the automatic fallback is reported by
  `execute_traced` (`Trace { path, fallback }`) rather than an `explain_analyze` form.
- Item 3: the differential lives in `rizzdb-query` (the model and `rizzdb-txn` cannot depend on
  it); the shared `EngineTarget` gets a query hook. The row-path result is compared with the
  reference (`result_matches`, tolerance-aware); column, index and auto results are compared
  with the row-path result exactly, which holds because every path sums in `RowId` order.
  Representation counters are attributed to queries by deltas around each forced execution.
- Item 3, observed on 2026-11-01 (5 000 histories): 31 812 queries, 0 errors (overflow is
  unit-tested only). Column: 30 192 applicable, 28 210 answered (93.4 %), 14 835 aggregate,
  13 375 plain, 5 379 with own writes. Index: 15 853 applicable, about 15 100 answered (95.2 %),
  7 480 aggregate, 7 605 plain, 3 013 with own writes. Auto: 1 387 fallbacks after
  `NotCovered`; paths row 6 882 / column 11 705 / index 12 794. During queries: 14 106 merged,
  15 441 post-compaction and 9 091 pruned column scans; 2 623 index false positives. Minimums
  at about 25 %.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review 1 | H1 float tolerance vacuous on random-bit values; specials made sums unchecked | Small-integer values in query histories with exact comparison; special outcome exact; `count(value)` beside `sum`/`avg` |
| spec | agent review 1 | H2 ORDER BY/LIMIT on tolerant outputs ill-defined | Not generated; rule stated |
| spec | agent review 1 | H3 range scan returns key order | Scans normalized to `RowId` order |
| spec | agent review 1 | H4 pk/pushdown rules accepted NULL, `<>`, non-top-level conjuncts | Shared conjunct extraction; intersected pk bounds; tests per shape |
| spec | agent review 1 | H5 differential never compacts, rebuilds or resets | Projection and index ratios set; counter minimums |
| spec | agent review 1 | H6 queries rarely applicable to column/index | Biased generator; absolute minimums per shape |
| spec | agent review 1 | M1 plan-time coverage check untestable check-then-act | Dropped; execution falls back on `NotCovered` |
| spec | agent review 1 | M2 NULL/NaN groups never generated | `GROUP BY value` and `category, value` |
| spec | agent review 1 | M3 `Desc` ordering ambiguous | Reversed total order per key, ascending tie-break |
| spec | agent review 1 | M4 `AVG(Int64)` formula not pinned; Int64 aggregates thin | Formula pinned; `avg/min/max(id)` generated |
| spec | agent review 1 | M5 contradicts ADR-0005/ADR-0009 | ADR-0005 amended; selection vectors consumed downstream |
| spec | agent review 1 | M6 per-row `Value` evaluation would skew Phase 7 | Typed kernels required for comparisons and `COUNT`/`SUM` |
| spec | agent review 1 | M7 Phase 7 schema reuse; index rule vs "selective" | Reference takes the bound query; rule documented |
| spec | agent review 1 | L1–L4 binding gaps, NaN equality, overflow with LIMIT, near-MAX sums | Defined in Binding/Semantics/Reference |
| spec | agent review 1 | Cuts: coverage accessors, operator property test, duplicate accessors | Taken: `Reader` trait, no accessors, no separate property test |
| 2 | code review | Bool-column, Text-range and compound IS NULL kernel branches untested (mutants survived) | Multi-type table test on every path; generator adds `category` ranges and `(value cmp v) IS NULL` |
| 2 | code review | Index narrowing to `=` unenforced by any test (mutant survived) | Forced index on a `name` range is `AccessPathUnavailable`; generated `category` ranges |
| 1 | code review | Reference shares `Query::bind` with the engine | Hand-computed output shapes in the reference tests (default select, ORDER BY aggregate then Desc group, output types) |
| 3 | code review | Differential never sees an error; `ReadTxn` not in the differential | Grouped overflow with LIMIT on every path; queries in write-free transactions also run through `read_at` at the same snapshot |
| 3 | code review | Other paths compared with the row path, not the reference | Accepted: the row path is compared with the reference; exact cross-path equality is stricter while summation order is shared (noted) |
| 3 | code review | `answered_own_writes` counts any buffered write; auto paths not asserted | Auto column/index minimums added; own-write label kept with this caveat |
| 2 | code review | Grouping cloned the key per row | Lookup before insert |

## Retro

- Forced access paths plus a reference evaluator made the planner's correctness testable independently of plan choice; the coverage share of forced paths (93-95 %) should be tracked as a minimum.
- Float aggregate tolerance needed a careful definition (exact integral sums, exact specials, unchecked beyond MAX/2); decide numeric semantics in the spec before writing the differential test.
- Removing an unreachable minimum (query errors) was the right call; minimums must be reachable by construction.
