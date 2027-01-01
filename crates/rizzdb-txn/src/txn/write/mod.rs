//! Transaction write buffering, batch/predicate DML, and ordered-index maintenance
//! (split out of `txn/mod.rs`).

use std::sync::Arc;

use rizzdb_core::{ColumnId, Error, IndexId, Key, Result, Row, RowId, TableId, Value};
use rizzdb_index::ordered::{IndexWrite, OrderedIx};

use super::{MAX_UNDO_BYTES, Overlaid, Txn, UndoEntry, WriteOp};
use crate::table::Table;

mod batch;
mod index_check;
mod point;

/// Return tuple of `Txn::delete_check`: `(pk_key, prev_encoded_len, ordered_index_write, optional_preimage)`.
type DeleteCheck = (Option<Key>, Option<u32>, IndexWrite, Option<Row>);

/// Return tuple of `Txn::update_columns_check`: `(overlaid, index_write, partial_touched_ids, pk_key, row_lock_mode)`.
type UpdateColumnsCheck = (
    Overlaid,
    IndexWrite,
    Option<Vec<IndexId>>,
    Option<Key>,
    rizzdb_core::LockMode,
);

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
    /// Non-PK columns in `changed` that belong to any constraint-eligible `UNIQUE` ordered index.
    touched_key_cols: Vec<ColumnId>,
}

/// Sorted, deduplicated list of non-PK columns participating in any constraint-eligible `UNIQUE`
/// ordered index on `def` (non-partial, column-only — matching `IndexDef::is_constraint_eligible_unique`).
///
/// Primary-key columns are excluded because all update paths reject primary-key modifications with
/// `Error::PrimaryKeyChanged` before acquiring row locks.
pub(super) fn secondary_key_columns(
    def: &rizzdb_core::TableDef,
    ixs: &[OrderedIx],
) -> Vec<ColumnId> {
    let mut cols: Vec<ColumnId> = Vec::new();
    for ix in ixs {
        if ix.unique
            && let Some(plain) = ix.plain_full_columns()
        {
            for &c in plain {
                if !def.is_key_column(c) {
                    cols.push(c);
                }
            }
        }
    }
    cols.sort_unstable();
    cols.dedup();
    cols
}

/// Determines the PostgreSQL row-lock strength (`LockMode::Update` vs `LockMode::NoKeyUpdate`)
/// required to update `before` into `after` given the table's relevant secondary key columns.
///
/// Fast-paths to `LockMode::NoKeyUpdate` when `key_cols` is empty; otherwise returns
/// `LockMode::Update` iff any key column's value or out-of-row blob reference changed.
pub(super) fn update_row_lock_mode(
    key_cols: &[ColumnId],
    before: &Row,
    after: &Row,
) -> rizzdb_core::LockMode {
    if key_cols.is_empty() {
        return rizzdb_core::LockMode::NoKeyUpdate;
    }
    for &c in key_cols {
        let slot = c.index();
        if before.blob_at(slot) != after.blob_at(slot) || before.get(c) != after.get(c) {
            return rizzdb_core::LockMode::Update;
        }
    }
    rizzdb_core::LockMode::NoKeyUpdate
}

/// Conservative lower bound on the WAL commit-record bytes contributed by a single buffered
/// [`WriteOp`] (uses [`rizzdb_core::Value::physical`] per docs/internals/sql-and-types.md).
pub(super) fn estimate_write_op_bytes(op: &WriteOp) -> usize {
    use rizzdb_core::Physical;
    let value_bytes = |v: &Value| -> usize {
        match v.physical() {
            Physical::Null => 1,
            Physical::Bool(_) => 2,
            Physical::I16(_) => 3,
            Physical::I32(_) | Physical::F32(_) => 5,
            Physical::I64(_) | Physical::F64(_) => 9,
            Physical::I128(_) | Physical::Interval(_) => 18,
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
    /// Checks single-mutation chunk bound and optional `max_transaction_bytes` (`ADR-0081`).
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
                const CANCELLED_OVERHEAD: usize = 96;
                self.maybe_spill_before(CANCELLED_OVERHEAD)?;
                if !self.state.savepoints.is_empty() {
                    let undo_entry = std::mem::size_of::<UndoEntry>();
                    if self.state.undo_bytes.saturating_add(undo_entry) > MAX_UNDO_BYTES {
                        self.compact_top_undo();
                        let next_undo = self.state.undo_bytes.saturating_add(undo_entry);
                        if next_undo > MAX_UNDO_BYTES {
                            return Err(Error::TransactionTooLarge { size: next_undo });
                        }
                    }
                    self.reserve_undo_growth(undo_entry)?;
                    self.state.undo_bytes = self.state.undo_bytes.saturating_add(undo_entry);
                    self.state.undo.push(UndoEntry::Write {
                        table: t,
                        id,
                        prev: None,
                    });
                }
                self.state.overlay.insert_mem(t, id, WriteOp::Cancelled);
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
}
