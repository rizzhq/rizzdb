# ADR-0059 — Tables without a primary key via optional Tree::Keys

- **Status:** accepted
- **Created:** 2026-12-11
- **Amends:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0025](0025-encoded-keys-and-composite-primary-keys.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md)
- **Amended by:** [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

## Context

RizzDB previously required every table to declare 1 to 16 `PRIMARY KEY` columns ([ADR-0025](0025-encoded-keys-and-composite-primary-keys.md)
decision 3, [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md)). However, physical row identity in the storage engine has always been an
internal monotonic 8-byte `RowId` (`Tree::Rows: RowId → row`), with `Tree::Keys` (`primary key →
RowId`) acting solely as an auxiliary unique index. Requiring an explicit primary key creates
unnecessary friction for PostgreSQL migrations, staging/event/log tables, and join tables, and
forces analytical append-only tables (`WITH (storage = 'column')`) to pay memory, sort, and write
amplification for an unused `Tree::Keys` tree.

## Decision

1. **Optional primary keys (`0..=16` columns):** `TableDef::primary_key` may be empty
   (`TableDef::has_primary_key()`). `TableDef::key_of` and `Key::of_row` return `Option<Key>`
   (`None` for keyless tables); `Key::encode` and embedded primary-key read APIs (`get_by_pk`,
   `row_id_by_pk`, `scan_range`, `pk_extreme`, `key_entries_within`) return `Error::InvalidQuery`
   on keyless tables.
2. **Zero `Tree::Keys` overhead, unchanged manifest format:** Keyless tables leave `Tree::Keys`
   empty in `LsmEntry` and `Version` (zero memtable key writes, zero flushed runs, zero compaction
   work, zero PK row-cache entries, and direct-run `bulk_load` skips PK sorting and writing).
3. **Additive `CATALOG_KIND_VERSION_5 = 5`:** `CatalogChange::CreateTable` emits version 5 only
   when `primary_key` is empty (carrying storage kind and full `TableConstraints`, same layout as
   v4 with `key_count = 0`). Catalog records for tables with a primary key remain byte-identical
   to v1–v4; records below v5 with `key_count = 0` are rejected at decode.
4. **MVCC and SQL multiset semantics:** Keyless tables skip `KeySpace::Primary` conflict tracking
   and PK uniqueness checks while retaining `RowId` first-committer-wins conflict detection and
   secondary `UNIQUE` index enforcement. Concurrent identical inserts commit cleanly; concurrent
   updates or deletes of the same `RowId` abort with `WriteConflict(Row)`. Complex `UPDATE`/`DELETE`
   filters outside the physical planner resolve target `RowId`s directly rather than via PK lookup.
   `pg_catalog` / `information_schema` omit synthetic `_pkey` entries for keyless tables, and
   `FOREIGN KEY ... REFERENCES parent` without explicit columns fails unless `parent` has a PK
   (while referencing an explicit `UNIQUE` column set works).

## Alternatives considered

- **Synthetic hidden `rowid` primary-key column in `rizzdb-sql`:** Smaller change to `rizzdb-txn`,
  but wastes RAM, CPU, and disk maintaining a `Tree::Keys` index over an artificial key and
  complicates `SELECT *`, `ALTER TABLE`, and `pg_catalog` column numbering.
- **Removing `Tree::Keys` from `ManifestV2` / `Version`:** Breaks manifest compatibility and
  requires format migration for no extra storage savings over an empty `LsmTree` (0 runs).

## Consequences

- Append-only analytical and staging tables avoid `Tree::Keys` write amplification and bulk-load
  key-sorting memory.
- Standard SQL / PostgreSQL DDL without `PRIMARY KEY` works out of the box alongside secondary
  ordered, unique, bitmap, and full-text indexes, `FOREIGN KEY`, `ON CONFLICT`, and WAL recovery.
- Future WAL-based replication works naturally because `RowMutation` already carries
  `RowId`.

## Amendments

### 2026-12-18

Per [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), `Tree::Keys` is removed altogether. Keyed tables store their primary key in a catalog-owned ordered unique index (`TableDef::primary_key_index = Some(pk_id)`, `Tree::Index(pk_id)`), while keyless tables have `TableDef::primary_key_index = None` and allocate zero index trees.
