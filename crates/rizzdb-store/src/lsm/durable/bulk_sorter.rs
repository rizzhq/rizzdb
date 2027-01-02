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

/// Generation-tiered spill run for `O(N log_F N)` external primary-key merge sorting.
struct TieredSpillRun {
    tier: u8,
    run: rizzdb_log::manifest::RunRef,
}

/// Bounded-memory primary-key sorter for [`LsmAuthority::bulk_load_write`].
///
/// Accumulates `(Key, RowSeq)` pairs up to `key_buf_cap` bytes; when exceeded, sorts the buffer,
/// checks intra-chunk duplicates, and spills a sorted `Tree::Index(pk_id)` run to disk (entries
/// encoded as `enc(pk) || seq_be_8 -> seq_le_8`), compacting full generations in `O(N log_F N)`
/// tiers through the shared [`rizzdb_lsm::RunFiles`] (`FilePool`) and [`rizzdb_lsm::BlockCache`]
/// so peak RAM, write amplification, and open file descriptors remain strictly bounded even for
/// multi-gigabyte out-of-order key streams.
pub(super) struct BulkKeySorter<'a> {
    vfs: &'a dyn rizzdb_log::Vfs,
    files: std::sync::Arc<rizzdb_lsm::RunFiles>,
    cache: std::sync::Arc<rizzdb_lsm::BlockCache>,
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
    spill_runs: Vec<TieredSpillRun>,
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
        files: std::sync::Arc<rizzdb_lsm::RunFiles>,
        cache: std::sync::Arc<rizzdb_lsm::BlockCache>,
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
            files,
            cache,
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

    /// Adaptive merge fan-in bounded by both `key_buf_cap` and `FilePool` FD capacity
    /// (`[2, MAX_BULK_KEY_SPILL_FANIN]`).
    pub(super) fn adaptive_fanin(&self) -> usize {
        let per_cursor = self.max_entry_bytes.max(4096);
        let mem_fanin = (self.key_buf_cap / per_cursor).clamp(2, MAX_BULK_KEY_SPILL_FANIN);
        let pool_fanin = self.files.pool().stats().capacity.max(2);
        mem_fanin.min(pool_fanin)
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
            for run in self.streamed_runs.drain(..) {
                self.spill_runs.push(TieredSpillRun { tier: 0, run });
            }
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
        self.spill_runs.push(TieredSpillRun {
            tier: 0,
            run: run_ref,
        });

        self.compact_full_tiers()?;
        Ok(())
    }

    fn merge_and_retire_batch(&mut self, batch: Vec<TieredSpillRun>, out_tier: u8) -> Result<()> {
        let inputs: Vec<rizzdb_log::manifest::RunRef> =
            batch.iter().map(|s| s.run.clone()).collect();
        let old_ids: Vec<FileId> = inputs.iter().map(|r| r.file.id).collect();
        let mut out_ids = Vec::new();
        let merged_res = self.merge_runs(&inputs, None, &mut out_ids);
        // Register any newly written output files before propagating an error so Drop always
        // retires them instead of leaking orphaned `.run` files on DuplicateKey or cancellation.
        self.spill_files.extend(out_ids);
        let merged = match merged_res {
            Ok(runs) => runs,
            Err(e) => {
                self.spill_runs.extend(batch);
                return Err(e);
            }
        };
        // Immediately retire superseded intermediate spill files to keep disk usage bounded.
        self.spill_files.retain(|id| !old_ids.contains(id));
        self.retire_queue.retire_all(
            old_ids
                .into_iter()
                .map(|id| (id, rizzdb_log::files::FileKind::Run)),
        );
        for run in merged {
            self.spill_runs.push(TieredSpillRun {
                tier: out_tier,
                run,
            });
        }
        Ok(())
    }

    /// Generation-tiered `O(N log_F N)` compaction: whenever any tier `t` accumulates `fanin`
    /// runs, merges **only those `fanin` runs of tier `t`** into one tier `t + 1` run, never
    /// re-merging a large higher-tier run with small tier-0 spills.
    pub(super) fn compact_full_tiers(&mut self) -> Result<()> {
        let fanin = self.adaptive_fanin();
        loop {
            let mut tier_counts: rizzdb_core::FxMap<u8, usize> = rizzdb_core::FxMap::new();
            for s in &self.spill_runs {
                *tier_counts.entry(s.tier).or_insert(0) += 1;
            }
            let Some(target_tier) = tier_counts
                .into_iter()
                .filter(|&(_, count)| count >= fanin)
                .map(|(tier, _)| tier)
                .min()
            else {
                break;
            };
            let mut batch = Vec::with_capacity(fanin.min(MAX_BULK_KEY_SPILL_FANIN));
            // alloc-bounded: bounded by active tiered spill count (<= fanin * log_F(N))
            let mut remaining = Vec::with_capacity(self.spill_runs.len().saturating_sub(fanin));
            for s in self.spill_runs.drain(..) {
                if s.tier == target_tier && batch.len() < fanin {
                    batch.push(s);
                } else {
                    remaining.push(s);
                }
            }
            self.spill_runs = remaining;
            self.merge_and_retire_batch(batch, target_tier.saturating_add(1))?;
        }
        Ok(())
    }

    /// Reduces `self.spill_runs.len()` to at most `fanin` before the final merge by merging the
    /// `fanin` smallest runs per pass (minimizing rewritten bytes).
    fn compact_for_final_merge(&mut self) -> Result<()> {
        let fanin = self.adaptive_fanin();
        while self.spill_runs.len() > fanin {
            self.spill_runs.sort_by_key(|s| s.run.file.len);
            let batch: Vec<TieredSpillRun> = self.spill_runs.drain(..fanin).collect();
            let next_tier = batch
                .iter()
                .map(|s| s.tier)
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            self.merge_and_retire_batch(batch, next_tier)?;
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
            let handle = std::sync::Arc::new(
                rizzdb_lsm::RunHandle::open(self.vfs, r, pk_tree, self.table_id)?
                    .with_cache(std::sync::Arc::clone(&self.cache))
                    .with_files(std::sync::Arc::clone(&self.files)),
            );
            let cursor = rizzdb_lsm::RunCursor::seek_isolated(handle, rizzdb_lsm::Seek::First)?;
            if let Some(entry) = cursor.entry() {
                let owner = match entry.value() {
                    Some(rizzdb_lsm::RunValue::Owner(o)) => *o,
                    other => {
                        return Err(Error::storage_corrupted(
                            format!("table-{}-spill", self.table_id.get()),
                            0,
                            format!("unexpected key spill value: {other:?}"),
                        ));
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
                        return Err(Error::storage_corrupted(
                            format!("table-{}-spill", self.table_id.get()),
                            0,
                            format!("unexpected key spill value: {other:?}"),
                        ));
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
        self.compact_full_tiers()?;
        self.compact_for_final_merge()?;
        let inputs: Vec<rizzdb_log::manifest::RunRef> =
            self.spill_runs.drain(..).map(|s| s.run).collect();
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
    slot: rizzdb_sync::locks::RankedEngineMutex<OneShotSlot<T>, { rizzdb_sync::locks::rank::LEAF }>,
    filled: rizzdb_sync::sync::EngineCondvar,
}

pub(super) struct OneShotSender<T>(std::sync::Arc<OneShot<T>>);
pub(super) struct OneShotReceiver<T>(std::sync::Arc<OneShot<T>>);

pub(super) fn one_shot<T>() -> (OneShotSender<T>, OneShotReceiver<T>) {
    let shared = std::sync::Arc::new(OneShot {
        slot: rizzdb_sync::locks::RankedEngineMutex::new(OneShotSlot::Empty),
        filled: rizzdb_sync::sync::EngineCondvar::new(),
    });
    (
        OneShotSender(std::sync::Arc::clone(&shared)),
        OneShotReceiver(shared),
    )
}

impl<T> OneShotSender<T> {
    pub(super) fn send(&self, value: T) {
        *self.0.slot.lock() = OneShotSlot::Full(value);
        self.0.filled.notify_all();
    }
}

impl<T> Drop for OneShotSender<T> {
    fn drop(&mut self) {
        let mut slot = self.0.slot.lock();
        if matches!(*slot, OneShotSlot::Empty) {
            *slot = OneShotSlot::Closed;
            drop(slot);
            self.0.filled.notify_all();
        }
    }
}

impl<T> OneShotReceiver<T> {
    pub(super) fn recv(&self) -> Option<T> {
        let mut slot = self.0.slot.lock();
        loop {
            match std::mem::replace(&mut *slot, OneShotSlot::Closed) {
                OneShotSlot::Full(value) => return Some(value),
                OneShotSlot::Closed => return None,
                OneShotSlot::Empty => {
                    *slot = OneShotSlot::Empty;
                    slot = slot.wait(&self.0.filled);
                }
            }
        }
    }

    pub(super) fn try_recv(&self) -> std::result::Result<T, TryRecv> {
        let mut slot = self.0.slot.lock();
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rizzdb_core::{IndexId, Key, MemoryClass, MemoryManager, TableId, Timestamp};
    use rizzdb_log::checkpoint::{Checkpointer, RetireQueue};
    use rizzdb_log::files::{FileId, FileRef};
    use rizzdb_log::manifest::{ManifestV2, SystemEntry};
    use rizzdb_log::{FilePool, SimVfs, Vfs};
    use rizzdb_lsm::{BlockCache, RunCursor, RunFiles, RunHandle, RunOptions, Seek, Tree};

    use super::*;

    #[test]
    fn bulk_key_sorter_uses_tiered_compaction_and_respects_file_pool_cap() {
        let vfs = Arc::new(SimVfs::new(42));
        let vfs_dyn: Arc<dyn Vfs> = vfs.clone();
        let memory = MemoryManager::new(16 * 1024 * 1024);
        let pool = Arc::new(FilePool::new(Arc::clone(&vfs_dyn), 4));
        let blobs: Arc<dyn rizzdb_core::BlobReader> = Arc::new(
            rizzdb_log::blob::VfsBlobReader::with_pool(Arc::clone(&pool), Arc::clone(&memory)),
        );
        let files = Arc::new(RunFiles::with_pool(Arc::clone(&pool), blobs));
        let cache = Arc::new(BlockCache::new(
            1024 * 1024,
            memory.slot(MemoryClass::Cache),
        ));
        let empty_manifest = ManifestV2 {
            n: 0,
            checkpoint_ts: Timestamp::ZERO,
            next_file_id: FileId(2),
            system: SystemEntry {
                replay_from: Timestamp::ZERO,
                file: Some(FileRef {
                    id: FileId(1),
                    len: 0,
                    footer_crc: 0,
                }),
            },
            tables: BTreeMap::new(),
            derived: BTreeMap::new(),
            index_segments: BTreeMap::new(),
            blobs: BTreeMap::new(),
        };
        let manifest: ManifestMutex = rizzdb_sync::locks::RankedEngineMutex::new(
            Checkpointer::recovered(Arc::clone(&vfs_dyn), empty_manifest, &[]),
        );
        let retire = RetireQueue::default();
        let mut spill_files = Vec::new();
        let mut final_files = Vec::new();

        // Small key_buf_cap (4 KiB) forces ~20 out-of-order spills with fanin clamped to 4 by
        // FilePool capacity (4), exercising multi-tier generation compaction.
        let pk_tree = Tree::Index(IndexId::new(1));
        let mut sorter = BulkKeySorter::new(
            vfs.as_ref(),
            Arc::clone(&files),
            Arc::clone(&cache),
            TableId::new(1),
            Some(pk_tree),
            1,
            Timestamp::new(1),
            RunOptions::default(),
            64 * 1024,
            4096,
            &manifest,
            &retire,
            &mut spill_files,
            None,
        );
        assert!(sorter.adaptive_fanin() <= 4);

        let n = 1000u64;
        for i in (0..n).rev() {
            let key = Key::from_bytes(&i.to_be_bytes());
            sorter.push(key, i).expect("push");
            assert!(
                pool.stats().open <= 4,
                "FilePool open FDs {} exceeded capacity 4",
                pool.stats().open
            );
        }
        // Tiered compaction must promote runs beyond tier 0 without collapsing into a single
        // quadratic head run on every spill.
        assert!(
            sorter.spill_runs.iter().any(|s| s.tier >= 1),
            "expected generation-tiered spill promotion"
        );
        let runs = sorter.finish(&mut final_files).expect("finish");
        assert!(pool.stats().open <= 4);
        assert!(!runs.is_empty());

        // Verify exact sorted order across all emitted keys.
        let mut seen = 0u64;
        for r in &runs {
            let handle = Arc::new(
                RunHandle::open(vfs.as_ref(), r, pk_tree, TableId::new(1))
                    .expect("open")
                    .with_cache(Arc::clone(&cache))
                    .with_files(Arc::clone(&files)),
            );
            let mut cursor = RunCursor::seek_isolated(handle, Seek::First).expect("seek");
            while let Some(e) = cursor.entry() {
                let got_key = u64::from_be_bytes(e.key[..8].try_into().expect("8-byte key"));
                assert_eq!(got_key, seen);
                seen += 1;
                cursor.advance().expect("advance");
            }
        }
        assert_eq!(seen, n);
    }
}
