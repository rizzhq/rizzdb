---
id: ISS-epex
title: "Preserve constraints and defaults when truncating a table"
status: done
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
closed: 2026-12-12
---

# ISS-epex — Preserve constraints and defaults when truncating a table

## Goal

Keep the schema contract of a table when TRUNCATE replaces its physical incarnation.
In [Astra's review](../reviews/2026-12-11-astra.md#schema-changes), a table that rejected
a missing parent and a negative quantity accepted both after TRUNCATE and lost DEFAULT 7.

Preserve default expressions, checks and outgoing foreign keys. Remap compacted column slots
and self-references to the new identifiers. Verify row and column tables with and without a
primary key, including a prior column drop, WAL replay, checkpoint and reopen. The same valid
and invalid statements must give the same values and error codes before and after TRUNCATE.

## Behavior

- **`Engine::truncate_table` (`crates/rizzdb-txn/src/ddl.rs`):**
  - Inside `committer_section`, atomically reject truncating a table that is referenced by any
    other live table's foreign key (`other.id != table`) with `Error::ForeignKeyViolation`,
    closing any concurrent DDL race with `CREATE TABLE ... REFERENCES`. Self-referencing foreign
    keys on the truncated table itself remain allowed.
  - Build a remapped `TableConstraints` for the replacement table incarnation (`new_table_id`):
    - **Defaults (`default_exprs`):** remap every live column's `old_def.constraints.default_exprs`
      entry via `slot_map[old_cid] -> new_cid` (skipping dropped columns). For live columns added
      via `ALTER TABLE ADD COLUMN ... DEFAULT <val>` whose non-NULL default lives in
      `old_def.evolution.defaults` and has no entry in `default_exprs`, materialize it via
      `Value::to_sql_literal()` into `new_constraints.default_exprs[new_cid]` so `INSERT` defaults
      survive `TRUNCATE` and WAL/checkpoint reopen without altering the WAL format.
    - **Checks (`checks`):** carry forward all `old_def.constraints.checks` verbatim (live column
      names are unchanged across `TRUNCATE`, and `DROP COLUMN` already rejects columns referenced
      by a `CHECK`).
    - **Outgoing foreign keys (`foreign_keys`):** remap each constraint's `columns` through
      `slot_map`. When `fk.parent_table == table` (self-referencing FK), remap `parent_table` to
      `new_table_id` and `parent_columns` through `slot_map`; for external parents, keep
      `parent_table` and `parent_columns` unchanged.
  - Validate `new_def` (including the remapped `constraints`) before emitting the `DropIndex` /
    `DropTable` / `CreateTable` / `CreateIndex` / `IndexReady` WAL records in the single drained
    `committer_section` and single fsync.
- **`Value::to_sql_literal` (`crates/rizzdb-core/src/types.rs`):**
  - Formats any `Value` variant into a SQL literal accepted by `CompiledTableConstraints::eval_default`
    (respecting `ADR-0026` by keeping `Decimal`/`Date`/`Timestamp` matching inside `types.rs`).

## Tests

- `crates/rizzdb-core/src/types.rs`: unit test verifying `Value::to_sql_literal` across all data
  types including `i64::MIN`, negative decimals, floats, quotes in text/JSON, dates, timestamps,
  and bytes.
- `crates/rizzdb-txn/tests/fast/keys.rs`: unit test verifying `Engine::truncate_table` atomically
  rejects truncating a table referenced by another live table's FK (`ForeignKeyViolation`), while
  permitting self-referencing FKs and remapping column slots and self-table IDs.
- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`:
  - `truncate_preserves_defaults_checks_and_foreign_keys_across_layouts_evolution_and_reopen`:
    exercises both `row` and `column` storage, keyed and keyless tables, prior `ALTER TABLE DROP
    COLUMN` and `ALTER TABLE ADD COLUMN ... DEFAULT ...`, `DEFAULT` expressions, `CHECK`
    constraints, external FKs, self-referencing FKs (both PK and `UNIQUE` targets), and verifies
    identical values and error codes (`NullViolation`, `CheckViolation`, `ForeignKeyViolation`,
    `UniqueViolation`) before `TRUNCATE`, after `TRUNCATE`, after WAL reopen, and after
    `checkpoint_flushing` + reopen.

## Outcome

- Added `Value::to_sql_literal` in `crates/rizzdb-core/src/types.rs` (handling all value types
  including non-finite floats while preserving `ADR-0026`'s single type-dispatch boundary).
- Updated `Engine::truncate_table` in `crates/rizzdb-txn/src/ddl.rs` to atomically reject
  truncating tables referenced by external foreign keys inside `committer_section`, preserve and
  remap `default_exprs` (plus non-NULL `ALTER TABLE ADD COLUMN` defaults from `evolution.defaults`),
  carry forward `CHECK` constraints, and remap outgoing and self-referencing foreign-key columns
  and self-table IDs onto the compacted replacement `TableDef`.
- Independent durability review flagged two edge cases — `Engine::drop_column` lacking an atomic
  FK column guard (which could leave a dropped `ColumnId` in `constraints.foreign_keys` and panic
  in `truncate_table`'s slot remapper) and non-finite `Float64` formatting in `to_sql_literal` —
  both fixed in `ddl.rs` and `types.rs` with regression tests in `keys.rs`, `types.rs`, and
  `ddl_dml.rs`.
- Verified with `scripts/check-closeout.py --fast` (`1,433/1,433` `ci` nextest passed).


