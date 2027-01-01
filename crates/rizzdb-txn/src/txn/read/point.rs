//! Point and primary-key / unique-index lookups with write-set overlay.

use rizzdb_core::{Batch, ColumnId, Error, IndexId, Key, Result, Row, RowId, TableId, Value};

use super::super::{Conformer, ProjectedRow, Txn, WriteOp, sorted_ids};
use super::require_pk;
use crate::table::Projection;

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
            let stmt = self.statement();
            let fetched = authority
                .reader
                .multi_get(
                    self.snapshot.read_ts,
                    &committed,
                    Projection::Rows,
                    crate::table::ReadCache::Fill,
                    Some(&stmt),
                )?
                .into_rows();
            let mut committed = fetched.into_iter().peekable();
            let mut budget = rizzdb_core::ReadBudget::new(stmt);
            let mut out = Vec::new();
            for id in ids {
                self.check_cancel()?;
                match self.get_write(t, id)? {
                    Some(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    ) => {
                        out.push((id, self.resolve_row_budgeted(row, &mut budget)?));
                    }
                    Some(WriteOp::Delete(..)) => {}
                    Some(WriteOp::Cancelled) | None => {
                        if let Some((_, _, row)) = committed.next_if(|(c, _, _)| *c == id) {
                            out.push((
                                id,
                                self.resolve_row_budgeted(conform.row(row), &mut budget)?,
                            ));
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
            let stmt = self.statement();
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
                        Some(&stmt),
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
                    Some(&stmt),
                )?
                .into_batch()
                .expect("a projected read");
            let mut budget = rizzdb_core::ReadBudget::new(stmt);
            budget.grow(rizzdb_core::query_memory::batch_bytes(&fetched))?;
            let mut out = Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            let mut j = 0;
            for id in ids {
                self.check_cancel()?;
                match self.get_write(t, id)? {
                    Some(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    ) => {
                        budget.grow(std::mem::size_of::<RowId>())?;
                        out.row_ids.push(id);
                        for (col, c) in out.columns.iter_mut().zip(columns) {
                            let v = self.resolve_slot_budgeted(&row, &def, *c, &mut budget)?;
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

    /// The overlaid row with this primary key: one value per key column, in key order
    /// (docs/internals/storage-and-wal.md).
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
            let Some(tuple) = ix.eval_tuple(def, row)? else {
                return Ok(None);
            };
            if tuple.iter().any(|v| matches!(v, Value::Null)) {
                return Ok(None);
            }
            let prefix = Key::encode_index_prefix(ix.cols(), &tuple)?;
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
                match self.probe_committed_unique_index(&*authority.reader, ix, &prefix) {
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

    /// Probes a completed committed unique ordered index for `prefix` at `self.snapshot.read_ts`.
    ///
    /// Indexes without a lossless trailer use the O(1) Bloom-filtered `TableReader::index_probe`
    /// path (`entry == prefix || row_id`). Indexes with a post-tuple lossless trailer
    /// (`INTERVAL`, `INTERVAL[]`; `docs/internals/sql-and-types.md`) use a bounded forward range seek over
    /// `[prefix, prefix.succ())`, stepping past any tombstones so colliding interval
    /// representations (`'1 mon'` vs `'30 days'`) are detected identically to PostgreSQL.
    pub(crate) fn probe_committed_unique_index(
        &self,
        reader: &dyn crate::table::TableReader,
        ix: &rizzdb_index::ordered::OrderedIx,
        prefix: &Key,
    ) -> Result<Option<RowId>> {
        if !ix.has_lossless_trailer() {
            return reader.index_probe(self.snapshot.read_ts, ix.id, prefix);
        }
        let range = rizzdb_core::KeyRange {
            lower: std::ops::Bound::Included(prefix.clone()),
            upper: prefix
                .succ()
                .map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
        };
        let batch = self.engine.work_batch();
        let mut cursor: Option<Key> = None;
        let mut ask = 1usize;
        loop {
            self.check_cancel()?;
            let limit = ask.min(batch);
            let chunk = reader.index_entries(
                self.snapshot.read_ts,
                ix.id,
                &range,
                cursor.as_ref(),
                crate::table::ScanDir::Forward,
                limit,
            )?;
            for (key, owner) in chunk.entries {
                let Some(sort_prefix) = key.index_sort_prefix(ix.cols()) else {
                    let _ = ix.decode_checked(ix.id, &key)?;
                    return Err(rizzdb_core::Error::storage_corrupted(
                        format!("index {}", ix.id),
                        0,
                        "unique index entry missing sort prefix",
                    ));
                };
                if sort_prefix == prefix.as_bytes() {
                    return Ok(Some(owner));
                }
            }
            if !chunk.more {
                return Ok(None);
            }
            cursor = chunk.last;
            ask = ask.saturating_mul(2).min(batch);
        }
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
            // Validate referenced columns before evaluating `ix.eval_tuple`: mismatched non-NULL
            // value types return `TypeMismatch`, and any NULL tuple component returns `Ok(None)`
            // without tripping `NullViolation` on a `NOT NULL` key slot.
            for &cid in ix.referenced_columns() {
                let col = &def.columns[cid.index()];
                let val = row.slot(def, cid);
                if !matches!(val, Value::Null) && !col.data_type.admits(val) {
                    return Err(Error::TypeMismatch { column: cid });
                }
            }
            let Some(tuple) = ix.eval_tuple(def, row)? else {
                return Ok(None);
            };
            if tuple.iter().any(|v| matches!(v, Value::Null)) {
                return Ok(None);
            }
            let prefix = Key::encode_index_prefix(ix.cols(), &tuple)?;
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
                match self.probe_committed_unique_index(&*authority.reader, ix, &prefix) {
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
            let stmt = self.statement();
            let batch = reader
                .multi_get(
                    self.snapshot.read_ts,
                    &present,
                    Projection::Columns { def, columns },
                    crate::table::ReadCache::Fill,
                    Some(&stmt),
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
                let stmt = self.statement();
                Ok(reader
                    .multi_get(
                        self.snapshot.read_ts,
                        &present,
                        Projection::Columns { def, columns },
                        crate::table::ReadCache::Fill,
                        Some(&stmt),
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
}
