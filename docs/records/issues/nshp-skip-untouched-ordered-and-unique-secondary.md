---
id: IS-nshp
title: "Skip untouched ordered and unique secondary indexes per-index on WriteOp::Patch"
status: done
priority: P1
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# IS-nshp — Skip untouched ordered and unique secondary indexes per-index on WriteOp::Patch

## Goal

`WriteOp::Patch` previously skipped secondary ordered-index work only when **no** secondary ordered index was touched **and** the table had **zero** `UNIQUE` secondary indexes (`!has_unique`). As a result, updating a single non-indexed column (such as `UPDATE products SET stock = stock - 1 WHERE id = $1` on a table with `UNIQUE(sku)` and multiple `ORDERED` indexes) still resolved blobs, encoded keys, recorded `OldEntry` pre-images, and ran unique probes across every secondary index on the table.

Replace the all-or-nothing `!has_unique` guard with per-index dirty-column filtering matching InnoDB's `row_upd_sec_step` so every untouched secondary index (both `ORDERED` and `UNIQUE`) is skipped during `Patch` write checks, commit key-length checks, and commit delta generation.

## References

- `refs/mysql/storage/innobase/row/row0upd.cc` (`row_upd_sec_step`, `row_upd_changes_ord_field_binary_func`): per-secondary-index dirty-column check skipping untouched secondary and unique indexes during in-place updates.
- `refs/postgres/src/backend/access/heap/README.HOT` and `refs/postgres/src/backend/access/heap/heapam.c` (`HeapDetermineColumnsInfo`): tracking changed indexed columns per update to avoid redundant index maintenance.
- `refs/cockroach/pkg/sql/opt/optbuilder/update.go` and `refs/cockroach/pkg/sql/opt/norm/rules/mutation.opt`: filtering mutated secondary/unique indexes to those intersecting updated columns.

## Behavior

- `TxnIndexes::has_old_for(table, id, index)` and `TxnIndexes::record_subset_with_undo(table, id, touched, w, record_undo)` allow buffering pre-images, unique tuples, and probe flags strictly for the subset of secondary indexes whose columns intersect a `WriteOp::Patch`'s changed columns.
- `Txn::committed_index_owner_unchanged(table, owner, ix)` recognizes that a committed unique-key owner whose buffered write is a `WriteOp::Patch` leaving `ix`'s columns untouched still holds its committed unique key (preserving exact same-transaction `UniqueViolation` detection and `row_id_by_unique_index` visibility).
- `Txn::update_columns`, `Txn::prepare_batch_update` / `apply_row_column_update`, `Txn::apply_row_delete`, `Txn::index_check_with`, `commit::check_write_encoded_key_lens`, `commit::row_ordered_index_deltas`, and staged DDL `Patch -> Update` upgrades in `ddl.rs` all operate per-index.

## Tests

- `crates/rizzdb-txn/tests/fast/patch.rs::patch_skips_untouched_ordered_and_unique_indexes_per_index` across `Reference`, `Lsm`, and `Column` storage (untouched `UNIQUE` and `ORDERED` skip, same-txn duplicate `INSERT` and `row_id_by_unique_index` visibility, multi-step patches, savepoint rollback, delete pre-images, composite `UNIQUE(a, c)` single-column patch collision, and `Engine::verify`).

## Outcome

Delivered as specified:
- Added `TxnIndexes::has_old_for` and `TxnIndexes::record_subset_with_undo` in `crates/rizzdb-index/src/ordered.rs`.
- Replaced the all-or-nothing `!has_unique` guard in `crates/rizzdb-txn/src/txn/write.rs`, `commit.rs`, `read.rs`, and `ddl.rs` with per-index dirty-column filtering (`touched_ixs` / `active_ixs`) and `Txn::committed_index_owner_unchanged`.
- Verified via `scripts/check-closeout.py --pre-push` (including full `rizzdb-index`, `rizzdb-txn`, `rizzdb-exec`, `rizzdb-query`, clippy, fmt, records, and xtask checks).
