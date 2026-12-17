---
id: MS-0038
title: "One query engine: plan algebra, optimizer, operator tree"
status: done
created: 2026-12-15
closed: 2026-12-17
---

# MS-0038 — One query engine: plan algebra, optimizer, operator tree

## Goal

Replace everything between the bound statement and rows with one logical plan algebra, one
optimizer and one physical operator tree ([target architecture](../target-architecture.md) section 3), built beside the current engine and
switched over at once. At its end a rule of SQL semantics, a resource bound or a type exists in
one place because no second place can be written. The design is fixed by ADR-0078 (push
pipelines), ADR-0079 (plan algebra, optimizer stages, `rizzdb-exec`) and ADR-0080 (query context).

- Final types, parameters in the IR, AST private to `rizzdb-sql` (`ISS-zrk8`).
- Old-versus-new differential oracle (`ISS-0brb`).
- Five slices: single-table plans with every access path, plan cache and streaming (`ISS-d0dh`);
  aggregates and joins (`ISS-kwcs`); subqueries, set operations and CTEs (`ISS-rsr8`); DML
  (`ISS-b98m`); system catalog (`ISS-k3xb`).
- Switch and deletion of the old routes and their lints (`ISS-zsh6`).

## Exit criteria

1. All eight issues `done`.
2. One execution entry: every statement runs through the plan and operator tree; the old routes,
   the thread-local budget and cancel plumbing and `reconcile_*` are deleted; the AST is not
   exported from `rizzdb-sql`.
3. Zero differences in the old-versus-new oracle on the commit before the switch.
4. Zero functional regressions across push `ci.yml` and full `nightly.yml`.
5. Type and value oracle and resource oracle of `MS-0037` pass on the closing commit.
6. Zero performance regressions against the activation baseline.
7. Production code of `rizzdb-sql` plus the planning and execution crates is smaller than
   `rizzdb-sql` plus `rizzdb-query` at activation (`cargo xtask count-lines`).

## Protocol

Baseline commit and line counts are recorded at activation: commit `ec95baa`; production lines
(`cargo xtask count-lines`) `rizzdb-sql` 9,578 plus `rizzdb-query` 37,631, total 47,209. Each slice closes with criteria 3
and 6 for the statements it covers. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower. While both engines exist, only P0
defects are fixed in the old one.

## Scope

In: `rizzdb-sql`, `rizzdb-query` and its successor crate, the pgwire result path and plan cache
in `rizzdb-server` and `rizzdb`, `tools/xtask`. Out: new SQL surface (`MS-0023`), spill
(`MS-0041`), parallel execution (`MS-0010`; `ISS-0019`'s join reordering is covered by
`ISS-kwcs`).

## Outcome

Every statement runs through one plan algebra, one optimizer and one operator tree in
`rizzdb-exec`; the old engine is deleted. Closing commit `614fc23`.

1. **All issues `done` — MET.** The eight planned issues and the eight split from them while
   porting (`ISS-91rr`, `ISS-f7e6`, `ISS-dhc0`, `ISS-9nt9`, `ISS-k3cj`, `ISS-1rk4`, `ISS-k5hy`
   and `ISS-6vzw`): 16 of 16.
2. **One execution entry — MET.**
   - The old routes and the builder executor are deleted.
   - The thread-local budget and cancel plumbing is deleted (ADR-0080 amended). By the user's
     decision this reached beyond the scope list into `rizzdb-core`, `txn`, `lsm` and `index`:
     storage polls the statement on the transaction.
   - `reconcile_sort_keys` and `reconcile_result_columns` are deleted.
   - `rizzdb_sql::ast` is private.
   - The thread-locals left hold no per-statement state, each with a reason the
     `check-disallowed` lint requires: caches, thread facts and diagnostic counters. The
     counters are statement state in ADR-0080's first text; its amendment keeps them
     thread-local.
3. **Zero differences in the old-versus-new oracle before the switch — MET, on the push suite.**
   On `507af11`, the last commit with both engines, the push suite ran with the comparison on in
   every test build (1,668 tests) and CI passed. No full nightly ran on that commit: the last
   one before it (`2ecfb4d`) failed only in the resource oracle, which `ISS-k5hy` fixed.
4. **Zero functional regressions across `ci.yml` and `nightly.yml` — MET.** CI and the full
   nightly (`49995117281`, every job including `macos-smoke`) passed on `614fc23`.
5. **MS-0037's type and value oracle and resource oracle pass on the closing commit — MET.**
   They run in that nightly's `full` and `differentials` jobs.
6. **Zero performance regressions against the activation baseline — MET by the user's
   decision; NOT MET as `engine-ab` reads one metric.**
   - engine-ab-20 on `dde575d` (the engine of `614fc23`) against the last old-engine build:
     every metric within 10% (`eshop/Q1` +5.7%, `oltp/2d` +8.5%) except
     `fts/pure_bitmap_facets` at +16.5%.
   - That run's old-versus-old half reads +23.3% on the same metric.
   - The user accepted callgrind instead: one facets call costs the same on both builds.
   - Earlier slices: `fts_update_docs` was judged the same way in `ISS-dhc0` (engine-fts-1,
     +9.3%).
7. **Less production code — MET.** `rizzdb-sql` 9,774 + `rizzdb-query` 9,960 + `rizzdb-exec`
   21,341 = 41,075 lines, against 47,209 at activation.

## Retrospective

- **What worked.** Building the new engine beside the old one, with every test statement run on
  both and compared, found plan and type gaps slice by slice. The switch then deleted 33,000
  lines in one commit with the suites green.
- **What cost the most:**
  - Performance gates on sub-millisecond metrics. Engine-ab's own old-versus-old half moved short
    metrics by 15–37%, so several gates needed dedicated runs, callgrind or a user decision.
  - The daily bench launch limit stalled the closing run for a day.
- **What was missed late:**
  - The nightly was red for three runs before anyone looked; `watch-ci.py` watches push
    workflows only.
  - The resource oracle's findings on the new engine (`ISS-k5hy`) surfaced only there, after the
    switch.
- **Scope.** Deleting the storage cancel hook was not in the plan; it was the only way to delete
  the thread-local plumbing completely, and it touched `core`, `txn`, `lsm` and `index`.
