//! Binary encoding of WAL records (ADR-0002).
//!
//! Little-endian, length-prefixed, no external codec crate. Every decoder checks bounds before
//! reading and rejects trailing garbage, invalid UTF-8, and counts that claim more elements
//! than the input length allows.

mod catalog;
mod comment;
mod error;
mod filter;
mod index_expr;
mod primitives;
mod records;
#[cfg(test)]
mod tests;

#[cfg(doc)]
use crate::record::TxnCommitRecord;
#[cfg(doc)]
use rizzdb_core::{ColumnTypeBound, TableConstraints};

pub use error::CodecError;
pub use filter::*;
pub use primitives::*;
pub use records::*;

/// Record payload format version written by this binary (format 3: docs/internals/storage-and-wal.md; format 4:
/// ADR-0029/docs/internals/indexes-and-segments.md; format 5: docs/internals/indexes-and-segments.md, bitmap `CreateIndex` with positions and bands;
/// format 6: ADR-0035, catalog change tags 1 and 7 for removed column projections are invalid;
/// format 7: ADR-0081, chunked multi-record transactions `KIND_TXN_CHUNK`/`KIND_TXN_COMMIT`/
/// `KIND_TXN_ABORT`; format 9: structured `(schema, name)` `ObjectName` catalog identity encoding;
/// format 10: ID-bound binary `CatalogExpr` for `CHECK`/`DEFAULT` and `SequenceId` encoding).
/// The WAL reader refuses a frame of any other payload format with `Error::UnsupportedFormat`
/// before decoding it.
pub const FORMAT_VERSION: u8 = 10;
/// Version of the record kinds' field layout, after the kind byte.
pub const KIND_VERSION: u8 = 1;
/// Version 2 of the catalog record kind: a `CreateTable` is followed by its storage kind
/// (`1` reference, `2` LSM). Written only for a table stored as an LSM tree, so a database
/// without LSM tables stays byte-identical to version 1
/// (decided by agent judgment (delegated 2026-11-02)); the other catalog changes keep version 1
/// and decode under either version.
pub const CATALOG_KIND_VERSION_2: u8 = 2;
/// Version 3 of the catalog record kind (docs/internals/mvcc-and-transactions.md): a `CreateTable` is followed by its storage
/// kind and its persisted [`TableConstraints`] (`default_exprs` and `checks`). Written only when
/// `constraints` is non-empty, keeping v1/v2 records byte-identical for tables without SQL defaults
/// or CHECK constraints.
pub const CATALOG_KIND_VERSION_3: u8 = 3;
/// Version 4 of the catalog record kind (docs/internals/mvcc-and-transactions.md amendment): extends v3 with persisted
/// `FOREIGN KEY` constraints (`TableConstraints::foreign_keys`). Written only when `foreign_keys`
/// is non-empty, keeping v1/v2/v3 records byte-identical otherwise.
pub const CATALOG_KIND_VERSION_4: u8 = 4;
/// Version 5 of the catalog record kind: allows `CreateTable` with an empty `primary_key`
/// (`key_count == 0`). Written only when `primary_key` is empty, keeping v1–v4 records
/// byte-identical for tables with a primary key.
pub const CATALOG_KIND_VERSION_5: u8 = 5;
/// Version 6 of the catalog record kind (docs/internals/mvcc-and-transactions.md amendment): adds change tag 11
/// (`CreateTableWithIndexes`) to persist a table together with its initially-ready ordered unique
/// indexes in one atomic WAL frame. Written only for `CreateTableWithIndexes`, keeping v1–v5
/// records byte-identical.
pub const CATALOG_KIND_VERSION_6: u8 = 6;
/// Version 7 of the catalog record kind (docs/internals/mvcc-and-transactions.md amendment): adds change tag 12
/// (`CatalogChange::Batch`) to persist an ordered, non-empty sequence of atomic catalog changes
/// (such as `DROP TABLE` with indexes, `TRUNCATE`, or transactional DDL) in one WAL frame.
/// Written only for `Batch`, keeping v1–v6 records byte-identical.
pub const CATALOG_KIND_VERSION_7: u8 = 7;
/// Version 8 of the catalog record kind (docs/internals/mvcc-and-transactions.md amendment): extends `TableConstraints` with
/// persisted [`ColumnTypeBound`] entries (`type_bounds`) and adds change tag 13
/// (`SchemaChange::AddColumnBounded`). Written only when a record carries column type bounds,
/// keeping v1–v7 records byte-identical.
pub const CATALOG_KIND_VERSION_8: u8 = 8;
/// Version 9 of the catalog record kind: adds change tags 14 (`CatalogChange::CreateView`) and
/// 15 (`CatalogChange::DropView`) to persist SQL views in the WAL and catalog history. Written
/// only when a record carries view DDL, keeping v1–v8 records byte-identical.
pub const CATALOG_KIND_VERSION_9: u8 = 9;
/// Version 10 of the catalog record kind: adds change tags 16–20 (`CreateSchema`, `DropSchema`,
/// `CreateSequence`, `AlterSequence`, `DropSequence`) to persist SQL schemas and sequences in
/// the WAL and catalog history. Written only when a record carries schema or sequence DDL,
/// keeping v1–v9 records byte-identical.
pub const CATALOG_KIND_VERSION_10: u8 = 10;
/// Version 11 of the catalog record kind: extends `CreateView` with explicit ID-based `deps` and
/// `CreateSequence`/`AlterSequence` with stable `owned_by_id: Option<(TableId, ColumnId)>`
/// (`docs/internals/mvcc-and-transactions.md`). Written only when a record carries v11 metadata, keeping v1–v10 records
/// byte-identical.
pub const CATALOG_KIND_VERSION_11: u8 = 11;
/// Version 12 of the catalog record kind (`docs/internals/mvcc-and-transactions.md` amendment): adds change tags 24–32
/// (`RenameTable`, `SetColumnDefault`, `AddCheck`, `AddForeignKey`, `DropCheck`,
/// `DropForeignKey`, `RenameConstraint`, `ValidateConstraint`, `RenameIndex`) and persists
/// `CheckConstraint::validated` / `ForeignKeyConstraint::validated` flags on `CreateTable` /
/// `CreateTableWithIndexes`. Written only when a record carries v12 metadata, keeping v1–v11
/// records byte-identical.
pub const CATALOG_KIND_VERSION_12: u8 = 12;
/// Version 13 of the catalog record kind (`docs/internals/sql-and-types.md`): adds change tags 33–35 (`CreateEnum`,
/// `AlterEnum`, `DropEnum`) and `ViewDep::Enum` (tag 3). Written only when a record carries enum
/// DDL or enum view dependencies, keeping v1–v12 records byte-identical.
pub const CATALOG_KIND_VERSION_13: u8 = 13;
/// Version 14 of the catalog record kind (`docs/internals/indexes-and-segments.md`): adds ordered index kind tag 6 for partial
/// and/or expression ordered indexes. Written only when a record creates a partial or expression
/// ordered index, keeping plain ordered indexes (tags 2/4) and v1–v13 records byte-identical.
pub const CATALOG_KIND_VERSION_14: u8 = 14;
/// Version 15 of the catalog record kind (`docs/internals/mvcc-and-transactions.md`): adds change tag 36 (`SetComment`) and
/// `ForeignKeyAction::SetDefault` (tag 4). Written only when a record carries a comment change or
/// `SET DEFAULT` FK action, keeping v1–v14 records byte-identical.
pub const CATALOG_KIND_VERSION_15: u8 = 15;
/// Record kind tag of a commit record.
pub const KIND_COMMIT: u8 = 1;
/// Record kind tag of a catalog record.
pub const KIND_CATALOG: u8 = 2;
/// Record kind tag of an atomic mixed catalog + commit WAL frame (ADR-0060).
pub const KIND_CATALOG_AND_COMMIT: u8 = 3;
/// Record kind tag of a chunked transaction mutation chunk (ADR-0081).
pub const KIND_TXN_CHUNK: u8 = 4;
/// Record kind tag of a chunked transaction final commit frame (ADR-0081).
pub const KIND_TXN_COMMIT: u8 = 5;
/// Record kind tag of a chunked transaction abort marker (ADR-0081).
pub const KIND_TXN_ABORT: u8 = 6;
/// Version 1 of [`KIND_CATALOG_AND_COMMIT`]: `(CatalogRecord, CommitRecord)` pair.
pub const MIXED_KIND_VERSION_1: u8 = 1;
/// Version 2 of [`KIND_CATALOG_AND_COMMIT`]: atomic `(CatalogRecord, TxnCommitRecord)` pair
/// referencing preceding [`KIND_TXN_CHUNK`] frames for large/spilled staged-DDL transactions.
pub const MIXED_KIND_VERSION_2: u8 = 2;

/// Whether `(kind, kind_version)` is a known WAL record kind and version.
pub const fn is_known_kind_version(kind: u8, kind_version: u8) -> bool {
    (matches!(
        kind,
        KIND_COMMIT | KIND_CATALOG | KIND_TXN_CHUNK | KIND_TXN_COMMIT | KIND_TXN_ABORT
    ) && kind_version == KIND_VERSION)
        || (kind == KIND_CATALOG
            && matches!(
                kind_version,
                CATALOG_KIND_VERSION_2
                    | CATALOG_KIND_VERSION_3
                    | CATALOG_KIND_VERSION_4
                    | CATALOG_KIND_VERSION_5
                    | CATALOG_KIND_VERSION_6
                    | CATALOG_KIND_VERSION_7
                    | CATALOG_KIND_VERSION_8
                    | CATALOG_KIND_VERSION_9
                    | CATALOG_KIND_VERSION_10
                    | CATALOG_KIND_VERSION_11
                    | CATALOG_KIND_VERSION_12
                    | CATALOG_KIND_VERSION_13
                    | CATALOG_KIND_VERSION_14
                    | CATALOG_KIND_VERSION_15
            ))
        || (kind == KIND_CATALOG_AND_COMMIT
            && matches!(kind_version, MIXED_KIND_VERSION_1 | MIXED_KIND_VERSION_2))
}

/// Folds one chunk's payload CRC into the running checksum carried by [`TxnCommitRecord::chunks_crc`]
/// (ADR-0081).
#[inline]
pub fn accumulate_chunks_crc(running: u32, chunk_crc: u32) -> u32 {
    crate::crc32c_append(running, &chunk_crc.to_le_bytes())
}

/// A zero-allocation typed decoding result (`docs/internals/crates-and-errors.md`).
pub type DecodeResult<T> = Result<T, CodecError>;
