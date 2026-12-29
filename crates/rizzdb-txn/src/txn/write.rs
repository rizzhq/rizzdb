//! Transaction write buffering, batch/predicate DML, and ordered-index maintenance
//! (split out of `txn/mod.rs`).

use std::collections::BTreeSet;
use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, IndexId, Key, Result, Row, RowId, TableId, Timestamp, Value};
use rizzdb_index::ordered::{IndexWrite, OrderedIx};

use super::{
    Conformer, MAX_UNDO_BYTES, Overlaid, Txn, UndoEntry, WriteOp, encoded_len, sorted_ids,
    unsupported,
};
use crate::ordered::{ordered_of_table, secondary_ordered_of_table};
use crate::table::Table;

/// Return tuple of `Txn::delete_check`: `(pk_key, prev_encoded_len, ordered_index_write, optional_preimage)`.
type DeleteCheck = (Option<Key>, Option<u32>, IndexWrite, Option<Row>);

/// Return tuple of `Txn::update_columns_check`: `(overlaid, index_write, partial_touched_ids, pk_key)`.
type UpdateColumnsCheck = (Overlaid, IndexWrite, Option<Vec<IndexId>>, Option<Key>);

/// Precomputed in-memory update for `Txn::apply_remove_own_key`.
enum PreparedOwnKeyRemove {
    FromSpilled {
        spilled: (u32, RowId),
    },
    InMem {
        prev: (u32, RowId),
        has_spilled_key: bool,
        next_lowest: Option<RowId>,
    },
}

/// Pre-validated schema and ordered-index metadata shared by batch and predicate column updates.
struct BatchUpdatePlan<'a> {
    t: TableId,
    def: rizzdb_core::TableDef,
    authority: Arc<Table>,
    changed: &'a [ColumnId],
    changed_sorted: Vec<ColumnId>,
    ixs: Vec<OrderedIx>,
    touched_ixs: Vec<OrderedIx>,
    touched_ids: Vec<IndexId>,
    touched_has_unique: bool,
    has_unique: bool,
}

/// Conservative lower bound on the WAL commit-record bytes contributed by a single buffered
/// [`WriteOp`] (uses [`rizzdb_core::Value::physical`] per ADR-0026).
pub(super) fn estimate_write_op_bytes(op: &WriteOp) -> usize {
    use rizzdb_core::Physical;
    let value_bytes = |v: &Value| -> usize {
        match v.physical() {
            Physical::Null => 1,
            Physical::Bool(_) => 2,
            Physical::I16(_) => 3,
            Physical::I32(_) | Physical::F32(_) => 5,
            Physical::I64(_) | Physical::F64(_) => 9,
            Physical::I128(_) => 18,
            Physical::Text(s) => 5 + s.len(),
            Physical::Json(j) => 5 + j.as_str().len(),
            Physical::Bytes(b) => 5 + b.len(),
            Physical::Array(a) => 5 + a.byte_len(),
        }
    };
    // 4 (table_id) + 8 (row_id) + 1 (op tag) = 13 bytes per mutation header.
    const MUTATION_HEADER: usize = 13;
    match op {
        WriteOp::Delete(..) => MUTATION_HEADER,
        WriteOp::Insert(row) | WriteOp::Update(row, _) => {
            MUTATION_HEADER
                + 4
                + row.values().iter().map(value_bytes).sum::<usize>()
                + row.blobs().len() * rizzdb_core::BLOB_REF_LEN
        }
        WriteOp::Patch(row, changed, ..) => {
            MUTATION_HEADER
                + 12
                + changed
                    .iter()
                    .map(|c| 2 + row.get(*c).map_or(1, value_bytes))
                    .sum::<usize>()
        }
        WriteOp::Cancelled => 0,
    }
}

impl<'e> Txn<'e> {
    /// Checks single-mutation chunk bound, optional `max_transaction_bytes`, and (when staged DDL
    /// or savepoints are active) the single-record `MAX_RECORD` cap (`ADR-0081`).
    fn check_write_budget(&self, new_op: usize, old_op: usize) -> Result<(usize, u64)> {
        if new_op.saturating_add(31) > rizzdb_log::wal::MAX_CHUNK {
            return Err(Error::TransactionTooLarge {
                size: new_op.saturating_add(31),
            });
        }
        let next_mem = self
            .state
            .writes_bytes
            .saturating_sub(old_op)
            .saturating_add(new_op);
        let next_total = self
            .state
            .total_write_bytes
            .saturating_sub(old_op as u64)
            .saturating_add(new_op as u64);
        if self.has_staged_ddl() && next_mem > rizzdb_log::wal::MAX_RECORD {
            return Err(Error::TransactionTooLarge { size: next_mem });
        }
        if let Some(cap) = self.engine.config.max_transaction_bytes {
            let total_with_blobs = next_total.saturating_add(self.staged_blob_bytes());
            if total_with_blobs > cap {
                return Err(Error::TransactionTooLarge {
                    size: usize::try_from(total_with_blobs).unwrap_or(usize::MAX),
                });
            }
        }
        Ok((next_mem, next_total))
    }

    /// Checks write-set bounds, then stores `op` in `self.state.overlay` and updates `self.state.writes_bytes`.
    /// Returns `true` if `(t, id)` already had an uncommitted write (in memory or spilled).
    pub(super) fn insert_write(&mut self, t: TableId, id: RowId, op: WriteOp) -> Result<bool> {
        let new_op = estimate_write_op_bytes(&op);
        let old_op = self
            .state
            .overlay
            .mem_get(t, id)
            .map_or(0, estimate_write_op_bytes);
        let (next_bytes, next_total) = self.check_write_budget(new_op, old_op)?;
        if !self.state.savepoints.is_empty() && old_op > 0 {
            if self.state.undo_bytes.saturating_add(old_op) > MAX_UNDO_BYTES {
                self.compact_top_undo();
                let next_undo = self.state.undo_bytes.saturating_add(old_op);
                if next_undo > MAX_UNDO_BYTES {
                    return Err(Error::TransactionTooLarge { size: next_undo });
                }
            }
            self.reserve_undo_growth(old_op)?;
        }
        let had_spilled = !self.state.overlay.mem_contains(t, id)
            && self.state.overlay.spilled_has_active_checked(t, id)?;
        self.state.writes_bytes = next_bytes;
        self.state.total_write_bytes = next_total;
        let prev = self.state.overlay.insert_mem(t, id, op);
        let had_prev = prev
            .as_ref()
            .is_some_and(|o| !matches!(o, WriteOp::Cancelled))
            || had_spilled;
        if !self.state.savepoints.is_empty() {
            self.state.undo_bytes = self.state.undo_bytes.saturating_add(old_op);
            self.state
                .undo
                .push(UndoEntry::Write { table: t, id, prev });
        }
        Ok(had_prev)
    }

    /// Removes `(t, id)` from `self.state.overlay` (or inserts `WriteOp::Cancelled` if spilled) and
    /// refunds its estimated bytes from `self.state.writes_bytes`. Returns `Ok(true)` if `(t, id)` was
    /// present.
    pub(super) fn remove_write(&mut self, t: TableId, id: RowId) -> Result<bool> {
        let in_spilled = self.state.overlay.spilled_has_active_checked(t, id)?;
        let Some(existing) = self.state.overlay.mem_get(t, id) else {
            if in_spilled {
                self.state.overlay.insert_mem(t, id, WriteOp::Cancelled);
                if !self.state.savepoints.is_empty() {
                    self.state.undo.push(UndoEntry::Write {
                        table: t,
                        id,
                        prev: None,
                    });
                }
                return Ok(true);
            }
            return Ok(false);
        };
        if matches!(existing, WriteOp::Cancelled) {
            return Ok(false);
        }
        let removed_bytes = estimate_write_op_bytes(existing);
        if !self.state.savepoints.is_empty() {
            if self.state.undo_bytes.saturating_add(removed_bytes) > MAX_UNDO_BYTES {
                self.compact_top_undo();
                let next_undo = self.state.undo_bytes.saturating_add(removed_bytes);
                if next_undo > MAX_UNDO_BYTES {
                    return Err(Error::TransactionTooLarge { size: next_undo });
                }
            }
            self.reserve_undo_growth(removed_bytes)?;
        }
        let removed = if in_spilled {
            self.state
                .overlay
                .insert_mem(t, id, WriteOp::Cancelled)
                .expect("key verified present above")
        } else {
            self.state
                .overlay
                .remove_mem(t, id)
                .expect("key verified present above")
        };
        self.state.writes_bytes = self.state.writes_bytes.saturating_sub(removed_bytes);
        self.state.total_write_bytes = self
            .state
            .total_write_bytes
            .saturating_sub(removed_bytes as u64);
        if !self.state.savepoints.is_empty() {
            self.state.undo_bytes = self.state.undo_bytes.saturating_add(removed_bytes);
            self.state.undo.push(UndoEntry::Write {
                table: t,
                id,
                prev: Some(removed),
            });
            if self.state.undo_bytes > rizzdb_log::wal::MAX_RECORD {
                self.compact_top_undo();
            }
        }
        Ok(true)
    }

    /// Buffers a freshly allocated `Insert` write (which never has a prior entry in `self.state.overlay`).
    fn record_fresh_insert_write(
        &mut self,
        t: TableId,
        id: RowId,
        op: WriteOp,
        next_bytes: usize,
        next_total: u64,
    ) {
        self.state.writes_bytes = next_bytes;
        self.state.total_write_bytes = next_total;
        self.state.overlay.insert_mem(t, id, op);
        if !self.state.savepoints.is_empty() {
            self.state.undo.push(UndoEntry::Write {
                table: t,
                id,
                prev: None,
            });
        }
    }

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

    /// Counts a row that entered the write set with `key` (an `Insert`, or the first `Update`
    /// or `Patch` of a committed row).
    fn add_own_key(&mut self, t: TableId, key: Key, id: RowId) {
        let record_undo = !self.state.savepoints.is_empty();
        let keys = self.state.own_keys.entry(t).or_default();
        if record_undo {
            let prev = keys.get(&key).copied();
            self.state.undo.push(UndoEntry::OwnKey {
                table: t,
                key: key.clone(),
                prev,
            });
        }
        let (n, lowest) = keys.entry(key).or_insert((0, id));
        if *n == 0 {
            *lowest = id;
        } else {
            *lowest = (*lowest).min(id);
        }
        *n += 1;
    }

    /// Uncounts a row of the write set with `key` that left it or became a `Delete`.
    ///
    /// Called after `writes` changed: row `id` is no longer among the rows counted.
    /// Precomputed in-memory transition for removing `key` of row `id` from `own_keys`, computed
    /// before mutating `self.state.overlay` so any spill read I/O failure leaves both `overlay`
    /// and `own_keys` untouched even when no savepoint is active.
    fn prepare_remove_own_key(
        &self,
        t: TableId,
        key: &Key,
        id: RowId,
    ) -> Result<PreparedOwnKeyRemove> {
        let in_mem = self
            .state
            .own_keys
            .get(&t)
            .and_then(|keys| keys.get(key))
            .copied();
        let Some(prev) = in_mem else {
            let spilled = self
                .state
                .overlay
                .spilled_get_own_key(t, key)?
                .expect("engine bug: a write without its key");
            return Ok(PreparedOwnKeyRemove::FromSpilled { spilled });
        };
        let has_spilled_key = if prev.0 == 1 {
            matches!(
                self.state.overlay.spilled_get_own_key(t, key)?,
                Some((c, _)) if c > 0
            )
        } else {
            false
        };
        let next_lowest = if prev.0 > 1 && prev.1 == id {
            // Several own rows held the key (only where uniqueness is not enforced): find the
            // lowest of the other rows (skipping `id`) before mutating either `overlay` or `own_keys`.
            let def = self
                .catalog_view()
                .catalog
                .table_def(self.effective_catalog_version(), t)
                .expect("engine bug: a write to a table outside the snapshot");
            let mut found = None;
            let mut iter = self.state.overlay.table_iter(t)?;
            while let Some((other, op)) = iter.next_entry()? {
                if other == id {
                    continue;
                }
                if let WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) =
                    op.as_ref()
                    && def.key_of(row).as_ref() == Some(key)
                {
                    found = Some(other);
                    break;
                }
            }
            Some(found.expect("engine bug: a counted key without its row"))
        } else {
            None
        };
        Ok(PreparedOwnKeyRemove::InMem {
            prev,
            has_spilled_key,
            next_lowest,
        })
    }

    fn apply_remove_own_key(&mut self, t: TableId, key: &Key, prepared: PreparedOwnKeyRemove) {
        match prepared {
            PreparedOwnKeyRemove::FromSpilled { spilled } => {
                if !self.state.savepoints.is_empty() {
                    self.state.undo.push(UndoEntry::OwnKey {
                        table: t,
                        key: key.clone(),
                        prev: None,
                    });
                }
                let new_cnt = spilled.0.saturating_sub(1);
                self.state
                    .own_keys
                    .entry(t)
                    .or_default()
                    .insert(key.clone(), (new_cnt, spilled.1));
            }
            PreparedOwnKeyRemove::InMem {
                prev,
                has_spilled_key,
                next_lowest,
            } => {
                if !self.state.savepoints.is_empty() {
                    self.state.undo.push(UndoEntry::OwnKey {
                        table: t,
                        key: key.clone(),
                        prev: Some(prev),
                    });
                }
                let keys = self
                    .state
                    .own_keys
                    .get_mut(&t)
                    .expect("engine bug: a write without its key");
                let (n, lowest) = keys
                    .get_mut(key)
                    .expect("engine bug: a write without its key");
                *n -= 1;
                if *n == 0 {
                    if has_spilled_key {
                        // Keep tombstone `(0, _)` so `get_own_key` masks the spilled entry.
                        *lowest = RowId::new(0);
                    } else {
                        keys.remove(key);
                    }
                } else if let Some(next_lowest) = next_lowest {
                    *lowest = next_lowest;
                }
            }
        }
    }

    /// Returns whether `(t, id)` currently has an active (non-`Cancelled`) write in memory or spill.
    fn has_active_own_write(&self, t: TableId, id: RowId) -> Result<bool> {
        match self.state.overlay.mem_get(t, id) {
            Some(op) => Ok(!matches!(op, WriteOp::Cancelled)),
            None => self.state.overlay.spilled_has_active_checked(t, id),
        }
    }

    /// Atomically removes own write `(t, id)` and updates `own_keys` (when `key` is `Some`),
    /// performing all fallible spill reads before mutating either `overlay` or `own_keys`.
    pub(super) fn remove_write_and_own_key(
        &mut self,
        t: TableId,
        id: RowId,
        key: Option<&Key>,
    ) -> Result<()> {
        let prepared = match key {
            Some(k) if self.has_active_own_write(t, id)? => {
                Some((k, self.prepare_remove_own_key(t, k, id)?))
            }
            _ => None,
        };
        if self.remove_write(t, id)?
            && let Some((k, p)) = prepared
        {
            self.apply_remove_own_key(t, k, p);
        }
        Ok(())
    }

    /// Atomically records `WriteOp::Delete(key, len)` for `(t, id)` and uncounts `key` in
    /// `own_keys` when `(t, id)` previously had an active own write, performing all fallible spill
    /// reads before mutating either `overlay` or `own_keys`.
    pub(super) fn insert_delete_and_remove_own_key(
        &mut self,
        t: TableId,
        id: RowId,
        key: Option<&Key>,
        len: u32,
    ) -> Result<()> {
        let prepared = match key {
            Some(k) if self.has_active_own_write(t, id)? => {
                Some((k, self.prepare_remove_own_key(t, k, id)?))
            }
            _ => None,
        };
        if self.insert_write(t, id, WriteOp::Delete(key.cloned(), len))?
            && let Some((k, p)) = prepared
        {
            self.apply_remove_own_key(t, k, p);
        }
        Ok(())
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
        let (prev_len, indexed, key) = checked?;
        if prev_len.is_some() && !self.engine.config.test_skip_dml_row_locks() {
            self.lock_row(
                t,
                id,
                rizzdb_core::LockMode::Exclusive,
                rizzdb_core::LockWait::Wait,
            )?;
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

    /// Replaces the slots in `changes` of a visible row (ADR-0027) and keeps the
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
        let ((after, prev_len, base_ts), indexed, partial_touched, key) = checked?;
        if prev_len.is_some() && !self.engine.config.test_skip_dml_row_locks() {
            self.lock_row(
                t,
                id,
                rizzdb_core::LockMode::Exclusive,
                rizzdb_core::LockWait::Wait,
            )?;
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
        let (indexed, partial_touched) = if prev_len.is_some() && !will_externalize {
            let touched_ixs: Vec<OrderedIx> = ixs
                .into_iter()
                .filter(|ix| {
                    ix.columns()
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
        Ok(((after, prev_len, base_ts), indexed, partial_touched, key))
    }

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
            .filter(|ix| ix.columns().iter().any(|c| changed_sorted.contains(c)))
            .cloned()
            .collect();
        let touched_ids: Vec<IndexId> = touched_ixs.iter().map(|ix| ix.id).collect();
        let touched_has_unique = touched_ixs.iter().any(|ix| ix.unique);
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
            && let Err(e) = self.lock_row(
                plan.t,
                id,
                rizzdb_core::LockMode::Exclusive,
                rizzdb_core::LockWait::Wait,
            )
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
                        rizzdb_core::LockMode::Exclusive,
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
                        .flat_map(|ix| ix.columns().iter().copied())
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
                        )),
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
        // read so far, so wide rows do not multiply the id bound into gigabytes (ADR-0067).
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

        // Chunks sized as in `update_batch_with` (ADR-0067).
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

    /// The checks of [`Txn::update`]; returns the superseded committed version's length
    /// (`None` if the row is the transaction's own insert) and the row's key (`None` for a
    /// keyless table).
    fn update_check(
        &self,
        t: TableId,
        id: RowId,
        row: &Row,
    ) -> Result<(Option<u32>, IndexWrite, Option<Key>)> {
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
                        rizzdb_core::LockMode::Exclusive,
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

    /// Table `t`'s secondary ordered indexes at the snapshot (excluding `primary_key_index`), as
    /// the write path encodes them (empty for a table without secondary ordered indexes).
    pub(super) fn ordered_of(&self, t: TableId) -> Result<Vec<OrderedIx>> {
        let def = self.def_of(t)?;
        Ok(secondary_ordered_of_table(
            &self.catalog_view().catalog,
            self.effective_catalog_version(),
            def,
        ))
    }

    /// All ordered indexes of table `t` at the snapshot, including `primary_key_index`.
    pub(super) fn all_ordered_of(&self, t: TableId) -> Result<Vec<OrderedIx>> {
        let def = self.def_of(t)?;
        Ok(ordered_of_table(
            &self.catalog_view().catalog,
            self.effective_catalog_version(),
            def,
        ))
    }

    /// The index check of a write of row `id` (ADR-0029 decisions 4–5; `None`: an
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

    /// Returns true when `owner`'s committed key for `ix` is still live in this transaction
    /// (either `owner` has no buffered write, or its buffered write is a `WriteOp::Patch` that
    /// left every column of `ix` untouched).
    pub(super) fn committed_index_owner_unchanged(
        &self,
        t: TableId,
        owner: RowId,
        ix: &OrderedIx,
    ) -> Result<bool> {
        match self.get_write(t, owner)? {
            None => Ok(true),
            Some(WriteOp::Patch(_, changed, ..)) => {
                Ok(!ix.columns().iter().any(|c| changed.contains(c)))
            }
            Some(_) => Ok(false),
        }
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
        let ix_cols: Vec<ColumnId> = ixs
            .iter()
            .flat_map(|ix| ix.columns().iter().copied())
            .collect();
        let current_resolved = match current {
            // blob-budget: write-path index maintenance runs outside query ReadBudget
            Some(c) => Some(crate::blobs::resolve_row_slots(
                c,
                &ix_cols,
                self.engine.blob_reader.as_ref(),
            )?),
            None => None,
        };
        let current = current_resolved.as_deref();
        let after_resolved = match after {
            // blob-budget: write-path index maintenance runs outside query ReadBudget
            Some(a) => Some(crate::blobs::resolve_row_slots(
                a,
                &ix_cols,
                self.engine.blob_reader.as_ref(),
            )?),
            None => None,
        };
        let after = after_resolved.as_deref();
        let mut w = IndexWrite::default();
        if let (Some(id), Some(current)) = (id, current)
            && committed
        {
            let missing_old_ixs: Vec<OrderedIx> = ixs
                .iter()
                .filter(|ix| !self.state.indexes.has_old_for(t, id, ix.id))
                .cloned()
                .collect();
            if !missing_old_ixs.is_empty() {
                if !self.has_write(t, id)? {
                    w.old = Some(rizzdb_index::ordered::old_entries(
                        &missing_old_ixs,
                        def,
                        current,
                        id,
                    ));
                } else if let Some(base_row) = authority.reader.get(self.snapshot.read_ts, id)? {
                    let conformed = def.conform(&base_row);
                    let missing_cols: Vec<ColumnId> = missing_old_ixs
                        .iter()
                        .flat_map(|ix| ix.columns().iter().copied())
                        .collect();
                    // blob-budget: write-path index maintenance runs outside query ReadBudget
                    let base_resolved = crate::blobs::resolve_row_slots(
                        &conformed,
                        &missing_cols,
                        self.engine.blob_reader.as_ref(),
                    )?;
                    w.old = Some(rizzdb_index::ordered::old_entries(
                        &missing_old_ixs,
                        def,
                        &base_resolved,
                        id,
                    ));
                }
            }
        }
        let Some(after) = after else {
            return Ok(w);
        };
        for ix in ixs {
            ix.check_row_key_len(def, after)?;
        }
        for ix in ixs.iter().filter(|ix| ix.unique) {
            let (prefix, null) = ix.prefix(def, after);
            if null {
                continue;
            }
            let held = current.is_some_and(|c| ix.prefix(def, c).0 == prefix);
            if !held {
                // Only probe the shared table's ordered index when it is not a virtual staged
                // IndexId and its completion floor `since` is at or before our snapshot `read_ts`
                // (never probing a backfill stamped at T0 from S > read_ts). ADR-0030 decision 4
                // still rejects commits with `SchemaChanged` if `index_complete` flips while
                // `complete` was recorded false.
                let complete = !self.is_staged_index(ix.id)
                    && authority
                        .sink
                        .index_complete_since(ix.id)
                        .is_some_and(|since| self.snapshot.read_ts >= since);
                let probed = if complete {
                    // ADR-0030 decision 7: the probe of an index dropped since
                    // the snapshot is skipped (the drop's `index_version` refuses the commit).
                    match authority
                        .reader
                        .index_probe(self.snapshot.read_ts, ix.id, &prefix)
                    {
                        Err(Error::UnknownIndex { .. }) => None,
                        r => r?,
                    }
                } else {
                    None
                };
                let committed_owner = match probed
                    .or_else(|| self.staged_unique_owner(ix.id, &prefix))
                    .filter(|owner| Some(*owner) != id)
                {
                    Some(owner) if self.committed_index_owner_unchanged(t, owner, ix)? => {
                        Some(owner)
                    }
                    _ => None,
                };
                let own = self.state.indexes.own_holder(t, ix.id, &prefix, id);
                if committed_owner.is_some() || own.is_some() {
                    return Err(Error::UniqueViolation {
                        table: t,
                        index: ix.id,
                    });
                }
                w.probes.push((ix.id, complete));
            } else if let Some(flag) = id.and_then(|id| self.state.indexes.probe_flag(t, id, ix.id))
            {
                // An own row keeping its tuple keeps the probe that took it.
                w.probes.push((ix.id, flag));
            }
            w.tuples.push((ix.id, prefix));
        }
        Ok(w)
    }
}

/// The ids of the next chunk of a batched write: about [`crate::chunked::CHUNK_BYTES`] of rows
/// sized like `fetched` (non-empty), at most `max`, so wide rows do not multiply an id bound
/// into gigabytes (ADR-0067).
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
