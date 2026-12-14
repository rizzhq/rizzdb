---
id: ISS-d931
title: "Joins plan into the operator tree over TypedExpr instead of execute_logical and the expression join loop"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-gkw3]
split-from: ISS-gkw3
created: 2026-12-14
adrs: [ADR-0070]
closed: 2026-12-14
---

# ISS-d931 — Joins plan into the operator tree over TypedExpr instead of execute_logical and the expression join loop

## Goal

Joins run outside the operator pipeline: `execute_logical` evaluates `LogicalPlan::Join`
trees, and `expr_eval/scan.rs::exec_joins_with_expr_on` joins rows for outer joins whose `ON`
is not a column equality, each with its own scoping, budgeting and cancellation. After ISS-gkw3
the typed operators sit only above a single-table scan.

When this issue closes, every join (inner, `LEFT`, `NATURAL`, `LEFT SEMI` / `LEFT ANTI`, with an
equality key and any residual `TypedExpr` `ON`) is a physical operator in the same tree as the
scans and the typed operators (cf. `refs/duckdb/src/execution/physical_plan_generator.cpp`),
built from the bound plan's joins and `BindScope` slots; `execute_logical` and
`exec_joins_with_expr_on` are deleted, and the join operators poll `ExecCtx` and charge the query
pool per batch.

## Plan and progress

Join execution today:
- `execute_logical` (`join.rs`, with `join/stream.rs` and `join/lookup.rs`) evaluates the
  logical binder's `LogicalPlan::Join` trees. That binder (`binder.rs`) has its own `BoundExpr`
  language, so an `ON` it cannot express makes the SQL layer route the statement elsewhere.
- `exec_joins_with_expr_on` joins full row sets in a nested loop for outer joins whose `ON` is
  not a column equality. The aggregate row loop sits on top of it.

A `TypedExpr` residual on `LogicalPlan::Join` would have to survive every rewrite in
`rewrite.rs` that moves or prunes columns, so the joins move off `LogicalPlan` instead.

Steps:
1. A join tree built from the bound plan (`BoundSelect` joins and `BindScope` slots):
   - Leaves are single-table physical scans with their own pushed conjuncts.
   - Each join step has equality keys (left slot, right slot of comparable types) and a
     residual coerced `TypedExpr` over the combined slots.
   - Execution is left-deep: build sides are materialized and charged to the query pool, and
     the probe side streams batch by batch, polling cancellation per batch.
   - Output columns are the input scope's slots, with `SEMI` / `ANTI` right sides dropped as
     `close_join` does.
   - The expression scan and `vec_agg` consume this stream as their input. This replaces
     `exec_joins_with_expr_on` and the join loop in `expr_eval/scan.rs`.
2. Plain join statements run on the same tree. Port the access-path work of `execute_logical`
   onto its steps:
   - key lookups of a small build side;
   - `LIMIT` over primary-key lookups;
   - the larger side as the probe;
   - the `Int64` columnar hash.

   Measure with `eshop-analytics` and the join benches against the parent. Then delete
   `execute_logical` and the `LogicalPlan::Join` evaluation.


Step 2 design (the tree runs every join statement):
- **Conjunct placement.** Each `WHERE` conjunct runs at the first step where all its slots exist:
  - a conjunct on one leaf that no `LEFT JOIN` null-supplies is pushed into that leaf's scan;
  - one that lands at an inner step joins that step's `ON`, so it can become a key;
  - any other is a filter after that step.
  An `ON` conjunct on the right leaf alone is pushed into that leaf.
- **Leaf scans.** Pushed conjuncts lower to the planner's `BoundExpr` where they can, so leaves
  keep index, key-range and columnar access paths. The rest filter the leaf's batches.
- **Column pruning.** Only slots that a key, residual, filter, item, order key or aggregate reads
  are scanned and carried.
- **Probe and build sides.**
  - The larger side probes.
  - When one side of a single-key equality is keyed by primary key or an index, the other side
    is read first. If it is small, its keys become an `IN` list on the keyed side, and the
    planner chooses the key reads.
  - A single `Int64`-backed key hashes on `i64`.
- **`ORDER BY` on the first table with `LIMIT`.** When every join is on the right table's
  primary key (each probe row then yields at most one row), the first table is read in order a
  window at a time and the joins are key reads. The window doubles while inner joins drop rows.
- **Consumers.** `vec_agg` folds the tree's stream. Plain statements evaluate items and order
  keys over it, then apply `DISTINCT` / `OFFSET` / `LIMIT`.
- **Benchmark.** A join plan with `items` (50k), `orders` (200k, `item_id` indexed) and `cats`
  (20) covers: point probe, small build, range, `ORDER BY ... LIMIT`, a star aggregate, an
  expression aggregate, `LEFT ... IS NULL`, `SEMI` with a residual, an inner residual, and a
  filtered row join.

## Outcome

Every join statement runs on the bound join tree (`sql/join_tree.rs`, ADR-0070):
- Removed:
  - `execute_logical`'s join evaluation (`join.rs`, `join/stream.rs`, `join/lookup.rs`);
  - `LogicalPlan::Join` and the logical binder's join building;
  - the join pushdown in `rewrite.rs`;
  - the expression interpreter's join handling.
- `execute_logical` remains for single-table logical plans (HAVING / sort / project over an
  aggregate) in `logical_exec.rs`.
- A join that does not plan as a tree fails with the binder's error or "unsupported join"; there
  is no fallback executor.
- `EXPLAIN` and `EXPLAIN ANALYZE` print the tree (joins left-deep over each leaf's physical
  scan). The tree counts `join_build_rows` / `join_probe_rows`.
- `pg_class` gained `relpartbound` (NULL), which psql's `\d` reads and which the old
  interpreter never resolved.
- `tests/fast/hash_join.rs` (logical-plan API) is ported to SQL in `sql/joins.rs`:
  - the randomized nested-loop oracle over all four join kinds, keys and a residual;
  - the build side charged to the query pool.

  The three-way e-shop aggregate was already covered there.

Edge statements match the previous build (derived tables, CTEs, correlated subqueries with
joins, `EXISTS`, functions in `ON`, `UNION`, `OR` in `ON`, comma / `CROSS JOIN`, `IN
(subquery)`, `DISTINCT ... ORDER BY ... LIMIT`, `LEFT` / `SEMI`). A three-way self join that
exceeded the 64 MiB budget on the old path now runs.

Measurements (same host, alternating; parent `83e4f10`):

| Benchmark | Change |
|---|---|
| `eshop-analytics`, 1M lines (Q1–Q3 warm medians) | in noise, slightly faster (Q2 4.70 → 4.47 ms) |
| `j_pk_point` | −17% |
| `j_small_build` | −52% |
| `j_agg_star` | −73% |
| `j_agg_2` | −69% |
| `j_left_null` | −61% |
| `j_semi` | −22% |
| `j_residual` | −13% |
| `j_range_rows`, `j_rows_all` | in noise |
| `j_limit_order` | 35 → 40 µs median; +4.5% instructions per query (callgrind) |

`j_limit_order`'s extra work is the generic key read (planner `IN` list → batch get → hash build)
in place of the old dedicated primary-key lookup. It is part of the short-query debt the
milestone closeout measures against `046e439`.

Lines: −4,174 / +489 in this step.

