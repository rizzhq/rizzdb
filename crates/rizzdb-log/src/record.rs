//! WAL record types (ADR-0002, docs/internals/mvcc-and-transactions.md).

use rizzdb_core::{
    CatalogVersion, ColumnId, IndexDef, Row, RowId, TableDef, TableId, Timestamp, TxnId, Value,
};

/// One WAL record: a committed transaction or a DDL statement.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "WAL Record is transient per-frame decode/encode; Commit is the hot inline variant"
)]
pub enum Record {
    /// Row mutations of one transaction.
    Commit(CommitRecord),
    /// One DDL statement.
    Catalog(CatalogRecord),
}

impl Record {
    /// The record's commit timestamp.
    pub fn commit_ts(&self) -> Timestamp {
        match self {
            Record::Commit(c) => c.commit_ts,
            Record::Catalog(c) => c.commit_ts,
        }
    }

    /// Names the record for error messages: commit timestamp and kind (with the transaction id
    /// and mutation count of a commit, or the DDL statement and its object).
    pub fn describe(&self) -> String {
        match self {
            Record::Commit(c) => format!(
                "commit record at commit_ts {} (txn {}, {} mutations)",
                c.commit_ts,
                c.txn_id,
                c.mutations.len()
            ),
            Record::Catalog(c) => {
                let change = match &c.change {
                    CatalogChange::CreateTable(d) => format!("create table {} {:?}", d.id, d.name),
                    CatalogChange::CreateTableWithIndexes { table, indexes } => format!(
                        "create table {} {:?} with {} index(es)",
                        table.id,
                        table.name,
                        indexes.len()
                    ),
                    CatalogChange::CreateIndex(d) => {
                        format!("create index {} {:?} on table {}", d.id, d.name, d.table)
                    }
                    CatalogChange::AlterTable { table, change } => {
                        format!("alter table {table}: {change:?}")
                    }
                    CatalogChange::DropIndex { index } => format!("drop index {index}"),
                    CatalogChange::DropTable { table } => format!("drop table {table}"),
                    CatalogChange::IndexReady { index } => format!("index {index} ready"),
                    CatalogChange::IndexFailed { index, reason } => {
                        format!("index {index} failed: {reason}")
                    }
                    CatalogChange::CreateView(v) => format!("create view {:?}", v.name),
                    CatalogChange::DropView { name } => format!("drop view {name:?}"),
                    CatalogChange::CreateSchema { name } => format!("create schema {name:?}"),
                    CatalogChange::DropSchema { name } => format!("drop schema {name:?}"),
                    CatalogChange::CreateSequence(s) => format!("create sequence {:?}", s.name),
                    CatalogChange::AlterSequence(s) => format!("alter sequence {:?}", s.name),
                    CatalogChange::DropSequence { name } => format!("drop sequence {name:?}"),
                    CatalogChange::RenameIndex { index, name } => {
                        format!("rename index {index} to {name:?}")
                    }
                    CatalogChange::CreateEnum(e) => format!("create enum {} {:?}", e.id, e.name),
                    CatalogChange::AlterEnum(e) => format!("alter enum {} {:?}", e.id, e.name),
                    CatalogChange::DropEnum { id, name } => format!("drop enum {id} {name:?}"),
                    CatalogChange::SetComment { target, .. } => format!("set comment {target:?}"),
                    CatalogChange::Batch(ops) => {
                        format!("catalog batch ({} op(s))", ops.len())
                    }
                };
                format!("catalog record at commit_ts {} ({change})", c.commit_ts)
            }
        }
    }
}

/// A committed transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRecord {
    /// Commit timestamp.
    pub commit_ts: Timestamp,
    /// Transaction id.
    pub txn_id: TxnId,
    /// Catalog version current at `commit_ts`.
    pub catalog_version: CatalogVersion,
    /// Non-empty, sorted by `(table, row_id)`, at most one per row.
    pub mutations: Vec<RowMutation>,
}

impl CommitRecord {
    /// Appends `(table, blob_file_id)` for every out-of-row blob referenced by this commit's
    /// mutations (`ADR-0089`).
    pub fn collect_blob_ids(&self, out: &mut Vec<(TableId, u64)>) {
        for m in &self.mutations {
            if let MutationOp::Put(row) = &m.op {
                for fid in row.blob_file_ids() {
                    out.push((m.table, fid));
                }
            }
        }
    }
}

/// One mutation chunk of a multi-record transaction (`KIND_TXN_CHUNK`, ADR-0081).
///
/// Appended during commit preparation outside the commit lock; carries no commit timestamp and
/// lies outside the WAL's dense-timestamp rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnChunkRecord {
    /// Transaction id matching the final [`TxnCommitRecord`].
    pub txn_id: TxnId,
    /// Zero-based chunk sequence number (`0..chunk_count`).
    pub chunk_no: u32,
    /// Non-empty mutations in commit-payload encoding.
    pub mutations: Vec<RowMutation>,
}

/// Final timestamped commit frame of a chunked transaction (`KIND_TXN_COMMIT`, ADR-0081).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnCommitRecord {
    /// Commit timestamp.
    pub commit_ts: Timestamp,
    /// Transaction id matching its preceding [`TxnChunkRecord`]s.
    pub txn_id: TxnId,
    /// Catalog version current at `commit_ts`.
    pub catalog_version: CatalogVersion,
    /// Number of preceding [`TxnChunkRecord`] frames (`chunk_no = 0..chunk_count`).
    pub chunk_count: u32,
    /// Running CRC32C over the chunks' payload CRCs in `chunk_no` order.
    pub chunks_crc: u32,
    /// Optional trailing mutations (may be empty if all mutations were written in chunks).
    pub mutations: Vec<RowMutation>,
}

/// Optional abort marker for an uncommitted chunked transaction (`KIND_TXN_ABORT`, ADR-0081).
///
/// Carries no commit timestamp and lets WAL readers discard the transaction's buffered chunks
/// early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxnAbortRecord {
    /// Transaction id whose preceding chunks are aborted.
    pub txn_id: TxnId,
}

/// The net effect of a transaction on one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowMutation {
    /// Table of the row.
    pub table: TableId,
    /// The row.
    pub row_id: RowId,
    /// Full after-image, partial-column update or delete.
    pub op: MutationOp,
}

/// What happened to a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MutationOp {
    /// Insert or update: the full after-image.
    Put(Row),
    /// Delete.
    Delete,
    /// An update of some slots of a live row (docs/internals/storage-and-wal.md). The after-image is the
    /// version committed at `base_ts` (the one the patch supersedes), conformed to the
    /// definition at the record's catalog version, with `slots` replaced; replay checks that
    /// the live version is that one.
    Patch {
        /// The commit timestamp of the superseded version (`0 < base_ts < commit_ts`).
        base_ts: Timestamp,
        /// The changed slots and their new values: non-empty, strictly ascending by column,
        /// no key column.
        slots: Vec<(ColumnId, Value)>,
    },
}

/// A DDL statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRecord {
    /// Commit timestamp.
    pub commit_ts: Timestamp,
    /// The catalog version this change produces.
    pub catalog_version: CatalogVersion,
    /// The change.
    pub change: CatalogChange,
}

/// A catalog change.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CatalogChange {
    /// Create a table.
    CreateTable(TableDef),
    /// Create a table together with one or more initially-ready ordered indexes atomically
    /// (change tag 11, catalog record version 6; docs/internals/mvcc-and-transactions.md amendment).
    CreateTableWithIndexes {
        /// The table definition.
        table: TableDef,
        /// Attached ordered indexes created ready on the empty table.
        indexes: Vec<IndexDef>,
    },
    /// Create an index: a bitmap index (ADR-0008) or an ordered index (ADR-0029).
    CreateIndex(IndexDef),
    /// Drop an index of either kind (change tag 6; docs/internals/indexes-and-segments.md).
    DropIndex {
        /// The index.
        index: rizzdb_core::IndexId,
    },
    /// Drop a table (change tag 9).
    DropTable {
        /// The table.
        table: TableId,
    },
    /// An ordered index becomes readable (change tag 8; docs/internals/indexes-and-segments.md).
    IndexReady {
        /// The index.
        index: rizzdb_core::IndexId,
    },
    /// An ordered index build failed permanently (change tag 10; docs/internals/indexes-and-segments.md).
    IndexFailed {
        /// The index.
        index: rizzdb_core::IndexId,
        /// Why the build failed.
        reason: String,
    },
    /// `ADD`, `RENAME` or `DROP COLUMN` of a table (change tags 3–5; ADR-0020).
    AlterTable {
        /// The table.
        table: TableId,
        /// The change.
        change: rizzdb_core::SchemaChange,
    },
    /// Create or replace a persisted SQL view (change tag 14, catalog record version 9).
    CreateView(rizzdb_core::ViewDef),
    /// Drop a persisted SQL view by name (change tag 15, catalog record version 9).
    DropView {
        /// The view name (matched ASCII case-insensitively).
        name: String,
    },
    /// Create a persisted SQL schema (change tag 16, catalog record version 10).
    CreateSchema {
        /// The schema name (stored ASCII-lowercased).
        name: String,
    },
    /// Drop a persisted SQL schema (change tag 17, catalog record version 10).
    DropSchema {
        /// The schema name (matched ASCII case-insensitively).
        name: String,
    },
    /// Create a persisted SQL sequence (change tag 18, catalog record version 10).
    CreateSequence(rizzdb_core::SequenceDef),
    /// Replace/advance a persisted SQL sequence definition and state (change tag 19, catalog
    /// record version 10).
    AlterSequence(rizzdb_core::SequenceDef),
    /// Drop a persisted SQL sequence by canonical key (change tag 20, catalog record version 10).
    DropSequence {
        /// The canonical sequence key (matched ASCII case-insensitively).
        name: String,
    },
    /// Rename an index (change tag 32, catalog record version 12; `ALTER TABLE ... RENAME CONSTRAINT`).
    RenameIndex {
        /// The index to rename.
        index: rizzdb_core::IndexId,
        /// The new index/constraint name.
        name: String,
    },
    /// Create a persisted user-defined `ENUM` type (change tag 33, catalog record version 13; `docs/internals/sql-and-types.md`).
    CreateEnum(rizzdb_core::EnumDef),
    /// Replace a persisted user-defined `ENUM` type definition (`ADD VALUE`, `RENAME VALUE`, `RENAME TO`;
    /// change tag 34, catalog record version 13; `docs/internals/sql-and-types.md`).
    AlterEnum(rizzdb_core::EnumDef),
    /// Drop a persisted user-defined `ENUM` type (change tag 35, catalog record version 13; `docs/internals/sql-and-types.md`).
    DropEnum {
        /// The dropped enum type ID (never reused).
        id: rizzdb_core::EnumTypeId,
        /// The canonical enum type key at drop time.
        name: String,
    },
    /// Set or clear a persisted object comment (`COMMENT ON`; change tag 36, catalog record
    /// version 15; `docs/internals/mvcc-and-transactions.md`).
    SetComment {
        /// Target object identity.
        target: rizzdb_core::CommentTarget,
        /// Comment text, or `None` to delete the comment.
        comment: Option<String>,
    },
    /// An ordered, non-empty sequence of atomic catalog changes committed together in one WAL
    /// frame at one `commit_ts` and one `catalog_version` (change tag 12, catalog record version
    /// 7; docs/internals/mvcc-and-transactions.md amendment). Nested `Batch` variants are forbidden.
    Batch(Vec<CatalogChange>),
}

impl CatalogChange {
    /// Returns the slice of atomic catalog operations carried by this change (the batch's inner
    /// slice for [`CatalogChange::Batch`], or a 1-element slice of `self` otherwise).
    pub fn ops(&self) -> &[CatalogChange] {
        match self {
            CatalogChange::Batch(ops) => ops.as_slice(),
            other => std::slice::from_ref(other),
        }
    }
}
