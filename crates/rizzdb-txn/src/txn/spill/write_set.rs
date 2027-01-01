//! Transaction disk-backed spilled write set (`SpilledWriteSet`, `ADR-0081`, `ADR-0106`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use rizzdb_core::{Error, FxMap, Key, Result, RowId, TableId, TxnId};
use rizzdb_log::FilePool;

use super::super::WriteOp;
use super::MAX_SPILL_RUNS;
use super::frame::spill_filename;
use super::runs::{KeySpillCursor, KeySpillRun, MergedWriteIter, SpillRun};

/// Private disk-backed spilled write set of one transaction (`ADR-0081`, `ADR-0106`).
pub(crate) struct SpilledWriteSet {
    pool: Arc<FilePool>,
    txn_id: TxnId,
    next_seq: u32,
    runs: Vec<SpillRun>,
    key_runs: Vec<KeySpillRun>,
    tables: std::collections::BTreeSet<TableId>,
}

impl std::fmt::Debug for SpilledWriteSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpilledWriteSet")
            .field("txn_id", &self.txn_id)
            .field("runs", &self.runs.len())
            .field("key_runs", &self.key_runs.len())
            .field("tables", &self.tables)
            .finish()
    }
}

impl Drop for SpilledWriteSet {
    fn drop(&mut self) {
        let vfs = self.pool.vfs();
        for r in &self.runs {
            self.pool.forget_named(&r.file);
            let _ = vfs.remove(&r.file);
        }
        for r in &self.key_runs {
            self.pool.forget_named(&r.file);
            let _ = vfs.remove(&r.file);
        }
    }
}

impl SpilledWriteSet {
    pub(crate) fn new(pool: Arc<FilePool>, txn_id: TxnId) -> Self {
        Self {
            pool,
            txn_id,
            next_seq: 0,
            runs: Vec::new(),
            key_runs: Vec::new(),
            tables: std::collections::BTreeSet::new(),
        }
    }

    pub(crate) fn has_table(&self, t: TableId) -> bool {
        self.tables.contains(&t)
    }

    pub(crate) fn tables(&self) -> &std::collections::BTreeSet<TableId> {
        &self.tables
    }

    fn alloc_name(&mut self) -> String {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        spill_filename(self.txn_id, seq)
    }

    pub(crate) fn write_run_count(&self) -> usize {
        self.runs.len()
    }

    pub(crate) fn key_run_count(&self) -> usize {
        self.key_runs.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.key_runs.is_empty()
    }

    /// Drops and removes all runs at or above `write_runs` / `key_runs` (used on
    /// `ROLLBACK TO SAVEPOINT` and rollback of partial multi-level pinning).
    pub(crate) fn truncate_to(&mut self, write_runs: usize, key_runs: usize) {
        if write_runs < self.runs.len() {
            for r in self.runs.drain(write_runs..) {
                self.pool.forget_named(&r.file);
                let _ = self.pool.vfs().remove(&r.file);
            }
            self.tables.clear();
            for r in &self.runs {
                self.tables.extend(r.tables.iter().copied());
            }
        }
        if key_runs < self.key_runs.len() {
            for r in self.key_runs.drain(key_runs..) {
                self.pool.forget_named(&r.file);
                let _ = self.pool.vfs().remove(&r.file);
            }
        }
    }

    /// Best-effort compaction of runs above `(min_write_merge, min_key_merge)` when run count
    /// exceeds [`MAX_SPILL_RUNS`] (called after spilling or releasing a savepoint).
    pub(crate) fn compact_above(&mut self, min_write_merge: usize, min_key_merge: usize) {
        while self.runs.len().saturating_sub(min_write_merge) > MAX_SPILL_RUNS {
            if self.merge_write_runs_above(min_write_merge).is_err() {
                break;
            }
        }
        while self.key_runs.len().saturating_sub(min_key_merge) > MAX_SPILL_RUNS {
            if self.merge_key_runs_above(min_key_merge).is_err() {
                break;
            }
        }
    }

    /// Spills `writes` and `own_keys` to private sorted runs on disk and clears both maps.
    ///
    /// Both runs are written by reference before either map is cleared: if writing either spill
    /// file fails (e.g. `ENOSPC`, `EMFILE`, disk write error), any partial file is removed and
    /// `writes` / `own_keys` remain completely intact. Merges runs whenever the run count exceeds
    /// [`MAX_SPILL_RUNS`] (best-effort after the new runs are safely installed).
    pub(crate) fn spill(
        &mut self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
    ) -> Result<()> {
        self.spill_above(writes, own_keys, 0, 0)
    }

    /// Like [`Self::spill`], but only merges adjacent runs at index `>= min_write_merge` /
    /// `>= min_key_merge` so open savepoint boundaries remain intact for O(1) rollback truncation.
    pub(crate) fn spill_above(
        &mut self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
        min_write_merge: usize,
        min_key_merge: usize,
    ) -> Result<()> {
        self.spill_no_compact(writes, own_keys)?;
        // Compaction of old runs is an optimization after the new runs are safely persisted;
        // ignore transient I/O errors during merge rather than failing after writes were cleared.
        self.compact_above(min_write_merge, min_key_merge);
        Ok(())
    }

    /// Spills `writes` and `own_keys` to private sorted runs on disk without compacting any
    /// existing runs, so a caller spilling multiple savepoint levels can safely `truncate_to` on
    /// error without having modified runs below the original watermark.
    pub(crate) fn spill_no_compact(
        &mut self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
    ) -> Result<()> {
        let write_run = if !writes.is_empty() {
            let file = self.alloc_name();
            Some(SpillRun::write_from_iter(
                self.pool.vfs().as_ref(),
                file,
                writes.iter().map(|(&(t, id), op)| Ok((t, id, op))),
            )?)
        } else {
            None
        };

        let key_run = if !own_keys.is_empty() {
            let mut entries: Vec<(TableId, &Key, u32, RowId)> = Vec::new();
            for (&t, map) in own_keys.iter() {
                for (k, &(cnt, id)) in map {
                    entries.push((t, k, cnt, id));
                }
            }
            if !entries.is_empty() {
                entries.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
                let file = self.alloc_name();
                match KeySpillRun::write_from_sorted(
                    self.pool.vfs().as_ref(),
                    file,
                    entries.into_iter().map(Ok),
                ) {
                    Ok(run) => Some(run),
                    Err(e) => {
                        if let Some(wr) = write_run {
                            self.pool.forget_named(&wr.file);
                            let _ = self.pool.vfs().remove(&wr.file);
                        }
                        return Err(e);
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        if let Some(run) = write_run {
            self.tables.extend(run.tables.iter().copied());
            writes.clear();
            self.runs.push(run);
        }
        if let Some(run) = key_run {
            own_keys.clear();
            self.key_runs.push(run);
        } else if !own_keys.is_empty() {
            own_keys.clear();
        }
        Ok(())
    }

    fn merge_write_runs_above(&mut self, min_idx: usize) -> Result<()> {
        if self.runs.len().saturating_sub(min_idx) < 2 {
            return Ok(());
        }
        // Pick the adjacent pair with smallest combined size so recency order is preserved and
        // total compaction I/O stays O(N log N) instead of O(N^2).
        let idx = (min_idx..self.runs.len() - 1)
            .min_by_key(|&i| self.runs[i].bytes.saturating_add(self.runs[i + 1].bytes))
            .expect("at least two runs above min_idx");
        let empty = BTreeMap::new();
        let file = self.alloc_name();
        let merged = {
            let mut iter = MergedWriteIter::new(&self.pool, &self.runs[idx..=idx + 1], &empty)?;
            let mut items = std::iter::from_fn(move || iter.next_entry().transpose());
            SpillRun::write_from_iter(self.pool.vfs().as_ref(), file, &mut items)?
        };
        let old1 = self.runs.remove(idx + 1);
        let old0 = std::mem::replace(&mut self.runs[idx], merged);
        self.pool.forget_named(&old0.file);
        self.pool.forget_named(&old1.file);
        let _ = self.pool.vfs().remove(&old0.file);
        let _ = self.pool.vfs().remove(&old1.file);
        Ok(())
    }

    fn merge_key_runs_above(&mut self, min_idx: usize) -> Result<()> {
        if self.key_runs.len().saturating_sub(min_idx) < 2 {
            return Ok(());
        }
        let pair_idx = (min_idx..self.key_runs.len() - 1)
            .min_by_key(|&i| {
                self.key_runs[i]
                    .bytes
                    .saturating_add(self.key_runs[i + 1].bytes)
            })
            .expect("at least two key runs above min_idx");
        let file = self.alloc_name();
        let merged = {
            let pair = &self.key_runs[pair_idx..=pair_idx + 1];
            let mut cursors: Vec<KeySpillCursor<'_>> = Vec::with_capacity(pair.len());
            type KeyHeapItem = Reverse<(TableId, Key, Reverse<usize>, u32, RowId)>;
            let mut heap: BinaryHeap<KeyHeapItem> = BinaryHeap::with_capacity(pair.len());
            for (idx, r) in pair.iter().enumerate() {
                let mut c = r.cursor(&self.pool);
                if let Some((t, k, cnt, id)) = c.next_item()? {
                    heap.push(Reverse((t, k, Reverse(idx), cnt, id)));
                }
                cursors.push(c);
            }
            let mut items = std::iter::from_fn(|| -> Option<Result<(TableId, Key, u32, RowId)>> {
                let Reverse((t, k, Reverse(idx), cnt, id)) = heap.pop()?;
                match cursors[idx].next_item() {
                    Ok(Some((nt, nk, ncnt, nid))) => {
                        heap.push(Reverse((nt, nk, Reverse(idx), ncnt, nid)));
                    }
                    Ok(None) => {}
                    Err(e) => return Some(Err(e)),
                }
                // Keep newest entry on duplicate `(t, k)`.
                while let Some(Reverse((pt, pk, _, _, _))) = heap.peek() {
                    if (*pt, pk) != (t, &k) {
                        break;
                    }
                    let Reverse((_, _, Reverse(didx), _, _)) = heap.pop().expect("peeked");
                    match cursors[didx].next_item() {
                        Ok(Some((nt, nk, ncnt, nid))) => {
                            heap.push(Reverse((nt, nk, Reverse(didx), ncnt, nid)));
                        }
                        Ok(None) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                Some(Ok((t, k, cnt, id)))
            });
            KeySpillRun::write_from_sorted(self.pool.vfs().as_ref(), file, &mut items)?
        };
        let old1 = self.key_runs.remove(pair_idx + 1);
        let old0 = std::mem::replace(&mut self.key_runs[pair_idx], merged);
        self.pool.forget_named(&old0.file);
        self.pool.forget_named(&old1.file);
        let _ = self.pool.vfs().remove(&old0.file);
        let _ = self.pool.vfs().remove(&old1.file);
        Ok(())
    }

    /// Looks up `(t, id)` across private spill runs, newest first.
    pub(crate) fn get_write(&self, t: TableId, id: RowId) -> Result<Option<WriteOp>> {
        for run in self.runs.iter().rev() {
            if let Some(op) = run.get(&self.pool, t, id)? {
                return Ok(Some(op));
            }
        }
        Ok(None)
    }

    /// Looks up `(t, key)` across spilled key runs, newest first.
    pub(crate) fn get_own_key(&self, t: TableId, key: &Key) -> Result<Option<(u32, RowId)>> {
        for run in self.key_runs.iter().rev() {
            if let Some(found) = run.get(&self.pool, t, key)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Materializes all live spilled writes and `own_keys` back into `writes` and `own_keys`
    /// (filtering out `WriteOp::Cancelled` and count-0 key tombstones) and returns the recomputed
    /// `writes_bytes` estimate. If the materialized size exceeds `max_bytes`, returns
    /// `Error::TransactionTooLarge` without mutating `writes` or `own_keys`.
    pub(crate) fn materialize_into(
        &self,
        writes: &mut BTreeMap<(TableId, RowId), WriteOp>,
        own_keys: &mut FxMap<TableId, FxMap<Key, (u32, RowId)>>,
        max_bytes: usize,
    ) -> Result<usize> {
        let mut merged_writes = BTreeMap::new();
        let mut writes_bytes: usize = 31;
        {
            let mut iter = self.merged_iter(writes)?;
            while let Some((t, id, op)) = iter.next_entry()? {
                if !matches!(op, WriteOp::Cancelled) {
                    writes_bytes = writes_bytes
                        .saturating_add(super::super::write::estimate_write_op_bytes(&op));
                    if writes_bytes > max_bytes {
                        return Err(Error::TransactionTooLarge { size: writes_bytes });
                    }
                    merged_writes.insert((t, id), op);
                }
            }
        }
        let mut merged_keys: FxMap<TableId, FxMap<Key, (u32, RowId)>> = FxMap::new();
        for run in &self.key_runs {
            let mut cursor = run.cursor(&self.pool);
            while let Some((t, key, cnt, rid)) = cursor.next_item()? {
                if cnt == 0 {
                    if let Some(map) = merged_keys.get_mut(&t) {
                        map.remove(&key);
                        if map.is_empty() {
                            merged_keys.remove(&t);
                        }
                    }
                } else {
                    merged_keys.entry(t).or_default().insert(key, (cnt, rid));
                }
            }
        }
        for (t, map) in own_keys.iter() {
            for (key, &(cnt, rid)) in map {
                if cnt == 0 {
                    if let Some(m) = merged_keys.get_mut(t) {
                        m.remove(key);
                        if m.is_empty() {
                            merged_keys.remove(t);
                        }
                    }
                } else {
                    merged_keys
                        .entry(*t)
                        .or_default()
                        .insert(key.clone(), (cnt, rid));
                }
            }
        }
        *writes = merged_writes;
        *own_keys = merged_keys;
        Ok(writes_bytes)
    }

    /// Returns a streaming merged iterator over `mem` and all spilled runs in strict ascending
    /// `(TableId, RowId)` order, keeping the newest version of each row.
    pub(crate) fn merged_iter<'a>(
        &'a self,
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Result<MergedWriteIter<'a>> {
        MergedWriteIter::new(&self.pool, &self.runs, mem)
    }

    /// Returns a streaming merged iterator scoped to table `table` in strict ascending `RowId`
    /// order, seeking directly to `table`'s blocks in each spill run (`docs/internals/mvcc-and-transactions.md`).
    pub(crate) fn table_merged_iter<'a>(
        &'a self,
        table: TableId,
        mem: &'a BTreeMap<(TableId, RowId), WriteOp>,
    ) -> Result<MergedWriteIter<'a>> {
        MergedWriteIter::for_table(&self.pool, &self.runs, mem, table)
    }
}
