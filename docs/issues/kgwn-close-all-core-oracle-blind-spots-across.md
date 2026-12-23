---
id: ISS-kgwn
title: "Close all core oracle blind spots across differentials, fuzzing, and spill harness"
status: planned
priority: P1
milestone: MS-0045
depends: [ISS-qma1, ISS-6tzv, ISS-ra8m, ISS-y2gr, ISS-4tk4, ISS-3bhe, ISS-ha3f]
created: 2026-12-23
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
