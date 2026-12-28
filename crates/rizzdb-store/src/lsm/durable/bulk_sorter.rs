//! External bulk key sorting and parallel encoder-pool channels for [`LsmAuthority`] bulk loads.

use rizzdb_core::{Error, Result, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_lsm::Tree;

use crate::authority::ManifestMutex;

use super::LsmAuthority;

/// Upper bound on simultaneous open spill runs during external-merge primary-key sorting.
const MAX_BULK_KEY_SPILL_FANIN: usize = 16;

/// Heap item for k-way merge over sorted primary-key `Tree::Index(pk_id)` spill runs.
#[derive(Eq, PartialEq)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct SpillMergeItem {
    key: Vec<u8>,
    owner: u64,
    run_idx: usize,
}

impl Ord for SpillMergeItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key
            .cmp(&other.key)
            .then_with(|| self.run_idx.cmp(&other.run_idx))
    }
}

impl PartialOrd for SpillMergeItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Bounded-memory primary-key sorter for [`LsmAuthority::bulk_load_write`].
///
/// Accumulates `(Key, RowSeq)` pairs up to `key_buf_cap` bytes; when exceeded, sorts the buffer,
/// checks intra-chunk duplicates, and spills a sorted `Tree::Index(pk_id)` run to disk (entries
/// encoded as `enc(pk) || seq_be_8 -> seq_le_8`), compacting older spill runs whenever fan-in
/// reaches the adaptive memory/FD ceiling so peak RAM and open file descriptors remain strictly
/// bounded even for multi-gigabyte streams with megabyte-scale keys.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(super) struct BulkKeySorter<'a> {
    vfs: &'a dyn rizzdb_log::Vfs,
    table_id: rizzdb_core::TableId,
    pk_tree: Option<Tree>,
    slot_count: u32,
    load_ts: Timestamp,
    keys_opts: rizzdb_lsm::RunOptions,
    target_run_bytes: u64,
    key_buf_cap: usize,
    manifest: &'a ManifestMutex,
    retire_queue: &'a rizzdb_log::checkpoint::RetireQueue,
    spill_files: &'a mut Vec<FileId>,
    cancel: Option<&'a dyn Fn() -> Result<()>>,
    keys: Vec<(rizzdb_core::Key, u64)>,
    keys_bytes: usize,
    max_entry_bytes: usize,
    strictly_ascending: bool,
    spill_runs: Vec<rizzdb_log::manifest::RunRef>,
    /// Direct-streamed runs written while keys arrive in strictly ascending order across buffers.
    streamed_runs: Vec<rizzdb_log::manifest::RunRef>,
    streamed_files: Vec<FileId>,
    streamed_writer: Option<rizzdb_lsm::RunWriter>,
    last_streamed_key: Option<rizzdb_core::Key>,
}

impl<'a> BulkKeySorter<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        vfs: &'a dyn rizzdb_log::Vfs,
        table_id: rizzdb_core::TableId,
        pk_tree: Option<Tree>,
        slot_count: u32,
        load_ts: Timestamp,
        keys_opts: rizzdb_lsm::RunOptions,
        target_run_bytes: u64,
        key_buf_cap: usize,
        manifest: &'a ManifestMutex,
        retire_queue: &'a rizzdb_log::checkpoint::RetireQueue,
        spill_files: &'a mut Vec<FileId>,
        cancel: Option<&'a dyn Fn() -> Result<()>>,
    ) -> Self {
        Self {
            vfs,
            table_id,
            pk_tree,
            slot_count,
            load_ts,
            keys_opts,
            target_run_bytes,
            key_buf_cap,
            manifest,
            retire_queue,
            spill_files,
            cancel,
            keys: Vec::new(),
            keys_bytes: 0,
            max_entry_bytes: 0,
            strictly_ascending: true,
            spill_runs: Vec::new(),
            streamed_runs: Vec::new(),
            streamed_files: Vec::new(),
            streamed_writer: None,
            last_streamed_key: None,
        }
    }

    pub(super) fn check_cancel(&self) -> Result<()> {
        if let Some(check) = self.cancel {
            check()?;
        }
        Ok(())
    }

    pub(super) fn adaptive_fanin(&self) -> usize {
        let per_cursor = self.max_entry_bytes.max(4096);
        (self.key_buf_cap / per_cursor).clamp(2, MAX_BULK_KEY_SPILL_FANIN)
    }

    pub(super) fn push(&mut self, key: rizzdb_core::Key, seq: u64) -> Result<()> {
        const KEY_HEAP_OVERHEAD: usize = 32;
        let entry_bytes = key
            .as_bytes()
            .len()
            .saturating_add(std::mem::size_of::<(rizzdb_core::Key, u64)>())
            .saturating_add(KEY_HEAP_OVERHEAD);
        if entry_bytes > self.max_entry_bytes {
            self.max_entry_bytes = entry_bytes;
        }
        if self.strictly_ascending
            && let Some((prev, _)) = self.keys.last()
            && key <= *prev
        {
            self.strictly_ascending = false;
        }
        self.keys.push((key, seq));
        self.keys_bytes = self.keys_bytes.saturating_add(entry_bytes);
        if self.keys_bytes >= self.key_buf_cap {
            self.spill_buffer()?;
        }
        Ok(())
    }

    pub(super) fn can_stream_directly(&self) -> bool {
        self.spill_runs.is_empty()
            && self.strictly_ascending
            && self.keys.first().is_some_and(|(first, _)| {
                self.last_streamed_key
                    .as_ref()
                    .is_none_or(|prev| first > prev)
            })
    }

    pub(super) fn demote_streamed_to_spills(&mut self) -> Result<()> {
        if let Some(w) = self.streamed_writer.take() {
            self.streamed_runs.push(w.finish_unsynced()?);
        }
        if !self.streamed_runs.is_empty() {
            self.spill_runs.append(&mut self.streamed_runs);
        }
        // `streamed_files` were already registered in `self.spill_files`, so cleanup and
        // compaction ownership transfers seamlessly without duplicates.
        self.streamed_files.clear();
        self.last_streamed_key = None;
        Ok(())
    }

    pub(super) fn stream_keys_directly(&mut self) -> Result<()> {
        let pk_tree = self.pk_tree.expect("keyed table has primary_key_index");
        self.check_cancel()?;
        let cancel = self.cancel;
        let mut entry_buf = Vec::new();
        let mut last_key: Option<rizzdb_core::Key> = None;
        for (idx, (key, owner)) in self.keys.drain(..).enumerate() {
            if idx & 0x3ff == 0
                && let Some(check) = cancel
            {
                check()?;
            }
            if self.streamed_writer.is_none() {
                let id = LsmAuthority::allocate(self.manifest)?;
                self.spill_files.push(id);
                self.streamed_files.push(id);
                self.streamed_writer = Some(rizzdb_lsm::RunWriter::new(
                    self.vfs,
                    id,
                    pk_tree,
                    self.table_id,
                    self.slot_count,
                    self.keys_opts.clone(),
                )?);
            }
            let w = self.streamed_writer.as_mut().expect("created above");
            entry_buf.clear();
            entry_buf.extend_from_slice(key.as_bytes());
            entry_buf.extend_from_slice(&owner.to_be_bytes());
            w.push(&entry_buf, self.load_ts, Some(&owner.to_le_bytes()))?;
            if w.bytes() >= self.target_run_bytes {
                self.streamed_runs
                    .push(self.streamed_writer.take().expect("open").finish()?);
            }
            last_key = Some(key);
        }
        if let Some(k) = last_key {
            self.last_streamed_key = Some(k);
        }
        self.keys.shrink_to(0);
        self.keys_bytes = 0;
        self.strictly_ascending = true;
        Ok(())
    }

    pub(super) fn spill_buffer(&mut self) -> Result<()> {
        if self.keys.is_empty() {
            return Ok(());
        }
        if self.can_stream_directly() {
            return self.stream_keys_directly();
        }
        self.demote_streamed_to_spills()?;

        let pk_tree = self.pk_tree.expect("keyed table has primary_key_index");
        self.check_cancel()?;
        if !self.strictly_ascending {
            self.keys.sort_unstable();
            if self.keys.windows(2).any(|w| w[0].0 == w[1].0) {
                return Err(Error::DuplicateKey {
                    table: self.table_id,
                });
            }
        }
        let id = LsmAuthority::allocate(self.manifest)?;
        self.spill_files.push(id);
        let mut writer = rizzdb_lsm::RunWriter::new(
            self.vfs,
            id,
            pk_tree,
            self.table_id,
            self.slot_count,
            self.keys_opts.clone(),
        )?;
        let cancel = self.cancel;
        let mut entry_buf = Vec::new();
        for (idx, (key, owner)) in self.keys.drain(..).enumerate() {
            if idx & 0x3ff == 0
                && let Some(check) = cancel
            {
                check()?;
            }
            entry_buf.clear();
            entry_buf.extend_from_slice(key.as_bytes());
            entry_buf.extend_from_slice(&owner.to_be_bytes());
            writer.push(&entry_buf, self.load_ts, Some(&owner.to_le_bytes()))?;
        }
        let run_ref = writer.finish_unsynced()?;
        self.keys.shrink_to(0);
        self.keys_bytes = 0;
        self.strictly_ascending = true;
        self.spill_runs.push(run_ref);

        let fanin = self.adaptive_fanin();
        if self.spill_runs.len() >= fanin {
            self.compact_spill_runs()?;
        }
        Ok(())
    }

    pub(super) fn compact_spill_runs(&mut self) -> Result<()> {
        let fanin = self.adaptive_fanin();
        while self.spill_runs.len() >= fanin {
            let count = fanin.min(self.spill_runs.len());
            let inputs: Vec<_> = self.spill_runs.drain(..count).collect();
            let old_ids: Vec<FileId> = inputs.iter().map(|r| r.file.id).collect();
            let mut out_ids = Vec::new();
            let merged_res = self.merge_runs(&inputs, None, &mut out_ids);
            // Register any newly written output files before propagating an error so Drop always
            // retires them instead of leaking orphaned `.run` files on DuplicateKey or cancellation.
            self.spill_files.extend(out_ids);
            let merged = merged_res?;
            // Immediately retire superseded intermediate spill files to keep disk usage bounded.
            self.spill_files.retain(|id| !old_ids.contains(id));
            self.retire_queue.retire_all(
                old_ids
                    .into_iter()
                    .map(|id| (id, rizzdb_log::files::FileKind::Run)),
            );
            self.spill_runs.extend(merged);
        }
        Ok(())
    }

    pub(super) fn merge_runs(
        &self,
        inputs: &[rizzdb_log::manifest::RunRef],
        split_target: Option<u64>,
        out_files: &mut Vec<FileId>,
    ) -> Result<Vec<rizzdb_log::manifest::RunRef>> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;

        let pk_tree = self.pk_tree.expect("keyed table has primary_key_index");
        let sync_out = split_target.is_some();
        let mut cursors = Vec::with_capacity(inputs.len());
        let mut heap: BinaryHeap<Reverse<SpillMergeItem>> = BinaryHeap::with_capacity(inputs.len());
        for (run_idx, r) in inputs.iter().enumerate() {
            self.check_cancel()?;
            let handle = std::sync::Arc::new(rizzdb_lsm::RunHandle::open(
                self.vfs,
                r,
                pk_tree,
                self.table_id,
            )?);
            let cursor = rizzdb_lsm::RunCursor::seek_isolated(handle, rizzdb_lsm::Seek::First)?;
            if let Some(entry) = cursor.entry() {
                let owner = match entry.value() {
                    Some(rizzdb_lsm::RunValue::Owner(o)) => *o,
                    other => {
                        return Err(Error::StorageCorrupted {
                            file: format!("table-{}-spill", self.table_id.get()),
                            offset: 0,
                            reason: format!("unexpected key spill value: {other:?}"),
                        });
                    }
                };
                heap.push(Reverse(SpillMergeItem {
                    key: entry.key.to_vec(),
                    owner,
                    run_idx,
                }));
            }
            cursors.push(cursor);
        }

        let mut out_runs = Vec::new();
        let mut writer: Option<rizzdb_lsm::RunWriter> = None;
        let mut prev_prefix: Option<Vec<u8>> = None;
        let mut emitted = 0u64;

        while let Some(Reverse(item)) = heap.pop() {
            if emitted & 0x3ff == 0 {
                self.check_cancel()?;
            }
            emitted += 1;
            let prefix = &item.key[..item.key.len().saturating_sub(8)];
            if prev_prefix.as_deref() == Some(prefix) {
                return Err(Error::DuplicateKey {
                    table: self.table_id,
                });
            }
            if writer.is_none() {
                let id = LsmAuthority::allocate(self.manifest)?;
                out_files.push(id);
                writer = Some(rizzdb_lsm::RunWriter::new(
                    self.vfs,
                    id,
                    pk_tree,
                    self.table_id,
                    self.slot_count,
                    self.keys_opts.clone(),
                )?);
            }
            let w = writer.as_mut().expect("created above");
            w.push(&item.key, self.load_ts, Some(&item.owner.to_le_bytes()))?;
            if let Some(limit) = split_target
                && w.bytes() >= limit
            {
                let finished = writer.take().expect("open");
                out_runs.push(if sync_out {
                    finished.finish()?
                } else {
                    finished.finish_unsynced()?
                });
            }
            let mut p = item.key;
            p.truncate(p.len().saturating_sub(8));
            prev_prefix = Some(p);

            let cursor = &mut cursors[item.run_idx];
            cursor.advance()?;
            if let Some(entry) = cursor.entry() {
                let owner = match entry.value() {
                    Some(rizzdb_lsm::RunValue::Owner(o)) => *o,
                    other => {
                        return Err(Error::StorageCorrupted {
                            file: format!("table-{}-spill", self.table_id.get()),
                            offset: 0,
                            reason: format!("unexpected key spill value: {other:?}"),
                        });
                    }
                };
                heap.push(Reverse(SpillMergeItem {
                    key: entry.key.to_vec(),
                    owner,
                    run_idx: item.run_idx,
                }));
            }
        }
        if let Some(w) = writer {
            out_runs.push(if sync_out {
                w.finish()?
            } else {
                w.finish_unsynced()?
            });
        }
        Ok(out_runs)
    }

    pub(super) fn finish(
        mut self,
        final_files: &mut Vec<FileId>,
    ) -> Result<Vec<rizzdb_log::manifest::RunRef>> {
        let Some(pk_tree) = self.pk_tree else {
            return Ok(Vec::new());
        };
        if self.spill_runs.is_empty()
            && (!self.streamed_runs.is_empty() || self.streamed_writer.is_some())
        {
            if self.keys.is_empty() || self.can_stream_directly() {
                if !self.keys.is_empty() {
                    self.stream_keys_directly()?;
                }
                if let Some(w) = self.streamed_writer.take() {
                    self.streamed_runs.push(w.finish()?);
                }
                let streamed_ids = std::mem::take(&mut self.streamed_files);
                self.spill_files.retain(|id| !streamed_ids.contains(id));
                final_files.extend(streamed_ids);
                return Ok(self.streamed_runs);
            }
            self.demote_streamed_to_spills()?;
        }

        if self.spill_runs.is_empty() {
            self.check_cancel()?;
            if !self.strictly_ascending {
                self.keys.sort_unstable();
                if self.keys.windows(2).any(|w| w[0].0 == w[1].0) {
                    return Err(Error::DuplicateKey {
                        table: self.table_id,
                    });
                }
            }
            let cancel = self.cancel;
            let mut key_runs = Vec::new();
            let mut key_writer: Option<rizzdb_lsm::RunWriter> = None;
            let mut entry_buf = Vec::new();
            for (idx, (key, owner)) in self.keys.into_iter().enumerate() {
                if idx & 0xfff == 0
                    && let Some(check) = cancel
                {
                    check()?;
                }
                if key_writer.is_none() {
                    let id = LsmAuthority::allocate(self.manifest)?;
                    final_files.push(id);
                    key_writer = Some(rizzdb_lsm::RunWriter::new(
                        self.vfs,
                        id,
                        pk_tree,
                        self.table_id,
                        self.slot_count,
                        self.keys_opts.clone(),
                    )?);
                }
                let w = key_writer.as_mut().expect("created above");
                entry_buf.clear();
                entry_buf.extend_from_slice(key.as_bytes());
                entry_buf.extend_from_slice(&owner.to_be_bytes());
                w.push(&entry_buf, self.load_ts, Some(&owner.to_le_bytes()))?;
                if w.bytes() >= self.target_run_bytes {
                    key_runs.push(key_writer.take().expect("open").finish()?);
                }
            }
            if let Some(w) = key_writer {
                key_runs.push(w.finish()?);
            }
            return Ok(key_runs);
        }

        if !self.keys.is_empty() {
            self.spill_buffer()?;
        }
        self.compact_spill_runs()?;
        let inputs = std::mem::take(&mut self.spill_runs);
        self.merge_runs(&inputs, Some(self.target_run_bytes), final_files)
    }
}

/// Narrow worker-pool hook used by [`LsmAuthority::bulk_load_write`] to encode columnar row
/// groups on background threads without depending on `rizzdb-txn`'s executor.
pub trait BulkEncoderPool {
    /// Background workers available to run in parallel with the caller (`0` = inline).
    fn concurrent_workers(&self) -> usize;

    /// Schedules a single-shot encoding closure for `table`.
    fn spawn_once(&self, table: rizzdb_core::TableId, task: Box<dyn FnOnce() + Send>);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TryRecv {
    Empty,
    Closed,
}

enum OneShotSlot<T> {
    Empty,
    Full(T),
    Closed,
}

struct OneShot<T> {
    // lock: leaf (one-shot result slot)
    slot: rizzdb_sync::sync::EngineMutex<OneShotSlot<T>>,
    filled: rizzdb_sync::sync::EngineCondvar,
}

pub(super) struct OneShotSender<T>(std::sync::Arc<OneShot<T>>);
pub(super) struct OneShotReceiver<T>(std::sync::Arc<OneShot<T>>);

pub(super) fn one_shot<T>() -> (OneShotSender<T>, OneShotReceiver<T>) {
    let shared = std::sync::Arc::new(OneShot {
        slot: rizzdb_sync::sync::EngineMutex::new(OneShotSlot::Empty),
        filled: rizzdb_sync::sync::EngineCondvar::new(),
    });
    (
        OneShotSender(std::sync::Arc::clone(&shared)),
        OneShotReceiver(shared),
    )
}

impl<T> OneShotSender<T> {
    pub(super) fn send(&self, value: T) {
        *rizzdb_sync::sync::engine_lock(&self.0.slot) = OneShotSlot::Full(value);
        self.0.filled.notify_all();
    }
}

impl<T> Drop for OneShotSender<T> {
    fn drop(&mut self) {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        if matches!(*slot, OneShotSlot::Empty) {
            *slot = OneShotSlot::Closed;
            drop(slot);
            self.0.filled.notify_all();
        }
    }
}

impl<T> OneShotReceiver<T> {
    pub(super) fn recv(&self) -> Option<T> {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        loop {
            match std::mem::replace(&mut *slot, OneShotSlot::Closed) {
                OneShotSlot::Full(value) => return Some(value),
                OneShotSlot::Closed => return None,
                OneShotSlot::Empty => {
                    *slot = OneShotSlot::Empty;
                    slot = self
                        .0
                        .filled
                        .wait(slot)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }

    pub(super) fn try_recv(&self) -> std::result::Result<T, TryRecv> {
        let mut slot = rizzdb_sync::sync::engine_lock(&self.0.slot);
        match std::mem::replace(&mut *slot, OneShotSlot::Closed) {
            OneShotSlot::Full(value) => Ok(value),
            OneShotSlot::Closed => Err(TryRecv::Closed),
            OneShotSlot::Empty => {
                *slot = OneShotSlot::Empty;
                Err(TryRecv::Empty)
            }
        }
    }
}
