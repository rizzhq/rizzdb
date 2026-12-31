# ADR-0109 — Transactional GUC Stack, Unified Constraints, and Bind-Time View Qualification

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md), [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0093](0093-persisted-sql-views-set-operations-and-recursive.md), [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md), [ADR-0099](0099-id-based-catalog-dependency-graph-view-expansion.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)
- **Amended by:** [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)
- **Related:** [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md), [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)

## Context

Previously, `SessionGucs` mutated fields in place with no transaction nesting stack (`SET LOCAL`
was rejected with `0A000`, `ROLLBACK` and error-aborts left `SET`/`RESET` changes active, and
`ParameterStatus` drifted on rollback), `rizzdb-query/src/sql/{fk,dml}.rs` duplicated row-level
FK enforcement from `rizzdb-exec/src/fk.rs`, `CREATE VIEW` did not schema-qualify unqualified
sequence literals (`nextval('seq')`), `parse_table_name` and `copy.rs` stripped explicit `public.`
prefixes (allowing `search_path` to shadow `public.<table>`), and `with_stmt_savepoint` lacked an
RAII unwind guard.

## Decision

1. **PostgreSQL 4-state transactional `GucStack`**: `SessionGucs` maintains a per-GUC
   stack of `(nest_level, state, prior, masked)` frames (`Save`, `Local`, `Set`, `SetLocal`)
   driven by `SqlSession` transaction and savepoint lifecycle hooks (`at_start_txn`,
   `new_nest_level`, `at_eoxact`). `SET LOCAL` outside an explicit transaction block emits notice
   `25P01` and is a no-op; `RELEASE SAVEPOINT` merges frames into the parent nesting level;
   `ROLLBACK`, `ROLLBACK TO SAVEPOINT`, error-abort, and `SET LOCAL` commits enqueue `GUC_REPORT`
   updates drained as pgwire `ParameterStatus` frames before `ReadyForQuery`.
2. **Single-source FK & constraint helpers:** `rizzdb-exec` exports `check_row_foreign_keys` and
   `fk_display_name` as the sole runtime FK implementation; `rizzdb-query/src/sql/constraints.rs`
   holds only DDL FK validation and `CompiledTableConstraints` / `InsertFkValidator` helpers
   shared with `COPY FROM STDIN`, and duplicate `sql/{fk,dml}.rs` are removed.
3. **Complete bind-time qualification & RAII statement savepoints:** `bind_view_definition`
   qualifies unqualified sequence literals in `nextval`/`currval`/`setval` via
   `CatalogLookup::resolve_sequence` alongside table and nested-view qualification; `parse_table_name`
   and `COPY` preserve explicit `public.` qualification; `with_stmt_savepoint` uses an RAII
   `StmtSavepointGuard` that rolls back on both error and panic unwind.

## Alternatives considered

- **Snapshot-copying the full `SessionGucs` struct per savepoint:** cannot distinguish `SET` vs
  `SET LOCAL` (`SetLocal` + `masked` value restored on `COMMIT` vs `prior` restored on `ROLLBACK`)
  or `RELEASE SAVEPOINT` merge semantics.
- **Keeping separate FK validators in `rizzdb-query` and `rizzdb-exec`:** creates drift risk
  between SQL DML and `COPY FROM STDIN`.

## Consequences

- `SET`, `SET LOCAL`, `RESET`, `RESET ALL`, savepoints, error-aborts, and `ParameterStatus` match
  PostgreSQL 19 semantics over `pgwire`.
- Explicit `public.<table>` references in SQL and `COPY` are immune to `search_path` shadowing.
- Duplicate FK/DML code is eliminated (`-450+` lines of duplicate logic).

## Amendments

### 2026-12-26

- Added `statement_timeout` (`GucKey::StatementTimeout`) to the 4-state transactional `GucStack`
  in `SessionGucs` so `SET [LOCAL] statement_timeout`, `RESET`, savepoints, `COMMIT`, and
  `ROLLBACK` follow PostgreSQL semantics identically across embedded `rizzdb::Connection` and
  `rizzdb-server` (while `rizzdb-server`'s `SessionState::effective_statement_timeout()` caps the
  effective deadline at `ServerConfig::statement_timeout`).
- Consolidated `SET`/`RESET`/`SHOW`/`DISCARD` SQL parsing (`parse_guc_sql_command`) and uniform
  `allow_maintenance` gating (`check_maintenance_allowed`, returning `Error::PermissionDenied` /
  SQLSTATE `42501` for `CHECKPOINT`, `COMPACT`, and `VERIFY`) into `crates/rizzdb-query/src/guc_sql.rs`,
  deleting the duplicated parser loops from `crates/rizzdb/src/lib.rs` and
  `crates/rizzdb-server/src/protocol/control.rs`.
- Exported canonical SQL identifier/qualified-name quoters from `rizzdb-sql` (`quote_sql_ident`,
  `quote_sql_ident_if_needed`, `quote_qualified_ident`, `quote_qualified_ident_if_needed`,
  `quote_sql_table_ref`, re-exported via `rizzdb-query`) and routed view deparsing (`ir.rs`),
  `pg_catalog.rs` (`pg_get_indexdef`/`pg_get_constraintdef`, fixing hardcoded `public.`), and
  `COPY` (`copy.rs`) through them ([ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)).
- Replaced the `* 1000` synthetic OID stride ranges in `pg_catalog.rs` with disjoint 64-bit
  tagged OIDs and wired `check_cancel()` into catalog view materialization and `SqlBinder`
  (alongside `MAX_VIEW_EXPANSIONS = 64` and `MAX_BOUND_NODES = 32_768` caps against exponential
  view-DAG expansion).

### 2026-12-30 — [ADR-0128](0128-session-timezone-with-embedded-iana-tzdb-and.md)

Integrates parsed `TimeZone` (`GucKey::TimeZone`) into `SessionGucs`'s 4-state transactional `GucStack`.
