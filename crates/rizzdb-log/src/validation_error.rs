//! Typed validation error enum for WAL replay, catalog history, and component checks (`docs/internals/crates-and-errors.md`).

use std::fmt;

use rizzdb_core::{CatalogVersion, ColumnId, IndexId, RowId, TableId, Timestamp};

use crate::codec::CodecError;

/// Semantic validation failure on a WAL record, catalog transition, or system/table component
/// (`docs/internals/crates-and-errors.md`).
///
/// Carries typed classification for structural checks and formatted diagnostic context for
/// catalog/row-level violations (such as table names, primary keys, and schema rule errors)
/// reported in `Error::InvalidRecord`, `Error::WalCorrupted`, and [`crate::Truncation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayValidationError {
    /// Binary codec error while decoding a system/checkpoint payload.
    Codec(CodecError),
    /// `commit_ts` does not match the dense expected timestamp.
    CommitTsMismatch {
        /// Observed commit timestamp.
        found: Timestamp,
        /// Expected commit timestamp.
        expected: Timestamp,
    },
    /// Timestamp or sequence counter reached `u64::MAX`.
    CounterOverflow(&'static str),
    /// `catalog_version` does not match the current or next expected version.
    CatalogVersionMismatch {
        /// Observed catalog version.
        found: CatalogVersion,
        /// Expected or current catalog version.
        expected: CatalogVersion,
        /// Whether `expected` is the current version (`"current"`) or next (`"expected"`).
        label: &'static str,
    },
    /// Commit record contains zero mutations.
    EmptyCommit,
    /// Mutations are not strictly sorted by `(table, row_id)`.
    UnsortedMutations {
        /// Earlier table ID.
        prev_table: TableId,
        /// Earlier row ID.
        prev_row: RowId,
        /// Later out-of-order table ID.
        next_table: TableId,
        /// Later out-of-order row ID.
        next_row: RowId,
    },
    /// `row_id.sequence == u64::MAX` overflows `next_sequence`.
    RowSequenceOverflow {
        /// Owning table ID.
        table: TableId,
        /// Offending row ID.
        row_id: RowId,
    },
    /// Row sequence is not below the table header's `next_sequence`.
    RowSequenceOutOfBounds {
        /// Offending row ID.
        row_id: RowId,
        /// Declared `next_sequence` upper bound.
        next_sequence: u64,
    },
    /// Row ID in a component file does not strictly follow the previous row ID.
    UnsortedComponentRow {
        /// Offending row ID.
        row_id: RowId,
        /// Previous row ID.
        prev: Option<RowId>,
    },
    /// Row timestamp lies outside `(created_at, written_at]`.
    RowTimestampOutOfLifetime {
        /// Offending row ID.
        row_id: RowId,
        /// Observed row commit timestamp.
        ts: Timestamp,
        /// Table creation timestamp.
        created_at: Timestamp,
        /// Table component written/visible timestamp.
        written_at: Timestamp,
    },
    /// Referenced table ID does not exist in the catalog.
    UnknownTable {
        /// Missing table ID.
        table: TableId,
        /// Optional row ID for mutation-level context.
        row_id: Option<RowId>,
    },
    /// Referenced table has already been dropped.
    DroppedTable {
        /// Dropped table ID.
        table: TableId,
        /// Optional row ID for mutation-level context.
        row_id: Option<RowId>,
    },
    /// Table ID is not densely assigned.
    UnexpectedTableId {
        /// Observed table ID.
        found: TableId,
        /// Expected dense table ID.
        expected: u32,
    },
    /// Index ID is not densely assigned.
    UnexpectedIndexId {
        /// Observed index ID.
        found: IndexId,
        /// Expected dense index ID.
        expected: u32,
    },
    /// Referenced index ID does not exist in the catalog.
    UnknownIndex(IndexId),
    /// Referenced index has already been dropped.
    DroppedIndex(IndexId),
    /// Index lifecycle violation (not ordered, already ready, already failed, wrong table, etc.).
    IndexRule {
        /// Offending index ID.
        index: IndexId,
        /// Static rule description.
        reason: &'static str,
    },
    /// Column cannot be dropped while referenced by a live index.
    ColumnUsedByIndex {
        /// Table ID.
        table: TableId,
        /// Referenced column ID.
        column: ColumnId,
    },
    /// Catalog record timestamp does not advance past the previous catalog record.
    CatalogTsNotAdvancing {
        /// Observed catalog record timestamp.
        ts: Timestamp,
        /// Previous catalog record timestamp.
        after: Timestamp,
    },
    /// Object created after the checkpoint/state timestamp.
    ObjectCreatedAfterState {
        /// Object creation timestamp.
        created_at: Timestamp,
        /// State visible timestamp.
        visible_ts: Timestamp,
    },
    /// Catalog version disagrees with the number of DDL statements.
    CatalogVersionCountMismatch {
        /// Declared catalog version.
        version: CatalogVersion,
        /// Counted DDL statements.
        ddl_count: usize,
    },
    /// System file record count exceeds remaining body bytes.
    SystemRecordCountOverflow {
        /// Declared record count.
        count: u64,
        /// Remaining body bytes.
        remaining: usize,
    },
    /// System file contains a commit record instead of a catalog record.
    SystemCommitRecord {
        /// Record index inside the system file.
        index: u64,
        /// Commit timestamp of the unexpected record.
        commit_ts: Timestamp,
    },
    /// System file catalog record timestamp exceeds `replay_from`.
    SystemRecordAfterReplayFrom {
        /// Record index inside the system file.
        index: u64,
        /// Record commit timestamp.
        commit_ts: Timestamp,
        /// System file `replay_from`.
        replay_from: Timestamp,
    },
    /// Nested error while decoding/applying a specific system file record.
    SystemRecord {
        /// Record index inside the system file.
        index: u64,
        /// Formatted underlying decode or validation error.
        detail: String,
    },
    /// Static catalog or replay rule violation.
    Static(&'static str),
    /// Formatted semantic rule violation (e.g., `mutation_at(...)`, schema error, object name).
    Detail(String),
}

impl From<CodecError> for ReplayValidationError {
    #[inline]
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

impl fmt::Display for ReplayValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(err) => fmt::Display::fmt(err, f),
            Self::CommitTsMismatch { found, expected } => {
                write!(f, "commit_ts {found}, expected {expected}")
            }
            Self::CounterOverflow(msg) => f.write_str(msg),
            Self::CatalogVersionMismatch {
                found,
                expected,
                label,
            } => write!(f, "catalog version {found}, {label} {expected}"),
            Self::EmptyCommit => f.write_str("commit without mutations"),
            Self::UnsortedMutations {
                prev_table,
                prev_row,
                next_table,
                next_row,
            } => write!(
                f,
                "mutations not strictly sorted by (table, row_id): table {prev_table} {prev_row:?} before table {next_table} {next_row:?}"
            ),
            Self::RowSequenceOverflow { table, row_id } => write!(
                f,
                "table {table}, {row_id:?}: row_id sequence u64::MAX overflows next_sequence"
            ),
            Self::RowSequenceOutOfBounds {
                row_id,
                next_sequence,
            } => write!(
                f,
                "{row_id:?}: sequence not below next_sequence {next_sequence}"
            ),
            Self::UnsortedComponentRow { row_id, prev } => {
                write!(f, "{row_id:?} does not follow {prev:?}")
            }
            Self::RowTimestampOutOfLifetime {
                row_id,
                ts,
                created_at,
                written_at,
            } => write!(
                f,
                "{row_id:?}: commit_ts {ts} outside the table's lifetime ({created_at}, {written_at}]"
            ),
            Self::UnknownTable {
                table,
                row_id: Some(row_id),
            } => write!(f, "table {table}, {row_id:?}: unknown table"),
            Self::UnknownTable {
                table,
                row_id: None,
            } => write!(f, "unknown table {table}"),
            Self::DroppedTable {
                table,
                row_id: Some(row_id),
            } => write!(f, "table {table}, {row_id:?}: dropped table"),
            Self::DroppedTable {
                table,
                row_id: None,
            } => write!(f, "table {table} is dropped"),
            Self::UnexpectedTableId { found, expected } => {
                write!(f, "table id {found}, expected {expected}")
            }
            Self::UnexpectedIndexId { found, expected } => {
                write!(f, "index id {found}, expected {expected}")
            }
            Self::UnknownIndex(index) => write!(f, "unknown index {index}"),
            Self::DroppedIndex(index) => write!(f, "index {index} is dropped"),
            Self::IndexRule { index, reason } => write!(f, "index {index} {reason}"),
            Self::ColumnUsedByIndex { table, column } => {
                write!(f, "column {column} of table {table} is used by an index")
            }
            Self::CatalogTsNotAdvancing { ts, after } => write!(
                f,
                "catalog record at commit_ts {ts} does not follow the one at {after}"
            ),
            Self::ObjectCreatedAfterState {
                created_at,
                visible_ts,
            } => write!(
                f,
                "object created at {created_at}, after the state at {visible_ts}"
            ),
            Self::CatalogVersionCountMismatch { version, ddl_count } => {
                write!(
                    f,
                    "catalog version {version} but {ddl_count} DDL statements"
                )
            }
            Self::SystemRecordCountOverflow { count, remaining } => {
                write!(f, "{count} records do not fit in {remaining} bytes")
            }
            Self::SystemCommitRecord { index, commit_ts } => {
                write!(
                    f,
                    "record {index}: a commit record at commit_ts {commit_ts}"
                )
            }
            Self::SystemRecordAfterReplayFrom {
                index,
                commit_ts,
                replay_from,
            } => write!(
                f,
                "record {index}: commit_ts {commit_ts} after replay_from {replay_from}"
            ),
            Self::SystemRecord { index, detail } => write!(f, "record {index}: {detail}"),
            Self::Static(msg) => f.write_str(msg),
            Self::Detail(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ReplayValidationError {}
