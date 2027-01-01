//! Full-table and projected chunked scans with write-set overlay.

use rizzdb_core::{Batch, ColumnId, Error, Key, Result, Row, RowId, TableId, Value, ValueRange};

use super::super::{Conformer, Txn, WriteOp};

impl<'e> Txn<'e> {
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
    /// resolution (`docs/internals/storage-and-wal.md`).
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
        let stmt = self.statement();
        let mut cursor = authority.reader.scan(
            self.snapshot.read_ts,
            crate::table::ScanRequest::rows(crate::table::RowIdRange::all()).with_resources(stmt),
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
        let stmt = self.statement();
        let mut cursor = authority.reader.scan(
            self.snapshot.read_ts,
            crate::table::ScanRequest::columns(crate::table::RowIdRange::all(), &def, columns, &[])
                .with_resources(stmt),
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
    /// `read_ts`: projects only `ix.referenced_columns()` in bounded chunks with cancellation and
    /// early exit, avoiding full-table materialization and out-of-row blob reads on unrelated
    /// columns.
    pub(super) fn find_unique_index_holder_by_scan(
        &self,
        t: TableId,
        def: &rizzdb_core::TableDef,
        ix: &rizzdb_index::ordered::OrderedIx,
        prefix: &Key,
    ) -> Result<Option<RowId>> {
        let mut found: Option<RowId> = None;
        let ref_cols = ix.referenced_columns();
        let mut row_buf = vec![Value::Null; def.columns.len()];
        self.scan_projected_chunks_unguarded(t, ref_cols, |batch| {
            for (r, &rid) in batch.row_ids.iter().enumerate() {
                if (r & 0x3f) == 0 {
                    self.check_cancel()?;
                }
                if self.has_write(t, rid)? {
                    continue;
                }
                for (pos, &col_id) in ref_cols.iter().enumerate() {
                    row_buf[col_id.index()] = batch.columns[pos].get(r);
                }
                let Some(tuple) = ix.eval_slice(&row_buf)? else {
                    continue;
                };
                if tuple.iter().any(|v| matches!(v, Value::Null)) {
                    continue;
                }
                let cand = Key::encode_index_prefix(ix.cols(), &tuple)?;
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
            let resolved = self.resolve_row_slots(row, ref_cols)?;
            if let Some((cand_prefix, cand_null)) = ix.eval_prefix(def, resolved.as_ref())?
                && !cand_null
                && cand_prefix == *prefix
            {
                return Ok(Some(rid));
            }
        }
        Ok(None)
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
    /// subcolumn projections directly into storage scans (docs/internals/indexes-and-segments.md).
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
}
