# ADR-0054 — SQL CHECKPOINT and COMPACT maintenance statements

- **Status:** accepted
- **Created:** 2026-12-10
- **Related:** [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md) (column row groups and deep compaction), [ADR-0037](0037-change-driven-storage-policy.md) (flushing checkpoint and
  idle push-down), [ADR-0041](0041-foundation-crate-and-index-crate.md) (zero-dependency `rizzdb-sql`), [ADR-0042](0042-maintenance-driver.md) (background maintenance)

## Context

`Database::checkpoint` (`Engine::checkpoint_flushing`) and `Database::compact_table`
(`Engine::lsm_compact_all`) existed only on the Rust facade. SQL sessions — including `.slt`
verification suites, randomized SQL differential oracles, and `psql` administrative connections —
had no statement to flush memtables or rewrite LSM runs into deep row groups, while exposing raw
compaction to unprivileged `pgwire` clients would allow trivial write-amplification DoS.

## Decision

1. **SQL grammar (`crates/rizzdb-sql`):**
   - `CHECKPOINT` parses to `Statement::Checkpoint` (`CommandComplete` tag `"CHECKPOINT"`).
   - `COMPACT [TABLE] <ident>` parses to `Statement::CompactTable { table }` (`CommandComplete`
     tag `"COMPACT TABLE"`), accepting unquoted or double-quoted table identifiers.
   - `CHECKPOINT` and `COMPACT` remain contextual statement-leading keywords (not reserved in
     expressions, column names, or aliases) and report zero parameters and `columns: None` in
     `PreparedSql::describe`.
2. **Execution semantics (`crates/rizzdb-query`):**
   - Both statements require engine-level execution and fail with `Error::InvalidQuery` inside an
     active explicit transaction block (`BEGIN ...`).
   - `CHECKPOINT` runs `Engine::checkpoint_flushing()` and returns `SqlResult::Ddl`.
   - `COMPACT [TABLE] <name>` resolves `<name>` (`Error::UnknownTableName` if missing), runs
     `Engine::checkpoint_flushing()`, and runs `Engine::lsm_compact_all(table_id)`. On the internal
     in-memory `RowStorage::Reference` test authority (which has no LSM runs), `COMPACT` succeeds
     as a post-checkpoint no-op so `.slt` suites run unchanged across `Reference`, `Lsm`, and
     `Column`.
3. **`pgwire` permission gating (`crates/rizzdb-server`):**
   - Add `ServerConfig::allow_maintenance: bool` (default `false`) and `--allow-maintenance` on
     `rizzdb-server`.
   - When `allow_maintenance` is `false`, executing `CHECKPOINT` or `COMPACT` over Simple or
     Extended Query returns `Error::PermissionDenied` mapped to PostgreSQL SQLSTATE `42501`
     (`insufficient_privilege`). Embedded Rust callers (`Database::execute`, `Connection::execute`)
     are trusted in-process callers and are not gated.

## Alternatives considered

- **Overloading `VACUUM [FULL] [table]`:** PostgreSQL `VACUUM` without a table compacts every table
  in the database and implies MVCC dead-tuple semantics rather than RizzDB's explicit per-table LSM
  deep-group rewrite; explicit `CHECKPOINT` and `COMPACT [TABLE] <name>` match the Rust API
  (`checkpoint`, `compact_table`) 1-to-1.
- **Server-only control commands (`ControlCommand` in `rizzdb-server`):** Would bypass
  `rizzdb-sql` / `rizzdb-query`, leaving embedded `Database::execute`, `.slt` suites, and SQL
  differential tests unable to run `CHECKPOINT` or `COMPACT`.

## Consequences

- `.slt` tests, randomized SQL differentials, and opt-in administrative `psql` sessions can force
  memtable->L0 flush and L0->deep-run compaction transitions directly in SQL.
- Default `rizzdb-server` deployments reject wire-triggered flush/compaction amplification with
  standard SQLSTATE `42501`.
