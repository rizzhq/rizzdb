---
id: ISS-7yc5
title: "Coordinate foreign keys across concurrent parent and child commits"
status: done
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
adrs: [ADR-0017]
closed: 2026-12-12
---

# ISS-7yc5 — Coordinate foreign keys across concurrent parent and child commits

## Goal

Prevent two successful SQL commits from leaving a non-null foreign key without a parent.
In [Astra's review](../reviews/2026-12-11-astra.md#concurrent-foreign-keys), session A inserts
a child while B deletes the parent. Both commit in either order. The same failure occurs on
a referenced secondary unique key update. Each layout produced 60 orphaned rows in 72 targeted
schedules. The other 12 attempted unsupported primary key changes.

Coordinate parent and child key dependencies through commit, including in-flight commits. Keep
unrelated keys concurrent. Test INSERT and COPY against DELETE and key UPDATE, all three referential
actions, both commit orders, primary and alternate keys including keyless parents, rollback to a
savepoint, and reopen. An abort or a correctly serialized result is acceptable. A committed orphan
is never acceptable.

## Behavior

- **Symmetric key-reference conflict tracking (`ADR-0017` amendment, `crates/rizzdb-txn`):**
  - `ConflictTable` tracks four additional per-key spaces alongside `Primary` and `Index(IndexId)`:
    `PrimaryFreed`, `PrimaryRef`, `IndexFreed(IndexId)`, and `IndexRef(IndexId)`. All entries share
    the same `by_ts` pruning queue, `ConflictTable::entries_of` prune budget (`2 × recorded`), and
    `O(1)` `heap_bytes()` memory accounting.
  - `Txn` gains two SQL-agnostic existence-assertion APIs:
    - `Txn::assert_pk_exists(&mut self, t: TableId, key: &[Value]) -> Result<bool>`
    - `Txn::assert_unique_index_exists(&mut self, t: TableId, index_id: IndexId, row: &Row) -> Result<bool>`
    When the target row exists in the transaction's snapshot (or own writes), the transaction
    records the encoded key in `Txn::key_refs` (a `BTreeSet`, snapshotted and restored by
    `TxnSavepoint::savepoint` / `rollback_to`).
  - Inside `validate_and_assign` (under the commit section mutex, covering all sequenced and
    in-flight commits up to `assigned_ts`):
    - **Child-side:** every `(parent_table, Primary | Index(ix), key)` in `self.key_refs` aborts
      with `Error::WriteConflict` if `PrimaryFreed` / `IndexFreed(ix)` (or table `bulk_load`) was
      recorded after `self.snapshot.read_ts`. If `catalog_version` advanced since `read_ts`,
      referenced parent tables must still exist (catching concurrent `DROP` / `TRUNCATE`) and
      referenced unique-index tables must keep their `index_version`.
    - **Parent-side:** every `WriteOp::Delete` with a primary key aborts with `Error::WriteConflict`
      if `PrimaryRef` was recorded after `self.snapshot.read_ts`; every `(table, ix, key)` in
      `tuples.freed` (deleted row or unique-key-changing update) aborts with `Error::WriteConflict`
      if `IndexRef(ix)` was recorded after `self.snapshot.read_ts`.
    - Non-key updates on the parent (which neither delete the PK nor emit `tuples.freed`) and
      writes on disjoint keys stay fully concurrent.
  - Inside `sequence`: commits record deleted PKs to `PrimaryFreed`, `tuples.freed` to
    `IndexFreed(ix)` (in addition to `Index(ix)`), and `self.key_refs` to `PrimaryRef` /
    `IndexRef(ix)` in the same `commit_ts` bucket.
- **SQL & `COPY` foreign-key enforcement (`crates/rizzdb-query/src/sql/fk.rs`, `crates/rizzdb-server/src/copy.rs`):**
  - `check_row_foreign_keys` takes `&mut Txn<'_>` and validates parent keys via
    `txn.assert_pk_exists` / `txn.assert_unique_index_exists`, covering `INSERT`, `UPDATE`,
    `ON CONFLICT DO UPDATE`, `COPY FROM STDIN`, and recursive `CASCADE`/`SET NULL` updates.
  - `find_matching_children` uses a `HashMap` instead of linear `Vec::position` to avoid
    $O(\text{children} \times \text{changed\_keys})$ scans on multi-row cascades.

## Tests

- `crates/rizzdb-txn/src/conflict.rs` unit tests: `record_with_refs`, symmetric `pk_freed_after` /
  `pk_referenced_after` and `index_freed_after` / `index_referenced_after`, pruning, and
  `heap_bytes` accounting.
- `crates/rizzdb-txn/src/shuttle_tests.rs`: `shuttle_concurrent_fk_parent_delete_and_child_insert`
  exercising concurrent parent delete / unique-key update vs. child `assert_*_exists` + insert
  under deterministic PCT scheduling, asserting zero orphaned child rows across all schedules.
- `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`:
  - `concurrent_foreign_keys_prevent_orphans_across_shapes_actions_orders_and_reopen`: matrix
    covering PK / alternate `UNIQUE` / keyless `UNIQUE` parents, `RESTRICT` / `CASCADE` / `SET NULL`,
    `DELETE` and unique-key `UPDATE`, both commit orders, `row` and `column` storage, `SAVEPOINT`
    rollback releasing key refs, abort, disjoint-key and non-key parent update concurrency, and
    `Engine::reopen`.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  - `pgwire_concurrent_copy_and_insert_vs_parent_delete_prevent_orphans`: verifies both `INSERT`
    and `COPY FROM STDIN` against concurrent parent `DELETE` in both commit orders over `pgwire`.
- `loom` concurrency models (`cargo test -p rizzdb-txn --release --lib loom_` under `--cfg loom`).

## Outcome

- Implemented symmetric key-reference conflict tracking in `ConflictTable` (`PrimaryFreed`, `PrimaryRef`,
  `IndexFreed`, `IndexRef`) and `Txn` (`assert_pk_exists`, `assert_unique_index_exists`,
  savepoint-tracked `key_refs`, symmetric commit validation in `validate_and_assign` and `sequence`,
  and parent catalog/index-version checks), documented via `ADR-0017` amendment.
- Updated SQL and `COPY` foreign-key validation (`crates/rizzdb-query/src/sql/fk.rs`,
  `crates/rizzdb-server/src/copy.rs`) to assert parent key existence through `Txn` rather than
  snapshot-only lookups, and switched `find_matching_children` to a `HashMap` lookup.
- Independent concurrency review flagged four edge cases — unready/failed unique-index lookup and
  untracked fallback scan in `fk.rs`, concurrent `CREATE TABLE` / `DROP TABLE` / `DROP INDEX` FK
  TOCTOU races, concurrent `DROP INDEX` racing `assert_unique_index_exists`, and `NULL`/type
  validation before `OrderedIx::prefix` — all fixed atomically in `ddl.rs`, `txn/read.rs`, `txn/mod.rs`,
  and `fk.rs` with regression coverage in `fk_ref_validation_and_atomic_ddl_guards`.
- Verified with `scripts/check-closeout.py --fast` (`1,431/1,431` `ci` nextest passed), Shuttle
  (`shuttle_concurrent_fk_parent_delete_and_child_insert`), and all 44 `rizzdb-txn` Loom models.

