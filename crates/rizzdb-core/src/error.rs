//! Error type shared by all RizzDB crates.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::ids::{ColumnId, IndexId, RowId, SnapshotInterval, TableId, Timestamp};
use crate::key::Key;

/// Errors returned by RizzDB operations.
///
/// Later phases add variants; the enum is `#[non_exhaustive]` so that stays additive.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Commit-time conflict under first-committer-wins (ADR-0005).
    WriteConflict {
        /// Table of the conflict.
        table: TableId,
        /// The conflicting row or key.
        target: ConflictTarget,
    },
    /// An insert's primary key is visible in the transaction's overlaid view (ADR-0005).
    DuplicateKey {
        /// Table of the insert.
        table: TableId,
    },
    /// A write's non-NULL tuple of a unique ordered index is held by another visible row in the
    /// transaction's overlaid view (ADR-0029 decision 4).
    UniqueViolation {
        /// Table of the write.
        table: TableId,
        /// The unique index.
        index: crate::IndexId,
    },
    /// The row is not visible to the transaction.
    RowNotFound {
        /// Table of the row.
        table: TableId,
        /// The row.
        row: RowId,
    },
    /// An update tried to change the primary key; use delete plus insert (ADR-0005).
    PrimaryKeyChanged {
        /// Table of the row.
        table: TableId,
        /// The row.
        row: RowId,
    },
    /// No table with this name exists in the snapshot's catalog.
    UnknownTableName {
        /// Requested name.
        name: String,
    },
    /// The table does not exist in the snapshot's catalog.
    UnknownTable {
        /// Requested table.
        table: TableId,
    },
    /// The index does not exist in the snapshot's catalog.
    UnknownIndex {
        /// Requested index.
        index: IndexId,
    },
    /// No column with this name in the queried table or output.
    UnknownColumnName {
        /// Requested name.
        name: String,
    },
    /// The query is ill-typed or ill-formed (docs/internals/sql-and-types.md, ADR-0125).
    InvalidQuery {
        /// Typed classification for SQLSTATE dispatch and programmatic handling.
        kind: QueryErrorKind,
        /// What is wrong.
        message: String,
    },
    /// An `Int64` aggregate left the `i64` range (docs/internals/sql-and-types.md).
    NumericOverflow,
    /// A forced access path cannot answer the query (no applicable index).
    AccessPathUnavailable {
        /// The forced path.
        path: crate::error::AccessPath,
    },
    /// A table with this name already exists.
    TableExists {
        /// Requested name.
        name: String,
    },
    /// A value does not match its column's type.
    TypeMismatch {
        /// Offending column.
        column: ColumnId,
    },
    /// NULL in a NOT NULL column.
    NullViolation {
        /// Offending column.
        column: ColumnId,
    },
    /// A row has the wrong number of values.
    ArityMismatch {
        /// Number of columns.
        expected: usize,
        /// Number of values.
        actual: usize,
    },
    /// Text is not valid JSON.
    InvalidJson {
        /// Parser message.
        message: String,
    },
    /// A value constructor or parser got an invalid value (a decimal above 18 digits, a date
    /// that does not exist, text that is not a value of the type; docs/internals/sql-and-types.md).
    InvalidValue {
        /// What is wrong.
        message: String,
    },
    /// Invalid character encoding or embedded NUL byte in UTF-8 text/wire input (SQLSTATE `22021`,
    /// `docs/internals/server-and-security.md`).
    InvalidEncoding {
        /// What is wrong.
        message: String,
    },
    /// A table or index definition is invalid (`ADR-0125`).
    InvalidSchema {
        /// Typed classification for SQLSTATE dispatch.
        kind: SchemaErrorKind,
        /// What is wrong.
        message: String,
    },
    /// A DDL `DROP` or `ALTER` is blocked by dependent catalog objects (`2BP01`, docs/internals/mvcc-and-transactions.md).
    DependentObjectsStillExist {
        /// Description of the blocking dependent object(s).
        message: String,
    },
    /// The WAL write or fsync failed; the commit may or may not be durable (ADR-0003).
    CommitOutcomeUnknown,
    /// A previous `CommitOutcomeUnknown` poisoned the database; restart required.
    Poisoned,
    /// The encoded record exceeds the 16 MiB limit (ADR-0002).
    TransactionTooLarge {
        /// Encoded size in bytes.
        size: usize,
    },
    /// A record passed to the durable layer violates the state rules.
    InvalidRecord {
        /// Which rule failed.
        reason: String,
    },
    /// A file system operation failed (`ADR-0126`).
    Io(Box<IoError>),
    /// The WAL is corrupt beyond a torn tail (`ADR-0126`).
    WalCorrupted(Box<CorruptedFileError>),
    /// A checkpoint file is corrupt (`ADR-0126`).
    CheckpointCorrupted(Box<CheckpointCorruptedError>),
    /// A block or meta region of an LSM run failed its CRC or decode, or a key-tree entry has
    /// no row. Permanent: the same read fails again. It never poisons the engine (`ADR-0126`).
    StorageCorrupted(Box<CorruptedFileError>),
    /// A commit waited `stall_timeout` for a write stall of an LSM table to clear (too many
    /// frozen memtables or L0 runs, or the write buffer full). Raised by `Txn::commit` before the
    /// commit section: nothing was written and nothing is poisoned; `commit` consumed the
    /// transaction, so a retry runs the work again in a new transaction (as after `WriteConflict`;
    /// `ADR-0126`).
    WriteStalled(Box<WriteStalledError>),
    /// WAL segments with valid frames exist, but no valid manifest.
    ManifestMissing,
    /// The directory holds no database.
    NotADatabase,
    /// A historical read below the GC horizon (docs/internals/mvcc-and-transactions.md).
    SnapshotTooOld {
        /// Requested read timestamp.
        requested: Timestamp,
        /// Current horizon.
        horizon: Timestamp,
    },
    /// A historical read above the last published commit.
    SnapshotInFuture {
        /// Requested read timestamp.
        requested: Timestamp,
        /// Last published commit.
        visible: Timestamp,
    },
    /// A representation cannot answer a read at this snapshot (README invariant 5, `ADR-0126`).
    NotCovered(Box<NotCoveredError>),
    /// The directory already holds a database.
    DatabaseExists,
    /// `create` found a file that no interrupted `create` writes, or an entry that is no
    /// regular file (docs/internals/storage-and-wal.md amendment): the directory is not a database and not empty. Nothing
    /// was removed.
    DirectoryNotEmpty {
        /// The first such name, in listing order (files first).
        name: String,
    },
    /// Another engine holds the directory's lock (docs/internals/storage-and-wal.md): in this process or in another one.
    /// Nothing in the directory was touched.
    DatabaseLocked {
        /// Which directory, and by what the lock is held if known.
        message: String,
    },
    /// The engine was closed (docs/internals/mvcc-and-transactions.md): its `Engine` handle dropped. A session's
    /// `begin*`, every commit and every storage step after the close return it; nothing was
    /// written.
    Closed,
    /// The operation is not supported by the table's authority (e.g. updates and deletes on the
    /// append-only columnar test authority). Raised at operation time; nothing reaches the
    /// commit.
    Unsupported {
        /// What is not supported.
        message: String,
    },
    /// An LSM-only maintenance or inspection operation was called on a table that is not stored
    /// as an LSM tree (`ADR-0125`).
    NotAnLsmTable {
        /// The non-LSM table.
        table: TableId,
    },
    /// A query operator (such as a hash join build side) exceeded its memory budget.
    MemoryBudgetExceeded {
        /// Bytes required so far.
        used: usize,
        /// Configured budget in bytes.
        budget: usize,
    },
    /// A file of a format this binary does not read, older or newer (docs/internals/storage-and-wal.md and ADR-0036 as
    /// amended: one check per kind, on the format byte; an older format is never a fallback and
    /// never a leftover). The file itself was not modified. (For [`FormatKind::RecordPayload`],
    /// recovery may already have extended the manifest's lease; `ADR-0126`.)
    UnsupportedFormat(Box<UnsupportedFormatError>),
    /// A write in a read-only transaction (ADR-0017: the kind is fixed at begin). Raised at
    /// operation time; nothing is buffered.
    ReadOnlyTransaction,
    /// The commit of a writer whose snapshot predates an `ADD COLUMN` or `DROP COLUMN` of a
    /// table it wrote (ADR-0020); the application retries. Also `rizzdb_query::run` of a
    /// retained plan, in a read or a write, made under another definition of its table than the
    /// one at the reader's snapshot (a column added, dropped or renamed since); the application
    /// plans again.
    SchemaChanged {
        /// The table.
        table: TableId,
    },
    /// `DROP COLUMN` of a column an index references (projections are retired, ADR-0035).
    ColumnInUse {
        /// The table.
        table: TableId,
        /// The column.
        column: ColumnId,
    },
    /// A step of a background task panicked, which ended the task; recorded as the task's
    /// background error, which no later step clears.
    TaskPanicked {
        /// The panic's message.
        message: String,
    },
    /// A query was cancelled because its statement deadline expired, the client disconnected,
    /// the memory-pressure watchdog selected it, or an explicit cancellation request was received
    /// (`ADR-0125`, `ADR-0126`).
    QueryCancelled {
        /// Typed cancellation reason for SQLSTATE dispatch and canonical message generation.
        kind: CancelKind,
        /// Optional context overriding [`CancelKind::message`] (e.g. client `CopyFail` text).
        detail: Option<Box<str>>,
    },
    /// The caller is not permitted to execute a gated administrative or maintenance statement
    /// over this interface (docs/internals/storage-and-wal.md).
    PermissionDenied {
        /// Why permission was denied.
        message: String,
    },
    /// An online ordered-index build failed permanently (`CatalogChange::IndexFailed`; docs/internals/indexes-and-segments.md).
    IndexBuildFailed {
        /// The index whose build failed.
        index: IndexId,
        /// Why the build failed.
        reason: String,
    },
    /// A row write violated a table or column `CHECK` constraint (`docs/internals/mvcc-and-transactions.md`, `ADR-0126`;
    /// SQLSTATE `23514`).
    CheckViolation(Box<ConstraintViolation>),
    /// A `RELEASE` or `ROLLBACK TO` referenced a savepoint name that does not exist (`docs/internals/mvcc-and-transactions.md`;
    /// SQLSTATE `3B001`).
    InvalidSavepoint {
        /// Savepoint name.
        name: String,
    },
    /// A savepoint or transaction-control command requires an active transaction (`docs/internals/mvcc-and-transactions.md`;
    /// SQLSTATE `25P01`).
    NoActiveTransaction,
    /// A row write or DDL operation violated a `FOREIGN KEY` constraint (`docs/internals/mvcc-and-transactions.md`, `ADR-0126`;
    /// SQLSTATE `23503`).
    ForeignKeyViolation(Box<ConstraintViolation>),
    /// A parent `DELETE` or `UPDATE` violated a `FOREIGN KEY ... RESTRICT` constraint
    /// (PostgreSQL 19 SQL-standard SQLSTATE `23001`, `ADR-0126`).
    RestrictViolation(Box<ConstraintViolation>),
    /// A SQL command violated a cardinality rule (e.g. `ON CONFLICT DO UPDATE` affecting the same
    /// target row twice in one statement; SQLSTATE `21000`).
    CardinalityViolation {
        /// What was violated.
        message: String,
    },
    /// A SQL type modifier or function parameter is outside its valid domain (e.g. `DECIMAL(0, 0)`
    /// or `DECIMAL(39, 0)`; SQLSTATE `22023`).
    InvalidParameterValue {
        /// What parameter was invalid.
        message: String,
    },
    /// A POSIX regular expression pattern is syntactically invalid (SQLSTATE `2201B`).
    InvalidRegularExpression {
        /// What is invalid about the pattern.
        message: String,
    },
    /// Division or modulo by zero (SQLSTATE `22012`).
    DivisionByZero,
    /// Invalid date or timestamp syntax (SQLSTATE `22007`).
    InvalidDatetimeFormat {
        /// What input failed syntax validation.
        message: String,
    },
    /// Calendar or clock field out of valid range (SQLSTATE `22008`).
    DatetimeFieldOverflow {
        /// What datetime field was out of range.
        message: String,
    },
    /// Non-positive argument to a logarithm function (SQLSTATE `2201E`, `ADR-0126`).
    InvalidArgumentForLogarithm,
    /// Invalid argument to `SQRT` or `POWER` (SQLSTATE `2201F`, `ADR-0126`).
    InvalidArgumentForPower {
        /// Which domain rule was violated.
        kind: PowerErrorKind,
    },
    /// String value exceeds a `VARCHAR(n)` or `CHAR(n)` character length bound (SQLSTATE `22001`,
    /// `ADR-0126`).
    StringDataRightTruncation {
        /// Bounded string type kind (`VARCHAR` or `CHAR`).
        kind: CharTypeKind,
        /// Configured character length bound `n`.
        max_len: u32,
    },
    /// A row or table lock could not be acquired (`NOWAIT` or `lock_timeout`; ADR-0082, SQLSTATE
    /// `55P03`).
    LockNotAvailable {
        /// The table whose row lock could not be acquired.
        table: TableId,
    },
    /// Acquiring a row or table lock would close a wait-for cycle (ADR-0082, SQLSTATE `40P01`).
    DeadlockDetected,
}

impl Error {
    /// Constructs a generic syntax/shape [`Error::InvalidQuery`] (`QueryErrorKind::Syntax`).
    pub fn invalid_query(message: impl Into<String>) -> Self {
        Self::InvalidQuery {
            kind: QueryErrorKind::Syntax,
            message: message.into(),
        }
    }

    /// Constructs a classified [`Error::InvalidQuery`] with an explicit [`QueryErrorKind`].
    pub fn query_error(kind: QueryErrorKind, message: impl Into<String>) -> Self {
        Self::InvalidQuery {
            kind,
            message: message.into(),
        }
    }

    /// Constructs a generic [`Error::InvalidSchema`] (`SchemaErrorKind::InvalidDefinition`).
    pub fn invalid_schema(message: impl Into<String>) -> Self {
        Self::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: message.into(),
        }
    }

    /// Constructs a classified [`Error::InvalidSchema`] with an explicit [`SchemaErrorKind`].
    pub fn schema_error(kind: SchemaErrorKind, message: impl Into<String>) -> Self {
        Self::InvalidSchema {
            kind,
            message: message.into(),
        }
    }

    /// Constructs a zero-allocation [`Error::QueryCancelled`] whose display text comes from
    /// [`CancelKind::message`].
    #[must_use]
    pub const fn cancelled(kind: CancelKind) -> Self {
        Self::QueryCancelled { kind, detail: None }
    }

    /// Constructs a classified [`Error::QueryCancelled`] carrying custom override detail.
    pub fn query_cancelled(kind: CancelKind, detail: impl Into<Box<str>>) -> Self {
        Self::QueryCancelled {
            kind,
            detail: Some(detail.into()),
        }
    }

    /// Constructs a boxed [`Error::Io`].
    pub fn io(op: &'static str, file: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Io(Box::new(IoError {
            op,
            file: file.into(),
            message: message.into(),
        }))
    }

    /// Constructs a boxed [`Error::WalCorrupted`].
    pub fn wal_corrupted(file: impl Into<String>, offset: u64, reason: impl Into<String>) -> Self {
        Self::WalCorrupted(Box::new(CorruptedFileError {
            file: file.into(),
            offset,
            reason: reason.into(),
        }))
    }

    /// Constructs a boxed [`Error::CheckpointCorrupted`].
    pub fn checkpoint_corrupted(file: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::CheckpointCorrupted(Box::new(CheckpointCorruptedError {
            file: file.into(),
            reason: reason.into(),
        }))
    }

    /// Constructs a boxed [`Error::StorageCorrupted`].
    pub fn storage_corrupted(
        file: impl Into<String>,
        offset: u64,
        reason: impl Into<String>,
    ) -> Self {
        Self::StorageCorrupted(Box::new(CorruptedFileError {
            file: file.into(),
            offset,
            reason: reason.into(),
        }))
    }

    /// Constructs a boxed [`Error::WriteStalled`].
    pub fn write_stalled(
        table: TableId,
        reason: impl Into<String>,
        cause: Option<Box<Error>>,
    ) -> Self {
        Self::WriteStalled(Box::new(WriteStalledError {
            table,
            reason: reason.into(),
            cause,
        }))
    }

    /// Constructs a boxed [`Error::NotCovered`].
    pub fn not_covered(
        table: TableId,
        requested: Timestamp,
        coverage: Option<SnapshotInterval>,
    ) -> Self {
        Self::NotCovered(Box::new(NotCoveredError {
            table,
            requested,
            coverage,
        }))
    }

    /// Constructs a boxed [`Error::UnsupportedFormat`].
    pub fn unsupported_format(
        file: impl Into<String>,
        kind: FormatKind,
        found: u32,
        expected: u32,
    ) -> Self {
        Self::UnsupportedFormat(Box::new(UnsupportedFormatError {
            file: file.into(),
            kind,
            found,
            expected,
        }))
    }

    /// Constructs a boxed [`Error::CheckViolation`].
    pub fn check_violation(table: impl Into<String>, constraint: impl Into<String>) -> Self {
        Self::CheckViolation(Box::new(ConstraintViolation {
            table: table.into(),
            constraint: constraint.into(),
        }))
    }

    /// Constructs a boxed [`Error::ForeignKeyViolation`].
    pub fn foreign_key_violation(table: impl Into<String>, constraint: impl Into<String>) -> Self {
        Self::ForeignKeyViolation(Box::new(ConstraintViolation {
            table: table.into(),
            constraint: constraint.into(),
        }))
    }

    /// Constructs a boxed [`Error::RestrictViolation`].
    pub fn restrict_violation(table: impl Into<String>, constraint: impl Into<String>) -> Self {
        Self::RestrictViolation(Box::new(ConstraintViolation {
            table: table.into(),
            constraint: constraint.into(),
        }))
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WriteConflict { table, target } => {
                write!(f, "write conflict in table {table} on {target}")
            }
            Self::DuplicateKey { table } => write!(f, "duplicate key in table {table}"),
            Self::UniqueViolation { table, index } => {
                write!(
                    f,
                    "duplicate tuple of unique index {index} in table {table}"
                )
            }
            Self::RowNotFound { table, row } => write!(f, "row {row:?} not found in table {table}"),
            Self::PrimaryKeyChanged { table, row } => {
                write!(
                    f,
                    "update of row {row:?} in table {table} changes its primary key"
                )
            }
            Self::UnknownTableName { name } => write!(f, "unknown table {name:?}"),
            Self::UnknownTable { table } => write!(f, "unknown table {table}"),
            Self::UnknownIndex { index } => write!(f, "unknown index {index}"),
            Self::UnknownColumnName { name } => write!(f, "unknown column {name:?}"),
            Self::InvalidQuery { message, .. } => write!(f, "invalid query: {message}"),
            Self::NumericOverflow => f.write_str("numeric overflow"),
            Self::AccessPathUnavailable { path } => {
                write!(f, "access path {path:?} is not applicable")
            }
            Self::TableExists { name } => write!(f, "table {name:?} already exists"),
            Self::TypeMismatch { column } => write!(f, "type mismatch in column {column}"),
            Self::NullViolation { column } => write!(f, "null in NOT NULL column {column}"),
            Self::ArityMismatch { expected, actual } => {
                write!(f, "row has {actual} values, table has {expected} columns")
            }
            Self::InvalidJson { message } => write!(f, "invalid JSON: {message}"),
            Self::InvalidValue { message } => write!(f, "invalid value: {message}"),
            Self::InvalidEncoding { message } => f.write_str(message),
            Self::InvalidSchema { message, .. } => write!(f, "invalid schema: {message}"),
            Self::DependentObjectsStillExist { message } => f.write_str(message),
            Self::CommitOutcomeUnknown => f.write_str("commit outcome unknown"),
            Self::Poisoned => {
                f.write_str("database poisoned by an earlier I/O failure; restart required")
            }
            Self::TransactionTooLarge { size } => write!(f, "transaction too large: {size} bytes"),
            Self::InvalidRecord { reason } => write!(f, "invalid record: {reason}"),
            Self::Io(io) => write!(f, "I/O error in {} on {:?}: {}", io.op, io.file, io.message),
            Self::WalCorrupted(c) => {
                write!(f, "WAL corrupted in {} at offset {}: {}", c.file, c.offset, c.reason)
            }
            Self::CheckpointCorrupted(c) => {
                write!(f, "checkpoint {} corrupted: {}", c.file, c.reason)
            }
            Self::StorageCorrupted(c) => write!(
                f,
                "storage corrupted in {} at offset {}: {}",
                c.file, c.offset, c.reason
            ),
            Self::WriteStalled(s) => {
                write!(f, "write stalled on table {}: {}", s.table, s.reason)?;
                if let Some(c) = &s.cause {
                    write!(f, "; cause: {c}")?;
                }
                Ok(())
            }
            Self::ManifestMissing => f.write_str("no valid manifest, but the WAL holds records"),
            Self::NotADatabase => f.write_str("not a database"),
            Self::SnapshotTooOld { requested, horizon } => {
                write!(
                    f,
                    "snapshot {requested} is older than the GC horizon {horizon}"
                )
            }
            Self::SnapshotInFuture { requested, visible } => {
                write!(
                    f,
                    "snapshot {requested} is newer than the last commit {visible}"
                )
            }
            Self::NotCovered(nc) => write!(
                f,
                "table {} not covered at {} (coverage {:?})",
                nc.table, nc.requested, nc.coverage
            ),
            Self::DatabaseExists => f.write_str("database already exists"),
            Self::DirectoryNotEmpty { name } => write!(
                f,
                "directory not empty: {name} is not a file of an interrupted create"
            ),
            Self::DatabaseLocked { message } => write!(f, "database locked: {message}"),
            Self::Closed => f.write_str("the engine is closed"),
            Self::Unsupported { message } => write!(f, "unsupported: {message}"),
            Self::NotAnLsmTable { table } => write!(f, "table {table} is not an LSM table"),
            Self::MemoryBudgetExceeded { used, budget } => {
                write!(f, "memory budget exceeded: {used} bytes > {budget} bytes")
            }
            Self::UnsupportedFormat(u) => write!(
                f,
                "{}: {} format {}, this binary reads format {} only",
                u.file, u.kind, u.found, u.expected
            ),
            Self::ReadOnlyTransaction => f.write_str("write in a read-only transaction"),
            Self::SchemaChanged { table } => {
                write!(
                    f,
                    "table {table} changed shape since the snapshot or the plan"
                )
            }
            Self::ColumnInUse { table, column } => {
                write!(f, "column {column} of table {table} is used by an index")
            }
            Self::TaskPanicked { message } => write!(f, "a background task panicked: {message}"),
            Self::QueryCancelled { kind, detail } => {
                let reason = detail.as_deref().unwrap_or_else(|| kind.message());
                write!(f, "query cancelled: {reason}")
            }
            Self::PermissionDenied { message } => write!(f, "permission denied: {message}"),
            Self::IndexBuildFailed { index, reason } => {
                write!(f, "ordered index {index} build failed: {reason}")
            }
            Self::CheckViolation(v) => write!(
                f,
                "new row for relation \"{}\" violates check constraint \"{}\"",
                v.table, v.constraint
            ),
            Self::InvalidSavepoint { name } => {
                write!(f, "savepoint \"{name}\" does not exist")
            }
            Self::NoActiveTransaction => f.write_str("no active transaction"),
            Self::ForeignKeyViolation(v) => write!(
                f,
                "update or delete on or insert into \"{}\" violates foreign key constraint \"{}\"",
                v.table, v.constraint
            ),
            Self::RestrictViolation(v) => write!(
                f,
                "update or delete on table referenced by \"{}\" violates RESTRICT setting of foreign key constraint \"{}\"",
                v.table, v.constraint
            ),
            Self::CardinalityViolation { message } => f.write_str(message),
            Self::InvalidParameterValue { message } => {
                write!(f, "invalid parameter value: {message}")
            }
            Self::InvalidRegularExpression { message } => {
                write!(f, "invalid regular expression: {message}")
            }
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::InvalidDatetimeFormat { message } => {
                write!(f, "invalid datetime format: {message}")
            }
            Self::DatetimeFieldOverflow { message } => {
                write!(f, "datetime field overflow: {message}")
            }
            Self::InvalidArgumentForLogarithm => f.write_str(
                "invalid argument for logarithm: cannot take logarithm of zero or a negative number",
            ),
            Self::InvalidArgumentForPower { kind } => {
                write!(f, "invalid argument for power function: {kind}")
            }
            Self::StringDataRightTruncation { kind, max_len } => {
                write!(f, "value too long for type {kind}({max_len})")
            }
            Self::LockNotAvailable { table } => {
                write!(f, "could not obtain lock on row in table {table}")
            }
            Self::DeadlockDetected => f.write_str("deadlock detected"),
        }
    }
}

impl core::error::Error for Error {}

/// Boxed payload for [`Error::Io`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoError {
    /// Operation name.
    pub op: &'static str,
    /// File name (empty for directory operations).
    pub file: String,
    /// Underlying error.
    pub message: String,
}

/// Boxed payload for [`Error::WalCorrupted`] and [`Error::StorageCorrupted`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorruptedFileError {
    /// Segment, run, or table file.
    pub file: String,
    /// Byte offset of the problem (`0` when the whole file is affected).
    pub offset: u64,
    /// What is wrong.
    pub reason: String,
}

/// Boxed payload for [`Error::CheckpointCorrupted`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointCorruptedError {
    /// Checkpoint file.
    pub file: String,
    /// What is wrong.
    pub reason: String,
}

/// Boxed payload for [`Error::WriteStalled`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteStalledError {
    /// The table whose stall did not clear.
    pub table: TableId,
    /// Which stall rule held.
    pub reason: String,
    /// The error of the background task that failed to clear the stall (the stalled table's
    /// storage task, else the checkpoint task, else the committer's last failed help step;
    /// docs/internals/storage-and-wal.md); `None` when the stall is plain load.
    pub cause: Option<Box<Error>>,
}

/// Boxed payload for [`Error::NotCovered`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotCoveredError {
    /// Table.
    pub table: TableId,
    /// Requested read timestamp.
    pub requested: Timestamp,
    /// What the representation covers, if it holds the table at all.
    pub coverage: Option<SnapshotInterval>,
}

/// Boxed payload for [`Error::UnsupportedFormat`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedFormatError {
    /// The file.
    pub file: String,
    /// What kind of format.
    pub kind: FormatKind,
    /// The format byte found.
    pub found: u32,
    /// The format this binary reads.
    pub expected: u32,
}

/// Boxed payload for [`Error::CheckViolation`], [`Error::ForeignKeyViolation`], and
/// [`Error::RestrictViolation`] (`ADR-0126`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintViolation {
    /// Table or referencing relation name.
    pub table: String,
    /// Constraint name or expression text.
    pub constraint: String,
}

/// Domain violation kind for [`Error::InvalidArgumentForPower`] (`ADR-0126`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PowerErrorKind {
    /// `SQRT(x)` where `x < 0`.
    NegativeSqrt,
    /// `POWER(0, y)` where `y < 0`.
    ZeroToNegativePower,
    /// `POWER(x, y)` where `x < 0` and `y` is finite and non-integer.
    NegativeToNonIntegerPower,
}

impl PowerErrorKind {
    /// Canonical PostgreSQL-compatible error description for this power/sqrt domain error.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NegativeSqrt => "cannot take square root of a negative number",
            Self::ZeroToNegativePower => "zero raised to a negative power is undefined",
            Self::NegativeToNonIntegerPower => {
                "a negative number raised to a non-integer power yields a complex result"
            }
        }
    }
}

impl core::fmt::Display for PowerErrorKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.message())
    }
}

/// Bounded character column type kind for [`Error::StringDataRightTruncation`] (`ADR-0126`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CharTypeKind {
    /// `VARCHAR(n)` / `character varying(n)`.
    Varchar,
    /// `CHAR(n)` / `character(n)`.
    Char,
}

impl CharTypeKind {
    /// Standard SQL type name for this bounded character type.
    #[must_use]
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Varchar => "character varying",
            Self::Char => "character",
        }
    }
}

impl core::fmt::Display for CharTypeKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.sql_name())
    }
}

/// Structured classification for [`Error::InvalidQuery`], carrying the exact PostgreSQL SQLSTATE
/// from the producer so callers and the wire layer never parse error prose (`ADR-0125`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum QueryErrorKind {
    /// Generic syntax error or invalid query shape (SQLSTATE `42601`).
    #[default]
    Syntax,
    /// Statement exceeded the lexer token limit (SQLSTATE `42601`).
    TokenLimitExceeded,
    /// Duplicate column name in a table definition or column list (SQLSTATE `42701`).
    DuplicateColumn,
    /// Ambiguous column reference (SQLSTATE `42702`).
    AmbiguousColumn,
    /// Duplicate table, CTE, or column alias (SQLSTATE `42712`).
    DuplicateAlias,
    /// Invalid column reference (e.g. `SELECT DISTINCT`/`ORDER BY`, ordinal out of range, or
    /// missing unique constraint for `ON CONFLICT`; SQLSTATE `42P10`).
    InvalidColumnReference,
    /// Grouping or aggregate placement violation (SQLSTATE `42803`).
    GroupingError,
    /// Undefined function or operator for the given argument types (SQLSTATE `42883`).
    UndefinedFunction,
    /// Datatype mismatch in an expression, predicate, or clause (SQLSTATE `42804`).
    DatatypeMismatch,
    /// Explicit cast between incompatible types is not supported (SQLSTATE `42846`).
    CannotCoerce,
    /// Prepared statement name already exists (SQLSTATE `42P05`).
    DuplicatePreparedStatement,
    /// Cursor or portal name already exists (SQLSTATE `42P03`).
    DuplicateCursor,
    /// Wire protocol violation (e.g. mismatched `Bind` parameter counts or formats; SQLSTATE `08P01`).
    ProtocolViolation,
    /// Object is not in a prerequisite state (e.g. `currval`/`lastval` before `nextval`, or
    /// re-executing a completed non-query portal; SQLSTATE `55000`).
    ObjectNotInPrerequisiteState,
    /// Schema already exists (SQLSTATE `42P06`).
    DuplicateSchema,
    /// Schema does not exist or no schema selected (SQLSTATE `3F000`).
    InvalidSchemaName,
    /// Object is of the wrong type (e.g. sequence operation on a non-sequence; SQLSTATE `42809`).
    WrongObjectType,
    /// Explicit non-`DEFAULT` value supplied for a `GENERATED ALWAYS` column (SQLSTATE `428C9`).
    GeneratedAlways,
    /// Command issued inside an aborted transaction block (SQLSTATE `25P02`).
    InFailedSqlTransaction,
    /// Command cannot run inside a transaction block (SQLSTATE `25001`).
    ActiveSqlTransaction,
    /// Unrecognized configuration parameter or catalog object (SQLSTATE `42704`).
    UndefinedObject,
    /// Missing `FROM`-clause entry or mismatched table qualifier (SQLSTATE `42P01`).
    UndefinedTable,
    /// Disallowed SQL `NULL` value (e.g. JSON object key or JSONB path element; SQLSTATE `22004`).
    NullValueNotAllowed,
    /// Prepared statement does not exist (SQLSTATE `26000`).
    InvalidSqlStatementName,
    /// Negative or invalid row count in `LIMIT` / `FETCH` clause (SQLSTATE `2201W`).
    InvalidRowCountInLimitClause,
    /// Negative row count in `OFFSET` clause (SQLSTATE `2201X`).
    InvalidRowCountInResultOffsetClause,
}

impl QueryErrorKind {
    /// PostgreSQL SQLSTATE corresponding to this query error kind.
    #[must_use]
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::Syntax | Self::TokenLimitExceeded => "42601",
            Self::DuplicateColumn => "42701",
            Self::AmbiguousColumn => "42702",
            Self::DuplicateAlias => "42712",
            Self::InvalidColumnReference => "42P10",
            Self::GroupingError => "42803",
            Self::UndefinedFunction => "42883",
            Self::DatatypeMismatch => "42804",
            Self::CannotCoerce => "42846",
            Self::DuplicatePreparedStatement => "42P05",
            Self::DuplicateCursor => "42P03",
            Self::ProtocolViolation => "08P01",
            Self::ObjectNotInPrerequisiteState => "55000",
            Self::DuplicateSchema => "42P06",
            Self::InvalidSchemaName => "3F000",
            Self::WrongObjectType => "42809",
            Self::GeneratedAlways => "428C9",
            Self::InFailedSqlTransaction => "25P02",
            Self::ActiveSqlTransaction => "25001",
            Self::UndefinedObject => "42704",
            Self::UndefinedTable => "42P01",
            Self::NullValueNotAllowed => "22004",
            Self::InvalidSqlStatementName => "26000",
            Self::InvalidRowCountInLimitClause => "2201W",
            Self::InvalidRowCountInResultOffsetClause => "2201X",
        }
    }
}

/// Structured classification for [`Error::InvalidSchema`] (`ADR-0125`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SchemaErrorKind {
    /// Generic invalid table or index definition (SQLSTATE `42P16`).
    #[default]
    InvalidDefinition,
    /// Invalid object definition such as a non-`IMMUTABLE` index expression or predicate
    /// (SQLSTATE `42P17`; `docs/internals/indexes-and-segments.md`).
    InvalidObjectDefinition,
    /// Duplicate column name in a table definition or `ALTER TABLE` (SQLSTATE `42701`).
    DuplicateColumn,
    /// Duplicate constraint or object name in `ALTER TABLE` (SQLSTATE `42710`).
    DuplicateObject,
}

impl SchemaErrorKind {
    /// PostgreSQL SQLSTATE corresponding to this schema error kind.
    #[must_use]
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::InvalidDefinition => "42P16",
            Self::InvalidObjectDefinition => "42P17",
            Self::DuplicateColumn => "42701",
            Self::DuplicateObject => "42710",
        }
    }
}

/// Typed cancellation reason carried by [`Error::QueryCancelled`] (`ADR-0125`, `ADR-0126`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CancelKind {
    /// Explicit cancellation request (`CancelRequest` or cooperative cancel flag; SQLSTATE `57014`).
    #[default]
    UserRequest,
    /// Statement exceeded `statement_timeout` (SQLSTATE `57014`).
    StatementTimeout,
    /// Server memory-pressure watchdog cancelled the query (SQLSTATE `53200`).
    MemoryPressure,
    /// Server shutdown or client disconnect interrupted the query (SQLSTATE `57014`).
    Shutdown,
}

impl CancelKind {
    /// PostgreSQL SQLSTATE corresponding to this cancellation kind.
    #[must_use]
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::MemoryPressure => "53200",
            Self::UserRequest | Self::StatementTimeout | Self::Shutdown => "57014",
        }
    }

    /// Canonical PostgreSQL-compatible message generated when [`Error::QueryCancelled`] carries no
    /// custom `detail` (`ADR-0126`).
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::UserRequest => "canceling statement due to user request",
            Self::StatementTimeout => "canceling statement due to statement timeout",
            Self::MemoryPressure => "canceling statement due to server memory pressure",
            Self::Shutdown => "terminating connection due to server shutdown",
        }
    }
}

/// Exhaustive recovery/verification classification of [`Error`] (`ADR-0125`, `ADR-0126`).
///
/// Defined inside `rizzdb-core` so `rustc` enforces exhaustive handling of every [`Error`] variant
/// even though [`Error`] is `#[non_exhaustive]` for downstream crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorRecoveryClass {
    /// Explicit cancellation or memory-budget abort (never corruption).
    CancelledOrBudget,
    /// Historical snapshot GC'd or engine closed/poisoned (abort verify; never silent corruption).
    SnapshotOrClosed,
    /// Underlying VFS/OS I/O error.
    Io,
    /// Structural, checksum, format, or non-I/O error treated as corruption during verify/load.
    Other,
}

impl Error {
    /// Single-authority PostgreSQL SQLSTATE mapping across every [`Error`] variant (`ADR-0125`).
    ///
    /// Matched exhaustively inside `rizzdb-core` (no wildcard arm) so every newly added variant
    /// must be assigned an explicit SQLSTATE at compile time.
    #[must_use]
    pub const fn sqlstate(&self) -> &'static str {
        match self {
            Self::UnknownTableName { .. } | Self::UnknownTable { .. } => "42P01",
            Self::UnknownColumnName { .. } => "42703",
            Self::UnknownIndex { .. } => "42704",
            Self::TableExists { .. } => "42P07",
            Self::InvalidQuery { kind, .. } => kind.sqlstate(),
            Self::ArityMismatch { .. } => "42601",
            Self::TypeMismatch { .. } => "42804",
            Self::StringDataRightTruncation { .. } => "22001",
            Self::InvalidValue { .. } | Self::InvalidJson { .. } => "22P02",
            Self::InvalidEncoding { .. } => "22021",
            Self::NumericOverflow => "22003",
            Self::InvalidDatetimeFormat { .. } => "22007",
            Self::DatetimeFieldOverflow { .. } => "22008",
            Self::DivisionByZero => "22012",
            Self::InvalidArgumentForLogarithm => "2201E",
            Self::InvalidArgumentForPower { .. } => "2201F",
            Self::InvalidParameterValue { .. } => "22023",
            Self::InvalidRegularExpression { .. } => "2201B",
            Self::NullViolation { .. } => "23502",
            Self::DuplicateKey { .. } | Self::UniqueViolation { .. } => "23505",
            Self::CheckViolation(_) => "23514",
            Self::ForeignKeyViolation(_) => "23503",
            Self::RestrictViolation(_) => "23001",
            Self::CardinalityViolation { .. } => "21000",
            Self::InvalidSavepoint { .. } => "3B001",
            Self::NoActiveTransaction => "25P01",
            Self::ReadOnlyTransaction => "25006",
            Self::ColumnInUse { .. } | Self::DependentObjectsStillExist { .. } => "2BP01",
            Self::InvalidSchema { kind, .. } => kind.sqlstate(),
            Self::PrimaryKeyChanged { .. }
            | Self::Unsupported { .. }
            | Self::NotAnLsmTable { .. } => "0A000",
            Self::WriteConflict { .. } | Self::SchemaChanged { .. } => "40001",
            Self::DeadlockDetected => "40P01",
            Self::LockNotAvailable { .. } => "55P03",
            Self::MemoryBudgetExceeded { .. } => "53200",
            Self::TransactionTooLarge { .. } => "54000",
            Self::WriteStalled(_) => "53000",
            Self::QueryCancelled { kind, .. } => kind.sqlstate(),
            Self::PermissionDenied { .. } => "42501",
            Self::SnapshotTooOld { .. } => "72000",
            Self::Closed => "57P01",
            Self::Io(_) => "58030",
            Self::WalCorrupted(_) | Self::CheckpointCorrupted(_) | Self::StorageCorrupted(_) => {
                "XX001"
            }
            Self::RowNotFound { .. }
            | Self::AccessPathUnavailable { .. }
            | Self::CommitOutcomeUnknown
            | Self::Poisoned
            | Self::InvalidRecord { .. }
            | Self::ManifestMissing
            | Self::NotADatabase
            | Self::SnapshotInFuture { .. }
            | Self::NotCovered(_)
            | Self::DatabaseExists
            | Self::DirectoryNotEmpty { .. }
            | Self::DatabaseLocked { .. }
            | Self::UnsupportedFormat(_)
            | Self::TaskPanicked { .. }
            | Self::IndexBuildFailed { .. } => "XX000",
        }
    }

    /// Single-authority recovery/verification classification across every [`Error`] variant.
    ///
    /// Matched exhaustively inside `rizzdb-core` (no wildcard arm) so every newly added variant
    /// must be classified explicitly at compile time.
    #[must_use]
    pub const fn recovery_class(&self) -> ErrorRecoveryClass {
        match self {
            Self::QueryCancelled { .. } | Self::MemoryBudgetExceeded { .. } => {
                ErrorRecoveryClass::CancelledOrBudget
            }
            Self::SnapshotTooOld { .. } | Self::Closed | Self::Poisoned => {
                ErrorRecoveryClass::SnapshotOrClosed
            }
            Self::Io(_) => ErrorRecoveryClass::Io,
            Self::WriteConflict { .. }
            | Self::DuplicateKey { .. }
            | Self::UniqueViolation { .. }
            | Self::RowNotFound { .. }
            | Self::PrimaryKeyChanged { .. }
            | Self::UnknownTableName { .. }
            | Self::UnknownTable { .. }
            | Self::UnknownIndex { .. }
            | Self::UnknownColumnName { .. }
            | Self::InvalidQuery { .. }
            | Self::NumericOverflow
            | Self::AccessPathUnavailable { .. }
            | Self::TableExists { .. }
            | Self::TypeMismatch { .. }
            | Self::NullViolation { .. }
            | Self::ArityMismatch { .. }
            | Self::InvalidJson { .. }
            | Self::InvalidValue { .. }
            | Self::InvalidEncoding { .. }
            | Self::InvalidSchema { .. }
            | Self::DependentObjectsStillExist { .. }
            | Self::CommitOutcomeUnknown
            | Self::TransactionTooLarge { .. }
            | Self::InvalidRecord { .. }
            | Self::WalCorrupted(_)
            | Self::CheckpointCorrupted(_)
            | Self::StorageCorrupted(_)
            | Self::WriteStalled(_)
            | Self::ManifestMissing
            | Self::NotADatabase
            | Self::SnapshotInFuture { .. }
            | Self::NotCovered(_)
            | Self::DatabaseExists
            | Self::DirectoryNotEmpty { .. }
            | Self::DatabaseLocked { .. }
            | Self::Unsupported { .. }
            | Self::NotAnLsmTable { .. }
            | Self::UnsupportedFormat(_)
            | Self::ReadOnlyTransaction
            | Self::SchemaChanged { .. }
            | Self::ColumnInUse { .. }
            | Self::TaskPanicked { .. }
            | Self::PermissionDenied { .. }
            | Self::IndexBuildFailed { .. }
            | Self::CheckViolation(_)
            | Self::InvalidSavepoint { .. }
            | Self::NoActiveTransaction
            | Self::ForeignKeyViolation(_)
            | Self::RestrictViolation(_)
            | Self::CardinalityViolation { .. }
            | Self::InvalidParameterValue { .. }
            | Self::InvalidRegularExpression { .. }
            | Self::DivisionByZero
            | Self::InvalidDatetimeFormat { .. }
            | Self::DatetimeFieldOverflow { .. }
            | Self::InvalidArgumentForLogarithm
            | Self::InvalidArgumentForPower { .. }
            | Self::StringDataRightTruncation { .. }
            | Self::LockNotAvailable { .. }
            | Self::DeadlockDetected => ErrorRecoveryClass::Other,
        }
    }
}

/// A physical access path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessPath {
    /// The row store.
    Row,
    /// A secondary index (bitmap or ordered).
    Index,
    /// The table authority's columnar scan (`Txn::scan_table_columns`); what the planner uses
    /// for column-primary tables, and forceable on every table (ADR-0035: this is the one
    /// columnar path).
    TableColumns,
}

/// The kind of format an [`Error::UnsupportedFormat`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatKind {
    /// A manifest file (the format byte of its magic).
    Manifest,
    /// A WAL segment (the format byte of its header).
    WalSegment,
    /// A WAL record payload (its first byte).
    RecordPayload,
}

impl core::fmt::Display for FormatKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            FormatKind::Manifest => "manifest",
            FormatKind::WalSegment => "WAL segment",
            FormatKind::RecordPayload => "WAL record payload",
        })
    }
}

/// What a [`Error::WriteConflict`] conflicted on.
///
/// `Display`: `row RowId(5)`, or `key <hex>` for the encoded key (the error carries no table
/// definition; [`Key::display`] with the table's definition renders the values).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictTarget {
    /// A row this transaction updated or deleted has a newer committed version.
    Row(RowId),
    /// A row holding a key this transaction inserted has a newer committed version (the
    /// encoded key; [`Key::display`] with the table's definition renders it, docs/internals/storage-and-wal.md).
    Key(Key),
    /// A row holding a tuple of a unique index that this transaction takes has a newer
    /// committed version (the tuple's encoded prefix; ADR-0029 decision 4, `ADR-0126`).
    IndexKey {
        /// The unique index.
        index: crate::IndexId,
        /// The tuple's encoding ([`Key::encode_index_prefix`]), boxed to keep
        /// `size_of::<ConflictTarget>() <= 24`.
        key: Box<Key>,
    },
}

impl core::fmt::Display for ConflictTarget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ConflictTarget::Row(id) => write!(f, "row {id:?}"),
            ConflictTarget::Key(key) => {
                f.write_str("key ")?;
                key.as_bytes().iter().try_for_each(|b| write!(f, "{b:02x}"))
            }
            ConflictTarget::IndexKey { index, key } => {
                write!(f, "index {index} tuple ")?;
                key.as_bytes().iter().try_for_each(|b| write!(f, "{b:02x}"))
            }
        }
    }
}

/// Failure decoding an on-disk row, block, or column chunk.
///
/// Separates format corruption ([`DecodeError::Corrupt`], which the caller wraps with file name
/// and byte offset into [`Error::StorageCorrupted`]) from operational [`Error`]s returned by
/// out-of-row blob reads (such as [`Error::MemoryBudgetExceeded`] or [`Error::Io`]), so
/// operational failures are never misclassified as storage corruption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// On-disk bytes violated a format invariant.
    Corrupt(String),
    /// An operational error occurred while resolving an out-of-row blob.
    Error(Error),
}

impl DecodeError {
    /// Converts this decode error into an [`Error`], mapping [`DecodeError::Corrupt`] through
    /// `corrupt` and returning [`DecodeError::Error`] verbatim.
    pub fn into_error(self, corrupt: impl FnOnce(String) -> Error) -> Error {
        match self {
            Self::Corrupt(reason) => corrupt(reason),
            Self::Error(err) => err,
        }
    }

    /// Attaches context to a [`DecodeError::Corrupt`] reason while leaving
    /// [`DecodeError::Error`] untouched.
    pub fn map_corrupt(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Corrupt(reason) => Self::Corrupt(f(reason)),
            Self::Error(err) => Self::Error(err),
        }
    }
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Corrupt(reason) => f.write_str(reason),
            Self::Error(err) => core::fmt::Display::fmt(err, f),
        }
    }
}

impl core::error::Error for DecodeError {}

impl From<String> for DecodeError {
    fn from(reason: String) -> Self {
        Self::Corrupt(reason)
    }
}

impl From<Error> for DecodeError {
    fn from(err: Error) -> Self {
        Self::Error(err)
    }
}

impl From<crate::ColumnTypeMismatch> for DecodeError {
    fn from(err: crate::ColumnTypeMismatch) -> Self {
        Self::Corrupt(err.to_string())
    }
}

/// Result alias using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

// ADR-0126: keep `Error`, `ConflictTarget`, `DecodeError`, and hot `Result<T, Error>` returns
// compact on the stack. Box multi-field cold-path payloads rather than growing the enum.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<ConflictTarget>() <= 24);
    assert!(core::mem::size_of::<Error>() <= 32);
    assert!(core::mem::size_of::<Result<()>>() <= 32);
    assert!(core::mem::size_of::<Result<crate::Value>>() <= 32);
    assert!(core::mem::size_of::<DecodeError>() <= 32);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_and_sizes() {
        assert_eq!(
            Error::InvalidArgumentForLogarithm.to_string(),
            "invalid argument for logarithm: cannot take logarithm of zero or a negative number"
        );
        assert_eq!(
            Error::InvalidArgumentForPower {
                kind: PowerErrorKind::NegativeSqrt
            }
            .to_string(),
            "invalid argument for power function: cannot take square root of a negative number"
        );
        assert_eq!(
            Error::StringDataRightTruncation {
                kind: CharTypeKind::Varchar,
                max_len: 10,
            }
            .to_string(),
            "value too long for type character varying(10)"
        );
        assert_eq!(
            Error::StringDataRightTruncation {
                kind: CharTypeKind::Char,
                max_len: 4,
            }
            .to_string(),
            "value too long for type character(4)"
        );
        assert_eq!(
            Error::cancelled(CancelKind::StatementTimeout).to_string(),
            "query cancelled: canceling statement due to statement timeout"
        );
        assert_eq!(
            Error::query_cancelled(CancelKind::UserRequest, "portal closed").to_string(),
            "query cancelled: portal closed"
        );
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(core::mem::size_of::<ConflictTarget>(), 24);
            assert_eq!(core::mem::size_of::<Error>(), 32);
            assert_eq!(core::mem::size_of::<Result<()>>(), 32);
            assert_eq!(core::mem::size_of::<Result<crate::Value>>(), 32);
            assert_eq!(core::mem::size_of::<DecodeError>(), 32);
        }
    }
}
