//! WAL record types (ADR 0002, 0012).

use nexdb_core::{
    CatalogVersion, ColumnId, IndexDef, ProjectionDef, Row, RowId, TableDef, TableId, Timestamp,
    TxnId, Value,
};

/// One WAL record: a committed transaction or a DDL statement.
#[derive(Clone, Debug, PartialEq, Eq)]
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
                    CatalogChange::CreateProjection(d) => {
                        format!(
                            "create projection {} {:?} on table {}",
                            d.id, d.name, d.table
                        )
                    }
                    CatalogChange::CreateIndex(d) => {
                        format!("create index {} {:?} on table {}", d.id, d.name, d.table)
                    }
                    CatalogChange::AlterTable { table, change } => {
                        format!("alter table {table}: {change:?}")
                    }
                    CatalogChange::DropIndex { index } => format!("drop index {index}"),
                    CatalogChange::DropProjection { projection } => {
                        format!("drop projection {projection}")
                    }
                    CatalogChange::IndexReady { index } => format!("index {index} ready"),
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
    /// Phase 22 (ADR 0027): an update of some slots of a live row. The after-image is the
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
    /// Create a column projection (ADR 0007).
    CreateProjection(ProjectionDef),
    /// Create an index: a bitmap index (ADR 0008) or an ordered index (ADR 0029).
    CreateIndex(IndexDef),
    /// Phase 23 (ADR 0030): drop an index of either kind (change tag 6).
    DropIndex {
        /// The index.
        index: nexdb_core::IndexId,
    },
    /// Phase 23 (ADR 0030): drop a column projection (change tag 7).
    DropProjection {
        /// The projection.
        projection: nexdb_core::ProjectionId,
    },
    /// Phase 23 (ADR 0030 decision 6): an ordered index becomes readable (change tag 8).
    IndexReady {
        /// The index.
        index: nexdb_core::IndexId,
    },
    /// Phase 16 (ADR 0020): `ADD`, `RENAME` or `DROP COLUMN` of a table (change tags 3–5).
    AlterTable {
        /// The table.
        table: TableId,
        /// The change.
        change: nexdb_core::SchemaChange,
    },
}
