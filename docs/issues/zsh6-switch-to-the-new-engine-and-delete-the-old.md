---
id: ISS-zsh6
title: "Switch to the new engine and delete the old routes and their lints"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-kwcs, ISS-rsr8, ISS-b98m, ISS-k3xb, ISS-f7e6, ISS-91rr, ISS-dhc0, ISS-9nt9, ISS-k3cj, ISS-1rk4, ISS-k5hy]
created: 2026-12-15
adrs: [ADR-0087, ADR-0073, ADR-0076, ADR-0079, ADR-0080]
closed: 2026-12-17
---

# ISS-zsh6 — Switch to the new engine and delete the old routes and their lints

## Goal

Make the new engine the only one: delete the old execution routes, the thread-local budget and cancel plumbing, and the marker lints that module visibility replaced. Gate: all PostgreSQL, driver and ORM suites green, the four benchmark suites within 10%, and less production code in the SQL and execution crates than before the milestone.

Also deleted with the old routes: `reconcile_result_columns` and `reconcile_sort_keys` (types are final after bind, ADR-0079), and `rizzdb-query`'s place on the `ast-module` lint's allowlist. After that, `rizzdb_sql::ast` stops being `pub`.

## Found while routing to the new engine

Behavior the old engine shows and tests rely on, to keep or to change deliberately at the
switch (seen running the push suite with `RIZZDB_ENGINE=new`):

- `SqlQueryStats` (`rows_fetched`, the physical plan line) and `EXPLAIN ANALYZE` counters are the
  old engine's; tests reading them need the new engine's equivalents.
- The old engine walks an ordered index intersected with JSON-path bitmap candidates for
  `ORDER BY key LIMIT n` under a JSON-path filter (`JsonOrderedTopNScan`); the new engine
  reads the candidates or the index range and sorts. Same rows; decide at the switch
  whether the walk is worth a path of its own.

## Outcome

The new engine (`rizzdb-exec`) runs every statement, and the old one is gone.

- **Old routes deleted:** the builder executor, its rewrites, the physical planner, the operators
  and the old SQL routes (join tree, subquery executor, FTS and JSON pushdowns, DML executor), with
  the old-versus-new differential. The facet API keeps the planner helpers it shares
  (`facets::support`).
- **Thread-local plumbing deleted (ADR-0080 amended):** every statement carries its memory
  account, deadline, cancel flag, disconnect check and plan capture explicitly. As the user decided
  during the issue, this went beyond the planned query crates into the storage crates: `txn`, `lsm`
  and `index` poll the statement on the transaction, and `rizzdb-core`'s global cancel hook is
  gone. Thread-locals left in the execution and storage crates hold no per-statement state (caches,
  thread facts, diagnostic counters) and each carries a `// thread-local:` reason that
  `cargo xtask check-disallowed` requires.
- **Types final after bind (ADR-0079):** `reconcile_sort_keys` and `reconcile_result_columns` are
  deleted; a column evaluated row by row converts each value to its bound type.
- **AST:** `rizzdb_sql::ast` is private, and the marker lints module visibility replaced are deleted.
- **`JsonOrderedTopNScan`:** not kept. `ORDER BY key LIMIT n` under a JSON-path filter reads the
  bitmap candidates or the index range and sorts, with the same rows.
- **Fixed on the way:** the new engine's operators reserve memory before allocating (ISS-k5hy); a
  JSON bitmap lookup keeps a leading `$` key; a derived table with no estimate drives a key lookup
  when its first rows show it small; the column-kernel aggregate reuses its row positions.

Gate:

- **PostgreSQL, driver and ORM suites: MET.** Nightly `49895095879` on `dde575d`: `pg-compat`,
  `pg-drivers`, `orm-compat`, `full`, `lsm-tiny`, `storage-column`, `differentials` and
  `fuzz-smoke` passed. `macos-smoke` did not run: GitHub found no macOS runner twice.
- **Four benchmark suites within 10%: MET for every metric but one.** engine-ab-20 on `dde575d`
  against the last old-engine build: `eshop/Q1` +5.7%, `oltp/2d` +8.5%, everything else lower.
  - `fts/pure_bitmap_facets` reads +16.5% there: **NOT MET** as engine-ab reads it. The same run's
    old-versus-old half reads +23.3% on that metric, so it cannot judge a 10% bar.
  - The user accepted callgrind instead: one facets call costs the same on both builds (bitmap
    work 29.6M vs 29.2M instructions, the rest 0.97M vs 1.0M). The swings are calls that fall back
    to a scan while the bitmap index does not cover the snapshot yet, which both builds do.
    **MET** on that evidence.
- **Less production code than before the milestone: MET.** `rizzdb-sql` 9,774 + `rizzdb-query`
  9,960 + `rizzdb-exec` 21,341 = 41,075 lines, against 47,209 at the start.
