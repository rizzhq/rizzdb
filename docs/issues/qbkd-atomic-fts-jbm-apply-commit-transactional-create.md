---
id: ISS-qbkd
title: "Atomic FTS/JBM apply_commit, transactional CREATE INDEX pre-images, CHECK rename quoting, and durability hygiene"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-qbkd — Atomic FTS/JBM apply_commit, transactional CREATE INDEX pre-images, CHECK rename quoting, and durability hygiene

## Goal

Fix all Round 1 independent Red-Team findings in the transaction, durability, and derived-index
layers structurally (no band-aids):

1. **Atomic per-commit `apply_commit` & `apply_gen` in `FtsStore` and `JsonBitmapStore`:**
   Eliminate mid-commit torn snapshots and live FTS row clobbering when `persist_one` races
   multi-row or multi-table `apply_commit`.
2. **Transactional `CREATE [UNIQUE] INDEX` pre-image `OldEntry` tracking:** Record committed
   pre-images for all buffered updates/patches/deletes when staging ordered indexes on existing
   tables, merge missing `OldEntry` records in `TxnIndexes` with savepoint undo support, never
   capture uncommitted after-images in `index_check_with`, and scope `commit_with_ddl`'s
   `index_complete` guard to pre-existing indexes.
3. **`ALTER TABLE ... RENAME COLUMN` `CHECK` identifier quoting:** Double-quote uppercase,
   mixed-case, and SQL-keyword identifiers in `format_check_ident` so rewritten `CHECK`
   constraints never silently fold to a lowercase homonym column or fail to parse.
4. **Durability & authority hygiene:** Enforce the FK dependency guard in `Txn::drop_index`,
   treat post-install FTS/JBM sidecar persistence as best-effort so I/O errors never evict live
   indexes after WAL commit, retire replaced `.sys` files in `bulk_load`, and drain/seal the WAL
   before persisting dirty sidecars in `EngineInner::shut_down`.

## Outcome

Fixed all Round 1 transaction, durability, and derived-index defects structurally:

- **Atomic per-commit `FtsStore` & `JsonBitmapStore` application and `apply_gen` fencing:**
  Unified `FtsStore::apply_commit` (`crates/rizzdb-txn/src/fts.rs`) and
  `JsonBitmapStore::apply_commit` (`crates/rizzdb-txn/src/json_bitmap.rs`) to hold
  `write(&live.inner)` at most once per affected index per commit, incrementing a monotonic
  `apply_gen` inside the write lock. `persist_one` now captures `(snap_ts, snap_gen)` under the
  read lock and re-checks `apply_gen == snap_gen` under `write(&live.inner)` before swapping
  `disk_fts`, clearing `dirty`, or bumping `last_ts`, eliminating mid-commit torn snapshots and
  live FTS clobbering.
- **Transactional `CREATE [UNIQUE] INDEX` pre-images & `TxnIndexes` merging:** Updated
  `TxnIndexes::record_with_undo` and added `TxnIndexes::merge_old_entries_with_undo`
  (`crates/rizzdb-index/src/ordered.rs`); populated committed pre-images for all buffered
  `Update`/`Patch`/`Delete` writes when staging ordered indexes on existing tables in
  `Txn::create_index_def` (`crates/rizzdb-txn/src/txn/ddl.rs`); ensured `Txn::index_check_with`
  (`crates/rizzdb-txn/src/txn/write.rs`) reads the true committed row when `(t, id)` is already
  in `self.writes`; and scoped `commit_with_ddl`'s `index_complete` guard to pre-existing indexes
  (`index < base_index_count`).
- **Safe `CHECK` identifier quoting on `RENAME COLUMN`:** Restricted unquoted output in
  `format_check_ident` (`crates/rizzdb-core/src/schema.rs`) to lowercase-only non-keywords and
  expanded `is_check_sql_keyword` to cover all SQL keywords so mixed-case (`"Cost"`) and keyword
  (`"select"`) renames remain double-quoted and bound to the right column.
- **Authority & durability hygiene:** Added the FK dependency guard to `Txn::drop_index`
  (`crates/rizzdb-txn/src/txn/ddl.rs`), made post-install sidecar persistence best-effort in
  `finish_staged_{fts,jbm}_build`, retired unreferenced `.sys` files after `bulk_load` manifest
  install (`crates/rizzdb-txn/src/bulk_load.rs`), and ordered `seal_on_close()` before sidecar
  persistence in `EngineInner::shut_down` (`crates/rizzdb-txn/src/lib.rs`).
- **Verification:** Added regression tests in `crates/rizzdb-txn/tests/fast/transactional_ddl.rs`
  (across `Reference`, `Lsm`, and `Column` storages + concurrent FTS/JBM checkpoint race + FK
  drop guard) and `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` (mixed-case & keyword `CHECK`
  rename); `scripts/check-closeout.py --pre-push` (1,510/1,510) passed cleanly.

