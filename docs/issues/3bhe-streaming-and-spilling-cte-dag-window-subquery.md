---
id: ISS-3bhe
title: "Streaming and spilling CTE DAG, Window, Subquery, and SetOp operators with RAII memory"
status: planned
priority: P1
milestone: MS-0045
depends: [ISS-6tzv]
created: 2026-12-23
---

# ISS-3bhe — Streaming and spilling CTE DAG, Window, Subquery, and SetOp operators with RAII memory

## Goal

Delete and rewrite the `exec-subq` monoliths (`crates/rizzdb-exec/src/subquery.rs`,
`crates/rizzdb-exec/src/window.rs`, `open_set_op_rows`) and dead `crates/rizzdb-sql/src/decorrelate.rs`
into bounded, streaming, spillable operators with RAII memory reservations, grounded in PG
(`subselect.c`, `nodeCtescan.c`, `nodeWindowAgg.c`, `nodeSetOp.c`), DuckDB (`cte_inlining.cpp`,
`physical_window.cpp`), CockroachDB (`optbuilder/with.go`), and DataFusion (`memory_pool/mod.rs`):

1. **Bounded CTE DAG & spool**: bind CTEs as a DAG, inline by move only when
   `ref_count == 1 && !recursive && !volatile` (never inlining volatile CTEs; cap total expanded
   nodes under `NOT MATERIALIZED`), and back materialized CTEs with a shared spillable `SpillFile`
   spool.
2. **Partition-streaming & single-partition spilling `Window`**: sort externally via `RunSorter`,
   back each partition with a spillable partition spool + prefix trimming for monotonic frames,
   implement $O(m)$ sliding evaluation (invertible retract for `COUNT`/`SUM`/`AVG`, monotonic deque
   for `MIN`/`MAX`), and share batch projection helpers with `project_set`.
3. **Strict RAII `Reservation`-owning `BatchStream`s & spilling set-ops**: every streaming operator
   (`CteScan`, `WithRecursive`, `WithSubqueries`, `Apply`, `CorrelatedLeftJoin`, `Window`, `SetOp`)
   owns its `Reservation` for the lifetime of the iterator; route `UNION` distinct through
   `SpilledDistinctIter` and `INTERSECT [ALL]`/`EXCEPT [ALL]` through `RunSorter` + $O(1)$-RAM
   sorted merge matching `SqlSetKey`.
4. **Unified volatility & `STRING_AGG(DISTINCT)` spill**: unify recursive `is_volatile` across
   `TypedExpr`/`BoundSelect` to guard memoization/inlining/hoisting; fix `SortedAggIter`
   `STRING_AGG(DISTINCT)` spill dedup.

## Done when

- Old `subquery.rs`, `window.rs`, `open_set_op_rows`, and dead `decorrelate.rs` are replaced by
  clean modular streaming/spilling implementations sharing projection helpers with `project_set`.
- `cargo xtask health --subsystem exec-subq` shows `Det-Struct >= 7.0` (once oracle tests land in
  `ISS-kgwn`).
- All streaming operators retain their `Reservation` until drop and pass tight-memory spill tests
  including single huge window partitions, recursive CTEs, volatile CTEs, and `INTERSECT`/`EXCEPT`.
