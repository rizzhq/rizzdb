//! A transaction's index read paths (one root per query, ADR-0008).

use std::collections::BTreeMap;

use rizzdb_core::{Batch, ColumnId, Error, IndexDef, IndexId, Result, Row, RowId, Value};

use crate::table::{Projection, TableReader};
use crate::txn::{Txn, WriteOp, overlay};
use rizzdb_sync::sync::Ordering;

/// Counts rows per code of `position` (its value or band), in code order (zero
/// counts never appear).
fn facets(rows: &[(RowId, Row)], position: &rizzdb_core::BitmapColumn) -> Vec<(Value, usize)> {
    let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
    for (_, row) in rows {
        let value = &row.values()[position.column.index()]; // slot: conformed or own rows
        *counts.entry(position.code_of(value)).or_default() += 1;
    }
    counts.into_iter().collect()
}

/// The first of `wanted` (ascending) missing from `found` (ascending, a subsequence).
fn first_missing(wanted: &[RowId], found: impl Iterator<Item = RowId>) -> Option<RowId> {
    let mut found = found.peekable();
    for id in wanted {
        if found.next_if_eq(id).is_none() {
            return Some(*id);
        }
    }
    None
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

/// Merges own rows (their values pushed, resolving projected out-of-row blobs) into a committed
/// batch by `RowId`.
pub(crate) fn merge_batch(
    committed: Batch,
    own: &[(RowId, &Row)],
    table: &rizzdb_core::TableDef,
    columns: &[ColumnId],
    blob_reader: &dyn rizzdb_core::BlobReader,
) -> Result<Batch> {
    merge_batch_with_json(committed, own, table, columns, &[], blob_reader)
}

/// Like [`merge_batch`], also appending typed JSON path projections (`json_projs`) after `columns`.
pub(crate) fn merge_batch_with_json(
    committed: Batch,
    own: &[(RowId, &Row)],
    table: &rizzdb_core::TableDef,
    columns: &[ColumnId],
    json_projs: &[rizzdb_core::JsonPathProj],
    blob_reader: &dyn rizzdb_core::BlobReader,
) -> Result<Batch> {
    if own.is_empty() {
        return Ok(committed);
    }
    let n = committed.len() + own.len();
    // Dictionary columns stay dictionary columns, so committed codes are copied.
    let mut out: Vec<rizzdb_core::Column> = columns
        .iter()
        .zip(&committed.columns)
        .map(|(c, src)| match src.data() {
            rizzdb_core::ColumnVec::Dict(d) => rizzdb_core::Column::typed(
                rizzdb_core::DataType::Text,
                rizzdb_core::ColumnVec::Dict(rizzdb_core::Dict::new(d.dict.clone())),
                Vec::with_capacity(n),
            ),
            _ => rizzdb_core::Column::with_capacity(table.columns[c.index()].data_type, n),
        })
        .chain(
            json_projs
                .iter()
                .map(|jp| rizzdb_core::Column::with_capacity(jp.target_type, n)),
        )
        .collect();
    let mut row_ids = Vec::with_capacity(n);
    let mut own = own.iter().peekable();
    let push_own = |out: &mut Vec<rizzdb_core::Column>, row: &Row| -> Result<()> {
        for (col, c) in out[..columns.len()].iter_mut().zip(columns) {
            let v = crate::blobs::resolve_slot_cow(row, table, *c, blob_reader)?;
            col.push(&v);
        }
        for (col, jp) in out[columns.len()..].iter_mut().zip(json_projs) {
            let v = crate::blobs::resolve_slot_cow(row, table, jp.column, blob_reader)?;
            let extracted = jp.eval(&v)?;
            col.push(&extracted);
        }
        Ok(())
    };
    for (i, id) in committed.row_ids.iter().enumerate() {
        while let Some((o, row)) = own.next_if(|(o, _)| o < id) {
            push_own(&mut out, row)?;
            row_ids.push(*o);
        }
        for (col, src) in out.iter_mut().zip(&committed.columns) {
            col.push_from(src, i);
        }
        row_ids.push(*id);
    }
    for (o, row) in own {
        push_own(&mut out, row)?;
        row_ids.push(*o);
    }
    Ok(Batch {
        row_ids,
        columns: out,
    })
}

/// Why an index of these reads has a first bitmap position: every read resolves it through
/// `Txn::index_query`, which refuses an ordered index.
const BITMAP: &str = "a bitmap index: index_query refuses an ordered index";

/// Index read paths of [`Txn`] (one root per query).
impl Txn<'_> {
    /// Resolves and validates an index query: index in the snapshot's catalog, then the value
    /// type (`Null` is a mismatch). The scan references perform the same checks.
    fn index_query(&self, i: IndexId, value: Option<&Value>) -> Result<IndexDef> {
        let store = self.catalog_view();
        let ver = self.effective_catalog_version();
        let def = store.catalog.index_def(ver, i)?.clone();
        // The bitmap reads refuse an ordered index (its reads are `index_range`).
        if def.is_ordered() || def.is_fulltext() || def.is_json_bitmap() {
            return Err(Error::Unsupported {
                message: format!("index {:?} is not a scalar bitmap index", def.name),
            });
        }
        if let Some(value) = value {
            let table = store.catalog.table_def(ver, def.table)?;
            // A banded position is read by band number (`Int64`, 0..=len).
            let admitted = match &def.bitmap_positions().first().expect(BITMAP).bands {
                Some(b) => matches!(value, Value::Int64(n)
                    if usize::try_from(*n).is_ok_and(|n| n <= b.len())),
                None => table.columns[def.bitmap_column().expect(BITMAP).column.index()]
                    .data_type
                    .admits(value),
            };
            if !admitted {
                return Err(Error::TypeMismatch {
                    column: def.bitmap_column().expect(BITMAP).column,
                });
            }
        }
        Ok(def)
    }

    /// Captures the latest published [`BitmapSnapshot`] covering `read_ts` (`ADR-0083`, `ADR-0008`).
    pub(crate) fn bitmap_capture(
        &self,
        def: &IndexDef,
        wait: bool,
    ) -> Result<std::sync::Arc<rizzdb_index::segment::eval::BitmapSnapshot>> {
        let ts = self.snapshot.read_ts;
        if self.is_staged_index(def.id) {
            return Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage: None,
            });
        }
        if self
            .catalog_view()
            .catalog
            .index_dropped(self.effective_catalog_version(), def.id)
        {
            return Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage: None,
            });
        }
        let live = self
            .engine
            .bitmap_segments
            .get(def.id)
            .ok_or(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage: None,
            })?;
        let closed = || self.engine.close.is_closed();
        let snap = if wait {
            live.wait_ready(&closed)
        } else {
            live.load_snapshot()
        };
        if wait && snap.is_none() && closed() {
            return Err(Error::Closed);
        }
        let snap = snap.ok_or(Error::NotCovered {
            table: def.table,
            requested: ts,
            coverage: None,
        })?;
        if snap.lower <= ts {
            Ok(snap)
        } else {
            Err(Error::NotCovered {
                table: def.table,
                requested: ts,
                coverage: Some(rizzdb_core::SnapshotInterval {
                    lower: snap.lower,
                    upper: self.engine.visible_ts(),
                }),
            })
        }
    }

    /// Committed rows holding `value` at `read_ts`, ascending, without the rows this
    /// transaction wrote: candidates outside the dirty set are exact; dirty ones are rechecked
    /// against the authority.
    fn committed_matches(
        &self,
        def: &IndexDef,
        captured: &rizzdb_index::segment::eval::BitmapSnapshot,
        value: &Value,
        authority: &dyn TableReader,
    ) -> Result<Vec<RowId>> {
        let (bits, dirty_set) = captured.lookup_pos0(value, self.snapshot.read_ts)?;
        if bits.is_empty() {
            self.count_index_scan(0, 0, 0);
            return Ok(Vec::new());
        }
        let mut candidates = Vec::with_capacity(usize::try_from(bits.len()).unwrap_or(0).min(4096));
        let mut dirty = Vec::new();
        for seq in bits.iter() {
            let id = RowId::new(seq);
            if self.state.overlay.contains(def.table, id)? {
                continue;
            }
            let is_dirty = dirty_set.contains(seq);
            if is_dirty {
                dirty.push(id);
            }
            candidates.push((id, is_dirty));
        }
        let matching = self.dirty_matches(authority, def, &dirty, value)?;
        let rechecked = dirty.len();
        let false_positives = rechecked - matching.len();
        let ids: Vec<RowId> = candidates
            .into_iter()
            .filter(|(id, is_dirty)| !is_dirty || matching.binary_search(id).is_ok())
            .map(|(id, _)| id)
            .collect();
        self.count_index_scan(
            usize::try_from(bits.len()).unwrap_or(usize::MAX),
            rechecked,
            false_positives,
        );
        Ok(ids)
    }

    /// Of the dirty candidates `ids` (ascending), those whose committed row holds `value` in
    /// the indexed column at `read_ts`: one `multi_get` of that column, conformed to
    /// the snapshot's definition (`Row::slot`).
    fn dirty_matches(
        &self,
        authority: &dyn TableReader,
        def: &IndexDef,
        ids: &[RowId],
        value: &Value,
    ) -> Result<Vec<RowId>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let table = self.table_def_unguarded(def.table)?;
        let fetched = authority.multi_get(
            self.snapshot.read_ts,
            ids,
            Projection::Columns {
                def: &table,
                columns: &[def.bitmap_column().expect(BITMAP).column],
            },
            crate::table::ReadCache::Fill,
        )?;
        let batch = fetched.into_batch().expect("a projected read");
        // Compared by code (band) at the position.
        let position = def.bitmap_positions().first().expect(BITMAP);
        Ok(batch
            .row_ids
            .iter()
            .enumerate()
            .filter(|(j, _)| position.code_of(&batch.columns[0].get(*j)) == *value)
            .map(|(_, id)| *id)
            .collect())
    }

    pub(crate) fn count_index_scan(
        &self,
        candidates: usize,
        rechecked: usize,
        false_positives: usize,
    ) {
        let stats = &self.engine.reps.index_stats;
        stats.index_scans.fetch_add(1, Ordering::Relaxed);
        stats.candidates.fetch_add(candidates, Ordering::Relaxed);
        stats.rechecked.fetch_add(rechecked, Ordering::Relaxed);
        stats
            .false_positives
            .fetch_add(false_positives, Ordering::Relaxed);
    }

    /// The transaction's own inserted and updated rows of `def`'s table (in-memory and spilled,
    /// `ADR-0102`) whose code at its position is `value` (or the band of a banded position), in
    /// `RowId` order.
    fn own_matches(
        &self,
        def: &IndexDef,
        value: &Value,
    ) -> Result<Vec<(RowId, std::borrow::Cow<'_, Row>)>> {
        let table = def.table;
        let table_def = self.table_def(table)?;
        let position = def.bitmap_positions().first().expect(BITMAP);
        let mut iter = self.state.overlay.table_iter(table)?;
        let mut out = Vec::new();
        while let Some((id, op)) = iter.next_entry()? {
            let row = match op {
                std::borrow::Cow::Borrowed(
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                ) => std::borrow::Cow::Borrowed(row),
                std::borrow::Cow::Owned(
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                ) => std::borrow::Cow::Owned(row),
                _ => continue,
            };
            let slot_val = self.resolve_slot(row.as_ref(), &table_def, position.column)?;
            if position.code_of(slot_val.as_ref()) == *value {
                out.push((id, row));
            }
        }
        Ok(out)
    }

    /// Rows whose current value in the indexed column equals `value`, in `RowId` order, through
    /// the bitmap index (ADR-0008); `NotCovered` if the index cannot answer this snapshot.
    /// `wait`: a forced query waits for a re-attach after a failure (`reattach_wait`); the
    /// automatic planner does not.
    pub(crate) fn index_lookup_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        wait: bool,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.bitmap_capture(&def, wait)?;
        let ts = self.snapshot.read_ts;
        let authority = self.reader_of(def.table);
        let conform = self.conformer(def.table)?;
        let ids = self.committed_matches(&def, &captured, value, &*authority)?;
        // One `multi_get` of the exact ids; each must be visible.
        let fetched = authority
            .multi_get(ts, &ids, Projection::Rows, crate::table::ReadCache::Fill)?
            .into_rows();
        if let Some(missing) = first_missing(&ids, fetched.iter().map(|(id, _, _)| *id)) {
            return Err(self.missing_index_row(missing).expect_err("never a row"));
        }
        let mut committed: Vec<(RowId, Row)> = Vec::with_capacity(fetched.len());
        for (id, _, row) in fetched {
            committed.push((id, self.resolve_row(conform.row(row))?));
        }
        let mut own_resolved = Vec::new();
        for (id, r) in self.own_matches(&def, value)? {
            own_resolved.push((id, self.resolve_row(r.into_owned())?));
        }
        Ok(merge_by_id(committed, own_resolved.into_iter()))
    }

    /// The rows of [`Txn::index_lookup`] as a batch of `columns` (table columns, in this
    /// order): values come from the table's store (no projection fetch source); no row is
    /// cloned.
    pub(crate) fn index_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
        columns: &[ColumnId],
        wait: bool,
    ) -> Result<Batch> {
        let def = self.index_query(i, Some(value))?;
        let captured = self.bitmap_capture(&def, wait)?;
        let table = self.table_def(def.table)?;
        let authority = self.reader_of(def.table);
        let ids = self.committed_matches(&def, &captured, value, &*authority)?;
        // No columns: the exact ids are the answer.
        let committed = self.fetch_from_store(&*authority, &table, &ids, columns)?;
        debug_assert_eq!(committed.row_ids, ids);
        let own_buf = self.own_matches(&def, value)?;
        let own: Vec<(RowId, &Row)> = own_buf.iter().map(|(id, r)| (*id, r.as_ref())).collect();
        merge_batch(
            committed,
            &own,
            &table,
            columns,
            self.engine.blob_reader.as_ref(),
        )
    }

    /// Values of `ids` (visible at `read_ts`) from the authority, typed.
    pub(crate) fn fetch_from_store(
        &self,
        authority: &dyn TableReader,
        table: &rizzdb_core::TableDef,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.fetch_from_store_with_json(authority, table, ids, columns, &[])
    }

    /// Like [`Self::fetch_from_store`], also fetching shredded JSON path projections (`json_projs`)
    /// directly via [`TableReader::multi_get_columns_with_json`].
    pub(crate) fn fetch_from_store_with_json(
        &self,
        authority: &dyn TableReader,
        table: &rizzdb_core::TableDef,
        ids: &[RowId],
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        if columns.is_empty() && json_projs.is_empty() {
            return Ok(Batch {
                row_ids: ids.to_vec(),
                columns: Vec::new(),
            });
        }
        self.engine
            .reps
            .index_stats
            .store_fetches
            .fetch_add(1, Ordering::Relaxed);
        // Projected `multi_get`s of at most a work batch each (the storage may decode only
        // `columns` and shredded `json_projs`), polling cancellation and charging the query's
        // memory pool between them.
        let mut budget = rizzdb_core::ReadBudget::new(self.statement());
        let mut out: Option<Batch> = None;
        for part in ids.chunks(self.engine.work_batch().max(1)) {
            budget.grow(0)?;
            let batch = authority.multi_get_columns_with_json(
                self.snapshot.read_ts,
                part,
                table,
                columns,
                json_projs,
                crate::table::ReadCache::Fill,
            )?;
            if let Some(missing) = first_missing(part, batch.row_ids.iter().copied()) {
                return Err(self.missing_index_row(missing).expect_err("never a row"));
            }
            match &mut out {
                None => out = Some(batch),
                Some(dst) => {
                    budget.grow(rizzdb_core::query_memory::batch_bytes(&batch))?;
                    let n = batch.row_ids.len();
                    dst.row_ids.extend_from_slice(&batch.row_ids);
                    for (col, src) in dst.columns.iter_mut().zip(&batch.columns) {
                        col.append(src, 0..n);
                    }
                }
            }
        }
        Ok(out.unwrap_or_else(|| Batch {
            row_ids: Vec::new(),
            columns: columns
                .iter()
                .map(|c| rizzdb_core::Column::empty(table.columns[c.index()].data_type))
                .chain(
                    json_projs
                        .iter()
                        .map(|jp| rizzdb_core::Column::empty(jp.target_type)),
                )
                .collect(),
        }))
    }

    /// Fetches the visible rows among `ids` at the transaction's snapshot with its write set
    /// overlaid, projected to `columns`, in ascending `RowId` order. Missing/deleted rows are
    /// skipped.
    ///
    /// Runs under the read guard: `SnapshotTooOld` if the snapshot is (or becomes) excluded.
    ///
    /// # Errors
    ///
    /// `UnknownTable` or storage read errors.
    pub fn fetch_rows_columns(
        &self,
        table: rizzdb_core::TableId,
        ids: &[RowId],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.fetch_rows_columns_with_json(table, ids, columns, &[])
    }

    /// Like [`Txn::fetch_rows_columns`], also pushing typed JSON path projections (`json_projs`)
    /// down to shredded column storage on committed rows and evaluating them on own writes.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, JSON extraction, or storage read errors.
    pub fn fetch_rows_columns_with_json(
        &self,
        table: rizzdb_core::TableId,
        ids: &[RowId],
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Batch> {
        self.guarded(Some(table), || {
            let def = self.table_def_unguarded(table)?;
            let empty_cols = || {
                columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .chain(
                        json_projs
                            .iter()
                            .map(|jp| rizzdb_core::Column::empty(jp.target_type)),
                    )
                    .collect()
            };
            if ids.is_empty() {
                return Ok(Batch {
                    row_ids: Vec::new(),
                    columns: empty_cols(),
                });
            }
            let mut sorted: Vec<RowId> = ids.to_vec();
            sorted.sort_unstable();
            sorted.dedup();
            let mut committed_ids = Vec::with_capacity(sorted.len());
            let mut own_buf: Vec<(RowId, std::borrow::Cow<'_, Row>)> = Vec::new();
            for id in sorted {
                match self.state.overlay.get(table, id)? {
                    Some(std::borrow::Cow::Borrowed(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    )) => own_buf.push((id, std::borrow::Cow::Borrowed(row))),
                    Some(std::borrow::Cow::Owned(
                        WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..),
                    )) => own_buf.push((id, std::borrow::Cow::Owned(row))),
                    Some(_) => {}
                    None => committed_ids.push(id),
                }
            }
            let committed = if committed_ids.is_empty() {
                Batch {
                    row_ids: Vec::new(),
                    columns: empty_cols(),
                }
            } else {
                self.reader_of(table).multi_get_columns_with_json(
                    self.snapshot.read_ts,
                    &committed_ids,
                    &def,
                    columns,
                    json_projs,
                    crate::table::ReadCache::Fill,
                )?
            };
            let own: Vec<(RowId, &Row)> = own_buf.iter().map(|(id, r)| (*id, r.as_ref())).collect();
            merge_batch_with_json(
                committed,
                &own,
                &def,
                columns,
                json_projs,
                self.engine.blob_reader.as_ref(),
            )
        })
    }

    /// Number of visible rows per value of the indexed column (no zeros), in value order,
    /// through the segmented bitmap index (`ADR-0083`).
    pub(crate) fn facet_counts_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let req = rizzdb_index::facets::FacetRequest {
            table: def.table,
            rows: None,
            rows_not: None,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![rizzdb_index::facets::IndexColumn::new(i, 0)],
        };
        let mut counts = self.facet_counts_filtered_unguarded(&req, true)?;
        Ok(counts.columns.pop().unwrap_or_default())
    }

    /// The index lookup computed from the row store: the reference and fallback path.
    pub(crate) fn lookup_by_scan_unguarded(
        &self,
        i: IndexId,
        value: &Value,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.index_query(i, Some(value))?;
        let table_def = self.table_def_unguarded(def.table)?;
        let position = def.bitmap_positions().first().expect(BITMAP).clone();
        let reader = self.engine.blob_reader.as_ref();
        // Filter by code (band) at the position, resolving out-of-row blobs when needed.
        let mut committed = Vec::new();
        for (rid, row) in self.scan_committed(&*self.reader_of(def.table), def.table)? {
            let slot_val =
                crate::blobs::resolve_slot_cow(&row, &table_def, position.column, reader)?;
            if position.code_of(slot_val.as_ref()) == *value {
                committed.push((rid, self.resolve_row(row)?));
            }
        }
        let mut resolved_writes: BTreeMap<(rizzdb_core::TableId, RowId), WriteOp> = BTreeMap::new();
        let mut iter = self.state.overlay.table_iter(def.table)?;
        while let Some((rid, op)) = iter.next_entry()? {
            let next_op = match op.as_ref() {
                WriteOp::Insert(r) => WriteOp::Insert(self.resolve_row(r.clone())?),
                WriteOp::Update(r, l) => WriteOp::Update(self.resolve_row(r.clone())?, *l),
                WriteOp::Patch(r, c, l, b) => {
                    WriteOp::Patch(self.resolve_row(r.clone())?, c.clone(), *l, *b)
                }
                other => other.clone(),
            };
            resolved_writes.insert((def.table, rid), next_op);
        }
        let column = position.column.index();
        Ok(overlay(committed, &resolved_writes, def.table, |row| {
            // slot: own rows have the snapshot's slot count and resolved blobs
            position.code_of(&row.values()[column]) == *value
        }))
    }

    /// The facet counts computed from the row store: the reference and fallback path.
    pub(crate) fn facets_by_scan_unguarded(&self, i: IndexId) -> Result<Vec<(Value, usize)>> {
        let def = self.index_query(i, None)?;
        let position = def.bitmap_positions().first().expect(BITMAP).clone();
        let reader = self.engine.blob_reader.as_ref();
        let cols = [position.column];
        let mut committed = Vec::new();
        for (rid, row) in self.scan_committed(&*self.reader_of(def.table), def.table)? {
            let resolved = crate::blobs::resolve_row_slots(&row, &cols, reader)?.into_owned();
            committed.push((rid, resolved));
        }
        let mut resolved_writes: BTreeMap<(rizzdb_core::TableId, RowId), WriteOp> = BTreeMap::new();
        let mut iter = self.state.overlay.table_iter(def.table)?;
        while let Some((rid, op)) = iter.next_entry()? {
            let next_op = match op.as_ref() {
                WriteOp::Insert(r) => {
                    WriteOp::Insert(crate::blobs::resolve_row_slots(r, &cols, reader)?.into_owned())
                }
                WriteOp::Update(r, l) => WriteOp::Update(
                    crate::blobs::resolve_row_slots(r, &cols, reader)?.into_owned(),
                    *l,
                ),
                WriteOp::Patch(r, c, l, b) => WriteOp::Patch(
                    crate::blobs::resolve_row_slots(r, &cols, reader)?.into_owned(),
                    c.clone(),
                    *l,
                    *b,
                ),
                other => other.clone(),
            };
            resolved_writes.insert((def.table, rid), next_op);
        }
        let rows = overlay(committed, &resolved_writes, def.table, |_| true);
        Ok(facets(&rows, &position))
    }
}
