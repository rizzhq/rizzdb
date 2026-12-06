//! Error type shared by all RizzDB crates.

use crate::ids::{ColumnId, IndexId, RowId, SnapshotInterval, TableId, Timestamp};
use crate::key::Key;

/// Errors returned by RizzDB operations.
///
/// Later phases add variants; the enum is `#[non_exhaustive]` so that stays additive.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Commit-time conflict under first-committer-wins (ADR-0005).
    #[error("write conflict in table {table} on {target}")]
    WriteConflict {
        /// Table of the conflict.
        table: TableId,
        /// The conflicting row or key.
        target: ConflictTarget,
    },
    /// An insert's primary key is visible in the transaction's overlaid view (ADR-0005).
    #[error("duplicate key in table {table}")]
    DuplicateKey {
        /// Table of the insert.
        table: TableId,
    },
    /// Phase 23 (ADR-0029 decision 4): a write's non-NULL tuple of a unique ordered index is
    /// held by another visible row in the transaction's overlaid view.
    #[error("duplicate tuple of unique index {index} in table {table}")]
    UniqueViolation {
        /// Table of the write.
        table: TableId,
        /// The unique index.
        index: crate::IndexId,
    },
    /// The row is not visible to the transaction.
    #[error("row {row:?} not found in table {table}")]
    RowNotFound {
        /// Table of the row.
        table: TableId,
        /// The row.
        row: RowId,
    },
    /// An update tried to change the primary key; use delete plus insert (ADR-0005).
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
    /// The index does not exist in the snapshot's catalog.
    #[error("unknown index {index}")]
    UnknownIndex {
        /// Requested index.
        index: IndexId,
    },
    /// No column with this name in the queried table or output.
    #[error("unknown column {name:?}")]
    UnknownColumnName {
        /// Requested name.
        name: String,
    },
    /// The query is ill-typed or ill-formed (ADR-0010).
    #[error("invalid query: {message}")]
    InvalidQuery {
        /// What is wrong.
        message: String,
    },
    /// An `Int64` aggregate left the `i64` range (ADR-0010).
    #[error("numeric overflow")]
    NumericOverflow,
    /// A forced access path cannot answer the query (no applicable index).
    #[error("access path {path:?} is not applicable")]
    AccessPathUnavailable {
        /// The forced path.
        path: crate::error::AccessPath,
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
    /// A value constructor or parser got an invalid value (a decimal above 18 digits, a date
    /// that does not exist, text that is not a value of the type; ADR-0026).
    #[error("invalid value: {message}")]
    InvalidValue {
        /// What is wrong.
        message: String,
    },
    /// A table definition is invalid.
    #[error("invalid schema: {message}")]
    InvalidSchema {
        /// What is wrong.
        message: String,
    },
    /// The WAL write or fsync failed; the commit may or may not be durable (ADR-0003).
    #[error("commit outcome unknown")]
    CommitOutcomeUnknown,
    /// A previous `CommitOutcomeUnknown` poisoned the database; restart required.
    #[error("database poisoned by an earlier I/O failure; restart required")]
    Poisoned,
    /// The encoded record exceeds the 16 MiB limit (ADR-0002).
    #[error("transaction too large: {size} bytes")]
    TransactionTooLarge {
        /// Encoded size in bytes.
        size: usize,
    },
    /// A record passed to the durable layer violates the state rules.
    #[error("invalid record: {reason}")]
    InvalidRecord {
        /// Which rule failed.
        reason: String,
    },
    /// A file system operation failed.
    #[error("I/O error in {op} on {file:?}: {message}")]
    Io {
        /// Operation name.
        op: &'static str,
        /// File name (empty for directory operations).
        file: String,
        /// Underlying error.
        message: String,
    },
    /// The WAL is corrupt beyond a torn tail.
    #[error("WAL corrupted in {file} at offset {offset}: {reason}")]
    WalCorrupted {
        /// Segment file.
        file: String,
        /// Byte offset of the problem.
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// A checkpoint file is corrupt.
    #[error("checkpoint {file} corrupted: {reason}")]
    CheckpointCorrupted {
        /// Checkpoint file.
        file: String,
        /// What is wrong.
        reason: String,
    },
    /// A block or meta region of an LSM run failed its CRC or decode, or a key-tree entry has
    /// no row (Phase 13b spec, "Fallible reads and errors"). Permanent: the same read fails
    /// again. It never poisons the engine.
    #[error("storage corrupted in {file} at offset {offset}: {reason}")]
    StorageCorrupted {
        /// The run file (or the table, for a missing row).
        file: String,
        /// Byte offset of the block or region (0 when the whole file is affected).
        offset: u64,
        /// What is wrong.
        reason: String,
    },
    /// A commit waited `stall_timeout` for a write stall of an LSM table to clear (too many
    /// frozen memtables or L0 runs, or the write buffer full; Phase 13b spec, "Storage tasks,
    /// stalls and the flushing rule"). Raised by `Txn::commit` before the commit section:
    /// nothing was written and nothing is poisoned; `commit` consumed the transaction, so a
    /// retry runs the work again in a new transaction (as after `WriteConflict`).
    #[error(
        "write stalled on table {table}: {reason}{}",
        cause.as_ref().map(|c| format!("; cause: {c}")).unwrap_or_default()
    )]
    WriteStalled {
        /// The table whose stall did not clear.
        table: TableId,
        /// Which stall rule held.
        reason: String,
        /// Phase 30b (ADR-0042 decision 4): the error of the background task that failed to
        /// clear the stall (the stalled table's storage task, else the checkpoint task, else
        /// the committer's last failed help step); `None` when the stall is plain load.
        cause: Option<Box<Error>>,
    },
    /// WAL segments with valid frames exist, but no valid manifest.
    #[error("no valid manifest, but the WAL holds records")]
    ManifestMissing,
    /// The directory holds no database.
    #[error("not a database")]
    NotADatabase,
    /// A historical read below the GC horizon (ADR-0006).
    #[error("snapshot {requested} is older than the GC horizon {horizon}")]
    SnapshotTooOld {
        /// Requested read timestamp.
        requested: Timestamp,
        /// Current horizon.
        horizon: Timestamp,
    },
    /// A historical read above the last published commit.
    #[error("snapshot {requested} is newer than the last commit {visible}")]
    SnapshotInFuture {
        /// Requested read timestamp.
        requested: Timestamp,
        /// Last published commit.
        visible: Timestamp,
    },
    /// A representation cannot answer a read at this snapshot (README invariant 5).
    #[error("table {table} not covered at {requested} (coverage {coverage:?})")]
    NotCovered {
        /// Table.
        table: TableId,
        /// Requested read timestamp.
        requested: Timestamp,
        /// What the representation covers, if it holds the table at all.
        coverage: Option<SnapshotInterval>,
    },
    /// The directory already holds a database.
    #[error("database already exists")]
    DatabaseExists,
    /// `create` found a file that no interrupted `create` writes, or an entry that is no
    /// regular file (Phase 30a item 2, ADR-0038 amendment): the directory is not a database
    /// and not empty. Nothing was removed.
    #[error("directory not empty: {name} is not a file of an interrupted create")]
    DirectoryNotEmpty {
        /// The first such name, in listing order (files first).
        name: String,
    },
    /// Another engine holds the directory's lock (Phase 26, ADR-0038): in this process or in
    /// another one. Nothing in the directory was touched.
    #[error("database locked: {message}")]
    DatabaseLocked {
        /// Which directory, and by what the lock is held if known.
        message: String,
    },
    /// The engine was closed (Phase 26, ADR-0039 decision 3): its `Engine` handle dropped.
    /// A session's `begin*`, every commit and every storage step after the close return it;
    /// nothing was written.
    #[error("the engine is closed")]
    Closed,
    /// The operation is not supported by the table's authority (Phase 8: updates and deletes
    /// on the append-only columnar test authority). Raised at operation time; nothing reaches
    /// the commit.
    #[error("unsupported: {message}")]
    Unsupported {
        /// What is not supported.
        message: String,
    },
    /// Phase 33: a query operator (such as a hash join build side) exceeded its memory budget.
    #[error("memory budget exceeded: {used} bytes > {budget} bytes")]
    MemoryBudgetExceeded {
        /// Bytes required so far.
        used: usize,
        /// Configured budget in bytes.
        budget: usize,
    },
    /// Phase 29a: a file of a format this binary does not read, older or newer (ADR-0018 and
    /// 0036 as amended: one check per kind, on the format byte; an older format is never a
    /// fallback and never a leftover). The file itself was not modified. (For
    /// [`FormatKind::RecordPayload`], recovery may already have extended the manifest's lease.)
    #[error("{file}: {kind} format {found}, this binary reads format {expected} only")]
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
    #[error("write in a read-only transaction")]
    ReadOnlyTransaction,
    /// Phase 16 (ADR-0020): the commit of a writer whose snapshot predates an `ADD COLUMN` or
    /// `DROP COLUMN` of a table it wrote; the application retries. Phase 30a item 6: also
    /// `rizzdb_query::run` of a retained plan, in a read or a write, made under another
    /// definition of its table than the one at the reader's snapshot (a column added, dropped
    /// or renamed since); the application plans again.
    #[error("table {table} changed shape since the snapshot or the plan")]
    SchemaChanged {
        /// The table.
        table: TableId,
    },
    /// Phase 16: `DROP COLUMN` of a column an index references (Phase 25b: projections are
    /// retired, ADR-0035).
    #[error("column {column} of table {table} is used by an index")]
    ColumnInUse {
        /// The table.
        table: TableId,
        /// The column.
        column: ColumnId,
    },
    /// Phase 30b (review D2): a step of a background task panicked, which ended the task;
    /// recorded as the task's background error, which no later step clears.
    #[error("a background task panicked: {message}")]
    TaskPanicked {
        /// The panic's message.
        message: String,
    },
}

/// A physical access path (Phase 6 spec, "Execution").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AccessPath {
    /// The row store.
    Row,
    /// A secondary index (bitmap or ordered).
    Index,
    /// Phase 15: the table authority's columnar scan (`Txn::scan_table_columns`); what the
    /// planner uses for column-primary tables, and forceable on every table. Phase 25b (ADR
    /// 0035): the projection path `Column` is deleted; this is the one columnar path.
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

impl std::fmt::Display for FormatKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
    /// Phase 23 (ADR-0029 decision 4): a row holding a tuple of a unique index that this
    /// transaction takes has a newer committed version (the tuple's encoded prefix).
    IndexKey {
        /// The unique index.
        index: crate::IndexId,
        /// The tuple's encoding ([`Key::encode_index_prefix`]).
        key: Key,
    },
}

impl std::fmt::Display for ConflictTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

/// Result alias using [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
