//! Point and single-statement DML write paths (`insert`, `update`, `delete`).

use std::collections::BTreeSet;

use rizzdb_core::{ColumnId, Error, IndexId, Key, Result, Row, RowId, TableId, Value};
use rizzdb_index::ordered::{IndexWrite, OrderedIx};

use super::super::{Txn, UndoEntry, WriteOp, unsupported};
use super::{
    DeleteCheck, UpdateColumnsCheck, estimate_write_op_bytes, secondary_key_columns,
    update_row_lock_mode,
};

impl<'e> Txn<'e> {
    /// Inserts a row, allocating a new `RowId` once every check passed.
    pub fn insert(&mut self, t: TableId, row: Row) -> Result<RowId> {
        self.writable()?;
        self.enter()?;
        let checked = self.insert_check(t, &row);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        let (indexed, key) = checked?;
        let blob_mark = self.staged_blob_mark();
        let (row, _) = self.externalize_row_for(t, row)?;
        let op = WriteOp::Insert(row);
        let op_bytes = estimate_write_op_bytes(&op);
        if let Err(e) = self.maybe_spill_before(op_bytes) {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        let (next_bytes, next_total) = match self.check_write_budget(op_bytes, 0) {
            Ok(b) => b,
            Err(e) => {
                self.rollback_staged_blobs(blob_mark);
                return Err(e);
            }
        };
        let id = RowId::new(self.catalog_view().table(t).sink.allocate_sequence());
        self.record_fresh_insert_write(t, id, op, next_bytes, next_total);
        if let Some(key) = key {
            self.add_own_key(t, key, id);
        }
        self.state
            .indexes
            .record_with_undo(t, id, indexed, !self.state.savepoints.is_empty());
        Ok(id)
    }

    /// Inserts multiple rows into `t` inside this transaction, resolving the table definition,
    /// authority handle, and ordered-index list once per batch while performing the exact same
    /// schema, primary-key uniqueness, unique-index, and snapshot-liveness checks as
    /// [`Txn::insert`]. Returns the number of inserted rows.
    pub fn insert_batch(
        &mut self,
        t: TableId,
        rows: impl IntoIterator<Item = Row>,
    ) -> Result<usize> {
        self.writable()?;
        self.enter()?;
        let (def, authority, ixs) = {
            let store = self.catalog_view();
            let def = store
                .catalog
                .table_def(self.effective_catalog_version(), t)?
                .clone();
            let authority = store.table(t).clone();
            let ixs = self.ordered_of(t)?;
            (def, authority, ixs)
        };
        let has_unique = ixs.iter().any(|ix| ix.unique);
        let skip_uniqueness = self.engine.config.test_break_uniqueness();
        let read_ts = self.snapshot.read_ts;
        let mut count = 0usize;
        for row in rows {
            def.check_row(&row)?;
            for ix in &ixs {
                ix.check_row_key_len(&def, &row)?;
            }
            let key = def.key_of(&row);
            if let (Some(pk_id), Some(key)) = (def.primary_key_index, &key) {
                let committed_owner = authority
                    .reader
                    .index_probe(read_ts, pk_id, key)?
                    .filter(|_| !skip_uniqueness);
                if let Some(owner) = committed_owner
                    && !self.has_write(t, owner)?
                {
                    self.pin.check_live()?;
                    return Err(Error::DuplicateKey { table: t });
                }
            }
            if has_unique {
                if let Some(key) = &key
                    && self.get_own_key(t, key)?.is_some()
                {
                    self.pin.check_live()?;
                    return Err(Error::DuplicateKey { table: t });
                }
                let indexed =
                    self.index_check_with(t, None, None, false, Some(&row), &authority, &ixs)?;
                self.pin.check_live()?;
                let blob_mark = self.staged_blob_mark();
                let (row, _) = self.externalize_row(&def, row)?;
                let op = WriteOp::Insert(row);
                let op_bytes = estimate_write_op_bytes(&op);
                if let Err(e) = self.maybe_spill_before(op_bytes) {
                    self.rollback_staged_blobs(blob_mark);
                    return Err(e);
                }
                let (next_bytes, next_total) = match self.check_write_budget(op_bytes, 0) {
                    Ok(b) => b,
                    Err(e) => {
                        self.rollback_staged_blobs(blob_mark);
                        return Err(e);
                    }
                };
                let id = RowId::new(authority.sink.allocate_sequence());
                self.record_fresh_insert_write(t, id, op, next_bytes, next_total);
                if let Some(key) = key {
                    self.add_own_key(t, key, id);
                }
                self.state.indexes.record_with_undo(
                    t,
                    id,
                    indexed,
                    !self.state.savepoints.is_empty(),
                );
            } else {
                if let Some(key) = &key
                    && self.get_own_key(t, key)?.is_some()
                {
                    self.pin.check_live()?;
                    return Err(Error::DuplicateKey { table: t });
                }
                let blob_mark = self.staged_blob_mark();
                let (row, _) = self.externalize_row(&def, row)?;
                let op = WriteOp::Insert(row);
                let op_bytes = estimate_write_op_bytes(&op);
                if let Err(e) = self.maybe_spill_before(op_bytes) {
                    self.rollback_staged_blobs(blob_mark);
                    return Err(e);
                }
                let (next_bytes, next_total) = match self.check_write_budget(op_bytes, 0) {
                    Ok(b) => b,
                    Err(e) => {
                        self.rollback_staged_blobs(blob_mark);
                        return Err(e);
                    }
                };
                if let Some(key) = key {
                    self.pin.check_live()?;
                    let id = RowId::new(authority.sink.allocate_sequence());
                    let own_table = self.state.own_keys.entry(t).or_default();
                    if !self.state.savepoints.is_empty() {
                        let prev = own_table.get(&key).copied();
                        self.state.undo.push(UndoEntry::OwnKey {
                            table: t,
                            key: key.clone(),
                            prev,
                        });
                    }
                    own_table.insert(key, (1, id));
                    self.record_fresh_insert_write(t, id, op, next_bytes, next_total);
                } else {
                    self.pin.check_live()?;
                    let id = RowId::new(authority.sink.allocate_sequence());
                    self.record_fresh_insert_write(t, id, op, next_bytes, next_total);
                }
            }
            count += 1;
        }
        Ok(count)
    }

    /// The checks of [`Txn::insert`]: catalog, row, then uniqueness at the snapshot through
    /// `key_owner` (ADR-0017) and the own writes; returns the row's key too (`None` for a
    /// keyless table).
    fn insert_check(&self, t: TableId, row: &Row) -> Result<(IndexWrite, Option<Key>)> {
        // Borrow `&TableDef` and `&Table` directly from `self.catalog_view()` (zero
        // `Arc<Table>` clone per inserted row).
        let store = self.catalog_view();
        let def = store
            .catalog
            .table_def(self.effective_catalog_version(), t)?;
        def.check_row(row)?;
        let key = def.key_of(row);
        let authority = store.table(t);
        if let (Some(pk_id), Some(key)) = (def.primary_key_index, &key) {
            let committed_owner = authority
                .reader
                .index_probe(self.snapshot.read_ts, pk_id, key)?
                .filter(|_| !self.engine.config.test_break_uniqueness());
            let committed = match committed_owner {
                Some(id) if !self.has_write(t, id)? => Some(id),
                _ => None,
            };
            // An own row with the key (key bytes compare as the key slots' values do: a key
            // encoding is canonical, one NaN and no -0.0).
            let own = self.get_own_key(t, key)?.is_some();
            if committed.is_some() || own {
                return Err(Error::DuplicateKey { table: t });
            }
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
        let (prev_len, indexed, key, lock_mode) = checked?;
        if prev_len.is_some() && !self.engine.config.test_skip_dml_row_locks() {
            self.lock_row(t, id, lock_mode, rizzdb_core::LockWait::Wait)?;
        }
        let blob_mark = self.staged_blob_mark();
        let (row, _) = self.externalize_row_for(t, row)?;
        let op = match prev_len {
            None => WriteOp::Insert(row),
            Some(len) => WriteOp::Update(row, len),
        };
        if let Err(e) = self.maybe_spill_before(estimate_write_op_bytes(&op)) {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        // A visible row's write is no `Delete`: a row without one enters the key count.
        let had_existing = match self.insert_write(t, id, op) {
            Ok(b) => b,
            Err(e) => {
                self.rollback_staged_blobs(blob_mark);
                return Err(e);
            }
        };
        if !had_existing && let Some(key) = key {
            self.add_own_key(t, key, id);
        }
        self.state
            .indexes
            .record_with_undo(t, id, indexed, !self.state.savepoints.is_empty());
        Ok(())
    }

    /// Replaces the slots in `changes` of a visible row (docs/internals/storage-and-wal.md) and keeps the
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
        let ((after, prev_len, base_ts), indexed, partial_touched, key, lock_mode) = checked?;
        if prev_len.is_some() && !self.engine.config.test_skip_dml_row_locks() {
            self.lock_row(t, id, lock_mode, rizzdb_core::LockWait::Wait)?;
        }
        let blob_mark = self.staged_blob_mark();
        let (after, ext_slots) = self.externalize_row_for(t, after)?;
        let mut changed: Vec<ColumnId> = changes.iter().map(|(c, _)| *c).collect();
        changed.sort_unstable();
        let existing = self.get_write(t, id)?;
        let op = match (existing, prev_len, base_ts) {
            (Some(WriteOp::Insert(_)) | None, None, _) => WriteOp::Insert(after),
            (Some(WriteOp::Update(..)), Some(len), _) => WriteOp::Update(after, len),
            (Some(WriteOp::Patch(_, earlier, ..)), Some(len), Some(base)) => {
                if !ext_slots.is_empty() {
                    WriteOp::Update(after, len)
                } else {
                    changed.extend(earlier);
                    changed.sort_unstable();
                    changed.dedup();
                    WriteOp::Patch(after, changed, len, base)
                }
            }
            (None, Some(len), Some(base)) => {
                if !ext_slots.is_empty() {
                    WriteOp::Update(after, len)
                } else {
                    WriteOp::Patch(after, changed, len, base)
                }
            }
            (op, _, _) => unreachable!("engine bug: update_columns over {op:?}"),
        };
        if let Err(e) = self.maybe_spill_before(estimate_write_op_bytes(&op)) {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        if let Err(e) = self.insert_write(t, id, op) {
            self.rollback_staged_blobs(blob_mark);
            return Err(e);
        }
        if let Some(key) = key {
            self.add_own_key(t, key, id);
        }
        let record_undo = !self.state.savepoints.is_empty();
        match partial_touched {
            Some(touched_ids) => {
                if !touched_ids.is_empty() {
                    self.state.indexes.record_subset_with_undo(
                        t,
                        id,
                        &touched_ids,
                        indexed,
                        record_undo,
                    );
                }
            }
            None => {
                self.state
                    .indexes
                    .record_with_undo(t, id, indexed, record_undo);
            }
        }
        Ok(())
    }

    /// The checks of [`Txn::update_columns`]: the slots (under the catalog hold), the table's
    /// storage, the row's read; returns the after-image and what `overlaid_with_prev` reports,
    /// the partial touched index ids (when keeping a `Patch`), and the row's key if the row has
    /// no write yet (it enters `own_keys`).
    fn update_columns_check(
        &self,
        t: TableId,
        id: RowId,
        changes: &[(ColumnId, Value)],
    ) -> Result<UpdateColumnsCheck> {
        let (checks, authority) = self.resolve(t, |def| {
            if changes.is_empty() {
                return Err(Error::InvalidSchema {
                    kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
                    message: "update_columns without changes".to_owned(),
                });
            }
            let mut seen = BTreeSet::new();
            for (c, _) in changes {
                if c.index() >= def.columns.len() || def.is_dropped(*c) || !seen.insert(*c) {
                    return Err(Error::InvalidSchema {
                        kind: rizzdb_core::SchemaErrorKind::InvalidDefinition,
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
                    v => {
                        if let Some(&bound) = def.constraints.type_bounds.get(c) {
                            bound.check_stored(v)?;
                        }
                        Ok(())
                    }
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
        let after = if current.has_blobs() {
            let kept: Vec<_> = current
                .blobs()
                .iter()
                .copied()
                .filter(|(slot, _, _)| {
                    !changes.iter().any(|(c, _)| c.index() == usize::from(*slot))
                })
                .collect();
            Row::with_blobs(values, kept)
        } else {
            Row::new(values)
        };
        let threshold = self.engine.config.inline_value_threshold;
        let def_for_ext = self.def_of(t)?;
        let will_externalize =
            crate::blobs::StagedBlobs::row_will_externalize(def_for_ext, &after, threshold);
        let ixs = self.ordered_of(t)?;
        let lock_mode = if prev_len.is_some() {
            let touched_key_cols: Vec<ColumnId> = secondary_key_columns(def_for_ext, &ixs)
                .into_iter()
                .filter(|c| changes.iter().any(|(ch, _)| ch == c))
                .collect();
            update_row_lock_mode(&touched_key_cols, &current, &after)
        } else {
            rizzdb_core::LockMode::NoKeyUpdate
        };
        let (indexed, partial_touched) = if prev_len.is_some() && !will_externalize {
            let touched_ixs: Vec<OrderedIx> = ixs
                .into_iter()
                .filter(|ix| {
                    ix.referenced_columns()
                        .iter()
                        .any(|c| changes.iter().any(|(ch, _)| ch == c))
                })
                .collect();
            let touched_ids: Vec<IndexId> = touched_ixs.iter().map(|ix| ix.id).collect();
            let indexed = if touched_ixs.is_empty() {
                IndexWrite::default()
            } else {
                self.index_check_with(
                    t,
                    Some(id),
                    Some(&current),
                    true,
                    Some(&after),
                    &authority,
                    &touched_ixs,
                )?
            };
            (indexed, Some(touched_ids))
        } else {
            let indexed = self.index_check_with(
                t,
                Some(id),
                Some(&current),
                prev_len.is_some(),
                Some(&after),
                &authority,
                &ixs,
            )?;
            (indexed, None)
        };
        let key = if self.has_write(t, id)? {
            None
        } else {
            self.def_of(t)?.key_of(&after)
        };
        Ok((
            (after, prev_len, base_ts),
            indexed,
            partial_touched,
            key,
            lock_mode,
        ))
    }

    /// The checks of [`Txn::update`]; returns the superseded committed version's length
    /// (`None` if the row is the transaction's own insert), the row's key (`None` for a
    /// keyless table), and the required row lock mode (`NoKeyUpdate` or `Update`).
    fn update_check(
        &self,
        t: TableId,
        id: RowId,
        row: &Row,
    ) -> Result<(Option<u32>, IndexWrite, Option<Key>, rizzdb_core::LockMode)> {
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
        let ixs = self.ordered_of(t)?;
        let lock_mode = if prev_len.is_some() {
            let key_cols = secondary_key_columns(def, &ixs);
            update_row_lock_mode(&key_cols, &current, row)
        } else {
            rizzdb_core::LockMode::NoKeyUpdate
        };
        let indexed = self.index_check_with(
            t,
            Some(id),
            Some(&current),
            prev_len.is_some(),
            Some(row),
            &authority,
            &ixs,
        )?;
        Ok((prev_len, indexed, key, lock_mode))
    }

    /// Deletes a visible row.
    pub fn delete(&mut self, t: TableId, id: RowId) -> Result<()> {
        self.writable()?;
        self.enter()?;
        let checked = self.delete_check(t, id);
        self.pin.check_live()?; // the read guard's leave, before anything is buffered
        match checked? {
            (key, None, _, _) => {
                self.maybe_spill_before(64)?;
                self.remove_write_and_own_key(t, id, key.as_ref())?;
                self.state
                    .indexes
                    .forget_with_undo(t, id, !self.state.savepoints.is_empty());
            }
            (key, Some(len), indexed, preimage) => {
                if !self.engine.config.test_skip_dml_row_locks() {
                    self.lock_row(
                        t,
                        id,
                        rizzdb_core::LockMode::Update,
                        rizzdb_core::LockWait::Wait,
                    )?;
                }
                self.maybe_spill_before(64)?;
                // A visible row's write is no `Delete`: an `Update` or `Patch` leaves the count.
                self.insert_delete_and_remove_own_key(t, id, key.as_ref(), len)?;
                if !self.state.overlay.is_spilled()
                    && let Some(row) = preimage
                {
                    self.record_delete_preimage(t, id, row);
                }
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

    /// The checks of [`Txn::delete`]; returns the key of the visible row (`None` for a keyless
    /// table) and the superseded committed version's length (`None`: the transaction's own
    /// insert), plus an optional pre-image row for tables with bitmap or JSON bitmap indexes.
    fn delete_check(&self, t: TableId, id: RowId) -> Result<DeleteCheck> {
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
        let key = self.def_of(t)?.key_of(&current);
        let preimage = if prev_len.is_some()
            && self.engine.bitmap_segments.has_table_indexes(t)
            && !self.has_write(t, id)?
        {
            Some(current)
        } else {
            None
        };
        Ok((key, prev_len, indexed, preimage))
    }
}
