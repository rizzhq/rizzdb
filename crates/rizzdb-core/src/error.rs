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
    /// The query is ill-typed or ill-formed (ADR-0010, ADR-0125).
    InvalidQuery {
        /// Typed classification for SQLSTATE dispatch and programmatic handling.
        kind: QueryErrorKind,
        /// What is wrong.
        message: String,
    },
    /// An `Int64` aggregate left the `i64` range (ADR-0010).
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
    /// that does not exist, text that is not a value of the type; ADR-0026).
    InvalidValue {
        /// What is wrong.
        message: String,
    },
    /// Invalid character encoding or embedded NUL byte in UTF-8 text/wire input (SQLSTATE `22021`,
    /// `ADR-0100`).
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
    /// A DDL `DROP` or `ALTER` is blocked by dependent catalog objects (`2BP01`, ADR-0099).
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
    /// A file system operation failed.
    Io {
        /// Operation name.
        op: &'static str,
        /// File name (empty for directory operations).
        file: String,
        /// Underlying error.
        message: String,
    },
    /// The WAL is corrupt beyond a torn tail.
    WalCorrupted {
        /// Segment file.
        file: String,
        /// Byte offset of the problem.
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// A checkpoint file is corrupt.
    CheckpointCorrupted {
        /// Checkpoint file.
        file: String,
        /// What is wrong.
        reason: String,
    },
    /// A block or meta region of an LSM run failed its CRC or decode, or a key-tree entry has
    /// no row. Permanent: the same read fails again. It never poisons the engine.
    StorageCorrupted {
        /// The run file (or the table, for a missing row).
        file: String,
        /// Byte offset of the block or region (0 when the whole file is affected).
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// A commit waited `stall_timeout` for a write stall of an LSM table to clear (too many
    /// frozen memtables or L0 runs, or the write buffer full). Raised by `Txn::commit` before the
    /// commit section: nothing was written and nothing is poisoned; `commit` consumed the
    /// transaction, so a retry runs the work again in a new transaction (as after `WriteConflict`).
    WriteStalled {
        /// The table whose stall did not clear.
        table: TableId,
        /// Which stall rule held.
        reason: String,
        /// The error of the background task that failed to clear the stall (the stalled table's
        /// storage task, else the checkpoint task, else the committer's last failed help step;
        /// ADR-0042 decision 4); `None` when the stall is plain load.
        cause: Option<Box<Error>>,
    },
    /// WAL segments with valid frames exist, but no valid manifest.
    ManifestMissing,
    /// The directory holds no database.
    NotADatabase,
    /// A historical read below the GC horizon (ADR-0006).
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
    /// A representation cannot answer a read at this snapshot (README invariant 5).
    NotCovered {
        /// Table.
        table: TableId,
        /// Requested read timestamp.
        requested: Timestamp,
        /// What the representation covers, if it holds the table at all.
        coverage: Option<SnapshotInterval>,
    },
    /// The directory already holds a database.
    DatabaseExists,
    /// `create` found a file that no interrupted `create` writes, or an entry that is no
    /// regular file (ADR-0038 amendment): the directory is not a database and not empty. Nothing
    /// was removed.
    DirectoryNotEmpty {
        /// The first such name, in listing order (files first).
        name: String,
    },
    /// Another engine holds the directory's lock (ADR-0038): in this process or in another one.
    /// Nothing in the directory was touched.
    DatabaseLocked {
        /// Which directory, and by what the lock is held if known.
        message: String,
    },
    /// The engine was closed (ADR-0039 decision 3): its `Engine` handle dropped. A session's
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
    /// A file of a format this binary does not read, older or newer (ADR-0018 and ADR-0036 as
    /// amended: one check per kind, on the format byte; an older format is never a fallback and
    /// never a leftover). The file itself was not modified. (For [`FormatKind::RecordPayload`],
    /// recovery may already have extended the manifest's lease.)
    UnsupportedFormat {
        /// The file.
        file: String,
        /// What kind of format.
        kind: FormatKind,
        /// The format byte found.
        found: u32,
        /// The format this binary reads.
        expected: u32,
    },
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
    /// (`ADR-0125`).
    QueryCancelled {
        /// Typed cancellation reason for SQLSTATE dispatch and observability.
        kind: CancelKind,
        /// Why the query was cancelled.
        reason: String,
    },
    /// The caller is not permitted to execute a gated administrative or maintenance statement
    /// over this interface (ADR-0054).
    PermissionDenied {
        /// Why permission was denied.
        message: String,
    },
    /// An online ordered-index build failed permanently (`CatalogChange::IndexFailed`; ADR-0030).
    IndexBuildFailed {
        /// The index whose build failed.
        index: IndexId,
        /// Why the build failed.
        reason: String,
    },
    /// A row write violated a table or column `CHECK` constraint (`ADR-0056`; SQLSTATE `23514`).
    CheckViolation {
        /// Table name.
        table: String,
        /// Constraint name or expression text.
        constraint: String,
    },
    /// A `RELEASE` or `ROLLBACK TO` referenced a savepoint name that does not exist (`ADR-0056`;
    /// SQLSTATE `3B001`).
    InvalidSavepoint {
        /// Savepoint name.
        name: String,
    },
    /// A savepoint or transaction-control command requires an active transaction (`ADR-0056`;
    /// SQLSTATE `25P01`).
    NoActiveTransaction,
    /// A row write or DDL operation violated a `FOREIGN KEY` constraint (`ADR-0056`; SQLSTATE `23503`).
    ForeignKeyViolation {
        /// Table name.
        table: String,
        /// Constraint name.
        constraint: String,
    },
    /// A parent `DELETE` or `UPDATE` violated a `FOREIGN KEY ... RESTRICT` constraint
    /// (PostgreSQL 19 SQL-standard SQLSTATE `23001`).
    RestrictViolation {
        /// Referencing table name.
        table: String,
        /// Constraint name.
        constraint: String,
    },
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
    /// Non-positive argument to a logarithm function (SQLSTATE `2201E`).
    InvalidArgumentForLogarithm {
        /// What argument was invalid.
        message: String,
    },
    /// Invalid argument to `SQRT` or `POWER` (SQLSTATE `2201F`).
    InvalidArgumentForPower {
        /// What argument was invalid.
        message: String,
    },
    /// String value exceeds a `VARCHAR(n)` or `CHAR(n)` character length bound (SQLSTATE `22001`).
    StringDataRightTruncation {
        /// Human-readable description of the violated length bound.
        message: String,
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

    /// Constructs a classified [`Error::QueryCancelled`] with an explicit [`CancelKind`].
    pub fn query_cancelled(kind: CancelKind, reason: impl Into<String>) -> Self {
        Self::QueryCancelled {
            kind,
            reason: reason.into(),
        }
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
            Self::Io { op, file, message } => write!(f, "I/O error in {op} on {file:?}: {message}"),
            Self::WalCorrupted {
                file,
                offset,
                reason,
            } => write!(f, "WAL corrupted in {file} at offset {offset}: {reason}"),
            Self::CheckpointCorrupted { file, reason } => {
                write!(f, "checkpoint {file} corrupted: {reason}")
            }
            Self::StorageCorrupted {
                file,
                offset,
                reason,
            } => write!(
                f,
                "storage corrupted in {file} at offset {offset}: {reason}"
            ),
            Self::WriteStalled {
                table,
                reason,
                cause,
            } => {
                write!(f, "write stalled on table {table}: {reason}")?;
                if let Some(c) = cause {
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
            Self::NotCovered {
                table,
                requested,
                coverage,
            } => write!(
                f,
                "table {table} not covered at {requested} (coverage {coverage:?})"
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
            Self::UnsupportedFormat {
                file,
                kind,
                found,
                expected,
            } => write!(
                f,
                "{file}: {kind} format {found}, this binary reads format {expected} only"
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
            Self::QueryCancelled { reason, .. } => write!(f, "query cancelled: {reason}"),
            Self::PermissionDenied { message } => write!(f, "permission denied: {message}"),
            Self::IndexBuildFailed { index, reason } => {
                write!(f, "ordered index {index} build failed: {reason}")
            }
            Self::CheckViolation { table, constraint } => {
                write!(
                    f,
                    "new row for relation \"{table}\" violates check constraint \"{constraint}\""
                )
            }
            Self::InvalidSavepoint { name } => {
                write!(f, "savepoint \"{name}\" does not exist")
            }
            Self::NoActiveTransaction => f.write_str("no active transaction"),
            Self::ForeignKeyViolation { table, constraint } => {
                write!(
                    f,
                    "update or delete on or insert into \"{table}\" violates foreign key constraint \"{constraint}\""
                )
            }
            Self::RestrictViolation { table, constraint } => {
                write!(
                    f,
                    "update or delete on table referenced by \"{table}\" violates RESTRICT setting of foreign key constraint \"{constraint}\""
                )
            }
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
            Self::InvalidArgumentForLogarithm { message } => {
                write!(f, "invalid argument for logarithm: {message}")
            }
            Self::InvalidArgumentForPower { message } => {
                write!(f, "invalid argument for power function: {message}")
            }
            Self::StringDataRightTruncation { message } => f.write_str(message),
            Self::LockNotAvailable { table } => {
                write!(f, "could not obtain lock on row in table {table}")
            }
            Self::DeadlockDetected => f.write_str("deadlock detected"),
        }
    }
}

impl core::error::Error for Error {}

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
    /// Datatype mismatch in an expression, cast, predicate, or clause (SQLSTATE `42804`).
    DatatypeMismatch,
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
        }
    }
}

/// Structured classification for [`Error::InvalidSchema`] (`ADR-0125`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SchemaErrorKind {
    /// Generic invalid table or index definition (SQLSTATE `42P16`).
    #[default]
    InvalidDefinition,
    /// Duplicate column name in a table definition or `ALTER TABLE` (SQLSTATE `42701`).
    DuplicateColumn,
}

impl SchemaErrorKind {
    /// PostgreSQL SQLSTATE corresponding to this schema error kind.
    #[must_use]
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::InvalidDefinition => "42P16",
            Self::DuplicateColumn => "42701",
        }
    }
}

/// Typed cancellation reason carried by [`Error::QueryCancelled`] (`ADR-0125`).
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
    /// encoded key; [`Key::display`] with the table's definition renders it, ADR-0025).
    Key(Key),
    /// A row holding a tuple of a unique index that this transaction takes has a newer
    /// committed version (the tuple's encoded prefix; ADR-0029 decision 4).
    IndexKey {
        /// The unique index.
        index: crate::IndexId,
        /// The tuple's encoding ([`Key::encode_index_prefix`]).
        key: Key,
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
