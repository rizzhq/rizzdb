//! Transactions: net-effect write sets, overlaid reads, writes and commit (Phase 0 semantics,
//! Phase 2 spec "Transactions", "Commit section").

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nexdb_column::Overlay;
use nexdb_core::{
    Batch, ColumnId, ConflictTarget, DataType, Error, IndexDef, IndexId, KeyRange, PartitionId,
    ProjectionDef, ProjectionId, Result, Row, RowId, Snapshot, TableId, Timestamp, TxnId, Value,
    ValueRange,
};
use nexdb_log::{CommitRecord, MutationOp, Record, RowMutation};

use crate::EngineInner;
use crate::authority::Authority;
use crate::registry::{PinKind, SnapshotPin};
use crate::store::apply_and_publish;

use crate::locks::LockClass;
use crate::sync::Ordering;

/// Net effect of a transaction's writes to one row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WriteOp {
    Insert(Row),
    Update(Row),
    /// Carries the key of the deleted row, read when the transaction saw it (ADR 0017).
    Delete(Value),
}

/// The kind of a transaction, fixed at begin (ADR 0017).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnKind {
    /// `begin()`: reads and writes; holds the conflict horizon; limited in age.
    ReadWrite,
    /// `begin_read_only()` and `read_at(ts)`: rejects writes with
    /// `Error::ReadOnlyTransaction`; holds only the version horizon.
    ReadOnly,
}

/// A transaction. Dropping it without committing aborts it.
#[derive(Debug)]
pub struct Txn<'e> {
    engine: &'e EngineInner,
    pin: SnapshotPin,
    kind: TxnKind,
    snapshot: Snapshot,
    txn_id: TxnId,
    writes: BTreeMap<(TableId, RowId), WriteOp>,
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
    /// Each write's key, in write-set order.
    keys: Vec<Value>,
    /// The record's mutations, in write-set order.
    mutations: Vec<RowMutation>,
}

/// Commit steps 2–3 (Phase 10 spec, "Two horizons and the commit section"; the order is the
/// protocol): load the published conflict horizon, prune the recent-change table up to it,
/// **then** check the transaction's liveness. If `live` passes, the horizon loaded was not
/// computed with this pin excluded (an exclusion happens before the horizon relying on it is
/// published), so it is at or below `read_ts` and nothing validation needs was pruned.
/// Runs inside the commit section (the only place the table is pruned).
pub(crate) fn prune_then_check_liveness(
    conflicts: &mut crate::conflict::ConflictTable,
    conflict_horizon: &crate::sync::AtomicU64,
    budget: usize,
    live: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let horizon = Timestamp::new(conflict_horizon.load(Ordering::Acquire));
    conflicts.prune(horizon, budget);
    live()
}

/// `Error::Unsupported` if the table's authority does not apply updates and deletes (checked
/// at operation time, so nothing reaches the commit).
fn unsupported(authority: &dyn Authority, t: TableId, op: &str) -> Result<()> {
    if authority.supports_updates() {
        return Ok(());
    }
    Err(Error::Unsupported {
        message: format!("{op} on table {t}: its authority is append-only"),
    })
}

/// Counts rows per value of `column`, in value order (zero counts never appear).
fn facets(rows: &[(RowId, Row)], column: usize) -> Vec<(Value, usize)> {
    let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
    for (_, row) in rows {
        *counts.entry(row.values()[column].clone()).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// The one write-set overlay every access path uses (ADR 0005, Phase 3 spec): removes committed
/// rows the transaction updated or deleted, adds its inserted and updated rows for which `keep`
/// holds, and returns rows in `RowId` order.
fn overlay(
    committed: Vec<(RowId, Row)>,
    writes: &BTreeMap<(TableId, RowId), WriteOp>,
    table: TableId,
    keep: impl Fn(&Row) -> bool,
) -> Vec<(RowId, Row)> {
    let mut rows: BTreeMap<RowId, Row> = committed.into_iter().collect();
    for ((t, id), op) in writes.range((table, RowId::new(PartitionId::ZERO, 0))..) {
        if *t != table {
            break;
        }
        rows.remove(id);
        if let WriteOp::Insert(row) | WriteOp::Update(row) = op
            && keep(row)
        {
            rows.insert(*id, row.clone());
        }
    }
    rows.into_iter().collect()
}

/// Two-way merge of committed and own rows by `RowId` (they never share an id).
fn merge_by_id(
    committed: Vec<(RowId, Row)>,
    own: impl Iterator<Item = (RowId, Row)>,
) -> Vec<(RowId, Row)> {
    let mut own = own.peekable();
    let mut out = Vec::with_capacity(committed.len());
    for (id, row) in committed {
        while let Some(o) = own.next_if(|(o, _)| *o < id) {
            out.push(o);
        }
        out.push((id, row));
    }
    out.extend(own);
    out
}

/// Merges own rows (their values pushed) into a committed batch by `RowId`.
fn merge_batch(
    committed: Batch,
    own: &[(RowId, &Row)],
    table: &nexdb_core::TableDef,
    columns: &[ColumnId],
) -> Batch {
    if own.is_empty() {
        return committed;
    }
    let n = committed.len() + own.len();
    // Dictionary columns stay dictionary columns, so committed codes are copied.
    let mut out: Vec<nexdb_core::Column> = columns
        .iter()
        .zip(&committed.columns)
        .map(|(c, src)| match &src.data {
            nexdb_core::ColumnVec::Dict(d) => nexdb_core::Column {
                data: nexdb_core::ColumnVec::Dict(nexdb_core::Dict::new(d.dict.clone())),
                validity: Vec::with_capacity(n),
            },
            _ => nexdb_core::Column::with_capacity(table.columns[c.index()].data_type, n),
        })
        .collect();
    let mut row_ids = Vec::with_capacity(n);
    let mut own = own.iter().peekable();
    let push_own = |out: &mut Vec<nexdb_core::Column>, row: &Row| {
        for (col, c) in out.iter_mut().zip(columns) {
            col.push(&row.values()[c.index()]);
        }
    };
    for (i, id) in committed.row_ids.iter().enumerate() {
        while let Some((o, row)) = own.next_if(|(o, _)| o < id) {
            push_own(&mut out, row);
            row_ids.push(*o);
        }
        for (col, src) in out.iter_mut().zip(&committed.columns) {
            col.push_from(src, i);
        }
        row_ids.push(*id);
    }
    for (o, row) in own {
        push_own(&mut out, row);
        row_ids.push(*o);
    }
    Batch {
        row_ids,
        columns: out,
    }
}

impl<'e> Txn<'e> {
    pub(crate) fn new(engine: &'e EngineInner, pin: SnapshotPin, txn_id: TxnId) -> Self {
        let read_ts = pin.ts();
        let kind = match pin.kind() {
            PinKind::ReadWrite => TxnKind::ReadWrite,
            PinKind::ReadOnly => TxnKind::ReadOnly,
            PinKind::Maintenance(_) => unreachable!("a transaction never holds a maintenance pin"),
        };
        let catalog_version = engine.store_read().catalog.catalog_version_at(read_ts);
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
        }
    }

    /// The transaction's snapshot.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
    }

    /// The transaction's kind (ADR 0017).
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

    /// Resolves a projection name in the snapshot's catalog.
    pub fn projection(&self, name: &str) -> Option<nexdb_core::ProjectionId> {
        self.engine
            .store_read()
            .catalog
            .projection_by_name(self.snapshot.catalog_version, name)
    }

    /// Resolves an index name in the snapshot's catalog.
    pub fn index(&self, name: &str) -> Option<nexdb_core::IndexId> {
        self.engine
            .store_read()
            .catalog
            .index_by_name(self.snapshot.catalog_version, name)
    }

    /// The table's definition in the snapshot's catalog.
    fn table_def_unguarded(&self, t: TableId) -> Result<nexdb_core::TableDef> {
        self.engine
            .store_read()
            .catalog
            .table_def(self.snapshot.catalog_version, t)
            .cloned()
    }

    /// The table's projections in the snapshot's catalog, in id order.
    pub fn projections_of(&self, t: TableId) -> Vec<ProjectionDef> {
        let version = self.snapshot.catalog_version;
        self.engine
            .store_read()
            .catalog
            .projections
            .iter()
            .filter(|e| e.version <= version && e.def.table == t)
            .map(|e| e.def.clone())
            .collect()
    }

    /// The table's indexes in the snapshot's catalog, in id order.
    pub fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        let version = self.snapshot.catalog_version;
        self.engine
            .store_read()
            .catalog
            .indexes
            .iter()
            .filter(|e| e.version <= version && e.def.table == t)
            .map(|e| e.def.clone())
            .collect()
    }

    /// Resolves a table name in the snapshot's catalog.
    fn table_unguarded(&self, name: &str) -> Result<TableId> {
        self.engine
            .store_read()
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
                    .registry
                    .exclude(&self.pin, &self.engine.visible_ts);
                return self.pin.check_live();
            }
        }
        Ok(())
    }

    /// Runs `f` under the read guard: enter, read, then re-check exclusion, discarding the
    /// result **or error** of `f` if the pin was excluded meanwhile (a prune that followed the
    /// exclusion may have shaped it). For a read of `table`, debug builds also check that the
    /// authority's lower bound (read before the re-check) is at or below `read_ts`: a pin live
    /// after that read was live during it.
    fn guarded<R>(&self, table: Option<TableId>, f: impl FnOnce() -> Result<R>) -> Result<R> {
        self.enter()?;
        let result = f();
        let lower = match table {
            Some(t) if cfg!(debug_assertions) && result.is_ok() => {
                self.engine.authority(t).map(|a| a.coverage().lower)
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
    fn missing_index_row(&self, id: RowId) -> Result<Row> {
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

    /// The overlaid row with this primary key.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn get_by_pk(&self, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>> {
        self.guarded(Some(t), || self.get_by_pk_unguarded(t, key))
    }

    /// The overlaid view of a table, in `RowId` order.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || self.scan_unguarded(t))
    }

    /// The overlaid rows with key in `range`, in key order (Phase 3).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || self.scan_range_unguarded(t, range))
    }

    /// Projection scan through the column path (ADR 0007); `NotCovered` if the projection cannot
    /// answer this snapshot. Rows in `RowId` order, with the write-set overlay.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_projection(&self, p: ProjectionId, filter: Option<&ValueRange>) -> Result<Batch> {
        self.guarded(None, || self.scan_projection_unguarded(p, filter))
    }

    /// [`Txn::scan_projection`] returning only `columns` (projected columns, in this order;
    /// Phase 7b spec, "Transaction API"); only they are decoded.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_projection_columns(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        self.guarded(None, || {
            self.scan_projection_columns_unguarded(p, columns, filter)
        })
    }

    /// The projection scan computed from the row store: the reference and fallback path.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_projected(&self, p: ProjectionId, filter: Option<&ValueRange>) -> Result<Batch> {
        self.guarded(None, || self.scan_projected_unguarded(p, filter))
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR 0008); `NotCovered` if the index cannot answer this snapshot.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        self.guarded(None, || self.index_lookup_unguarded(i, value))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this order)
    /// (Phase 7c spec, "Index scan returning a batch").
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(None, || self.index_scan_unguarded(i, value, columns))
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
    pub fn table_def(&self, t: TableId) -> Result<nexdb_core::TableDef> {
        self.guarded(None, || self.table_def_unguarded(t))
    }

    /// Resolves table `t` in the snapshot's catalog under one store read hold: runs `f` on its
    /// definition (catalog work only) and clones its authority. The store lock is released
    /// before any row work (Phase 8 spec, "Catalog and tables").
    fn resolve<R>(
        &self,
        t: TableId,
        f: impl FnOnce(&nexdb_core::TableDef) -> Result<R>,
    ) -> Result<(R, Arc<dyn Authority>)> {
        let store = self.engine.store_read();
        let def = store.catalog.table_def(self.snapshot.catalog_version, t)?;
        let r = f(def)?;
        Ok((r, store.authority(t).clone()))
    }

    /// The authority of a table already resolved in the snapshot's catalog (tables are never
    /// dropped).
    fn authority_of(&self, t: TableId) -> Arc<dyn Authority> {
        self.engine.store_read().authority(t).clone()
    }

    /// The overlaid row with this id.
    fn overlaid(&self, authority: &dyn Authority, t: TableId, id: RowId) -> Option<Row> {
        match self.writes.get(&(t, id)) {
            Some(WriteOp::Insert(row) | WriteOp::Update(row)) => Some(row.clone()),
            Some(WriteOp::Delete(_)) => None,
            None => authority.get(self.snapshot.read_ts, id),
        }
    }

    /// The overlaid row holding `key` in primary-key column `pk`: the committed row holding it
    /// at `read_ts` unless the transaction rewrote it, or an own inserted or updated row holding
    /// it. At most one row holds a key in the overlaid view; the lowest `RowId` wins, as in P0.
    fn overlaid_by_key(
        &self,
        authority: &dyn Authority,
        t: TableId,
        pk: ColumnId,
        key: &Value,
    ) -> Option<(RowId, Row)> {
        let committed = authority
            .get_by_key(self.snapshot.read_ts, key)
            .filter(|(id, _)| !self.writes.contains_key(&(t, *id)));
        let own = self
            .writes
            .range((t, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((wt, _), _)| *wt == t)
            .find_map(|((_, id), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row) if row.values()[pk.index()] == *key => {
                    Some((*id, row.clone()))
                }
                _ => None,
            });
        match (committed, own) {
            (Some(c), Some(o)) => Some(if c.0 < o.0 { c } else { o }),
            (c, o) => c.or(o),
        }
    }

    /// Every committed row visible at `read_ts`, read in chunks of `work_batch` rows (ADR 0019).
    fn scan_committed(&self, authority: &dyn Authority) -> Vec<(RowId, Row)> {
        crate::authority::scan_in_chunks(authority, self.snapshot.read_ts, self.engine.work_batch())
    }

    /// The overlaid row with this id.
    fn get_unguarded(&self, t: TableId, id: RowId) -> Result<Option<Row>> {
        let ((), authority) = self.resolve(t, |_| Ok(()))?;
        Ok(self.overlaid(&*authority, t, id))
    }

    /// The overlaid row with this primary key.
    fn get_by_pk_unguarded(&self, t: TableId, key: &Value) -> Result<Option<(RowId, Row)>> {
        let (pk, authority) = self.resolve(t, |def| Ok(def.primary_key))?;
        Ok(self.overlaid_by_key(&*authority, t, pk, key))
    }

    /// The overlaid view of a table, in `RowId` order.
    fn scan_unguarded(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        let ((), authority) = self.resolve(t, |_| Ok(()))?;
        let committed = self.scan_committed(&*authority);
        Ok(overlay(committed, &self.writes, t, |_| true))
    }

    /// The overlaid rows with key in `range`, in key order (Phase 3): catalog check, bound types,
    /// then an empty range returns no rows.
    fn scan_range_unguarded(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        let (pk, authority) = self.resolve(t, |def| {
            range.validate(def)?;
            Ok(def.primary_key.index())
        })?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let committed = authority.scan_key_range(self.snapshot.read_ts, range);
        let mut rows = overlay(committed, &self.writes, t, |row| {
            range.contains(&row.values()[pk])
        });
        rows.sort_by(|a, b| a.1.values()[pk].cmp(&b.1.values()[pk]));
        Ok(rows)
    }

    /// Resolves and validates a projection scan: projection in the snapshot's catalog, then the
    /// filter column (must be projected) and its type.
    fn projection_query(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<(ProjectionDef, Vec<DataType>, Option<usize>)> {
        let store = self.engine.store_read();
        let def = store
            .catalog
            .projection_def(self.snapshot.catalog_version, p)?
            .clone();
        let table = store
            .catalog
            .table_def(self.snapshot.catalog_version, def.table)?;
        let types = def
            .columns
            .iter()
            .map(|c| table.columns[c.index()].data_type)
            .collect();
        let position = match filter {
            None => None,
            Some(f) => {
                let pos = def
                    .columns
                    .iter()
                    .position(|c| *c == f.column)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "filter column is not in the projection".to_owned(),
                    })?;
                f.validate(table.columns[f.column.index()].data_type)?;
                Some(pos)
            }
        };
        Ok((def, types, position))
    }

    /// The write-set overlay for projected rows: own rows of the table are removed, then own
    /// inserted and updated rows are added projected and filtered.
    fn overlay_projected(
        &self,
        def: &ProjectionDef,
        rows: Vec<(RowId, Vec<Value>)>,
        filter: Option<(usize, &ValueRange)>,
    ) -> Vec<(RowId, Vec<Value>)> {
        let mut out: BTreeMap<RowId, Vec<Value>> = rows.into_iter().collect();
        for ((t, id), op) in &self.writes {
            if *t != def.table {
                continue;
            }
            out.remove(id);
            if let WriteOp::Insert(row) | WriteOp::Update(row) = op {
                let values = crate::projection::project(&def.columns, row);
                if filter.is_none_or(|(c, f)| f.matches(&values[c])) {
                    out.insert(*id, values);
                }
            }
        }
        out.into_iter().collect()
    }

    /// The transaction's own writes to the projection's table, projected (Phase 7b spec).
    fn projected_overlay(&self, def: &ProjectionDef) -> Overlay {
        self.writes
            .range((def.table, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((t, _), _)| *t == def.table)
            .map(|((_, id), op)| {
                let values = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row) => {
                        Some(crate::projection::project(&def.columns, row))
                    }
                    WriteOp::Delete(_) => None,
                };
                (*id, values)
            })
            .collect()
    }

    /// Projection scan through the column path (ADR 0007); `NotCovered` if the projection cannot
    /// answer this snapshot. Rows in `RowId` order, with the write-set overlay.
    fn scan_projection_unguarded(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, _, position) = self.projection_query(p, filter)?;
        let all: Vec<usize> = (0..def.columns.len()).collect();
        self.scan_positions(p, &def, &all, position.zip(filter))
    }

    /// [`Txn::scan_projection`] returning only `columns` (projected columns, in this order;
    /// Phase 7b spec, "Transaction API"); only they are decoded.
    fn scan_projection_columns_unguarded(
        &self,
        p: ProjectionId,
        columns: &[ColumnId],
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, _, position) = self.projection_query(p, filter)?;
        let positions = columns
            .iter()
            .map(|c| {
                def.columns
                    .iter()
                    .position(|x| x == c)
                    .ok_or_else(|| Error::InvalidSchema {
                        message: "column is not in the projection".to_owned(),
                    })
            })
            .collect::<Result<Vec<usize>>>()?;
        self.scan_positions(p, &def, &positions, position.zip(filter))
    }

    fn scan_positions(
        &self,
        p: ProjectionId,
        def: &ProjectionDef,
        positions: &[usize],
        filter: Option<(usize, &ValueRange)>,
    ) -> Result<Batch> {
        let overlay = self.projected_overlay(def);
        let state = self
            .engine
            .projection_state(p)
            .ok_or(Error::UnknownProjection { projection: p })?;
        let ts = self.snapshot.read_ts;
        let mut s = self.engine.locks.read(&state, LockClass::Projection);
        let coverage = s.coverage();
        let Some(segment) = s
            .segment
            .clone()
            .filter(|_| coverage.is_some_and(|c| c.contains(ts)))
        else {
            return Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage,
            });
        };
        let (batch, stats) = s
            .delta
            .merge_scan(&segment, ts, positions, filter, &overlay);
        // Exempt work until Phase 11 (Phase 10 spec): segment rows plus delta rows visited.
        let visited = segment.len() + s.delta.rows();
        s.exempt_work(visited);
        let counters = &self.engine.projection_stats;
        counters.column_scans.fetch_add(1, Ordering::Relaxed);
        if !segment.is_empty() && stats.delta_rows > 0 {
            counters.merged_scans.fetch_add(1, Ordering::Relaxed);
        }
        if s.from_compaction && ts > segment.t0() {
            counters
                .post_compaction_scans
                .fetch_add(1, Ordering::Relaxed);
        }
        if stats.pruned_blocks > 0 {
            counters.pruned_scans.fetch_add(1, Ordering::Relaxed);
        }
        counters
            .hidden_by_tombstone
            .fetch_add(stats.hidden_by_tombstone, Ordering::Relaxed);
        Ok(batch)
    }

    /// The projection scan computed from the row store: the reference and fallback path.
    fn scan_projected_unguarded(
        &self,
        p: ProjectionId,
        filter: Option<&ValueRange>,
    ) -> Result<Batch> {
        let (def, types, position) = self.projection_query(p, filter)?;
        let rows: Vec<(RowId, Vec<Value>)> = self
            .scan_committed(&*self.authority_of(def.table))
            .into_iter()
            .map(|(id, row)| (id, crate::projection::project(&def.columns, &row)))
            .filter(|(_, values)| {
                position
                    .zip(filter)
                    .is_none_or(|(c, f)| f.matches(&values[c]))
            })
            .collect();
        Ok(Batch::from_rows(
            &types,
            self.overlay_projected(&def, rows, position.zip(filter)),
        ))
    }

    /// Resolves and validates an index query: index in the snapshot's catalog, then the value
    /// type (`Null` is a mismatch). The scan references perform the same checks.
    fn index_query(&self, i: IndexId, value: Option<&Value>) -> Result<IndexDef> {
        let store = self.engine.store_read();
        let def = store
            .catalog
            .index_def(self.snapshot.catalog_version, i)?
            .clone();
        if let Some(value) = value {
            let table = store
                .catalog
                .table_def(self.snapshot.catalog_version, def.table)?;
            if value.data_type() != Some(table.columns[def.column.index()].data_type) {
                return Err(Error::TypeMismatch { column: def.column });
            }
        }
        Ok(def)
    }

    /// Checks coverage and clones the bitmaps under one index read lock (ADR 0008: atomic
    /// capture), so a concurrent reset cannot hand a covered query empty bitmaps.
    fn index_capture(&self, def: &IndexDef) -> Result<crate::index::Captured> {
        let state = self
            .engine
            .index_state(def.id)
            .ok_or(Error::UnknownIndex { index: def.id })?;
        let ts = self.snapshot.read_ts;
        crate::index::capture(&self.engine.locks, &state, ts).map_err(|coverage| {
            Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage,
            }
        })
    }

    /// Committed rows holding `value` at `read_ts`, ascending, without the rows this
    /// transaction wrote (Phase 7c spec, "Exact candidates"): candidates outside the dirty set
    /// are exact; dirty ones are rechecked against the authority.
    fn committed_matches(
        &self,
        def: &IndexDef,
        captured: &crate::index::Captured,
        value: &Value,
        authority: &dyn Authority,
    ) -> Vec<RowId> {
        let column = def.column.index();
        let ts = self.snapshot.read_ts;
        let Some(bits) = captured.bitmaps.get(value) else {
            self.count_index_scan(0, 0, 0);
            return Vec::new();
        };
        let (mut rechecked, mut false_positives) = (0, 0);
        let mut ids = Vec::with_capacity(usize::try_from(bits.len()).unwrap_or(0));
        for seq in bits {
            let id = RowId::new(PartitionId::ZERO, seq);
            if self.writes.contains_key(&(def.table, id)) {
                continue; // the own write wins
            }
            if captured.dirty.contains(seq) {
                rechecked += 1;
                match authority.get(ts, id) {
                    Some(row) if row.values()[column] == *value => ids.push(id),
                    _ => false_positives += 1,
                }
            } else {
                ids.push(id);
            }
        }
        self.count_index_scan(
            usize::try_from(bits.len()).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        ids
    }

    fn count_index_scan(&self, candidates: usize, rechecked: usize, false_positives: usize) {
        let stats = &self.engine.index_stats;
        stats.index_scans.fetch_add(1, Ordering::Relaxed);
        stats.candidates.fetch_add(candidates, Ordering::Relaxed);
        stats.rechecked.fetch_add(rechecked, Ordering::Relaxed);
        stats
            .false_positives
            .fetch_add(false_positives, Ordering::Relaxed);
    }

    /// The transaction's own inserted and updated rows of `table` holding `value` in `column`,
    /// in `RowId` order.
    fn own_matches(&self, table: TableId, column: usize, value: &Value) -> Vec<(RowId, &Row)> {
        self.writes
            .range((table, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((t, _), _)| *t == table)
            .filter_map(|((_, id), op)| match op {
                WriteOp::Insert(row) | WriteOp::Update(row) if row.values()[column] == *value => {
                    Some((*id, row))
                }
                _ => None,
            })
            .collect()
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR 0008); `NotCovered` if the index cannot answer this snapshot.
    fn index_lookup_unguarded(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def)?;
        let ts = self.snapshot.read_ts;
        let authority = self.authority_of(def.table);
        let committed: Vec<(RowId, Row)> = self
            .committed_matches(&def, &captured, value, &*authority)
            .into_iter()
            .map(|id| match authority.get(ts, id) {
                Some(row) => Ok((id, row)),
                None => self.missing_index_row(id).map(|row| (id, row)),
            })
            .collect::<Result<_>>()?;
        let own = self.own_matches(def.table, def.column.index(), value);
        Ok(merge_by_id(
            committed,
            own.into_iter().map(|(id, r)| (id, r.clone())),
        ))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this order)
    /// (Phase 7c spec, "Index scan returning a batch"): values come from a projection that
    /// covers the snapshot and holds every column, else from the row store; no row is cloned.
    fn index_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.index_capture(&def)?;
        let table = self.table_def(def.table)?;
        let projections: Vec<ProjectionDef> = self
            .projections_of(def.table)
            .into_iter()
            .filter(|p| columns.iter().all(|c| p.columns.contains(c)))
            .collect();
        // A projection that covers the snapshot now (checked under its lock, released): if
        // there is none, the authority pass that rechecks also fetches the values.
        let covering = projections.iter().any(|p| {
            self.engine.projection_state(p.id).is_some_and(|state| {
                let s = self.engine.locks.read(&state, LockClass::Projection);
                s.coverage()
                    .is_some_and(|c| c.contains(self.snapshot.read_ts))
            })
        });
        let authority = self.authority_of(def.table);
        let ids = self.committed_matches(&def, &captured, value, &*authority);
        // No columns: the exact ids are the answer.
        let from_store = (!covering || columns.is_empty())
            .then(|| self.fetch_from_store(&*authority, &table, &ids, columns));
        let committed = match from_store {
            Some(batch) => batch?,
            None => match self.fetch_from_projections(&projections, &ids, columns) {
                Some(batch) => batch,
                None => self.fetch_from_store(&*authority, &table, &ids, columns)?,
            },
        };
        debug_assert_eq!(committed.row_ids, ids);
        let own = self.own_matches(def.table, def.column.index(), value);
        Ok(merge_batch(committed, &own, &table, columns))
    }

    /// Values of `ids` (visible at `read_ts`) from the authority, typed.
    fn fetch_from_store(
        &self,
        authority: &dyn Authority,
        table: &nexdb_core::TableDef,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if columns.is_empty() {
            return Ok(Batch {
                row_ids: ids.to_vec(),
                columns: Vec::new(),
            });
        }
        self.engine
            .index_stats
            .store_fetches
            .fetch_add(1, Ordering::Relaxed);
        let ts = self.snapshot.read_ts;
        let mut out: Vec<nexdb_core::Column> = columns
            .iter()
            .map(|c| {
                nexdb_core::Column::with_capacity(table.columns[c.index()].data_type, ids.len())
            })
            .collect();
        for id in ids {
            let row = match authority.get(ts, *id) {
                Some(row) => row,
                None => self.missing_index_row(*id)?,
            };
            for (col, c) in out.iter_mut().zip(columns) {
                col.push(&row.values()[c.index()]);
            }
        }
        Ok(Batch {
            row_ids: ids.to_vec(),
            columns: out,
        })
    }

    /// Values of `ids` from the first projection that covers `read_ts`; `None` if none does
    /// (or, counted in `fetch_fallbacks`, if the projection lacks a row).
    fn fetch_from_projections(
        &self,
        projections: &[ProjectionDef],
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Option<Batch> {
        let ts = self.snapshot.read_ts;
        let stats = &self.engine.index_stats;
        for p in projections {
            let Some(state) = self.engine.projection_state(p.id) else {
                continue;
            };
            let mut s = self.engine.locks.read(&state, LockClass::Projection);
            let Some(segment) = s
                .segment
                .clone()
                .filter(|_| s.coverage().is_some_and(|c| c.contains(ts)))
            else {
                continue;
            };
            // Exempt work until Phase 11 (Phase 10 spec, projection reads): rows fetched.
            s.exempt_work(ids.len());
            let positions: Vec<usize> = columns
                .iter()
                .map(|c| p.columns.iter().position(|x| x == c).expect("projected"))
                .collect();
            return match s.delta.fetch(&segment, ts, ids, &positions) {
                Some(batch) => {
                    stats.projection_fetches.fetch_add(1, Ordering::Relaxed);
                    Some(batch)
                }
                None => {
                    debug_assert!(false, "projection {} lacks an index row", p.id);
                    stats.fetch_fallbacks.fetch_add(1, Ordering::Relaxed);
                    None
                }
            };
        }
        None
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the bitmap index (Phase 7c spec, "Facet counts"): cardinalities for clean rows,
    /// rechecks for dirty ones, then the transaction's own writes.
    fn facet_counts_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let captured = self.index_capture(&def)?;
        let column = def.column.index();
        let ts = self.snapshot.read_ts;
        let authority = self.authority_of(def.table);
        let mut counts: BTreeMap<Value, i64> = BTreeMap::new();
        let (mut candidates, mut rechecked, mut false_positives) = (0u64, 0, 0);
        for (value, bits) in captured.bitmaps.iter() {
            candidates += bits.len();
            let dirty = bits & captured.dirty.as_ref();
            let mut n = i64::try_from(bits.len() - dirty.len()).expect("fits");
            for seq in &dirty {
                rechecked += 1;
                match authority.get(ts, RowId::new(PartitionId::ZERO, seq)) {
                    Some(row) if row.values()[column] == *value => n += 1,
                    _ => false_positives += 1,
                }
            }
            *counts.entry(value.clone()).or_default() += n;
        }
        for ((_, id), op) in self
            .writes
            .range((def.table, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((t, _), _)| *t == def.table)
        {
            if let Some(row) = authority.get(ts, *id) {
                *counts.entry(row.values()[column].clone()).or_default() -= 1;
            }
            if let WriteOp::Insert(row) | WriteOp::Update(row) = op {
                *counts.entry(row.values()[column].clone()).or_default() += 1;
            }
        }
        self.count_index_scan(
            usize::try_from(candidates).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(counts
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(v, n)| (v, usize::try_from(n).expect("positive")))
            .collect())
    }

    /// The index lookup computed from the row store: the reference and fallback path.
    fn lookup_by_scan_unguarded(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let column = def.column.index();
        let committed: Vec<(RowId, Row)> = self
            .scan_committed(&*self.authority_of(def.table))
            .into_iter()
            .filter(|(_, row)| row.values()[column] == *value)
            .collect();
        Ok(overlay(committed, &self.writes, def.table, |row| {
            row.values()[column] == *value
        }))
    }

    /// The facet counts computed from the row store: the reference and fallback path.
    fn facets_by_scan_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let committed = self.scan_committed(&*self.authority_of(def.table));
        let rows = overlay(committed, &self.writes, def.table, |_| true);
        Ok(facets(&rows, def.column.index()))
    }

    /// Inserts a row, allocating a new `RowId` once every check passed.
    pub fn insert(&mut self, t: TableId, row: Row) -> Result<RowId> {
        self.writable()?;
        self.enter()?;
        let checked = self.insert_check(t, &row);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        let authority = checked?;
        let id = RowId::new(PartitionId::ZERO, authority.allocate_sequence());
        self.writes.insert((t, id), WriteOp::Insert(row));
        Ok(id)
    }

    /// The checks of [`Txn::insert`]: catalog, row, then uniqueness at the snapshot through
    /// `key_owner` (ADR 0017) and the own writes.
    fn insert_check(&self, t: TableId, row: &Row) -> Result<Arc<dyn Authority>> {
        let (pk, authority) = self.resolve(t, |def| {
            def.check_row(row)?;
            Ok(def.primary_key)
        })?;
        let key = &row.values()[pk.index()];
        let committed = authority
            .key_owner(self.snapshot.read_ts, key)
            .filter(|id| !self.writes.contains_key(&(t, *id)))
            .filter(|_| !self.engine.config.break_uniqueness);
        let own = self
            .writes
            .range((t, RowId::new(PartitionId::ZERO, 0))..)
            .take_while(|((wt, _), _)| *wt == t)
            .any(|(_, op)| {
                matches!(op, WriteOp::Insert(r) | WriteOp::Update(r) if r.values()[pk.index()] == *key)
            });
        if committed.is_some() || own {
            return Err(Error::DuplicateKey { table: t });
        }
        Ok(authority)
    }

    /// Replaces a visible row; the primary key must not change.
    pub fn update(&mut self, t: TableId, id: RowId, row: Row) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let checked = self.update_check(t, id, &row);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        checked?;
        let op = match self.writes.get(&(t, id)) {
            Some(WriteOp::Insert(_)) => WriteOp::Insert(row),
            _ => WriteOp::Update(row),
        };
        self.writes.insert((t, id), op);
        Ok(())
    }

    /// The checks of [`Txn::update`].
    fn update_check(&self, t: TableId, id: RowId, row: &Row) -> Result<()> {
        // The row check runs under the catalog hold; its error comes after `RowNotFound`.
        let ((pk, checked), authority) =
            self.resolve(t, |def| Ok((def.primary_key.index(), def.check_row(row))))?;
        unsupported(&*authority, t, "update")?;
        let Some(current) = self.overlaid(&*authority, t, id) else {
            return Err(Error::RowNotFound { table: t, row: id });
        };
        checked?;
        if row.values()[pk] != current.values()[pk] {
            return Err(Error::PrimaryKeyChanged { table: t, row: id });
        }
        Ok(())
    }

    /// Deletes a visible row.
    pub fn delete(&mut self, t: TableId, id: RowId) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let checked = self.delete_check(t, id);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        let key = checked?;
        if let Some(WriteOp::Insert(_)) = self.writes.get(&(t, id)) {
            self.writes.remove(&(t, id));
        } else {
            self.writes.insert((t, id), WriteOp::Delete(key));
        }
        Ok(())
    }

    /// The checks of [`Txn::delete`]; returns the key of the visible row.
    fn delete_check(&self, t: TableId, id: RowId) -> Result<Value> {
        let (pk, authority) = self.resolve(t, |def| Ok(def.primary_key.index()))?;
        unsupported(&*authority, t, "delete")?;
        let Some(current) = self.overlaid(&*authority, t, id) else {
            return Err(Error::RowNotFound { table: t, row: id });
        };
        Ok(current.values()[pk].clone())
    }

    /// The first conflict of the write set against the recent-change table: row conflicts of
    /// updates and deletes in write-set order, then key conflicts of inserts in key order (as
    /// in P0). `keys[i]` is the key of the `i`-th write.
    fn find_conflict(
        &self,
        conflicts: &crate::conflict::ConflictTable,
        keys: &[Value],
    ) -> Option<(TableId, ConflictTarget)> {
        let read_ts = self.snapshot.read_ts;
        for ((t, id), op) in &self.writes {
            let rewrites = matches!(op, WriteOp::Update(_) | WriteOp::Delete(_));
            if rewrites && conflicts.row_changed_after(*t, *id, read_ts) {
                return Some((*t, ConflictTarget::Row(*id)));
            }
        }
        let inserted: BTreeSet<(TableId, &Value)> = self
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
    fn cross_check(&self, keys: &[Value]) -> CrossCheck {
        // Authority reads are allowed here, and report no work (Phase 10 spec).
        let _cross_check = crate::locks::enter_cross_check();
        let read_ts = self.snapshot.read_ts;
        let authorities: BTreeMap<TableId, Arc<dyn Authority>> = self
            .writes
            .keys()
            .map(|(t, _)| (*t, self.authority_of(*t)))
            .collect();
        let mut verdict = CrossCheck {
            p0: Some(None),
            reclaimed: None,
        };
        for ((t, id), op) in &self.writes {
            if matches!(op, WriteOp::Update(_) | WriteOp::Delete(_)) {
                if verdict.reclaimed.is_none() && authorities[t].get(read_ts, *id).is_none() {
                    verdict.reclaimed = Some(*id);
                }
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
        let inserted: BTreeSet<(TableId, &Value)> = self
            .writes
            .iter()
            .zip(keys)
            .filter(|((_, op), _)| matches!(op, WriteOp::Insert(_)))
            .map(|(((t, _), _), key)| (*t, key))
            .collect();
        for (t, key) in inserted {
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
    /// read-only transaction, which never takes the commit mutex (ADR 0005, 0017).
    pub fn commit(self) -> Result<Option<Timestamp>> {
        self.commit_traced().0
    }

    /// Like [`Txn::commit`], also returning the `visible_ts` the commit was validated against
    /// (`None` if no validation happened). Test instrumentation for the stress test.
    pub fn commit_traced(self) -> (Result<Option<Timestamp>>, Option<Timestamp>) {
        if self.kind == TxnKind::ReadOnly {
            debug_assert!(self.writes.is_empty());
            return (Ok(None), None);
        }
        if self.writes.is_empty() {
            // ADR 0017: "at commit past it" — the age limit applies to every read-write commit.
            return (self.enter().map(|()| None), None);
        }
        // The commit pipeline (Phase 10 spec, RFC question 8): `prepare` outside the commit
        // section, then `validate_and_assign`, `write` and `publish` inside it. Group commit,
        // if adopted, changes only how `write` is batched.
        let prepared = self.prepare();
        let engine = self.engine;
        let Some(mut section) = engine.commit_section() else {
            return (Err(Error::Poisoned), None);
        };
        if engine.poisoned.load(Ordering::Acquire) {
            return (Err(Error::Poisoned), None);
        }
        let decided = Timestamp::new(engine.visible_ts.load(Ordering::Acquire));
        let record = match self.validate_and_assign(
            &mut section,
            prepared.mutations,
            &prepared.keys,
            decided,
        ) {
            Ok(record) => record,
            Err(e) => return (Err(e), Some(decided)),
        };
        if let Err(e) = Self::write(engine, &mut section, &record) {
            return (Err(e), Some(decided));
        }
        let commit_ts = record.commit_ts();
        self.publish(&mut section, record, prepared.keys);
        drop(section);
        drop(self.pin);
        (Ok(Some(commit_ts)), Some(decided))
    }

    /// Pipeline phase 1, outside the commit section: the record's mutations and each write's
    /// key (at the snapshot's catalog version, which the transaction's checks used).
    fn prepare(&self) -> Prepared {
        let keys: Vec<Value> = {
            let store = self.engine.store_read();
            self.writes
                .iter()
                .map(|((t, _), op)| match op {
                    WriteOp::Insert(row) | WriteOp::Update(row) => {
                        let def = store
                            .catalog
                            .table_def(self.snapshot.catalog_version, *t)
                            .expect("validated table");
                        def.key_of(row).clone()
                    }
                    WriteOp::Delete(key) => key.clone(),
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
                    WriteOp::Insert(row) | WriteOp::Update(row) => MutationOp::Put(row.clone()),
                    WriteOp::Delete(_) => MutationOp::Delete,
                },
            })
            .collect();
        Prepared { keys, mutations }
    }

    /// Pipeline phase 2, in the commit section: prune the recent-change table, check liveness,
    /// validate, assign `commit_ts` (`decided + 1`) and build the record.
    fn validate_and_assign(
        &self,
        section: &mut crate::CommitGuard<'_>,
        mutations: Vec<RowMutation>,
        keys: &[Value],
        decided: Timestamp,
    ) -> Result<Record> {
        let engine = self.engine;
        // Steps 2–3: prune the recent-change table up to the published conflict horizon
        // (budget: at least as many items as this commit can record, so the table stays
        // bounded at any commit size, Phase 8 review finding 1), then liveness: an expired or
        // excluded transaction fails with `SnapshotTooOld`, not counted as a conflict.
        prune_then_check_liveness(
            &mut section.conflicts,
            &engine.conflict_horizon,
            crate::conflict::prune_budget(engine.config.conflict_prune_batch, self.writes.len()),
            || self.enter(),
        )?;
        // Step 4: validation against the recent-change table (ADR 0017), row conflicts first,
        // then key conflicts.
        let conflict = self.find_conflict(&section.conflicts, keys);
        if cfg!(debug_assertions) {
            // Under the read guard: an exclusion during the cross-check voids its verdict, and
            // the commit fails as too old.
            let verdict = self.cross_check(keys);
            self.pin.check_live()?;
            verdict.assert_agrees(conflict.as_ref(), self.snapshot.read_ts);
        }
        if let Some((table, target)) = conflict {
            return Err(Error::WriteConflict { table, target });
        }
        let catalog_version = engine.store_read().catalog.latest_catalog_version();
        let commit_ts = section.durable.meta().visible_ts.next();
        assert_eq!(
            commit_ts,
            decided.next(),
            "durable and published timestamps agree"
        );
        Ok(Record::Commit(CommitRecord {
            commit_ts,
            txn_id: self.txn_id,
            catalog_version,
            mutations,
        }))
    }

    /// Pipeline phase 3, in the commit section: the durable append (WAL write and sync). An
    /// unknown outcome poisons the engine.
    fn write(
        engine: &EngineInner,
        section: &mut crate::CommitGuard<'_>,
        record: &Record,
    ) -> Result<()> {
        match section.durable.commit(record) {
            Ok(()) => Ok(()),
            Err(Error::CommitOutcomeUnknown) => {
                engine.poisoned.store(true, Ordering::Release);
                Err(Error::CommitOutcomeUnknown)
            }
            Err(e @ Error::TransactionTooLarge { .. }) => Err(e),
            Err(e) => panic!("engine bug: durable layer rejected a validated commit: {e}"),
        }
    }

    /// Pipeline phase 4, in the commit section: record the changes in the recent-change
    /// table, apply to the authorities, push to the commit stream, publish `visible_ts`.
    fn publish(&self, section: &mut crate::CommitGuard<'_>, record: Record, keys: Vec<Value>) {
        let engine = self.engine;
        let commit_ts = record.commit_ts();
        section.conflicts.record(
            commit_ts,
            self.writes
                .keys()
                .zip(keys)
                .map(|((t, id), key)| (*t, *id, key)),
        );
        apply_and_publish(
            &engine.locks,
            &engine.store,
            &engine.visible_ts,
            commit_ts,
            |store| {
                if let Record::Commit(c) = &record {
                    store.apply_commit(c);
                }
            },
            || section.publish(&record),
        );
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::clock::{Clock, MonoTime, SimClock};
    use crate::conflict::ConflictTable;
    use crate::reference::RefAuthority;
    use crate::registry::SnapshotRegistry;
    use crate::sync::{AtomicU64, Mutex};
    use nexdb_core::{ColumnDef, DataType, TableDef};
    use std::time::Duration;

    const T: TableId = TableId::ZERO;
    const LIMIT: Duration = Duration::from_secs(1);

    fn model(f: impl Fn() + Sync + Send + 'static) {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(f);
    }

    fn id(i: u64) -> RowId {
        RowId::new(PartitionId::ZERO, i)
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
            primary_key: ColumnId::ZERO,
        };
        let a = RefAuthority::new(def, Timestamp::new(1), 2, std::sync::Arc::default());
        a.apply(Timestamp::new(2), &[&put(0, 0), &put(1, 0)]);
        a.apply(Timestamp::new(3), &[&put(0, 3), &put(1, 3)]);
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
                let rows = crate::authority::scan_in_chunks(&*authority, Timestamp::new(2), 1);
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
            table.record(Timestamp::new(2), [(T, id(0), Value::Int64(0))]);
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
                let _flag = crate::locks::enter_commit_section();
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
