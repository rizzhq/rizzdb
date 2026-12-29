//! Transactions: net-effect write sets, overlaid reads, writes and commit.

pub(crate) mod commit;
mod ddl;
mod overlay;
mod read;
pub(crate) mod spill;
mod write;
pub(crate) use overlay::TableWriteIter;
use rizzdb_core::FxMap;
use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    CatalogVersion, ColumnId, Error, IndexDef, Key, Result, Row, RowId, Snapshot, TableId,
    Timestamp, TxnId, Value,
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
    /// transaction saw it (ADR-0017, ADR-0025), and the encoded length of the committed version
    /// it supersedes.
    Delete(Option<Key>, u32),
    /// A partial-column update of a committed row (ADR-0027). The after-image, the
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
        /// The lowercased schema name containing the table.
        schema: String,
    },
    /// A persisted SQL view.
    View {
        /// The resolved view definition.
        def: Arc<rizzdb_core::ViewDef>,
        /// The lowercased schema name containing the view.
        schema: String,
    },
    /// A persisted SQL sequence.
    Sequence {
        /// The canonical sequence catalog key.
        name: String,
        /// The lowercased schema name containing the sequence.
        schema: String,
    },
}

/// How a transaction reaches the engine (ADR-0039 decision 1): borrowed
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
    /// Unified in-memory + disk-spilled write overlay (`ADR-0102`, `ADR-0081`).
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
    pub(crate) row_locks: rizzdb_sync::sync::EngineMutex<Option<Box<crate::lock_table::TxnLocks>>>,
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
            row_locks: rizzdb_sync::sync::EngineMutex::new(None),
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
    /// All mutable per-transaction state (replaced as a unit on fresh-snapshot retry).
    pub(crate) state: TxnMutableState,
    /// The engine (borrowed or shared, ADR-0039). Declared last, so an owned
    /// transaction that holds the last reference drops its pin, locks, and catalog snapshot before
    /// the engine's state (and its directory lock).
    pub(crate) engine: EngineRef<'e>,
}

/// A transaction that does not borrow the engine (ADR-0039): from a `Session`,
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
    /// Process-unique monotonic identity of the engine this transaction belongs to (`ADR-0103`).
    #[must_use]
    pub fn engine_id(&self) -> u64 {
        self.engine.engine_id()
    }

    /// Lazily initializes and returns the engine-owned SQL cache container (`ADR-0103`).
    pub fn sql_caches<T: Send + Sync + 'static>(&self, init: impl FnOnce() -> T) -> Option<&T> {
        self.engine.sql_caches(init)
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
            state,
        }
    }

    /// Externalizes non-PK values in `row` larger than `EngineConfig::inline_value_threshold`
    /// into transaction-staged `.blb` files (`ADR-0089`).
    pub(crate) fn staged_blob_bytes(&self) -> u64 {
        self.state
            .staged_blobs
            .as_ref()
            .map_or(0, crate::blobs::StagedBlobs::payload_bytes)
    }

    pub(crate) fn staged_blob_mark(&self) -> Option<crate::blobs::StagedBlobsMark> {
        self.state
            .staged_blobs
            .as_ref()
            .map(crate::blobs::StagedBlobs::mark)
    }

    pub(crate) fn rollback_staged_blobs(&mut self, mark: Option<crate::blobs::StagedBlobsMark>) {
        match mark {
            Some(m) => {
                if let Some(staged) = self.state.staged_blobs.as_mut() {
                    staged.rollback_to(m);
                }
            }
            None => {
                self.state.staged_blobs = None;
            }
        }
    }

    /// Fast-path wrapper around [`Self::externalize_row`] that avoids cloning `TableDef` when no
    /// inline `Text`/`Json`/`Bytes` value in `row` exceeds `inline_value_threshold` or
    /// `MAX_VALUE_BYTES`.
    #[inline]
    pub(crate) fn externalize_row_for(&mut self, t: TableId, row: Row) -> Result<(Row, Vec<u16>)> {
        let threshold = self.engine.config.inline_value_threshold;
        if !Self::row_exceeds_inline_or_max(&row, threshold) {
            return Ok((row, Vec::new()));
        }
        let def = self.def_of(t)?.clone();
        self.externalize_row(&def, row)
    }

    #[inline]
    fn row_exceeds_inline_or_max(row: &Row, threshold: usize) -> bool {
        let cap = threshold.min(rizzdb_core::MAX_VALUE_BYTES);
        for v in row.values() {
            let len = match v {
                Value::Text(s) => s.len(),
                Value::Json(j) => j.as_str().len(),
                Value::Bytes(b) => b.len(),
                _ => continue,
            };
            if len > cap {
                return true;
            }
        }
        false
    }

    pub(crate) fn externalize_row(
        &mut self,
        def: &rizzdb_core::TableDef,
        row: Row,
    ) -> Result<(Row, Vec<u16>)> {
        let threshold = self.engine.config.inline_value_threshold;
        if !Self::row_exceeds_inline_or_max(&row, threshold) {
            return Ok((row, Vec::new()));
        }
        crate::blobs::check_row_value_sizes(&row)?;
        let mut pending_blob_bytes = 0u64;
        for (i, v) in row.values().iter().enumerate() {
            let cid = ColumnId::new(u16::try_from(i).expect("columns fit u16"));
            if !def.is_key_column(cid)
                && !def.is_dropped(cid)
                && let Some((_, bytes)) = crate::blobs::blob_payload(v, threshold)
            {
                pending_blob_bytes = pending_blob_bytes.saturating_add(bytes.len() as u64);
            }
        }
        if pending_blob_bytes == 0 {
            return Ok((row, Vec::new()));
        }
        if let Some(cap) = self.engine.config.max_transaction_bytes {
            let projected = self
                .state
                .total_write_bytes
                .saturating_add(self.staged_blob_bytes())
                .saturating_add(pending_blob_bytes);
            if projected > cap {
                return Err(Error::TransactionTooLarge {
                    size: usize::try_from(projected).unwrap_or(usize::MAX),
                });
            }
        }
        let staged = self.state.staged_blobs.get_or_insert_with(|| {
            crate::blobs::StagedBlobs::new(
                self.engine.vfs.clone(),
                Arc::clone(self.engine.lsm_env.files.pool()),
            )
        });
        staged.externalize_row(def, row, threshold, &self.engine.checkpoint.manifest)
    }

    /// Finishes and fsyncs any transaction-staged `.blb` files outside `CommitSection`.
    pub(crate) fn finish_staged_blobs(&mut self) -> Result<()> {
        if let Some(staged) = self.state.staged_blobs.as_mut() {
            let _ = staged.finish_and_sync()?;
        }
        Ok(())
    }

    /// Resolves all out-of-row blobs in `row` before returning it across a public `Txn` boundary,
    /// reserving `sum(bref.len)` against the active statement's `ReadBudget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_row(&self, row: Row) -> Result<Row> {
        if !row.has_blobs() {
            return Ok(row);
        }
        let mut transient = rizzdb_core::ReadBudget::new(self.statement());
        crate::blobs::resolve_row_blobs_budgeted(
            row,
            self.engine.blob_reader.as_ref(),
            &mut transient,
        )
    }

    /// Resolves all out-of-row blobs in `row`, reserving `row_entry_bytes(&row) + sum(bref.len)`
    /// against `budget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_row_budgeted(
        &self,
        row: Row,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<Row> {
        crate::blobs::resolve_row_owned_budgeted(row, self.engine.blob_reader.as_ref(), budget)
    }

    /// Resolves all out-of-row blobs in `row`, reserving `sum(bref.len)` against `budget` prior
    /// to VFS I/O (for rows whose inline `row_entry_bytes` is already charged in `budget`).
    #[inline]
    pub(crate) fn resolve_row_blobs_budgeted(
        &self,
        row: Row,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<Row> {
        crate::blobs::resolve_row_blobs_budgeted(row, self.engine.blob_reader.as_ref(), budget)
    }

    /// Resolves slot `c` of `row` under `def` using the engine's shared blob reader, reserving
    /// `bref.len` against a transient statement `ReadBudget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_slot<'a>(
        &self,
        row: &'a Row,
        def: &'a rizzdb_core::TableDef,
        c: ColumnId,
    ) -> Result<std::borrow::Cow<'a, Value>> {
        if !row.has_blobs() {
            return Ok(std::borrow::Cow::Borrowed(row.slot(def, c)));
        }
        let mut transient = rizzdb_core::ReadBudget::new(self.statement());
        crate::blobs::resolve_slot_cow_budgeted(
            row,
            def,
            c,
            self.engine.blob_reader.as_ref(),
            &mut transient,
        )
    }

    /// Resolves slot `c` of `row` under `def`, charging `budget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_slot_budgeted<'a>(
        &self,
        row: &'a Row,
        def: &'a rizzdb_core::TableDef,
        c: ColumnId,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<std::borrow::Cow<'a, Value>> {
        crate::blobs::resolve_slot_cow_budgeted(
            row,
            def,
            c,
            self.engine.blob_reader.as_ref(),
            budget,
        )
    }

    /// Resolves only `slots` of `row` using a transient statement `ReadBudget` prior to VFS I/O.
    #[inline]
    pub(crate) fn resolve_row_slots<'a>(
        &self,
        row: &'a Row,
        slots: &[ColumnId],
    ) -> Result<std::borrow::Cow<'a, Row>> {
        if !row.has_blobs() {
            return Ok(std::borrow::Cow::Borrowed(row));
        }
        let mut transient = rizzdb_core::ReadBudget::new(self.statement());
        crate::blobs::resolve_row_slots_budgeted(
            row,
            slots,
            self.engine.blob_reader.as_ref(),
            &mut transient,
        )
    }

    /// Sets the `lock_timeout` used by subsequent row-lock waits in this transaction (`ADR-0082`).
    pub fn set_lock_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.lock_timeout = timeout;
    }

    /// The current `lock_timeout` of this transaction (`ADR-0082`).
    pub fn lock_timeout(&self) -> Option<std::time::Duration> {
        self.lock_timeout
    }

    /// Releases all row and table locks currently held by this transaction (called after publish).
    pub(crate) fn release_row_locks(&self) {
        let taken = rizzdb_sync::sync::engine_lock(&self.state.row_locks).take();
        drop(taken);
    }

    /// Acquires a row lock on `(table, id)` in `mode` with wait policy `wait` (`ADR-0082`).
    ///
    /// Rejects read-only transactions with `Error::ReadOnlyTransaction` (`25006`). After
    /// acquiring the lock, checks whether `(table, id)` has a committed version newer than
    /// `self.snapshot.read_ts`: for `SkipLocked`, releases the newly acquired lock and returns
    /// `Ok(LockOutcome::Skipped)`; otherwise returns `Err(Error::WriteConflict)` (`40001`).
    pub fn lock_row(
        &self,
        table: TableId,
        id: RowId,
        mode: rizzdb_core::LockMode,
        wait: rizzdb_core::LockWait,
    ) -> Result<rizzdb_core::LockOutcome> {
        self.writable()?;
        self.enter()?;

        // Check if already held at >= mode (table-escalated or row-level), and read current
        // per-table lock state without holding `self.state.row_locks` across any lock-table wait.
        let (cur_table, table_covers_row, cur_table_rows, had_row, has_exclusive_row) = {
            let guard = rizzdb_sync::sync::engine_lock(&self.state.row_locks);
            if let Some(locks) = guard.as_ref() {
                // Only an explicit row lock on `(table, id)` already ran `row_changed_after` for
                // `id`. An escalated table lock (`S`/`X`) covers the lock acquisition but MUST
                // still run `row_changed_after(table, id, read_ts)` below.
                if locks.row_mode(table, id).is_some_and(|m| m >= mode) {
                    return Ok(rizzdb_core::LockOutcome::Acquired);
                }
                let tm = locks.table_mode(table);
                (
                    tm,
                    tm.is_some_and(|m| m.covers_row(mode)),
                    locks.table_row_count(table),
                    locks.row_mode(table, id).is_some(),
                    locks.has_exclusive_row(table),
                )
            } else {
                (None, false, 0, false, false)
            }
        };

        let stmt = self.statement();
        let clock = &*self.engine.config.clock;
        let max_locks = self.engine.config.max_row_locks_per_transaction;

        // Escalate to a table-level lock (`S`/`X`) if already escalated (`Shared` -> `Exclusive`)
        // or once `max_row_locks_per_transaction` is reached on this table (`ADR-0082`).
        let already_escalated =
            cur_table.is_some_and(crate::lock_table::TableLockMode::is_escalated);
        let should_escalate = already_escalated || (!had_row && cur_table_rows >= max_locks);
        let (newly_acquired_row, acquire_res) = if table_covers_row {
            (false, crate::lock_table::AcquireResult::Immediate)
        } else if should_escalate {
            // Never downgrade already-held `Exclusive` row locks to a table-level `Shared` lock.
            let target_table_mode = if mode == rizzdb_core::LockMode::Exclusive
                || has_exclusive_row
                || cur_table == Some(crate::lock_table::TableLockMode::IntentExclusive)
            {
                crate::lock_table::TableLockMode::Exclusive
            } else {
                crate::lock_table::TableLockMode::Shared
            };
            let res = self.engine.row_locks.acquire_table_mode(
                self.txn_id,
                table,
                target_table_mode,
                wait,
                self.lock_timeout,
                &stmt,
                clock,
            )?;
            if matches!(
                res,
                crate::lock_table::AcquireResult::Immediate
                    | crate::lock_table::AcquireResult::AfterWait
            ) {
                let prev_rows = {
                    let mut guard = rizzdb_sync::sync::engine_lock(&self.state.row_locks);
                    let locks = guard.get_or_insert_with(|| {
                        Box::new(crate::lock_table::TxnLocks::new(
                            self.txn_id,
                            Arc::clone(&self.engine.row_locks),
                        ))
                    });
                    locks.record_table_escalation(table, target_table_mode)
                };
                if !prev_rows.is_empty() {
                    self.engine
                        .row_locks
                        .release_rows(self.txn_id, table, &prev_rows);
                }
            }
            (false, res)
        } else {
            let intent = crate::lock_table::TableLockMode::from_row_intent(mode);
            let need_table_intent = !cur_table.is_some_and(|m| {
                use crate::lock_table::LockModeOps;
                m.covers(intent)
            });
            let res = self.engine.row_locks.acquire_row(
                self.txn_id,
                table,
                id,
                mode,
                cur_table,
                wait,
                self.lock_timeout,
                &stmt,
                clock,
            )?;
            if matches!(
                res,
                crate::lock_table::AcquireResult::Immediate
                    | crate::lock_table::AcquireResult::AfterWait
            ) {
                let mut guard = rizzdb_sync::sync::engine_lock(&self.state.row_locks);
                let locks = guard.get_or_insert_with(|| {
                    Box::new(crate::lock_table::TxnLocks::new(
                        self.txn_id,
                        Arc::clone(&self.engine.row_locks),
                    ))
                });
                if let Err(e) = locks.record_row(table, id, mode, &stmt) {
                    drop(guard);
                    if !had_row {
                        self.engine.row_locks.release_row(self.txn_id, table, id);
                    }
                    if need_table_intent {
                        self.engine
                            .row_locks
                            .restore_table_mode(self.txn_id, table, cur_table);
                    }
                    return Err(e);
                }
            }
            (!had_row, res)
        };

        if acquire_res == crate::lock_table::AcquireResult::Skipped {
            return Ok(rizzdb_core::LockOutcome::Skipped);
        }

        let release_newly_acquired_row = || {
            if newly_acquired_row {
                self.engine.row_locks.release_row(self.txn_id, table, id);
                let table_update = {
                    let mut guard = rizzdb_sync::sync::engine_lock(&self.state.row_locks);
                    guard.as_mut().and_then(|locks| locks.remove_row(table, id))
                };
                if let Some(new_table_mode) = table_update {
                    self.engine
                        .row_locks
                        .restore_table_mode(self.txn_id, table, new_table_mode);
                }
            }
        };

        // Post-acquire version check (`ADR-0082`): if any commit was sequenced after `read_ts`
        // (including already-sequenced commits not yet published to `visible_ts`), check whether
        // `(table, id)` has a committed version newer than our snapshot via `sequence_section()`,
        // and re-verify pin liveness so conflict-table pruning after an expired pin can never
        // hide a concurrent write.
        let latest = Timestamp::new(self.engine.commit.assigned_ts.load(Ordering::Acquire));
        if latest > self.snapshot.read_ts {
            let Some(section) = self.engine.sequence_section() else {
                release_newly_acquired_row();
                return Err(Error::Poisoned);
            };
            let changed = section
                .conflicts
                .row_changed_after(table, id, self.snapshot.read_ts);
            drop(section);
            if let Err(e) = self.pin.check_live() {
                release_newly_acquired_row();
                return Err(e);
            }
            if changed {
                release_newly_acquired_row();
                if wait == rizzdb_core::LockWait::SkipLocked {
                    return Ok(rizzdb_core::LockOutcome::Skipped);
                }
                return Err(Error::WriteConflict {
                    table,
                    target: rizzdb_core::ConflictTarget::Row(id),
                });
            }
        } else if let Err(e) = self.pin.check_live() {
            release_newly_acquired_row();
            return Err(e);
        }

        Ok(rizzdb_core::LockOutcome::Acquired)
    }

    /// Discards all uncommitted state and row/table locks of this transaction as one unit,
    /// allocates a fresh [`TxnId`], and re-pins it at the latest published snapshot (`ADR-0082`
    /// first-statement retry after lock wait).
    pub fn rollback_to_fresh_snapshot(&mut self) -> Result<()> {
        self.writable()?;

        // Exhaustive destructure guarantees any future field added to `Txn` must be explicitly
        // classified as preserved or reset on retry.
        let Self {
            pin,
            kind: _,
            snapshot,
            txn_id,
            durability: _,
            catalog,
            statement: _,
            lock_timeout: _,
            state,
            engine,
        } = self;

        // Replace all mutable state in one step: drops old `row_locks` under the old `txn_id`,
        // removes spill/blob files, releases `write_mem_guard`, and clears `delete_preimages`,
        // `writes`, `own_keys`, `indexes`, `key_refs`, `staged_ddl`, `savepoints`, and `undo`.
        *state = TxnMutableState::new(engine.lsm_env.memory.clone());

        // Allocate a fresh `TxnId` after releasing old locks so retried statements never reuse an
        // identity in the lock table or WAL spill paths.
        *txn_id = TxnId::new(engine.snapshots.next_txn_id.fetch_add(1, Ordering::Relaxed));

        // Re-pin at the latest published `visible_ts`.
        let new_pin = crate::registry::SnapshotRegistry::pin_current(
            &engine.snapshots.registry,
            &engine.commit.visible_ts,
            PinKind::ReadWrite,
            &*engine.config.clock,
        );
        let read_ts = new_pin.ts();
        let new_catalog = engine.catalog_snapshot();
        let catalog_version = new_catalog.catalog.catalog_version_at(read_ts);
        *pin = new_pin;
        *catalog = new_catalog;
        *snapshot = Snapshot {
            read_ts,
            catalog_version,
        };
        Ok(())
    }

    /// Effective write-set / auxiliary spill threshold bounded by `MemoryManager::fair_budget`
    /// across active `TxnSpill` consumers (`ADR-0113`).
    fn effective_spill_bytes(&self) -> usize {
        let configured = self.engine.config.write_set_spill_bytes;
        let fair = self
            .engine
            .lsm_env
            .memory
            .fair_budget(rizzdb_core::MemoryClass::TxnSpill, 64 << 10);
        if fair == u64::MAX {
            configured
        } else {
            configured.min(usize::try_from(fair).unwrap_or(usize::MAX))
        }
    }

    /// Creates a bounded-memory [`RowId`] spill buffer backed by this engine's VFS (`ADR-0081`).
    pub fn id_spill_buffer(&self) -> spill::IdSpillBuffer {
        static AUX_SEQ: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0x8000_0000);
        let seq = AUX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        spill::IdSpillBuffer::new(
            Arc::clone(self.engine.lsm_env.files.pool()),
            self.txn_id,
            seq,
            self.engine.config.write_set_spill_bytes,
            self.engine.lsm_env.memory.clone(),
        )
    }

    /// Creates a bounded-memory row spill buffer backed by this engine's VFS (`ADR-0081`).
    pub fn row_spill_buffer(&self) -> spill::RowSpillBuffer {
        static AUX_SEQ: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0xC000_0000);
        let seq = AUX_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        spill::RowSpillBuffer::new(
            Arc::clone(self.engine.lsm_env.files.pool()),
            self.txn_id,
            seq,
            self.engine.config.write_set_spill_bytes,
            self.engine.lsm_env.memory.clone(),
        )
    }

    /// Creates a private VFS-backed query spill file (`query-spill-*.tmp`, `ADR-0080`), deleted
    /// automatically when dropped.
    pub fn create_spill_file(&self) -> spill::SpillFile {
        static QUERY_SPILL_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let seq = QUERY_SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = self.engine.vfs.random_u64() ^ self.txn_id.get();
        spill::SpillFile::with_pool(Arc::clone(self.engine.lsm_env.files.pool()), id, seq)
    }

    /// Whether this transaction has any buffered or spilled writes.
    #[inline]
    pub(super) fn has_any_writes(&self) -> bool {
        !self.state.overlay.is_empty()
    }

    /// Whether this transaction has any buffered or spilled writes for `t`.
    #[inline]
    pub(crate) fn has_writes_for_table(&self, t: TableId) -> bool {
        self.state.overlay.has_table(t)
    }

    /// Looks up `(t, id)` in the in-memory write set first, then in private spill runs.
    /// Returns `Ok(None)` if unwritten or masked by `WriteOp::Cancelled`.
    pub(super) fn get_write(&self, t: TableId, id: RowId) -> Result<Option<WriteOp>> {
        Ok(self
            .state
            .overlay
            .get(t, id)?
            .map(std::borrow::Cow::into_owned))
    }

    /// Whether `(t, id)` has an active (non-cancelled) write in memory or on disk.
    pub(crate) fn has_write(&self, t: TableId, id: RowId) -> Result<bool> {
        self.state.overlay.contains(t, id)
    }

    /// Looks up primary key `(t, key)` in `own_keys` first, then in spilled key runs.
    /// Returns `Ok(None)` if absent or tombstoned (`count == 0`).
    pub(super) fn get_own_key(&self, t: TableId, key: &Key) -> Result<Option<(u32, RowId)>> {
        if let Some(&(cnt, id)) = self.state.own_keys.get(&t).and_then(|keys| keys.get(key)) {
            return Ok((cnt > 0).then_some((cnt, id)));
        }
        Ok(self
            .state
            .overlay
            .spilled_get_own_key(t, key)?
            .filter(|(cnt, _)| *cnt > 0))
    }

    #[inline]
    fn key_ref_entry_bytes(key: &Key) -> usize {
        64usize.saturating_add(key.as_bytes().len())
    }

    /// Promotes `(table, index)` from exact `key_refs` to conservative `key_ref_overflow`
    /// (`ADR-0081`), dropping exact entries and any `UndoEntry::KeyRefAdded` records for that
    /// `(table, index)` while keeping `key_refs_bytes`, `undo_bytes`, savepoint marks, and
    /// `write_mem_guard` exact.
    fn promote_key_ref_overflow(&mut self, table: TableId, index: rizzdb_core::IndexId) {
        self.state.key_ref_overflow.insert((table, index));
        self.state.key_ref_counts.remove(&(table, index));
        let mut removed_bytes = 0usize;
        self.state.key_refs.retain(|(et, ei, k)| {
            if *et == table && *ei == index {
                removed_bytes = removed_bytes.saturating_add(Self::key_ref_entry_bytes(k));
                false
            } else {
                true
            }
        });
        self.state.key_refs_bytes = self.state.key_refs_bytes.saturating_sub(removed_bytes);

        if !self.state.undo.is_empty() {
            let mut new_undo = Vec::with_capacity(self.state.undo.len());
            let mut next_sp = 0usize;
            let mut dropped_undo_bytes = 0usize;
            for (old_idx, entry) in self.state.undo.drain(..).enumerate() {
                while next_sp < self.state.savepoints.len()
                    && self.state.savepoints[next_sp].undo_len == old_idx
                {
                    let mark = &mut self.state.savepoints[next_sp];
                    mark.undo_len = new_undo.len();
                    mark.undo_bytes = mark.undo_bytes.saturating_sub(dropped_undo_bytes);
                    next_sp += 1;
                }
                match entry {
                    UndoEntry::KeyRefAdded((et, ei, ref k)) if et == table && ei == index => {
                        dropped_undo_bytes =
                            dropped_undo_bytes.saturating_add(Self::key_ref_entry_bytes(k));
                    }
                    other => new_undo.push(other),
                }
            }
            while next_sp < self.state.savepoints.len() {
                let mark = &mut self.state.savepoints[next_sp];
                mark.undo_len = new_undo.len();
                mark.undo_bytes = mark.undo_bytes.saturating_sub(dropped_undo_bytes);
                next_sp += 1;
            }
            self.state.undo = new_undo;
            self.state.undo_bytes = self.state.undo_bytes.saturating_sub(dropped_undo_bytes);
        }

        let post_heap = self.current_tracked_write_heap() as u64;
        let cur = self.state.write_mem_guard.bytes();
        if post_heap < cur {
            self.state.write_mem_guard.shrink(cur - post_heap);
        }
    }

    /// Spills existing in-memory writes and `own_keys` to private disk runs **before** buffering
    /// a new write of `additional_bytes` when approximate in-memory heap bytes would reach the
    /// effective spill budget and no staged DDL is active (`ADR-0081`).
    ///
    /// Records a cross-table FK key-existence dependency, promoting `(table, index)` to
    /// conservative index-level tracking (`key_ref_overflow`) once exact entries exceed
    /// `MAX_TXN_KEY_REFS_PER_INDEX` or `TxnSpill` budget (even under active savepoints, since
    /// conservative overflow is monotonic and SI-safe across savepoint rollback).
    pub(super) fn record_key_ref(&mut self, table: TableId, index: rizzdb_core::IndexId, key: Key) {
        const MAX_TXN_KEY_REFS_PER_INDEX: usize = 4_096;
        if self.state.key_ref_overflow.contains(&(table, index)) {
            return;
        }
        let entry = (table, index, key);
        if self.state.key_refs.contains(&entry) {
            return;
        }
        if self.state.spill_consumer.is_none() {
            self.state.spill_consumer = Some(
                self.engine
                    .lsm_env
                    .memory
                    .register_consumer(rizzdb_core::MemoryClass::TxnSpill),
            );
        }
        let entry_bytes = Self::key_ref_entry_bytes(&entry.2);
        let has_savepoints = !self.state.savepoints.is_empty();
        let added_undo = if has_savepoints { entry_bytes } else { 0 };
        let next_cnt = self
            .state
            .key_ref_counts
            .get(&(table, index))
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        let needed = self
            .current_tracked_write_heap()
            .saturating_add(entry_bytes)
            .saturating_add(added_undo) as u64;
        let budget_ok = needed <= self.state.write_mem_guard.bytes()
            || self.state.write_mem_guard.try_resize(needed);
        if next_cnt > MAX_TXN_KEY_REFS_PER_INDEX || !budget_ok {
            self.promote_key_ref_overflow(table, index);
            return;
        }
        if has_savepoints {
            self.state.key_refs.insert(entry.clone());
            self.state.undo.push(UndoEntry::KeyRefAdded(entry));
            self.state.undo_bytes = self.state.undo_bytes.saturating_add(entry_bytes);
        } else {
            self.state.key_refs.insert(entry);
        }
        self.state.key_refs_bytes = self.state.key_refs_bytes.saturating_add(entry_bytes);
        *self.state.key_ref_counts.entry((table, index)).or_default() = next_cnt;
    }

    /// Returns the total in-memory write-set heap estimate currently tracked against
    /// `write_mem_guard`, including `delete_preimages_bytes`, `key_refs_bytes`, and `undo_bytes`.
    pub(super) fn current_tracked_write_heap(&self) -> usize {
        const WRITE_ENTRY_OVERHEAD: usize = 96;
        const OWN_KEY_ENTRY_OVERHEAD: usize = 32;
        let own_key_entries: usize = self.state.own_keys.values().map(FxMap::len).sum();
        let undo_vec_bytes = if self.state.undo.is_empty() {
            0
        } else {
            self.state
                .undo
                .capacity()
                .saturating_mul(std::mem::size_of::<UndoEntry>())
        };
        self.state
            .writes_bytes
            .saturating_add(
                self.state
                    .overlay
                    .mem_len()
                    .saturating_mul(WRITE_ENTRY_OVERHEAD),
            )
            .saturating_add(own_key_entries.saturating_mul(OWN_KEY_ENTRY_OVERHEAD))
            .saturating_add(self.state.delete_preimages_bytes)
            .saturating_add(self.state.key_refs_bytes)
            .saturating_add(self.state.indexes.approx_bytes())
            .saturating_add(self.state.undo_bytes)
            .saturating_add(undo_vec_bytes)
    }

    /// Ensures `write_mem_guard` covers an impending `added_undo` byte growth in `self.state.undo`
    /// under an active savepoint, compacting the top savepoint level before failing with
    /// `MemoryBudgetExceeded`.
    pub(super) fn reserve_undo_growth(&mut self, added_undo: usize) -> Result<()> {
        if added_undo == 0 {
            return Ok(());
        }
        let needed = self.current_tracked_write_heap().saturating_add(added_undo) as u64;
        if needed <= self.state.write_mem_guard.bytes()
            || self.state.write_mem_guard.try_resize(needed)
        {
            return Ok(());
        }
        self.compact_top_undo();
        let compacted_needed = self.current_tracked_write_heap().saturating_add(added_undo) as u64;
        if compacted_needed <= self.state.write_mem_guard.bytes()
            || self.state.write_mem_guard.try_resize(compacted_needed)
        {
            return Ok(());
        }
        let delta = compacted_needed.saturating_sub(self.state.write_mem_guard.bytes());
        Err(self.state.write_mem_guard.budget_exceeded_error(delta))
    }

    /// Caches a committed delete pre-image when it fits inside the `TxnSpill` budget, tracking
    /// exact `Row::heap_bytes() + 64`. On budget refusal the pre-image is simply skipped because
    /// `prepare_derived_indexes` falls back to `multi_get` on cache misses.
    pub(super) fn record_delete_preimage(&mut self, t: TableId, id: RowId, row: Row) {
        let row_bytes = |r: &Row| -> usize {
            r.values()
                .iter()
                .map(|v| v.heap_bytes().saturating_add(std::mem::size_of::<Value>()))
                .fold(64usize, usize::saturating_add)
        };
        let entry_bytes = row_bytes(&row);
        let prev_bytes = self
            .state
            .delete_preimages
            .get(&(t, id))
            .map_or(0, row_bytes);
        let next_preimages = self
            .state
            .delete_preimages_bytes
            .saturating_sub(prev_bytes)
            .saturating_add(entry_bytes);
        if next_preimages > self.state.delete_preimages_bytes {
            let needed = self
                .current_tracked_write_heap()
                .saturating_sub(self.state.delete_preimages_bytes)
                .saturating_add(next_preimages) as u64;
            if needed > self.state.write_mem_guard.bytes()
                && !self.state.write_mem_guard.try_resize(needed)
            {
                return;
            }
        }
        self.state.delete_preimages.insert((t, id), row);
        self.state.delete_preimages_bytes = next_preimages;
    }

    pub(super) fn clear_delete_preimages(&mut self) {
        self.state.delete_preimages.clear();
        self.state.delete_preimages_bytes = 0;
    }

    /// Running the spill before mutating `self.state.overlay` / `self.state.own_keys` / `self.state.indexes` ensures
    /// that a spill I/O error (`ENOSPC`, `EMFILE`, disk write failure) or `MemoryBudgetExceeded`
    /// leaves the failing DML call completely unapplied rather than half-buffered.
    pub(super) fn maybe_spill_before(&mut self, additional_bytes: usize) -> Result<()> {
        // Count per-entry `BTreeMap` + `WriteOp`/`Row` heap overhead, `own_keys` `HashMap`
        // bucket overhead, and auxiliary transaction state (`delete_preimages_bytes`, `key_refs_bytes`,
        // `TxnIndexes`, `undo_bytes`) alongside encoded payload bytes so the spill trigger and
        // `MemoryManager` reservation reflect actual RAM without over-splitting into tiny runs.
        const WRITE_ENTRY_OVERHEAD: usize = 96;
        const OWN_KEY_ENTRY_OVERHEAD: usize = 32;
        const CHARGE_QUANTUM: usize = 16 * 1024;

        // Register lazily on first write so read-only and idle transactions never hoard
        // `TxnSpill` fair_budget (`ADR-0113`).
        if self.state.spill_consumer.is_none() {
            self.state.spill_consumer = Some(
                self.engine
                    .lsm_env
                    .memory
                    .register_consumer(rizzdb_core::MemoryClass::TxnSpill),
            );
        }

        let own_key_entries: usize = self.state.own_keys.values().map(FxMap::len).sum();
        let spillable_heap = self
            .state
            .writes_bytes
            .saturating_add(
                self.state
                    .overlay
                    .mem_len()
                    .saturating_mul(WRITE_ENTRY_OVERHEAD),
            )
            .saturating_add(own_key_entries.saturating_mul(OWN_KEY_ENTRY_OVERHEAD))
            .saturating_add(self.state.delete_preimages_bytes);
        let undo_vec_bytes = if self.state.undo.is_empty() {
            0
        } else {
            self.state
                .undo
                .capacity()
                .saturating_mul(std::mem::size_of::<UndoEntry>())
        };
        let non_spillable_aux = self
            .state
            .key_refs_bytes
            .saturating_add(self.state.indexes.approx_bytes())
            .saturating_add(self.state.undo_bytes)
            .saturating_add(undo_vec_bytes);
        let approx_heap = spillable_heap.saturating_add(non_spillable_aux);
        let projected_total = approx_heap
            .saturating_add(additional_bytes)
            .saturating_add(WRITE_ENTRY_OVERHEAD);
        let projected_spillable = spillable_heap
            .saturating_add(additional_bytes)
            .saturating_add(WRITE_ENTRY_OVERHEAD);
        let spill_threshold = self.effective_spill_bytes();

        // Reserve space for `projected_total` before mutating the write set. Batch small
        // increments into `CHARGE_QUANTUM` chunks so hot-path row writes avoid per-row CAS loops
        // while staying strictly bounded within `fair_budget` and `TxnSpill` share (`ADR-0113`).
        let mut need_spill = projected_spillable >= spill_threshold;
        if !need_spill {
            let held = self.state.write_mem_guard.bytes() as usize;
            if projected_total > held {
                let quantum = CHARGE_QUANTUM.min(spill_threshold.max(1));
                let target =
                    projected_total.saturating_add(quantum.saturating_sub(1)) / quantum * quantum;
                let desired = target.min(spill_threshold.max(projected_total)) as u64;
                if !self.state.write_mem_guard.try_resize(desired)
                    && !self
                        .state
                        .write_mem_guard
                        .try_resize(projected_total as u64)
                {
                    need_spill = true;
                }
            } else if held.saturating_sub(projected_total) >= CHARGE_QUANTUM {
                let _ = self
                    .state
                    .write_mem_guard
                    .try_resize(projected_total as u64);
            }
        }

        if !need_spill {
            return Ok(());
        }

        if self.state.overlay.mem_is_empty() || self.has_staged_ddl() {
            // Nothing in memory to spill (or staged DDL forbids spilling): try exact growth and
            // fail cleanly with `MemoryBudgetExceeded` if the class or global budget is exhausted.
            if self
                .state
                .write_mem_guard
                .try_resize(projected_total as u64)
            {
                return Ok(());
            }
            let delta = (projected_total as u64).saturating_sub(self.state.write_mem_guard.bytes());
            return Err(self.state.write_mem_guard.budget_exceeded_error(delta));
        }

        if !self.state.savepoints.is_empty() {
            self.spill_with_savepoints()?;
        } else {
            let pool = Arc::clone(self.engine.lsm_env.files.pool());
            let txn_id = self.txn_id;
            self.state
                .overlay
                .spill_mem(pool, txn_id, &mut self.state.own_keys)?;
            self.clear_delete_preimages();
            self.state.writes_bytes = 31;
        }

        let post_spill_aux = self
            .state
            .key_refs_bytes
            .saturating_add(self.state.indexes.approx_bytes())
            .saturating_add(self.state.undo_bytes);
        let post_spill_projected = post_spill_aux
            .saturating_add(31)
            .saturating_add(additional_bytes)
            .saturating_add(WRITE_ENTRY_OVERHEAD);
        // Resize directly without prematurely releasing owned headroom (avoids TOCTOU starvation
        // from concurrent writers and spurious failure under simulated OOM when shrinking).
        if !self
            .state
            .write_mem_guard
            .try_resize(post_spill_projected as u64)
        {
            self.state.write_mem_guard.shrink(
                self.state
                    .write_mem_guard
                    .bytes()
                    .saturating_sub(post_spill_aux as u64),
            );
            let delta =
                (post_spill_projected as u64).saturating_sub(self.state.write_mem_guard.bytes());
            return Err(self.state.write_mem_guard.budget_exceeded_error(delta));
        }
        Ok(())
    }

    /// Spills in-memory writes/own_keys while one or more savepoints are open (`ADR-0081`).
    ///
    /// Already-pinned savepoints keep their run watermarks untouched and spill only the current
    /// level above the topmost savepoint. Any unpinned savepoints are split backward via
    /// `self.state.undo` into per-level runs without mutating `self` until every spill file succeeds.
    fn spill_with_savepoints(&mut self) -> Result<()> {
        let first_unpinned = self
            .state
            .savepoints
            .iter()
            .position(|m| !m.pinned_to_spill)
            .unwrap_or(self.state.savepoints.len());

        if first_unpinned == self.state.savepoints.len() {
            let top = *self.state.savepoints.last().expect("savepoints non-empty");
            let pool = Arc::clone(self.engine.lsm_env.files.pool());
            let txn_id = self.txn_id;
            self.state.overlay.spill_mem_above(
                pool,
                txn_id,
                &mut self.state.own_keys,
                top.spilled_write_runs,
                top.spilled_key_runs,
            )?;
            self.clear_delete_preimages();
            self.state.writes_bytes = 31;
            // All savepoints are pinned to spill runs: drop every Write/OwnKey undo entry
            // (including cancelled keyless insert+delete pairs between earlier pinned savepoints)
            // while keeping KeyRefAdded and Ddl entries intact with exact `undo_bytes`.
            let mut new_undo = Vec::with_capacity(self.state.undo.len());
            let mut next_sp = 0usize;
            let mut retained_undo_bytes = 0usize;
            for (old_idx, entry) in self.state.undo.drain(..).enumerate() {
                while next_sp < self.state.savepoints.len()
                    && self.state.savepoints[next_sp].undo_len == old_idx
                {
                    let mark = &mut self.state.savepoints[next_sp];
                    mark.undo_len = new_undo.len();
                    mark.undo_bytes = retained_undo_bytes;
                    next_sp += 1;
                }
                match entry {
                    UndoEntry::Write { .. } | UndoEntry::OwnKey { .. } => {}
                    UndoEntry::KeyRefAdded(kr) => {
                        retained_undo_bytes =
                            retained_undo_bytes.saturating_add(Self::key_ref_entry_bytes(&kr.2));
                        new_undo.push(UndoEntry::KeyRefAdded(kr));
                    }
                    other => new_undo.push(other),
                }
            }
            while next_sp < self.state.savepoints.len() {
                let mark = &mut self.state.savepoints[next_sp];
                mark.undo_len = new_undo.len();
                mark.undo_bytes = retained_undo_bytes;
                next_sp += 1;
            }
            self.state.undo = new_undo;
            self.state.undo_bytes = retained_undo_bytes;
            return Ok(());
        }

        type OwnKeysMap = FxMap<TableId, FxMap<Key, (u32, RowId)>>;
        type KeyEndEntry = ((TableId, Key), Option<(u32, RowId)>);
        let k = self.state.savepoints.len();
        let m = k - first_unpinned;
        let mut cur_writes = self.state.overlay.clone_mem();
        let mut cur_keys = self.state.own_keys.clone();
        let mut level_writes: Vec<BTreeMap<(TableId, RowId), WriteOp>> =
            (0..=m).map(|_| BTreeMap::new()).collect();
        let mut level_keys: Vec<OwnKeysMap> = (0..=m).map(|_| FxMap::new()).collect();

        for j in (1..=m).rev() {
            let sp_idx = first_unpinned + j - 1;
            let start_undo = self.state.savepoints[sp_idx].undo_len;
            let end_undo = if sp_idx + 1 < k {
                self.state.savepoints[sp_idx + 1].undo_len
            } else {
                self.state.undo.len()
            };
            let mut touched_writes: std::collections::BTreeSet<(TableId, RowId)> =
                std::collections::BTreeSet::new();
            let mut touched_keys: std::collections::BTreeSet<(TableId, Key)> =
                std::collections::BTreeSet::new();
            for entry in &self.state.undo[start_undo..end_undo] {
                match entry {
                    UndoEntry::Write { table, id, .. } => {
                        touched_writes.insert((*table, *id));
                    }
                    UndoEntry::OwnKey { table, key, .. } => {
                        touched_keys.insert((*table, key.clone()));
                    }
                    UndoEntry::KeyRefAdded(_) | UndoEntry::Ddl(_) => {}
                }
            }
            let end_writes: Vec<((TableId, RowId), Option<WriteOp>)> = touched_writes
                .iter()
                .map(|&key| (key, cur_writes.get(&key).cloned()))
                .collect();
            let end_keys: Vec<KeyEndEntry> = touched_keys
                .iter()
                .map(|(t, key)| {
                    (
                        (*t, key.clone()),
                        cur_keys.get(t).and_then(|m| m.get(key)).copied(),
                    )
                })
                .collect();

            for entry in self.state.undo[start_undo..end_undo].iter().rev() {
                match entry {
                    UndoEntry::Write { table, id, prev } => match prev {
                        Some(op) => {
                            cur_writes.insert((*table, *id), op.clone());
                        }
                        None => {
                            cur_writes.remove(&(*table, *id));
                        }
                    },
                    UndoEntry::OwnKey { table, key, prev } => match prev {
                        Some(val) => {
                            cur_keys
                                .entry(*table)
                                .or_default()
                                .insert(key.clone(), *val);
                        }
                        None => {
                            if let Some(keys) = cur_keys.get_mut(table) {
                                keys.remove(key);
                                if keys.is_empty() {
                                    cur_keys.remove(table);
                                }
                            }
                        }
                    },
                    UndoEntry::KeyRefAdded(_) | UndoEntry::Ddl(_) => {}
                }
            }

            for ((t, id), end_val) in end_writes {
                match end_val {
                    Some(op) => {
                        level_writes[j].insert((t, id), op);
                    }
                    None => {
                        let existed_before = cur_writes.contains_key(&(t, id))
                            || self.state.overlay.spilled_has_active_checked(t, id)?;
                        if existed_before {
                            level_writes[j].insert((t, id), WriteOp::Cancelled);
                        }
                    }
                }
            }
            for ((t, key), end_val) in end_keys {
                match end_val {
                    Some(val) => {
                        level_keys[j].entry(t).or_default().insert(key, val);
                    }
                    None => {
                        let before_val =
                            if let Some(v) = cur_keys.get(&t).and_then(|m| m.get(&key)).copied() {
                                Some(v)
                            } else {
                                self.state
                                    .overlay
                                    .spilled_get_own_key(t, &key)?
                                    .filter(|(c, _)| *c > 0)
                            };
                        if let Some((_, rid)) = before_val {
                            level_keys[j].entry(t).or_default().insert(key, (0, rid));
                        }
                    }
                }
            }
        }
        level_writes[0] = cur_writes;
        level_keys[0] = cur_keys;

        let had_spilled = self.state.overlay.is_spilled();
        let pool = Arc::clone(self.engine.lsm_env.files.pool());
        let txn_id = self.txn_id;
        let spilled = self.state.overlay.ensure_spilled(pool, txn_id);
        let orig_w = spilled.write_run_count();
        let orig_k = spilled.key_run_count();
        let mut new_marks: Vec<(usize, usize)> = Vec::with_capacity(m.min(1024));

        for b in 0..=m {
            if let Err(e) = spilled.spill_no_compact(&mut level_writes[b], &mut level_keys[b]) {
                spilled.truncate_to(orig_w, orig_k);
                if !had_spilled {
                    self.state.overlay.clear_spilled_if_empty();
                }
                return Err(e);
            }
            if b < m {
                new_marks.push((spilled.write_run_count(), spilled.key_run_count()));
            }
        }
        if let Some(&(min_w, min_k)) = new_marks.last() {
            spilled.compact_above(min_w, min_k);
        }

        // All level runs succeeded: clear in-memory maps and compact undo/savepoint marks.
        self.state.overlay.clear_mem();
        self.state.own_keys.clear();
        self.clear_delete_preimages();
        self.state.writes_bytes = 31;

        let mut new_undo = Vec::with_capacity(self.state.undo.len());
        let mut next_sp = 0usize;
        let mut retained_undo_bytes = 0usize;
        for (old_idx, entry) in self.state.undo.drain(..).enumerate() {
            while next_sp < self.state.savepoints.len()
                && self.state.savepoints[next_sp].undo_len == old_idx
            {
                let mark = &mut self.state.savepoints[next_sp];
                mark.undo_len = new_undo.len();
                mark.undo_bytes = retained_undo_bytes;
                if next_sp >= first_unpinned {
                    let (wr, kr) = new_marks[next_sp - first_unpinned];
                    mark.writes_bytes = 31;
                    mark.spilled_write_runs = wr;
                    mark.spilled_key_runs = kr;
                    mark.pinned_to_spill = true;
                }
                next_sp += 1;
            }
            match entry {
                UndoEntry::Write { .. } | UndoEntry::OwnKey { .. } => {}
                UndoEntry::KeyRefAdded(kr) => {
                    retained_undo_bytes =
                        retained_undo_bytes.saturating_add(Self::key_ref_entry_bytes(&kr.2));
                    new_undo.push(UndoEntry::KeyRefAdded(kr));
                }
                other => new_undo.push(other),
            }
        }
        while next_sp < self.state.savepoints.len() {
            let mark = &mut self.state.savepoints[next_sp];
            mark.undo_len = new_undo.len();
            mark.undo_bytes = retained_undo_bytes;
            if next_sp >= first_unpinned {
                let (wr, kr) = new_marks[next_sp - first_unpinned];
                mark.writes_bytes = 31;
                mark.spilled_write_runs = wr;
                mark.spilled_key_runs = kr;
                mark.pinned_to_spill = true;
            }
            next_sp += 1;
        }
        self.state.undo = new_undo;
        self.state.undo_bytes = retained_undo_bytes;
        Ok(())
    }

    /// Overlays committed rows for `table` with both in-memory writes and any spilled runs.
    pub(super) fn overlay_table(
        &self,
        committed: Vec<(RowId, Row)>,
        table: TableId,
        keep: impl Fn(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        if !self.state.overlay.has_table(table) {
            return Ok(committed);
        }
        let mut rows: BTreeMap<RowId, Row> = committed.into_iter().collect();
        let mut iter = self.state.overlay.table_iter(table)?;
        while let Some((id, op)) = iter.next_entry()? {
            rows.remove(&id);
            match op.into_owned() {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)
                    if keep(&row) =>
                {
                    rows.insert(id, row);
                }
                _ => {}
            }
        }
        Ok(rows.into_iter().collect())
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

    /// `Error::ReadOnlyTransaction` for a read-only transaction: checked before anything else
    /// by every write, which then buffers nothing.
    fn writable(&self) -> Result<()> {
        match self.kind {
            TxnKind::ReadWrite => Ok(()),
            TxnKind::ReadOnly => Err(Error::ReadOnlyTransaction),
        }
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
        rizzdb_sync::sync::engine_lock(&self.state.row_locks)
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

/// Opaque handle to a [`Txn`] savepoint ($O(1)$ creation and release, $O(\Delta)$ rollback).
#[derive(Debug)]
pub struct TxnSavepoint {
    txn_id: TxnId,
    generation: u64,
    depth: usize,
}

impl<'e> Txn<'e> {
    /// Captures an $O(1)$ savepoint mark in the transaction's incremental undo log so a failing
    /// statement or `ROLLBACK TO SAVEPOINT` can unwind only the mutations performed since the
    /// savepoint. Marks the transaction snapshot as used immediately so a subsequent lock-wait
    /// conflict cannot replace the transaction state even after `RELEASE SAVEPOINT`.
    pub fn savepoint(&mut self) -> TxnSavepoint {
        self.mark_snapshot_used();
        let depth = self.state.savepoints.len();
        let generation = self.state.next_savepoint_gen;
        self.state.next_savepoint_gen += 1;
        let (spilled_write_runs, spilled_key_runs) = self
            .state
            .overlay
            .spilled_ref()
            .map_or((0, 0), |s| (s.write_run_count(), s.key_run_count()));
        // Maintain the monotonic prefix invariant: a savepoint is pinned only if every outer
        // savepoint is also pinned and no uncommitted writes/keys currently sit in memory.
        let parent_pinned = self
            .state
            .savepoints
            .last()
            .is_none_or(|m| m.pinned_to_spill);
        let pinned_to_spill =
            parent_pinned && self.state.overlay.mem_is_empty() && self.state.own_keys.is_empty();
        self.state.savepoints.push(SavepointMark {
            generation,
            undo_len: self.state.undo.len(),
            undo_bytes: self.state.undo_bytes,
            index_undo_len: self.state.indexes.undo_len(),
            writes_bytes: self.state.writes_bytes,
            total_write_bytes: self.state.total_write_bytes,
            spilled_write_runs,
            spilled_key_runs,
            pinned_to_spill,
            blobs: self.staged_blob_mark(),
        });
        TxnSavepoint {
            txn_id: self.txn_id,
            generation,
            depth,
        }
    }

    /// Releases `sp` and any inner savepoints established after it, keeping their writes in the
    /// active transaction and discarding undo history once no savepoints remain open.
    pub fn release_savepoint(&mut self, sp: TxnSavepoint) {
        if sp.txn_id == self.txn_id
            && self
                .state
                .savepoints
                .get(sp.depth)
                .is_some_and(|m| m.generation == sp.generation)
        {
            self.state.savepoints.truncate(sp.depth);
            if let Some(spilled) = self.state.overlay.spilled_mut() {
                let (min_w, min_k) = self
                    .state
                    .savepoints
                    .last()
                    .map_or((0, 0), |m| (m.spilled_write_runs, m.spilled_key_runs));
                spilled.compact_above(min_w, min_k);
            }
            if self.state.savepoints.is_empty() {
                self.clear_undo();
            } else if self.state.undo_bytes > rizzdb_log::wal::MAX_RECORD {
                self.compact_top_undo();
            }
        }
    }

    /// Restores the transaction's uncommitted write state to a previously captured [`TxnSavepoint`]
    /// in $O(\Delta)$ time proportional only to mutations since the savepoint.
    pub fn rollback_to(&mut self, sp: TxnSavepoint) {
        assert!(
            sp.txn_id == self.txn_id
                && self
                    .state
                    .savepoints
                    .get(sp.depth)
                    .is_some_and(|m| m.generation == sp.generation),
            "engine bug: rollback_to called with an invalid, foreign, or already-released savepoint"
        );
        let mark = self.state.savepoints[sp.depth];
        self.state.savepoints.truncate(sp.depth);
        while self.state.undo.len() > mark.undo_len {
            match self.state.undo.pop().expect("len > undo_len") {
                UndoEntry::Write { table, id, prev } => {
                    if !mark.pinned_to_spill {
                        match prev {
                            Some(op) => {
                                self.state.overlay.insert_mem(table, id, op);
                            }
                            None => {
                                self.state.overlay.remove_mem(table, id);
                            }
                        }
                    }
                }
                UndoEntry::OwnKey { table, key, prev } => {
                    if !mark.pinned_to_spill {
                        match prev {
                            Some(val) => {
                                self.state
                                    .own_keys
                                    .entry(table)
                                    .or_default()
                                    .insert(key, val);
                            }
                            None => {
                                if let Some(keys) = self.state.own_keys.get_mut(&table) {
                                    keys.remove(&key);
                                    if keys.is_empty() {
                                        self.state.own_keys.remove(&table);
                                    }
                                }
                            }
                        }
                    }
                }
                UndoEntry::KeyRefAdded(entry) => {
                    let key_id = (entry.0, entry.1);
                    if self.state.key_refs.remove(&entry) {
                        self.state.key_refs_bytes = self
                            .state
                            .key_refs_bytes
                            .saturating_sub(Self::key_ref_entry_bytes(&entry.2));
                        if let Some(cnt) = self.state.key_ref_counts.get_mut(&key_id) {
                            *cnt = cnt.saturating_sub(1);
                        }
                    }
                }
                UndoEntry::Ddl(ddl_mark) => {
                    self.rollback_ddl_to(ddl_mark);
                }
            }
        }
        if mark.pinned_to_spill {
            self.state.overlay.clear_mem();
            self.state.own_keys.clear();
            if let Some(spilled) = self.state.overlay.spilled_mut() {
                spilled.truncate_to(mark.spilled_write_runs, mark.spilled_key_runs);
            }
            self.state.overlay.clear_spilled_if_empty();
        }
        self.clear_delete_preimages();
        self.state.undo_bytes = mark.undo_bytes;
        self.state.writes_bytes = mark.writes_bytes;
        self.state.total_write_bytes = mark.total_write_bytes;
        self.rollback_staged_blobs(mark.blobs);
        self.state.indexes.rollback_to(mark.index_undo_len);
        if self.state.savepoints.is_empty() {
            self.clear_undo();
        }
        if self.state.overlay.is_empty()
            && self.state.key_refs.is_empty()
            && self.state.indexes.approx_bytes() == 0
            && !self.has_staged_ddl()
        {
            self.state.write_mem_guard.clear();
            self.state.spill_consumer = None;
        } else {
            let post_heap = self.current_tracked_write_heap() as u64;
            let cur = self.state.write_mem_guard.bytes();
            if post_heap < cur {
                self.state.write_mem_guard.shrink(cur - post_heap);
            }
        }
    }

    fn clear_undo(&mut self) {
        self.state.undo.clear();
        self.state.undo_bytes = 0;
        self.state.indexes.clear_undo();
        if self.state.undo.capacity() > 4096 {
            self.state.undo.shrink_to(4096);
        }
    }

    /// Compacts the topmost savepoint's undo tail (`self.state.undo[top.undo_len..]`), keeping only the
    /// earliest pre-image per `(table, id)` and `(table, key)` so repeated overwrites under a
    /// long-lived savepoint stay bounded in memory.
    pub(crate) fn compact_top_undo(&mut self) {
        let Some(&top) = self.state.savepoints.last() else {
            return;
        };
        let tail = self.state.undo.split_off(top.undo_len);
        let mut seen_writes: rizzdb_core::FxSet<(TableId, RowId)> = rizzdb_core::FxSet::new();
        let mut seen_keys: rizzdb_core::FxSet<(TableId, Key)> = rizzdb_core::FxSet::new();
        let mut tail_bytes = 0usize;
        for entry in tail {
            match entry {
                UndoEntry::Write { table, id, prev } => {
                    if seen_writes.insert((table, id)) {
                        if prev.is_none() && !self.state.overlay.mem_contains(table, id) {
                            continue;
                        }
                        if let Some(op) = &prev {
                            tail_bytes =
                                tail_bytes.saturating_add(write::estimate_write_op_bytes(op));
                        }
                        self.state.undo.push(UndoEntry::Write { table, id, prev });
                    }
                }
                UndoEntry::OwnKey { table, key, prev } => {
                    if seen_keys.insert((table, key.clone())) {
                        if prev.is_none()
                            && !self
                                .state
                                .own_keys
                                .get(&table)
                                .is_some_and(|keys| keys.contains_key(&key))
                        {
                            continue;
                        }
                        self.state.undo.push(UndoEntry::OwnKey { table, key, prev });
                    }
                }
                UndoEntry::KeyRefAdded(key_ref) => {
                    tail_bytes = tail_bytes.saturating_add(Self::key_ref_entry_bytes(&key_ref.2));
                    self.state.undo.push(UndoEntry::KeyRefAdded(key_ref));
                }
                UndoEntry::Ddl(ddl_mark) => {
                    self.state.undo.push(UndoEntry::Ddl(ddl_mark));
                }
            }
        }
        self.state.undo_bytes = top.undo_bytes.saturating_add(tail_bytes);
        self.state.indexes.compact_undo_from(top.index_undo_len);
    }
}

impl<'e> Txn<'e> {
    /// Whether the transaction has buffered or spilled writes (its reads are overlaid).
    pub fn has_writes(&self) -> bool {
        self.has_any_writes()
    }

    /// Resolves an index name in the transaction's effective catalog.
    pub fn index(&self, name: &str) -> Option<rizzdb_core::IndexId> {
        self.catalog_view()
            .catalog
            .index_by_name(self.effective_catalog_version(), name)
    }

    /// The table's definition in the transaction's effective catalog.
    pub(crate) fn table_def_unguarded(&self, t: TableId) -> Result<Arc<rizzdb_core::TableDef>> {
        self.catalog_view()
            .catalog
            .table_def_shared(self.effective_catalog_version(), t)
            .cloned()
    }

    /// The table's indexes in the transaction's effective catalog (not dropped there), in id order.
    pub fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        let store = self.catalog_view();
        let version = self.effective_catalog_version();
        store
            .catalog
            .indexes
            .iter()
            .filter(|e| e.version <= version && e.def.table == t)
            .filter(|e| !store.catalog.index_dropped(version, e.def.id))
            .map(|e| e.def.clone())
            .collect()
    }

    /// The table's unique ordered indexes in the transaction's effective catalog that are neither
    /// dropped nor durably failed (`IndexFailed`), in id order.
    pub fn active_unique_indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        self.catalog_view()
            .catalog
            .ordered_indexes_of(self.effective_catalog_version(), t)
            .into_iter()
            .filter(|ix| ix.is_unique())
            .cloned()
            .collect()
    }

    /// Like [`Self::active_unique_indexes_of`], additionally requiring each index build to have
    /// reached `IndexReady` in this transaction's catalog snapshot (or be a staged unique index),
    /// so foreign-key DDL cannot bind to an unready unique index that may fail and auto-drop.
    pub fn ready_unique_indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        self.active_unique_indexes_of(t)
            .into_iter()
            .filter(|ix| {
                (!self.is_staged_index(ix.id) && store.catalog.index_ready(ver, ix.id).is_some())
                    || self
                        .state
                        .staged_ddl
                        .as_ref()
                        .is_some_and(|s| s.is_staged_unique_index(ix.id))
            })
            .collect()
    }

    /// All live (not dropped) tables in the transaction's effective catalog, in `TableId` order.
    pub fn live_tables(&self) -> Vec<rizzdb_core::TableDef> {
        self.catalog_view()
            .catalog
            .live_tables(self.effective_catalog_version())
            .into_iter()
            .cloned()
            .collect()
    }

    /// Resolves a live persisted SQL view by name (ASCII case-insensitive) in the transaction's
    /// effective catalog.
    pub fn view(&self, name: &str) -> Option<Arc<rizzdb_core::ViewDef>> {
        self.catalog_view()
            .catalog
            .view_by_name(self.effective_catalog_version(), name)
            .cloned()
    }

    /// All live (not dropped) persisted SQL views in the transaction's effective catalog.
    pub fn live_views(&self) -> Vec<Arc<rizzdb_core::ViewDef>> {
        self.catalog_view()
            .catalog
            .live_views(self.effective_catalog_version())
    }

    /// Whether schema `name` (ASCII case-insensitive; `"public"` is always present) exists in
    /// the transaction's effective catalog.
    pub fn schema_exists(&self, name: &str) -> bool {
        self.catalog_view()
            .catalog
            .schema_exists(self.effective_catalog_version(), name)
    }

    /// All live user-created schema names (excluding implicit `"public"`) in the transaction's
    /// effective catalog.
    pub fn live_schemas(&self) -> Vec<String> {
        self.catalog_view()
            .catalog
            .live_schemas(self.effective_catalog_version())
    }

    /// Resolves a live persisted SQL sequence by canonical key (ASCII case-insensitive) in the
    /// transaction's effective catalog, reflecting any uncommitted advances in this transaction.
    pub fn sequence_def(&self, name: &str) -> Option<Arc<rizzdb_core::SequenceDef>> {
        let base = self
            .catalog_view()
            .catalog
            .sequence_by_name(self.effective_catalog_version(), name)
            .cloned()?;
        let key = name.to_ascii_lowercase();
        if let Some(s) = self.state.staged_ddl.as_deref()
            && let Ok(guard) = s.staged_seq_overrides.lock()
            && let Some(def) = guard.get(&key)
        {
            return Some(Arc::new(def.clone()));
        }
        Some(base)
    }

    /// Resolves `bare` within a single `schema` across tables, views, and sequences (shared
    /// per-schema namespace).
    pub fn resolve_catalog_object_in_schema(
        &self,
        schema: &str,
        bare: &str,
    ) -> Option<ResolvedCatalogObject> {
        let key = rizzdb_core::make_schema_key(schema, bare);
        let schema_lower = schema.to_ascii_lowercase();
        if let Ok(id) = self.table(&key) {
            return Some(ResolvedCatalogObject::Table {
                id,
                schema: schema_lower,
            });
        }
        if let Some(def) = self.view(&key) {
            return Some(ResolvedCatalogObject::View {
                def,
                schema: schema_lower,
            });
        }
        if let Some(seq) = self.sequence_def(&key) {
            return Some(ResolvedCatalogObject::Sequence {
                name: seq.name.clone(),
                schema: schema_lower,
            });
        }
        None
    }

    /// Resolves a qualified or unqualified catalog object name schema-first across `search_path`
    /// (expanding `"$user"` to `"rizzdb"` and skipping non-existent schemas). Tables, views, and
    /// sequences are checked together per schema so an object in an earlier schema shadows
    /// objects of any kind in later schemas.
    pub fn resolve_catalog_object(
        &self,
        raw: &str,
        search_path: &[String],
    ) -> Option<ResolvedCatalogObject> {
        let (sch, bare) = rizzdb_core::parse_qualified_ident(raw);
        if let Some(sch) = sch {
            return self.resolve_catalog_object_in_schema(&sch, &bare);
        }
        for entry in search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.schema_exists(sch) {
                continue;
            }
            if let Some(obj) = self.resolve_catalog_object_in_schema(sch, &bare) {
                return Some(obj);
            }
        }
        None
    }

    /// All live (not dropped) persisted SQL sequences in the transaction's effective catalog.
    pub fn live_sequences(&self) -> Vec<Arc<rizzdb_core::SequenceDef>> {
        let mut seqs = self
            .catalog_view()
            .catalog
            .live_sequences(self.effective_catalog_version());
        if let Some(s) = self.state.staged_ddl.as_deref()
            && let Ok(guard) = s.staged_seq_overrides.lock()
            && !guard.is_empty()
        {
            for seq in &mut seqs {
                if let Some(updated) = guard.get(&seq.name.to_ascii_lowercase()) {
                    *seq = Arc::new(updated.clone());
                }
            }
        }
        seqs
    }

    /// Advances sequence `name` (`nextval`). For uncommitted sequences staged in this transaction,
    /// advances in the transaction's overlay; for committed sequences, commits durably outside
    /// this transaction so rolled-back transactions keep the sequence advanced (PostgreSQL
    /// non-transactional `nextval` semantics).
    pub fn advance_sequence(&self, name: &str) -> Result<i64> {
        self.enter()?;
        self.mutate_sequence(name, rizzdb_core::SequenceDef::advance)
    }

    /// Sets sequence `name` to `(value, is_called)` (`setval`). Uses the same transactional /
    /// non-transactional split as [`Self::advance_sequence`].
    pub fn set_sequence_value(&self, name: &str, value: i64, is_called: bool) -> Result<i64> {
        self.enter()?;
        self.mutate_sequence(name, |def| def.set_value(value, is_called))
    }

    fn mutate_sequence(
        &self,
        name: &str,
        mutate: impl FnOnce(&mut rizzdb_core::SequenceDef) -> Result<i64>,
    ) -> Result<i64> {
        let key = name.to_ascii_lowercase();
        if let Some(s) = self.state.staged_ddl.as_deref() {
            let staged_touched = s.ops.iter().any(|op| match op {
                rizzdb_log::CatalogChange::CreateSequence(d)
                | rizzdb_log::CatalogChange::AlterSequence(d) => d.name.eq_ignore_ascii_case(&key),
                rizzdb_log::CatalogChange::DropSequence { name: n } => n.eq_ignore_ascii_case(&key),
                _ => false,
            });
            if staged_touched {
                let mut guard = s
                    .staged_seq_overrides
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut def = if let Some(d) = guard.get(&key) {
                    d.clone()
                } else {
                    let cur = s
                        .overlay
                        .catalog
                        .sequence_by_name(s.version, name)
                        .ok_or_else(|| Error::UnknownTableName {
                            name: name.to_owned(),
                        })?;
                    (**cur).clone()
                };
                let val = mutate(&mut def)?;
                guard.insert(key, def);
                return Ok(val);
            }
        }
        // Validate visibility in current snapshot before advancing live sequence.
        if self.sequence_def(name).is_none() {
            return Err(Error::UnknownTableName {
                name: name.to_owned(),
            });
        }
        self.engine.mutate_sequence_durable(name, mutate)
    }

    /// Returns a `'static + Send + Sync` handle capable of executing `nextval` and `setval`
    /// against this transaction's effective catalog (handling both committed sequences
    /// non-transactionally and uncommitted sequences staged in this transaction).
    pub fn sequence_accessor(&self) -> SequenceAccessor {
        let staged = self.state.staged_ddl.as_deref().map(|s| {
            let mut staged_defs = std::collections::BTreeMap::new();
            let mut staged_drops = std::collections::BTreeSet::new();
            for op in &s.ops {
                match op {
                    rizzdb_log::CatalogChange::CreateSequence(d)
                    | rizzdb_log::CatalogChange::AlterSequence(d) => {
                        let k = d.name.to_ascii_lowercase();
                        staged_drops.remove(&k);
                        staged_defs.insert(k, d.clone());
                    }
                    rizzdb_log::CatalogChange::DropSequence { name } => {
                        let k = name.to_ascii_lowercase();
                        staged_defs.remove(&k);
                        staged_drops.insert(k);
                    }
                    _ => {}
                }
            }
            StagedSeqAccessor {
                staged_defs,
                staged_drops,
                overrides: std::sync::Arc::clone(&s.staged_seq_overrides),
            }
        });
        SequenceAccessor {
            engine: self.engine.tasks.weak.clone(),
            visible_sequences: self
                .live_sequences()
                .into_iter()
                .map(|s| s.name.to_ascii_lowercase())
                .collect(),
            staged,
        }
    }

    /// Whether any live table in the transaction's effective catalog passes `f`, without
    /// copying the definitions.
    pub fn any_live_table(&self, f: impl FnMut(&rizzdb_core::TableDef) -> bool) -> bool {
        self.catalog_view()
            .catalog
            .live_tables(self.effective_catalog_version())
            .into_iter()
            .any(f)
    }

    /// Resolves a table name in the transaction's effective catalog.
    fn table_unguarded(&self, name: &str) -> Result<TableId> {
        self.catalog_view()
            .catalog
            .table_by_name(self.effective_catalog_version(), name)
    }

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
        self.statement.get().map_or_else(Default::default, |slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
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
    pub(crate) fn guarded<R>(
        &self,
        table: Option<TableId>,
        f: impl FnOnce() -> Result<R>,
    ) -> Result<R> {
        self.enter()?;
        // ADR-0024 decision 3: the coverage upper bound is `visible_ts`, which only rises; a
        // snapshot is never above it (it is a loaded `visible_ts` or a pin below one).
        debug_assert!(
            self.snapshot.read_ts <= self.engine.visible_ts(),
            "a read at {} above visible_ts",
            self.snapshot.read_ts
        );
        let result = f();
        let lower = match table {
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
        Err(Error::StorageCorrupted {
            file: "index".to_owned(),
            offset: 0,
            reason: format!(
                "index references row {id:?} not visible at {}",
                self.snapshot.read_ts
            ),
        })
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::clock::{Clock, MonoTime, SimClock};
    use crate::conflict::ConflictTable;
    use crate::reference::RefAuthority;
    use crate::registry::SnapshotRegistry;
    use crate::table::Gc;
    use rizzdb_core::{ColumnDef, ConflictTarget, DataType, TableDef};
    use rizzdb_log::{MutationOp, RowMutation};
    use rizzdb_sync::sync::{AtomicU64, Mutex};
    use std::time::Duration;

    const T: TableId = TableId::ZERO;
    const LIMIT: Duration = Duration::from_secs(1);

    fn model(f: impl Fn() + Sync + Send + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(f);
    }

    fn id(i: u64) -> RowId {
        RowId::new(i)
    }

    fn put(i: u64, v: i64) -> RowMutation {
        RowMutation {
            table: T,
            row_id: id(i),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(i64::try_from(i).unwrap()),
                Value::Int64(v),
            ])),
        }
    }

    /// Rows 0 and 1 inserted at 2 (`v = 0`) and updated at 3 (`v = 3`): two versions each.
    fn two_version_rows() -> std::sync::Arc<RefAuthority> {
        let col = |name: &str| ColumnDef {
            name: name.to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        let def = TableDef {
            id: T,
            name: "t".to_owned(),
            columns: vec![col("k"), col("v")],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(rizzdb_core::IndexId::ZERO),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let a = RefAuthority::new(def, Timestamp::new(1), 2, std::sync::Arc::default());
        a.apply_rows(Timestamp::new(2), &[&put(0, 0), &put(1, 0)]);
        a.apply_rows(Timestamp::new(3), &[&put(0, 3), &put(1, 3)]);
        std::sync::Arc::new(a)
    }

    /// A reader (enter, chunked authority read of two-version rows at 2, leave) against GC
    /// (exclude the pin, compute the horizon, prune): the reader returns the exact snapshot or
    /// `SnapshotTooOld`, never pruned data. Fails if
    /// the leave check is removed (checked by hand).
    #[test]
    fn loom_excluded_reader_never_returns_pruned_data() {
        model(|| {
            let clock = SimClock::new();
            let authority = two_version_rows();
            let visible = Arc::new(AtomicU64::new(2));
            let r = SnapshotRegistry::new();
            let pin = Arc::new(SnapshotRegistry::pin_current(
                &r,
                &visible,
                PinKind::ReadOnly,
                &*clock,
            ));
            visible.store(3, Ordering::Release);
            let (a, v, r2, p) = (authority.clone(), visible.clone(), r.clone(), pin.clone());
            let gc = loom::thread::spawn(move || {
                r2.exclude(&p, &v);
                let h = r2.horizons(&v, MonoTime(0), Duration::MAX);
                // Incremental GC: one change-list entry per step.
                while a.prune(h.version, 1).more {}
            });
            let read = || -> Result<Vec<(RowId, Row)>> {
                pin.check_live()?; // enter
                let rows = crate::table::read_all(&*authority, Timestamp::new(2), 1)?;
                pin.check_live()?; // leave
                Ok(rows)
            };
            match read() {
                Ok(rows) => {
                    let expected: Vec<(RowId, Row)> = (0..2)
                        .map(|i| {
                            (
                                id(i),
                                Row::new(vec![
                                    Value::Int64(i64::try_from(i).unwrap()),
                                    Value::Int64(0),
                                ]),
                            )
                        })
                        .collect();
                    assert_eq!(rows, expected, "a live read is the snapshot at 2");
                }
                Err(e) => assert!(matches!(e, Error::SnapshotTooOld { .. }), "{e:?}"),
            }
            gc.join().unwrap();
        });
    }

    /// Commit (lock, load the horizon, prune, liveness, validate) against GC (exclude the
    /// expired pin, publish the conflict horizon) with a conflicting entry above `read_ts`: the
    /// commit fails with `SnapshotTooOld` or `WriteConflict`, never succeeds. The table lives
    /// behind the commit mutex only, and its prune asserts it runs inside the commit section.
    /// Fails with liveness checked before the prune (checked by hand).
    #[test]
    fn loom_expired_commit_never_validates_against_a_pruned_table() {
        model(|| {
            let clock = SimClock::new();
            let visible = Arc::new(AtomicU64::new(1));
            let r = SnapshotRegistry::new();
            let pin = SnapshotRegistry::pin_current(&r, &visible, PinKind::ReadWrite, &*clock);
            // A commit at 2 changed row 0 after the transaction's read_ts 1.
            let mut table = ConflictTable::default();
            table.record(
                Timestamp::new(2),
                [(T, id(0))],
                [(T, rizzdb_core::IndexId::ZERO, Key::from_bytes(&[0]))],
            );
            visible.store(2, Ordering::Release);
            let section = Arc::new(Mutex::new(table));
            let conflict_horizon = Arc::new(AtomicU64::new(1));
            clock.advance(LIMIT * 2); // the pin expired; GC finds it first
            let (r2, v2, h2, c2) = (
                r.clone(),
                visible.clone(),
                conflict_horizon.clone(),
                clock.clone(),
            );
            let gc = loom::thread::spawn(move || {
                let h = r2.horizons(&v2, c2.now(), LIMIT);
                h2.fetch_max(h.conflict.get(), Ordering::Release);
            });
            let outcome = {
                let mut table = section.lock().unwrap();
                let _flag = rizzdb_sync::locks::enter_commit_section();
                prune_then_check_liveness(&mut table, &conflict_horizon, 1_024, || pin.check_live())
                    .and_then(|()| {
                        if table.row_changed_after(T, id(0), Timestamp::new(1)) {
                            Err(Error::WriteConflict {
                                table: T,
                                target: ConflictTarget::Row(id(0)),
                            })
                        } else {
                            Ok(())
                        }
                    })
            };
            assert!(
                matches!(
                    outcome,
                    Err(Error::SnapshotTooOld { .. } | Error::WriteConflict { .. })
                ),
                "an expired commit validated against a pruned table: {outcome:?}"
            );
            gc.join().unwrap();
        });
    }
}

/// Conforms committed rows to a snapshot's definition ([`Txn::conformer`]); `None`
/// for a table without schema changes (rows already conform).
pub(crate) struct Conformer(Option<rizzdb_core::TableDef>);

impl Conformer {
    /// The conformer of `def` (a snapshot's definition).
    pub(crate) fn of(def: &rizzdb_core::TableDef) -> Self {
        Self((def.evolution != rizzdb_core::Evolution::default()).then(|| def.clone()))
    }

    /// Conforms the rows of a chunk in place (no copy of a conforming row).
    pub(crate) fn in_place(&self, rows: &mut [(RowId, Timestamp, Row)]) {
        let Some(def) = &self.0 else { return };
        for (_, _, row) in rows {
            if let std::borrow::Cow::Owned(r) = def.conform(row) {
                *row = r;
            }
        }
    }

    /// `row` as the snapshot reads it.
    pub(crate) fn row(&self, row: Row) -> Row {
        match &self.0 {
            Some(def) => match def.conform(&row) {
                std::borrow::Cow::Borrowed(_) => row,
                std::borrow::Cow::Owned(r) => r,
            },
            None => row,
        }
    }

    /// [`Conformer::row`] of an optional row.
    pub(crate) fn opt(&self, row: Option<Row>) -> Option<Row> {
        row.map(|r| self.row(r))
    }

    /// [`Conformer::row`] of every row.
    pub(crate) fn rows(&self, rows: Vec<(RowId, Row)>) -> Vec<(RowId, Row)> {
        if self.0.is_none() {
            return rows;
        }
        rows.into_iter().map(|(id, r)| (id, self.row(r))).collect()
    }
}

#[derive(Clone)]
struct StagedSeqAccessor {
    staged_defs: std::collections::BTreeMap<String, rizzdb_core::SequenceDef>,
    staged_drops: std::collections::BTreeSet<String>,
    overrides: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, rizzdb_core::SequenceDef>>,
    >,
}

/// `'static + Send + Sync` handle for evaluating `nextval` / `setval` from query execution or
/// `DEFAULT` evaluation against a transaction's effective catalog.
#[derive(Clone)]
pub struct SequenceAccessor {
    engine: std::sync::Weak<EngineInner>,
    visible_sequences: std::collections::BTreeSet<String>,
    staged: Option<StagedSeqAccessor>,
}

impl SequenceAccessor {
    /// Returns whether canonical sequence key `name` (ASCII case-insensitive) exists in the
    /// transaction's effective catalog.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.visible_sequences.contains(&name.to_ascii_lowercase())
    }

    /// Advances sequence `name` (`nextval`).
    pub fn advance(&self, name: &str) -> Result<i64> {
        self.mutate(name, rizzdb_core::SequenceDef::advance)
    }

    /// Sets sequence `name` to `(value, is_called)` (`setval`).
    pub fn set_value(&self, name: &str, value: i64, is_called: bool) -> Result<i64> {
        self.mutate(name, |def| def.set_value(value, is_called))
    }

    fn mutate(
        &self,
        name: &str,
        mutate: impl FnOnce(&mut rizzdb_core::SequenceDef) -> Result<i64>,
    ) -> Result<i64> {
        let key = name.to_ascii_lowercase();
        if let Some(st) = &self.staged {
            if st.staged_drops.contains(&key) {
                return Err(Error::UnknownTableName {
                    name: name.to_owned(),
                });
            }
            if let Some(base_def) = st.staged_defs.get(&key) {
                let mut guard = st.overrides.lock().unwrap_or_else(|e| e.into_inner());
                let mut def = guard.get(&key).cloned().unwrap_or_else(|| base_def.clone());
                let val = mutate(&mut def)?;
                guard.insert(key, def);
                return Ok(val);
            }
        }
        if !self.visible_sequences.contains(&key) {
            return Err(Error::UnknownTableName {
                name: name.to_owned(),
            });
        }
        let engine = self.engine.upgrade().ok_or(Error::Closed)?;
        engine.mutate_sequence_durable(name, mutate)
    }
}

#[cfg(all(test, not(loom)))]
mod unit_tests {
    use super::*;
    use crate::{Engine, EngineConfig};
    use rizzdb_core::{ColumnDef, DataType, TableDefInput};
    use rizzdb_log::SimVfs;

    #[test]
    fn missing_index_row_returns_storage_corrupted_and_reset_clears_mem_guard() {
        let vfs = Arc::new(SimVfs::new(9201));
        let e = Engine::create(vfs, EngineConfig::default()).unwrap();
        let (tid, _) = e
            .create_table(TableDefInput {
                name: "t".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "payload".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();

        let mut tx = e.begin();
        // `missing_index_row` must return `Error::StorageCorrupted` instead of panicking.
        let err = tx
            .missing_index_row(RowId::new(999))
            .expect_err("missing_index_row must return Err");
        assert!(
            matches!(err, Error::StorageCorrupted { .. }),
            "expected StorageCorrupted, got {err:?}"
        );

        // Insert inline rows (< 16 KiB `inline_value_threshold`) to charge `write_mem_guard` plus
        // one out-of-row blob to exercise `staged_blobs`, then verify `rollback_to_fresh_snapshot`
        // zeroes `write_mem_guard`, clears `staged_blobs`/`delete_preimages`, and rotates `txn_id`.
        let inline_val = "x".repeat(2 * 1024);
        for i in 0..20i64 {
            tx.insert(
                tid,
                Row::new(vec![Value::Int64(i), Value::text(&inline_val)]),
            )
            .unwrap();
        }
        let blob_val = "b".repeat(64 * 1024);
        tx.insert(
            tid,
            Row::new(vec![Value::Int64(100), Value::text(&blob_val)]),
        )
        .unwrap();
        assert!(
            tx.state.write_mem_guard.bytes() > 0,
            "write_mem_guard must be charged after inline inserts"
        );
        assert!(tx.state.staged_blobs.is_some());
        let old_id = tx.txn_id();
        tx.rollback_to_fresh_snapshot().unwrap();
        assert_eq!(
            tx.state.write_mem_guard.bytes(),
            0,
            "write_mem_guard must be zeroed on rollback_to_fresh_snapshot"
        );
        assert!(tx.state.staged_blobs.is_none());
        assert!(tx.state.delete_preimages.is_empty());
        assert_ne!(tx.txn_id(), old_id);
        assert_eq!(
            e.memory_manager()
                .active_consumers(rizzdb_core::MemoryClass::TxnSpill),
            0,
            "rollback_to_fresh_snapshot must unregister TxnSpill consumer"
        );
    }

    #[test]
    fn concurrent_txns_share_txn_spill_budget_and_enforce_staged_ddl_brake() {
        let vfs = Arc::new(SimVfs::new(9202));
        // 4 MiB total budget -> 256 KiB TxnSpill share (1/16).
        let mut cfg = EngineConfig::default();
        cfg.lsm.memory_budget = 4 << 20;
        cfg.write_set_spill_bytes = 8 << 20; // high local cap so fair_budget + share drive spilling
        let e = Engine::create(vfs, cfg).unwrap();
        let mut tables = Vec::new();
        for idx in 0..4 {
            let (tid, _) = e
                .create_table(TableDefInput {
                    name: format!("t{idx}"),
                    columns: vec![
                        ColumnDef {
                            name: "id".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "payload".to_owned(),
                            data_type: DataType::Text,
                            nullable: false,
                        },
                    ],
                    primary_key: vec![ColumnId::new(0)],
                })
                .unwrap();
            tables.push(tid);
        }
        let tid = tables[0];
        let mm = e.memory_manager();
        let share = mm.share(rizzdb_core::MemoryClass::TxnSpill);
        assert_eq!(share, 256 << 10);

        // Read-only and idle read-write transactions must NOT register TxnSpill consumers.
        let ro = e.begin_read_only();
        let idle = e.begin();
        assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 0);
        drop(ro);
        drop(idle);

        // Four concurrent writing transactions dynamically divide the 256 KiB share (64 KiB each),
        // spill before exceeding the class share, commit cleanly, and release back to 0.
        let mut txns: Vec<_> = (0..4).map(|_| e.begin()).collect();
        let payload = "p".repeat(4 * 1024);
        for round in 0..32i64 {
            for (idx, tx) in txns.iter_mut().enumerate() {
                let key = (idx as i64) * 10_000 + round;
                tx.insert(
                    tables[idx],
                    Row::new(vec![Value::Int64(key), Value::text(&payload)]),
                )
                .unwrap();
                assert!(
                    mm.used(rizzdb_core::MemoryClass::TxnSpill) <= share,
                    "TxnSpill usage {} exceeded share {share}",
                    mm.used(rizzdb_core::MemoryClass::TxnSpill)
                );
            }
            if round == 0 {
                assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 4);
                assert_eq!(
                    mm.fair_budget(rizzdb_core::MemoryClass::TxnSpill, 64 << 10),
                    64 << 10
                );
            }
        }
        // Each transaction inserted ~128 KiB (> 64 KiB fair_budget), so every one must have spilled.
        for tx in &txns {
            assert!(
                tx.state.overlay.is_spilled(),
                "concurrent txn must spill under shared fair_budget"
            );
        }
        for tx in txns {
            tx.commit().unwrap();
        }
        assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 0);
        assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);

        // Staged DDL forbids spilling: growing past TxnSpill share fails cleanly with
        // MemoryBudgetExceeded without poisoning the engine.
        let mut ddl_tx = e.begin();
        ddl_tx
            .create_table_with_unique_indexes(
                TableDefInput {
                    name: "staged_t".to_owned(),
                    columns: vec![
                        ColumnDef {
                            name: "id".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        ColumnDef {
                            name: "payload".to_owned(),
                            data_type: DataType::Text,
                            nullable: false,
                        },
                    ],
                    primary_key: vec![ColumnId::new(0)],
                },
                None,
                rizzdb_core::TableConstraints::default(),
                Vec::new(),
                false,
            )
            .unwrap();
        let mut hit_oom = false;
        // Keep payload below `DEFAULT_INLINE_VALUE_THRESHOLD` (4 KiB) so rows stay inline in the
        // in-memory write set rather than externalizing to `.blb` files.
        let big = "d".repeat(3 * 1024);
        for k in 0..128i64 {
            match ddl_tx.insert(
                tid,
                Row::new(vec![Value::Int64(50_000 + k), Value::text(&big)]),
            ) {
                Ok(_) => {}
                Err(Error::MemoryBudgetExceeded { .. }) => {
                    hit_oom = true;
                    break;
                }
                Err(other) => panic!("unexpected error under staged DDL brake: {other:?}"),
            }
        }
        assert!(
            hit_oom,
            "staged DDL writes exceeding TxnSpill share must fail with MemoryBudgetExceeded"
        );
        assert!(mm.used(rizzdb_core::MemoryClass::TxnSpill) <= share);
        drop(ddl_tx);
        assert_eq!(mm.active_consumers(rizzdb_core::MemoryClass::TxnSpill), 0);
        assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);
    }

    #[test]
    fn undo_bytes_and_delete_preimages_respect_txn_spill_budget() {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x7001));
        let mut cfg = EngineConfig::default();
        cfg.lsm.memory_budget = 512 << 10;
        cfg.write_set_spill_bytes = 64 << 10;
        let engine = Engine::create(vfs, cfg).unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: "items".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "pad".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        engine
            .create_index("items_cat_bm", t, ColumnId::new(1))
            .unwrap();

        let big = "a".repeat(3 * 1024);
        let mut init = engine.begin();
        for i in 0..8i64 {
            init.insert(
                t,
                Row::new(vec![Value::Int64(i), Value::text("c1"), Value::text(&big)]),
            )
            .unwrap();
        }
        init.commit().unwrap().unwrap();

        // 1. Delete pre-images must track exact Row::heap_bytes() and account in TxnSpill.
        let mut del_tx = engine.begin();
        let (rid0, _) = del_tx.get_by_pk(t, &[Value::Int64(0)]).unwrap().unwrap();
        del_tx.delete(t, rid0).unwrap();
        assert!(
            del_tx.state.delete_preimages_bytes >= 3 * 1024,
            "delete_preimages_bytes {} must reflect actual Row heap bytes",
            del_tx.state.delete_preimages_bytes
        );
        assert!(
            del_tx.state.write_mem_guard.bytes() >= del_tx.state.delete_preimages_bytes as u64,
            "write_mem_guard {} must cover delete_preimages_bytes {}",
            del_tx.state.write_mem_guard.bytes(),
            del_tx.state.delete_preimages_bytes
        );
        drop(del_tx);

        // 2. Repeated overwrites under a savepoint must charge undo_bytes to write_mem_guard.
        let mut sp_tx = engine.begin();
        let sp = sp_tx.savepoint();
        let (rid1, _) = sp_tx.get_by_pk(t, &[Value::Int64(1)]).unwrap().unwrap();
        sp_tx
            .update(
                t,
                rid1,
                Row::new(vec![Value::Int64(1), Value::text("c2"), Value::text(&big)]),
            )
            .unwrap();
        sp_tx
            .update(
                t,
                rid1,
                Row::new(vec![Value::Int64(1), Value::text("c3"), Value::text(&big)]),
            )
            .unwrap();
        assert!(sp_tx.state.undo_bytes >= 3 * 1024);
        assert!(
            sp_tx.state.write_mem_guard.bytes() >= sp_tx.state.undo_bytes as u64,
            "write_mem_guard {} must cover undo_bytes {}",
            sp_tx.state.write_mem_guard.bytes(),
            sp_tx.state.undo_bytes
        );
        sp_tx.rollback_to(sp);
        drop(sp_tx);
        assert_eq!(
            engine
                .memory_manager()
                .used(rizzdb_core::MemoryClass::TxnSpill),
            0
        );
    }

    #[test]
    fn fallback_unique_lookup_and_facets_honour_cancel_and_overlay() {
        struct CancelledRes;
        impl rizzdb_core::ctx::Resources for CancelledRes {
            fn check_cancel(&self) -> Result<()> {
                Err(Error::QueryCancelled {
                    kind: rizzdb_core::CancelKind::UserRequest,
                    reason: "test".into(),
                })
            }
            fn reserve(&self, _bytes: usize) -> Result<()> {
                Ok(())
            }
            fn release(&self, _bytes: usize) {}
            fn metered(&self) -> bool {
                false
            }
            fn statement_micros(&self) -> i64 {
                0
            }
        }

        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x7002));
        let engine = Engine::create(
            vfs,
            EngineConfig {
                maintenance: crate::Maintenance::Manual,
                ..EngineConfig::default()
            },
        )
        .unwrap();
        let (t, _) = engine
            .create_table(TableDefInput {
                name: "u".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "code".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "blob".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "uq".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .unwrap();
        let (bm_id, _) = engine
            .create_index("u_code_bm", t, ColumnId::new(1))
            .unwrap();

        let big_blob = "z".repeat(16 * 1024);
        let mut w = engine.begin();
        for i in 0..10i64 {
            w.insert(
                t,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("k{}", i % 3)),
                    Value::text(&big_blob),
                    Value::Int64(i * 10),
                ]),
            )
            .unwrap();
        }
        w.commit().unwrap().unwrap();

        // Create a unique index while Manual maintenance leaves it backfilling, forcing the
        // streaming fallback scan path in `row_id_by_unique_index` / `assert_unique_index_exists`.
        let (uq_id, _) = engine
            .create_ordered_index("u_uq_idx", t, vec![ColumnId::new(3)], true)
            .unwrap();

        // Non-cancelled fallback lookup & facets with own overlay writes must match truth.
        let mut tx = engine.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(99),
                Value::text("k_own"),
                Value::text("small"),
                Value::Int64(990),
            ]),
        )
        .unwrap();
        let probe_row = Row::new(vec![
            Value::Int64(99),
            Value::text("k_own"),
            Value::text("small"),
            Value::Int64(990),
        ]);
        assert!(
            tx.row_id_by_unique_index(t, uq_id, &probe_row)
                .unwrap()
                .is_some()
        );
        assert!(tx.assert_unique_index_exists(t, uq_id, &probe_row).unwrap());

        let looked = tx
            .lookup_by_scan_unguarded(bm_id, &Value::text("k_own"))
            .unwrap();
        assert_eq!(looked.len(), 1);
        let facets = tx.facets_by_scan_unguarded(bm_id).unwrap();
        let total: usize = facets.iter().map(|(_, c)| *c).sum();
        assert_eq!(total, 11);

        // Pre-cancelled statement must abort fallback scans immediately.
        let _stmt_guard = tx.enter_statement(rizzdb_core::ctx::SharedResources::new(Arc::new(
            CancelledRes,
        )));
        let committed_probe = Row::new(vec![
            Value::Int64(5),
            Value::text("k2"),
            Value::text("x"),
            Value::Int64(50),
        ]);
        assert!(matches!(
            tx.row_id_by_unique_index(t, uq_id, &committed_probe),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            tx.assert_unique_index_exists(t, uq_id, &committed_probe),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            tx.lookup_by_scan_unguarded(bm_id, &Value::text("k0")),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            tx.facets_by_scan_unguarded(bm_id),
            Err(Error::QueryCancelled { .. })
        ));
    }

    #[test]
    fn keyless_savepoint_spill_strips_cancelled_write_undo_and_keeps_undo_bytes_exact() {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
        let cfg = EngineConfig {
            write_set_spill_bytes: 64 << 10,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).expect("create");
        let (t, _) = engine
            .create_table(TableDefInput {
                name: "keyless_sp".to_owned(),
                columns: vec![ColumnDef {
                    name: "payload".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                }],
                primary_key: vec![],
            })
            .expect("create keyless table");

        let mut tx = engine.begin();
        let sp0 = tx.savepoint();
        // Keep payload below the 4 KiB out-of-row blob threshold so writes stay inline in the
        // overlay and trigger `spill_with_savepoints` past `write_set_spill_bytes = 64 KiB`.
        let big = "x".repeat(3 * 1024);
        let id = tx.insert(t, Row::new(vec![Value::text(&big)])).unwrap();
        tx.delete(t, id).unwrap();
        // Overlay is now empty, so `sp1` is pinned_to_spill while `undo` still holds the big
        // insert+delete entries.
        let sp1 = tx.savepoint();
        let _small = tx.insert(t, Row::new(vec![Value::text("keep")])).unwrap();
        let sp2 = tx.savepoint();
        // Trigger `spill_with_savepoints` with inline writes under `sp2`.
        for _ in 0..30 {
            tx.insert(t, Row::new(vec![Value::text(&big)])).unwrap();
        }
        assert!(
            tx.state.overlay.is_spilled(),
            "expected write overlay to have spilled"
        );
        // After spill, the cancelled 3 KiB `prev: Some(Insert(big))` between sp0 and sp1 must be
        // stripped so `undo` only holds post-spill `Write { prev: None }` entries (< 2 KiB).
        assert!(
            tx.state.undo_bytes < 2 * 1024,
            "pinned savepoint spill must strip cancelled Write entries: len={}, undo_bytes={}",
            tx.state.undo.len(),
            tx.state.undo_bytes
        );
        tx.rollback_to(sp2);
        assert_eq!(tx.scan(t).unwrap().len(), 1);
        tx.rollback_to(sp1);
        assert_eq!(tx.scan(t).unwrap().len(), 0);
        tx.rollback_to(sp0);
        assert_eq!(tx.scan(t).unwrap().len(), 0);
    }

    #[test]
    fn savepoint_key_ref_promotes_overflow_and_tracks_exact_bytes() {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
        let cfg = EngineConfig {
            write_set_spill_bytes: 64 << 10,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).expect("create");
        let (parent, _) = engine
            .create_table(TableDefInput {
                name: "kr_parent".to_owned(),
                columns: vec![ColumnDef {
                    name: "k".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                }],
                primary_key: vec![ColumnId::new(0)],
            })
            .expect("create parent");
        let pk_id = rizzdb_core::IndexId::new(0);

        // 1. Under an active savepoint, > 4,096 distinct key_refs must promote to
        // `key_ref_overflow`, stripping exact entries and `UndoEntry::KeyRefAdded` records.
        let mut tx = engine.begin();
        let sp = tx.savepoint();
        for i in 0..4_100u32 {
            let s = format!("k{i:06}");
            let k = Key::from_bytes(s.as_bytes());
            tx.record_key_ref(parent, pk_id, k);
        }
        assert!(
            tx.state.key_ref_overflow.contains(&(parent, pk_id)),
            "expected key_ref_overflow promotion under savepoint"
        );
        assert!(tx.state.key_refs.is_empty());
        assert_eq!(tx.state.key_refs_bytes, 0);
        assert_eq!(tx.state.undo_bytes, 0);
        assert!(tx.state.undo.is_empty());
        tx.rollback_to(sp);
        assert!(tx.state.key_ref_overflow.contains(&(parent, pk_id)));

        // 2. Large keys under a savepoint track actual key bytes in both `key_refs_bytes` and
        // `undo_bytes`, and `spill_with_savepoints` preserves `KeyRefAdded` `undo_bytes`.
        let mut tx2 = engine.begin();
        let sp0 = tx2.savepoint();
        let big_k = Key::from_bytes(&vec![b'a'; 4096]);
        let expected_kr_bytes = 64 + 4096;
        tx2.record_key_ref(parent, pk_id, big_k);
        assert_eq!(tx2.state.key_refs_bytes, expected_kr_bytes);
        assert_eq!(tx2.state.undo_bytes, expected_kr_bytes);
        let sp1 = tx2.savepoint();
        let big_val = "v".repeat(3 * 1024);
        for i in 0..30 {
            let row_val = format!("r{i:03}_{big_val}");
            tx2.insert(parent, Row::new(vec![Value::text(&row_val)]))
                .unwrap();
        }
        assert!(tx2.state.overlay.is_spilled());
        assert!(
            tx2.state.undo_bytes >= expected_kr_bytes,
            "spill_with_savepoints must preserve retained KeyRefAdded undo_bytes: {}",
            tx2.state.undo_bytes
        );
        tx2.rollback_to(sp1);
        assert_eq!(tx2.state.key_refs_bytes, expected_kr_bytes);
        assert_eq!(tx2.state.undo_bytes, expected_kr_bytes);
        tx2.rollback_to(sp0);
        assert_eq!(tx2.state.key_refs_bytes, 0);
        assert_eq!(tx2.state.undo_bytes, 0);
    }

    fn run_prepare_derived_deltas_chunks_and_meters_txn_spill(storage: crate::RowStorage) {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(SimVfs::new(0x7055 + storage as u64));
        // 4 MiB budget -> TxnSpill share (~400 KiB) triggers adaptive chunk halving across 320
        // ~2.4 KiB blob rows while leaving enough Memtable/index headroom for background tasks.
        let mut cfg = EngineConfig {
            row_storage: storage,
            inline_value_threshold: 1024,
            write_set_spill_bytes: 64 << 10,
            ..Default::default()
        };
        cfg.lsm.memory_budget = 4 << 20;
        let engine = Engine::create(vfs, cfg).expect("create engine");

        let (t, _) = engine
            .create_table(TableDefInput {
                name: "docs".to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "body".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "meta".to_owned(),
                        data_type: DataType::Json,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::new(0)],
            })
            .expect("create table");
        engine
            .create_index("docs_cat_bm", t, ColumnId::new(1))
            .expect("create bitmap index");
        engine
            .create_fulltext_index("docs_fts", t, vec![ColumnId::new(2)])
            .expect("create fulltext index");
        engine
            .create_json_bitmap_index("docs_meta_jbm", t, ColumnId::new(3))
            .expect("create json bitmap index");

        // Seed 320 rows (> DERIVED_PREIMAGE_SUB_BATCH = 256) with out-of-row blobs on `body`.
        let pad_old = "alpha ".repeat(200); // ~1.2 KiB > inline_value_threshold (1 KiB)
        let mut init = engine.begin();
        for i in 0..320_i64 {
            let doc =
                rizzdb_core::Json::parse(&format!(r#"{{"tier":{}}}"#, i % 4)).expect("parse json");
            init.insert(
                t,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(if i % 2 == 0 { "even" } else { "odd" }),
                    Value::text(&format!("doc{i} {pad_old}")),
                    Value::Json(doc),
                ]),
            )
            .expect("seed insert");
        }
        init.commit().expect("seed commit").expect("seed committed");
        assert_eq!(
            engine
                .memory_manager()
                .used(rizzdb_core::MemoryClass::TxnSpill),
            0
        );

        // 1. Multi-chunk UPDATE + DELETE across 320 rows (> 256 sub-batch) succeeds under bounded
        //    MemoryClass::TxnSpill and releases all TxnSpill reservations after commit.
        let pad_new = "omega ".repeat(200);
        let mut tx = engine.begin();
        for i in 0..320_i64 {
            let (rid, _) = tx
                .get_by_pk(t, &[Value::Int64(i)])
                .expect("lookup pk")
                .expect("row present");
            if i < 200 {
                let doc = rizzdb_core::Json::parse(r#"{"tier":9}"#).expect("parse json");
                tx.update(
                    t,
                    rid,
                    Row::new(vec![
                        Value::Int64(i),
                        Value::text("updated"),
                        Value::text(&format!("doc{i} {pad_new}")),
                        Value::Json(doc),
                    ]),
                )
                .expect("update row");
            } else {
                tx.delete(t, rid).expect("delete row");
            }
        }
        tx.commit().expect("dml commit").expect("dml committed");
        assert_eq!(
            engine
                .memory_manager()
                .used(rizzdb_core::MemoryClass::TxnSpill),
            0
        );

        // Verify surviving and deleted rows after chunked prepare.
        let ro = engine.begin_read_only();
        for i in 0..320_i64 {
            let got = ro.get_by_pk(t, &[Value::Int64(i)]).expect("verify pk");
            if i < 200 {
                let (_, row) = got.unwrap_or_else(|| panic!("row {i} missing"));
                assert_eq!(row.get(ColumnId::new(1)), Some(&Value::text("updated")));
            } else {
                assert!(got.is_none(), "row {i} should be deleted");
            }
        }
        drop(ro);

        // 2. Pin almost all of MemoryClass::TxnSpill so resolving a single ~22.5 KiB blob preimage
        //    in `delete_preimages` (bitmap-indexed `cat` column) AND resolving a single ~22.5 KiB
        //    blob in `resolved_owned` (FTS-indexed `body` column on UPDATE) both fail cleanly with
        //    `MemoryBudgetExceeded` (zero leak, row intact) and succeed once budget is freed.
        let huge_cat = "bigcat_".repeat(3200); // ~22.4 KiB blob on bitmap-indexed `cat`
        let huge_body = "bigtoken ".repeat(2500); // ~22.5 KiB blob on FTS-indexed `body`
        let mut seed_big = engine.begin();
        let doc = rizzdb_core::Json::parse(r#"{"tier":1}"#).expect("parse json");
        seed_big
            .insert(
                t,
                Row::new(vec![
                    Value::Int64(999),
                    Value::text(&huge_cat),
                    Value::text("short body"),
                    Value::Json(doc),
                ]),
            )
            .expect("insert big row");
        seed_big
            .commit()
            .expect("big seed commit")
            .expect("big seed committed");

        let mm = engine.memory_manager();
        let share = mm.share(rizzdb_core::MemoryClass::TxnSpill);
        let pin_bytes = share.saturating_sub(4 * 1024);

        // 2a. `delete_preimages` blob resolution hits TxnSpill refusal before WAL commit.
        let mut del_tx = engine.begin();
        let (big_rid, _) = del_tx
            .get_by_pk(t, &[Value::Int64(999)])
            .expect("lookup big row")
            .expect("big row exists");
        del_tx.delete(t, big_rid).expect("stage delete");
        let already = mm.used(rizzdb_core::MemoryClass::TxnSpill);
        let pin = mm
            .try_reserve(
                rizzdb_core::MemoryClass::TxnSpill,
                pin_bytes.saturating_sub(already),
            )
            .expect("reserve TxnSpill pin");

        let commit_err = del_tx
            .commit()
            .expect_err("single delete_preimage blob > remaining TxnSpill must fail commit");
        assert!(
            matches!(commit_err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded on delete_preimages ({storage:?}), got {commit_err:?}"
        );
        assert_eq!(
            mm.used(rizzdb_core::MemoryClass::TxnSpill),
            pin.bytes(),
            "failed delete_preimages prepare leaked TxnSpill bytes on {storage:?}"
        );
        drop(pin);
        assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);

        // 2b. `resolved_owned` UPDATE blob resolution hits TxnSpill refusal before WAL commit.
        let mut upd_tx = engine.begin();
        let (rid_upd, _) = upd_tx
            .get_by_pk(t, &[Value::Int64(999)])
            .expect("lookup row 999")
            .expect("row 999 must remain intact after failed delete commit");
        let doc2 = rizzdb_core::Json::parse(r#"{"tier":2}"#).expect("parse json");
        upd_tx
            .update(
                t,
                rid_upd,
                Row::new(vec![
                    Value::Int64(999),
                    Value::text("smallcat"),
                    Value::text(&huge_body),
                    Value::Json(doc2),
                ]),
            )
            .expect("stage update");
        let already_upd = mm.used(rizzdb_core::MemoryClass::TxnSpill);
        let pin_upd = mm
            .try_reserve(
                rizzdb_core::MemoryClass::TxnSpill,
                pin_bytes.saturating_sub(already_upd),
            )
            .expect("reserve TxnSpill pin for update");
        let upd_err = upd_tx
            .commit()
            .expect_err("single UPDATE blob > remaining TxnSpill must fail commit");
        assert!(
            matches!(upd_err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded on resolved_owned UPDATE ({storage:?}), got {upd_err:?}"
        );
        assert_eq!(
            mm.used(rizzdb_core::MemoryClass::TxnSpill),
            pin_upd.bytes(),
            "failed UPDATE prepare leaked TxnSpill bytes on {storage:?}"
        );
        drop(pin_upd);
        assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);

        // Row 999 must still exist intact; retrying the delete with free budget succeeds.
        let mut retry_tx = engine.begin();
        let (rid_retry, _) = retry_tx
            .get_by_pk(t, &[Value::Int64(999)])
            .expect("lookup row 999 for retry")
            .expect("row 999 must remain intact after failed update commit");
        retry_tx.delete(t, rid_retry).expect("stage retry delete");
        retry_tx
            .commit()
            .expect("retry delete commit")
            .expect("retry delete committed");
        assert_eq!(mm.used(rizzdb_core::MemoryClass::TxnSpill), 0);
        let ro2 = engine.begin_read_only();
        assert!(
            ro2.get_by_pk(t, &[Value::Int64(999)])
                .expect("verify deleted")
                .is_none()
        );
    }

    #[test]
    fn prepare_derived_deltas_chunks_and_meters_txn_spill_row() {
        run_prepare_derived_deltas_chunks_and_meters_txn_spill(crate::RowStorage::Lsm);
    }

    #[test]
    fn prepare_derived_deltas_chunks_and_meters_txn_spill_column() {
        run_prepare_derived_deltas_chunks_and_meters_txn_spill(crate::RowStorage::Column);
    }
}
