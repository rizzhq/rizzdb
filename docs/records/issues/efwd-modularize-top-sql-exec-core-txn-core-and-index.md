---
id: IS-efwd
title: "Modularize top sql, exec-core, txn-core, and index-fmt monoliths for structural health"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-efwd — Modularize top sql, exec-core, txn-core, and index-fmt monoliths for structural health

## Goal

Split the twelve largest production monoliths across `sql`, `exec-core`, `txn-core`, and
`index-fmt` into focused, cohesive submodules with zero public API, wire/on-disk format, or
behavioral changes so every one of those four subsystems lifts its deterministic `Det-Struct`
score above the `5.5` `Prep on touch` threshold in `docs/project/readiness-rubric.md`.

## References

- `docs/project/readiness-rubric.md` (Section 5 structural telemetry & `Prep on touch` thresholds).
- `tools/xtask/src/health/mod.rs`, `tools/xtask/src/lint/runner.rs` (scope-rules lint path).

## Outcome

Split 12 monolith source files into focused module directories with zero behavioral changes and
updated `tools/xtask/src/lint/runner.rs` to point the binder scope-rules lint directly at
`crates/rizzdb-sql/src/ir/scope.rs`:

1. `sql`: `parser.rs` (5,783 LOC) → `parser/{mod,ast,query,ddl,expr,primary,tests}.rs`; `ir.rs`
   (5,222 LOC) → `ir/{mod,scope,expr,select,bind_query,bind_expr,helpers}.rs`.
   - `Det-Struct`: **3.9 → 5.6** (`Files >1.5k`: `2 → 0`, max file `5,112 → 1,423`).
2. `exec-core`: `select.rs` (4,153 LOC) → `select/{mod,exec,fast_paths,iter}.rs`; `access.rs`
   (3,435 LOC) → `access/{mod,choose,bitmap}.rs`; `join.rs` (3,350 LOC) → `join/{mod,plan,spill}.rs`;
   `kernels.rs` (3,216 LOC) → `kernels/{mod,extremes,group,tests}.rs`; `funcs.rs` (2,925 LOC) →
   `funcs/{mod,core_str,math_pg,array,helpers,tests}.rs`; `aggregator.rs` (2,801 LOC) →
   `aggregator/{mod,fold,finish}.rs`; `vector.rs` (2,474 LOC) → `vector/{mod,eval,case,tests}.rs`.
   - `Det-Struct`: **3.8 → 5.6** (`Files >1.5k`: `7 → 0`, max file `4,153 → 1,434`).
3. `txn-core`: `txn/ddl.rs` (4,423 LOC) → `txn/ddl/{mod,table,objects,alter,commit}.rs`.
   - `Det-Struct`: **4.9 → 5.7** (`Files >1.5k`: `8 → 7`, max file `4,423 → 2,163`).
4. `index-fmt`: `segment/json_bitmap.rs` (3,648 LOC) → `segment/json_bitmap/{mod,format,eval,tests}.rs`;
   `segment/fulltext/eval.rs` (3,406 LOC) → `segment/fulltext/eval/{mod,search,wand,score,tests}.rs`.
   - `Det-Struct`: **4.3 → 5.5** (`Files >1.5k`: `4 → 2`, max file `3,648 → 2,263`).

Verified with `cargo fmt --all`, `cargo xtask health`, `cargo xtask check-disallowed`, and
`scripts/check-closeout.py --pre-push`.
