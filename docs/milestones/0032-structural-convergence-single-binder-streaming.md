---
id: MS-0032
title: "Structural convergence: single binder, streaming Txn cursors, one execution pipeline, and central query limits"
status: planned
created: 2026-12-14
---

# MS-0032 — Structural convergence: single binder, streaming Txn cursors, one execution pipeline, and central query limits

## Goal

Remove the four structural root causes behind ~90% of the ~60 P0s found across the six
`MS-0029` blind Red-Team rounds (`ISS-ck0p`, `ISS-mkhg`, `ISS-hcbe`, `ISS-yn4z`, `ISS-zaam`,
`ISS-dkz2`) and the two open follow-ups (`ISS-0wfc`, `ISS-4dv9`), so that a rule or bound is
implemented in exactly one place before `MS-0023` adds views, set operations, outer joins,
`WITH RECURSIVE`, and window functions. Storage, LSM, sidecars, txn/DDL, and the server
converged to zero P0s in `MS-0029` and are out of scope.

1. **One SQL frontend (~45% of P0s; `ISS-1mda` → `ISS-vjtv`, `ISS-g9mk`).** `MS-0029` built
   `SqlBinder` + `TypeCoercer` but left the raw-AST walkers in place; scope and type resolution
   still exists in six copies (`ir.rs`, `describe.rs`, `binder.rs`, `subquery/correlated.rs`,
   `subquery/mod.rs`, `expr_eval/`). Make one incremental binder namespace the only resolver,
   derive statement description from the bound plan, and stop lowering `TypedExpr` back to
   `SqlExpr` (cf. `refs/duckdb/src/planner/binder.cpp`,
   `refs/postgres/src/backend/parser/parse_relation.c`,
   `refs/datafusion/datafusion/optimizer/src/analyzer/type_coercion.rs`).
2. **Streaming `Txn` reads (~30% of P0s; `ISS-0wfc`, `ISS-4gts` → `ISS-v17h`).** Replace
   `Vec`-returning range/index/multi-get APIs with pull-based cursors that are bounded and
   cancellable inside `next_batch()`, rewire `exec.rs` and the fast paths onto them, and deny the
   monolithic APIs outside `rizzdb-txn` with an `xtask` lint (cf.
   `refs/duckdb/src/storage/table/scan_state.cpp`, `refs/rocksdb/include/rocksdb/iterator.h`,
   `refs/datafusion/datafusion/physical-optimizer/src/ensure_coop.rs`).
3. **One execution pipeline (~15% of P0s; `ISS-4k7w` → `ISS-gkw3`).** Evaluate correlated
   subqueries as bound `TypedExpr`/subplans instead of per-row AST substitution through
   `VirtualReader`, then make the `Operator` pipeline evaluate general `TypedExpr` and delete the
   `expr_eval/scan.rs` + `expr_eval/agg.rs` row interpreter (cf.
   `refs/duckdb/src/planner/subquery/flatten_dependent_join.cpp`,
   `refs/duckdb/src/execution/physical_plan_generator.cpp`,
   `refs/datafusion/datafusion/optimizer/src/decorrelate.rs`).
4. **Central query limits (~10% of P0s; `ISS-4dv9`, `ISS-w8pv`).** One `QueryLimits` table
   checked by parser, binder, and plan builders, plus iterative `Drop` for `SqlExpr` and
   `LogicalPlan` (cf. `refs/sqlite/src/sqliteInt.h`, `check_stack_depth()` in
   `refs/postgres/src/backend/tcop/postgres.c`).

The two open P0s are fixed first, tactically, as usual for P0s; their regression tests then
guard the structural rewrites that delete the code they touched.

## Exit criteria

Draft — to be confirmed with the user before `MS-0032` becomes active.

1. **All issues `done`** (`ISS-0wfc`, `ISS-4dv9`, `ISS-w8pv`, `ISS-4gts`, `ISS-v17h`, `ISS-1mda`,
   `ISS-vjtv`, `ISS-g9mk`, `ISS-4k7w`, `ISS-gkw3`), with accepted ADRs (or amendments of
   `ADR-0062`/`ADR-0064`/`ADR-0065`) for the binder namespace contract, the `Txn` cursor read
   API, the single execution pipeline, and `QueryLimits`.
2. **Single source by construction:** scope/type resolution exists only in `rizzdb-sql`'s
   binder; no `SqlExpr` is rebuilt from a `TypedExpr` in `rizzdb-query`;
   `expr_eval/scan.rs`/`agg.rs` and correlated AST substitution are deleted; no crate outside
   `rizzdb-txn` calls a monolithic multi-row read API outside the `xtask` allowlist — each
   enforced by an `xtask` lint or module visibility, not by review.
3. **Net code reduction** in `rizzdb-sql` + `rizzdb-query` SQL paths (`cargo xtask count-lines`,
   baseline recorded at activation).
4. **Zero functional regressions** across push `ci.yml`, full `nightly.yml` (live PostgreSQL
   `pg-compat`, ORM/driver suites, SLT corpora, differentials, fuzz-smoke, loom/shuttle).
5. **Zero performance regressions** (`<= 10%` same-host noise) on `oltp-embedded`, `fts-probe`,
   `eshop-analytics`, and `rizzdb-sqlbench` against a baseline recorded at activation.
6. **Zero-P0 blind 4-domain Red-Team audit** on the closing commit, with SQL/semantics and
   query-resource domains weighted toward the rewritten paths.

## Protocol

Draft — fixed with the user before activation. Record the same-host release benchmark baseline
and `cargo xtask count-lines` at activation (with `scripts/bench-smoke.py` if `ISS-steg` has
landed); each issue closes with `scripts/check-closeout.py --pre-push`, `--differentials` for
SQL issues, and green push `ci.yml`; at closeout run the blind audit, the benchmark re-run, and a
green full `nightly.yml`, then move to `in-review` for sign-off.

## Scope

**In scope:** `rizzdb-sql`, `rizzdb-query`, `rizzdb-txn` read API (`txn/read.rs`, `ordered.rs`,
`chunked.rs`), `tools/xtask`, ADRs, and living docs for the four areas above.

**Out of scope:** new SQL features (`MS-0023`), storage/LSM/sidecar/DDL/server changes beyond
what the cursor API needs, parallel/morsel execution and spilling (`MS-0010`).
