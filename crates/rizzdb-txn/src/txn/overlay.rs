//! Encapsulated per-transaction write overlay unifying in-memory writes and disk-backed spilled
//! runs (`docs/internals/mvcc-and-transactions.md`, `ADR-0081`).
//!
//! Both `writes` and `spilled` are private to this module so no read, scan, index, facet, or FK
//! path can inspect only in-memory writes while silently bypassing spilled runs.

use rizzdb_core::FxMap;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rizzdb_core::{Key, Result, RowId, TableId, TxnId};

use super::WriteOp;
use super::spill::{MergedWriteIter, SpilledWriteSet};

pub(super) type ChunkedOverlayParts = (
    Option<Box<SpilledWriteSet>>,
    BTreeMap<(TableId, RowId), WriteOp>,
);

/// Streaming, peekable, ascending-`RowId` iterator over all active (non-`Cancelled`) writes of
/// one table across both in-memory `writes` and disk-backed `spilled` runs (`docs/internals/mvcc-and-transactions.md`).
pub(crate) struct TableWriteIter<'a> {
    inner: TableWriteIterInner<'a>,
}

enum TableWriteIterInner<'a> {
    Mem {
        table: TableId,
        iter: std::collections::btree_map::Range<'a, (TableId, RowId), WriteOp>,
        next: Option<(RowId, &'a WriteOp)>,
    },
    Merged {
        iter: MergedWriteIter<'a>,
        next: Option<(RowId, WriteOp)>,
    },
}

impl<'a> TableWriteIter<'a> {
    fn from_mem_from(
        table: TableId,
        start_row: RowId,
        writes: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Self {
        let mut iter = writes.range((table, start_row)..);
        let next = Self::pull_mem(table, &mut iter);
        Self {
            inner: TableWriteIterInner::Mem { table, iter, next },
        }
    }

    fn from_merged(mut iter: MergedWriteIter<'a>) -> Result<Self> {
        let next = Self::pull_merged(&mut iter)?;
        Ok(Self {
            inner: TableWriteIterInner::Merged { iter, next },
        })
    }

    fn pull_mem(
        table: TableId,
        iter: &mut std::collections::btree_map::Range<'a, (TableId, RowId), WriteOp>,
    ) -> Option<(RowId, &'a WriteOp)> {
        for (&(wt, id), op) in iter.by_ref() {
            if wt != table {
                return None;
            }
            if !matches!(op, WriteOp::Cancelled) {
                return Some((id, op));
            }
        }
        None
    }

    fn pull_merged(iter: &mut MergedWriteIter<'a>) -> Result<Option<(RowId, WriteOp)>> {
        while let Some((_, id, op)) = iter.next_entry()? {
            if !matches!(op, WriteOp::Cancelled) {
                return Ok(Some((id, op)));
            }
        }
        Ok(None)
    }

    /// The `RowId` of the next active (non-`Cancelled`) write for this table, if any.
    #[inline]
    pub(crate) fn peek_id(&self) -> Option<RowId> {
        match &self.inner {
            TableWriteIterInner::Mem { next, .. } => next.map(|(id, _)| id),
            TableWriteIterInner::Merged { next, .. } => next.as_ref().map(|(id, _)| *id),
        }
    }

    /// Advances and returns the next active `(RowId, Cow<'a, WriteOp>)` in strict ascending
    /// `RowId` order.
    pub(crate) fn next_entry(&mut self) -> Result<Option<(RowId, Cow<'a, WriteOp>)>> {
        match &mut self.inner {
            TableWriteIterInner::Mem { table, iter, next } => {
                let Some((id, op)) = next.take() else {
                    return Ok(None);
                };
                *next = Self::pull_mem(*table, iter);
                Ok(Some((id, Cow::Borrowed(op))))
            }
            TableWriteIterInner::Merged { iter, next } => {
                let Some((id, op)) = next.take() else {
                    return Ok(None);
                };
                *next = Self::pull_merged(iter)?;
                Ok(Some((id, Cow::Owned(op))))
            }
        }
    }
}

/// Unified per-transaction write overlay (`docs/internals/mvcc-and-transactions.md`).
#[derive(Debug, Default)]
pub(crate) struct WriteOverlay {
    writes: BTreeMap<(TableId, RowId), WriteOp>,
    spilled: Option<Box<SpilledWriteSet>>,
}

impl WriteOverlay {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Whether no writes exist in memory or on disk.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.spilled.is_none()
    }

    /// Whether this transaction has spilled at least one write run to disk.
    #[inline]
    pub(crate) fn is_spilled(&self) -> bool {
        self.spilled.is_some()
    }

    /// Number of entries currently resident in the in-memory map.
    #[inline]
    pub(crate) fn mem_len(&self) -> usize {
        self.writes.len()
    }

    /// Whether the in-memory write map is empty (regardless of spilled runs).
    #[inline]
    pub(crate) fn mem_is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// Whether this transaction has any buffered or spilled writes for `table`.
    #[inline]
    pub(crate) fn has_table(&self, table: TableId) -> bool {
        self.writes
            .range((table, RowId::new(0))..)
            .next()
            .is_some_and(|(&(wt, _), _)| wt == table)
            || self.spilled.as_ref().is_some_and(|s| s.has_table(table))
    }

    /// Distinct tables touched by buffered or spilled writes.
    pub(crate) fn touched_tables(&self) -> BTreeSet<TableId> {
        let mut ids: BTreeSet<TableId> = self.writes.keys().map(|(t, _)| *t).collect();
        if let Some(spilled) = &self.spilled {
            ids.extend(spilled.tables().iter().copied());
        }
        ids
    }

    /// Looks up `(table, id)` newest-first across memory and spilled runs.
    /// Returns `Ok(None)` when unwritten or masked by `WriteOp::Cancelled`.
    pub(crate) fn get(&self, table: TableId, id: RowId) -> Result<Option<Cow<'_, WriteOp>>> {
        if let Some(op) = self.writes.get(&(table, id)) {
            return Ok((!matches!(op, WriteOp::Cancelled)).then_some(Cow::Borrowed(op)));
        }
        let Some(spilled) = &self.spilled else {
            return Ok(None);
        };
        if !spilled.has_table(table) {
            return Ok(None);
        }
        Ok(spilled
            .get_write(table, id)?
            .filter(|op| !matches!(op, WriteOp::Cancelled))
            .map(Cow::Owned))
    }

    /// Whether `(table, id)` has an active (non-`Cancelled`) write in memory or on disk.
    pub(crate) fn contains(&self, table: TableId, id: RowId) -> Result<bool> {
        if let Some(op) = self.writes.get(&(table, id)) {
            return Ok(!matches!(op, WriteOp::Cancelled));
        }
        let Some(spilled) = &self.spilled else {
            return Ok(false);
        };
        if !spilled.has_table(table) {
            return Ok(false);
        }
        Ok(spilled
            .get_write(table, id)?
            .is_some_and(|op| !matches!(op, WriteOp::Cancelled)))
    }

    /// Streaming peekable iterator over all active (non-`Cancelled`) writes for `table`, in
    /// strict ascending `RowId` order (`docs/internals/mvcc-and-transactions.md`).
    pub(crate) fn table_iter(&self, table: TableId) -> Result<TableWriteIter<'_>> {
        self.table_iter_from(table, RowId::new(0))
    }

    /// Streaming peekable iterator over all active (non-`Cancelled`) writes for `table` with
    /// `row_id >= start_row`, in strict ascending `RowId` order.
    pub(crate) fn table_iter_from(
        &self,
        table: TableId,
        start_row: RowId,
    ) -> Result<TableWriteIter<'_>> {
        if let Some(spilled) = &self.spilled
            && spilled.has_table(table)
        {
            return TableWriteIter::from_merged(spilled.table_merged_iter_from(
                table,
                start_row,
                &self.writes,
            )?);
        }
        Ok(TableWriteIter::from_mem_from(
            table,
            start_row,
            &self.writes,
        ))
    }

    /// Looks up `(table, key)` across spilled primary-key runs (newest first).
    pub(super) fn spilled_get_own_key(
        &self,
        table: TableId,
        key: &Key,
    ) -> Result<Option<(u32, RowId)>> {
        let Some(spilled) = &self.spilled else {
            return Ok(None);
        };
        spilled.get_own_key(table, key)
    }

    // -------------------------------------------------------------------------
    // Controlled mutation, savepoint, spill, DDL, and commit boundary (`txn/` only)
    // -------------------------------------------------------------------------

    pub(super) fn mem_get(&self, table: TableId, id: RowId) -> Option<&WriteOp> {
        self.writes.get(&(table, id))
    }

    pub(super) fn mem_contains(&self, table: TableId, id: RowId) -> bool {
        self.writes.contains_key(&(table, id))
    }

    pub(super) fn insert_mem(&mut self, table: TableId, id: RowId, op: WriteOp) -> Option<WriteOp> {
        self.writes.insert((table, id), op)
    }

    pub(super) fn remove_mem(&mut self, table: TableId, id: RowId) -> Option<WriteOp> {
        self.writes.remove(&(table, id))
    }

    pub(super) fn clear_mem(&mut self) {
        self.writes.clear();
    }

    pub(super) fn spilled_ref(&self) -> Option<&SpilledWriteSet> {
        self.spilled.as_deref()
    }

    pub(super) fn spilled_mut(&mut self) -> Option<&mut SpilledWriteSet> {
        self.spilled.as_deref_mut()
    }

    pub(super) fn ensure_spilled(
        &mut self,
        pool: Arc<rizzdb_log::FilePool>,
        txn_id: TxnId,
    ) -> &mut SpilledWriteSet {
        self.spilled
            .get_or_insert_with(|| Box::new(SpilledWriteSet::new(pool, txn_id)))
    }

    pub(super) fn clear_spilled_if_empty(&mut self) {
        if self.spilled.as_ref().is_some_and(|s| s.is_empty()) {
            self.spilled = None;
        }
    }

    pub(super) fn clone_mem(&self) -> BTreeMap<(TableId, RowId), WriteOp> {
        self.writes.clone()
    }

    pub(super) fn spilled_has_active_checked(&self, table: TableId, id: RowId) -> Result<bool> {
        let Some(s) = self.spilled.as_ref().filter(|s| s.has_table(table)) else {
            return Ok(false);
        };
        Ok(matches!(
            s.get_write(table, id)?,
            Some(o) if !matches!(o, WriteOp::Cancelled)
        ))
    }

    pub(super) fn spill_mem(
        &mut self,
        pool: Arc<rizzdb_log::FilePool>,
        txn_id: TxnId,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
    ) -> Result<()> {
        let spilled = self
            .spilled
            .get_or_insert_with(|| Box::new(SpilledWriteSet::new(pool, txn_id)));
        spilled.spill(&mut self.writes, own_keys)
    }

    pub(super) fn spill_mem_above(
        &mut self,
        pool: Arc<rizzdb_log::FilePool>,
        txn_id: TxnId,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
        min_write_merge: usize,
        min_key_merge: usize,
    ) -> Result<()> {
        let spilled = self
            .spilled
            .get_or_insert_with(|| Box::new(SpilledWriteSet::new(pool, txn_id)));
        spilled.spill_above(&mut self.writes, own_keys, min_write_merge, min_key_merge)
    }

    pub(super) fn merged_all_iter(&self) -> Result<Option<MergedWriteIter<'_>>> {
        let Some(spilled) = &self.spilled else {
            return Ok(None);
        };
        Ok(Some(spilled.merged_iter(&self.writes)?))
    }

    pub(super) fn take_for_chunked_commit(&mut self) -> ChunkedOverlayParts {
        (self.spilled.take(), std::mem::take(&mut self.writes))
    }

    /// Borrows the in-memory write map for callers that have already proved `!is_spilled()`
    /// (unspilled commit path and transactional DDL after `prepare_for_staged_ddl`).
    #[inline]
    pub(super) fn unspilled_writes(&self) -> &BTreeMap<(TableId, RowId), WriteOp> {
        debug_assert!(
            self.spilled.is_none(),
            "unspilled_writes called while spilled runs exist"
        );
        &self.writes
    }

    /// Remaps staged [`TableId`] keys in both in-memory `self.writes` and any spilled write runs
    /// to dense committed IDs at the start of `commit_with_ddl`.
    pub(super) fn remap_staged_tables(&mut self, base_table_count: u32) -> Option<()> {
        let mut remapped = BTreeMap::new();
        for ((t, id), op) in std::mem::take(&mut self.writes) {
            remapped.insert((t.remap_staged(base_table_count)?, id), op);
        }
        self.writes = remapped;
        if let Some(spilled) = self.spilled.as_mut() {
            spilled.remap_staged_tables(base_table_count)?;
        }
        Some(())
    }
}
