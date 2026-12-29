//! Point lookups, prefix probes, and multi-run sorted key/column fetches.

use std::sync::Arc;

use rizzdb_core::{Column, Result, Timestamp};

use super::super::{Block, GroupDir, Index, RunHandle, RunValue, Seek, Tree};
use super::PARALLEL_BLOCK_WINDOW;
use super::search::{Touched, sparse_row};
#[cfg(doc)]
use crate::bloom::key_hash;
use crate::key::row_sequence;

impl RunHandle {
    /// The newest entry of `key` with `ts ≤ at`: `None` = no entry in this run, `Some((t,
    /// None))` = a tombstone, `Some((t, Some(v)))` = a put. Filter and key range first, then
    /// the index search in place and one block. `hash` is [`key_hash`]`(key)`.
    pub fn get(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
    ) -> Result<Option<(Timestamp, Option<RunValue>)>> {
        self.get_as(key, hash, at, true, None)
    }

    /// [`RunHandle::get`] without the entry's timestamp: a clean format-2 group with `max_ts ≤ at`
    /// then reads no timestamps (the row-tree point reads of `TableReader::get` and `get_by_key`,
    /// which drop the timestamp). `Some(None)` is a tombstone, `Some(Some(v))` a put.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::get`].
    pub fn get_value(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
    ) -> Result<Option<Option<RunValue>>> {
        Ok(self.get_as(key, hash, at, false, None)?.map(|(_, v)| v))
    }

    /// Like [`RunHandle::get_value`], but decodes only the requested column `slots`: a format-2
    /// (column-primary) run reads only those slot chunks, and a format-1 (row-primary) block
    /// decodes only those slots into a [`sparse_row`] without allocating unused columns.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::get`].
    pub fn get_value_projected(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
        slots: &[usize],
    ) -> Result<Option<Option<RunValue>>> {
        Ok(self
            .get_as(key, hash, at, false, Some(slots))?
            .map(|(_, v)| v))
    }

    fn get_as(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
        need_ts: bool,
        slots: Option<&[usize]>,
    ) -> Result<Option<(Timestamp, Option<RunValue>)>> {
        if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
            return Ok(None);
        }
        let filter = self.load_filter_as(true)?;
        let passed = filter.may_contain(hash);
        if let Some(cache) = &self.cache {
            cache.count_filter_probe(passed);
        }
        if !passed {
            return Ok(None);
        }
        let index = self.load_index()?;
        let seek = Seek::At(key, at);
        let before = seek.before();
        let found = match index.search(&before) {
            None => None,
            Some(g) if self.grouped() => {
                let dir = self.load_dir_with_index(true, Some(&index))?;
                let s = row_sequence(key).ok_or_else(|| {
                    self.corrupt_at(
                        index.entry(g).offset,
                        format!("row key length {} != 8", key.len()),
                    )
                })?;
                let mut t = Touched::new(self, &index, &dir, g, 1, true);
                match t.find(s, at, need_ts)? {
                    Some((i, ts)) => Some((ts, t.value(i, slots)?)),
                    None => None,
                }
            }
            Some(b) => {
                let block = self.block_with(b, &index)?;
                let i = block.search(&before);
                if i < block.len() && block.key(i) == key {
                    let offset = index.entry(b).offset;
                    let value = match slots {
                        None => block
                            .build_row(i)
                            .map_err(|r| self.decode_err_at(offset, r))?,
                        Some(slots) => block
                            .value_columns_with_blobs(i, slots, self.blobs.as_deref())
                            .map_err(|r| self.decode_err_at(offset, r))?
                            .map(|v| RunValue::Row(sparse_row(slots, v))),
                    };
                    Some((block.ts(i), value))
                } else {
                    None
                }
            }
        };
        if found.is_none()
            && let Some(cache) = &self.cache
        {
            cache.count_filter_false_positive();
        }
        Ok(found)
    }

    /// Probes an index run (`Tree::Index(_)`: `tuple ‖ seq_be_8 → seq`) for a live owner matching
    /// exact tuple `prefix` at `at` (ADR-0090). `hash` is [`key_hash`]`(prefix)`. `dead_seqs`
    /// tracks `RowId` sequences already tombstoned in newer sources (and is updated with any
    /// tombstones decided here so older entries/runs skip them).
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` or `Io`.
    pub fn probe_prefix(
        &self,
        prefix: &[u8],
        hash: u64,
        at: Timestamp,
        dead_seqs: &mut Vec<u64>,
    ) -> Result<Option<u64>> {
        debug_assert!(matches!(self.tree, Tree::Index(_)), "index run");
        if !self.may_contain_prefix(prefix, hash)? {
            return Ok(None);
        }
        let index = self.load_index()?;
        let before = |k: &[u8], _t: Timestamp| k < prefix;
        let Some(mut b) = index.search(&before) else {
            if let Some(cache) = &self.cache {
                cache.count_filter_false_positive();
            }
            return Ok(None);
        };
        let target_len = prefix.len() + 8;
        let mut saw_any_prefix = false;
        while b < index.count {
            let block = self.block_with(b, &index)?;
            let start = if saw_any_prefix {
                0
            } else {
                block.search(&before)
            };
            let mut hit_end_of_prefix = false;
            for i in start..block.len() {
                let k = block.key(i);
                if !k.starts_with(prefix) {
                    hit_end_of_prefix = true;
                    break;
                }
                saw_any_prefix = true;
                if k.len() != target_len || block.ts(i) > at {
                    continue;
                }
                let seq = u64::from_be_bytes(k[prefix.len()..].try_into().expect("8 bytes"));
                if dead_seqs.contains(&seq) {
                    continue;
                }
                if block.is_put(i) {
                    return Ok(Some(seq));
                }
                dead_seqs.push(seq);
            }
            if hit_end_of_prefix || !index.entry(b).last_key.starts_with(prefix) {
                break;
            }
            b += 1;
        }
        if !saw_any_prefix && let Some(cache) = &self.cache {
            cache.count_filter_false_positive();
        }
        Ok(None)
    }

    /// Plans the sorted-prefix block reads for `pending` (indices into sorted `prefixes`/`hashes`):
    /// checks run bounds and Bloom filters, groups hits by starting block index.
    #[allow(clippy::type_complexity)]
    fn plan_prefix_blocks(
        &self,
        prefixes: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
    ) -> Result<(
        Option<Arc<Index>>,
        Vec<(usize, bool)>,
        Vec<(usize, usize, usize)>,
    )> {
        debug_assert!(matches!(self.tree, Tree::Index(_)), "index run");
        let mut hit_keys = Vec::with_capacity(pending.len());
        let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
        let mut filter: Option<Arc<crate::bloom::BloomFilter>> = None;
        let mut index: Option<Arc<Index>> = None;
        let mut hint = 0;
        for &k in pending {
            let prefix = prefixes[k];
            if *self.props.max_key < *prefix {
                continue;
            }
            if *self.props.min_key > *prefix && !self.props.min_key.starts_with(prefix) {
                continue;
            }
            let f = match &filter {
                Some(f) => f,
                None => filter.insert(self.load_filter_as(true)?),
            };
            let passed = f.may_contain(hashes[k]);
            if let Some(cache) = &self.cache {
                cache.count_filter_probe(passed);
            }
            if !passed {
                continue;
            }
            let idx_ref = match &index {
                Some(idx) => idx,
                None => index.insert(self.load_index()?),
            };
            let before = |key: &[u8], _t: Timestamp| key < prefix;
            match idx_ref.search_from(hint, &before) {
                None => {
                    hint = idx_ref.count;
                    if let Some(cache) = &self.cache {
                        cache.count_filter_false_positive();
                    }
                }
                Some(b) => {
                    hint = b;
                    let idx = hit_keys.len();
                    hit_keys.push((k, true));
                    if let Some(last) = blocks.last_mut()
                        && last.0 == b
                    {
                        last.2 = idx + 1;
                    } else {
                        blocks.push((b, idx, idx + 1));
                    }
                }
            }
        }
        Ok((index, hit_keys, blocks))
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_prefix_block_sorted(
        &self,
        index: &Index,
        b: usize,
        block: &Block,
        slice: &[(usize, bool)],
        prefixes: &[&[u8]],
        at: Timestamp,
        dead_seqs: &mut [Vec<u64>],
        out: &mut [Option<u64>],
    ) -> Result<()> {
        let mut entry_hint = 0usize;
        for &(k, probed) in slice {
            if out[k].is_some() {
                continue;
            }
            let prefix = prefixes[k];
            let target_len = prefix.len() + 8;
            let before = |key: &[u8], _t: Timestamp| key < prefix;
            let mut saw_any_prefix = false;
            let mut hit_end_of_prefix = false;
            let mut cur_b = b;
            let mut held: Option<Arc<Block>> = None;
            loop {
                let blk = held.as_deref().unwrap_or(block);
                let start = if saw_any_prefix {
                    0
                } else {
                    let s = blk.search_from(entry_hint, &before);
                    entry_hint = s;
                    s
                };
                for i in start..blk.len() {
                    let entry_key = blk.key(i);
                    if !entry_key.starts_with(prefix) {
                        hit_end_of_prefix = true;
                        break;
                    }
                    saw_any_prefix = true;
                    if entry_key.len() != target_len || blk.ts(i) > at {
                        continue;
                    }
                    let seq =
                        u64::from_be_bytes(entry_key[prefix.len()..].try_into().expect("8 bytes"));
                    if !dead_seqs[k].is_empty() && dead_seqs[k].contains(&seq) {
                        continue;
                    }
                    if blk.is_put(i) {
                        out[k] = Some(seq);
                        hit_end_of_prefix = true;
                        break;
                    }
                    dead_seqs[k].push(seq);
                }
                if hit_end_of_prefix
                    || out[k].is_some()
                    || !index.entry(cur_b).last_key.starts_with(prefix)
                    || cur_b + 1 >= index.count
                {
                    break;
                }
                cur_b += 1;
                held = Some(self.block_with(cur_b, index)?);
            }
            if !saw_any_prefix
                && probed
                && let Some(cache) = &self.cache
            {
                cache.count_filter_false_positive();
            }
        }
        Ok(())
    }

    /// Batched prefix probe over sorted `prefixes` (`pending` indices strictly ascending in
    /// `prefixes`), prefetching uncached index blocks in parallel via `read_many` when supported.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn probe_prefixes_sorted(
        &self,
        prefixes: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        dead_seqs: &mut [Vec<u64>],
        out: &mut [Option<u64>],
    ) -> Result<()> {
        let (Some(index), hit_keys, blocks) = self.plan_prefix_blocks(prefixes, hashes, pending)?
        else {
            return Ok(());
        };
        self.for_each_entry_block(&index, &blocks, true, |b, start, end, block| {
            self.decode_prefix_block_sorted(
                &index,
                b,
                block,
                &hit_keys[start..end],
                prefixes,
                at,
                dead_seqs,
                out,
            )
        })
    }

    /// Cross-run parallel batched prefix probe across multiple index runs in one level, loading
    /// uncached blocks via `file_read_many_files_with`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn probe_prefixes_multi_run(
        run_groups: &[(&Arc<RunHandle>, Vec<usize>)],
        prefixes: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        dead_seqs: &mut [Vec<u64>],
        out: &mut [Option<u64>],
    ) -> Result<()> {
        let mut plans = Vec::with_capacity(run_groups.len());
        for (run, group) in run_groups {
            let (Some(index), hit_keys, blocks) =
                run.plan_prefix_blocks(prefixes, hashes, group)?
            else {
                continue;
            };
            if !blocks.is_empty() {
                plans.push((*run, index, hit_keys, blocks));
            }
        }
        Self::for_each_multi_run_entry_block(&plans, true, |run_idx, b, start, end, block| {
            let (run, ref index, ref hit_keys, _) = plans[run_idx];
            run.decode_prefix_block_sorted(
                index,
                b,
                block,
                &hit_keys[start..end],
                prefixes,
                at,
                dead_seqs,
                out,
            )
        })
    }
}

impl RunHandle {
    /// Every entry of `key` in a format-2 run, newest first (`Levels::versions`): by the point
    /// path, not a cursor. The key's first entry is found as a point read finds it (a computed
    /// position in a dense group, else galloping in the sequences chunk); its entries are read
    /// in place from the timestamps, kinds and slot chunks, into each group it continues into.
    /// Work: the chunks of the groups holding the key, never a group rebuilt.
    ///
    /// # Errors
    ///
    /// A chunk's `StorageCorrupted` or `Io`.
    ///
    /// # Panics
    ///
    /// For a run that is not of row groups (a caller bug).
    pub fn versions_of(&self, key: &[u8]) -> Result<Vec<(Timestamp, Option<RunValue>)>> {
        assert!(self.grouped(), "versions_of a format-2 run");
        let mut out = Vec::new();
        if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
            return Ok(out);
        }
        let index = self.load_index()?;
        let s = row_sequence(key)
            .ok_or_else(|| self.corrupt_at(0, format!("row key length {} != 8", key.len())))?;
        let seek = Seek::At(key, Timestamp::new(u64::MAX));
        let Some(mut g) = index.search(&seek.before()) else {
            return Ok(out);
        };
        let dir = self.load_dir_with_index(true, Some(&index))?;
        loop {
            let m = &dir[g];
            let n = m.entries as usize;
            let mut t = Touched::new(self, &index, &dir, g, 1, true);
            let Some(p) = t.locate(s)? else {
                break;
            };
            let mut i = p;
            while i < n && t.seq_at(i)? == s {
                let ts = if m.min_ts == m.max_ts {
                    m.max_ts
                } else {
                    t.ts_at(i)?
                };
                out.push((ts, t.value(i, None)?));
                i += 1;
            }
            if i == n && m.continued && g + 1 < index.count {
                g += 1;
                continue;
            }
            break;
        }
        Ok(out)
    }

    /// Plans which distinct entries blocks cover `pending` keys after key-range and Bloom
    /// checks, returning `(index, hit_keys, block_ranges)` where each `(b, start, end)` names
    /// block `b` and the slice `&hit_keys[start..end]` of `(key_index, bloom_probed)` entries
    /// falling in `b`. When a sorted key falls at or before the last entry of the block already
    /// held (`blocks.last()`), that block will be loaded regardless, so both the Bloom probe and
    /// the index search are skipped.
    #[allow(clippy::type_complexity)]
    fn plan_entry_blocks(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        fill_cache: bool,
    ) -> Result<(
        Option<Arc<Index>>,
        Vec<(usize, bool)>,
        Vec<(usize, usize, usize)>,
    )> {
        let mut hit_keys = Vec::with_capacity(pending.len());
        let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
        let mut filter: Option<Arc<crate::bloom::BloomFilter>> = None;
        let mut index: Option<Arc<Index>> = None;
        let mut hint = 0;
        let mut held_last: Option<(Vec<u8>, Timestamp)> = None;
        for &k in pending {
            let key = keys[k];
            let seek = Seek::At(key, at);
            let before = seek.before();
            if let Some((ref last_key, last_ts)) = held_last
                && !before(last_key, last_ts)
            {
                let idx = hit_keys.len();
                hit_keys.push((k, false));
                blocks.last_mut().expect("held_last implies a block").2 = idx + 1;
                continue;
            }
            if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
                continue;
            }
            let f = match &filter {
                Some(f) => f,
                None => filter.insert(self.load_filter_as(fill_cache)?),
            };
            let passed = f.may_contain(hashes[k]);
            if let Some(cache) = &self.cache {
                cache.count_filter_probe(passed);
            }
            if !passed {
                continue;
            }
            let idx_ref = match &index {
                Some(idx) => idx,
                None => index.insert(self.load_index_as(fill_cache)?),
            };
            match idx_ref.search_from(hint, &before) {
                None => {
                    hint = idx_ref.count;
                    held_last = None;
                    if let Some(cache) = &self.cache {
                        cache.count_filter_false_positive();
                    }
                }
                Some(b) => {
                    hint = b;
                    let e = idx_ref.entry(b);
                    held_last = Some((e.last_key.to_vec(), e.last_ts));
                    let idx = hit_keys.len();
                    hit_keys.push((k, true));
                    if let Some(last) = blocks.last_mut()
                        && last.0 == b
                    {
                        last.2 = idx + 1;
                    } else {
                        blocks.push((b, idx, idx + 1));
                    }
                }
            }
        }
        Ok((index, hit_keys, blocks))
    }

    /// Loads distinct entries-run `block_ids` in order: hits come straight from the cache, and
    /// misses are read in one [`RunHandle::file_read_many_with`] call (decoded and optionally inserted
    /// into the cache when `fill_cache` is true, without double-probing).
    fn prefetch_entry_blocks(
        &self,
        index: &Index,
        block_ids: &[usize],
        fill_cache: bool,
    ) -> Result<Vec<Arc<Block>>> {
        debug_assert!(!self.grouped(), "entries runs only");
        let mut out: Vec<Option<Arc<Block>>> = Vec::with_capacity(block_ids.len());
        let mut missed: Vec<(usize, usize, u64, usize)> = Vec::new();
        for (pos, &b) in block_ids.iter().enumerate() {
            if let Some(block) = self.block_if_cached_with(b, index) {
                out.push(Some(block));
            } else {
                let e = index.entry(b);
                missed.push((pos, b, e.offset, e.len as usize));
                out.push(None);
            }
        }
        if !missed.is_empty() {
            let reqs: Vec<(u64, usize)> =
                missed.iter().map(|&(_, _, off, len)| (off, len)).collect();
            let mut batch_err: Option<rizzdb_core::Error> = None;
            self.file_read_many_with(&reqs, |req_i, res| {
                let (pos, b, offset, want) = missed[req_i];
                let bytes = match res {
                    Ok(b) => b,
                    Err(e) => {
                        batch_err = Some(e);
                        return std::ops::ControlFlow::Break(());
                    }
                };
                if bytes.len() != want {
                    batch_err = Some(self.corrupt_at(offset, "block truncated"));
                    return std::ops::ControlFlow::Break(());
                }
                match self.decode_block_slice(b, bytes, false, index, None) {
                    Ok(decoded) => {
                        let block = Arc::new(decoded);
                        if fill_cache && let Some(cache) = &self.cache {
                            cache.insert(self.id(), offset, block.clone());
                        }
                        out[pos] = Some(block);
                        std::ops::ControlFlow::Continue(())
                    }
                    Err(e) => {
                        batch_err = Some(e);
                        std::ops::ControlFlow::Break(())
                    }
                }
            })?;
            if let Some(e) = batch_err {
                return Err(e);
            }
        }
        Ok(out
            .into_iter()
            .map(|b| b.expect("every block loaded"))
            .collect())
    }

    /// Visits each planned `(block_id, start, end)` with its loaded [`Block`]: when the VFS
    /// supports parallel reads and at least two blocks are needed, loads uncached blocks in
    /// bounded waves of [`PARALLEL_BLOCK_WINDOW`] via [`RunHandle::prefetch_entry_blocks`];
    /// otherwise issues [`RunHandle::will_need_block_with`] hints and reads block by block.
    fn for_each_entry_block(
        &self,
        index: &Index,
        blocks: &[(usize, usize, usize)],
        fill_cache: bool,
        mut visit: impl FnMut(usize, usize, usize, &Block) -> Result<()>,
    ) -> Result<()> {
        if self.supports_batch_reads() && blocks.len() >= 2 {
            for window in blocks.chunks(PARALLEL_BLOCK_WINDOW) {
                let ids: Vec<usize> = window.iter().map(|&(b, ..)| b).collect();
                let loaded = self.prefetch_entry_blocks(index, &ids, fill_cache)?;
                for (&(b, start, end), block) in window.iter().zip(&loaded) {
                    visit(b, start, end, block)?;
                }
            }
            return Ok(());
        }
        if blocks.len() > 1 {
            for &(b, ..) in blocks.iter().take(super::FETCH_HINT_AHEAD) {
                self.will_need_block_with(index, b);
            }
        }
        for (bi, &(b, start, end)) in blocks.iter().enumerate() {
            if blocks.len() > 1
                && let Some(&(next_b, ..)) = blocks.get(bi + super::FETCH_HINT_AHEAD)
            {
                self.will_need_block_with(index, next_b);
            }
            let block = if fill_cache {
                self.block_with(b, index)?
            } else if let Some(cached) = self.block_if_cached_with(b, index) {
                cached
            } else {
                Arc::new(self.read_block_as_with(b, false, index, None)?)
            };
            visit(b, start, end, &block)?;
        }
        Ok(())
    }

    /// The batched point read of a run: for each `pending` index `k` (keys ascending), the newest
    /// entry of `keys[k]` at or below `at`, stored in `out[k]`; keys without one are left `None`.
    /// Each key is checked against the key range and the Bloom filter (counted as in
    /// [`RunHandle::get`], skipped when the key falls inside the block already held); the index
    /// search gallops forward from the previous key's block and each needed block is touched once
    /// (prefetched in parallel via `read_many` when supported, or hinted ahead otherwise). With
    /// `slots`, a put of the row tree is decoded projected ([`Block::value_columns`], packed by
    /// [`sparse_row`]).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::type_complexity)]
    pub fn get_sorted(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: Option<&[usize]>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        self.get_sorted_with_cache(keys, hashes, pending, at, slots, true, out)
    }

    /// Like [`RunHandle::get_sorted`], skipping `BlockCache` insertion on misses when
    /// `fill_cache` is `false` (still reading warm cached blocks).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn get_sorted_with_cache(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        self.get_sorted_with_cache_blobs(keys, hashes, pending, at, slots, fill_cache, None, out)
    }

    /// Like [`RunHandle::get_sorted_with_cache`], resolving projected out-of-row `.blb` values
    /// through `blobs_override` when provided (`ADR-0089`).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted`, `Io`, `MemoryBudgetExceeded`, or `QueryCancelled`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn get_sorted_with_cache_blobs(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
        blobs_override: Option<&dyn rizzdb_core::BlobReader>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        if self.grouped() {
            return self.get_sorted_groups(keys, hashes, pending, at, slots, fill_cache, out);
        }
        let (Some(index), hit_keys, blocks) =
            self.plan_entry_blocks(keys, hashes, pending, at, fill_cache)?
        else {
            return Ok(());
        };
        self.for_each_entry_block(&index, &blocks, fill_cache, |b, start, end, block| {
            self.decode_entry_block_sorted(
                &index,
                b,
                block,
                &hit_keys[start..end],
                keys,
                at,
                slots,
                blobs_override,
                out,
            )
        })
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn decode_entry_block_sorted(
        &self,
        index: &Index,
        b: usize,
        block: &Block,
        slice: &[(usize, bool)],
        keys: &[&[u8]],
        at: Timestamp,
        slots: Option<&[usize]>,
        blobs_override: Option<&dyn rizzdb_core::BlobReader>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        let offset = index.entry(b).offset;
        let blobs = blobs_override.or(self.blobs.as_deref());
        let mut start_i = 0;
        for &(k, probed) in slice {
            let key = keys[k];
            let seek = Seek::At(key, at);
            let before = seek.before();
            let i = block.search_from(start_i, &before);
            start_i = i;
            if i < block.len() && block.key(i) == key {
                let value = match slots {
                    None => block
                        .build_row(i)
                        .map_err(|r| self.decode_err_at(offset, r))?,
                    Some(slots) => block
                        .value_columns_with_blobs(i, slots, blobs)
                        .map_err(|r| self.decode_err_at(offset, r))?
                        .map(|v| RunValue::Row(sparse_row(slots, v))),
                };
                out[k] = Some((block.ts(i), value));
            } else if probed && let Some(cache) = &self.cache {
                cache.count_filter_false_positive();
            }
        }
        Ok(())
    }

    /// Visits planned `(run, index, hit_keys, blocks)` across multiple entries runs, loading
    /// uncached blocks in bounded cross-file waves of [`PARALLEL_BLOCK_WINDOW`] via
    /// [`RunHandle::file_read_many_files_with`].
    #[allow(clippy::type_complexity)]
    fn for_each_multi_run_entry_block(
        plans: &[(
            &Arc<RunHandle>,
            Arc<Index>,
            Vec<(usize, bool)>,
            Vec<(usize, usize, usize)>,
        )],
        fill_cache: bool,
        mut visit: impl FnMut(usize, usize, usize, usize, &Block) -> Result<()>,
    ) -> Result<()> {
        let mut flat: Vec<(usize, usize, usize, usize)> = Vec::new();
        for (run_idx, (_, _, _, blocks)) in plans.iter().enumerate() {
            for &(b, start, end) in blocks {
                flat.push((run_idx, b, start, end));
            }
        }
        if flat.is_empty() {
            return Ok(());
        }
        for window in flat.chunks(PARALLEL_BLOCK_WINDOW) {
            let mut loaded: Vec<Option<Arc<Block>>> = Vec::with_capacity(window.len());
            let mut missed: Vec<(usize, usize, usize, u64, usize)> = Vec::new();
            let mut run_files: Vec<Option<Arc<dyn rizzdb_log::VfsReadFile>>> =
                vec![None; plans.len()];
            let mut reqs: Vec<(Arc<dyn rizzdb_log::VfsReadFile>, u64, usize)> = Vec::new();
            for (pos, &(run_idx, b, _, _)) in window.iter().enumerate() {
                let (run, ref index, _, _) = plans[run_idx];
                if let Some(block) = run.block_if_cached_with(b, index) {
                    loaded.push(Some(block));
                } else {
                    let e = index.entry(b);
                    let file = match &run_files[run_idx] {
                        Some(f) => Arc::clone(f),
                        None => {
                            let f = run.read_file()?;
                            run_files[run_idx] = Some(Arc::clone(&f));
                            f
                        }
                    };
                    reqs.push((file, e.offset, e.len as usize));
                    missed.push((pos, run_idx, b, e.offset, e.len as usize));
                    loaded.push(None);
                }
            }
            if !reqs.is_empty() {
                let mem = plans
                    .iter()
                    .find_map(|(run, ..)| run.cache.as_ref().map(|c| c.memory()));
                let mut batch_err: Option<rizzdb_core::Error> = None;
                Self::file_read_many_files_with(mem, &reqs, |req_i, res| {
                    let (pos, run_idx, b, offset, want) = missed[req_i];
                    let (run, ref index, _, _) = plans[run_idx];
                    let bytes = match res {
                        Ok(b) => b,
                        Err(e) => {
                            batch_err = Some(e);
                            return std::ops::ControlFlow::Break(());
                        }
                    };
                    if bytes.len() != want {
                        batch_err = Some(run.corrupt_at(offset, "block truncated"));
                        return std::ops::ControlFlow::Break(());
                    }
                    match run.decode_block_slice(b, bytes, false, index, None) {
                        Ok(decoded) => {
                            let block = Arc::new(decoded);
                            if fill_cache && let Some(cache) = &run.cache {
                                cache.insert(run.id(), offset, block.clone());
                            }
                            loaded[pos] = Some(block);
                            std::ops::ControlFlow::Continue(())
                        }
                        Err(e) => {
                            batch_err = Some(e);
                            std::ops::ControlFlow::Break(())
                        }
                    }
                })?;
                if let Some(e) = batch_err {
                    return Err(e);
                }
            }
            for (&(run_idx, b, start, end), block) in window.iter().zip(&loaded) {
                visit(
                    run_idx,
                    b,
                    start,
                    end,
                    block.as_ref().expect("every block loaded"),
                )?;
            }
        }
        Ok(())
    }

    /// Cross-run batched [`RunHandle::get_sorted_with_cache_blobs`] over multiple disjoint entries
    /// runs of one level, prefetching uncached entry blocks across runs in parallel waves.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn get_sorted_multi_run_with_cache(
        run_groups: &[(&Arc<RunHandle>, Vec<usize>)],
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
        blobs_override: Option<&dyn rizzdb_core::BlobReader>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        let mut entry_plans = Vec::new();
        for (run, group) in run_groups {
            if run.grouped() {
                run.get_sorted_groups(keys, hashes, group, at, slots, fill_cache, out)?;
            } else if let (Some(index), hit_keys, blocks) =
                run.plan_entry_blocks(keys, hashes, group, at, fill_cache)?
                && !blocks.is_empty()
            {
                entry_plans.push((*run, index, hit_keys, blocks));
            }
        }
        Self::for_each_multi_run_entry_block(
            &entry_plans,
            fill_cache,
            |run_idx, b, start, end, block| {
                let (run, ref index, ref hit_keys, _) = entry_plans[run_idx];
                run.decode_entry_block_sorted(
                    index,
                    b,
                    block,
                    &hit_keys[start..end],
                    keys,
                    at,
                    slots,
                    blobs_override,
                    out,
                )
            },
        )
    }

    /// Batched columnar point read over an entries run: appends projected columns directly
    /// from lazy row bytes via [`Block::append_columns`] without materializing a `Row` per
    /// hit, falling back to `read` for tombstones, pre-decoded rows, or rows from an older
    /// schema missing a requested slot.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn get_sorted_entries_columns(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: &[usize],
        wanted: &[(usize, usize)],
        fill_cache: bool,
        resolved: &mut [bool],
        gathered: &mut [bool],
        gathered_keys: &mut Vec<usize>,
        cols: &mut [Column],
        read: &mut Vec<(usize, Timestamp, Option<RunValue>)>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<()> {
        debug_assert!(!self.grouped(), "entries runs only");
        let (Some(index), hit_keys, blocks) =
            self.plan_entry_blocks(keys, hashes, pending, at, fill_cache)?
        else {
            return Ok(());
        };
        let mut missing = Vec::new();
        self.for_each_entry_block(&index, &blocks, fill_cache, |b, start, end, block| {
            self.decode_entry_block_columns(
                &index,
                b,
                block,
                &hit_keys[start..end],
                keys,
                at,
                slots,
                wanted,
                &mut missing,
                resolved,
                gathered,
                gathered_keys,
                cols,
                read,
                blobs,
            )
        })
    }

    /// Cross-run batched [`RunHandle::get_sorted_entries_columns`] over multiple disjoint entries
    /// runs of one level, prefetching uncached entry blocks across runs in parallel waves.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn get_sorted_entries_columns_multi_run(
        run_groups: &[(&Arc<RunHandle>, Vec<usize>)],
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: &[usize],
        wanted: &[(usize, usize)],
        fill_cache: bool,
        resolved: &mut [bool],
        gathered: &mut [bool],
        gathered_keys: &mut Vec<usize>,
        cols: &mut [Column],
        read: &mut Vec<(usize, Timestamp, Option<RunValue>)>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<()> {
        let mut entry_plans = Vec::with_capacity(run_groups.len());
        for (run, group) in run_groups {
            debug_assert!(!run.grouped(), "entries runs only");
            if let (Some(index), hit_keys, blocks) =
                run.plan_entry_blocks(keys, hashes, group, at, fill_cache)?
                && !blocks.is_empty()
            {
                entry_plans.push((*run, index, hit_keys, blocks));
            }
        }
        let mut missing = Vec::new();
        Self::for_each_multi_run_entry_block(
            &entry_plans,
            fill_cache,
            |run_idx, b, start, end, block| {
                let (run, ref index, ref hit_keys, _) = entry_plans[run_idx];
                run.decode_entry_block_columns(
                    index,
                    b,
                    block,
                    &hit_keys[start..end],
                    keys,
                    at,
                    slots,
                    wanted,
                    &mut missing,
                    resolved,
                    gathered,
                    gathered_keys,
                    cols,
                    read,
                    blobs,
                )
            },
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn decode_entry_block_columns(
        &self,
        index: &Index,
        b: usize,
        block: &Block,
        slice: &[(usize, bool)],
        keys: &[&[u8]],
        at: Timestamp,
        slots: &[usize],
        wanted: &[(usize, usize)],
        missing: &mut Vec<usize>,
        resolved: &mut [bool],
        gathered: &mut [bool],
        gathered_keys: &mut Vec<usize>,
        cols: &mut [Column],
        read: &mut Vec<(usize, Timestamp, Option<RunValue>)>,
        blobs_override: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<()> {
        let blobs = blobs_override.or(self.blobs.as_deref());
        let offset = index.entry(b).offset;
        let mut start_i = 0;
        for &(k, probed) in slice {
            let key = keys[k];
            let seek = Seek::At(key, at);
            let before = seek.before();
            let i = block.search_from(start_i, &before);
            start_i = i;
            if i < block.len() && block.key(i) == key {
                let prev_len = cols.first().map_or(0, Column::len);
                missing.clear();
                if block
                    .append_columns_with_blobs(i, wanted, cols, missing, blobs)
                    .map_err(|r| self.decode_err_at(offset, r))?
                {
                    if missing.is_empty() {
                        resolved[k] = true;
                        gathered[k] = true;
                        gathered_keys.push(k);
                    } else {
                        for c in cols.iter_mut() {
                            c.truncate(prev_len);
                        }
                        let value = block
                            .value_columns_with_blobs(i, slots, blobs)
                            .map_err(|r| self.decode_err_at(offset, r))?
                            .map(|v| RunValue::Row(sparse_row(slots, v)));
                        resolved[k] = true;
                        read.push((k, block.ts(i), value));
                    }
                } else {
                    let value = if block.is_put(i) {
                        block
                            .value_columns_with_blobs(i, slots, blobs)
                            .map_err(|r| self.decode_err_at(offset, r))?
                            .map(|v| RunValue::Row(sparse_row(slots, v)))
                    } else {
                        None
                    };
                    resolved[k] = true;
                    read.push((k, block.ts(i), value));
                }
            } else if probed && let Some(cache) = &self.cache {
                cache.count_filter_false_positive();
            }
        }
        Ok(())
    }
}

impl RunHandle {
    /// [`RunHandle::get_sorted`] over a format-2 run: the keys are walked group by group; per
    /// touched group the chunks it needs are read once and held while it serves its keys, then
    /// dropped. A key's position is computed in a dense group, found by galloping from the
    /// previous key's position when the group serves few keys (`k_g < distinct / 16`), and by
    /// one linear pass over the decoded sequences otherwise. A sequence continued across groups
    /// is found in the group the index search names (its first entry at or below `at`).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn get_sorted_groups(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        pending: &[usize],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        let filter_cell = std::cell::OnceCell::<Arc<crate::bloom::BloomFilter>>::new();
        let index_cell = std::cell::OnceCell::<Arc<Index>>::new();
        let dir_cell = std::cell::OnceCell::<Arc<GroupDir>>::new();
        let mut hint = 0;
        let mut touched: Option<Touched<'_>> = None;
        for (n, &k) in pending.iter().enumerate() {
            let key = keys[k];
            if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
                continue;
            }
            let f = match filter_cell.get() {
                Some(f) => f,
                None => {
                    let loaded = self.load_filter_as(fill_cache)?;
                    let _ = filter_cell.set(loaded);
                    filter_cell.get().expect("set above")
                }
            };
            let passed = f.may_contain(hashes[k]);
            if let Some(cache) = &self.cache {
                cache.count_filter_probe(passed);
            }
            if !passed {
                continue;
            }
            let idx_ref = match index_cell.get() {
                Some(idx) => idx,
                None => {
                    let loaded = self.load_index_as(fill_cache)?;
                    let _ = index_cell.set(loaded);
                    index_cell.get().expect("set above")
                }
            };
            let dir_ref = match dir_cell.get() {
                Some(d) => d,
                None => {
                    let loaded = self.load_dir_with_index(fill_cache, Some(idx_ref))?;
                    let _ = dir_cell.set(loaded);
                    dir_cell.get().expect("set above")
                }
            };
            let seek = Seek::At(key, at);
            let before = seek.before();
            let found = match idx_ref.search_from(hint, &before) {
                None => {
                    hint = idx_ref.count;
                    None
                }
                Some(g) => {
                    hint = g;
                    if touched.as_ref().is_none_or(|t| t.g != g) {
                        // The keys this group may serve: the pending ones up to its last.
                        let last = idx_ref.entry(g).last_key;
                        let k_g = pending[n..]
                            .iter()
                            .take_while(|j| keys[**j] <= last)
                            .count();
                        touched = Some(Touched::new(self, idx_ref, dir_ref, g, k_g, fill_cache));
                    }
                    let t = touched.as_mut().expect("set above");
                    let s = row_sequence(key).ok_or_else(|| {
                        self.corrupt_at(
                            idx_ref.entry(g).offset,
                            format!("row key length {} != 8", key.len()),
                        )
                    })?;
                    match t.find(s, at, slots.is_none())? {
                        Some((i, ts)) => Some((ts, t.value(i, slots)?)),
                        None => None,
                    }
                }
            };
            match found {
                Some(f) => out[k] = Some(f),
                None => {
                    if let Some(cache) = &self.cache {
                        cache.count_filter_false_positive();
                    }
                }
            }
        }
        Ok(())
    }
}
