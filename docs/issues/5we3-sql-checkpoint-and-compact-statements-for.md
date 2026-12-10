---
id: ISS-5we3
title: "SQL CHECKPOINT and COMPACT statements for memtable-versus-run testing and administration"
status: done
priority: P1
milestone: MS-0009
depends: []
created: 2026-12-09
adrs: [ADR-0054]
closed: 2026-12-10
---

# ISS-5we3 — SQL CHECKPOINT and COMPACT statements for memtable-versus-run testing and administration

## Goal

Triaged from `docs/suggestions.md` (`ISS-w2e6`, 2026-12-09): SQL currently has no statement to
force a flush/checkpoint or table compaction (`CHECKPOINT` is not parsed), so checking
memtable-versus-run parity through `psql` or `.slt` files requires writing a Rust harness over
`Database::checkpoint` / `Database::compact_table`.

Add SQL `CHECKPOINT` and `COMPACT TABLE <name>` (or `VACUUM` / `COMPACT` syntax — document the
exact grammar in `## Behavior` and an ADR amendment if public SQL surface changes) over embedded
SQL and `pgwire`, with explicit server-side permission/configuration gating where appropriate so
unprivileged wire clients cannot trigger unbounded compaction DoS.

When this closes: `.slt` tests and `psql` sessions can deterministically flush memtables and
compact tables to assert identical query results before and after physical storage transitions.

## Behavior

- **SQL grammar (`crates/rizzdb-sql`, `ADR-0054`):**
  - `CHECKPOINT` -> `Statement::Checkpoint` (`CommandComplete` tag `"CHECKPOINT"`).
  - `COMPACT [TABLE] <name>` -> `Statement::CompactTable { table }` (`CommandComplete` tag
    `"COMPACT TABLE"`), supporting unquoted and quoted table identifiers while keeping
    `checkpoint` and `compact` usable as unquoted column/table/alias identifiers.
  - `PreparedSql::describe` returns `param_types: []`, `columns: None`.
- **Execution (`crates/rizzdb-query`, `crates/rizzdb`):**
  - Outside an explicit transaction: `CHECKPOINT` invokes `Engine::checkpoint_flushing()`;
    `COMPACT [TABLE] <name>` resolves `<name>` (`UnknownTableName` if absent), invokes
    `Engine::checkpoint_flushing()`, and runs `Engine::lsm_compact_all(table_id)` (treating the
    internal non-LSM `RowStorage::Reference` test authority as a post-checkpoint no-op so `.slt`
    files run identically across `Reference`, `Lsm`, and `Column`), returning `SqlResult::Ddl`.
  - Inside an active explicit transaction (`execute_sql_in_txn`, `Connection` after `begin()`,
    `pgwire` after `BEGIN`): fails with `Error::InvalidQuery`.
- **Server permission gating (`crates/rizzdb-server`):**
  - `ServerConfig::allow_maintenance: bool` defaults to `false` (CLI flag `--allow-maintenance`
    enables it on `rizzdb-server`).
  - When `allow_maintenance == false`, Simple Query and Extended Query `Execute` of `CHECKPOINT`
    or `COMPACT` fail with `Error::PermissionDenied` mapped to PostgreSQL SQLSTATE `42501`
    (`insufficient_privilege`).

## Tests

- Parser unit tests in `crates/rizzdb-sql/src/parser.rs` covering `CHECKPOINT`, `COMPACT TABLE t`,
  `COMPACT t`, quoted table names, non-reserved identifiers (`SELECT checkpoint, compact FROM t`),
  and malformed syntax errors.
- `.slt` coverage in `crates/rizzdb-query/tests/slt/01_crud_and_ddl.slt` verifying identical query
  results across memtable, `CHECKPOINT`, `ALTER TABLE`, and `COMPACT TABLE` across `Reference`,
  `Lsm`, and `Column`, plus `COMPACT TABLE` error on an unknown table.
- Embedded `Database` / `Connection` tests in `crates/rizzdb/tests/suite/facade_and_server.rs`
  verifying flush/compaction metric progression and rejection inside `conn.begin()`.
- `pgwire` tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs` verifying SQLSTATE `42501`
  rejection when `allow_maintenance == false` (Simple and Extended Query), successful `CHECKPOINT`
  and `COMPACT TABLE` execution when `allow_maintenance == true`, `42P01` on missing table, and
  rejection inside an explicit `BEGIN` block.

## Outcome

- Added `Statement::Checkpoint` (`CHECKPOINT`) and `Statement::CompactTable { table }`
  (`COMPACT [TABLE] <name>`) to `rizzdb-sql` (`parser.rs`, `describe.rs`) and `rizzdb-query`
  (`sql/mod.rs`), documented in `ADR-0054` (`docs/adr/0054-sql-checkpoint-and-compact-maintenance.md`).
- Gated `pgwire` execution behind `ServerConfig::allow_maintenance: bool` (default `false`, CLI
  `--allow-maintenance` on `rizzdb-server`), returning `Error::PermissionDenied` mapped to
  PostgreSQL SQLSTATE `42501` (`insufficient_privilege`) over both Simple and Extended Query when
  disabled, and rejecting execution inside active explicit transaction blocks.
- Exercising `CHECKPOINT` -> `ALTER TABLE ADD COLUMN` -> `UPDATE` -> `INSERT` -> `COMPACT TABLE` in
  `01_crud_and_ddl.slt` immediately uncovered an out-of-bounds panic in `GroupMeta::chunk_range`
  (`crates/rizzdb-lsm/src/group.rs`) when `RunHandle::read_cluster_column_bytes` inspected a
  multi-group column cluster mixing pre-`ADD COLUMN` and post-`ADD COLUMN` groups; fixed
  `GroupMeta::chunk_range` (returning an empty range for absent post-`ADD COLUMN` slots, matching
  absent `Kinds` chunks) and made `RunHandle::chunk_at` total across mixed-slot clusters.
- Verified with parser unit tests, `.slt` suites across `Reference`, `Lsm`, and `Column` (under
  both default and `RIZZDB_LSM_TINY=1` settings), embedded `Database`/`Connection` tests, `pgwire`
  permission-gating and execution tests, and `scripts/check-closeout.py --fast`.


