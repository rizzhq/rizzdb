//! Transaction read paths and read-your-own-writes overlay (split out of `txn/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnId, Error, IndexId, Key, KeyRange, Result, Row, RowId, TableId, Value, ValueRange,
};

use super::{Conformer, Overlaid, ProjectedRow, Txn, WriteOp, encoded_len, sorted_ids};
use crate::table::{Projection, Table, TableReader};

fn require_pk(def: &rizzdb_core::TableDef) -> Result<IndexId> {
    def.primary_key_index.ok_or_else(|| Error::InvalidQuery {
        message: format!("table {:?} has no primary key", def.name),
    })
}

impl<'e> Txn<'e> {
    /// The overlaid row with this id.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn get(&self, t: TableId, id: RowId) -> Result<Option<Row>> {
        self.guarded(Some(t), || self.get_unguarded(t, id))
    }

    /// The overlaid rows among `ids` (sorted and deduplicated here), in `RowId` order; ids
    /// with no visible row are omitted. Committed rows come from one `multi_get`.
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
            let mut committed = Vec::new();
            for &id in &ids {
                if !self.has_write(t, id)? {
                    committed.push(id);
                }
            }
            let fetched = authority
                .reader
                .multi_get(
                    self.snapshot.read_ts,
                    &committed,
                    Projection::Rows,
                    crate::table::ReadCache::Fill,
                )?
                .into_rows();
            let mut committed = fetched.into_iter().peekable();
            let mut out = Vec::new();
            for id in ids {
                match self.get_write(t, id)? {
                    Some(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    ) => {
                        out.push((id, self.resolve_row(row)?));
                    }
                    Some(WriteOp::Delete(..)) => {}
                    Some(WriteOp::Cancelled) | None => {
                        if let Some((_, _, row)) = committed.next_if(|(c, _, _)| *c == id) {
                            out.push((id, self.resolve_row(conform.row(row))?));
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
            if !self.has_any_writes() {
                let store = self.catalog_view();
                let def = store
                    .catalog
                    .table_def(self.effective_catalog_version(), t)?;
                return Ok(store
                    .table(t)
                    .reader
                    .multi_get(
                        self.snapshot.read_ts,
                        &ids,
                        Projection::Columns { def, columns },
                        crate::table::ReadCache::Fill,
                    )?
                    .into_batch()
                    .expect("a projected read"));
            }
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let mut committed = Vec::new();
            for &id in &ids {
                if !self.has_write(t, id)? {
                    committed.push(id);
                }
            }
            let fetched = authority
                .reader
                .multi_get(
                    self.snapshot.read_ts,
                    &committed,
                    Projection::Columns { def: &def, columns },
                    crate::table::ReadCache::Fill,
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
                match self.get_write(t, id)? {
                    Some(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    ) => {
                        out.row_ids.push(id);
                        for (col, c) in out.columns.iter_mut().zip(columns) {
                            let v = self.resolve_slot(&row, &def, *c)?;
                            col.push(&v);
                        }
                    }
                    Some(WriteOp::Delete(..)) => {}
                    Some(WriteOp::Cancelled) | None => {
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
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
            let encoded = Key::encode(def, key)?;
            let pk_id = require_pk(def)?;
            let reader = &*store.table(t).reader;
            if !self.has_any_writes() {
                return reader.index_probe(self.snapshot.read_ts, pk_id, &encoded);
            }
            let committed = match reader.index_probe(self.snapshot.read_ts, pk_id, &encoded)? {
                Some(id) if !self.has_write(t, id)? => Some(id),
                _ => None,
            };
            let own = self.get_own_key(t, &encoded)?.map(|(_, id)| id);
            Ok(match (committed, own) {
                (Some(c), Some(o)) => Some(c.min(o)),
                (c, o) => c.or(o),
            })
        })
    }

    /// The `RowId` of the overlaid row holding the non-NULL unique-index tuple of `row` on unique
    /// ordered index `index_id` (checking uncommitted writes first, then committed snapshot rows).
    /// Returns `Ok(None)` if any indexed column is `NULL` or no live row holds the tuple.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` if `index_id` is not a unique ordered index on `t`, plus snapshot/read errors.
    pub fn row_id_by_unique_index(
        &self,
        t: TableId,
        index_id: IndexId,
        row: &Row,
    ) -> Result<Option<RowId>> {
        self.guarded(Some(t), || {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let def = store.catalog.table_def(ver, t)?;
            let ixs = self.all_ordered_of(t)?;
            let ix = ixs
                .iter()
                .find(|ix| ix.id == index_id && ix.unique)
                .ok_or(Error::UnknownIndex { index: index_id })?;
            let (prefix, has_null) = ix.prefix(def, row);
            if has_null {
                return Ok(None);
            }
            if def.primary_key_index == Some(ix.id) {
                if let Some((_, own)) = self.get_own_key(t, &prefix)? {
                    return Ok(Some(own));
                }
            } else if let Some(own) = self.state.indexes.own_holder(t, ix.id, &prefix, None) {
                return Ok(Some(own));
            }
            let authority = store.table(t);
            let complete_for_snapshot = !self.is_staged_index(ix.id)
                && authority
                    .sink
                    .index_complete_since(ix.id)
                    .is_some_and(|since| self.snapshot.read_ts >= since);
            if complete_for_snapshot {
                match authority
                    .reader
                    .index_probe(self.snapshot.read_ts, ix.id, &prefix)
                {
                    Ok(probed) => {
                        return Ok(match probed {
                            Some(owner)
                                if self.committed_index_owner_unchanged(t, owner, ix)? =>
                            {
                                Some(owner)
                            }
                            _ => None,
                        });
                    }
                    Err(Error::UnknownIndex { .. }) => {
                        // A concurrent `DROP INDEX` or `TRUNCATE TABLE` detached the index tree
                        // after our snapshot began; fall through to the snapshot scan below so
                        // snapshot isolation remains exact.
                    }
                    Err(e) => return Err(e),
                }
            }
            // Index is still backfilling, completed after our snapshot, or staged in this txn:
            // stream only the indexed columns in bounded chunks with cancellation and early exit
            // so snapshot isolation stays exact without materializing the full table or blobs.
            self.find_unique_index_holder_by_scan(t, def, ix, &prefix)
        })
    }

    /// Checks whether a live row holds primary key `key` in table `t` under this transaction's
    /// snapshot (plus own writes) and, when present, records a primary-key existence dependency so
    /// commit validation conflicts symmetrically against concurrent deletes of that key
    /// (`ADR-0017`).
    pub fn assert_pk_exists(&mut self, t: TableId, key: &[Value]) -> Result<bool> {
        let matched = self.guarded(Some(t), || {
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
            let encoded = Key::encode(def, key)?;
            let pk_id = require_pk(def)?;
            let reader = &*store.table(t).reader;
            let exists = if !self.has_any_writes() {
                reader
                    .index_probe(self.snapshot.read_ts, pk_id, &encoded)?
                    .is_some()
            } else {
                let committed = match reader.index_probe(self.snapshot.read_ts, pk_id, &encoded)? {
                    Some(id) if !self.has_write(t, id)? => Some(id),
                    _ => None,
                };
                let own = self.get_own_key(t, &encoded)?;
                committed.is_some() || own.is_some()
            };
            Ok(exists.then_some((pk_id, encoded)))
        })?;
        if let Some((pk_id, key)) = matched {
            self.record_key_ref(t, pk_id, key);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Checks whether a live row holds the non-NULL unique-index tuple of `row` on unique ordered
    /// index `index_id` in table `t` under this transaction's snapshot (plus own writes) and, when
    /// present, records a unique-index existence dependency so commit validation conflicts
    /// symmetrically against concurrent deletes or key updates freeing that tuple (`ADR-0017`).
    pub fn assert_unique_index_exists(
        &mut self,
        t: TableId,
        index_id: IndexId,
        row: &Row,
    ) -> Result<bool> {
        let matched_prefix = self.guarded(Some(t), || {
            let store = self.catalog_view();
            let ver = self.effective_catalog_version();
            let def = store.catalog.table_def(ver, t)?;
            let ixs = self.all_ordered_of(t)?;
            let ix = ixs
                .iter()
                .find(|ix| ix.id == index_id && ix.unique)
                .ok_or(Error::UnknownIndex { index: index_id })?;
            // Validate indexed columns before calling `ix.prefix` (which expects a checked row):
            // NULL in any indexed column returns `Ok(false)` without panicking, and mismatched
            // value types return `TypeMismatch`.
            for &cid in ix.columns() {
                let col = &def.columns[cid.index()];
                let val = row.slot(def, cid);
                if matches!(val, Value::Null) {
                    return Ok(None);
                }
                if !col.data_type.admits(val) {
                    return Err(Error::TypeMismatch { column: cid });
                }
            }
            let (prefix, has_null) = ix.prefix(def, row);
            if has_null {
                return Ok(None);
            }
            if def.primary_key_index == Some(ix.id) {
                if self.get_own_key(t, &prefix)?.is_some() {
                    return Ok(Some(prefix));
                }
            } else if self
                .state
                .indexes
                .own_holder(t, ix.id, &prefix, None)
                .is_some()
            {
                return Ok(Some(prefix));
            }
            let authority = store.table(t);
            let complete_for_snapshot = !self.is_staged_index(ix.id)
                && authority
                    .sink
                    .index_complete_since(ix.id)
                    .is_some_and(|since| self.snapshot.read_ts >= since);
            if complete_for_snapshot {
                match authority
                    .reader
                    .index_probe(self.snapshot.read_ts, ix.id, &prefix)
                {
                    Ok(probed) => {
                        let exists = match probed {
                            Some(owner) => self.committed_index_owner_unchanged(t, owner, ix)?,
                            None => false,
                        };
                        return Ok(exists.then_some(prefix));
                    }
                    // Concurrent DROP INDEX / IndexFailed detached the tree between the ready
                    // check and probe: fall through to the snapshot scan so commit validation can
                    // report `SchemaChanged` rather than raising a spurious `ForeignKeyViolation`.
                    Err(Error::UnknownIndex { .. }) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(self
                .find_unique_index_holder_by_scan(t, def, ix, &prefix)?
                .map(|_| prefix))
        })?;
        if let Some(prefix) = matched_prefix {
            self.record_key_ref(t, index_id, prefix);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Like [`Txn::get_by_pk`], returning only the requested `columns` in order and decoding
    /// only those slots from storage when the transaction has no buffered writes.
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
            // Borrow `&TableDef` and `&dyn TableReader` directly from the transaction's
            // active catalog view (zero `TableDef::clone`, zero `Arc::clone`).
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
            let encoded = Key::encode(def, key)?;
            let pk_id = require_pk(def)?;
            for c in columns {
                if c.index() >= def.columns.len() {
                    return Err(Error::UnknownColumnName {
                        name: format!("column {}", c.index()),
                    });
                }
            }
            let reader = &*store.table(t).reader;
            if !self.has_any_writes() {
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
                    reader.index_get(self.snapshot.read_ts, pk_id, &encoded, Some(stored))?
                else {
                    return Ok(None);
                };
                let mut out = Vec::with_capacity(columns.len());
                for &c in columns {
                    if def.is_dropped(c) {
                        out.push(Value::Null);
                    } else {
                        out.push(self.resolve_slot(&row, def, c)?.into_owned());
                    }
                }
                return Ok(Some((id, out)));
            }
            let Some((id, row)) = self.overlaid_by_key(reader, t, pk_id, &encoded)? else {
                return Ok(None);
            };
            let mut out = Vec::with_capacity(columns.len());
            for &c in columns {
                if def.is_dropped(c) {
                    out.push(Value::Null);
                } else {
                    out.push(self.resolve_slot(&row, def, c)?.into_owned());
                }
            }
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
        if self.has_any_writes() || keys.len() < 2 {
            return keys
                .iter()
                .map(|k| self.get_by_pk_projected(t, std::slice::from_ref(k), columns))
                .collect();
        }
        let (ids, batch) = self.guarded(Some(t), || {
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
            let reader = &*store.table(t).reader;
            let encoded: Vec<Key> = keys
                .iter()
                .map(|k| Key::encode(def, std::slice::from_ref(k)))
                .collect::<Result<_>>()?;
            let pk_id = require_pk(def)?;
            let mut ids = vec![None; encoded.len()];
            reader.index_probes(self.snapshot.read_ts, pk_id, &encoded, &mut ids)?;
            let present: Vec<RowId> =
                sorted_ids(&ids.iter().flatten().copied().collect::<Vec<_>>());
            let batch = reader
                .multi_get(
                    self.snapshot.read_ts,
                    &present,
                    Projection::Columns { def, columns },
                    crate::table::ReadCache::Fill,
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
        if !self.has_any_writes() && keys.len() >= 2 {
            return self.guarded(Some(t), || {
                let store = self.catalog_view();
                let def = store
                    .catalog
                    .table_def(self.effective_catalog_version(), t)?;
                crate::chunked::column_positions(def, columns, &[])?;
                let reader = &*store.table(t).reader;
                let encoded: Vec<Key> = keys
                    .iter()
                    .map(|k| Key::encode(def, std::slice::from_ref(k)))
                    .collect::<Result<_>>()?;
                let pk_id = require_pk(def)?;
                let mut ids = vec![None; encoded.len()];
                reader.index_probes(self.snapshot.read_ts, pk_id, &encoded, &mut ids)?;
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
                        crate::table::ReadCache::Fill,
                    )?
                    .into_batch()
                    .expect("a projected read"))
            });
        }
        let col_types: Vec<rizzdb_core::DataType> = self.guarded(Some(t), || {
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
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
    /// bounded `RowId` range reads of large tables; unlike [`Txn::scan`] it
    /// does not overlay this transaction's own writes, so a transaction that wrote `t` gets
    /// `Error::Unsupported`.
    ///
    /// `max` is clamped to the engine's `work_batch` (ADR-0019: the reference authority walks
    /// the chains under one hold of its lock, at most `work_batch` items). A chunk holds the
    /// visible rows among the chains walked, so it may hold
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
        if self.state.overlay.has_table(t) {
            return Err(Error::Unsupported {
                message: "scan_chunk of a table this transaction wrote".to_owned(),
            });
        }
        let max = max.min(self.engine.work_batch());
        self.guarded(Some(t), || {
            let (conform, authority) = self.resolve(t, |def| Ok(Conformer::of(def)))?;
            // One chunk of the table's scan cursor.
            let mut chunk =
                crate::table::scan_chunk(&*authority.reader, self.snapshot.read_ts, after, max)?;
            conform.in_place(&mut chunk.rows);
            for (_, _, row) in &mut chunk.rows {
                if row.has_blobs() {
                    *row = self.resolve_row(std::mem::replace(row, Row::new(Vec::new())))?;
                }
            }
            Ok(chunk)
        })
    }

    /// Streams the overlaid rows of table `t` in bounded chunks, invoking `on_chunk` per batch
    /// and stopping early as soon as `on_chunk` returns `Ok(false)` or `Err(_)`.
    ///
    /// Unlike [`Self::scan`], this never materializes the whole table in memory at once.
    pub fn scan_chunks<F>(&self, t: TableId, on_chunk: F) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        self.scan_chunks_inner(t, true, on_chunk)
    }

    /// Streams raw conformed rows of table `t` in bounded chunks **before** resolving out-of-row
    /// `.blb` references, allowing `verify` to inspect raw [`Row::blobs`] references before
    /// resolution (`ADR-0101`).
    pub(crate) fn scan_chunks_raw<F>(&self, t: TableId, on_chunk: F) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        self.scan_chunks_inner(t, false, on_chunk)
    }

    /// Unguarded counterpart of [`Self::scan_chunks_raw`] for callers already inside `self.guarded`.
    pub(crate) fn scan_chunks_raw_unguarded<F>(&self, t: TableId, on_chunk: F) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        self.scan_chunks_inner_unguarded(t, false, on_chunk)
    }

    fn scan_chunks_inner<F>(&self, t: TableId, resolve_blobs: bool, on_chunk: F) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        self.guarded(Some(t), || {
            self.scan_chunks_inner_unguarded(t, resolve_blobs, on_chunk)
        })
    }

    fn scan_chunks_inner_unguarded<F>(
        &self,
        t: TableId,
        resolve_blobs: bool,
        mut on_chunk: F,
    ) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        let (conform, authority) = self.resolve(t, |def| Ok(Conformer::of(def)))?;
        let mut own_iter = self.state.overlay.table_iter(t)?;
        let work_batch = self.engine.work_batch().max(1);
        let mut ask = 64usize.min(work_batch);
        let mut cursor = authority.reader.scan(
            self.snapshot.read_ts,
            crate::table::ScanRequest::rows(crate::table::RowIdRange::all()),
        )?;
        let mut out = Vec::with_capacity(ask.min(4096));
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(ask)?;
            self.pin.check_live()?;
            for (id, _, raw) in chunk.fetched.into_rows() {
                while own_iter.peek_id().is_some_and(|oid| oid < id) {
                    let (oid, op) = own_iter
                        .next_entry()?
                        .expect("peeked own write entry exists");
                    if let WriteOp::Insert(row)
                    | WriteOp::Update(row, _)
                    | WriteOp::Patch(row, ..) = op.into_owned()
                    {
                        let row = if resolve_blobs {
                            self.resolve_row(row)?
                        } else {
                            row
                        };
                        out.push((oid, row));
                        if out.len() >= work_batch && !on_chunk(std::mem::take(&mut out))? {
                            return Ok(());
                        }
                    }
                }
                if own_iter.peek_id() == Some(id) {
                    let (_, op) = own_iter
                        .next_entry()?
                        .expect("peeked own write entry exists");
                    if let WriteOp::Insert(row)
                    | WriteOp::Update(row, _)
                    | WriteOp::Patch(row, ..) = op.into_owned()
                    {
                        let row = if resolve_blobs {
                            self.resolve_row(row)?
                        } else {
                            row
                        };
                        out.push((id, row));
                    }
                } else {
                    let row = conform.row(raw);
                    let row = if resolve_blobs {
                        self.resolve_row(row)?
                    } else {
                        row
                    };
                    out.push((id, row));
                }
                if out.len() >= work_batch && !on_chunk(std::mem::take(&mut out))? {
                    return Ok(());
                }
            }
            if !out.is_empty() && !on_chunk(std::mem::take(&mut out))? {
                return Ok(());
            }
            if !chunk.more {
                break;
            }
            ask = ask.saturating_mul(2).min(work_batch);
        }
        drop(cursor);
        while let Some((oid, op)) = own_iter.next_entry()? {
            self.check_cancel()?;
            self.pin.check_live()?;
            if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) =
                op.into_owned()
            {
                let row = if resolve_blobs {
                    self.resolve_row(row)?
                } else {
                    row
                };
                out.push((oid, row));
                if out.len() >= work_batch && !on_chunk(std::mem::take(&mut out))? {
                    return Ok(());
                }
            }
        }
        if !out.is_empty() {
            self.pin.check_live()?;
            let _ = on_chunk(out)?;
        }
        Ok(())
    }

    /// Streams projected columns of table `t` in bounded chunks at the transaction's snapshot
    /// (used by `verify` to evaluate JSON bitmap sample predicates with `match_json_values_row`).
    pub(crate) fn scan_projected_chunks<F>(
        &self,
        t: TableId,
        columns: &[ColumnId],
        on_batch: F,
    ) -> Result<()>
    where
        F: FnMut(&rizzdb_core::Batch) -> Result<bool>,
    {
        self.guarded(Some(t), || {
            self.scan_projected_chunks_unguarded(t, columns, on_batch)
        })
    }

    /// Unguarded counterpart of [`Self::scan_projected_chunks`] for callers already inside
    /// `self.guarded`.
    pub(crate) fn scan_projected_chunks_unguarded<F>(
        &self,
        t: TableId,
        columns: &[ColumnId],
        mut on_batch: F,
    ) -> Result<()>
    where
        F: FnMut(&rizzdb_core::Batch) -> Result<bool>,
    {
        let (def, authority) = self.resolve(t, |d| Ok(d.clone()))?;
        let work_batch = self.engine.work_batch().max(1);
        let mut ask = 64usize.min(work_batch);
        let mut cursor = authority.reader.scan(
            self.snapshot.read_ts,
            crate::table::ScanRequest::columns(crate::table::RowIdRange::all(), &def, columns, &[]),
        )?;
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(ask)?;
            self.pin.check_live()?;
            if let Some(batch) = chunk.fetched.into_batch()
                && !batch.row_ids.is_empty()
                && !on_batch(&batch)?
            {
                return Ok(());
            }
            if !chunk.more {
                break;
            }
            ask = ask.saturating_mul(2).min(work_batch);
        }
        Ok(())
    }

    /// Streaming fallback probe for a unique ordered index whose tree is not yet ready at
    /// `read_ts`: projects only `ix.columns()` in bounded chunks with cancellation and early exit,
    /// avoiding full-table materialization and out-of-row blob reads on unrelated columns.
    fn find_unique_index_holder_by_scan(
        &self,
        t: TableId,
        def: &rizzdb_core::TableDef,
        ix: &rizzdb_index::ordered::OrderedIx,
        prefix: &Key,
    ) -> Result<Option<RowId>> {
        let mut found: Option<RowId> = None;
        let cols = ix.columns();
        let mut tuple: Vec<Value> = Vec::with_capacity(cols.len());
        self.scan_projected_chunks_unguarded(t, cols, |batch| {
            for (r, &rid) in batch.row_ids.iter().enumerate() {
                if (r & 0x3f) == 0 {
                    self.check_cancel()?;
                }
                if self.has_write(t, rid)? {
                    continue;
                }
                tuple.clear();
                let mut has_null = false;
                for col in &batch.columns {
                    let v = col.get(r);
                    if matches!(v, Value::Null) {
                        has_null = true;
                        break;
                    }
                    tuple.push(v);
                }
                if has_null {
                    continue;
                }
                let cand = Key::encode_index_prefix(ix.cols(), &tuple)
                    .expect("a checked projected tuple encodes");
                if cand == *prefix {
                    found = Some(rid);
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        if found.is_some() || !self.has_any_writes() {
            return Ok(found);
        }
        let reader = self.engine.blob_reader.as_ref();
        let mut iter = self.state.overlay.table_iter(t)?;
        let mut seen = 0usize;
        while let Some((rid, op)) = iter.next_entry()? {
            if (seen & 0x3f) == 0 {
                self.check_cancel()?;
            }
            seen += 1;
            let row = match op.as_ref() {
                WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => r,
                WriteOp::Delete(..) | WriteOp::Cancelled => continue,
            };
            let resolved = crate::blobs::resolve_row_slots(row, cols, reader)?;
            let (cand_prefix, cand_null) = ix.prefix(def, resolved.as_ref());
            if !cand_null && cand_prefix == *prefix {
                return Ok(Some(rid));
            }
        }
        Ok(None)
    }

    /// The overlaid rows with key in `range`, in key order (ADR-0025: `range` is a
    /// range of encoded keys of this table, built with [`KeyRange::from_values`] or
    /// [`KeyRange::prefix`], which check its bounds).
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    pub fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        self.guarded(Some(t), || self.scan_range_unguarded(t, range))
    }

    /// Streams the overlaid rows with key in `range` in ascending primary-key order in bounded
    /// chunks, invoking `on_chunk` per batch and stopping early as soon as `on_chunk` returns
    /// `Ok(false)` or `Err(_)`.
    ///
    /// Unlike [`Self::scan_range`], this never materializes the entire key range in memory at once
    /// and merges any uncommitted writes to `t` on the fly in primary-key order. When `limit_hint`
    /// is `Some(n)`, the initial storage fetch is capped at `n` rows so `LIMIT`/`OFFSET` queries
    /// avoid reading excess unprojected rows.
    pub fn scan_range_chunks<F>(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        mut on_chunk: F,
    ) -> Result<()>
    where
        F: FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    {
        self.guarded(Some(t), || {
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?;
            let pk_id = require_pk(def)?;
            if range.is_empty() {
                return Ok(());
            }
            let conform = Conformer::of(def);
            let has_own = self.state.overlay.has_table(t);
            let mut own_budget = rizzdb_core::ReadBudget::new(self.statement());
            let mut own_puts: Vec<(Key, RowId, Row)> = Vec::new();
            if has_own {
                let mut iter = self.state.overlay.table_iter(t)?;
                let mut seen = 0usize;
                while let Some((id, op)) = iter.next_entry()? {
                    seen += 1;
                    if seen & 255 == 0 {
                        self.check_cancel()?;
                    }
                    if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) =
                        op.into_owned()
                        && let Some(k) = def.key_of(&row)
                        && range.contains(&k)
                    {
                        let entry_bytes = k
                            .as_bytes()
                            .len()
                            .saturating_add(rizzdb_core::query_memory::row_entry_bytes(&row))
                            .saturating_add(24);
                        own_budget.grow(entry_bytes)?;
                        own_puts.push((k, id, row));
                    }
                }
            }
            if !own_puts.is_empty() {
                own_puts.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            }
            let work_batch = self.engine.work_batch().max(1);
            let max_chunk = work_batch.min(256);
            let mut ask = match limit_hint {
                Some(hint) => hint.clamp(1, max_chunk),
                None => 64usize.min(max_chunk),
            };
            let reader = &*store.table(t).reader;
            let ix_range = range.to_index_range();
            let mut cursor = reader.index_range(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                crate::table::Projection::Rows,
            )?;
            let mut own_pos = 0usize;
            loop {
                self.check_cancel()?;
                let chunk = cursor.next_chunk(ask)?;
                self.pin.check_live()?;
                let raw_rows = chunk.fetched.into_rows();
                let out = if !has_own {
                    let mut rows = Vec::with_capacity(raw_rows.len());
                    for (id, _, raw) in raw_rows {
                        rows.push((id, self.resolve_row(conform.row(raw))?));
                    }
                    rows
                } else {
                    let mut merged = Vec::with_capacity(raw_rows.len());
                    for (id, _, raw) in raw_rows {
                        if self.state.overlay.contains(t, id)? {
                            continue;
                        }
                        let row = self.resolve_row(conform.row(raw))?;
                        if let Some(ckey) = def.key_of(&row) {
                            while own_pos < own_puts.len() && own_puts[own_pos].0 <= ckey {
                                let (_, oid, ref orow) = own_puts[own_pos];
                                merged.push((oid, self.resolve_row(orow.clone())?));
                                own_pos += 1;
                            }
                        }
                        merged.push((id, row));
                    }
                    merged
                };
                if !out.is_empty() && !on_chunk(out)? {
                    return Ok(());
                }
                if !chunk.more {
                    break;
                }
                ask = ask.saturating_mul(2).min(max_chunk);
            }
            drop(cursor);
            while own_pos < own_puts.len() {
                self.check_cancel()?;
                self.pin.check_live()?;
                let end = (own_pos + max_chunk).min(own_puts.len());
                let mut part: Vec<(RowId, Row)> = Vec::with_capacity((end - own_pos).min(256));
                for (_, oid, orow) in &own_puts[own_pos..end] {
                    part.push((*oid, self.resolve_row(orow.clone())?));
                }
                own_pos = end;
                if !on_chunk(part)? {
                    return Ok(());
                }
            }
            Ok(())
        })
    }

    /// The smallest (`!max`) or largest (`max`) visible primary-key tuple of table `t` in
    /// `range`, with the transaction's write set overlaid, without reading rows from the row
    /// store.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or a storage read/corruption error.
    pub fn pk_extreme(
        &self,
        t: TableId,
        range: &KeyRange,
        max: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let pk_id = require_pk(&def)?;
            if range.is_empty() {
                return Ok(None);
            }
            let ix_range = range.to_index_range();
            let batch = self.engine.work_batch();
            let mut cursor: Option<Key> = None;
            let mut ask = 1usize;
            let mut best: Option<Key> = None;
            loop {
                self.check_cancel()?;
                let limit = ask.min(batch);
                let dir = if max {
                    crate::table::ScanDir::Reverse
                } else {
                    crate::table::ScanDir::Forward
                };
                let chunk = authority.reader.index_entries(
                    self.snapshot.read_ts,
                    pk_id,
                    &ix_range,
                    cursor.as_ref(),
                    dir,
                    limit,
                )?;
                let mut found_committed = None;
                for (key, id) in chunk.entries {
                    if !self.has_write(t, id)? {
                        found_committed = Some(Key::from_bytes(key.index_prefix()));
                        break;
                    }
                }
                if let Some(key) = found_committed {
                    best = Some(key);
                    break;
                }
                if !chunk.more {
                    break;
                }
                cursor = chunk.last;
                ask = ask.saturating_mul(2).min(batch);
            }
            let mut consider_op = |op: &WriteOp| {
                let row = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => row,
                    WriteOp::Delete(..) | WriteOp::Cancelled => return,
                };
                let Some(key) = def.key_of(row) else {
                    return;
                };
                if !range.contains(&key) {
                    return;
                }
                let better = match &best {
                    None => true,
                    Some(cur) => {
                        if max {
                            key > *cur
                        } else {
                            key < *cur
                        }
                    }
                };
                if better {
                    best = Some(key);
                }
            };
            let mut iter = self.state.overlay.table_iter(t)?;
            while let Some((_, op)) = iter.next_entry()? {
                consider_op(&op);
            }
            let Some(key) = best else {
                return Ok(None);
            };
            key.decode(&def)
                .ok_or_else(|| Error::StorageCorrupted {
                    file: format!("table {t}"),
                    offset: 0,
                    reason: "an undecodable primary key in the key tree".to_owned(),
                })
                .map(Some)
        })
    }

    /// The first `limit` rows of table `t` whose `RowId` is in `allowed`, in primary-key order
    /// (`desc`: reversed), without reading rows. Primary keys are unique, so no tie expansion is
    /// required.
    ///
    /// Returns `Ok(None)` if this transaction has writes on `t` or after `max_entries` key-tree
    /// entries are walked without reaching `limit`.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or storage read errors.
    pub fn key_entries_within(
        &self,
        t: TableId,
        desc: bool,
        limit: usize,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_entries: usize,
    ) -> Result<Option<Vec<RowId>>> {
        self.key_entries_within_range(t, &KeyRange::all(), desc, limit, allowed, max_entries)
    }

    /// Like [`Self::key_entries_within`], bounded to encoded primary keys in `range`.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or storage read errors.
    pub fn key_entries_within_range(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        allowed: &rizzdb_index::pbitmap::Candidates,
        max_entries: usize,
    ) -> Result<Option<Vec<RowId>>> {
        if self.has_writes_for_table(t) {
            return Ok(None);
        }
        if limit == 0 || allowed.is_empty() || range.is_empty() {
            return Ok(Some(Vec::new()));
        }
        self.guarded(Some(t), || {
            let def = self.def_of(t)?;
            let pk_id = require_pk(def)?;
            let ix_range = range.to_index_range();
            let authority = self.reader_of(t);
            let mut cursor: Option<Key> = None;
            let mut chunk_size = limit.saturating_mul(8).clamp(256, 8192);
            let mut out: Vec<RowId> = Vec::with_capacity(limit.min(1024));
            let mut walked = 0usize;
            loop {
                self.check_cancel()?;
                let dir = if desc {
                    crate::table::ScanDir::Reverse
                } else {
                    crate::table::ScanDir::Forward
                };
                let chunk = authority.index_entries(
                    self.snapshot.read_ts,
                    pk_id,
                    &ix_range,
                    cursor.as_ref(),
                    dir,
                    chunk_size,
                )?;
                let read = chunk.entries.len();
                // When `chunk.more` is true the authority walked `chunk_size` keys (including
                // tombstones and invisible versions), so count them against `max_entries`.
                walked = walked.saturating_add(if chunk.more {
                    chunk_size.max(read)
                } else {
                    read
                });
                for (_, id) in &chunk.entries {
                    if allowed.contains(id.sequence) {
                        out.push(*id);
                        if out.len() == limit {
                            return Ok(Some(out));
                        }
                    }
                }
                if !chunk.more {
                    return Ok(Some(out));
                }
                if walked >= max_entries {
                    return Ok(None);
                }
                let Some(last) = chunk.last else {
                    return Ok(Some(out));
                };
                cursor = Some(last);
                chunk_size = chunk_size.saturating_mul(2).min(8192);
            }
        })
    }

    /// Reads up to `limit` visible primary-key entries of table `t` in `range` in ascending
    /// (`!rev`) or descending (`rev`) key order, with the transaction's write set overlaid.
    #[allow(clippy::type_complexity)]
    fn key_read_unguarded(
        &self,
        t: TableId,
        def: &rizzdb_core::TableDef,
        authority: &dyn TableReader,
        range: &KeyRange,
        rev: bool,
        limit: Option<usize>,
    ) -> Result<Vec<(Key, RowId, Option<Row>)>> {
        let pk_id = require_pk(def)?;
        if range.is_empty() || limit == Some(0) {
            return Ok(Vec::new());
        }
        let ix_range = range.to_index_range();
        let batch = self.engine.work_batch();
        let mut committed: Vec<(Key, RowId, Option<Row>)> = Vec::new();
        let mut cursor: Option<Key> = None;
        let mut ask = 0usize;
        // The entries kept count against the query's memory pool while they are read.
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        loop {
            self.check_cancel()?;
            let need = limit.map_or(batch, |n| n.saturating_sub(committed.len()).clamp(1, batch));
            let max = need.max(ask).min(batch);
            let dir = if rev {
                crate::table::ScanDir::Reverse
            } else {
                crate::table::ScanDir::Forward
            };
            let chunk = authority.index_entries(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                cursor.as_ref(),
                dir,
                max,
            )?;
            ask = if chunk.entries.len() < max {
                max.saturating_mul(2)
            } else {
                0
            };
            let before = committed.len();
            for (key, id) in chunk.entries {
                if !self.has_write(t, id)? {
                    committed.push((Key::from_bytes(key.index_prefix()), id, None));
                }
            }
            budget.grow(crate::chunked::key_entries_bytes(&committed[before..]))?;
            // Own writes only add live entries (shadowed committed rows are filtered above), so
            // the first `limit` unshadowed committed entries suffice.
            if !chunk.more || limit.is_some_and(|n| committed.len() >= n) {
                break;
            }
            cursor = chunk.last;
        }
        let before_own = committed.len();
        if self.state.overlay.has_table(t) {
            let mut iter = self.state.overlay.table_iter(t)?;
            let mut seen = 0usize;
            while let Some((id, op)) = iter.next_entry()? {
                seen += 1;
                if seen & 255 == 0 {
                    self.check_cancel()?;
                }
                if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) =
                    op.into_owned()
                    && let Some(key) = def.key_of(&row)
                    && range.contains(&key)
                {
                    let start = committed.len();
                    committed.push((key, id, Some(row)));
                    budget.grow(crate::chunked::key_entries_bytes(&committed[start..]))?;
                }
            }
        }
        if committed.len() != before_own {
            if rev {
                committed.sort_by(|a, b| b.0.cmp(&a.0));
            } else {
                committed.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
        if let Some(n) = limit {
            committed.truncate(n);
        }
        Ok(committed)
    }

    /// Reads the primary-key entries in `range` selected by `keep`, with write-set overlay.
    #[allow(clippy::type_complexity)]
    fn key_keep_read_unguarded(
        &self,
        t: TableId,
        def: &rizzdb_core::TableDef,
        authority: &dyn TableReader,
        range: &KeyRange,
        keep: &crate::IndexKeep,
    ) -> Result<Vec<(Key, RowId, Option<Row>)>> {
        use crate::IndexKeep;
        let ties = |key: &Key, tie: &std::ops::Range<usize>| decode_pk_tie_prefix(t, def, key, tie);
        match keep {
            IndexKeep::All => self.key_read_unguarded(t, def, authority, range, false, None),
            IndexKeep::First { n: 0, .. } | IndexKeep::Last { n: 0, .. } => Ok(Vec::new()),
            IndexKeep::First { n, tie } => {
                if tie.start == 0 && tie.end == def.primary_key.len() {
                    return self.key_read_unguarded(t, def, authority, range, false, Some(*n));
                }
                let mut limit = n.saturating_add(1);
                loop {
                    self.check_cancel()?;
                    let mut read =
                        self.key_read_unguarded(t, def, authority, range, false, Some(limit))?;
                    if read.len() <= *n {
                        return Ok(read);
                    }
                    let at = ties(&read[*n - 1].0, tie)?;
                    let mut to = *n;
                    while to < read.len() && ties(&read[to].0, tie)? == at {
                        to += 1;
                    }
                    if to < read.len() || read.len() < limit {
                        read.truncate(to);
                        return Ok(read);
                    }
                    limit = limit.saturating_mul(2);
                }
            }
            IndexKeep::Last { n, tie } => {
                if tie.start == 0 && tie.end == def.primary_key.len() {
                    let mut read =
                        self.key_read_unguarded(t, def, authority, range, true, Some(*n))?;
                    read.reverse();
                    return Ok(read);
                }
                let mut limit = n.saturating_add(1);
                loop {
                    self.check_cancel()?;
                    let mut read =
                        self.key_read_unguarded(t, def, authority, range, true, Some(limit))?;
                    if read.len() <= *n {
                        read.reverse();
                        return Ok(read);
                    }
                    let at = ties(&read[*n - 1].0, tie)?;
                    let mut to = *n;
                    while to < read.len() && ties(&read[to].0, tie)? == at {
                        to += 1;
                    }
                    if to < read.len() || read.len() < limit {
                        read.truncate(to);
                        read.reverse();
                        return Ok(read);
                    }
                    limit = limit.saturating_mul(2);
                }
            }
        }
    }

    /// Reads the primary-key range entries selected by `keep` from the key tree and fetches only
    /// those rows' `columns`, returned as a batch in ascending `RowId` order with write-set
    /// overlay.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `SnapshotTooOld`, or a storage read error.
    pub fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &crate::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.scan_range_cursor(t, range, keep, columns)?
            .collect_batch()
    }

    /// [`Txn::scan_range_keep_columns`] as a [`crate::RowCursor`]: the kept entries are read
    /// now, their rows a bounded batch at a time, in `RowId` order.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `SnapshotTooOld`, `MemoryBudgetExceeded`,
    /// `Cancelled`, or a storage read error.
    pub fn scan_range_cursor<'t>(
        &'t self,
        t: TableId,
        range: &KeyRange,
        keep: &crate::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<crate::RowCursor<'t>> {
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            crate::chunked::column_positions(&def, columns, &[])?;
            let (ids, own) = if matches!(keep, crate::IndexKeep::All) && !self.wrote_table(t) {
                // No own entry to merge: the row ids alone, without the keys.
                (
                    self.key_range_ids_unguarded(&def, &*authority.reader, range)?,
                    Vec::new(),
                )
            } else {
                let read =
                    self.key_keep_read_unguarded(t, &def, &*authority.reader, range, keep)?;
                let mut budget = rizzdb_core::ReadBudget::new(self.statement());
                budget.grow(crate::chunked::key_entries_bytes(&read))?;
                crate::row_cursor::split_entries(read)
            };
            crate::RowCursor::open(self, t, def, columns, ids, own)
        })
    }

    /// Whether this transaction wrote a row of table `t`.
    fn wrote_table(&self, t: TableId) -> bool {
        self.has_writes_for_table(t)
    }

    /// The committed row ids of a primary-key range at the snapshot, in key order, read in
    /// work-batch chunks that poll cancellation and are charged to the query memory pool.
    fn key_range_ids_unguarded(
        &self,
        def: &rizzdb_core::TableDef,
        authority: &dyn TableReader,
        range: &KeyRange,
    ) -> Result<Vec<RowId>> {
        let pk_id = require_pk(def)?;
        let mut ids = Vec::new();
        if range.is_empty() {
            return Ok(ids);
        }
        let ix_range = range.to_index_range();
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut cursor = authority.index_range(
            self.snapshot.read_ts,
            pk_id,
            &ix_range,
            crate::table::Projection::Columns { def, columns: &[] },
        )?;
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(self.engine.work_batch())?;
            let crate::table::Fetched::Columns(b) = chunk.fetched else {
                unreachable!("a columns projection gives columns")
            };
            budget.grow(b.row_ids.len() * std::mem::size_of::<RowId>())?;
            ids.extend_from_slice(&b.row_ids);
            if !chunk.more {
                return Ok(ids);
            }
        }
    }

    /// Chunked early-stopping primary-key range scan with a row predicate and `ORDER BY … LIMIT`
    /// pushdown.
    ///
    /// Walks the key tree in ascending (`!desc`) or descending (`desc`) order in bounded chunks,
    /// applies an optional bitmap `prefilter`, evaluates `predicate` on `predicate_columns` first
    /// when named, fetches whole rows only for passing entries, and stops once `limit` matching
    /// rows and any trailing entries sharing the `tie` prefix at the cut have been collected.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or a storage read error.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_range_filter_limit(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&crate::BitmapScan>,
        predicate_columns: &[ColumnId],
        mut predicate: impl FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        if limit == 0 || range.is_empty() {
            return Ok(Vec::new());
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let allowed = prefilter
                .map(|s| self.bitmap_prefilter(s))
                .transpose()?
                .flatten();
            if let Some((ref c, _)) = allowed
                && c.is_empty()
                && !self.has_writes_for_table(t)
            {
                return Ok(Vec::new());
            }
            let full_pk = tie.start == 0 && tie.end == def.primary_key.len();
            let ties = |key: &Key| decode_pk_tie_prefix(t, &def, key, tie);
            let mut cur_range = range.clone();
            let max_chunk = if allowed.is_some() { 8192 } else { 2048 };
            let mut chunk_size = if allowed.is_some() {
                limit.saturating_mul(16).clamp(256, 2048)
            } else {
                limit.saturating_mul(4).clamp(64, 1024)
            };
            let mut out: Vec<(RowId, Row)> = Vec::with_capacity(limit.min(1024));
            let mut out_budget = rizzdb_core::ReadBudget::new(self.statement());
            let mut cutoff_tie: Option<Vec<Value>> = None;
            let conform = Conformer::of(&def);
            loop {
                self.check_cancel()?;
                let mut entries = self.key_read_unguarded(
                    t,
                    &def,
                    &*authority.reader,
                    &cur_range,
                    desc,
                    Some(chunk_size),
                )?;
                let fetched_count = entries.len();
                if fetched_count == 0 {
                    break;
                }
                let last_key = entries[fetched_count - 1].0.clone();
                let mut done_after_chunk = false;
                if let Some(ref at) = cutoff_tie
                    && let Some(pos) = crate::ordered::find_tie_break(&entries, at, ties)?
                {
                    entries.truncate(pos);
                    done_after_chunk = true;
                }
                if let Some((ref c, _)) = allowed {
                    entries.retain(|(_, id, own)| own.is_some() || c.contains(id.sequence));
                }
                if !predicate_columns.is_empty() && !entries.is_empty() {
                    let mut ids: Vec<RowId> = entries
                        .iter()
                        .filter(|(_, _, own)| own.is_none())
                        .map(|(_, id, _)| *id)
                        .collect();
                    ids.sort_unstable();
                    let mut pass: std::collections::HashSet<RowId> =
                        std::collections::HashSet::with_capacity(ids.len());
                    if !ids.is_empty() {
                        let batch = self.fetch_from_store(
                            &*authority.reader,
                            &def,
                            &ids,
                            predicate_columns,
                        )?;
                        let mut values = vec![Value::Null; def.columns.len()];
                        for r in 0..batch.row_ids.len() {
                            for (column, c) in batch.columns.iter().zip(predicate_columns) {
                                values[c.index()] = column.get(r);
                            }
                            if predicate(&Row::new(values.clone())) {
                                pass.insert(batch.row_ids[r]);
                            }
                        }
                    }
                    let mut kept = Vec::with_capacity(entries.len());
                    for entry in entries {
                        let keep = match &entry.2 {
                            Some(row) => {
                                let resolved = crate::blobs::resolve_row_slots(
                                    row,
                                    predicate_columns,
                                    self.engine.blob_reader.as_ref(),
                                )?;
                                predicate(&resolved)
                            }
                            None => pass.contains(&entry.1),
                        };
                        if keep {
                            kept.push(entry);
                        }
                    }
                    entries = kept;
                    let need = limit.saturating_sub(out.len());
                    if cutoff_tie.is_none() && need > 0 && entries.len() > need {
                        if full_pk {
                            entries.truncate(need);
                            done_after_chunk = true;
                        } else {
                            let at = ties(&entries[need - 1].0)?;
                            if let Some(end) =
                                crate::ordered::find_tie_break(&entries[need..], &at, ties)?
                            {
                                entries.truncate(need + end);
                                done_after_chunk = true;
                            }
                        }
                    }
                }
                if !entries.is_empty() {
                    let mut ids: Vec<RowId> = entries
                        .iter()
                        .filter(|(_, _, own)| own.is_none())
                        .map(|(_, id, _)| *id)
                        .collect();
                    ids.sort_unstable();
                    let fetched: std::collections::HashMap<RowId, Row> = if ids.is_empty() {
                        std::collections::HashMap::new()
                    } else {
                        authority
                            .reader
                            .multi_get(
                                self.snapshot.read_ts,
                                &ids,
                                Projection::Rows,
                                crate::table::ReadCache::Fill,
                            )?
                            .into_rows()
                            .into_iter()
                            .map(|(id, _, row)| (id, conform.row(row)))
                            .collect()
                    };
                    for (key, id, own) in entries {
                        let row = match own {
                            Some(row) => self.resolve_row(row)?,
                            None => match fetched.get(&id) {
                                Some(row) => self.resolve_row(row.clone())?,
                                None => self.missing_index_row(id)?,
                            },
                        };
                        if let Some(ref at) = cutoff_tie {
                            if ties(&key)? != *at {
                                return Ok(out);
                            }
                            if predicate(&row) {
                                out_budget
                                    .grow(rizzdb_core::query_memory::row_entry_bytes(&row))?;
                                out.push((id, row));
                            }
                        } else if predicate(&row) {
                            out_budget.grow(rizzdb_core::query_memory::row_entry_bytes(&row))?;
                            out.push((id, row));
                            if out.len() == limit {
                                if full_pk {
                                    return Ok(out);
                                }
                                cutoff_tie = Some(ties(&key)?);
                            }
                        }
                    }
                }
                if done_after_chunk || fetched_count < chunk_size {
                    break;
                }
                if desc {
                    cur_range.upper = std::ops::Bound::Excluded(last_key);
                } else {
                    cur_range.lower = std::ops::Bound::Excluded(last_key);
                }
                chunk_size = chunk_size.saturating_mul(2).min(max_chunk);
            }
            Ok(out)
        })
    }

    /// Projected counterpart of [`Txn::scan_range_filter_limit`]: returns a `RowId`-ordered
    /// [`Batch`] containing only `output_columns`, skips row-store predicate fetches for clean
    /// committed bitmap hits when `prefilter_exact` is `true` (`ADR-0008`), and bounds remaining
    /// predicate fetches to sub-batches sized to `limit`.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `SnapshotTooOld`, or a storage read error.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_range_filter_limit_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<crate::Prefilter<'_>>,
        prefilter_exact: bool,
        predicate_columns: &[ColumnId],
        output_columns: &[ColumnId],
        mut predicate: impl FnMut(&Row) -> bool,
    ) -> Result<Batch> {
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let empty_batch = || Batch {
                row_ids: Vec::new(),
                columns: output_columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            if limit == 0 || range.is_empty() {
                return Ok(empty_batch());
            }
            let rows_includes_own = matches!(prefilter, Some(crate::Prefilter::Rows(_)));
            let allowed = prefilter
                .map(|p| self.prefilter_rows(p))
                .transpose()?
                .flatten();
            if let Some((ref c, _, _)) = allowed
                && c.is_empty()
                && (rows_includes_own || !self.has_writes_for_table(t))
            {
                return Ok(empty_batch());
            }
            let dirty_if_exact = if prefilter_exact {
                allowed.as_ref().and_then(|(_, d, _)| d.as_ref())
            } else {
                None
            };
            let full_pk = tie.start == 0 && tie.end == def.primary_key.len();
            let ties = |key: &Key| decode_pk_tie_prefix(t, &def, key, tie);
            let mut cur_range = range.clone();
            let max_chunk = if allowed.is_some() { 8192 } else { 2048 };
            let mut chunk_size = if allowed.is_some() {
                limit.saturating_mul(16).clamp(256, 2048)
            } else {
                limit.saturating_mul(4).clamp(64, 1024)
            };
            let mut accepted: Vec<(Key, RowId, Option<Row>)> = Vec::with_capacity(limit.min(1024));
            let mut accepted_budget = rizzdb_core::ReadBudget::new(self.statement());
            let mut cutoff_tie: Option<Vec<Value>> = None;
            loop {
                self.check_cancel()?;
                let mut entries = self.key_read_unguarded(
                    t,
                    &def,
                    &*authority.reader,
                    &cur_range,
                    desc,
                    Some(chunk_size),
                )?;
                let fetched_count = entries.len();
                if fetched_count == 0 {
                    break;
                }
                let last_key = entries[fetched_count - 1].0.clone();
                let mut done_after_chunk = false;
                if let Some(ref at) = cutoff_tie
                    && let Some(pos) = crate::ordered::find_tie_break(&entries, at, ties)?
                {
                    entries.truncate(pos);
                    done_after_chunk = true;
                }
                if let Some((ref c, _, _)) = allowed {
                    entries.retain(|(_, id, own)| {
                        (!rows_includes_own && own.is_some()) || c.contains(id.sequence)
                    });
                }
                if self.filter_limit_accept_chunk(
                    &*authority.reader,
                    &def,
                    entries,
                    dirty_if_exact,
                    predicate_columns,
                    &mut predicate,
                    limit,
                    full_pk,
                    ties,
                    &mut cutoff_tie,
                    &mut accepted,
                    &mut accepted_budget,
                )? {
                    done_after_chunk = true;
                }
                if done_after_chunk || fetched_count < chunk_size {
                    break;
                }
                if desc {
                    cur_range.upper = std::ops::Bound::Excluded(last_key);
                } else {
                    cur_range.lower = std::ops::Bound::Excluded(last_key);
                }
                chunk_size = chunk_size.saturating_mul(2).min(max_chunk);
            }
            if accepted.is_empty() {
                return Ok(empty_batch());
            }
            if output_columns.is_empty() {
                let mut row_ids: Vec<RowId> = accepted.into_iter().map(|(_, id, _)| id).collect();
                row_ids.sort_unstable();
                return Ok(Batch {
                    row_ids,
                    columns: Vec::new(),
                });
            }
            let mut own: Vec<(RowId, &Row)> = accepted
                .iter()
                .filter_map(|(_, id, row)| row.as_ref().map(|r| (*id, r)))
                .collect();
            own.sort_unstable_by_key(|(id, _)| *id);
            let mut ids: Vec<RowId> = accepted
                .iter()
                .filter(|(_, _, row)| row.is_none())
                .map(|(_, id, _)| *id)
                .collect();
            ids.sort_unstable();
            let mut merge_budget = rizzdb_core::ReadBudget::new(self.statement());
            let committed = self.fetch_from_store_budgeted(
                &*authority.reader,
                &def,
                &ids,
                output_columns,
                &mut merge_budget,
            )?;
            crate::index::merge_batch(
                committed,
                &own,
                &def,
                output_columns,
                self.engine.blob_reader.as_ref(),
                &mut merge_budget,
            )
        })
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
        if self.state.overlay.has_table(t) {
            return Ok(None);
        }
        let def = self
            .catalog_view()
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
        if def.storage == rizzdb_core::TableStorage::Reference {
            return Ok(None);
        }
        self.scan_range_columns(t, range, columns).map(Some)
    }

    /// **Measurement only:** [`Txn::scan_range`]'s committed rows projected to `columns` (the
    /// storage may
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
        if self.state.overlay.has_table(t) {
            return Err(Error::Unsupported {
                message: "scan_range_columns in a transaction that wrote the table".to_owned(),
            });
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let pk_id = require_pk(&def)?;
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
            let ix_range = range.to_index_range();
            let mut cursor = authority.reader.index_range(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                crate::table::Projection::Columns { def: &def, columns },
            )?;
            let mut budget = rizzdb_core::ReadBudget::new(self.statement());
            loop {
                self.check_cancel()?;
                let chunk = cursor.next_chunk(self.engine.work_batch())?;
                if let crate::table::Fetched::Columns(b) = chunk.fetched {
                    if out.row_ids.is_empty() && !chunk.more {
                        return Ok(b);
                    }
                    budget.grow(rizzdb_core::query_memory::batch_bytes(&b))?;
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

    /// At most `max` (≥ 1) committed rows of `t` with key in `range`, projected to `columns`, in
    /// key order (the storage decodes only those slots where it can), and whether rows may
    /// follow, read again after the last row's key: `None` when the transaction wrote `t`,
    /// whose own writes this read does not merge.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`, `Unsupported` for a keyless table, or a storage
    /// read error.
    pub fn key_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
        max: usize,
    ) -> Result<Option<(Batch, bool)>> {
        if self.wrote_table(t) {
            return Ok(None);
        }
        self.guarded(Some(t), || {
            let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
            let pk_id = require_pk(&def)?;
            crate::chunked::column_positions(&def, columns, &[])?;
            if range.is_empty() {
                let columns = columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect();
                return Ok(Some((
                    Batch {
                        row_ids: Vec::new(),
                        columns,
                    },
                    false,
                )));
            }
            let ix_range = range.to_index_range();
            let mut cursor = authority.reader.index_range(
                self.snapshot.read_ts,
                pk_id,
                &ix_range,
                crate::table::Projection::Columns { def: &def, columns },
            )?;
            self.check_cancel()?;
            let chunk = cursor.next_chunk(max.max(1))?;
            self.pin.check_live()?;
            let batch = match chunk.fetched {
                crate::table::Fetched::Columns(b) => b,
                crate::table::Fetched::Rows(_) => {
                    return Err(Error::InvalidQuery {
                        message: "a column projection read rows".to_owned(),
                    });
                }
            };
            Ok(Some((batch, chunk.more)))
        })
    }

    /// The table's visible rows at the snapshot as a batch of `columns` (table columns, in this
    /// order), keeping rows whose `filter` column lies in its range, with the write-set overlay
    /// (the planner's `Scan::TableColumns`): [`Txn::table_columns`] collected into one batch.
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
    /// write-set overlay: each batch has at most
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

    /// Like [`Txn::table_columns_filtered`], additionally pushing typed JSON path filters and
    /// subcolumn projections directly into storage scans (ADR-0049).
    ///
    /// # Errors
    ///
    /// As [`Txn::table_columns`].
    pub fn table_columns_json<'t>(
        &'t self,
        t: TableId,
        columns: &'t [ColumnId],
        filter: &'t [ValueRange],
        text_filters: &'t [rizzdb_core::TextFilter],
        json_filters: &'t [rizzdb_core::JsonPathFilter],
        json_projs: &'t [rizzdb_core::JsonPathProj],
    ) -> Result<crate::BatchStream<'t>> {
        self.guarded(Some(t), || {
            crate::BatchStream::open_with_json(
                self,
                t,
                Some(columns),
                false,
                filter,
                text_filters,
                json_filters,
                json_projs,
            )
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
    pub fn table(&self, name: &str) -> Result<TableId> {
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
                authority
                    .multi_get(
                        self.snapshot.read_ts,
                        &[id],
                        crate::table::Projection::Rows,
                        crate::table::ReadCache::Fill,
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
        let mut out = Vec::with_capacity(rows.len());
        for (id, row) in rows {
            out.push((id, self.resolve_row(row)?));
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
        let mut cursor = reader.index_range(
            self.snapshot.read_ts,
            pk_id,
            &ix_range,
            crate::table::Projection::Rows,
        )?;
        let mut found = Vec::new();
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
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
            budget.grow(
                found[before..]
                    .iter()
                    .map(|(_, row)| rizzdb_core::query_memory::row_entry_bytes(row))
                    .sum(),
            )?;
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
                out.push((id, self.resolve_row(row)?));
            }
            return Ok(out);
        }
        let def = self.def_of(t)?;
        let mut rows = self.overlay_table(committed, t, |row| {
            def.key_of(row).is_some_and(|k| range.contains(&k))
        })?;
        // Key order is the order of the key columns' value tuples (ADR-0025's order
        // property): sort by them, without encoding a key per row.
        rows.sort_by(|a, b| {
            def.primary_key
                .iter()
                // slot: key columns are never dropped, and the rows are conformed
                .map(|c| a.1.values()[c.index()].cmp(&b.1.values()[c.index()]))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut out = Vec::with_capacity(rows.len());
        for (id, row) in rows {
            out.push((id, self.resolve_row(row)?));
        }
        Ok(out)
    }
}

fn decode_pk_tie_prefix(
    table: TableId,
    def: &rizzdb_core::TableDef,
    key: &Key,
    tie: &std::ops::Range<usize>,
) -> Result<Vec<Value>> {
    let Some(tuple) = key.decode(def) else {
        return Err(Error::StorageCorrupted {
            file: format!("table {table} primary key"),
            offset: 0,
            reason: "an undecodable primary-key entry".to_owned(),
        });
    };
    tuple
        .get(tie.clone())
        .map(<[Value]>::to_vec)
        .ok_or_else(|| Error::StorageCorrupted {
            file: format!("table {table} primary key"),
            offset: 0,
            reason: format!(
                "primary-key tie range {:?} out of bounds for tuple len {}",
                tie,
                tuple.len()
            ),
        })
}
