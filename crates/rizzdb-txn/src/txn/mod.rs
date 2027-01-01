//! Transactions: net-effect write sets, overlaid reads, writes and commit.

pub(crate) mod commit;
mod commit_chunked;
mod commit_validator;
mod ddl;
mod overlay;
mod read;
pub(crate) mod spill;
mod write;
pub(crate) use overlay::TableWriteIter;
mod blobs;
mod budget_spill;
mod catalog_access;
mod locks;
#[cfg(all(test, loom))]
mod loom_tests;
mod savepoint;
#[cfg(all(test, not(loom)))]
mod tests;

pub(crate) use catalog_access::Conformer;
pub use catalog_access::SequenceAccessor;
use rizzdb_core::FxMap;
pub use savepoint::TxnSavepoint;
use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    CatalogVersion, ColumnId, Error, Key, Result, Row, RowId, Snapshot, TableId, Timestamp, TxnId,
    Value,
};

use crate::EngineInner;
use crate::catalog::CatalogSnapshot;
use crate::pipeline::Durability;
use crate::registry::{PinKind, SnapshotPin};
use crate::table::ApplySink;

use rizzdb_sync::sync::Ordering;

/// Net effect of a transaction's writes to one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteOp {
    Insert(Row),
    /// The new row and the encoded length of the committed version it supersedes (the one
    /// the transaction read at `read_ts`; passed to `Applied::prev`).
    Update(Row, u32),
    /// Carries the encoded key of the deleted row if the table has a primary key, read when the
    /// transaction saw it (ADR-0017, docs/internals/storage-and-wal.md), and the encoded length of the committed version
    /// it supersedes.
    Delete(Option<Key>, u32),
    /// A partial-column update of a committed row (docs/internals/storage-and-wal.md). The after-image, the
    /// changed slots (ascending, no key column), the superseded version's encoded length and
    /// its commit timestamp (the record's `base_ts`).
    Patch(Row, Vec<ColumnId>, u32, Timestamp),
    /// Tombstone masking an earlier spilled `Insert` that was deleted later in the same
    /// transaction (`ADR-0081`); omitted on commit.
    Cancelled,
}

impl WriteOp {
    /// The encoded length of the committed version this write supersedes (`None`: an insert).
    fn prev_len(&self) -> Option<u32> {
        match self {
            WriteOp::Insert(_) | WriteOp::Cancelled => None,
            WriteOp::Update(_, len) | WriteOp::Delete(_, len) | WriteOp::Patch(_, _, len, _) => {
                Some(*len)
            }
        }
    }

    /// Whether the write rewrites a committed row (conflicts by row, ADR-0005).
    fn rewrites(&self) -> bool {
        !matches!(self, WriteOp::Insert(_) | WriteOp::Cancelled)
    }

    /// Borrowed view for `rizzdb-seg` derived-index preparation.
    pub(crate) fn as_seg_op(&self) -> rizzdb_seg::SegWriteOp<'_> {
        match self {
            WriteOp::Insert(row) => rizzdb_seg::SegWriteOp::Insert(row),
            WriteOp::Update(row, _) => rizzdb_seg::SegWriteOp::Update(row),
            WriteOp::Patch(row, changed, ..) => rizzdb_seg::SegWriteOp::Patch(row, changed),
            WriteOp::Delete(..) => rizzdb_seg::SegWriteOp::Delete,
            WriteOp::Cancelled => rizzdb_seg::SegWriteOp::Cancelled,
        }
    }
}

/// What [`Txn::overlaid_with_prev`] reads: the row as the transaction sees it, the encoded
/// length of the committed version a write would supersede (`None` for an own insert), and that
/// version's commit timestamp (`None` after an own insert or update).
type Overlaid = (Row, Option<u32>, Option<Timestamp>);

/// The encoded length of a committed row (`row_len`; rows are bounded by the record size).
fn encoded_len(row: &Row) -> u32 {
    u32::try_from(rizzdb_log::codec::row_len(row)).expect("a row fits a WAL record")
}

/// The kind of a transaction, fixed at begin (ADR-0017).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnKind {
    /// `begin()`: reads and writes; holds the conflict horizon; limited in age.
    ReadWrite,
    /// `begin_read_only()` and `read_at(ts)`: rejects writes with
    /// `Error::ReadOnlyTransaction`; holds only the version horizon.
    ReadOnly,
}

/// A catalog object resolved schema-first across `search_path` (tables, views, and sequences share
/// a single namespace per schema).
#[derive(Clone, Debug)]
pub enum ResolvedCatalogObject {
    /// A base table.
    Table {
        /// The resolved table identifier.
        id: TableId,
        /// The schema name containing the table.
        schema: String,
    },
    /// A persisted SQL view.
    View {
        /// The resolved view definition.
        def: Arc<rizzdb_core::ViewDef>,
        /// The schema name containing the view.
        schema: String,
    },
    /// A persisted SQL sequence.
    Sequence {
        /// The canonical structured sequence name.
        name: rizzdb_core::ObjectName,
        /// The schema name containing the sequence.
        schema: String,
    },
}

/// How a transaction reaches the engine (docs/internals/mvcc-and-transactions.md): borrowed
/// (`Engine::begin`, a `Txn<'e>` of the engine's borrow) or shared (`Session`, an
/// [`OwnedTxn`] that keeps the engine's state alive). Covariant in `'e`; dereferences to the
/// engine's state, one predictable branch per access.
pub(crate) enum EngineRef<'e> {
    /// `Engine::begin`, `begin_read_only`, `read_at`.
    Borrowed(&'e EngineInner),
    /// `Session::begin`, `begin_read_only`.
    Shared(Arc<EngineInner>),
}

impl std::ops::Deref for EngineRef<'_> {
    type Target = EngineInner;
    fn deref(&self) -> &EngineInner {
        match self {
            EngineRef::Borrowed(e) => e,
            EngineRef::Shared(e) => e,
        }
    }
}

impl std::fmt::Debug for EngineRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

/// Hard ceiling on uncommitted undo-log payload bytes across nested savepoints so repeated
/// overwrites of large rows under deeply nested savepoints cannot exhaust memory.
pub(crate) const MAX_UNDO_BYTES: usize = 4 * rizzdb_log::wal::MAX_RECORD;

/// Single reversible mutation against a [`Txn`]'s uncommitted write state.
#[derive(Debug)]
pub(crate) enum UndoEntry {
    /// Restores `writes[(table, id)]` to `prev` (`None`: remove).
    Write {
        table: TableId,
        id: RowId,
        prev: Option<WriteOp>,
    },
    /// Restores `own_keys[table][key]` to `prev` (`None`: remove).
    OwnKey {
        table: TableId,
        key: Key,
        prev: Option<(u32, RowId)>,
    },
    /// Removes a newly inserted key-existence dependency from `key_refs`.
    KeyRefAdded((TableId, rizzdb_core::IndexId, Key)),
    /// Rolls back one staged transactional DDL mutation (`ADR-0060`).
    Ddl(ddl::DdlUndoMark),
}

#[derive(Clone, Copy, Debug)]
struct SavepointMark {
    generation: u64,
    undo_len: usize,
    undo_bytes: usize,
    index_undo_len: usize,
    writes_bytes: usize,
    total_write_bytes: u64,
    spilled_write_runs: usize,
    spilled_key_runs: usize,
    pinned_to_spill: bool,
    blobs: Option<crate::blobs::StagedBlobsMark>,
}

/// All per-transaction mutable state that must be discarded as a unit on
/// [`Txn::rollback_to_fresh_snapshot`] (`ADR-0082`). Keeping every mutable field inside this
/// sub-struct guarantees that a fresh-snapshot retry can never leave stale per-field state behind.
#[derive(Debug)]
pub(crate) struct TxnMutableState {
    /// Unified in-memory + disk-spilled write overlay (`docs/internals/mvcc-and-transactions.md`, `ADR-0081`).
    pub(crate) overlay: overlay::WriteOverlay,
    /// Conservative lower bound on the encoded WAL commit-record payload size of buffered writes
    /// currently resident in memory (initialized to the 31-byte commit record header).
    pub(crate) writes_bytes: usize,
    /// Cumulative estimated WAL payload bytes across both in-memory and spilled runs,
    /// used to enforce `EngineConfig::max_transaction_bytes` (`ADR-0081`).
    pub(crate) total_write_bytes: u64,
    /// Committed row pre-images already read during `Txn::delete` on tables with bitmap or JSON
    /// bitmap indexes, avoiding a redundant `multi_get` in `Txn::prepare_derived_indexes`.
    /// Cleared on spill and on `rollback_to_fresh_snapshot`.
    pub(crate) delete_preimages: BTreeMap<(TableId, RowId), Row>,
    /// Approximate heap bytes currently held in `delete_preimages` (`Row::heap_bytes() + 64` per entry).
    pub(crate) delete_preimages_bytes: usize,
    /// Primary keys of the write set's rows (its `Insert`, `Update` and
    /// `Patch` writes; a row's key never changes) per table, each with its number of rows and
    /// lowest `RowId`. Changed with `overlay`, by `insert`, `update`, `update_columns` and
    /// `delete` only.
    pub(crate) own_keys: FxMap<TableId, FxMap<Key, (u32, RowId)>>,
    /// Ordered-index bookkeeping of the write set (`crate::ordered`).
    pub(crate) indexes: rizzdb_index::ordered::TxnIndexes,
    /// Cross-table key-existence assertions recorded by `assert_pk_exists` /
    /// `assert_unique_index_exists`, validated and recorded symmetrically at commit (ADR-0017).
    pub(crate) key_refs: std::collections::BTreeSet<(TableId, rizzdb_core::IndexId, Key)>,
    /// Exact tracked heap bytes of `key_refs` (`64 + key.as_bytes().len()` per entry).
    pub(crate) key_refs_bytes: usize,
    /// Per-`(TableId, IndexId)` count of entries in `key_refs` for `O(1)` overflow promotion.
    pub(crate) key_ref_counts: FxMap<(TableId, rizzdb_core::IndexId), usize>,
    /// Parent `(TableId, IndexId)` pairs promoted from exact `key_refs` to conservative
    /// index-level tracking once they exceed `MAX_TXN_KEY_REFS_PER_INDEX` (`ADR-0081`).
    pub(crate) key_ref_overflow: std::collections::BTreeSet<(TableId, rizzdb_core::IndexId)>,
    /// Transaction-private staged DDL overlay (`None` for DML-only transactions; `ADR-0060`).
    pub(crate) staged_ddl: Option<Box<ddl::StagedCatalog>>,
    /// Nested savepoint stack; empty whenever no savepoint is active.
    savepoints: Vec<SavepointMark>,
    /// Monotonic savepoint handle generator for stale-handle validation.
    next_savepoint_gen: u64,
    /// Incremental undo log populated only while `!savepoints.is_empty()`.
    pub(crate) undo: Vec<UndoEntry>,
    /// Approximate heap bytes held by `WriteOp` pre-images and `KeyRefAdded` entries in `undo`.
    undo_bytes: usize,
    /// Row and table locks held by this transaction (`None` until first lock; ADR-0082).
    /// Wrapped in an uncontended mutex so `SELECT ... FOR UPDATE/SHARE` can lock rows through
    /// `&Txn` (`&dyn Storage`) while keeping `OwnedTxn: Send + 'static`.
    pub(crate) row_locks: rizzdb_sync::locks::RankedEngineMutex<
        Option<Box<crate::lock_table::TxnLocks>>,
        { rizzdb_sync::locks::rank::LEAF },
    >,
    /// Unified memory reservation tracking in-memory write-set bytes (`MemoryClass::TxnSpill`).
    pub(crate) write_mem_guard: rizzdb_core::MemoryGuard,
    /// Active `TxnSpill` consumer registration (`None` while read-only or quiescent; lazily
    /// acquired on first write and dropped on commit/rollback/drop, `ADR-0113`).
    pub(crate) spill_consumer: Option<rizzdb_core::ConsumerGuard>,
    /// Transaction-private staging area for out-of-row `.blb` files (`ADR-0089`).
    pub(crate) staged_blobs: Option<crate::blobs::StagedBlobs>,
    /// Whether any prior statement in this transaction has observed or depended on its snapshot
    /// (`ADR-0082`: once set, fresh-snapshot retry is forbidden; reset as a unit on retry).
    snapshot_used: rizzdb_sync::sync::AtomicBool,
}

impl TxnMutableState {
    fn new(memory: Arc<rizzdb_core::MemoryManager>) -> Self {
        Self {
            overlay: overlay::WriteOverlay::new(),
            writes_bytes: 31,
            total_write_bytes: 31,
            delete_preimages: BTreeMap::new(),
            delete_preimages_bytes: 0,
            own_keys: FxMap::new(),
            indexes: rizzdb_index::ordered::TxnIndexes::default(),
            key_refs: std::collections::BTreeSet::new(),
            key_refs_bytes: 0,
            key_ref_counts: FxMap::new(),
            key_ref_overflow: std::collections::BTreeSet::new(),
            staged_ddl: None,
            savepoints: Vec::new(),
            next_savepoint_gen: 0,
            undo: Vec::new(),
            undo_bytes: 0,
            row_locks: rizzdb_sync::locks::RankedEngineMutex::new(None),
            write_mem_guard: rizzdb_core::MemoryGuard::empty(
                memory,
                rizzdb_core::MemoryClass::TxnSpill,
            ),
            spill_consumer: None,
            staged_blobs: None,
            snapshot_used: rizzdb_sync::sync::AtomicBool::new(false),
        }
    }
}

/// A transaction. Dropping it without committing aborts it.
#[derive(Debug)]
pub struct Txn<'e> {
    pub(crate) pin: SnapshotPin,
    kind: TxnKind,
    pub(crate) snapshot: Snapshot,
    txn_id: TxnId,
    /// When `commit()` returns (default [`Durability::Sync`]).
    durability: Durability,
    /// The catalog snapshot loaded at begin, after the pin's `visible_ts`: every catalog read
    /// of the transaction uses it, without a lock.
    pub(crate) catalog: rizzdb_sync::sync::Arc<CatalogSnapshot>,
    /// The resources of the statement the transaction runs (ADR-0080): its reads poll the
    /// statement's cancellation and count their buffers against its memory account. Empty
    /// between statements.
    statement: std::sync::OnceLock<Arc<std::sync::Mutex<rizzdb_core::ctx::SharedResources>>>,
    /// Per-statement / per-session `lock_timeout` (`None`: wait indefinitely; ADR-0082).
    lock_timeout: Option<std::time::Duration>,
    /// True when this transaction is an explicit or historical read-only transaction (as opposed
    /// to an internal autocommit `SELECT` snapshot pin, which delegates sequence mutability to the
    /// active `Statement::is_read_only()`).
    explicit_read_only: bool,
    /// All mutable per-transaction state (replaced as a unit on fresh-snapshot retry).
    pub(crate) state: TxnMutableState,
    /// The engine (borrowed or shared, docs/internals/mvcc-and-transactions.md). Declared last, so an owned
    /// transaction that holds the last reference drops its pin, locks, and catalog snapshot before
    /// the engine's state (and its directory lock).
    pub(crate) engine: EngineRef<'e>,
}

/// A transaction that does not borrow the engine (docs/internals/mvcc-and-transactions.md): from a `Session`,
/// `Send + 'static`, so it can be stored in a connection or moved to another thread.
pub type OwnedTxn = Txn<'static>;

/// The watermarks a commit was sequenced against ([`Txn::commit_traced`]; test
/// instrumentation for the stress test).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitTrace {
    /// `assigned_ts` when the commit was validated: it saw every commit at or below it (its
    /// `commit_ts`, on success, is the next one).
    pub assigned: Timestamp,
    /// `visible_ts` loaded at the same time (at most `assigned`; below it while commits are
    /// in flight).
    pub visible: Timestamp,
}

/// The statement a transaction runs, until dropped ([`Txn::enter_statement`]).
#[must_use]
pub struct StatementGuard {
    slot: Arc<std::sync::Mutex<rizzdb_core::ctx::SharedResources>>,
    prev: Option<rizzdb_core::ctx::SharedResources>,
}

impl Drop for StatementGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            *self
                .slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = prev;
        }
    }
}

/// Kept so existing callers compile; the kind is a runtime property ([`Txn::kind`]).
pub type ReadTxn<'e> = Txn<'e>;

/// Commit steps 2–3 (the order is the
/// protocol): load the published conflict horizon, prune the recent-change table up to it,
/// **then** check the transaction's liveness. If `live` passes, the horizon loaded was not
/// computed with this pin excluded (an exclusion happens before the horizon relying on it is
/// published), so it is at or below `read_ts` and nothing validation needs was pruned.
/// Runs inside the commit section (the only place the table is pruned).
pub(crate) fn prune_then_check_liveness(
    conflicts: &mut crate::conflict::ConflictTable,
    conflict_horizon: &rizzdb_sync::sync::AtomicU64,
    budget: usize,
    live: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let horizon = Timestamp::new(conflict_horizon.load(Ordering::Acquire));
    conflicts.prune(horizon, budget);
    live()
}

/// `Error::Unsupported` if the table's authority does not apply updates and deletes (checked
/// at operation time, so nothing reaches the commit).
fn unsupported(authority: &dyn ApplySink, t: TableId, op: &str) -> Result<()> {
    if authority.supports_updates() {
        return Ok(());
    }
    Err(Error::Unsupported {
        message: format!("{op} on table {t}: its authority is append-only"),
    })
}

/// `ids` sorted and deduplicated (the `multi_get` contract).
fn sorted_ids(ids: &[RowId]) -> Vec<RowId> {
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// A row's id and the values of the columns a projected read asked for, in their order.
pub type ProjectedRow = (RowId, Vec<Value>);

impl<'e> Txn<'e> {
    /// Process-unique monotonic identity of the engine this transaction belongs to (`docs/internals/query-execution.md`).
    #[must_use]
    pub fn engine_id(&self) -> u64 {
        self.engine.engine_id()
    }

    /// Returns the engine's 128-bit `Vfs::random_u64()` hash seed (`ADR-0011`, `ADR-0105`).
    #[must_use]
    pub fn engine_hash_seed(&self) -> (u64, u64) {
        self.engine.hash_seed()
    }

    /// Derives the next deterministic per-statement 128-bit hash seed (`ADR-0011`, `ADR-0105`).
    #[must_use]
    pub fn next_stmt_hash_seed(&self) -> (u64, u64) {
        self.engine.next_stmt_hash_seed()
    }

    /// Lazily initializes and returns the engine-owned SQL cache container (`docs/internals/query-execution.md`).
    pub fn sql_caches<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Option<&T> {
        self.engine.sql_caches(init)
    }

    /// Returns cached native `JSONB` path-level statistics for `(table, col)` (`docs/internals/query-execution.md`).
    #[must_use]
    pub fn jsonb_path_stats(
        &self,
        table: TableId,
        col: ColumnId,
    ) -> Option<Arc<rizzdb_core::JsonbPathStats>> {
        self.engine.jsonb_path_stats(table, col)
    }

    /// Installs refreshed native `JSONB` path-level statistics for `(table, col)` (`docs/internals/query-execution.md`).
    pub fn set_jsonb_path_stats(
        &self,
        table: TableId,
        col: ColumnId,
        stats: Arc<rizzdb_core::JsonbPathStats>,
    ) {
        self.engine.set_jsonb_path_stats(table, col, stats);
    }

    pub(crate) fn new(engine: EngineRef<'e>, pin: SnapshotPin, txn_id: TxnId) -> Self {
        let read_ts = pin.ts();
        let kind = match pin.kind() {
            PinKind::ReadWrite => TxnKind::ReadWrite,
            PinKind::ReadOnly | PinKind::Maintenance(_) => TxnKind::ReadOnly,
        };
        // After the pin loaded `visible_ts` (Acquire): the snapshot has every DDL at or below
        // `read_ts` (DDL swaps the cell before it publishes `visible_ts`).
        let catalog = engine.catalog_snapshot();
        let catalog_version = catalog.catalog.catalog_version_at(read_ts);
        let state = TxnMutableState::new(engine.lsm_env.memory.clone());
        Self {
            engine,
            pin,
            kind,
            snapshot: Snapshot {
                read_ts,
                catalog_version,
            },
            txn_id,
            durability: Durability::default(),
            catalog,
            statement: std::sync::OnceLock::new(),
            lock_timeout: None,
            explicit_read_only: false,
            state,
        }
    }

    /// Marks this transaction as an explicit/historical read-only snapshot that must reject
    /// non-transactional sequence mutations (`nextval`/`setval`) even if no read-only `Statement`
    /// is entered.
    #[must_use]
    pub fn with_explicit_read_only(mut self) -> Self {
        self.explicit_read_only = true;
        self
    }

    /// Marks this transaction in place as an explicit read-only transaction.
    pub fn mark_explicit_read_only(&mut self) {
        self.explicit_read_only = true;
    }

    /// Whether SQL sequence mutations (`nextval`/`setval` via [`SequenceAccessor`]) are forbidden
    /// on this transaction handle.
    #[must_use]
    pub fn is_sequence_read_only(&self) -> bool {
        self.explicit_read_only
            || self.statement.get().is_some_and(|slot| {
                slot.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get()
                    .is_read_only()
            })
    }

    /// Whether a statement has been entered on this transaction via [`Txn::enter_statement`].
    ///
    /// Unlike `self.statement().is_some()`, this avoids synthesizing an enum overlay wrapper.
    #[must_use]
    pub fn has_statement(&self) -> bool {
        self.statement.get().is_some_and(|slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        })
    }

    /// The catalog snapshot visible to this transaction: its staged DDL overlay when present,
    /// else the committed catalog snapshot from `begin` (`ADR-0060`).
    #[inline]
    pub(crate) fn catalog_view(&self) -> &CatalogSnapshot {
        match &self.state.staged_ddl {
            Some(s) => &s.overlay,
            None => &self.catalog,
        }
    }

    /// The effective catalog version visible to this transaction (`ADR-0060`).
    #[inline]
    pub(crate) fn effective_catalog_version(&self) -> CatalogVersion {
        match &self.state.staged_ddl {
            Some(s) => s.version,
            None => self.snapshot.catalog_version,
        }
    }

    /// The catalog version a plan prepared in this transaction may be cached under: the
    /// snapshot's, or `None` while the transaction holds uncommitted DDL.
    #[must_use]
    pub fn plan_catalog_version(&self) -> Option<CatalogVersion> {
        self.state
            .staged_ddl
            .is_none()
            .then_some(self.snapshot.catalog_version)
    }

    /// Sets when `commit()` returns (ADR-0023 decision 4): [`Durability::Sync`] (the default)
    /// once the commit is durable and visible, [`Durability::Async`] once it is visible.
    pub fn set_durability(&mut self, durability: Durability) {
        self.durability = durability;
    }

    /// The transaction's durability.
    pub fn durability(&self) -> Durability {
        self.durability
    }

    /// The transaction's snapshot.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
    }

    /// The transaction's kind (ADR-0017).
    pub fn kind(&self) -> TxnKind {
        self.kind
    }

    /// `Error::ReadOnlyTransaction` for a read-only transaction (including explicit
    /// `SET TRANSACTION READ ONLY` and read-only statements): checked before anything else by
    /// every write and row/table lock acquisition, which then buffers nothing.
    fn writable(&self) -> Result<()> {
        if self.kind == TxnKind::ReadOnly || self.is_sequence_read_only() {
            return Err(Error::ReadOnlyTransaction);
        }
        Ok(())
    }

    /// The transaction's id.
    pub fn txn_id(&self) -> TxnId {
        self.txn_id
    }

    /// Marks this transaction's snapshot as having been observed or depended upon by a statement
    /// (`ADR-0082`). Once marked, [`Self::can_retry_fresh_snapshot`] returns `false` until
    /// [`Self::rollback_to_fresh_snapshot`] resets the transaction state.
    pub fn mark_snapshot_used(&self) {
        self.state.snapshot_used.store(true, Ordering::Release);
    }

    /// Whether [`Self::mark_snapshot_used`] has been recorded on this transaction.
    pub fn snapshot_used(&self) -> bool {
        self.state.snapshot_used.load(Ordering::Acquire)
    }

    /// Whether this transaction currently holds any row or table locks.
    pub fn has_row_locks(&self) -> bool {
        self.state
            .row_locks
            .lock()
            .as_ref()
            .is_some_and(|l| !l.is_empty())
    }

    /// Whether this transaction is eligible for an `ADR-0082` first-statement fresh-snapshot
    /// retry: no prior statement observed its snapshot, no buffered/spilled writes or staged DDL
    /// exist, no savepoints are active, and no row or table locks are held.
    ///
    /// Callers must sample this **before** running a statement (since the statement itself may
    /// acquire locks or buffer partial writes before encountering a `WriteConflict`).
    pub fn can_retry_fresh_snapshot(&self) -> bool {
        !self.snapshot_used()
            && !self.has_changes()
            && self.state.savepoints.is_empty()
            && !self.has_row_locks()
    }

    /// Whether `table` is still live and its `TableDef` and live index set have not changed
    /// between `since` and this transaction's effective catalog version (including staged DDL,
    /// unaffected by DDL on unrelated tables).
    pub fn table_schema_unchanged_since(&self, table: TableId, since: CatalogVersion) -> bool {
        self.catalog_view().catalog.table_schema_unchanged_since(
            since,
            self.effective_catalog_version(),
            table,
        )
    }
}

impl<'e> Txn<'e> {
    /// `SnapshotTooOld` if the pin is excluded, or (read-write) older than the age limit, in
    /// which case it is excluded now. Step 1 of the read guard, and the commit's liveness
    /// check.
    fn enter(&self) -> Result<()> {
        self.pin.check_live()?;
        if self.kind == TxnKind::ReadWrite {
            let age = self
                .engine
                .clock()
                .now()
                .saturating_since(self.pin.created());
            if age > self.engine.config.pin_policy.read_write_limit {
                self.engine
                    .snapshots
                    .registry
                    .exclude(&self.pin, &self.engine.commit.visible_ts);
                return self.pin.check_live();
            }
        }
        Ok(())
    }

    /// Enters the statement with resources `res` until the returned guard drops: the
    /// transaction's reads poll its cancellation and count their buffers against it
    /// (ADR-0080). The guard restores the resources it replaced.
    pub fn enter_statement(&self, res: rizzdb_core::ctx::SharedResources) -> StatementGuard {
        // The slot is allocated by the first statement entered: a transaction that never
        // enters one (a point read through the query layer) allocates nothing.
        let slot = self.statement.get_or_init(Arc::default);
        let prev = std::mem::replace(
            &mut *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            res,
        );
        StatementGuard {
            slot: Arc::clone(slot),
            prev: Some(prev),
        }
    }

    /// The resources of the running statement ([`Txn::enter_statement`]).
    #[must_use]
    pub fn statement(&self) -> rizzdb_core::ctx::SharedResources {
        let base = self.statement.get().map_or_else(Default::default, |slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        let live = self.live_enums();
        let live_seqs = self.live_sequences();
        if live.is_empty()
            && live_seqs.is_empty()
            && (!self.explicit_read_only || base.get().is_read_only())
        {
            return base;
        }
        let mut enums = rizzdb_core::FxMap::with_capacity(live.len());
        for def in live {
            enums.insert(def.id, def);
        }
        let mut sequences = rizzdb_core::FxMap::with_capacity(live_seqs.len());
        for seq in live_seqs {
            sequences.insert(seq.id, seq);
        }
        rizzdb_core::ctx::SharedResources::new(Arc::new(EnumOverlayResources {
            inner: base,
            enums: Arc::new(enums),
            sequences: Arc::new(sequences),
            force_read_only: self.explicit_read_only,
        }))
    }

    /// Captures a [`SnapshotEvalResources`] handle bound to this transaction's live catalog
    /// `ENUM` definitions and currently entered statement context (time zone, budget,
    /// cancellation, read-only latch, RNG, and hash seed).
    #[must_use]
    pub fn eval_resources(&self) -> SnapshotEvalResources {
        SnapshotEvalResources {
            resources: self.statement(),
        }
    }

    /// The owning engine's unified [`rizzdb_core::MemoryManager`].
    #[must_use]
    pub fn memory_manager(&self) -> std::sync::Arc<rizzdb_core::MemoryManager> {
        self.engine.memory_manager()
    }

    /// Returns a random `u64` source backed by the engine's [`rizzdb_log::Vfs::random_u64`]
    /// (`StdVfs` OS entropy in production, seeded deterministic stream under `SimVfs`; `ADR-0011`).
    #[must_use]
    pub fn random_u64_source(&self) -> std::sync::Arc<dyn Fn() -> u64 + Send + Sync> {
        let vfs = std::sync::Arc::clone(&self.engine.vfs);
        std::sync::Arc::new(move || vfs.random_u64())
    }

    /// Polls the running statement's cancellation.
    pub(crate) fn check_cancel(&self) -> Result<()> {
        match self.statement.get() {
            Some(slot) => slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .check_cancel(),
            None => Ok(()),
        }
    }

    /// Runs `f` under the read guard: enter, read, then re-check exclusion, discarding the
    /// result **or error** of `f` if the pin was excluded meanwhile (a prune that followed the
    /// exclusion may have shaped it). Debug builds check that `read_ts` is at or below
    /// `visible_ts` (the coverage upper bound) and, for a read of `table`, that the table's
    /// lower bound (read before the re-check) is at or below `read_ts`: a pin live
    /// after that read was live during it.
    /// Returns `Some(CommittedTableId)` iff `table` is a committed table belonging to this
    /// transaction's base snapshot (`!table.is_staged()` and present in `self.catalog.tables`).
    ///
    /// Rejects both transaction-private staged tables (`STAGED_ID_BIT`) and tables committed by
    /// concurrent sessions after this transaction began.
    #[inline]
    pub(crate) fn base_committed_table(
        &self,
        table: TableId,
    ) -> Option<crate::catalog::CommittedTableId> {
        let committed = crate::catalog::CommittedTableId::try_new(table)?;
        self.catalog
            .tables
            .contains_key(&table)
            .then_some(committed)
    }

    pub(crate) fn guarded<R>(
        &self,
        table: Option<TableId>,
        f: impl FnOnce() -> Result<R>,
    ) -> Result<R> {
        self.enter()?;
        // docs/internals/storage-and-wal.md: the coverage upper bound is `visible_ts`, which only rises; a
        // snapshot is never above it (it is a loaded `visible_ts` or a pin below one).
        debug_assert!(
            self.snapshot.read_ts <= self.engine.visible_ts(),
            "a read at {} above visible_ts",
            self.snapshot.read_ts
        );
        let result = f();
        let lower = match table.and_then(|t| self.base_committed_table(t)) {
            Some(t) if cfg!(debug_assertions) && result.is_ok() => {
                self.engine.table(t).map(|a| a.reader.lower())
            }
            _ => None,
        };
        self.pin.check_live()?;
        if let Some(lower) = lower {
            debug_assert!(
                lower <= self.snapshot.read_ts,
                "table {table:?} pruned to {lower} under a live pin at {}",
                self.snapshot.read_ts
            );
        }
        result
    }

    /// `SnapshotTooOld` if the pin was excluded, else `StorageCorrupted` (never panics the
    /// connection thread when an index points to a row invisible at `read_ts`).
    pub(crate) fn missing_index_row(&self, id: RowId) -> Result<Row> {
        self.pin.check_live()?;
        Err(Error::storage_corrupted(
            "index".to_owned(),
            0,
            format!(
                "index references row {id:?} not visible at {}",
                self.snapshot.read_ts
            ),
        ))
    }
}

/// Proof that an evaluation [`rizzdb_core::ctx::Resources`] handle carries a transaction's live
/// catalog `ENUM` snapshot alongside its active statement context (time zone, budget,
/// cancellation, read-only latch, RNG, and hash seed).
///
/// Constructible only via [`Txn::eval_resources`], ensuring constraint and default evaluators
/// cannot accidentally run against a bare `Statement` lacking catalog enum definitions.
#[derive(Clone)]
pub struct SnapshotEvalResources {
    resources: rizzdb_core::ctx::SharedResources,
}

impl SnapshotEvalResources {
    /// Returns the underlying snapshot-bound [`rizzdb_core::ctx::Resources`] handle.
    #[inline]
    #[must_use]
    pub fn as_resources(&self) -> &dyn rizzdb_core::ctx::Resources {
        self.resources.get()
    }

    /// Returns the underlying [`rizzdb_core::ctx::SharedResources`].
    #[inline]
    #[must_use]
    pub fn as_shared(&self) -> &rizzdb_core::ctx::SharedResources {
        &self.resources
    }
}

/// [`rizzdb_core::ctx::Resources`] wrapper that overlays a transaction's live `ENUM` catalog
/// definitions onto its active statement resources without disturbing `as_any()` downcasting
/// (`docs/internals/sql-and-types.md`).
struct EnumOverlayResources {
    inner: rizzdb_core::ctx::SharedResources,
    enums: Arc<rizzdb_core::FxMap<rizzdb_core::EnumTypeId, Arc<rizzdb_core::EnumDef>>>,
    sequences: Arc<rizzdb_core::FxMap<rizzdb_core::SequenceId, Arc<rizzdb_core::SequenceDef>>>,
    force_read_only: bool,
}

impl rizzdb_core::ctx::Resources for EnumOverlayResources {
    fn check_cancel(&self) -> Result<()> {
        self.inner.get().check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.inner.get().reserve(bytes)
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.inner.get().try_reserve(bytes)
    }

    fn release(&self, bytes: usize) {
        self.inner.get().release(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        self.inner.get().try_claim_lock_free(bytes)
    }

    fn release_lock_free(&self, bytes: usize) {
        self.inner.get().release_lock_free(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.inner.get().try_reclaim_for(bytes)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.inner.get().try_reclaim_and_retry(bytes, retry)
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.inner.get().oom_failpoint_trips()
    }

    fn metered(&self) -> bool {
        self.inner.get().metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.inner.get().remaining_bytes()
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.inner.get().observe_scan_batch(bytes);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.inner.get().scan_batch_headroom()
    }

    fn statement(&self) -> rizzdb_core::ctx::SharedResources {
        rizzdb_core::ctx::SharedResources::new(Arc::new(Self {
            inner: self.inner.get().statement(),
            enums: Arc::clone(&self.enums),
            sequences: Arc::clone(&self.sequences),
            force_read_only: self.force_read_only,
        }))
    }

    fn tracked_resources(&self) -> rizzdb_core::ctx::SharedResources {
        rizzdb_core::ctx::SharedResources::new(Arc::new(Self {
            inner: self.inner.get().tracked_resources(),
            enums: Arc::clone(&self.enums),
            sequences: Arc::clone(&self.sequences),
            force_read_only: self.force_read_only,
        }))
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner.get().as_any()
    }

    fn statement_micros(&self) -> i64 {
        self.inner.get().statement_micros()
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        self.inner.get().time_zone()
    }

    fn is_read_only(&self) -> bool {
        self.force_read_only || self.inner.get().is_read_only()
    }

    fn random_u64(&self) -> u64 {
        self.inner.get().random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.inner.get().hash_seed()
    }

    fn is_active_statement(&self) -> bool {
        self.inner.is_some()
    }

    fn enter_speculative_raw(&self) {
        self.inner.get().enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.inner.get().exit_speculative_raw();
    }

    fn enum_def(&self, id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.enums
            .get(&id)
            .cloned()
            .or_else(|| self.inner.get().enum_def(id))
    }

    fn sequence_def(&self, id: rizzdb_core::SequenceId) -> Option<Arc<rizzdb_core::SequenceDef>> {
        self.sequences
            .get(&id)
            .cloned()
            .or_else(|| self.inner.get().sequence_def(id))
    }
}

#[cfg(test)]
mod enum_overlay_tests {
    use std::sync::Arc;

    use rizzdb_core::ctx::{Resources, SharedResources};
    use rizzdb_core::{EnumDef, EnumTypeId, FxMap};

    use super::EnumOverlayResources;

    #[test]
    fn enum_overlay_resources_forwards_and_resolves_enums() {
        let id = EnumTypeId::new(7);
        let def = Arc::new(
            EnumDef::new(
                id,
                rizzdb_core::ObjectName::in_public("mood"),
                &["sad", "happy"],
            )
            .expect("enum"),
        );
        let mut map = FxMap::with_capacity(1);
        map.insert(id, Arc::clone(&def));
        let wrapped = EnumOverlayResources {
            inner: SharedResources::default(),
            enums: Arc::new(map),
            sequences: Arc::new(FxMap::new()),
            force_read_only: false,
        };
        assert!(wrapped.check_cancel().is_ok());
        assert!(wrapped.reserve(64).is_ok());
        assert!(wrapped.try_reserve(64).unwrap());
        wrapped.release(128);
        assert!(!wrapped.metered());
        assert_eq!(wrapped.remaining_bytes(), None);
        assert_eq!(wrapped.enum_def(id).as_deref(), Some(def.as_ref()));
        assert!(wrapped.enum_def(EnumTypeId::new(99)).is_none());
        assert_eq!(
            wrapped.statement().get().enum_def(id).as_deref(),
            Some(def.as_ref())
        );
        assert_eq!(
            wrapped.tracked_resources().get().enum_def(id).as_deref(),
            Some(def.as_ref())
        );
    }
}
