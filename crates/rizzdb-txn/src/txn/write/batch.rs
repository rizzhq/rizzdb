//! Chunked batch and predicate DML write paths (`update_batch_with`, `delete_batch`, `*_rows_where`).

use std::collections::BTreeSet;

use rizzdb_core::{ColumnId, Error, IndexId, Result, Row, RowId, TableId, Timestamp, Value};
use rizzdb_index::ordered::{IndexWrite, OrderedIx};

use super::super::{Conformer, Txn, WriteOp, encoded_len, sorted_ids, unsupported};
use super::{
    BatchUpdatePlan, estimate_write_op_bytes, secondary_key_columns, update_row_lock_mode,
};

impl<'e> Txn<'e> {
    /// Resolves schema, validates `changed` columns, and precomputes per-index touch metadata
    /// shared by [`Txn::update_batch_with`] and [`Txn::update_rows_where`].
    fn prepare_batch_update<'a>(
        &self,
        t: TableId,
        changed: &'a [ColumnId],
        op: &str,
    ) -> Result<BatchUpdatePlan<'a>> {
        let (def, authority) = self.resolve(t, |def| {
            if changed.is_empty() {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: format!("{op} without changes"),
                });
            }
            let mut seen = BTreeSet::new();
            for &c in changed {
                if c.index() >= def.columns.len() || def.is_dropped(c) || !seen.insert(c) {
                    return Err(Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                        message: format!("{op} of an unknown, dropped or repeated slot {c}"),
                    });
                }
            }
            Ok(def.clone())
        })?;
        let mut changed_sorted = changed.to_vec();
        changed_sorted.sort_unstable();
        let ixs = self.ordered_of(t)?;
        let has_unique = ixs.iter().any(|ix| ix.unique);
        let touched_ixs: Vec<OrderedIx> = ixs
            .iter()
            .filter(|ix| {
                ix.referenced_columns()
                    .iter()
                    .any(|c| changed_sorted.contains(c))
            })
            .cloned()
            .collect();
        let touched_ids: Vec<IndexId> = touched_ixs.iter().map(|ix| ix.id).collect();
        let touched_has_unique = touched_ixs.iter().any(|ix| ix.unique);
        let touched_key_cols: Vec<ColumnId> = secondary_key_columns(&def, &ixs)
            .into_iter()
            .filter(|c| changed_sorted.binary_search(c).is_ok())
            .collect();
        Ok(BatchUpdatePlan {
            t,
            def,
            authority,
            changed,
            changed_sorted,
            ixs,
            touched_ixs,
            touched_ids,
            touched_has_unique,
            has_unique,
            touched_key_cols,
        })
    }

    /// Validates, index-checks, and buffers one row's partial-column update into `self.state.writes`
    /// and `self.state.indexes` (shared by [`Txn::update_batch_with`] and [`Txn::update_rows_where`]).
    #[allow(clippy::too_many_arguments)]
    fn apply_row_column_update<F>(
        &mut self,
        plan: &BatchUpdatePlan<'_>,
        id: RowId,
        current: &Row,
        prev_len: Option<u32>,
        base_ts: Option<Timestamp>,
        had_write: bool,
        new_vals: &mut [Value],
        compute: &mut F,
    ) -> Result<()>
    where
        F: FnMut(&Row, &mut [Value]) -> Result<()>,
    {
        for &c in plan.changed {
            if plan.def.is_key_column(c) {
                return Err(Error::PrimaryKeyChanged {
                    table: plan.t,
                    row: id,
                });
            }
        }
        let resolved_view = if current.has_blobs() {
            Some(self.resolve_row(current.clone())?)
        } else {
            None
        };
        compute(resolved_view.as_ref().unwrap_or(current), new_vals)?;
        for (&c, v) in plan.changed.iter().zip(new_vals.iter()) {
            match v {
                Value::Null if !plan.def.columns[c.index()].nullable => {
                    return Err(Error::NullViolation { column: c });
                }
                Value::Null => {}
                v if !plan.def.columns[c.index()].data_type.admits(v) => {
                    return Err(Error::TypeMismatch { column: c });
                }
                v => {
                    if let Some(&bound) = plan.def.constraints.type_bounds.get(&c) {
                        bound.check_stored(v)?;
                    }
                }
            }
        }
        let mut values = current.values().to_vec();
        for (&c, v) in plan.changed.iter().zip(new_vals.iter()) {
            values[c.index()] = v.clone();
        }
        let after = if current.has_blobs() {
            let kept: Vec<_> = current
                .blobs()
                .iter()
                .copied()
                .filter(|(slot, _, _)| {
                    !plan.changed.iter().any(|c| c.index() == usize::from(*slot))
                })
                .collect();
            Row::with_blobs(values, kept)
        } else {
            Row::new(values)
        };
        let threshold = self.engine.config.inline_value_threshold;
        let will_externalize =
            crate::blobs::StagedBlobs::row_will_externalize(&plan.def, &after, threshold);
        let is_partial = prev_len.is_some() && !will_externalize;
        let indexed = if is_partial {
            if plan.touched_ixs.is_empty() {
                IndexWrite::default()
            } else {
                let w = self.index_check_with(
                    plan.t,
                    Some(id),
                    Some(current),
                    true,
                    Some(&after),
                    &plan.authority,
                    &plan.touched_ixs,
                )?;
                if plan.touched_has_unique {
                    self.pin.check_live()?;
                }
                w
            }
        } else {
            let w = self.index_check_with(
                plan.t,
                Some(id),
                Some(current),
                prev_len.is_some(),
                Some(&after),
                &plan.authority,
                &plan.ixs,
            )?;
            if plan.has_unique {
                self.pin.check_live()?;
            }
            w
        };
        let blob_mark = self.staged_blob_mark();
        let (after, ext_slots) = self.externalize_row(&plan.def, after)?;
        let lock_mode = if prev_len.is_some() {
            update_row_lock_mode(&plan.touched_key_cols, current, &after)
        } else {
            rizzdb_core::LockMode::NoKeyUpdate
        };
        let key = if had_write {
            None
        } else {
            plan.def.key_of(&after)
        };
        let existing = self.get_write(plan.t, id)?;
        let op = match (existing, prev_len, base_ts) {
            (Some(WriteOp::Insert(_)) | None, None, _) => WriteOp::Insert(after),
            (Some(WriteOp::Update(..)), Some(len), _) => WriteOp::Update(after, len),
            (Some(WriteOp::Patch(_, earlier, ..)), Some(len), Some(base)) => {
                if !ext_slots.is_empty() {
                    WriteOp::Update(after, len)
                } else {
                    let mut merged = plan.changed_sorted.clone();
                    merged.extend(earlier);
                    merged.sort_unstable();
                    merged.dedup();
                    WriteOp::Patch(after, merged, len, base)
                }
            }
            (None, Some(len), Some(base)) => {
                if !ext_slots.is_empty() {
                    WriteOp::Update(after, len)
                } else {
                    WriteOp::Patch(after, plan.changed_sorted.clone(), len, base)
                }
            }
            (op, _, _) => unreachable!("engine bug: batch column update over {op:?}"),
        };
        if prev_len.is_some()
            && !self.engine.config.test_skip_dml_row_locks()
            && let Err(e) = self.lock_row(plan.t, id, lock_mode, rizzdb_core::LockWait::Wait)
        {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        if let Err(e) = self.maybe_spill_before(estimate_write_op_bytes(&op)) {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        if let Err(e) = self.insert_write(plan.t, id, op) {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        if let Some(key) = key {
            self.add_own_key(plan.t, key, id);
        }
        let record_undo = !self.state.savepoints.is_empty();
        if is_partial {
            if !plan.touched_ids.is_empty() {
                self.state.indexes.record_subset_with_undo(
                    plan.t,
                    id,
                    &plan.touched_ids,
                    indexed,
                    record_undo,
                );
            }
        } else {
            self.state
                .indexes
                .record_with_undo(plan.t, id, indexed, record_undo);
        }
        Ok(())
    }

    /// Buffers one row's deletion into `self.state.writes`, `self.state.own_keys`, and `self.state.indexes`
    /// (shared by [`Txn::delete_batch`] and [`Txn::delete_rows_where`]).
    fn apply_row_delete(
        &mut self,
        t: TableId,
        id: RowId,
        current: &Row,
        prev_len: Option<u32>,
        def: &rizzdb_core::TableDef,
        ixs: &[OrderedIx],
    ) -> Result<()> {
        let key = def.key_of(current);
        match prev_len {
            None => {
                self.maybe_spill_before(64)?;
                self.remove_write_and_own_key(t, id, key.as_ref())?;
                self.state
                    .indexes
                    .forget_with_undo(t, id, !self.state.savepoints.is_empty());
            }
            Some(len) => {
                if !self.engine.config.test_skip_dml_row_locks() {
                    self.lock_row(
                        t,
                        id,
                        rizzdb_core::LockMode::Update,
                        rizzdb_core::LockWait::Wait,
                    )?;
                }
                let missing_old_ixs: Vec<OrderedIx> = ixs
                    .iter()
                    .filter(|ix| !self.state.indexes.has_old_for(t, id, ix.id))
                    .cloned()
                    .collect();
                let indexed = if !missing_old_ixs.is_empty() {
                    let ix_cols: Vec<ColumnId> = missing_old_ixs
                        .iter()
                        .flat_map(|ix| ix.referenced_columns().iter().copied())
                        .collect();
                    // blob-budget: write-path index maintenance runs outside query ReadBudget
                    let cur_resolved = crate::blobs::resolve_row_slots(
                        current,
                        &ix_cols,
                        self.engine.blob_reader.as_ref(),
                    )?;
                    IndexWrite {
                        old: Some(rizzdb_index::ordered::old_entries(
                            &missing_old_ixs,
                            def,
                            &cur_resolved,
                            id,
                        )?),
                        ..IndexWrite::default()
                    }
                } else {
                    IndexWrite::default()
                };
                self.maybe_spill_before(64)?;
                self.insert_delete_and_remove_own_key(t, id, key.as_ref(), len)?;
                self.state.indexes.record_with_undo(
                    t,
                    id,
                    indexed,
                    !self.state.savepoints.is_empty(),
                );
            }
        }
        Ok(())
    }

    /// Updates each visible row in `ids` by replacing `changed` columns with the values written
    /// by `compute(current_row, out_values)`, reading committed rows in sorted `RowId` batches
    /// (`multi_get`) and logging `Patch` records (docs/internals/storage-and-wal.md) for committed rows.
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
        let plan = self.prepare_batch_update(t, changed, "update_batch_with")?;
        unsupported(&*plan.authority.sink, t, "update")?;
        if ids.is_empty() {
            return Ok(0);
        }
        let ids = sorted_ids(ids);
        let conform = Conformer::of(&plan.def);
        let mut new_vals = vec![Value::Null; changed.len()];
        let mut affected = 0usize;
        let mut committed_ids = Vec::with_capacity(BATCH);

        // Chunks of at most `BATCH` ids and about `CHUNK_BYTES` of rows, sized by the rows
        // read so far, so wide rows do not multiply the id bound into gigabytes (docs/internals/query-execution.md).
        let (mut pos, mut len) = (0, 16);
        while pos < ids.len() {
            let chunk = &ids[pos..(pos + len).min(ids.len())];
            pos += chunk.len();
            self.check_cancel()?;
            committed_ids.clear();
            for &id in chunk {
                if !self.has_write(t, id)? {
                    committed_ids.push(id);
                }
            }
            let fetched = if committed_ids.is_empty() {
                Vec::new()
            } else {
                let cache =
                    if self.state.overlay.is_spilled() || self.state.overlay.mem_len() >= 4096 {
                        crate::table::ReadCache::NoFill
                    } else {
                        crate::table::ReadCache::Fill
                    };
                let stmt = self.statement();
                let fetched = plan.authority.reader.multi_get(
                    self.snapshot.read_ts,
                    &committed_ids,
                    crate::table::Projection::Rows,
                    cache,
                    Some(&stmt),
                )?;
                let rows = fetched.into_rows();
                self.pin.check_live()?;
                rows
            };
            if !fetched.is_empty() {
                len = chunk_len_for(&fetched, BATCH);
            }
            let mut committed = fetched.into_iter().peekable();
            for &id in chunk {
                let (current, prev_len, base_ts, had_write) = match self.get_write(t, id)? {
                    Some(WriteOp::Insert(row)) => (row, None, None, true),
                    Some(WriteOp::Update(row, len)) => (row, Some(len), None, true),
                    Some(WriteOp::Patch(row, _, len, base)) => (row, Some(len), Some(base), true),
                    Some(WriteOp::Delete(..)) => continue,
                    Some(WriteOp::Cancelled) | None => {
                        let Some((_, ts, raw)) = committed.next_if(|(c, _, _)| *c == id) else {
                            continue;
                        };
                        let len = encoded_len(&raw);
                        (conform.row(raw), Some(len), Some(ts), false)
                    }
                };
                self.apply_row_column_update(
                    &plan,
                    id,
                    &current,
                    prev_len,
                    base_ts,
                    had_write,
                    &mut new_vals,
                    &mut compute,
                )?;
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
        let cache_preimages =
            !self.state.overlay.is_spilled() && self.engine.bitmap_segments.has_table_indexes(t);
        let conform = Conformer::of(&def);
        let mut affected = 0usize;
        let mut committed_ids = Vec::with_capacity(BATCH);

        // Chunks sized as in `update_batch_with` (docs/internals/query-execution.md).
        let (mut pos, mut len) = (0, 16);
        while pos < ids.len() {
            let chunk = &ids[pos..(pos + len).min(ids.len())];
            pos += chunk.len();
            self.check_cancel()?;
            committed_ids.clear();
            for &id in chunk {
                if !self.has_write(t, id)? {
                    committed_ids.push(id);
                }
            }
            let fetched = if committed_ids.is_empty() {
                Vec::new()
            } else {
                let cache =
                    if self.state.overlay.is_spilled() || self.state.overlay.mem_len() >= 4096 {
                        crate::table::ReadCache::NoFill
                    } else {
                        crate::table::ReadCache::Fill
                    };
                let stmt = self.statement();
                let fetched = authority.reader.multi_get(
                    self.snapshot.read_ts,
                    &committed_ids,
                    crate::table::Projection::Rows,
                    cache,
                    Some(&stmt),
                )?;
                let rows = fetched.into_rows();
                self.pin.check_live()?;
                rows
            };
            if !fetched.is_empty() {
                len = chunk_len_for(&fetched, BATCH);
            }
            let mut committed = fetched.into_iter().peekable();
            for &id in chunk {
                let (current, prev_len, from_committed) = match self.get_write(t, id)? {
                    Some(WriteOp::Insert(row)) => (row, None, false),
                    Some(WriteOp::Update(row, len)) | Some(WriteOp::Patch(row, _, len, _)) => {
                        (row, Some(len), false)
                    }
                    Some(WriteOp::Delete(..)) => continue,
                    Some(WriteOp::Cancelled) | None => {
                        let Some((_, _, raw)) = committed.next_if(|(c, _, _)| *c == id) else {
                            continue;
                        };
                        let len = encoded_len(&raw);
                        (conform.row(raw), Some(len), true)
                    }
                };
                self.apply_row_delete(t, id, &current, prev_len, &def, &ixs)?;
                if from_committed && cache_preimages && !self.state.overlay.is_spilled() {
                    self.record_delete_preimage(t, id, current);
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
        P: FnMut(&Row) -> Result<bool>,
        F: FnMut(&Row, &mut [Value]) -> Result<()>,
    {
        self.enter()?;
        let plan = self.prepare_batch_update(t, changed, "update_rows_where")?;
        let conform = Conformer::of(&plan.def);
        let has_prior_own = self.state.overlay.has_table(t);
        let own_ids = if has_prior_own {
            let mut buf = self.id_spill_buffer();
            let mut batch_ids: Vec<RowId> = Vec::with_capacity(256);
            let mut iter = self.state.overlay.table_iter(t)?;
            while let Some((id, _)) = iter.next_entry()? {
                batch_ids.push(id);
                if batch_ids.len() >= 256 {
                    self.check_cancel()?;
                    buf.push_slice(&batch_ids)?;
                    batch_ids.clear();
                }
            }
            if !batch_ids.is_empty() {
                self.check_cancel()?;
                buf.push_slice(&batch_ids)?;
            }
            Some(buf)
        } else {
            None
        };
        let mut new_vals = vec![Value::Null; changed.len()];
        let mut write_checked = false;
        let mut affected = 0usize;
        let work_batch = self.engine.work_batch();

        let stmt = self.statement();
        let mut scan = plan.authority.reader.scan(
            self.snapshot.read_ts,
            crate::table::ScanRequest::filtered_rows(&plan.def, pushdown).with_resources(stmt),
        )?;
        loop {
            self.check_cancel()?;
            let chunk = scan.next_chunk(work_batch)?;
            self.pin.check_live()?;
            for (id, ts, raw) in chunk.fetched.into_rows() {
                if has_prior_own && self.has_write(t, id)? {
                    continue;
                }
                let raw_len = encoded_len(&raw);
                let current = conform.row(raw);
                let pred_row = if current.has_blobs() {
                    Some(self.resolve_row(current.clone())?)
                } else {
                    None
                };
                if !predicate(pred_row.as_ref().unwrap_or(&current))? {
                    continue;
                }
                if !write_checked {
                    self.writable()?;
                    unsupported(&*plan.authority.sink, t, "update")?;
                    write_checked = true;
                }
                self.apply_row_column_update(
                    &plan,
                    id,
                    &current,
                    Some(raw_len),
                    Some(ts),
                    false,
                    &mut new_vals,
                    &mut compute,
                )?;
                affected += 1;
            }
            if !chunk.more {
                break;
            }
        }
        drop(scan);

        if let Some(own_ids) = own_ids {
            own_ids.for_each_chunk(work_batch, |chunk| {
                self.check_cancel()?;
                for &id in chunk {
                    let (current, prev_len, base_ts) = match self.get_write(t, id)? {
                        Some(WriteOp::Insert(row)) => (row, None, None),
                        Some(WriteOp::Update(row, len)) => (row, Some(len), None),
                        Some(WriteOp::Patch(row, _, len, base)) => (row, Some(len), Some(base)),
                        Some(WriteOp::Delete(..) | WriteOp::Cancelled) | None => continue,
                    };
                    let pred_row = if current.has_blobs() {
                        Some(self.resolve_row(current.clone())?)
                    } else {
                        None
                    };
                    if !predicate(pred_row.as_ref().unwrap_or(&current))? {
                        continue;
                    }
                    if !write_checked {
                        self.writable()?;
                        unsupported(&*plan.authority.sink, t, "update")?;
                        write_checked = true;
                    }
                    self.apply_row_column_update(
                        &plan,
                        id,
                        &current,
                        prev_len,
                        base_ts,
                        true,
                        &mut new_vals,
                        &mut compute,
                    )?;
                    affected += 1;
                }
                Ok(())
            })?;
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
        P: FnMut(&Row) -> Result<bool>,
    {
        self.enter()?;
        let (def, authority) = self.resolve(t, |def| Ok(def.clone()))?;
        let ixs = self.ordered_of(t)?;
        let conform = Conformer::of(&def);
        let has_prior_own = self.state.overlay.has_table(t);
        let own_ids = if has_prior_own {
            let mut buf = self.id_spill_buffer();
            let mut batch_ids: Vec<RowId> = Vec::with_capacity(256);
            let mut iter = self.state.overlay.table_iter(t)?;
            while let Some((id, _)) = iter.next_entry()? {
                batch_ids.push(id);
                if batch_ids.len() >= 256 {
                    self.check_cancel()?;
                    buf.push_slice(&batch_ids)?;
                    batch_ids.clear();
                }
            }
            if !batch_ids.is_empty() {
                self.check_cancel()?;
                buf.push_slice(&batch_ids)?;
            }
            Some(buf)
        } else {
            None
        };
        let mut write_checked = false;
        let mut affected = 0usize;
        let work_batch = self.engine.work_batch();

        let stmt = self.statement();
        let mut scan = authority.reader.scan(
            self.snapshot.read_ts,
            crate::table::ScanRequest::filtered_rows(&def, pushdown).with_resources(stmt),
        )?;
        loop {
            self.check_cancel()?;
            let chunk = scan.next_chunk(work_batch)?;
            self.pin.check_live()?;
            for (id, _, raw) in chunk.fetched.into_rows() {
                if has_prior_own && self.has_write(t, id)? {
                    continue;
                }
                let raw_len = encoded_len(&raw);
                let current = conform.row(raw);
                let pred_row = if current.has_blobs() {
                    Some(self.resolve_row(current.clone())?)
                } else {
                    None
                };
                if !predicate(pred_row.as_ref().unwrap_or(&current))? {
                    continue;
                }
                if !write_checked {
                    self.writable()?;
                    unsupported(&*authority.sink, t, "delete")?;
                    write_checked = true;
                }
                self.apply_row_delete(t, id, &current, Some(raw_len), &def, &ixs)?;
                if !self.state.overlay.is_spilled()
                    && self.engine.bitmap_segments.has_table_indexes(t)
                {
                    self.record_delete_preimage(t, id, current);
                }
                affected += 1;
            }
            if !chunk.more {
                break;
            }
        }
        drop(scan);

        if let Some(own_ids) = own_ids {
            own_ids.for_each_chunk(work_batch, |chunk| {
                self.check_cancel()?;
                for &id in chunk {
                    let (current, prev_len) = match self.get_write(t, id)? {
                        Some(WriteOp::Insert(row)) => (row, None),
                        Some(WriteOp::Update(row, len)) | Some(WriteOp::Patch(row, _, len, _)) => {
                            (row, Some(len))
                        }
                        Some(WriteOp::Delete(..) | WriteOp::Cancelled) | None => continue,
                    };
                    let pred_row = if current.has_blobs() {
                        Some(self.resolve_row(current.clone())?)
                    } else {
                        None
                    };
                    if !predicate(pred_row.as_ref().unwrap_or(&current))? {
                        continue;
                    }
                    if !write_checked {
                        self.writable()?;
                        unsupported(&*authority.sink, t, "delete")?;
                        write_checked = true;
                    }
                    self.apply_row_delete(t, id, &current, prev_len, &def, &ixs)?;
                    affected += 1;
                }
                Ok(())
            })?;
        }
        Ok(affected)
    }
}

/// The ids of the next chunk of a batched write: about [`crate::chunked::CHUNK_BYTES`] of rows
/// sized like `fetched` (non-empty), at most `max`, so wide rows do not multiply an id bound
/// into gigabytes (docs/internals/query-execution.md).
fn chunk_len_for(fetched: &[(RowId, Timestamp, Row)], max: usize) -> usize {
    let bytes: usize = fetched
        .iter()
        .map(|(_, _, r)| {
            let blob_bytes: usize = r
                .blobs()
                .iter()
                .map(|(_, _, b)| usize::try_from(b.len).unwrap_or(usize::MAX))
                .fold(0usize, usize::saturating_add);
            rizzdb_core::query_memory::row_entry_bytes(r).saturating_add(blob_bytes)
        })
        .fold(0usize, usize::saturating_add);
    let per_row = bytes.div_ceil(fetched.len()).max(1);
    (crate::chunked::CHUNK_BYTES / per_row).clamp(1, max)
}
