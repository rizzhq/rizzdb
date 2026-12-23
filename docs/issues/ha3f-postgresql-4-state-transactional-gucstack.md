---
id: ISS-ha3f
title: "PostgreSQL 4-state transactional GucStack, unified FK/DML, view qualification, and COPY fix"
status: done
priority: P1
milestone: MS-0045
depends: [ISS-3bhe]
created: 2026-12-23
adrs: [ADR-0109]
closed: 2026-12-23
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

## Outcome

- Implemented PostgreSQL 4-state transactional `GucStack` (`Save`/`Local`/`Set`/`SetLocal`,
  `prior` + `masked`, `RELEASE SAVEPOINT` merge rules, `ROLLBACK TO SAVEPOINT`, immediate
  error-abort rollback, `25P01` notice for `SET LOCAL` outside txn, list-aware `SET` value
  unquoting, and `ParameterStatus` sync) in `crates/rizzdb-query/src/session.rs` and
  `crates/rizzdb-server/src/protocol.rs` (`ADR-0109`).
- Deleted duplicate `crates/rizzdb-query/src/sql/{fk,dml}.rs`, exported
  `rizzdb_exec::{check_row_foreign_keys, fk_display_name}` as the single runtime FK source of
  truth, and consolidated DDL/`COPY` helpers in `crates/rizzdb-query/src/sql/constraints.rs`.
- Added bind-time sequence literal qualification (`nextval`/`currval`/`setval`) in
  `bind_view_definition` (`CatalogLookup::resolve_sequence`), preserved explicit `public.<table>`
  qualification in both `parse_table_name` (`crates/rizzdb-sql/src/parser.rs`) and `COPY`
  (`crates/rizzdb-server/src/copy.rs`), and replaced manual savepoint cleanup in
  `with_stmt_savepoint` with an RAII `StmtSavepointGuard`.
- Also fixed the `ISS-3bhe` `compat-smoke` regression on `pg_regress/tpch_tiny.sql:336` (TPC-H Q20
  nested `IN` + correlated scalar aggregate) by planning `Apply::input` via `subquery::plan` and
  preserving `InSubquery` LHS recursion in `uncorrelated_in`, with a local Rust regression test
  in `crates/rizzdb-query/tests/fast/sql/correlated_bound.rs`.

