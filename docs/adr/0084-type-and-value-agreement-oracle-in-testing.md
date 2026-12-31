# ADR-0084 — Type and value agreement oracle in testing builds

- **Status:** accepted
- **Created:** 2026-12-15
- **Amends:** [ADR-0026](0026-decimal-date-timestamp-and-one-type-dispatch.md), [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md)
- **Amended by:** [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)
- **Related:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0085](0085-resource-oracle-generated-statements-under-a.md)

## Context

A statement's description (column names and types, sent to clients by `Describe` and used by
every consumer of a `ResultSet`) and the values it returns disagreed several times (decimal scales
of products, quotients and averages, untyped literals in `COALESCE` / `CASE`), and each was found
by hand. Column vectors store decimal units at the type's scale, so a value at another scale is
read 10^k off or panics later. No test checked the agreement mechanically.

## Decision

- `rizzdb_core::result::check_type_agreement` checks a result against a description: the same
  columns (name, full `DataType`) and every non-NULL value admitted by its column's type
  (`DataType::admits`: scale, precision, range).
- `rizzdb-query`'s `testing` feature runs it on every statement that returns rows through the SQL
  entry points (`execute_sql`, `execute_sql_in_txn`, `execute_sql_query`, `PreparedSql::{query,
  execute, execute_in_txn, stream_query}`): the statement is described on the same snapshot
  first, the result (or each streamed batch) checked after; a disagreement panics with the SQL.
  The feature also enables `rizzdb-core`'s `type-oracle`, under which `Column::push` asserts
  `admits` in release builds (it already does under `debug_assertions`).
- Every test that runs SQL builds with `testing`, so unit, SLT, differential (debug and release,
  `nightly.yml`) and fuzz runs are all under the oracle; the SQL differential generates
  typed-expression statements (decimal arithmetic across scales, aggregates of them, untyped
  literals beside typed branches, casts) for it to check. Production builds compile none of it.

## Alternatives considered

- **Check only in the pgwire server:** misses the SLT and differential corpora, which run in
  process, and the release differentials.
- **Compare result types to the reference engine:** the reference has its own type rules (SQLite
  has none); the description is the contract a client relies on.
- **Log instead of panic:** a disagreement is a defect wherever a test meets it.

## Consequences

Every SQL test pays a describe per statement (a bind, no execution). A new expression type rule
must hold on both describe and execution paths, or every test that meets it fails. Statements
that ran with an indeterminate type now fail when bound ([ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md) amendment).

## Amendments

### 2026-12-15

The oracle also checks the bind-once path the new engine will run ([ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)): every
row-returning `SELECT` that executes is bound once more with `rizzdb_sql::bind`, its
parameters kept as `Param` nodes typed by its values (text and `NULL` untyped). That binding
must succeed, pass `check_final_types` and give exactly the described columns. A
difference is reported like any other disagreement: as a failed describe of a statement that
ran, with its SQL.

### 2026-12-29 — [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)

Replaces `Result<(), String>` in `check_type_agreement` with typed `TypeAgreementError` / `AgreementError` enums.
