//! Error type shared by all NexDB crates.

use crate::ids::{ColumnId, RowId, TableId};
use crate::value::Value;

/// Errors returned by NexDB operations.
///
/// Later phases add variants; the enum is `#[non_exhaustive]` so that stays additive.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Commit-time conflict under first-committer-wins (ADR 0005).
    #[error("write conflict in table {table} on {target:?}")]
    WriteConflict {
        /// Table of the conflict.
        table: TableId,
        /// The conflicting row or key.
        target: ConflictTarget,
    },
    /// An insert's primary key is visible in the transaction's overlaid view (ADR 0005).
    #[error("duplicate key in table {table}")]
    DuplicateKey {
        /// Table of the insert.
        table: TableId,
    },
    /// The row is not visible to the transaction.
    #[error("row {row:?} not found in table {table}")]
    RowNotFound {
        /// Table of the row.
        table: TableId,
        /// The row.
        row: RowId,
    },
    /// An update tried to change the primary key; use delete plus insert (ADR 0005).
    #[error("update of row {row:?} in table {table} changes its primary key")]
    PrimaryKeyChanged {
        /// Table of the row.
        table: TableId,
        /// The row.
        row: RowId,
    },
    /// No table with this name exists in the snapshot's catalog.
    #[error("unknown table {name:?}")]
    UnknownTableName {
        /// Requested name.
        name: String,
    },
    /// The table does not exist in the snapshot's catalog.
    #[error("unknown table {table}")]
    UnknownTable {
        /// Requested table.
        table: TableId,
    },
    /// A table with this name already exists.
    #[error("table {name:?} already exists")]
    TableExists {
        /// Requested name.
        name: String,
    },
    /// A value does not match its column's type.
    #[error("type mismatch in column {column}")]
    TypeMismatch {
        /// Offending column.
        column: ColumnId,
    },
    /// NULL in a NOT NULL column.
    #[error("null in NOT NULL column {column}")]
    NullViolation {
        /// Offending column.
        column: ColumnId,
    },
    /// A row has the wrong number of values.
    #[error("row has {actual} values, table has {expected} columns")]
    ArityMismatch {
        /// Number of columns.
        expected: usize,
        /// Number of values.
        actual: usize,
    },
    /// Text is not valid JSON.
    #[error("invalid JSON: {message}")]
    InvalidJson {
        /// Parser message.
        message: String,
    },
    /// A table definition is invalid.
    #[error("invalid schema: {message}")]
    InvalidSchema {
        /// What is wrong.
        message: String,
    },
}

/// What a [`Error::WriteConflict`] conflicted on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictTarget {
    /// A row this transaction updated or deleted has a newer committed version.
    Row(RowId),
    /// A row holding a key this transaction inserted has a newer committed version.
    Key(Value),
}

/// Result alias using [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
