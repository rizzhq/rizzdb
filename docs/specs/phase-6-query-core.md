# Phase 6 — Query core (M6 slice)

- **Status:** Draft
- **Plan section:** [`docs/prototype-plan.md` → Phase 6](../prototype-plan.md#phase-6--m6-slice-query-core-2-weeks)
- **ADRs:** 0005 (read path and overlay), 0007, 0008, 0009 (own batch type), 0010 (types and
  aggregate semantics)

## Goal and exit criteria

A small query layer over the three access paths: a builder API, batch operators, rule-based
access-path selection with a forced override, and plan printing. The question it answers is
whether one logical query gives the same answer through the row store, a column projection and
the bitmap index, at the same snapshot, with and without the transaction's own writes.

Exit criteria:

1. **Equivalence.** Every generated query in the differential suite returns the reference
   evaluator's result under every *applicable and covered* forced access path, at the same
   snapshot, in read-only and read-write transactions. Float `SUM`/`AVG` are compared with the
   ADR 0010 tolerance; everything else exactly.
2. **Not vacuous.** At least 90 % of forced column and index executions are covered (answered,
   not `NotCovered`); counts per path are recorded and asserted.
3. **Semantics.** Unit tests for ADR 0010: three-valued filters, NULL groups, NaN ordering,
   `SUM(Int64)` overflow, empty inputs, `AVG(Int64)` from the exact sum.
4. **Plans.** Automatic selection follows the rules below (unit tests per rule); `explain`
   prints the chosen plan; a forced path that is not applicable fails with
   `AccessPathUnavailable`, one that is not covered with `NotCovered`.

## Scope

**In scope:** logical query types in `nexdb-core` (`query` module); a reference evaluator in
`nexdb-model`; a new crate `nexdb-query` with batch operators, planner, executor and `explain`;
catalog accessors on `Txn`/`ReadTxn` for the planner; a history op `Query`; the tests above.

**Out of scope:** SQL text, joins, subqueries, expressions in projections or aggregates other
than a column, `HAVING`, `DISTINCT`, cost-based planning, statistics, parallel execution,
index-assisted facets through `facet_counts` (Phase 7 measures facets through the index path).

## Design

### Logical query (`nexdb-core::query`)

```rust
pub enum Expr {
    Column(String),
    Literal(Value),
    Cmp(CmpOp, Box<Expr>, Box<Expr>),   // CmpOp: Eq, Ne, Lt, Le, Gt, Ge
    And(Box<Expr>, Box<Expr>), Or(..), Not(Box<Expr>),
    IsNull(Box<Expr>),
}
pub fn col(name: &str) -> Expr; pub fn lit(v: impl Into<Value>) -> Expr;
impl Expr { fn eq/ne/lt/le/gt/ge(self, other: Expr) -> Expr; fn and/or; fn not; fn is_null }

pub enum AggFunc { Count, Sum, Min, Max, Avg }
pub struct Agg { pub func: AggFunc, pub column: Option<String> }   // None only for COUNT(*)
pub fn count_star() -> Agg; pub fn count/sum/min/max/avg(col: &str) -> Agg;

pub enum AccessPath { Row, Column, Index }

pub struct Query {
    pub table: String,
    pub filter: Option<Expr>,
    pub select: Vec<String>,           // non-aggregate queries; empty = all columns
    pub group_by: Vec<String>,
    pub aggs: Vec<Agg>,
    pub order_by: Vec<(String, Order)>, // output column names
    pub limit: Option<usize>,
    pub force: Option<AccessPath>,
}
// Builder: Query::table("items").filter(..).group_by(["category"]).agg(sum("value"))
//          .select([..]).order_by("x", Order::Desc).limit(10).force_access_path(AccessPath::Column)

pub struct ResultSet { pub columns: Vec<(String, DataType)>, pub rows: Vec<Vec<Value>> }
```

- **Binding** (`Query::bind(&TableDef) -> Result<BoundQuery>`): names resolve to `ColumnId`
  (`UnknownColumnName { name }`); types are checked with no implicit casts (ADR 0010):
  comparison operands must have the same type or one side is a `NULL` literal; `And`/`Or`/`Not`
  need `Bool` operands; `Sum`/`Avg` need `Int64` or `Float64`; `Min`/`Max` any type except `Json`;
  a filter must be `Bool`. Mismatches are `TypeMismatch`-like errors at build time
  (`InvalidQuery { message }`). With aggregates, `select` must be empty and `order_by` may name
  group columns and aggregate output names; aggregate outputs are named `count(*)`, `sum(value)`
  and so on.
- **Semantics** (ADR 0010): comparisons with `NULL` are `NULL`; `Json` supports `=`/`<>` only;
  values compare with the total `Value` order inside one type (NaN after `+inf`); filters keep
  only `TRUE`. `COUNT(*)` counts rows, `COUNT(c)` non-NULL values, `SUM`/`MIN`/`MAX`/`AVG` ignore
  NULLs and return `NULL` over no values. `SUM(Int64)` in `i128`, `NumericOverflow` if it leaves
  `i64`; `AVG(Int64)` is `Float64` from the exact sum. A query with aggregates and no `GROUP BY`
  returns exactly one row, also over zero input rows; with `GROUP BY`, one row per group, NULL
  forming one group.
- **Output order** (defined so results are comparable; SQL leaves it open): `ORDER BY` keys,
  ties broken by `RowId` (non-aggregate) or by the group key (aggregate); without `ORDER BY`,
  `RowId` order or group-key order. `LIMIT` applies last. Ordering uses the total `Value`
  order with `NULL` first.

New errors: `UnknownColumnName { name }`, `InvalidQuery { message }`, `NumericOverflow`,
`AccessPathUnavailable { path }`.

### Reference evaluator (`nexdb-model::query`)

Row-at-a-time over `Vec<(RowId, Row)>` from the model's snapshot view, written independently of
the engine operators. Returns the `ResultSet` and, per output cell, the ADR 0010 tolerance:
`1e-9 * Σ|x| + 1e-12` for float `SUM`, divided by the count for `AVG`, `0` otherwise. A cell
whose `Σ|x|` overflows to infinity is unchecked; non-finite expected results must match exactly.
`matches(expected, tolerance, actual) -> Result<(), String>` compares.

### Execution (`nexdb-query`)

- **Scan** produces `Batch`es (ADR 0009) of the columns the query needs plus `row_ids`:
  - `Row`: point lookup (`get_by_pk`) for a top-level conjunct `pk = literal`; range scan
    (`scan_range`) for `pk` comparison conjuncts; otherwise a full `scan`.
  - `Column`: `scan_projection` on a projection of the table containing every needed column,
    with the one-column `ValueRange` pushdown taken from the first range conjunct on a projected
    column (`col cmp literal`, non-NULL literal, non-`Json`).
  - `Index`: `index_lookup` on an index whose column has a top-level conjunct
    `col = literal` (non-NULL).
  - All three return rows with the write-set overlay applied by the transaction (ADR 0005), so
    operators never see uncommitted state of other transactions.
  - The full filter is always re-evaluated after the scan (pushdowns and index lookups are
    candidate narrowing only).
- **Operators** over `Batch`: `filter` (selection vector from three-valued evaluation, then
  compaction), `project`, `hash_aggregate` (key = group values, accumulators per ADR 0010),
  `sort`, `limit`. Batches are immutable; operators produce new ones.
- **Selection rules** (no statistics in P0), first applicable wins:
  1. `pk = literal` conjunct → `Row` (point lookup).
  2. Index with an `=` conjunct on its column, covering `read_ts` → `Index`.
  3. Projection containing every needed column, covering `read_ts` → `Column`.
  4. Otherwise `Row` (range scan if a `pk` range conjunct exists, else full scan).
  Coverage is checked when planning; if the chosen secondary path then returns `NotCovered`
  (a reset in between), automatic selection falls back to `Row` and counts the fallback.
- **Forced path:** `Index` needs an applicable index, `Column` an applicable projection
  (`AccessPathUnavailable` otherwise); coverage failure is `NotCovered`, never a fallback.
  `Row` is always applicable.
- **Explain:** `explain(txn, &query) -> Plan`, `impl Display for Plan`, one operator per line:

  ```text
  Limit 10
    Sort [sum(value) desc]
      HashAggregate group=[category] aggs=[sum(value)]
        Filter (value > 10)
          ColumnScan items_p pushdown=(value > 10.0)
  ```

### Catalog accessors

`Txn`/`ReadTxn` gain `table_def(t)`, `projections_of(t) -> Vec<ProjectionDef>`,
`indexes_of(t) -> Vec<IndexDef>` at the snapshot's catalog version, and
`projection_covers(p)`/`index_covers(i)` for `read_ts`.

### History changes

- `Op::Query { txn, query: Box<Query> }` behind `HistoryConfig::query_ratio` (default 0, no
  draws). Generated queries on `items`:
  - filters: conjunctions/disjunctions of `category = c`, `value cmp v` (with special floats),
    `id = k`, `id` ranges, `value IS NULL`, `NOT`;
  - shape: plain select (random columns) or aggregates (`count(*)`, `count(value)`,
    `sum/min/max/avg(value)`, `sum(id)`), optional `GROUP BY category`;
  - optional `ORDER BY` and `LIMIT`.
- The engine target runs each query under `Row`, then `Column` and `Index` where applicable
  (after `wait_for_coverage` / `wait_for_index`), and under automatic selection; every answered
  result must match the reference. Histories create both the projection and the index when
  `query_ratio > 0`.
- `OpResult::Query(ResultSet)`; the differential compares query results with `matches`.

## Test plan

| Exit criterion | Tests |
| --- | --- |
| 1, 2 | Differential: 5 000 histories (`query_ratio` 0.3, `gc_ratio` 0.05, capacity 64), read-only and read-write transactions; per forced path answered/not-covered counts; ≥ 90 % covered for column and index; minimums for aggregates, groups, float tolerances used, overlay with own writes. |
| 3 | Unit tests in `nexdb-core`/`nexdb-model`/`nexdb-query`: each ADR 0010 rule on hand-made inputs; property test: operators over random batches equal the reference evaluator. |
| 4 | Planner unit tests per rule; forced unavailable/not-covered paths; `explain` snapshot strings. |

## Open questions

None; resolved by agent judgment (decisions delegated by the user): output order defined by the
rules above; logical types in `nexdb-core` so the model can evaluate them without depending on
the engine; no index-assisted facets in the planner.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-6/<#>`.

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | Logical query types, binding, errors; reference evaluator and `matches` | ADR 0010 unit tests | — | Pending | |
| 2 | `nexdb-query`: operators, scans over the three paths, planner, forced paths, `explain`; catalog accessors | Planner and operator tests; property test vs reference | 1 | Pending | |
| 3 | History `Query` op and differential | Exit criteria 1–2 | 2 | Pending | |

## Implementation notes

Clarifications made during implementation (added by implementation commits).

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| | | | |

## Retro

Filled in at phase close.
