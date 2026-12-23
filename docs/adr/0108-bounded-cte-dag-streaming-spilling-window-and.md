---
id: ADR-0108
title: "Bounded CTE DAG, streaming/spilling Window, and RAII exec-subq operators"
status: accepted
created: 2026-12-23
issue: ISS-3bhe
---

# ADR-0108 — Bounded CTE DAG, streaming/spilling Window, and RAII exec-subq operators

## Context

`exec-subq` (`subquery.rs` 3,134 LOC, `window.rs` 1,285 LOC, `open_set_op_rows` in `select.rs`, and dead `rizzdb-sql/src/decorrelate.rs`) had four structural and memory-safety defects:

1. Non-recursive CTEs were unconditionally cloned and inlined at every reference — re-evaluating volatile CTEs (`nextval`, `random`) per reference and enabling exponential AST blowup on diamond CTE DAGs.
2. `Window::run` materialized the entire input relation in RAM, used $O(m^2)$ per-row frame recomputation for sliding windows and `RANGE` bounds, and could not spill single large partitions.
3. `WithRecursive::run` and `WithSubqueries::run` dropped their `Reservation` before returning the iterator, leaving materialized output batches uncharged while streamed; `INTERSECT`/`EXCEPT` buffered the entire right side in an unspillable `HashMap`.
4. Volatility detection existed only as a narrow function-name list in `aggregate.rs`, and `SortedAggIter` sorted `STRING_AGG(DISTINCT)` by raw `Value` rather than its formatted text key.

## Decision

Grounded in PostgreSQL (`refs/postgres/src/backend/executor/nodeWindowAgg.c`, `nodeSetOp.c`), DuckDB (`refs/duckdb/src/optimizer/cte_inlining.cpp`), and DataFusion's RAII memory-pool pattern:

1. **Bounded CTE DAG & shared spillable `CteSpool` (`subquery/{cte,cte_spool}.rs`)**:
   - Preserve `[NOT] MATERIALIZED` on `CteDef`/`BoundCte` (`CteMaterialized`).
   - Inline a non-recursive CTE by move only when `ref_count == 1 && !recursive && !volatile` (or under `NOT MATERIALIZED` while non-volatile and total expanded AST nodes stay within `MAX_CTE_INLINE_NODES = 2_048`).
   - Volatile, recursive, `MATERIALIZED`, multi-use, and cap-exceeding CTEs remain on `BoundSelect::ctes` and execute once into a shared spillable `Arc<CteSpool>` (`InMem` or VFS `SpillFile` with independent `SpillReader`s per `CteScan`, plus proactive `scan_batch_headroom` spilling).
2. **Partition-streaming & single-partition spilling `Window` (`window/{mod,frame,sliding,eval,spool}.rs`)**:
   - Execute each distinct `(PARTITION BY, ORDER BY)` spec as a streaming `WindowSpecStream` backed by external `RunSorter` and a spillable `PartitionSpool` (`SpillFile` fallback for huge single partitions).
   - Use $O(m)$ `InvertibleAgg` (`COUNT`/`SUM`/`AVG` on integers), $O(m)$ `MonotonicDeque` (`MIN`/`MAX`), and $O(\log m)$ `NonNullRange` binary search for `RANGE` bounds.
   - Share base-plan construction and batch packing with `project_set` via `post_proj.rs`.
3. **Strict RAII `BatchStream`s & spilling `SetOp` (`set_op.rs`)**:
   - `WithCtes::run` and `WithSubqueries::run` return `SpillableBatchIter` owning its `Reservation` or `OwnedSpillReader` until drop.
   - `UNION` distinct spills via `SpilledDistinctIter`; `INTERSECT [ALL]` and `EXCEPT [ALL]` use external `RunSorter` (`finish_on_disk` on left when metered) + $O(1)$-RAM sorted merge.
4. **Unified volatility & `STRING_AGG(DISTINCT)` spill**:
   - Exhaustive recursive `is_volatile()` on `TypedExpr`, `BoundFrom`, `BoundCte`, and `BoundSelect` guards CTE inlining, derived flattening, and correlated `Apply`/`RowExprPlan` memoization.
   - `SortedAggIter` normalizes `STRING_AGG(DISTINCT)` inputs to `Value::Text` before external sorting so spill dedup matches in-memory `HashSet<String>`.
   - Delete dead `crates/rizzdb-sql/src/decorrelate.rs`.

## Consequences

- `exec-subq` drops from 1 monolith >1.5k LOC (`Det-Struct 3.7`, `fn p95 132`, `cog p95 50`) to 14 modular files (`0` >1.5k LOC, max 948 LOC, `fn p95 78`, `cog p95 24`, cross dup `2.7%`, `Det-Struct 6.6` pre-`ISS-kgwn`, projected `8.1+` once `ISS-kgwn` closes its 3 oracle gaps).
- Tight-memory spill tests verify single huge window partitions, recursive CTEs (`UNION ALL` and `UNION`), volatile/materialized CTEs, and `INTERSECT`/`EXCEPT [ALL]` with zero leaked reservations or spill files.
