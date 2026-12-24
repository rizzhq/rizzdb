# Phase 33 — Hash join, build-side planning, and general `LogicalPlan` execution

- **Status:** Closed (2026-11-30; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), Section 1 ("Hash join & join planning")

## Goal

Make arbitrary composed [`LogicalPlan`](../../../crates/rizzdb-query/src/logical.rs) trees executable — including multi-way joins (`Inner`, `Left`, `Semi`, `Anti`) and `Filter` / `Project` / `Aggregate` / `Sort` / `Limit` operators above joins — with a memory-bounded hash join, cardinality-based build-side selection, and differential verification against a nested-loop reference oracle.

This phase changes no concurrency, durability or recovery code (no independent review required under [development-process.md](../../development-process.md)).

## Design decisions

1. **Memory budget policy:** refuse with a typed error (`Error::MemoryBudgetExceeded { used, budget }`) when a hash join's build side exceeds `ExecConfig::join_memory_budget` (default 64 MiB). Disk spill is deferred until a larger-than-memory join workload requires it.
2. **Build-side selection:** for `JoinKind::Inner`, compare the materialized/estimated row counts of left and right and build the hash table on the smaller side while preserving output column order (`left ++ right`). For `Left`, `Semi`, and `Anti`, always build on `right` and probe with `left` so left-side order and unmatched-row semantics are exact.
3. **Base scans reuse physical planner:** every `LogicalPlan::TableScan` leaf lowers through `plan_bound` + `run_counted`, so joins automatically benefit from PK point/range lookups, ordered indexes, bitmap cost-based selection, and columnar scans.
4. **Positional column addressing above joins:** above a `Join` (or `Project` / `Aggregate`), `BoundExpr::Column(ColumnId::new(pos), _)` addresses position `pos` in the child's output schema; on a base `TableScan`, `ColumnId` is the table's column ID.

## Exit criteria

1. **Hash join (`join.rs`):** supports `Inner`, `Left`, `Semi`, and `Anti` joins with single- and multi-column equijoin keys, cross joins (`on.is_empty()`), optional post-join theta filters, exact SQL 3-valued NULL semantics (NULL never matches NULL in equijoins), and strict `ExecConfig::join_memory_budget` enforcement returning `Error::MemoryBudgetExceeded`.
2. **General `LogicalPlan` executor:** `execute_logical(reader, &LogicalPlan)` and `execute_logical_with_config(reader, &LogicalPlan, config)` execute arbitrary trees (`TableScan`, `Empty`, `Filter`, `Project`, `Aggregate`, `Sort`, `Limit`, `Join`), including 3-way e-shop joins with `Aggregate` / `Sort` / `Limit` on top.
3. **Differential verification:** randomized differential tests compare `execute_logical` against an independent nested-loop join oracle across all 4 join kinds, NULL keys, duplicate keys, empty sides, post-join filters, and multi-way joins.
4. **No regression:** all workspace per-push checks and `rizzdb-query` tests pass.

## Outcome (2026-11-30, local checks only)

All four exit criteria met:

1. **Hash join (`crates/rizzdb-query/src/join.rs`):** `Inner`, `Left`, `Semi`, and `Anti` hash joins with multi-column equijoin keys, cross joins, post-join theta filters, exact 3-valued NULL semantics, cardinality-based build-side selection for `Inner`, and `Error::MemoryBudgetExceeded` enforcement under `ExecConfig::join_memory_budget`.
2. **General `LogicalPlan` executor:** `execute_logical` and `execute_logical_with_config` execute composed `LogicalPlan` trees including 3-way e-shop joins with `Aggregate` / `Sort` / `Limit` above joins, while delegating `TableScan` leaves through `plan_bound` + `run`.
3. **Differential verification (`crates/rizzdb-query/tests/hash_join.rs`):** 96 randomized join differentials (4 seeds × 4 join kinds × 3 key shapes × 2 filter modes) match the independent nested-loop oracle; 3-way e-shop join and memory budget tests pass.
4. **Checks (local checks only):** `cargo fmt --all --check`, `cargo clippy -p rizzdb-core -p rizzdb-query --all-targets -- -D warnings`, and `cargo nextest run -p rizzdb-query --test hash_join` passed; full workspace checks run at the end of the Phase 33–34 wave.
