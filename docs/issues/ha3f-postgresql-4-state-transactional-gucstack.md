---
id: ISS-ha3f
title: "PostgreSQL 4-state transactional GucStack, unified FK/DML, view qualification, and COPY fix"
status: planned
priority: P1
milestone: MS-0045
depends: [ISS-3bhe]
created: 2026-12-23
---

# ISS-ha3f — PostgreSQL 4-state transactional GucStack, unified FK/DML, view qualification, and COPY fix

## Goal

Fix transactional session GUC semantics, eliminate duplicate FK/DML implementations, harden
`CREATE VIEW` bind-time qualification, and fix `COPY public.<table>` and savepoint unwinding:

1. **PostgreSQL 4-state transactional `GucStack`**
   (`refs/postgres/src/backend/utils/misc/guc.c:2042-2446`): implement per-GUC
   `SET`/`LOCAL`/`SET_LOCAL` stack (`prior` + `masked` slots, `RELEASE SAVEPOINT` merge rules,
   transactional `RESET`/`RESET ALL`, immediate rollback on error-abort, `25P01` warning for
   `SET LOCAL` outside txn, `ReportChangedGUCOptions` `ParameterStatus` sync on rollback/`SET LOCAL`
   commit, list-aware quoting).
2. **Delete duplicate FK/DML**: remove duplicate `crates/rizzdb-query/src/sql/{fk,dml}.rs` and
   consolidate FK / `CompiledTableConstraints` into one shared module.
3. **Complete `CREATE VIEW` bind-time qualification**: qualify tables, nested views, AND sequence
   literals (`nextval`/`currval`/`setval`) at `CREATE VIEW` bind time.
4. **`COPY` & savepoint RAII**: fix `COPY public.<table>` qualification stripping and add an RAII
   rollback guard to `with_stmt_savepoint`.

## Done when

- `GucStack` passes PG19 differential & `pgwire` tests for `SET`, `SET LOCAL`, `RESET`,
  `RESET ALL`, `SAVEPOINT`/`ROLLBACK TO`/`RELEASE SAVEPOINT`, error-abort rollback, `25P01`
  warning, and `ParameterStatus` sync.
- Duplicate `rizzdb-query/src/sql/{fk,dml}.rs` are deleted and FK/constraints live in one shared
  module.
- `CREATE VIEW` with nested views and sequence literals is invariant to later `search_path` changes;
  `COPY public.<table>` works over `pgwire`; `with_stmt_savepoint` uses an RAII rollback guard.
