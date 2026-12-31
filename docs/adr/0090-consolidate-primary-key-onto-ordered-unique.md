# ADR-0090 — Consolidate primary key onto ordered unique index machinery

- **Status:** accepted
- **Created:** 2026-12-18
- **Amends:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0015](0015-column-primary-tables.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0057](0057-virtual-pg-catalog-and-information-schema-views.md), [ADR-0059](0059-tables-without-a-primary-key-via-optional-tree.md), [ADR-0067](0067-pull-based-row-cursors-for-key-and-ordered-index.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)
- **Amended by:** [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)
- **Related:** [ADR-0086](0086-explain-text-of-the-new-engine-s-plans.md)

## Context

Primary keys previously lived in a dedicated LSM tree (`Tree::Keys` / `LsmTreeKind::Keys`, `enc(pk) -> RowId`) with parallel code paths across `rizzdb-lsm`, `rizzdb-txn` (`TableReader`, `ConflictTable`, `Txn::own_keys`, `bulk_load`), `rizzdb-exec`, and `pg_catalog` (synthetic `_pkey` rows). Ordered `UNIQUE` indexes ([ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), `Tree::Index(IndexId)`) already maintain the exact same sorted key-to-`RowId` mapping (`enc(tuple) || seq_be_8 -> seq_le_8`) with Bloom filters on the tuple prefix. Keeping both trees duplicates storage, compaction, manifest, recovery, conflict, and planner code ahead of extracting the LSM authority crate.

## Decision

1. **Primary key as a catalog-owned ordered unique index:** `TableDef` carries `primary_key_index: Option<IndexId>` with the invariant `primary_key_index.is_some() == !primary_key.is_empty()`. Creating (or truncating) a keyed table allocates its primary-key `IndexId` first, names it `<table_name>_pkey` (auto-disambiguating on collision), and commits it atomically via `CatalogChange::CreateTableWithIndexes` with `IndexKind::Ordered { columns: primary_key, desc: all false, unique: true }`. Keyless tables have `primary_key_index: None` and allocate zero index trees.
2. **SQL and catalog invariants:** `TableDef::primary_key` stays on `TableDef` for O(1) `NOT NULL`, `PrimaryKeyChanged`, blob exclusion, and default `FOREIGN KEY` target resolution. `IndexDef::is_primary_key_of(table)` identifies the PK index: `IndexDef::validate` permits it while continuing to reject user-created duplicate-of-PK indexes; `DROP INDEX` refuses standalone drops of a primary-key index (allowing drops only inside the same `CatalogChange::Batch` as `DropTable`); `DROP COLUMN` rejects PK columns before generic `ColumnInUse`; `pg_catalog` and `information_schema` expose the real catalog `IndexDef` without synthetic `_pkey` entries. Primary-key index trees are never detached from a live table authority on `DROP`/`TRUNCATE` so concurrent pre-drop snapshots continue reading through the old table's PK index.
3. **Retire `Tree::Keys` and bump on-disk formats:** Remove `Tree::Keys`, `LsmTreeKind::Keys`, `LsmEntry::keys`, and `Versions::keys`. Because PK entries are stored as `enc(pk) || seq_be_8` in `Tree::Index(pk_id)`, encoded primary keys are capped at `MAX_ENCODED_KEY_BYTES - ROW_SUFFIX` (`16,376` bytes). Bump `MANIFEST_V10_MAGIC` (`RZMAN\0\0\x0a`), WAL `SEGMENT_FORMAT = 9`, and WAL payload `FORMAT_VERSION = 8` (serializing `TableDef::primary_key_index`) so pre-consolidation directories fail cleanly with `UnsupportedFormat`. Direct-run `bulk_load` allows a table's PK index (while still falling back when secondary indexes exist) and builds `Tree::Index(pk_id)` runs directly.
4. **Unified reader, conflict, write-set, and query access paths:** Narrow `TableReader` by removing duplicate PK-only methods in favor of unified `index_get_projected`, `index_probe`, `index_probes`, and `index_entries*`. Keep `RowCache` active for point lookups, probes, and warm range scans whenever `index == def.primary_key_index`. Add zero-allocation `prefix_probe` / `multi_prefix_probe` in `rizzdb-lsm` so cache-miss PK lookups and uniqueness probes never build a full `MergeCursor`. Unify `ConflictTable` onto `KeySpace::Index*` (mapping PK conflicts back to `ConflictTarget::Key`), emit PK `IndexDelta` directly from `WriteOp` (`own_keys` + `SpilledWriteSet` unchanged), and remove `Storage::pk_range`, `Storage::pk_extreme`, `Read::Pk`, `Extreme::Pk`, `Reader::pk_extreme`, and `Reader::key_entries_within*` from `rizzdb-exec` and `rizzdb-query` so PK ranges, limits, extremes, and `COUNT(*)` share the ordered-index planner path (preserving `RowRangeScan` / `pk` `EXPLAIN` labels).

## Alternatives considered

- **Keep `Tree::Keys` and wrap it behind the extracted storage trait:** Preserves duplicate LSM/manifest/recovery/conflict/planner paths and leaves `TableReader` bloated with redundant PK methods.
- **Drop `TableDef::primary_key` and derive it from the catalog:** Forces catalog lookups into row-local `TableDef::check_row`, `key_of`, `evolve`, and blob exclusion hot paths.

## Consequences

- `Tree::Keys`, duplicate `TableReader`/`Storage`/`Reader` PK methods, and synthetic `pg_catalog` `_pkey` rows disappear, simplifying `LsmAuthority`, `RefAuthority`, `ConflictTable`, `rizzdb-exec`, `pg_catalog`, and the storage crate extraction.
- Keyless tables pay zero memtable/run overhead for keys; keyed tables share one code path for ordered unique indexes and primary keys, including index-only `COUNT(*)` over PK ranges.
- On-disk format bumps (`ManifestV10`, WAL segment v9, payload v8) cleanly reject older directories via `UnsupportedFormat` (per [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), pre-1.0 compatibility policy).

## Amendments

### 2026-12-18 — [ADR-0091](0091-move-lsm-authority-into-rizzdb-store-and-make.md)

Narrows `TableReader` from 20 post-PK-consolidation methods down to 11 orthogonal methods in `rizzdb-store`.
