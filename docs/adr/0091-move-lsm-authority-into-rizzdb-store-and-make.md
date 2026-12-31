# ADR-0091 — Move LSM authority into rizzdb-store and make reference store test-only

- **Status:** accepted
- **Created:** 2026-12-18
- **Amends:** [ADR-0013](0013-authority-interface-and-table-storage.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0015](0015-column-primary-tables.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)
- **Amended by:** [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)

## Context

Approximately 10k lines of LSM table authority code (`lsm/*`, `blobs.rs`, `checked_vfs.rs`,
`chunked.rs`, `reference.rs`, `table.rs` traits) lived inside `rizzdb-txn` behind a 20-method
`TableReader` trait (25 before primary-key consolidation in [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)), and the in-memory
`RefAuthority` (`RowStorage::Reference`) remained compiled and selectable in production builds and
staged DDL paths. Separating storage authority execution from MVCC transaction orchestration
clarifies crate boundaries, narrows the table-read contract, and ensures production builds compile
only the LSM row/column authority.

## Decision

1. **Extract `crates/rizzdb-store`** sitting directly below `rizzdb-txn` in the workspace DAG:
   `rizzdb-core ← rizzdb-log ← {rizzdb-sync, rizzdb-lsm} ← rizzdb-store ← rizzdb-txn` (with
   `rizzdb-seed` as a dev-dependency, enforced by `cargo xtask check-disallowed`). `rizzdb-store`
   owns `LsmAuthority`, `LsmEnv`, `LsmConfig`, `BlobCatalog`, `CheckedVfs`, `StorageCounters`,
   `StorageProgress`, `LsmStats`, the chunked-read helpers, and the storage traits (`TableReader`,
   `ApplySink`, `DurableComponent`, `Gc`, `TableProbe`).
2. **Narrow `TableReader` from 20 methods to 11 orthogonal methods:**
   - `lower`, `get`, `multi_get(ts, ids, projection, cache: ReadCache)`,
   - `scan(ts, req: ScanRequest)` (unifying `scan`, `scan_filtered`, `scan_with_json`, and
     `scan_rows_filtered` via `ScanRequest` + `Projection::FilteredRows`),
   - `scan_columns_owned`,
   - `index_get(ts, index, prefix, slots: Option<&[usize]>)` (unifying `index_get` and
     `index_get_projected`),
   - `index_probes(ts, index, prefixes, out: &mut [Option<RowId>])` (with `TableReaderExt::index_probe`
     convenience helper and a stack-allocated 1-key fast path),
   - `index_entries(ts, index, range, cursor, dir: ScanDir, max)` (unifying forward and reverse),
   - `index_entries_count`, `index_range`,
   - `estimate(req: EstimateRequest)` (unifying `RunRows` / `rows_estimate`, `MemtableRows` /
     `memtable_entries`, and `IndexEntries` / `index_entries_estimate`; `live_bytes` stays on `Gc`).
   `rizzdb-txn` keeps only the thin `Table` facade, `LsmStorage` / `ExecutorBulkPool` adapter over
   `BulkEncoderPool`, staged-DDL `EphemeralTable`, and `ReaderSource` bridge to `rizzdb-index`.
3. **Make the reference store test-only (`#[cfg(feature = "testing")]`).**
   - `rizzdb_store::reference::RefAuthority`, `RowStorage::Reference`, and full-state checkpoint
     helpers are compiled only under `feature = "testing"`.
   - Production builds (including plain `rizzdb-bench` without `verify`) contain no reference-store
     code; `rizzdb-txn` staged DDL (`create_table_staged`, `truncate_table_staged`) uses
     `EphemeralTable` instead of `RefAuthority`.
   - `rizzdb_core::TableStorage::Reference` retains its wire tag (`1`) in `rizzdb-core` /
     `rizzdb-log` for catalog codec stability and virtual tables, and both `txn/ddl.rs` (staging)
     and `open.rs` (open/create) reject reference-stored tables in non-`testing` builds with
     `Error::Unsupported`.
   - `rizzdb-store/src/reference.rs` is counted in `xtask count-lines` `SUPPORT_FILES`.

## Alternatives considered

- **Keep `LsmAuthority` in `rizzdb-txn` and only gate `RefAuthority`:** leaves ~10k lines of
  storage internals and a 20-method reader trait coupled to MVCC orchestration, and lets
  `rizzdb-txn` reach directly into LSM internals without a crate boundary.
- **Move `LsmAuthority` into `rizzdb-lsm`:** `rizzdb-lsm` is deliberately lock-free and
  stateless with respect to `rizzdb-sync` (lock ranks, `RootCell`, `Clock`, `loom`/`shuttle`
  primitives); adding `rizzdb-sync` to `rizzdb-lsm` would blur the file-format vs authority split.
- **Delete `RefAuthority` entirely:** `RefAuthority` remains valuable as an independent in-memory
  differential oracle across MVCC, SQL, and crash tests when `testing` is enabled.

## Consequences

- `rizzdb-txn` shrinks substantially (~9k production lines moved to `rizzdb-store`) and interacts
  with table storage through an 11-method `TableReader` plus narrow write/GC/durability traits.
- `FaultyTable` and any future storage wrappers implement 11 reader methods instead of 20.
- Production binaries compile zero reference-store code while preserving full differential test
  coverage under `testing`.

## Amendments

### 2026-12-30 — [ADR-0131](0131-partial-and-expression-ordered-indexes-ir-purity.md)

Adds `rizzdb-funcs` to `rizzdb-store` so `RefIndex` evaluates partial predicates and expression keys identically to `LsmAuthority`.
