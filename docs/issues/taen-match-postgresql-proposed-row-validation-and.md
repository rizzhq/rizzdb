---
id: ISS-taen
title: "Match PostgreSQL proposed-row validation and cardinality in upserts"
status: done
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
closed: 2026-12-12
---

# ISS-taen — Match PostgreSQL proposed-row validation and cardinality in upserts

## Goal

Prevent silent writes when PostgreSQL would reject an INSERT ON CONFLICT statement.
[Astra's review](../reviews/2026-12-11-astra.md#upsert-semantics) shows an invalid proposed
quantity updating a valid row and a single upsert updating one target twice.

Validate proposed NOT NULL and CHECK constraints before choosing a conflict action, including
DO NOTHING. Reject a second update of the same target in one statement using SQLSTATE 21000.
Verify statement rollback, RETURNING, DO UPDATE WHERE, primary and secondary arbiters,
keyless tables, both storage layouts and comparison with PostgreSQL. Do not treat skipped
foreign-key checks on a row never inserted as equivalent to NOT NULL or CHECK validation.

## Behavior

- **New error variant & `pgwire` `SQLSTATE` (`crates/rizzdb-core/src/error.rs`, `crates/rizzdb-server/src/wire.rs`):**
  - Add `Error::CardinalityViolation { message: String }` (displaying `{message}`), mapped to
    PostgreSQL `SQLSTATE 21000` in `wire::sqlstate`.
- **Proposed-row validation before conflict handling (`crates/rizzdb-query/src/sql/mod.rs`):**
  - At the start of `insert_one` inside `exec_insert`, validate `def.check_row(&proposed)?`
    (arity, types, `NOT NULL` -> `23502`) and `compiled.check_row(&def, &proposed)?` (`CHECK` ->
    `23514`) *before* probing the conflict arbiter. Both `DO NOTHING` and `DO UPDATE` reject
    invalid proposed rows identically to PostgreSQL 16 (even when `DO UPDATE SET` would overwrite
    the offending column).
  - Foreign-key validation remains deferred to rows that are actually inserted or updated (so a
    proposed row skipped by `DO NOTHING`, skipped by `DO UPDATE WHERE false`, or rewritten by
    `DO UPDATE SET` to a valid parent key does not trigger a spurious `ForeignKeyViolation`,
    matching PostgreSQL 16).
- **Single-command cardinality check (`crates/rizzdb-query/src/sql/mod.rs`):**
  - Maintain `affected_targets: HashSet<RowId>` across all rows of an `INSERT ... ON CONFLICT DO
    UPDATE` statement, recording every `RowId` inserted or updated by the statement.
  - When `probe_conflict_row` matches `existing_rid` under `DO UPDATE`, check
    `affected_targets.contains(&existing_rid)` *before* evaluating the `DO UPDATE WHERE` filter
    (matching PostgreSQL's `ExecOnConflictUpdate`):
    - If `existing_rid` was already inserted or updated earlier in the same statement, return
      `Err(Error::CardinalityViolation { message: "ON CONFLICT DO UPDATE command cannot affect row a second time".to_owned() })`
      (`SQLSTATE 21000`), rolling back the entire statement via the statement savepoint.
    - If `DO UPDATE WHERE` evaluates to `false`/`NULL` on a row *not* yet affected by the
      statement, skip without adding `existing_rid` to `affected_targets` (so a subsequent row in
      the same statement whose `WHERE` passes still updates it once).
    - `DO NOTHING` never raises `21000` for duplicate proposed keys.

## Tests

- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`:
  - `upsert_proposed_row_validation_and_cardinality_matches_postgres`: verifies across both `row`
    (`Lsm`) and `column` (`Column`) storage, keyed (PK + secondary `UNIQUE` arbiters) and keyless
    (`UNIQUE` arbiter) tables:
    - `DO NOTHING` and `DO UPDATE` reject invalid proposed `NOT NULL` (`NullViolation`) and
      `CHECK` (`CheckViolation`), even when `DO UPDATE SET` overrides the column.
    - Proposed rows with invalid FKs skipped by `DO NOTHING` or overwritten by `DO UPDATE SET`
      succeed (confirming FK checks are not conflated with `NOT NULL`/`CHECK`).
    - `DO UPDATE` hitting the same target twice (existing row twice, row inserted earlier in the
      same statement, secondary arbiter moved onto a previously affected row, and `WHERE true`
      followed by `WHERE false`) returns `Error::CardinalityViolation`, rolls back the entire
      statement (including prior rows inside an explicit transaction), and emits no `RETURNING`
      rows.
    - `DO UPDATE WHERE false` followed by `WHERE true` on the same existing row succeeds once
      and returns only the updated row in `RETURNING`.
    - `DO NOTHING` with duplicate proposed keys succeeds without error.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  - Assert `SQLSTATE 21000` (`CardinalityViolation`), `23502` (`NullViolation`), and `23514`
    (`CheckViolation`) over `pgwire` for `ON CONFLICT`.

## Outcome

- Added `Error::CardinalityViolation { message }` in `crates/rizzdb-core/src/error.rs` and mapped
  it to PostgreSQL `SQLSTATE 21000` in `crates/rizzdb-server/src/wire.rs`.
- Updated `exec_insert` in `crates/rizzdb-query/src/sql/mod.rs` to validate every proposed row
  against `TableDef::check_row` (`NOT NULL`/types, `23502`) and `CompiledTableConstraints::check_row`
  (`CHECK`, `23514`) before conflict probing, while keeping foreign-key checks scoped only to
  rows actually inserted or updated.
- Tracked affected target `RowId`s per `INSERT ... ON CONFLICT DO UPDATE` statement and checked
  cardinality before `DO UPDATE WHERE`, matching PostgreSQL 16 across existing targets,
  same-statement inserted targets, moved secondary unique arbiters, and `WHERE` combinations
  (verified live against PostgreSQL 16).
- Added regression tests in `ddl_dml.rs` and `pgwire_basic.rs`, and verified with
  `scripts/check-closeout.py --fast` (`1,434/1,434` `ci` nextest passed).


