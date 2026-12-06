//! Transactions: net-effect write sets, overlaid reads, writes and commit (Phase 0 semantics,
//! Phase 2 spec "Transactions", "Commit section").

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnId, ConflictTarget, Error, IndexDef, IndexId, Key, KeyRange, Result, Row, RowId,
    Snapshot, TableId, Timestamp, TxnId, Value, ValueRange,
};
use rizzdb_log::recovery::OwnedPrev;
use rizzdb_log::{CommitRecord, MutationOp, Record, RowMutation};

use crate::EngineInner;
use crate::catalog::CatalogSnapshot;
use crate::ordered::ordered_of_table;
use crate::pipeline::{Durability, Pending};
use crate::registry::{PinKind, SnapshotPin};
use crate::table::{ApplySink, Projection, Table, TableReader};
use rizzdb_index::ordered::{IndexWrite, OrderedIx};

use rizzdb_base::sync::Ordering;

/// Net effect of a transaction's writes to one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteOp {
    Insert(Row),
    /// The new row and the encoded length of the committed version it supersedes (the one
    /// the transaction read at `read_ts`; Phase 13a, `Applied::prev`).
    Update(Row, u32),
    /// Carries the encoded key of the deleted row, read when the transaction saw it (ADR-0017,
    /// 0025), and the encoded length of the committed version it supersedes.
    Delete(Key, u32),
    /// Phase 22 (ADR-0027): a partial-column update of a committed row. The after-image, the
    /// changed slots (ascending, no key column), the superseded version's encoded length and
    /// its commit timestamp (the record's `base_ts`).
    Patch(Row, Vec<ColumnId>, u32, Timestamp),
}

impl WriteOp {
    /// The encoded length of the committed version this write supersedes (`None`: an insert).
    fn prev_len(&self) -> Option<u32> {
        match self {
            WriteOp::Insert(_) => None,
            WriteOp::Update(_, len) | WriteOp::Delete(_, len) | WriteOp::Patch(_, _, len, _) => {
                Some(*len)
            }
        }
    }

    /// Whether the write rewrites a committed row (conflicts by row, ADR-0005).
    fn rewrites(&self) -> bool {
        !matches!(self, WriteOp::Insert(_))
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

/// How a transaction reaches the engine (Phase 26, ADR-0039 decision 1): borrowed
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

/// A transaction. Dropping it without committing aborts it.
#[derive(Debug)]
pub struct Txn<'e> {
    pub(crate) pin: SnapshotPin,
    kind: TxnKind,
    pub(crate) snapshot: Snapshot,
    txn_id: TxnId,
    pub(crate) writes: BTreeMap<(TableId, RowId), WriteOp>,
    /// Phase 25a item 11: the primary keys of the write set's rows (its `Insert`, `Update` and
    /// `Patch` writes; a row's key never changes) per table, each with its number of rows, so
    /// `insert`'s check of its own writes is one lookup instead of a scan of the table's writes
    /// (a 10 000-row load transaction was quadratic), and with the lowest `RowId` among them,
    /// so a read by key finds its own row the same way (a statement changing 10 000 rows by
    /// key was quadratic too). Changed with `writes`, by `insert`, `update`, `update_columns`
    /// and `delete` only.
    own_keys: HashMap<TableId, HashMap<Key, (u32, RowId)>>,
    /// When `commit()` returns (Phase 20; default [`Durability::Sync`]).
    durability: Durability,
    /// The catalog snapshot loaded at begin, after the pin's `visible_ts` (Phase 21 spec,
    /// "Catalog snapshot"): every catalog read of the transaction uses it, without a lock.
    pub(crate) catalog: rizzdb_base::sync::Arc<CatalogSnapshot>,
    /// Phase 23: ordered-index bookkeeping of the write set (`crate::ordered`).
    indexes: rizzdb_index::ordered::TxnIndexes,
    /// The engine (Phase 26: borrowed or shared, ADR-0039). Declared last, so an owned
    /// transaction that holds the last reference drops its pin and catalog snapshot before
    /// the engine's state (and its directory lock).
    pub(crate) engine: EngineRef<'e>,
}

/// A transaction that does not borrow the engine (Phase 26, ADR-0039): from a `Session`,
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

/// Kept so existing callers compile; the kind is a runtime property ([`Txn::kind`]).
pub type ReadTxn<'e> = Txn<'e>;

/// The verdict of [`Txn::cross_check`].
struct CrossCheck {
    /// P0's first conflict; `None` if an authority could not answer.
    p0: Option<Option<(TableId, ConflictTarget)>>,
    /// A row the transaction rewrites that is not visible at its snapshot (reclaimed).
    reclaimed: Option<RowId>,
}

impl CrossCheck {
    /// Panics if a live pin saw a reclaimed row, or if P0's checks and the recent-change table
    /// decide differently.
    fn assert_agrees(self, conflict: Option<&(TableId, ConflictTarget)>, read_ts: Timestamp) {
        // The pin keeps the horizon at or below read_ts, so GC never removes a row the
        // transaction saw as live.
        if let Some(id) = self.reclaimed {
            panic!("{id:?} reclaimed under a pin");
        }
        if let Some(p0) = self.p0 {
            assert_eq!(
                p0.as_ref(),
                conflict,
                "the recent-change table and P0's checks disagree at read_ts {read_ts}"
            );
        }
    }
}

/// What the commit pipeline's `prepare` phase computes outside the commit section.
struct Prepared {
    /// Each write's encoded key, in write-set order.
    keys: Vec<Key>,
    /// The record's mutations, in write-set order.
    mutations: Vec<RowMutation>,
    /// Per mutation, the superseded version (`None` for inserts): what the authorities'
    /// `apply` receives as `Applied::prev`.
    prevs: Vec<Option<OwnedPrev>>,
    /// Phase 22: per mutation, a patch's after-image (`Applied::row`); `None` for puts and
    /// deletes (item 8b2 builds patches).
    images: Vec<Option<Row>>,
    /// The tables the write set touches, in `TableId` order, resolved once from the
    /// transaction's snapshot (Phase 21 spec, "Apply algorithm", step 1).
    tables: Vec<Arc<Table>>,
    /// Phase 23: per mutation, its ordered-index deltas (`Applied::index`).
    deltas: Vec<Vec<crate::authority::IndexDelta>>,
    /// Phase 23: the unique-index tuples the commit takes and frees.
    tuples: rizzdb_index::ordered::WriteIndexes,
}

/// Commit steps 2–3 (Phase 10 spec, "Two horizons and the commit section"; the order is the
/// protocol): load the published conflict horizon, prune the recent-change table up to it,
/// **then** check the transaction's liveness. If `live` passes, the horizon loaded was not
/// computed with this pin excluded (an exclusion happens before the horizon relying on it is
/// published), so it is at or below `read_ts` and nothing validation needs was pruned.
/// Runs inside the commit section (the only place the table is pruned).
pub(crate) fn prune_then_check_liveness(
    conflicts: &mut crate::conflict::ConflictTable,
    conflict_horizon: &rizzdb_base::sync::AtomicU64,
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

/// The one write-set overlay every access path uses (ADR-0005, Phase 3 spec): removes committed
/// rows the transaction updated or deleted, adds its inserted and updated rows for which `keep`
/// holds, and returns rows in `RowId` order.
pub(crate) fn overlay(
    committed: Vec<(RowId, Row)>,
    writes: &BTreeMap<(TableId, RowId), WriteOp>,
    table: TableId,
    keep: impl Fn(&Row) -> bool,
) -> Vec<(RowId, Row)> {
    let mut rows: BTreeMap<RowId, Row> = committed.into_iter().collect();
    for ((t, id), op) in writes.range((table, RowId::new(0))..) {
        if *t != table {
            break;
        }
        rows.remove(id);
        if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) = op
            && keep(row)
        {
            rows.insert(*id, row.clone());
        }
    }
    rows.into_iter().collect()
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
    pub(crate) fn new(engine: EngineRef<'e>, pin: SnapshotPin, txn_id: TxnId) -> Self {
        let read_ts = pin.ts();
        let kind = match pin.kind() {
            PinKind::ReadWrite => TxnKind::ReadWrite,
            PinKind::ReadOnly => TxnKind::ReadOnly,
            PinKind::Maintenance(_) => unreachable!("a transaction never holds a maintenance pin"),
        };
        // After the pin loaded `visible_ts` (Acquire): the snapshot has every DDL at or below
        // `read_ts` (DDL swaps the cell before it publishes `visible_ts`).
        let catalog = engine.catalog_snapshot();
        let catalog_version = catalog.catalog.catalog_version_at(read_ts);
        Self {
            engine,
            pin,
            kind,
            snapshot: Snapshot {
                read_ts,
                catalog_version,
            },
            txn_id,
            writes: BTreeMap::new(),
            own_keys: HashMap::new(),
            durability: Durability::default(),
            catalog,
            indexes: rizzdb_index::ordered::TxnIndexes::default(),
        }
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

    /// Whether the transaction has buffered writes (its reads are overlaid).
    pub fn has_writes(&self) -> bool {
        !self.writes.is_empty()
    }

    /// Resolves an index name in the snapshot's catalog.
    pub fn index(&self, name: &str) -> Option<rizzdb_core::IndexId> {
        self.catalog
            .catalog
            .index_by_name(self.snapshot.catalog_version, name)
    }

    /// The table's definition in the snapshot's catalog.
    pub(crate) fn table_def_unguarded(&self, t: TableId) -> Result<rizzdb_core::TableDef> {
        self.catalog
            .catalog
            .table_def(self.snapshot.catalog_version, t)
            .cloned()
    }

    /// The table's indexes in the snapshot's catalog (not dropped there), in id order.
    pub fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        let version = self.snapshot.catalog_version;
        self.catalog
            .catalog
            .indexes
            .iter()
            .filter(|e| e.version <= version && e.def.table == t)
            .filter(|e| !self.catalog.catalog.index_dropped(version, e.def.id))
            .map(|e| e.def.clone())
            .collect()
    }

    /// Resolves a table name in the snapshot's catalog.
    fn table_unguarded(&self, name: &str) -> Result<TableId> {
        self.catalog
            .catalog
            .table_by_name(self.snapshot.catalog_version, name)
    }

    /// `SnapshotTooOld` if the pin is excluded, or (read-write) older than the age limit, in
    /// which case it is excluded now. Step 1 of the read guard, and the commit's liveness
    /// check (Phase 10 spec, "Liveness of a snapshot").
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

    /// `SnapshotTooOld` if the pin was excluded, else a panic: an engine bug (rows an index
    /// names are visible under a live pin).
    pub(crate) fn missing_index_row(&self, id: RowId) -> Result<Row> {
        self.pin.check_live()?;
        panic!(
            "engine bug: index row {id:?} is not visible at {}",
            self.snapshot.read_ts
        );
    }

    /// The overlaid row with this id.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn get(&self, t: TableId, id: RowId) -> Result<Option<Row>> {
        self.guarded(Some(t), || self.get_unguarded(t, id))
    }

    /// The overlaid rows among `ids` (sorted and deduplicated here), in `RowId` order; ids
    /// with no visible row are omitted. Committed rows come from one `multi_get` (Phase 21).
    ///
    /// # Errors
    ///
    /// `UnknownTable`; a storage read error.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn get_many(&self, t: TableId, ids: &[RowId]) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || {
            let (conform, authority) = self.resolve(t, |def| Ok(Conformer::of(def)))?;
            let ids = sorted_ids(ids);
            let committed: Vec<RowId> = ids
                .iter()
                .copied()
                .filter(|id| !self.writes.contains_key(&(t, *id)))
                .collect();
            let fetched = authority
                .reader
                .multi_get(self.snapshot.read_ts, &committed, Projection::Rows)?
                .into_rows();
            let mut committed = fetched.into_iter().peekable();
            let mut out = Vec::new();
            for id in ids {
                match self.writes.get(&(t, id)) {
                    Some(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    ) => {
                        out.push((id, row.clone()));
                    }
                    Some(WriteOp::Delete(..)) => {}
                    None => {
                        if let Some((_, _, row)) = committed.next_if(|(c, _, _)| *c == id) {
                            out.push((id, conform.row(row)));
                        }
                    }
                }
            }
            Ok(out)
        })
    }

    /// [`Txn::get_many`] as a batch of `columns` of the snapshot's definition (the storage may
    /// decode only those columns).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`; a storage read error.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn get_many_columns(
        &self,
        t: TableId,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.guarded(Some(t), || {
            let ids = sorted_ids(ids);
            if self.writes.is_empty() {
                let store = &*self.catalog;
                let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
                return Ok(store
                    .table(t)
                    .reader
                    .multi_get(
                        self.snapshot.read_ts,
                        &ids,
                        Projection::Columns { def, columns },
                    )?
                    .into_batch()
                    .expect("a projected read"));
            }
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let committed: Vec<RowId> = ids
                .iter()
                .copied()
                .filter(|id| !self.writes.contains_key(&(t, *id)))
                .collect();
            let fetched = authority
                .reader
                .multi_get(
                    self.snapshot.read_ts,
                    &committed,
                    Projection::Columns { def: &def, columns },
                )?
                .into_batch()
                .expect("a projected read");
            let mut out = Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            let mut j = 0;
            for id in ids {
                match self.writes.get(&(t, id)) {
                    Some(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    ) => {
                        out.row_ids.push(id);
                        for (col, c) in out.columns.iter_mut().zip(columns) {
                            col.push(row.slot(&def, *c));
                        }
                    }
                    Some(WriteOp::Delete(..)) => {}
                    None => {
                        if fetched.row_ids.get(j) == Some(&id) {
                            out.row_ids.push(id);
                            for (col, src) in out.columns.iter_mut().zip(&fetched.columns) {
                                col.push_from(src, j);
                            }
                            j += 1;
                        }
                    }
                }
            }
            Ok(out)
        })
    }

    /// The overlaid row with this primary key: one value per key column, in key order (ADR
    /// 0025).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`rizzdb_core::Key::encode`], checked before any storage sees the key:
    /// `ArityMismatch` for a key of another length, `TypeMismatch` (naming the key column) for
    /// a value its column's type does not admit, `NullViolation` for NULL; the catalog and read
    /// errors.
    pub fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        self.guarded(Some(t), || self.get_by_pk_unguarded(t, key))
    }

    /// The `RowId` of the overlaid row holding primary key `key`, without decoding the row.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// As [`Txn::get_by_pk`].
    pub fn row_id_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<RowId>> {
        self.guarded(Some(t), || {
            let store = &*self.catalog;
            let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
            let encoded = Key::encode(def, key)?;
            let reader = &*store.table(t).reader;
            if self.writes.is_empty() {
                return reader.key_owner(self.snapshot.read_ts, &encoded);
            }
            let committed = reader
                .key_owner(self.snapshot.read_ts, &encoded)?
                .filter(|id| !self.writes.contains_key(&(t, *id)));
            let own = self
                .own_keys
                .get(&t)
                .and_then(|keys| keys.get(&encoded))
                .map(|(_, id)| *id);
            Ok(match (committed, own) {
                (Some(c), Some(o)) => Some(c.min(o)),
                (c, o) => c.or(o),
            })
        })
    }

    /// Like [`Txn::get_by_pk`], returning only the requested `columns` in order and decoding
    /// only those slots from storage when the transaction has no buffered writes (Phase 37).
    ///
    /// # Errors
    ///
    /// As [`Txn::get_by_pk`], plus `UnknownColumnName` if any column ID is out of range.
    pub fn get_by_pk_projected(
        &self,
        t: TableId,
        key: &[Value],
        columns: &[ColumnId],
    ) -> Result<Option<(RowId, Vec<Value>)>> {
        self.guarded(Some(t), || {
            // Phase 42: borrow `&TableDef` and `&dyn TableReader` directly from the transaction's
            // immutable catalog snapshot (zero `TableDef::clone`, zero `Arc::clone`).
            let store = &*self.catalog;
            let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
            let encoded = Key::encode(def, key)?;
            for c in columns {
                if c.index() >= def.columns.len() {
                    return Err(Error::UnknownColumnName {
                        name: format!("column {}", c.index()),
                    });
                }
            }
            let reader = &*store.table(t).reader;
            if self.writes.is_empty() {
                let mut stack_slots = [0usize; 8];
                let mut heap_slots = Vec::new();
                let stored: &[usize] = if columns.len() <= stack_slots.len() {
                    let mut len = 0;
                    for c in columns {
                        if !def.is_dropped(*c) {
                            stack_slots[len] = c.index();
                            len += 1;
                        }
                    }
                    &stack_slots[..len]
                } else {
                    heap_slots.reserve(columns.len());
                    for c in columns {
                        if !def.is_dropped(*c) {
                            heap_slots.push(c.index());
                        }
                    }
                    &heap_slots
                };
                let Some((id, row)) =
                    reader.get_by_key_projected(self.snapshot.read_ts, &encoded, stored)?
                else {
                    return Ok(None);
                };
                let mut out = Vec::with_capacity(columns.len());
                for &c in columns {
                    if def.is_dropped(c) {
                        out.push(Value::Null);
                    } else {
                        out.push(row.slot(def, c).clone());
                    }
                }
                return Ok(Some((id, out)));
            }
            let Some((id, row)) = self.overlaid_by_key(reader, t, &encoded)? else {
                return Ok(None);
            };
            let out = columns
                .iter()
                .map(|&c| {
                    if def.is_dropped(c) {
                        Value::Null
                    } else {
                        row.slot(def, c).clone()
                    }
                })
                .collect();
            Ok(Some((id, out)))
        })
    }

    /// [`Txn::get_by_pk_projected`] for each of `keys` (single-column primary keys), in their
    /// order, with their row ids. A transaction without buffered writes finds the keys' rows
    /// first and reads them as one batch ([`Txn::get_many_columns`]): the storage reads only
    /// `columns`, groups its reads and hints them ahead, where key-by-key reads wait on the
    /// disk one after another.
    ///
    /// # Errors
    ///
    /// As [`Txn::get_by_pk_projected`].
    pub fn get_many_by_pk_projected(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Vec<Option<ProjectedRow>>> {
        if !self.writes.is_empty() || keys.len() < 2 {
            return keys
                .iter()
                .map(|k| self.get_by_pk_projected(t, std::slice::from_ref(k), columns))
                .collect();
        }
        let (ids, batch) = self.guarded(Some(t), || {
            let store = &*self.catalog;
            let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
            let reader = &*store.table(t).reader;
            let encoded: Vec<Key> = keys
                .iter()
                .map(|k| Key::encode(def, std::slice::from_ref(k)))
                .collect::<Result<_>>()?;
            let ids = reader.key_owners(self.snapshot.read_ts, &encoded)?;
            let present: Vec<RowId> =
                sorted_ids(&ids.iter().flatten().copied().collect::<Vec<_>>());
            let batch = reader
                .multi_get(
                    self.snapshot.read_ts,
                    &present,
                    Projection::Columns { def, columns },
                )?
                .into_batch()
                .expect("a projected read");
            Ok((ids, batch))
        })?;
        Ok(ids
            .iter()
            .map(|id| {
                let id = (*id)?;
                let r = batch.row_ids.binary_search(&id).ok()?;
                Some((id, batch.columns.iter().map(|c| c.get(r)).collect()))
            })
            .collect())
    }

    /// Reads the existing rows of `keys` (single-column primary keys), deduplicated and in
    /// ascending `RowId` order, directly into a columnar [`Batch`] of `columns`. For a
    /// read-only transaction with at least two keys, batches both the key-tree lookup and the
    /// columnar row fetch under one read guard without materializing intermediate `Vec<Value>`
    /// rows.
    ///
    /// # Errors
    ///
    /// As [`Txn::get_by_pk_projected`].
    pub fn get_many_by_pk_batch(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if self.writes.is_empty() && keys.len() >= 2 {
            return self.guarded(Some(t), || {
                let store = &*self.catalog;
                let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
                crate::chunked::column_positions(def, columns, &[])?;
                let reader = &*store.table(t).reader;
                let encoded: Vec<Key> = keys
                    .iter()
                    .map(|k| Key::encode(def, std::slice::from_ref(k)))
                    .collect::<Result<_>>()?;
                let ids = reader.key_owners(self.snapshot.read_ts, &encoded)?;
                let present = sorted_ids(&ids.into_iter().flatten().collect::<Vec<_>>());
                if present.is_empty() {
                    return Ok(Batch {
                        row_ids: Vec::new(),
                        columns: columns
                            .iter()
                            .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                            .collect(),
                    });
                }
                Ok(reader
                    .multi_get(
                        self.snapshot.read_ts,
                        &present,
                        Projection::Columns { def, columns },
                    )?
                    .into_batch()
                    .expect("a projected read"))
            });
        }
        let col_types: Vec<rizzdb_core::DataType> = self.guarded(Some(t), || {
            let store = &*self.catalog;
            let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
            crate::chunked::column_positions(def, columns, &[])?;
            Ok(columns
                .iter()
                .map(|c| def.columns[c.index()].data_type)
                .collect())
        })?;
        let mut rows: Vec<ProjectedRow> = self
            .get_many_by_pk_projected(t, keys, columns)?
            .into_iter()
            .flatten()
            .collect();
        rows.sort_by_key(|(id, _)| *id);
        rows.dedup_by_key(|(id, _)| *id);
        let mut out_cols: Vec<rizzdb_core::Column> = col_types
            .into_iter()
            .map(|dt| rizzdb_core::Column::with_capacity(dt, rows.len()))
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, values) in rows {
            row_ids.push(id);
            for (col, v) in out_cols.iter_mut().zip(&values) {
                col.push(v);
            }
        }
        Ok(Batch {
            row_ids,
            columns: out_cols,
        })
    }

    /// The overlaid view of a table, in `RowId` order.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || self.scan_unguarded(t))
    }

    /// One chunk of the snapshot's committed rows in `RowId` order: the rows of at most `max`
    /// row chains after `after` (the table's chunked scan; `resume_after` continues it). For
    /// bounded `RowId` range reads of large tables (Phase 13b item 8); unlike [`Txn::scan`] it
    /// does not overlay this transaction's own writes, so a transaction that wrote `t` gets
    /// `Error::Unsupported`.
    ///
    /// `max` is clamped to the engine's `work_batch` (ADR-0019: the reference authority walks
    /// the chains under one hold of its lock, at most `work_batch` items; code review of Phase
    /// 13b item 8, M1). A chunk holds the visible rows among the chains walked, so it may hold
    /// fewer than `max` rows (even none) while `resume_after` is `Some`; only `None` means the
    /// end of the table.
    ///
    /// # Errors
    ///
    /// `Unsupported` for `max == 0` (a chunk of no chains could not tell where to resume) and
    /// for a table this transaction wrote; a storage read error otherwise.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_chunk(
        &self,
        t: TableId,
        after: Option<RowId>,
        max: usize,
    ) -> Result<rizzdb_core::RowChunk> {
        crate::chunked::check_chunk_max(max)?;
        let first = RowId::new(0);
        if self
            .writes
            .range((t, first)..)
            .next()
            .is_some_and(|((w, _), _)| *w == t)
        {
            return Err(Error::Unsupported {
                message: "scan_chunk of a table this transaction wrote".to_owned(),
            });
        }
        let max = max.min(self.engine.work_batch());
        self.guarded(Some(t), || {
            let (conform, authority) = self.resolve(t, |def| Ok(Conformer::of(def)))?;
            // Phase 21: one chunk of the table's scan cursor.
            let mut chunk =
                crate::table::scan_chunk(&*authority.reader, self.snapshot.read_ts, after, max)?;
            conform.in_place(&mut chunk.rows);
            Ok(chunk)
        })
    }

    /// The overlaid rows with key in `range`, in key order (Phase 3; ADR-0025: `range` is a
    /// range of encoded keys of this table, built with [`KeyRange::from_values`] or
    /// [`KeyRange::prefix`], which check its bounds).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || self.scan_range_unguarded(t, range))
    }

    /// [`Txn::scan_range`] as one batch of `columns`, in the storage's key order: `None` when
    /// the transaction has writes to `t` (their overlay is on rows) or `t` is not
    /// column-primary: read [`Txn::scan_range`].
    /// The storage reads only those columns, typed where it holds them so.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`; a storage read error.
    pub fn scan_range_batch(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        if self
            .writes
            .range((t, RowId::new(0))..)
            .next()
            .is_some_and(|((wt, _), _)| *wt == t)
        {
            return Ok(None);
        }
        // A row-primary table's key range reads whole rows, which its caches hold: faster
        // than the same rows decoded column by column.
        let def = self
            .catalog
            .catalog
            .table_def(self.snapshot.catalog_version, t)?;
        if def.storage != rizzdb_core::TableStorage::Column {
            return Ok(None);
        }
        self.scan_range_columns(t, range, columns).map(Some)
    }

    /// **Measurement only** (Phase 25 item A0, the `lsm-reads` kind "key range of 100, ids
    /// only"): [`Txn::scan_range`]'s committed rows projected to `columns` (the storage may
    /// decode only those slots of a stored row), in the storage's key order, as one batch.
    /// It measures the share of the row-image decode in a key range read (decision 6).
    ///
    /// # Errors
    ///
    /// `Unsupported` if the transaction has writes to `t` (no overlay is applied);
    /// `UnknownTable`, `UnknownColumnName`; a storage read error.
    #[doc(hidden)]
    pub fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if self
            .writes
            .range((t, RowId::new(0))..)
            .next()
            .is_some_and(|((wt, _), _)| *wt == t)
        {
            return Err(Error::Unsupported {
                message: "scan_range_columns in a transaction that wrote the table".to_owned(),
            });
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            crate::chunked::column_positions(&def, columns, &[])?;
            let mut out = Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            if range.is_empty() {
                return Ok(out);
            }
            let mut cursor = authority.reader.key_range(
                self.snapshot.read_ts,
                range,
                crate::table::Projection::Columns { def: &def, columns },
            )?;
            loop {
                let chunk = cursor.next_chunk(self.engine.work_batch())?;
                if let crate::table::Fetched::Columns(b) = chunk.fetched {
                    if out.row_ids.is_empty() && !chunk.more {
                        return Ok(b);
                    }
                    let n = b.row_ids.len();
                    out.row_ids.extend_from_slice(&b.row_ids);
                    for (col, src) in out.columns.iter_mut().zip(&b.columns) {
                        col.append(src, 0..n);
                    }
                }
                if !chunk.more {
                    return Ok(out);
                }
            }
        })
    }

    /// The table's visible rows at the snapshot as a batch of `columns` (table columns, in this
    /// order), keeping rows whose `filter` column lies in its range, with the write-set overlay
    /// (Phase 15; the planner's `Scan::TableColumns`): [`Txn::table_columns`] collected into
    /// one batch (Phase 21).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_table_columns(
        &self,
        t: TableId,
        columns: &[ColumnId],
        filter: &[ValueRange],
    ) -> Result<Batch> {
        crate::batch_stream::collect(self.table_columns(t, columns, filter)?)
    }

    /// The table's visible rows at the snapshot as batches of `columns` (table columns, in this
    /// order), `RowId` order, keeping rows whose `filter` column lies in its range, with the
    /// write-set overlay (Phase 21 spec, "Streaming"): each batch has at most
    /// `EngineConfig::stream_batch_rows` rows and at least one unless it is the last. Opening
    /// the stream and each `next()` run under the read guard (`SnapshotTooOld` once the pin is
    /// excluded); no lock is held between calls.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `TypeMismatch` (the filter); a storage read error.
    pub fn table_columns<'t>(
        &'t self,
        t: TableId,
        columns: &'t [ColumnId],
        filter: &'t [ValueRange],
    ) -> Result<crate::BatchStream<'t>> {
        self.table_columns_filtered(t, columns, filter, &[])
    }

    /// Like [`Txn::table_columns`], additionally pushing `text_filters` (`LIKE` / `NOT LIKE`)
    /// into the storage scan.
    ///
    /// # Errors
    ///
    /// As [`Txn::table_columns`].
    pub fn table_columns_filtered<'t>(
        &'t self,
        t: TableId,
        columns: &'t [ColumnId],
        filter: &'t [ValueRange],
        text_filters: &'t [rizzdb_core::TextFilter],
    ) -> Result<crate::BatchStream<'t>> {
        self.guarded(Some(t), || {
            crate::BatchStream::open_filtered(self, t, Some(columns), false, filter, text_filters)
        })
    }

    /// [`Txn::table_columns`] over whole rows: every column of the snapshot's definition, no
    /// filter.
    ///
    /// # Errors
    ///
    /// `UnknownTable`; a storage read error.
    pub fn rows<'t>(&'t self, t: TableId) -> Result<crate::BatchStream<'t>> {
        self.guarded(Some(t), || {
            crate::BatchStream::open(self, t, None, true, &[])
        })
    }

    /// [`Txn::rows`] as batches of `columns` only (table columns of the snapshot's definition,
    /// in this order): the whole-row read path (the planner's `Scan::RowFull`), without
    /// building the other columns.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`; a storage read error.
    pub fn rows_columns<'t>(
        &'t self,
        t: TableId,
        columns: &'t [ColumnId],
    ) -> Result<crate::BatchStream<'t>> {
        self.guarded(Some(t), || {
            crate::BatchStream::open(self, t, Some(columns), true, &[])
        })
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR-0008); `NotCovered` if the index cannot answer this snapshot.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        self.guarded(None, || self.index_lookup_unguarded(i, value, true))
    }

    /// [`Txn::index_lookup`] without the re-attach wait: `NotCovered` at once while the index
    /// does not cover the snapshot (the automatic planner, which then falls back to the row
    /// store; Phase 11 spec, "Queries during a rebuild").
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn try_index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        self.guarded(None, || self.index_lookup_unguarded(i, value, false))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this order)
    /// (Phase 7c spec, "Index scan returning a batch").
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(None, || self.index_scan_unguarded(i, value, columns, true))
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the bitmap index (Phase 7c spec, "Facet counts").
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn facet_counts(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        self.guarded(None, || self.facet_counts_unguarded(i))
    }

    /// The index lookup computed from the row store: the reference and fallback path.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn lookup_by_scan(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        self.guarded(None, || self.lookup_by_scan_unguarded(i, value))
    }

    /// The facet counts computed from the row store: the reference and fallback path.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn facets_by_scan(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        self.guarded(None, || self.facets_by_scan_unguarded(i))
    }

    /// Resolves a table name in the snapshot's catalog.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn table(&self, name: &str) -> Result<TableId> {
        self.guarded(None, || self.table_unguarded(name))
    }

    /// The table's definition in the snapshot's catalog.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn table_def(&self, t: TableId) -> Result<rizzdb_core::TableDef> {
        self.guarded(None, || self.table_def_unguarded(t))
    }

    /// Resolves table `t` in the transaction's catalog snapshot (no lock): runs `f` on its
    /// definition (catalog work only) and clones its table handle (Phase 8 spec, "Catalog and
    /// tables"; Phase 21 spec, "Catalog snapshot").
    fn resolve<R>(
        &self,
        t: TableId,
        f: impl FnOnce(&rizzdb_core::TableDef) -> Result<R>,
    ) -> Result<(R, Arc<Table>)> {
        let store = &*self.catalog;
        let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
        let r = f(def)?;
        Ok((r, store.table(t).clone()))
    }

    /// A table already resolved in the snapshot's catalog (tables are never dropped).
    pub(crate) fn authority_of(&self, t: TableId) -> Arc<Table> {
        self.catalog.table(t).clone()
    }

    /// The reads of a table already resolved in the snapshot's catalog.
    pub(crate) fn reader_of(&self, t: TableId) -> Arc<dyn TableReader> {
        self.authority_of(t).reader.clone()
    }

    /// Phase 16: what turns committed rows (stored under any definition of `t`) into rows of
    /// the snapshot's definition; a no-op for a table without schema changes at the snapshot
    /// (rows of such a table are stored with its creation's slot count).
    pub(crate) fn conformer(&self, t: TableId) -> Result<Conformer> {
        let store = &*self.catalog;
        let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
        Ok(Conformer::of(def))
    }

    /// The overlaid row with this id.
    fn overlaid(
        &self,
        authority: &dyn TableReader,
        t: TableId,
        id: RowId,
        conform: &Conformer,
    ) -> Result<Option<Row>> {
        match self.writes.get(&(t, id)) {
            Some(WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)) => {
                Ok(Some(row.clone()))
            }
            Some(WriteOp::Delete(..)) => Ok(None),
            None => Ok(conform.opt(authority.get(self.snapshot.read_ts, id)?)),
        }
    }

    /// [`Txn::overlaid`] with the encoded length of the committed version a write to the row
    /// would supersede: the version read at `read_ts` (first-committer-wins makes it the one
    /// the commit supersedes), carried over from an earlier own update; `None` for an own
    /// insert. Phase 22: and that version's commit timestamp (a patch's `base_ts`), read
    /// through `multi_get` or carried over from an own patch (`None` after an own insert or
    /// update, which keep the full image).
    fn overlaid_with_prev(
        &self,
        authority: &dyn TableReader,
        t: TableId,
        id: RowId,
    ) -> Result<Option<Overlaid>> {
        Ok(match self.writes.get(&(t, id)) {
            Some(WriteOp::Insert(row)) => Some((row.clone(), None, None)),
            Some(WriteOp::Update(row, len)) => Some((row.clone(), Some(*len), None)),
            Some(WriteOp::Patch(row, _, len, base)) => Some((row.clone(), Some(*len), Some(*base))),
            Some(WriteOp::Delete(..)) => None,
            // `prev.len` is the stored row's (review 1 finding 4), the row the snapshot's.
            None => {
                let conform = self.conformer(t)?;
                authority
                    .multi_get(self.snapshot.read_ts, &[id], crate::table::Projection::Rows)?
                    .into_rows()
                    .pop()
                    .map(|(_, ts, row)| {
                        let len = encoded_len(&row);
                        (conform.row(row), Some(len), Some(ts))
                    })
            }
        })
    }

    /// The snapshot's definition of `t`, a table already resolved in it.
    pub(crate) fn def_of(&self, t: TableId) -> Result<&rizzdb_core::TableDef> {
        self.catalog
            .catalog
            .table_def(self.snapshot.catalog_version, t)
    }

    /// The overlaid row holding the encoded `key`: the committed row holding it at `read_ts`
    /// unless the transaction rewrote it, or an own inserted or updated row holding it. At most one row holds a key in the overlaid view; the lowest `RowId` wins, as in P0.
    fn overlaid_by_key(
        &self,
        authority: &dyn TableReader,
        t: TableId,
        key: &Key,
    ) -> Result<Option<(RowId, Row)>> {
        let conform = self.conformer(t)?;
        let committed = authority
            .get_by_key(self.snapshot.read_ts, key)?
            .filter(|(id, _)| !self.writes.contains_key(&(t, *id)))
            .map(|(id, row)| (id, conform.row(row)));
        // The own row holding the key, through the key count (key bytes compare as the key
        // slots' values do: a key encoding is canonical).
        let own = self
            .own_keys
            .get(&t)
            .and_then(|keys| keys.get(key))
            .map(|(_, id)| match self.writes.get(&(t, *id)) {
                Some(WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)) => {
                    (*id, row.clone())
                }
                op => unreachable!("engine bug: a counted key over {op:?}"),
            });
        Ok(match (committed, own) {
            (Some(c), Some(o)) => Some(if c.0 < o.0 { c } else { o }),
            (c, o) => c.or(o),
        })
    }

    /// Every committed row of `t` visible at `read_ts`, read in chunks of `work_batch` rows
    /// (ADR-0019), as the snapshot's definition reads them.
    pub(crate) fn scan_committed(
        &self,
        authority: &dyn TableReader,
        t: TableId,
    ) -> Result<Vec<(RowId, Row)>> {
        let conform = self.conformer(t)?;
        let rows =
            crate::table::read_all(authority, self.snapshot.read_ts, self.engine.work_batch())?;
        Ok(conform.rows(rows))
    }

    /// The overlaid row with this id.
    fn get_unguarded(&self, t: TableId, id: RowId) -> Result<Option<Row>> {
        let (conform, authority) = self.resolve(t, |def| Ok(Conformer::of(def)))?;
        self.overlaid(&*authority.reader, t, id, &conform)
    }

    /// The overlaid row with this primary key.
    fn get_by_pk_unguarded(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        let store = &*self.catalog;
        let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
        let encoded = Key::encode(def, key)?;
        let reader = &*store.table(t).reader;
        if self.writes.is_empty() {
            let conform = Conformer::of(def);
            return Ok(reader
                .get_by_key(self.snapshot.read_ts, &encoded)?
                .map(|(id, row)| (id, conform.row(row))));
        }
        self.overlaid_by_key(reader, t, &encoded)
    }

    /// The overlaid view of a table, in `RowId` order.
    fn scan_unguarded(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        let ((), authority) = self.resolve(t, |_| Ok(()))?;
        let committed = self.scan_committed(&*authority.reader, t)?;
        Ok(overlay(committed, &self.writes, t, |_| true))
    }

    /// The overlaid rows with key in `range`, in key order (Phase 3): catalog check, bound types,
    /// then an empty range returns no rows.
    fn scan_range_unguarded(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        let store = &*self.catalog;
        let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let reader = &*store.table(t).reader;
        // Phase 21: the table's key-range cursor, collected.
        let mut cursor =
            reader.key_range(self.snapshot.read_ts, range, crate::table::Projection::Rows)?;
        let mut found = Vec::new();
        loop {
            let chunk = cursor.next_chunk(self.engine.work_batch())?;
            found.extend(
                chunk
                    .fetched
                    .into_rows()
                    .into_iter()
                    .map(|(id, _, row)| (id, row)),
            );
            if !chunk.more {
                break;
            }
        }
        let conform = Conformer::of(def);
        let committed = conform.rows(found);
        // Phase 36: `key_range` already emits rows in primary-key order; when the transaction
        // has no buffered writes to `t`, skip both overlay and re-sorting.
        let has_table_writes = self
            .writes
            .range((t, RowId::new(0))..)
            .next()
            .is_some_and(|((wt, _), _)| *wt == t);
        if !has_table_writes {
            return Ok(committed);
        }
        let def = self.def_of(t)?;
        let mut rows = overlay(committed, &self.writes, t, |row| {
            range.contains(&def.key_of(row))
        });
        // Key order is the order of the key columns' value tuples (ADR-0025's order
        // property): sort by them, without encoding a key per row (Phase 22 measurement).
        rows.sort_by(|a, b| {
            def.primary_key
                .iter()
                // slot: key columns are never dropped, and the rows are conformed
                .map(|c| a.1.values()[c.index()].cmp(&b.1.values()[c.index()]))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(rows)
    }

    /// Inserts a row, allocating a new `RowId` once every check passed.
    pub fn insert(&mut self, t: TableId, row: Row) -> Result<RowId> {
        self.writable()?;
        self.enter()?;
        let checked = self.insert_check(t, &row);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        let (indexed, key) = checked?;
        let id = RowId::new(self.catalog.table(t).sink.allocate_sequence());
        self.writes.insert((t, id), WriteOp::Insert(row));
        self.add_own_key(t, key, id);
        self.indexes.record(t, id, indexed);
        Ok(id)
    }

    /// Counts a row that entered the write set with `key` (an `Insert`, or the first `Update`
    /// or `Patch` of a committed row).
    fn add_own_key(&mut self, t: TableId, key: Key, id: RowId) {
        let (n, lowest) = self
            .own_keys
            .entry(t)
            .or_default()
            .entry(key)
            .or_insert((0, id));
        *n += 1;
        *lowest = (*lowest).min(id);
    }

    /// Uncounts a row of the write set with `key` that left it or became a `Delete`.
    ///
    /// Called after `writes` changed: row `id` is no longer among the rows counted.
    fn remove_own_key(&mut self, t: TableId, key: &Key, id: RowId) {
        let keys = self
            .own_keys
            .get_mut(&t)
            .expect("engine bug: a write without its key");
        let (n, lowest) = keys
            .get_mut(key)
            .expect("engine bug: a write without its key");
        *n -= 1;
        if *n == 0 {
            keys.remove(key);
        } else if *lowest == id {
            // Several own rows held the key (only where uniqueness is not enforced): the
            // lowest of the others, found among the table's writes.
            let def = self
                .catalog
                .catalog
                .table_def(self.snapshot.catalog_version, t)
                .expect("engine bug: a write to a table outside the snapshot");
            *lowest = self
                .writes
                .range((t, RowId::new(0))..)
                .take_while(|((wt, _), _)| *wt == t)
                .find_map(|((_, other), op)| match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)
                        if *other != id && def.key_of(row) == *key =>
                    {
                        Some(*other)
                    }
                    _ => None,
                })
                .expect("engine bug: a counted key without its row");
        }
    }

    /// The checks of [`Txn::insert`]: catalog, row, then uniqueness at the snapshot through
    /// `key_owner` (ADR-0017) and the own writes; returns the row's key too.
    fn insert_check(&self, t: TableId, row: &Row) -> Result<(IndexWrite, Key)> {
        // Phase 43: borrow `&TableDef` and `&Table` directly from `&*self.catalog` (zero
        // `Arc<Table>` clone per inserted row).
        let store = &*self.catalog;
        let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
        def.check_row(row)?;
        let key = def.key_of(row);
        let authority = store.table(t);
        let committed = authority
            .reader
            .key_owner(self.snapshot.read_ts, &key)?
            .filter(|id| !self.writes.contains_key(&(t, *id)))
            .filter(|_| !self.engine.config.test_break_uniqueness());
        // An own row with the key (key bytes compare as the key slots' values do: a key
        // encoding is canonical, one NaN and no -0.0).
        let own = self
            .own_keys
            .get(&t)
            .is_some_and(|keys| keys.contains_key(&key));
        if committed.is_some() || own {
            return Err(Error::DuplicateKey { table: t });
        }
        let indexed = self.index_check(t, None, None, false, Some(row), authority)?;
        Ok((indexed, key))
    }

    /// Replaces a visible row; the primary key must not change.
    pub fn update(&mut self, t: TableId, id: RowId, row: Row) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let checked = self.update_check(t, id, &row);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        let (prev_len, indexed, key) = checked?;
        let op = match prev_len {
            None => WriteOp::Insert(row),
            Some(len) => WriteOp::Update(row, len),
        };
        // A visible row's write is no `Delete`: a row without one enters the key count.
        if self.writes.insert((t, id), op).is_none() {
            self.add_own_key(t, key, id);
        }
        self.indexes.record(t, id, indexed);
        Ok(())
    }

    /// Phase 22 (ADR-0027): replaces the slots in `changes` of a visible row and keeps the
    /// others. The after-image is the row as this transaction sees it (its own write, else the
    /// committed version at `read_ts`, conformed to the snapshot's definition) with `changes`
    /// applied. It logs a `Patch` of the changed slots unless the row's write is already an
    /// `Insert` or `Update` of this transaction (then the full image is kept, as `update`
    /// does); patches of one row merge (the union of their slots, the first's `base_ts`).
    /// A slot that keeps its value is still a change.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` for an empty `changes` or an unknown, dropped or repeated slot;
    /// `Unsupported` for an insert-only table; `RowNotFound`; `PrimaryKeyChanged` if `changes`
    /// names a key column; `TypeMismatch` / `NullViolation` per slot; the read's errors
    /// (`SnapshotTooOld`, `Io`, `StorageCorrupted`); `ReadOnlyTransaction`.
    pub fn update_columns(
        &mut self,
        t: TableId,
        id: RowId,
        changes: &[(ColumnId, Value)],
    ) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let checked = self.update_columns_check(t, id, changes);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        let ((after, prev_len, base_ts), indexed, key) = checked?;
        let mut changed: Vec<ColumnId> = changes.iter().map(|(c, _)| *c).collect();
        changed.sort_unstable();
        let op = match (self.writes.get(&(t, id)), prev_len, base_ts) {
            (Some(WriteOp::Insert(_)) | None, None, _) => WriteOp::Insert(after),
            (Some(WriteOp::Update(..)), Some(len), _) => WriteOp::Update(after, len),
            (Some(WriteOp::Patch(_, earlier, ..)), Some(len), Some(base)) => {
                changed.extend(earlier);
                changed.sort_unstable();
                changed.dedup();
                WriteOp::Patch(after, changed, len, base)
            }
            (None, Some(len), Some(base)) => WriteOp::Patch(after, changed, len, base),
            (op, _, _) => unreachable!("engine bug: update_columns over {op:?}"),
        };
        self.writes.insert((t, id), op);
        if let Some(key) = key {
            self.add_own_key(t, key, id);
        }
        self.indexes.record(t, id, indexed);
        Ok(())
    }

    /// The checks of [`Txn::update_columns`]: the slots (under the catalog hold), the table's
    /// storage, the row's read; returns the after-image and what `overlaid_with_prev` reports,
    /// and the row's key if the row has no write yet (it enters `own_keys`).
    fn update_columns_check(
        &self,
        t: TableId,
        id: RowId,
        changes: &[(ColumnId, Value)],
    ) -> Result<(Overlaid, IndexWrite, Option<Key>)> {
        let (checks, authority) = self.resolve(t, |def| {
            if changes.is_empty() {
                return Err(Error::InvalidSchema {
                    message: "update_columns without changes".to_owned(),
                });
            }
            let mut seen = BTreeSet::new();
            for (c, _) in changes {
                if c.index() >= def.columns.len() || def.is_dropped(*c) || !seen.insert(*c) {
                    return Err(Error::InvalidSchema {
                        message: format!(
                            "update_columns of an unknown, dropped or repeated slot {c}"
                        ),
                    });
                }
            }
            // The value checks come after `RowNotFound`, as `update`'s row check does.
            let values = changes.iter().try_for_each(|(c, v)| {
                if def.is_key_column(*c) {
                    return Err(Error::PrimaryKeyChanged { table: t, row: id });
                }
                match v {
                    Value::Null if !def.columns[c.index()].nullable => {
                        Err(Error::NullViolation { column: *c })
                    }
                    Value::Null => Ok(()),
                    v if !def.columns[c.index()].data_type.admits(v) => {
                        Err(Error::TypeMismatch { column: *c })
                    }
                    _ => Ok(()),
                }
            });
            Ok(values)
        })?;
        unsupported(&*authority.sink, t, "update")?;
        let Some((current, prev_len, base_ts)) =
            self.overlaid_with_prev(&*authority.reader, t, id)?
        else {
            return Err(Error::RowNotFound { table: t, row: id });
        };
        checks?;
        let mut values = current.values().to_vec();
        for (c, v) in changes {
            // slot: the current row is conformed to the snapshot's definition, which has `c`
            values[c.index()] = v.clone();
        }
        let after = Row::new(values);
        let ixs = self.ordered_of(t)?;
        let skip_index = prev_len.is_some()
            && ixs.iter().all(|ix| {
                !ix.unique
                    && !ix
                        .columns()
                        .iter()
                        .any(|c| changes.iter().any(|(ch, _)| ch == c))
            });
        let indexed = if skip_index {
            IndexWrite::default()
        } else {
            self.index_check_with(
                t,
                Some(id),
                Some(&current),
                prev_len.is_some(),
                Some(&after),
                &authority,
                &ixs,
            )?
        };
        let key = if self.writes.contains_key(&(t, id)) {
            None
        } else {
            Some(self.def_of(t)?.key_of(&after))
        };
        Ok(((after, prev_len, base_ts), indexed, key))
    }

    /// Updates each visible row in `ids` by replacing `changed` columns with the values written
    /// by `compute(current_row, out_values)`, reading committed rows in sorted `RowId` batches
    /// (`multi_get`) and logging `Patch` records (ADR-0027) for committed rows.
    ///
    /// Invisible `ids` are skipped; returns the number of rows updated.
    ///
    /// # Errors
    ///
    /// As [`Txn::update_columns`], plus any error returned by `compute`.
    pub fn update_batch_with<F>(
        &mut self,
        t: TableId,
        ids: &[RowId],
        changed: &[ColumnId],
        mut compute: F,
    ) -> Result<usize>
    where
        F: FnMut(&Row, &mut [Value]) -> Result<()>,
    {
        const BATCH: usize = 2048;
        self.writable()?;
        self.enter()?;
        let (def, authority) = self.resolve(t, |def| {
            if changed.is_empty() {
                return Err(Error::InvalidSchema {
                    message: "update_batch_with without changes".to_owned(),
                });
            }
            let mut seen = BTreeSet::new();
            for &c in changed {
                if c.index() >= def.columns.len() || def.is_dropped(c) || !seen.insert(c) {
                    return Err(Error::InvalidSchema {
                        message: format!(
                            "update_batch_with of an unknown, dropped or repeated slot {c}"
                        ),
                    });
                }
            }
            Ok(def.clone())
        })?;
        unsupported(&*authority.sink, t, "update")?;
        if ids.is_empty() {
            return Ok(0);
        }
        let ids = sorted_ids(ids);
        let mut changed_sorted = changed.to_vec();
        changed_sorted.sort_unstable();
        let ixs = self.ordered_of(t)?;
        let has_unique = ixs.iter().any(|ix| ix.unique);
        let skip_index = ixs.is_empty()
            || (!has_unique
                && ixs
                    .iter()
                    .all(|ix| !ix.columns().iter().any(|c| changed_sorted.contains(c))));
        let conform = Conformer::of(&def);
        let mut new_vals = vec![Value::Null; changed.len()];
        let mut affected = 0usize;
        let mut committed_ids = Vec::with_capacity(BATCH);

        for chunk in ids.chunks(BATCH) {
            committed_ids.clear();
            for &id in chunk {
                if !self.writes.contains_key(&(t, id)) {
                    committed_ids.push(id);
                }
            }
            let fetched = if committed_ids.is_empty() {
                Vec::new()
            } else {
                let rows = authority
                    .reader
                    .multi_get(
                        self.snapshot.read_ts,
                        &committed_ids,
                        crate::table::Projection::Rows,
                    )?
                    .into_rows();
                self.pin.check_live()?;
                rows
            };
            let mut committed = fetched.into_iter().peekable();
            for &id in chunk {
                let (current, prev_len, base_ts, had_write) = match self.writes.get(&(t, id)) {
                    Some(WriteOp::Insert(row)) => (row.clone(), None, None, true),
                    Some(WriteOp::Update(row, len)) => (row.clone(), Some(*len), None, true),
                    Some(WriteOp::Patch(row, _, len, base)) => {
                        (row.clone(), Some(*len), Some(*base), true)
                    }
                    Some(WriteOp::Delete(..)) => continue,
                    None => {
                        let Some((_, ts, raw)) = committed.next_if(|(c, _, _)| *c == id) else {
                            continue;
                        };
                        let len = encoded_len(&raw);
                        (conform.row(raw), Some(len), Some(ts), false)
                    }
                };
                for &c in changed {
                    if def.is_key_column(c) {
                        return Err(Error::PrimaryKeyChanged { table: t, row: id });
                    }
                }
                compute(&current, &mut new_vals)?;
                for (&c, v) in changed.iter().zip(&new_vals) {
                    match v {
                        Value::Null if !def.columns[c.index()].nullable => {
                            return Err(Error::NullViolation { column: c });
                        }
                        Value::Null => {}
                        v if !def.columns[c.index()].data_type.admits(v) => {
                            return Err(Error::TypeMismatch { column: c });
                        }
                        _ => {}
                    }
                }
                let mut values = current.values().to_vec();
                for (&c, v) in changed.iter().zip(&new_vals) {
                    values[c.index()] = v.clone();
                }
                let after = Row::new(values);
                let indexed = if skip_index && prev_len.is_some() {
                    IndexWrite::default()
                } else {
                    let w = self.index_check_with(
                        t,
                        Some(id),
                        Some(&current),
                        prev_len.is_some(),
                        Some(&after),
                        &authority,
                        &ixs,
                    )?;
                    if has_unique {
                        self.pin.check_live()?;
                    }
                    w
                };
                let key = if had_write {
                    None
                } else {
                    Some(def.key_of(&after))
                };
                let op = match (self.writes.get(&(t, id)), prev_len, base_ts) {
                    (Some(WriteOp::Insert(_)) | None, None, _) => WriteOp::Insert(after),
                    (Some(WriteOp::Update(..)), Some(len), _) => WriteOp::Update(after, len),
                    (Some(WriteOp::Patch(_, earlier, ..)), Some(len), Some(base)) => {
                        let mut merged = changed_sorted.clone();
                        merged.extend(earlier);
                        merged.sort_unstable();
                        merged.dedup();
                        WriteOp::Patch(after, merged, len, base)
                    }
                    (None, Some(len), Some(base)) => {
                        WriteOp::Patch(after, changed_sorted.clone(), len, base)
                    }
                    (op, _, _) => unreachable!("engine bug: update_batch_with over {op:?}"),
                };
                self.writes.insert((t, id), op);
                if let Some(key) = key {
                    self.add_own_key(t, key, id);
                }
                if !skip_index || prev_len.is_none() {
                    self.indexes.record(t, id, indexed);
                }
                affected += 1;
            }
        }
        Ok(affected)
    }

    /// Deletes each visible row in `ids`, reading committed rows in sorted `RowId` batches
    /// (`multi_get`) instead of one point read per row.
    ///
    /// Invisible `ids` are skipped; returns the number of rows deleted.
    ///
    /// # Errors
    ///
    /// As [`Txn::delete`].
    pub fn delete_batch(&mut self, t: TableId, ids: &[RowId]) -> Result<usize> {
        const BATCH: usize = 2048;
        self.writable()?;
        self.enter()?;
        let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
        unsupported(&*authority.sink, t, "delete")?;
        if ids.is_empty() {
            return Ok(0);
        }
        let ids = sorted_ids(ids);
        let ixs = self.ordered_of(t)?;
        let conform = Conformer::of(&def);
        let mut affected = 0usize;
        let mut committed_ids = Vec::with_capacity(BATCH);

        for chunk in ids.chunks(BATCH) {
            committed_ids.clear();
            for &id in chunk {
                if !self.writes.contains_key(&(t, id)) {
                    committed_ids.push(id);
                }
            }
            let fetched = if committed_ids.is_empty() {
                Vec::new()
            } else {
                let rows = authority
                    .reader
                    .multi_get(
                        self.snapshot.read_ts,
                        &committed_ids,
                        crate::table::Projection::Rows,
                    )?
                    .into_rows();
                self.pin.check_live()?;
                rows
            };
            let mut committed = fetched.into_iter().peekable();
            for &id in chunk {
                let (current, prev_len) = match self.writes.get(&(t, id)) {
                    Some(WriteOp::Insert(row)) => (row.clone(), None),
                    Some(WriteOp::Update(row, len)) | Some(WriteOp::Patch(row, _, len, _)) => {
                        (row.clone(), Some(*len))
                    }
                    Some(WriteOp::Delete(..)) => continue,
                    None => {
                        let Some((_, _, raw)) = committed.next_if(|(c, _, _)| *c == id) else {
                            continue;
                        };
                        let len = encoded_len(&raw);
                        (conform.row(raw), Some(len))
                    }
                };
                let key = def.key_of(&current);
                match prev_len {
                    None => {
                        if self.writes.remove(&(t, id)).is_some() {
                            self.remove_own_key(t, &key, id);
                        }
                        self.indexes.forget(t, id);
                    }
                    Some(len) => {
                        let indexed = if !ixs.is_empty() && !self.indexes.has_old(t, id) {
                            IndexWrite {
                                old: Some(rizzdb_index::ordered::old_entries(
                                    &ixs, &def, &current, id,
                                )),
                                ..IndexWrite::default()
                            }
                        } else {
                            IndexWrite::default()
                        };
                        if self
                            .writes
                            .insert((t, id), WriteOp::Delete(key.clone(), len))
                            .is_some()
                        {
                            self.remove_own_key(t, &key, id);
                        }
                        self.indexes.record(t, id, indexed);
                    }
                }
                affected += 1;
            }
        }
        Ok(affected)
    }

    /// One-pass predicate update over a table's committed rows (with `pushdown` evaluated on
    /// projected slots before decoding non-matching rows) overlaid with this transaction's own
    /// writes. Avoids a second read pass when a full-table scan is needed on row-primary storage.
    ///
    /// # Errors
    ///
    /// As [`Txn::update_batch_with`].
    pub fn update_rows_where<P, F>(
        &mut self,
        t: TableId,
        changed: &[ColumnId],
        pushdown: &[rizzdb_core::ValueRange],
        mut predicate: P,
        mut compute: F,
    ) -> Result<usize>
    where
        P: FnMut(&Row) -> bool,
        F: FnMut(&Row, &mut [Value]) -> Result<()>,
    {
        self.enter()?;
        let (def, authority) = self.resolve(t, |def| {
            if changed.is_empty() {
                return Err(Error::InvalidSchema {
                    message: "update_rows_where without changes".to_owned(),
                });
            }
            let mut seen = BTreeSet::new();
            for &c in changed {
                if c.index() >= def.columns.len() || def.is_dropped(c) || !seen.insert(c) {
                    return Err(Error::InvalidSchema {
                        message: format!(
                            "update_rows_where of an unknown, dropped or repeated slot {c}"
                        ),
                    });
                }
            }
            Ok(def.clone())
        })?;
        let mut changed_sorted = changed.to_vec();
        changed_sorted.sort_unstable();
        let ixs = self.ordered_of(t)?;
        let has_unique = ixs.iter().any(|ix| ix.unique);
        let skip_index = ixs.is_empty()
            || (!has_unique
                && ixs
                    .iter()
                    .all(|ix| !ix.columns().iter().any(|c| changed_sorted.contains(c))));
        let conform = Conformer::of(&def);
        let had_own: BTreeSet<RowId> = self
            .writes
            .range((t, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == t)
            .map(|((_, id), _)| *id)
            .collect();
        let mut new_vals = vec![Value::Null; changed.len()];
        let mut write_checked = false;
        let mut affected = 0usize;
        let work_batch = self.engine.work_batch();

        let mut scan =
            authority
                .reader
                .scan_rows_filtered(self.snapshot.read_ts, &def, pushdown)?;
        loop {
            let chunk = scan.next_chunk(work_batch)?;
            self.pin.check_live()?;
            for (id, ts, raw) in chunk.fetched.into_rows() {
                if had_own.contains(&id) {
                    continue;
                }
                let raw_len = encoded_len(&raw);
                let current = conform.row(raw);
                if !predicate(&current) {
                    continue;
                }
                if !write_checked {
                    self.writable()?;
                    unsupported(&*authority.sink, t, "update")?;
                    write_checked = true;
                }
                for &c in changed {
                    if def.is_key_column(c) {
                        return Err(Error::PrimaryKeyChanged { table: t, row: id });
                    }
                }
                compute(&current, &mut new_vals)?;
                for (&c, v) in changed.iter().zip(&new_vals) {
                    match v {
                        Value::Null if !def.columns[c.index()].nullable => {
                            return Err(Error::NullViolation { column: c });
                        }
                        Value::Null => {}
                        v if !def.columns[c.index()].data_type.admits(v) => {
                            return Err(Error::TypeMismatch { column: c });
                        }
                        _ => {}
                    }
                }
                let mut values = current.values().to_vec();
                for (&c, v) in changed.iter().zip(&new_vals) {
                    values[c.index()] = v.clone();
                }
                let after = Row::new(values);
                let indexed = if skip_index {
                    IndexWrite::default()
                } else {
                    let w = self.index_check_with(
                        t,
                        Some(id),
                        Some(&current),
                        true,
                        Some(&after),
                        &authority,
                        &ixs,
                    )?;
                    if has_unique {
                        self.pin.check_live()?;
                    }
                    w
                };
                let key = def.key_of(&after);
                self.writes.insert(
                    (t, id),
                    WriteOp::Patch(after, changed_sorted.clone(), raw_len, ts),
                );
                self.add_own_key(t, key, id);
                if !skip_index {
                    self.indexes.record(t, id, indexed);
                }
                affected += 1;
            }
            if !chunk.more {
                break;
            }
        }
        drop(scan);

        for id in had_own {
            let (current, prev_len, base_ts) = match self.writes.get(&(t, id)) {
                Some(WriteOp::Insert(row)) => (row.clone(), None, None),
                Some(WriteOp::Update(row, len)) => (row.clone(), Some(*len), None),
                Some(WriteOp::Patch(row, _, len, base)) => (row.clone(), Some(*len), Some(*base)),
                Some(WriteOp::Delete(..)) | None => continue,
            };
            if !predicate(&current) {
                continue;
            }
            if !write_checked {
                self.writable()?;
                unsupported(&*authority.sink, t, "update")?;
                write_checked = true;
            }
            for &c in changed {
                if def.is_key_column(c) {
                    return Err(Error::PrimaryKeyChanged { table: t, row: id });
                }
            }
            compute(&current, &mut new_vals)?;
            for (&c, v) in changed.iter().zip(&new_vals) {
                match v {
                    Value::Null if !def.columns[c.index()].nullable => {
                        return Err(Error::NullViolation { column: c });
                    }
                    Value::Null => {}
                    v if !def.columns[c.index()].data_type.admits(v) => {
                        return Err(Error::TypeMismatch { column: c });
                    }
                    _ => {}
                }
            }
            let mut values = current.values().to_vec();
            for (&c, v) in changed.iter().zip(&new_vals) {
                values[c.index()] = v.clone();
            }
            let after = Row::new(values);
            let indexed = if skip_index && prev_len.is_some() {
                IndexWrite::default()
            } else {
                let w = self.index_check_with(
                    t,
                    Some(id),
                    Some(&current),
                    prev_len.is_some(),
                    Some(&after),
                    &authority,
                    &ixs,
                )?;
                if has_unique {
                    self.pin.check_live()?;
                }
                w
            };
            let op = match (self.writes.get(&(t, id)), prev_len, base_ts) {
                (Some(WriteOp::Insert(_)) | None, None, _) => WriteOp::Insert(after),
                (Some(WriteOp::Update(..)), Some(len), _) => WriteOp::Update(after, len),
                (Some(WriteOp::Patch(_, earlier, ..)), Some(len), Some(base)) => {
                    let mut merged = changed_sorted.clone();
                    merged.extend(earlier);
                    merged.sort_unstable();
                    merged.dedup();
                    WriteOp::Patch(after, merged, len, base)
                }
                (op, _, _) => unreachable!("engine bug: update_rows_where over {op:?}"),
            };
            self.writes.insert((t, id), op);
            if !skip_index || prev_len.is_none() {
                self.indexes.record(t, id, indexed);
            }
            affected += 1;
        }
        Ok(affected)
    }

    /// One-pass predicate delete over a table's committed rows (with `pushdown` evaluated on
    /// projected slots before decoding non-matching rows) overlaid with this transaction's own
    /// writes. Avoids a second read pass when a full-table scan is needed on row-primary storage.
    ///
    /// # Errors
    ///
    /// As [`Txn::delete_batch`].
    pub fn delete_rows_where<P>(
        &mut self,
        t: TableId,
        pushdown: &[rizzdb_core::ValueRange],
        mut predicate: P,
    ) -> Result<usize>
    where
        P: FnMut(&Row) -> bool,
    {
        self.enter()?;
        let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
        let ixs = self.ordered_of(t)?;
        let conform = Conformer::of(&def);
        let had_own: BTreeSet<RowId> = self
            .writes
            .range((t, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == t)
            .map(|((_, id), _)| *id)
            .collect();
        let mut write_checked = false;
        let mut affected = 0usize;
        let work_batch = self.engine.work_batch();

        let mut scan =
            authority
                .reader
                .scan_rows_filtered(self.snapshot.read_ts, &def, pushdown)?;
        loop {
            let chunk = scan.next_chunk(work_batch)?;
            self.pin.check_live()?;
            for (id, _, raw) in chunk.fetched.into_rows() {
                if had_own.contains(&id) {
                    continue;
                }
                let raw_len = encoded_len(&raw);
                let current = conform.row(raw);
                if !predicate(&current) {
                    continue;
                }
                if !write_checked {
                    self.writable()?;
                    unsupported(&*authority.sink, t, "delete")?;
                    write_checked = true;
                }
                let key = def.key_of(&current);
                let indexed = if !ixs.is_empty() && !self.indexes.has_old(t, id) {
                    IndexWrite {
                        old: Some(rizzdb_index::ordered::old_entries(&ixs, &def, &current, id)),
                        ..IndexWrite::default()
                    }
                } else {
                    IndexWrite::default()
                };
                self.writes.insert((t, id), WriteOp::Delete(key, raw_len));
                self.indexes.record(t, id, indexed);
                affected += 1;
            }
            if !chunk.more {
                break;
            }
        }
        drop(scan);

        for id in had_own {
            let (current, prev_len) = match self.writes.get(&(t, id)) {
                Some(WriteOp::Insert(row)) => (row.clone(), None),
                Some(WriteOp::Update(row, len)) | Some(WriteOp::Patch(row, _, len, _)) => {
                    (row.clone(), Some(*len))
                }
                Some(WriteOp::Delete(..)) | None => continue,
            };
            if !predicate(&current) {
                continue;
            }
            if !write_checked {
                self.writable()?;
                unsupported(&*authority.sink, t, "delete")?;
                write_checked = true;
            }
            let key = def.key_of(&current);
            match prev_len {
                None => {
                    if self.writes.remove(&(t, id)).is_some() {
                        self.remove_own_key(t, &key, id);
                    }
                    self.indexes.forget(t, id);
                }
                Some(len) => {
                    let indexed = if !ixs.is_empty() && !self.indexes.has_old(t, id) {
                        IndexWrite {
                            old: Some(rizzdb_index::ordered::old_entries(&ixs, &def, &current, id)),
                            ..IndexWrite::default()
                        }
                    } else {
                        IndexWrite::default()
                    };
                    if self
                        .writes
                        .insert((t, id), WriteOp::Delete(key.clone(), len))
                        .is_some()
                    {
                        self.remove_own_key(t, &key, id);
                    }
                    self.indexes.record(t, id, indexed);
                }
            }
            affected += 1;
        }
        Ok(affected)
    }

    /// The checks of [`Txn::update`]; returns the superseded committed version's length
    /// (`None` if the row is the transaction's own insert) and the row's key.
    fn update_check(
        &self,
        t: TableId,
        id: RowId,
        row: &Row,
    ) -> Result<(Option<u32>, IndexWrite, Key)> {
        // The row check runs under the catalog hold; its error comes after `RowNotFound`.
        let (checked, authority) = self.resolve(t, |def| Ok(def.check_row(row)))?;
        unsupported(&*authority.sink, t, "update")?;
        let Some((current, prev_len, _)) = self.overlaid_with_prev(&*authority.reader, t, id)?
        else {
            return Err(Error::RowNotFound { table: t, row: id });
        };
        checked?;
        let def = self.def_of(t)?;
        let key = def.key_of(&current);
        if def.key_of(row) != key {
            return Err(Error::PrimaryKeyChanged { table: t, row: id });
        }
        let indexed = self.index_check(
            t,
            Some(id),
            Some(&current),
            prev_len.is_some(),
            Some(row),
            &authority,
        )?;
        Ok((prev_len, indexed, key))
    }

    /// Deletes a visible row.
    pub fn delete(&mut self, t: TableId, id: RowId) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let checked = self.delete_check(t, id);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        match checked? {
            (key, None, _) => {
                if self.writes.remove(&(t, id)).is_some() {
                    self.remove_own_key(t, &key, id);
                }
                self.indexes.forget(t, id);
            }
            (key, Some(len), indexed) => {
                // A visible row's write is no `Delete`: an `Update` or `Patch` leaves the count.
                if self
                    .writes
                    .insert((t, id), WriteOp::Delete(key.clone(), len))
                    .is_some()
                {
                    self.remove_own_key(t, &key, id);
                }
                self.indexes.record(t, id, indexed);
            }
        }
        Ok(())
    }

    /// The checks of [`Txn::delete`]; returns the key of the visible row and the superseded
    /// committed version's length (`None`: the transaction's own insert).
    fn delete_check(&self, t: TableId, id: RowId) -> Result<(Key, Option<u32>, IndexWrite)> {
        let ((), authority) = self.resolve(t, |_| Ok(()))?;
        unsupported(&*authority.sink, t, "delete")?;
        let Some((current, prev_len, _)) = self.overlaid_with_prev(&*authority.reader, t, id)?
        else {
            return Err(Error::RowNotFound { table: t, row: id });
        };
        let indexed = self.index_check(
            t,
            Some(id),
            Some(&current),
            prev_len.is_some(),
            None,
            &authority,
        )?;
        Ok((self.def_of(t)?.key_of(&current), prev_len, indexed))
    }

    /// Phase 23: table `t`'s ordered indexes at the snapshot, as the write path encodes them
    /// (empty for a table without any).
    fn ordered_of(&self, t: TableId) -> Result<Vec<OrderedIx>> {
        let def = self.def_of(t)?;
        Ok(ordered_of_table(
            &self.catalog.catalog,
            self.snapshot.catalog_version,
            def,
        ))
    }

    /// Phase 23 (ADR-0029 decisions 4–5): the index check of a write of row `id` (`None`: an
    /// insert) whose overlaid version is `current` (`committed`: it is the committed version
    /// the write supersedes) and whose after-image is `after` (`None`: a delete). Records the
    /// committed version's entries at the row's first touch; for each unique index whose
    /// non-NULL tuple `after` takes (a tuple `current` does not hold), probes the snapshot
    /// (skipping rows this transaction rewrote; review round 1, finding 5: a dropped index is
    /// not in the snapshot's list) and the own rows: `UniqueViolation` if either holds it.
    fn index_check(
        &self,
        t: TableId,
        id: Option<RowId>,
        current: Option<&Row>,
        committed: bool,
        after: Option<&Row>,
        authority: &Table,
    ) -> Result<IndexWrite> {
        let ixs = self.ordered_of(t)?;
        self.index_check_with(t, id, current, committed, after, authority, &ixs)
    }

    #[allow(clippy::too_many_arguments)]
    fn index_check_with(
        &self,
        t: TableId,
        id: Option<RowId>,
        current: Option<&Row>,
        committed: bool,
        after: Option<&Row>,
        authority: &Table,
        ixs: &[OrderedIx],
    ) -> Result<IndexWrite> {
        if ixs.is_empty() {
            return Ok(IndexWrite::default());
        }
        let def = self.def_of(t)?;
        let mut w = IndexWrite::default();
        if let (Some(id), Some(current)) = (id, current)
            && committed
            && !self.indexes.has_old(t, id)
        {
            w.old = Some(rizzdb_index::ordered::old_entries(ixs, def, current, id));
        }
        let Some(after) = after else {
            return Ok(w);
        };
        for ix in ixs.iter().filter(|ix| ix.unique) {
            let (prefix, null) = ix.prefix(def, after);
            if null {
                continue;
            }
            let held = current.is_some_and(|c| ix.prefix(def, c).0 == prefix);
            if !held {
                // The flag before the probe: a probe that may have missed backfilled entries
                // never counts as complete (ADR-0030 decision 4).
                let complete = authority.sink.index_complete(ix.id);
                // Phase 23 item 8 (ADR-0030 decision 7): the probe of an index dropped since
                // the snapshot is skipped (the drop's `index_version` refuses the commit).
                let probed =
                    match authority
                        .reader
                        .index_probe(self.snapshot.read_ts, ix.id, &prefix)
                    {
                        Err(Error::UnknownIndex { .. }) => None,
                        r => r?,
                    };
                let committed_owner = probed
                    .filter(|owner| Some(*owner) != id && !self.writes.contains_key(&(t, *owner)));
                let own = self.indexes.own_holder(t, ix.id, &prefix, id);
                if committed_owner.is_some() || own.is_some() {
                    return Err(Error::UniqueViolation {
                        table: t,
                        index: ix.id,
                    });
                }
                w.probes.push((ix.id, complete));
            } else if let Some(flag) = id.and_then(|id| self.indexes.probe_flag(t, id, ix.id)) {
                // An own row keeping its tuple keeps the probe that took it.
                w.probes.push((ix.id, flag));
            }
            w.tuples.push((ix.id, prefix));
        }
        Ok(w)
    }

    /// The first conflict of the write set against the recent-change table: row conflicts of
    /// updates and deletes in write-set order, then key conflicts of inserts in key order (as
    /// in P0). `keys[i]` is the key of the `i`-th write.
    fn find_conflict(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        keys: &[Key],
        read_ts: Timestamp,
    ) -> Option<(TableId, ConflictTarget)> {
        for ((t, id), op) in &self.writes {
            let rewrites = op.rewrites();
            if rewrites && conflicts.row_changed_after(*t, *id, read_ts) {
                return Some((*t, ConflictTarget::Row(*id)));
            }
        }
        let inserted: BTreeSet<(TableId, &Key)> = self
            .writes
            .iter()
            .zip(keys)
            .filter(|((_, op), _)| matches!(op, WriteOp::Insert(_)))
            .map(|(((t, _), _), key)| (*t, key))
            .collect();
        inserted
            .into_iter()
            .find(|(t, key)| conflicts.key_changed_after(*t, key, read_ts))
            .map(|(t, key)| (t, ConflictTarget::Key(key.clone())))
    }

    /// Debug cross-check (Phase 8 spec): P0's checks (`changed_after`, `key_changed_after`),
    /// answered by authorities that keep them, and whether a row the transaction rewrites was
    /// reclaimed. Runs under the read guard (Phase 10): the caller judges the verdict only if
    /// the pin is still live afterwards. Tables whose authority cannot answer are skipped.
    fn cross_check(&self, keys: &[Key]) -> CrossCheck {
        // Authority reads are allowed here, and report no work (Phase 10 spec).
        let _cross_check = rizzdb_base::locks::enter_cross_check();
        let read_ts = self.snapshot.read_ts;
        let authorities: BTreeMap<TableId, Arc<Table>> = self
            .writes
            .keys()
            .map(|(t, _)| (*t, self.authority_of(*t)))
            .collect();
        let mut verdict = CrossCheck {
            p0: Some(None),
            reclaimed: None,
        };
        for ((t, id), op) in &self.writes {
            if op.rewrites() {
                // A read error cannot answer the reclaimed check (the commit itself does not
                // depend on it).
                if verdict.reclaimed.is_none()
                    && matches!(authorities[t].reader.get(read_ts, *id), Ok(None))
                {
                    verdict.reclaimed = Some(*id);
                }
                // The debug cross-check against P0 (Phase 8 spec).
                match authorities[t].changed_after(*id, read_ts) {
                    None => {
                        verdict.p0 = None;
                        return verdict;
                    }
                    Some(true) => {
                        verdict.p0 = Some(Some((*t, ConflictTarget::Row(*id))));
                        return verdict;
                    }
                    Some(false) => {}
                }
            }
        }
        let inserted: BTreeSet<(TableId, &Key)> = self
            .writes
            .iter()
            .zip(keys)
            .filter(|((_, op), _)| matches!(op, WriteOp::Insert(_)))
            .map(|(((t, _), _), key)| (*t, key))
            .collect();
        for (t, key) in inserted {
            // The debug cross-check against P0 (Phase 8 spec).
            match authorities[&t].key_changed_after(key, read_ts) {
                None => {
                    verdict.p0 = None;
                    return verdict;
                }
                Some(true) => {
                    verdict.p0 = Some(Some((t, ConflictTarget::Key(key.clone()))));
                    return verdict;
                }
                Some(false) => {}
            }
        }
        verdict
    }

    /// Aborts the transaction.
    pub fn abort(self) {}

    /// Commits. `Ok(None)` for a transaction whose net write set is empty, and for every
    /// read-only transaction, which never takes the commit mutex (ADR-0005, ADR-0017). A
    /// [`Durability::Sync`] commit returns once it is durable and visible, an
    /// [`Durability::Async`] one once it is visible (ADR-0023 decision 4).
    ///
    /// # Errors
    ///
    /// `SnapshotTooOld`, `WriteConflict`, `SchemaChanged`, `TransactionTooLarge` and admission
    /// errors with nothing written; `Poisoned` if the engine was poisoned before the commit was
    /// sequenced; `CommitOutcomeUnknown` for any failure after it was sequenced (its record is
    /// in the WAL, ADR-0023 decision 6); `Closed` after the engine's close (an owned
    /// transaction, Phase 26), with nothing written, for every kind of transaction.
    pub fn commit(self) -> Result<Option<Timestamp>> {
        self.commit_traced().0
    }

    /// Like [`Txn::commit`], also returning the watermarks the commit was validated against
    /// (`None` if no validation happened). Test instrumentation for the stress test.
    pub fn commit_traced(self) -> (Result<Option<Timestamp>>, Option<CommitTrace>) {
        // Phase 26 (ADR-0039 decision 3), point 1 of 3: after the close every commit returns
        // `Closed` with nothing written, and no stall help runs.
        if let Err(e) = self.engine.close.check() {
            return (Err(e), None);
        }
        if self.kind == TxnKind::ReadOnly {
            debug_assert!(self.writes.is_empty());
            return (Ok(None), None);
        }
        if self.writes.is_empty() {
            // ADR-0017: "at commit past it" — the age limit applies to every read-write commit.
            return (self.enter().map(|()| None), None);
        }
        // The commit pipeline (Phase 10 spec, RFC question 8; Phase 20, ADR-0023): `prepare`
        // outside the commit section; the sequence step in it (validate, append unsynced,
        // record the keys, advance `assigned_ts`, queue); then outside it the wait for
        // durability and visibility, publishing what is ready under the section.
        // `prepare` fails before the commit mutex is taken and before anything is written
        // (Phase 13b spec, review 13b-19): the error is returned as is, nothing is poisoned.
        let engine = &*self.engine;
        // Phase 20 item 4: where a commit spends its time (measurement only).
        #[allow(clippy::disallowed_methods)] // Phase 10 spec, "Clock seam": measurement only
        let now = || engine.locks.enabled().then(std::time::Instant::now);
        let started = now();
        let prepared = match self.prepare() {
            Ok(prepared) => prepared,
            Err(e) => return (Err(e), None),
        };
        let prepared_at = now();
        // Phase 30b (wake points): the written LSM tables, whose storage tasks this commit
        // wakes after publishing if a memtable froze (only with background maintenance).
        let written: Vec<crate::table::LsmStorage> = if engine.tasks.executor.is_some() {
            prepared
                .tables
                .iter()
                .filter_map(|t| t.storage().cloned())
                .collect()
        } else {
            Vec::new()
        };
        let Some(mut section) = engine.txn_section() else {
            return (Err(Error::Poisoned), None);
        };
        let entered_at = now();
        section.set_kind(crate::anatomy::SectionKind::Commit);
        if engine.poisoned.load(Ordering::Acquire) {
            return (Err(Error::Poisoned), None);
        }
        // Phase 26, point 3: before a timestamp is assigned. The close seals the WAL in this
        // section after setting `closed`, so a commit that passes here appends before the
        // seal, and none appends after it (invariants 2 and 3; loom `close_races_commit`).
        if let Err(e) = engine.close.check() {
            return (Err(e), None);
        }
        let trace = CommitTrace {
            assigned: Timestamp::new(engine.commit.assigned_ts.load(Ordering::Acquire)),
            visible: Timestamp::new(engine.commit.visible_ts.load(Ordering::Acquire)),
        };
        let record = match self.validate_and_assign(
            &mut section,
            prepared.mutations,
            &prepared.keys,
            &prepared.tuples,
            &prepared.tables,
            trace,
        ) {
            Ok(record) => record,
            Err(e) => {
                // A failed validation is validate time, not publication (L2).
                section.mark(crate::anatomy::CommitPhase::Validate);
                return (Err(e), Some(trace));
            }
        };
        section.mark(crate::anatomy::CommitPhase::Validate);
        let commit_ts = record.commit_ts();
        if let Err(e) = self.sequence(
            &mut section,
            record,
            prepared.keys,
            prepared.prevs,
            prepared.images,
            prepared.tables,
            prepared.deltas,
            prepared.tuples,
        ) {
            return (Err(e), Some(trace));
        }
        drop(section);
        let sequenced_at = now();
        let times = std::cell::Cell::new(Default::default());
        let visible = engine.await_visible(commit_ts, started.map(|_| &times));
        if let (Some(t0), Some(t1), Some(t2), Some(t3)) =
            (started, prepared_at, entered_at, sequenced_at)
        {
            engine
                .commit
                .commit_times
                .record(&crate::anatomy::CommitBreakdown {
                    total: t0.elapsed(),
                    prepare: t1 - t0,
                    section_wait: t2 - t1,
                    sequence: t3 - t2,
                    visible_wait: t3.elapsed(),
                    publish: times.get().0,
                    own_sync: times.get().1,
                });
        }
        drop(self.pin);
        if visible {
            // Outside the commit section and every tree lock (the pool's lock is a leaf).
            engine.wake_after_commit(&written);
            (Ok(Some(commit_ts)), Some(trace))
        } else {
            (Err(Error::CommitOutcomeUnknown), Some(trace))
        }
    }

    /// Pipeline phase 1, outside the commit section: the liveness check, each written table's
    /// admission check ([`ApplySink::admit_write`]), the liveness check again (an admission
    /// may wait, item 6's write stall: a transaction that expired meanwhile fails before it
    /// queues for the commit mutex; the commit section checks once more), then the record's
    /// mutations and each write's key (at the snapshot's catalog version, which the
    /// transaction's checks used).
    ///
    /// # Errors
    ///
    /// `SnapshotTooOld` if the pin is excluded or past the read-write age limit, before or
    /// after the admissions (so an expired transaction never reports an admission error); an
    /// admission check's error (Phase 13b: `StorageCorrupted` for a table with a corrupt tree,
    /// `Io`, and from item 6 `WriteStalled`). Nothing was written and the commit mutex was
    /// not taken: the database is unchanged; after `Io` or `WriteStalled` the caller may retry
    /// with a new transaction.
    fn prepare(&self) -> Result<Prepared> {
        self.enter()?;
        let ids: BTreeSet<TableId> = self.writes.keys().map(|(t, _)| *t).collect();
        let mut tables = Vec::with_capacity(ids.len());
        for t in ids {
            let table = self.authority_of(t);
            table.sink.admit_write()?;
            // Phase 13b: the write stall (and, without an executor, its bounded help).
            self.engine.admit_storage(&table)?;
            tables.push(table);
        }
        self.enter()?;
        let keys: Vec<Key> = {
            let store = &*self.catalog;
            self.writes
                .iter()
                .map(|((t, _), op)| match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        let def = store
                            .catalog
                            .table_def(self.snapshot.catalog_version, *t)
                            .expect("validated table");
                        def.key_of(row)
                    }
                    WriteOp::Delete(key, _) => key.clone(),
                })
                .collect()
        };
        let mutations: Vec<RowMutation> = self
            .writes
            .iter()
            .map(|((t, id), op)| RowMutation {
                table: *t,
                row_id: *id,
                op: match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) => MutationOp::Put(row.clone()),
                    // Phase 22 (ADR-0027): the changed slots' values of the after-image.
                    WriteOp::Patch(row, changed, _, base_ts) => MutationOp::Patch {
                        base_ts: *base_ts,
                        slots: changed
                            .iter()
                            .map(|c| (*c, row.get(*c).cloned().unwrap_or(Value::Null)))
                            .collect(),
                    },
                    WriteOp::Delete(..) => MutationOp::Delete,
                },
            })
            .collect();
        let prevs = self
            .writes
            .values()
            .zip(&keys)
            .map(|(op, key)| {
                op.prev_len().map(|len| OwnedPrev {
                    len,
                    key: key.clone(),
                    // Read by replay only (a patch's base check, Phase 22).
                    ts: Timestamp::ZERO,
                    row: None,
                })
            })
            .collect();
        // Phase 22: a patch's after-image goes to the publish step (`Applied::row`), built
        // here, outside the commit section.
        let images = self
            .writes
            .values()
            .map(|op| match op {
                WriteOp::Patch(row, ..) => Some(row.clone()),
                _ => None,
            })
            .collect();
        // Phase 23 (ADR-0029 decision 5): each write's index deltas, from its recorded old
        // entries and its after-image; no read.
        let mut tuples = rizzdb_index::ordered::WriteIndexes::default();
        let mut ordered: BTreeMap<TableId, Vec<OrderedIx>> = BTreeMap::new();
        let mut deltas = Vec::with_capacity(self.writes.len());
        for ((t, id), op) in &self.writes {
            if !ordered.contains_key(t) {
                ordered.insert(*t, self.ordered_of(*t)?);
            }
            let ixs = &ordered[t];
            if ixs.is_empty() {
                deltas.push(Vec::new());
                continue;
            }
            if let WriteOp::Patch(_, changed, ..) = op
                && !self.indexes.has_old(*t, *id)
                && ixs
                    .iter()
                    .all(|ix| !ix.unique && !ix.columns().iter().any(|c| changed.contains(c)))
            {
                deltas.push(Vec::new());
                continue;
            }
            let after = match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    Some(row)
                }
                WriteOp::Delete(..) => None,
            };
            let mut row_deltas =
                self.indexes
                    .deltas(ixs, self.def_of(*t)?, *id, after, &mut tuples);
            if self.engine.config.test_skip_index_tombstones() {
                for d in &mut row_deltas {
                    if d.new.is_some() {
                        d.old = None;
                    }
                }
            }
            deltas.push(row_deltas);
        }
        Ok(Prepared {
            keys,
            mutations,
            prevs,
            images,
            tables,
            deltas,
            tuples,
        })
    }

    /// The sequence step's validation, in the commit section: prune the recent-change table,
    /// check liveness, validate (against every commit up to `trace.assigned`, in-flight ones
    /// included: their keys were recorded when they were sequenced), assign `commit_ts`
    /// (`assigned + 1`) and build the record.
    fn validate_and_assign(
        &self,
        section: &mut crate::CommitGuard<'_>,
        mutations: Vec<RowMutation>,
        keys: &[Key],
        tuples: &rizzdb_index::ordered::WriteIndexes,
        tables: &[Arc<Table>],
        trace: CommitTrace,
    ) -> Result<Record> {
        let engine = &*self.engine;
        let taken = &tuples.taken;
        // Steps 2–3: prune the recent-change table up to the published conflict horizon
        // (budget: twice the entries this commit records, at least the batch, so the table
        // stays bounded at any commit size and a commit's prune is proportional to its own
        // size, Phase 8 review finding 1, Phase 30a item 9, decision row 110), then liveness:
        // an expired or excluded transaction fails with `SnapshotTooOld`, not counted as a
        // conflict.
        let recorded = crate::conflict::ConflictTable::entries_of(
            keys.len(),
            tuples.taken.len() + tuples.freed.len(),
        );
        let budget = crate::conflict::ConflictTable::prune_budget(
            engine.config.test_conflict_prune_batch(),
            recorded,
        );
        prune_then_check_liveness(
            &mut section.conflicts,
            &engine.snapshots.conflict_horizon,
            budget,
            || self.enter(),
        )?;
        // Step 4: validation against the recent-change table (ADR-0017), row conflicts first,
        // then key conflicts.
        let conflict = self.find_conflict(&section.conflicts, keys, self.snapshot.read_ts);
        if cfg!(debug_assertions) {
            // Under the read guard: an exclusion during the cross-check voids its verdict, and
            // the commit fails as too old.
            let mut verdict = self.cross_check(keys);
            self.pin.check_live()?;
            // Phase 20 (ADR-0023 consequences): the authorities hold the commits up to
            // `visible_ts` only (stable here: publication needs the section). If an in-flight
            // commit changed one of the write set's rows or keys, P0's checks cannot see it:
            // the comparison is skipped (the reclaimed check still applies).
            if self
                .find_conflict(&section.conflicts, keys, trace.visible)
                .is_some()
            {
                verdict.p0 = None;
            }
            verdict.assert_agrees(conflict.as_ref(), self.snapshot.read_ts);
        }
        if let Some((table, target)) = conflict {
            return Err(Error::WriteConflict { table, target });
        }
        // Phase 23 (ADR-0029 decision 4): a unique-index tuple this commit takes, changed by a
        // commit after the snapshot, conflicts (in write-set order).
        if let Some(t) = taken.iter().find(|t| {
            section.conflicts.index_changed_after(
                t.table,
                t.index,
                &t.prefix,
                self.snapshot.read_ts,
            )
        }) {
            return Err(Error::WriteConflict {
                table: t.table,
                target: ConflictTarget::IndexKey {
                    index: t.index,
                    key: t.prefix.clone(),
                },
            });
        }
        let catalog_version = {
            // Review finding 1: the section's snapshot, never the transaction's own (the check
            // exists to see DDL committed after the transaction began).
            let store = &*section.catalog;
            let latest = store.catalog.latest_catalog_version();
            // Phase 16 (ADR-0020): in the section, so no DDL can interleave after the check; a
            // writer whose snapshot predates an ADD or DROP of a table it wrote would write rows
            // of the old slot count.
            if latest != self.snapshot.catalog_version {
                let mut last = None;
                // Deletes carry no row, so only puts are exposed to a slot-count change.
                for (&(t, _), op) in &self.writes {
                    if last == Some(t) || matches!(op, WriteOp::Delete(..)) {
                        continue;
                    }
                    last = Some(t);
                    let def = store.catalog.table_def(latest, t)?;
                    if def.evolution.shape_version > self.snapshot.catalog_version.get() {
                        return Err(Error::SchemaChanged { table: t });
                    }
                }
                // Phase 23 (ADR-0029 decision 5): every write, deletes included, computed its
                // entries for the snapshot's ordered indexes, which must be the latest set.
                let written: BTreeSet<TableId> = self.writes.keys().map(|(t, _)| *t).collect();
                for t in written {
                    if store.catalog.index_version(latest, t)
                        != store
                            .catalog
                            .index_version(self.snapshot.catalog_version, t)
                    {
                        return Err(Error::SchemaChanged { table: t });
                    }
                }
            }
            latest
        };
        // Phase 23 (ADR-0030 decision 4; review round 1, finding 9): on every commit, after the
        // `index_version` rule (spec "Write path" 3.4–3.5; review of items 1–5, L5), a tuple
        // taken by a probe that ran before its index completed is refused once it has.
        for t in taken {
            let table = tables
                .iter()
                .find(|h| h.id == t.table)
                .expect("a written table has a handle");
            if table.sink.index_complete(t.index)
                && !self.indexes.probed_complete(t.table, t.row, t.index)
            {
                return Err(Error::SchemaChanged { table: t.table });
            }
        }
        let commit_ts = section.durable.meta().visible_ts.next();
        assert_eq!(
            commit_ts,
            trace.assigned.next(),
            "the durable meta is appended through assigned_ts"
        );
        Ok(Record::Commit(CommitRecord {
            commit_ts,
            txn_id: self.txn_id,
            catalog_version,
            mutations,
        }))
    }

    /// The rest of the sequence step, in the commit section (ADR-0023 decision 2.2): append
    /// the record unsynced (`TransactionTooLarge` returns with nothing changed; any other error
    /// poisons and returns `CommitOutcomeUnknown`), record the keys in the recent-change table,
    /// publish the sync point, advance `durable_ts` past a rollover's sync and `assigned_ts` to
    /// `commit_ts`, and push the commit to the publish queue.
    #[allow(clippy::too_many_arguments)] // the parts of `Prepared` the section consumes
    fn sequence(
        &self,
        section: &mut crate::CommitGuard<'_>,
        record: Record,
        keys: Vec<Key>,
        prevs: Vec<Option<OwnedPrev>>,
        images: Vec<Option<Row>>,
        tables: Vec<Arc<Table>>,
        deltas: Vec<Vec<crate::authority::IndexDelta>>,
        tuples: rizzdb_index::ordered::WriteIndexes,
    ) -> Result<()> {
        let engine = &*self.engine;
        // Review of items 3–4c, finding 5: one handle per table the record mutates, in
        // `TableId` order (the publish step asserts it per run, here it fails before the WAL).
        debug_assert!(
            match &record {
                Record::Commit(c) => {
                    let mut ids: Vec<TableId> = c.mutations.iter().map(|m| m.table).collect();
                    ids.dedup();
                    ids.len() == tables.len() && ids.iter().zip(&tables).all(|(t, h)| *t == h.id)
                }
                Record::Catalog(_) => tables.is_empty(),
            },
            "engine bug: the commit's table handles do not match its mutations"
        );
        let commit_ts = record.commit_ts();
        match section.durable.append(&record) {
            Ok(()) => {}
            Err(e @ Error::TransactionTooLarge { .. }) => return Err(e),
            // An earlier WAL failure, nothing written: not sequenced (code review of Phase 20,
            // finding 4; the spec's `Poisoned` before sequencing).
            Err(Error::Poisoned) => {
                engine.poison();
                return Err(Error::Poisoned);
            }
            Err(Error::CommitOutcomeUnknown) => {
                engine.poison();
                return Err(Error::CommitOutcomeUnknown);
            }
            Err(e) => panic!("engine bug: durable layer rejected a validated commit: {e}"),
        }
        section.mark_wal();
        section.conflicts.record(
            commit_ts,
            self.writes
                .keys()
                .zip(keys)
                .map(|((t, id), key)| (*t, *id, key)),
            tuples
                .taken
                .into_iter()
                .map(|t| (t.table, t.index, t.prefix))
                .chain(tuples.freed),
        );
        section.mark(crate::anatomy::CommitPhase::Record);
        // The point first: a waiter that sees `assigned_ts` or `lowest_pending_sync` cover
        // this commit finds a point that covers it.
        match section.durable.sync_point() {
            Ok(point) => engine.commit.leader.set_point(&engine.locks, point),
            Err(_) => {
                engine.poison();
                return Err(Error::CommitOutcomeUnknown);
            }
        }
        // A rollover synced the old segment.
        engine
            .commit
            .durable_ts
            .fetch_max(section.durable.synced_through().get(), Ordering::AcqRel);
        engine
            .commit
            .assigned_ts
            .store(commit_ts.get(), Ordering::Release);
        section.queue.push_back(Pending {
            record,
            prevs,
            images,
            deltas,
            tables,
            durability: self.durability,
        });
        crate::pipeline::refresh_pending_sync(&section.queue, &engine.commit.lowest_pending_sync);
        section.mark(crate::anatomy::CommitPhase::Sequence);
        Ok(())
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
    use rizzdb_base::sync::{AtomicU64, Mutex};
    use rizzdb_core::{ColumnDef, DataType, TableDef};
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
            storage: Default::default(),
            evolution: Default::default(),
        };
        let a = RefAuthority::new(def, Timestamp::new(1), 2, std::sync::Arc::default());
        a.apply_rows(Timestamp::new(2), &[&put(0, 0), &put(1, 0)]);
        a.apply_rows(Timestamp::new(3), &[&put(0, 3), &put(1, 3)]);
        std::sync::Arc::new(a)
    }

    /// A reader (enter, chunked authority read of two-version rows at 2, leave) against GC
    /// (exclude the pin, compute the horizon, prune): the reader returns the exact snapshot or
    /// `SnapshotTooOld`, never pruned data (Phase 10 spec, "Liveness of a snapshot"). Fails if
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
                // Incremental GC: one change-list entry per step (Phase 10, item 4).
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
            table.record(Timestamp::new(2), [(T, id(0), Key::from_bytes(&[0]))], []);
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
                let _flag = rizzdb_base::locks::enter_commit_section();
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

/// Phase 16: conforms committed rows to a snapshot's definition ([`Txn::conformer`]); `None`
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
