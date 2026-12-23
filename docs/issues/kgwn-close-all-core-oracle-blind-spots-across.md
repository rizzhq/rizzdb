---
id: ISS-kgwn
title: "Close all core oracle blind spots across differentials, fuzzing, and spill harness"
status: done
priority: P1
milestone: MS-0045
depends: [ISS-qma1, ISS-6tzv, ISS-ra8m, ISS-y2gr, ISS-4tk4, ISS-3bhe, ISS-ha3f]
created: 2026-12-23
closed: 2026-12-23
---

# ISS-kgwn — Close all core oracle blind spots across differentials, fuzzing, and spill harness

## Goal

Close every remaining core oracle blind spot in `tools/xtask/src/health.rs` (bringing all 12
non-server core subsystems to `0` oracle gaps) and validate all `MS-0045` rewrite cuts with
permanent automated oracles:

1. **SQLancer / PG19 differentials**: extend `scripts/sqlancer_oracles.py` and PG19 differential
   suites to cover `ARRAY` (comparisons, inner NULLs, mixed-scale `NUMERIC[]`, `USING ORDERED`),
   `UUID`, `TIMESTAMPTZ`, `Window`, `WITH RECURSIVE`, `INTERSECT`/`EXCEPT`, `RIGHT`/`FULL` joins,
   volatile correlated subqueries, and multi-CTE DAGs.
2. **Spill oracle harness**: extend `crates/rizzdb-query/tests/spill_oracle_harness` to cover
   `Window` (including single huge partition), `WithRecursive`, `CorrelatedJoin`,
   `RIGHT`/`FULL`/`CROSS` joins, `UNION`/`INTERSECT`/`EXCEPT`, `STRING_AGG(DISTINCT)`, and live
   `Reservation` retention across iterator lifetimes.
3. **Structured fuzzer**: extend `fuzz/fuzz_targets/sql_structured.rs` (and smoke tests) to
   generate CTE DAGs, `WITH RECURSIVE`, and `Window` queries.
4. **Update `tools/xtask/src/health.rs`**: wire all newly verified oracle files so
   `cargo xtask health` reports `0` oracle gaps across all 12 non-server core subsystems.

## Done when

- `cargo xtask health` reports `0` oracle gaps across all 12 non-server core subsystems,
  `seg-orch` `Det-Struct >= 6.5` (intra dup `< 15%`), and `exec-subq` `Det-Struct >= 7.0`.
- All new differential, spill, property, and fuzz smoke tests pass in `--pre-push`, `--pre-nightly`,
  and `--differentials`.

## Outcome

- Extended `scripts/sqlancer_oracles.py` SQLsmith/PG19 differential oracle with `Window`
  (partitioned + sliding frames), `WITH RECURSIVE` (`UNION`/`UNION ALL`), multi-CTE DAGs
  (`MATERIALIZED`/`NOT MATERIALIZED`), `INTERSECT`/`EXCEPT` (`ALL`/distinct), `RIGHT`/`FULL OUTER`
  joins, correlated scalar subqueries, and native `ARRAY` (inner `NULL`s, mixed-scale `NUMERIC[]`,
  `USING ORDERED`), `UUID`, and `TIMESTAMPTZ` differential checks (`scripts/check-scripts.py` green;
  shellcheck not run locally).
- Extended `crates/rizzdb-query/tests/spill_oracle_harness/mod.rs` with `Window` (single huge
  partition sliding frame + partitioned), `WithRecursive`, `Correlated`, `SetOp`
  (`INTERSECT`/`EXCEPT`), `RightFullJoin` (`FULL OUTER JOIN`), `StringAggDistinct`, and live
  `Reservation` retention verification across iterator lifetimes.
- Fixed two real spill defects surfaced immediately by the new spill oracle:
  1. Added proactive `PartitionSpool` spill headroom (`32 KiB`) in
     `crates/rizzdb-exec/src/window/spool.rs` and a bounded ring-buffer spilled sliding-ROWS
     aggregate evaluator (`eval_spilled_sliding_rows_ring`) in
     `crates/rizzdb-exec/src/window/eval.rs` so non-invertible aggregates (`Decimal`/`Float64`
     `SUM`/`AVG`) spill cleanly on huge single partitions.
  2. Gated `SortedSetOpIter::open`'s `finish_on_disk()` in `crates/rizzdb-exec/src/set_op.rs` on
     tight `remaining_bytes()` so generous-pool `INTERSECT`/`EXCEPT` stays in RAM with zero spill.
- Extended `crates/rizzdb/src/testing.rs` (`fuzz/fuzz_targets/sql_structured.rs`) with `CteDag`,
  `WithRecursive`, `Window`, and `SetOp` query variants plus baseline seed corpus
  `fuzz/corpus/sql_structured/sql_structured_seed_cte_dag_recursive_window`.
- Wired `exec-subq`'s 3 oracle slots (`Prop`, `Fuzz`, `Spill`) in `tools/xtask/src/health.rs` and
  merged duplicated `Update`/`Patch` arms in `crates/rizzdb-txn/src/{fts,json_bitmap}.rs`.
- `cargo xtask health`: all 12 non-server core subsystems now have `0` oracle gaps; `seg-orch`
  `Det-Struct` **6.8** (`14.4%` intra dup); `exec-subq` `Det-Struct` **8.0** (`14.4%` intra dup).

