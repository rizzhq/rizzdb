---
id: MS-0032
title: "Structural convergence: single binder, streaming Txn cursors, one execution pipeline, and central query limits"
status: in-review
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
3. **One execution pipeline (~15% of P0s; `ISS-gkw3` → `ISS-d931` / `ISS-k0cf` / `ISS-m34t` → `ISS-4k7w`).** Make the `Operator`
   pipeline evaluate general `TypedExpr` and delete the `expr_eval/scan.rs` + `expr_eval/agg.rs`
   row interpreter, then evaluate correlated subqueries as bound `TypedExpr`/subplans on that
   pipeline instead of per-row AST substitution through `VirtualReader` (cf.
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

Approved by the user at activation.

1. **All issues `done`** (`ISS-0wfc`, `ISS-4dv9`, `ISS-w8pv`, `ISS-4gts`, `ISS-v17h`, `ISS-1mda`,
   `ISS-vjtv`, `ISS-g9mk`, `ISS-gkw3`, `ISS-d931`, `ISS-k0cf`, `ISS-4k7w`), with accepted ADRs (or amendments of
   `ADR-0062`/`ADR-0064`/`ADR-0065`) for the binder namespace contract, the `Txn` cursor read
   API, the single execution pipeline, and `QueryLimits`.
2. **Single source by construction:** scope/type resolution exists only in `rizzdb-sql`'s
   binder; no `SqlExpr` is rebuilt from a `TypedExpr` in `rizzdb-query`;
   `expr_eval/scan.rs`/`agg.rs` and correlated AST substitution are deleted; no crate outside
   `rizzdb-txn` calls a monolithic multi-row read API outside the `xtask` allowlist — each
   enforced by an `xtask` lint or module visibility, not by review.
3. **Net code reduction** in `rizzdb-sql` + `rizzdb-query` production code (`cargo xtask
   count-lines`) against the activation baseline below.
4. **Zero functional regressions** across push `ci.yml`, full `nightly.yml` (live PostgreSQL
   `pg-compat`, ORM/driver suites, SLT corpora, differentials, fuzz-smoke, loom/shuttle).
5. **Zero performance regressions** (`<= 10%` same-host noise) on `oltp-embedded`, `fts-probe`,
   `eshop-analytics`, and `rizzdb-sqlbench` against the activation baseline commit.
6. **Zero-P0 blind 4-domain Red-Team audit** on the closing commit, with SQL/semantics and
   query-resource domains weighted toward the rewritten paths.

## Protocol

- **Activation baseline commit:** `046e439`.
- **Line-count baseline (`cargo xtask count-lines` production column at `046e439`):**
  `rizzdb-sql` `9,646`, `rizzdb-query` `44,523` (sum `54,169`); raw `wc -l` of
  `crates/rizzdb-sql/src` `11,502` and `crates/rizzdb-query/src/sql` `28,511` for reference.
  Criterion 3 is met when the closing commit's `rizzdb-sql` + `rizzdb-query` production sum is
  below `54,169`.
- **Performance:** at closeout, build `046e439` and the closing commit with plain `--release` on
  the same host and run, alternating the two builds, the `MS-0029` suites with the `MS-0029`
  arguments: `rizzdb-experiment oltp-embedded --rows 50000 --reads 50000 --scans 5000 --sync-ops
  1000 --async-ops 10000 --seed 1`, `rizzdb-experiment fts-probe --rows 50000 --reps 15
  --updates 50`, `rizzdb-experiment eshop-analytics --storage column --lines 200000 --reps 7`,
  and `rizzdb-sqlbench` (`warmups=3, repeats=15`), via `scripts/bench-smoke.py` if `ISS-steg` has
  landed. The figure is the median per benchmark; a regression is `> 10%` slower than the
  baseline build on that host. Issues that touch hot paths (`ISS-4gts`, `ISS-g9mk`, `ISS-4k7w`,
  `ISS-gkw3`) run the same A/B for their affected suites before closing.
- **Short-query debt to clear before the performance gate:** the expression path binds and
  plans a statement several times (`exec_select_with_exprs`, `compile_vec_scan`, order keys).
  Recorded by ISS-gkw3 (short `UNION` / CTE / scalar-subquery statements 5–25% over
  `046e439`), ISS-d931 (`j_limit_order` +4.5% instructions) and ISS-k0cf (`fts-probe`
  `sql_fts_topk_bm25` 0.027 → 0.037 ms); cleared by ISS-sq0b.
- **Per-issue gate:** `scripts/check-closeout.py --pre-push`, `--differentials` for SQL and query
  issues, `scripts/records.py check`, and green push `ci.yml`.
- **Closeout:** after all issues are `done`, run the fresh blind 4-domain Red-Team audit (fix any
  confirmed P0 before sign-off), the performance A/B above, `cargo xtask count-lines`, and a green
  full `nightly.yml` on the closing commit; then `scripts/records.py milestone review MS-0032`.

## Scope

**In scope:** `rizzdb-sql`, `rizzdb-query`, `rizzdb-txn` read API (`txn/read.rs`, `ordered.rs`,
`chunked.rs`), `tools/xtask`, ADRs, and living docs for the four areas above.

**Out of scope:** new SQL features (`MS-0023`), storage/LSM/sidecar/DDL/server changes beyond
what the cursor API needs, parallel/morsel execution and spilling (`MS-0010`).
