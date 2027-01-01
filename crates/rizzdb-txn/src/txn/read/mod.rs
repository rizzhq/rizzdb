//! Transaction read paths and read-your-own-writes overlay (split out of `txn/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnId, Error, IndexId, Key, KeyRange, Result, Row, RowId, TableId, Value,
};

use super::{Conformer, Overlaid, Txn, WriteOp, encoded_len};
use crate::table::{Table, TableReader};

fn require_pk(def: &rizzdb_core::TableDef) -> Result<IndexId> {
    def.primary_key_index.ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("table {:?} has no primary key", def.name),
    })
}

mod point;
mod range;
mod scan;

impl<'e> Txn<'e> {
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
    /// store).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn try_index_lookup(&self, i: IndexId, value: &Value) -> Result<Vec<(RowId, Row)>> {
        self.guarded(None, || self.index_lookup_unguarded(i, value, false))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this order).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn index_scan(&self, i: IndexId, value: &Value, columns: &[ColumnId]) -> Result<Batch> {
        self.guarded(None, || self.index_scan_unguarded(i, value, columns, true))
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the bitmap index.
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
    pub fn table(&self, name: &rizzdb_core::ObjectName) -> Result<TableId> {
        self.guarded(None, || self.table_unguarded(name))
    }

    /// The table's definition in the snapshot's catalog.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn table_def(&self, t: TableId) -> Result<Arc<rizzdb_core::TableDef>> {
        self.guarded(None, || self.table_def_unguarded(t))
    }

    /// Resolves table `t` in the transaction's catalog snapshot (no lock): runs `f` on its
    /// definition (catalog work only) and clones its table handle.
    pub(super) fn resolve<R>(
        &self,
        t: TableId,
        f: impl FnOnce(&rizzdb_core::TableDef) -> Result<R>,
    ) -> Result<(R, Arc<Table>)> {
        let store = self.catalog_view();
        let def = store
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
        let r = f(def)?;
        Ok((r, store.table(t).clone()))
    }

    /// A table already resolved in the snapshot's catalog (tables are never dropped).
    pub(crate) fn authority_of(&self, t: TableId) -> Arc<Table> {
        self.catalog_view().table(t).clone()
    }

    /// The reads of a table already resolved in the snapshot's catalog.
    pub(crate) fn reader_of(&self, t: TableId) -> Arc<dyn TableReader> {
        self.authority_of(t).reader.clone()
    }

    /// Turns committed rows (stored under any definition of `t`) into rows of
    /// the snapshot's definition; a no-op for a table without schema changes at the snapshot
    /// (rows of such a table are stored with its creation's slot count).
    pub(crate) fn conformer(&self, t: TableId) -> Result<Conformer> {
        let store = self.catalog_view();
        let def = store
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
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
        match self.get_write(t, id)? {
            Some(WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)) => {
                Ok(Some(row))
            }
            Some(WriteOp::Delete(..)) => Ok(None),
            Some(WriteOp::Cancelled) | None => {
                Ok(conform.opt(authority.get(self.snapshot.read_ts, id)?))
            }
        }
    }

    /// [`Txn::overlaid`] with the encoded length of the committed version a write to the row
    /// would supersede: the version read at `read_ts` (first-committer-wins makes it the one
    /// the commit supersedes), carried over from an earlier own update; `None` for an own
    /// insert. Also returns that version's commit timestamp (a patch's `base_ts`), read
    /// through `multi_get` or carried over from an own patch (`None` after an own insert or
    /// update, which keep the full image).
    pub(super) fn overlaid_with_prev(
        &self,
        authority: &dyn TableReader,
        t: TableId,
        id: RowId,
    ) -> Result<Option<Overlaid>> {
        Ok(match self.get_write(t, id)? {
            Some(WriteOp::Insert(row)) => Some((row, None, None)),
            Some(WriteOp::Update(row, len)) => Some((row, Some(len), None)),
            Some(WriteOp::Patch(row, _, len, base)) => Some((row, Some(len), Some(base))),
            Some(WriteOp::Delete(..)) => None,
            // `prev.len` is the stored row's (review 1 finding 4), the row the snapshot's.
            Some(WriteOp::Cancelled) | None => {
                let conform = self.conformer(t)?;
                let stmt = self.statement();
                authority
                    .multi_get(
                        self.snapshot.read_ts,
                        &[id],
                        crate::table::Projection::Rows,
                        crate::table::ReadCache::Fill,
                        Some(&stmt),
                    )?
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
        self.catalog_view()
            .catalog
            .table_def(self.effective_catalog_version(), t)
    }

    /// The overlaid row holding the encoded `key`: the committed row holding it at `read_ts`
    /// unless the transaction rewrote it, or an own inserted or updated row holding it. At most one row holds a key in the overlaid view; the lowest `RowId` wins, as in P0.
    fn overlaid_by_key(
        &self,
        authority: &dyn TableReader,
        t: TableId,
        pk_id: IndexId,
        key: &Key,
    ) -> Result<Option<(RowId, Row)>> {
        let conform = self.conformer(t)?;
        let committed = match authority.index_get(self.snapshot.read_ts, pk_id, key, None)? {
            Some((id, row)) if !self.has_write(t, id)? => Some((id, conform.row(row))),
            _ => None,
        };
        // The own row holding the key, through the key count (key bytes compare as the key
        // slots' values do: a key encoding is canonical).
        let own = match self.get_own_key(t, key)? {
            Some((_, id)) => match self.get_write(t, id)? {
                Some(WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)) => {
                    Some((id, row))
                }
                op => unreachable!("engine bug: a counted key over {op:?}"),
            },
            None => None,
        };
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
        match self.overlaid(&*authority.reader, t, id, &conform)? {
            Some(row) => Ok(Some(self.resolve_row(row)?)),
            None => Ok(None),
        }
    }

    /// The overlaid row with this primary key.
    fn get_by_pk_unguarded(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        let store = self.catalog_view();
        let def = store
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
        let encoded = Key::encode(def, key)?;
        let pk_id = require_pk(def)?;
        let reader = &*store.table(t).reader;
        if !self.has_any_writes() {
            let conform = Conformer::of(def);
            return match reader.index_get(self.snapshot.read_ts, pk_id, &encoded, None)? {
                Some((id, row)) => Ok(Some((id, self.resolve_row(conform.row(row))?))),
                None => Ok(None),
            };
        }
        match self.overlaid_by_key(reader, t, pk_id, &encoded)? {
            Some((id, row)) => Ok(Some((id, self.resolve_row(row)?))),
            None => Ok(None),
        }
    }

    /// The overlaid view of a table, in `RowId` order.
    fn scan_unguarded(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        let ((), authority) = self.resolve(t, |_| Ok(()))?;
        let committed = self.scan_committed(&*authority.reader, t)?;
        let rows = self.overlay_table(committed, t, |_| true)?;
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut out = Vec::with_capacity(rows.len());
        for (id, row) in rows {
            self.check_cancel()?;
            out.push((id, self.resolve_row_budgeted(row, &mut budget)?));
        }
        Ok(out)
    }

    /// The overlaid rows with key in `range`, in key order: catalog check, bound types,
    /// then an empty range returns no rows.
    fn scan_range_unguarded(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        let store = self.catalog_view();
        let def = store
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
        let pk_id = require_pk(def)?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let reader = &*store.table(t).reader;
        let ix_range = range.to_index_range();
        // Collect the table's key-range cursor.
        let stmt = self.statement();
        let mut cursor = reader.index_range(
            self.snapshot.read_ts,
            pk_id,
            &ix_range,
            crate::table::Projection::Rows,
            Some(&stmt),
        )?;
        let mut found = Vec::new();
        let mut budget = rizzdb_core::ReadBudget::new(stmt);
        let mut charged_inline = 0usize;
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(self.engine.work_batch())?;
            let before = found.len();
            found.extend(
                chunk
                    .fetched
                    .into_rows()
                    .into_iter()
                    .map(|(id, _, row)| (id, row)),
            );
            let added: usize = found[before..]
                .iter()
                .map(|(_, row)| rizzdb_core::query_memory::row_entry_bytes(row))
                .sum();
            budget.grow(added)?;
            charged_inline = charged_inline.saturating_add(added);
            if !chunk.more {
                break;
            }
        }
        let conform = Conformer::of(def);
        let committed = conform.rows(found);
        // `key_range` already emits rows in primary-key order; when the transaction
        // has no buffered writes to `t`, skip both overlay and re-sorting.
        if !self.has_writes_for_table(t) {
            let mut out = Vec::with_capacity(committed.len());
            for (id, row) in committed {
                self.check_cancel()?;
                out.push((id, self.resolve_row_blobs_budgeted(row, &mut budget)?));
            }
            return Ok(out);
        }
        let def = self.def_of(t)?;
        let mut rows = self.overlay_table(committed, t, |row| {
            def.key_of(row).is_some_and(|k| range.contains(&k))
        })?;
        // Key order is the order of the key columns' value tuples (docs/internals/storage-and-wal.md's order
        // property): sort by them, without encoding a key per row.
        rows.sort_by(|a, b| {
            def.primary_key
                .iter()
                // slot: key columns are never dropped, and the rows are conformed
                .map(|c| a.1.values()[c.index()].cmp(&b.1.values()[c.index()]))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let total_inline: usize = rows
            .iter()
            .map(|(_, row)| rizzdb_core::query_memory::row_entry_bytes(row))
            .sum();
        if total_inline > charged_inline {
            budget.grow(total_inline - charged_inline)?;
        }
        let mut out = Vec::with_capacity(rows.len());
        for (id, row) in rows {
            self.check_cancel()?;
            out.push((id, self.resolve_row_blobs_budgeted(row, &mut budget)?));
        }
        Ok(out)
    }
}

pub(super) fn decode_pk_tie_prefix(
    table: TableId,
    def: &rizzdb_core::TableDef,
    key: &Key,
    tie: &std::ops::Range<usize>,
) -> Result<Vec<Value>> {
    let Some(tuple) = key.decode(def) else {
        return Err(Error::storage_corrupted(
            format!("table {table} primary key"),
            0,
            "an undecodable primary-key entry".to_owned(),
        ));
    };
    tuple
        .get(tie.clone())
        .map(<[Value]>::to_vec)
        .ok_or_else(|| {
            Error::storage_corrupted(
                format!("table {table} primary key"),
                0,
                format!(
                    "primary-key tie range {:?} out of bounds for tuple len {}",
                    tie,
                    tuple.len()
                ),
            )
        })
}
