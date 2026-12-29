//! Run block/chunk cache access, coalesced range prefetch, verification, and block decoding.

use rizzdb_core::{FxMap, FxSet};
use std::cmp::Ordering;
use std::sync::Arc;

use rizzdb_core::{Error, Result, Timestamp};

use super::super::{Block, GroupDir, Index, RunHandle, Tree, Values};
use super::{
    COALESCE_MAX_SPAN, COALESCE_SPAN, ChunkMode, CoalescedSpan, SCAN_CACHE_SHARE,
    coalesce_chunk_ranges, part_of,
};
#[cfg(doc)]
use crate::bloom::key_hash;
use crate::colblock::BlockFormat;
use crate::encoding::{PackedU64, ValueChunk};
use crate::group::{CheckedChunk, ChunkId, PutBits, RawGroup, check_sequences, check_timestamps};
use crate::key::{entry_cmp, row_key};

impl RunHandle {
    /// Data block `i`: from the cache if attached and cached, else read with
    /// [`RunHandle::read_block`] and inserted.
    pub fn block(&self, i: usize) -> Result<Arc<Block>> {
        self.block_as(i, false)
    }

    pub(in crate::run) fn block_with(&self, i: usize, index: &Index) -> Result<Arc<Block>> {
        self.block_as_with(i, false, index)
    }

    /// [`RunHandle::block`] for a scan cursor: a block read from the file is decoded eagerly
    /// and charged in full ([`Block::decode_eager`]), since a scan reads (almost) every value;
    /// a cached block is returned as cached, lazy or not.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::block`].
    pub fn block_for_scan(&self, i: usize) -> Result<Arc<Block>> {
        self.block_as(i, true)
    }

    /// The block a run cursor loads, reusing its hoisted `index`.
    pub(in crate::run) fn block_for_cursor_with(
        &self,
        i: usize,
        isolated: bool,
        index: &Index,
        dir: Option<&GroupDir>,
    ) -> Result<Arc<Block>> {
        if !self.grouped() {
            if isolated {
                // Compaction and GC inputs are read once before their runs are retired: bypass
                // `BlockCache` (matching column-format isolated cursors) so compaction neither
                // evicts hot point-read blocks nor inflates worker-thread allocator arenas, while
                // keeping row-tree puts in raw encoded form for zero-decode copy.
                return Ok(Arc::new(self.read_block_as_with(
                    i,
                    self.tree != Tree::Rows,
                    index,
                    None,
                )?));
            }
            return self.block_as_with(i, true, index);
        }
        let owned_dir;
        let d = match dir {
            Some(d) => d,
            None => {
                owned_dir = self.load_dir_with_index(!isolated, Some(index))?;
                &owned_dir
            }
        };
        if isolated {
            return Ok(Arc::new(self.read_block_as_with(
                i,
                true,
                index,
                Some(d),
            )?));
        }
        Ok(Arc::new(self.group_from_chunks(i, index, d)?))
    }

    /// Group `g` as a block of cached chunks (row-read cursors): its row keys unpacked (8
    /// bytes an entry), its timestamps, kinds and slots held as checked chunks and read in
    /// place. Not counted in `chunks_read` (the point path's counter).
    fn group_from_chunks(&self, g: usize, index: &Index, dir: &GroupDir) -> Result<Block> {
        let m = &dir[g];
        let n = m.entries as usize;
        let offset = index.entry(g).offset;
        let seqs = self.chunk_as_with(g, ChunkId::Sequences, false, index, dir)?;
        let tss = self.chunk_as_with(g, ChunkId::Timestamps, false, index, dir)?;
        let kinds = if m.clean {
            None
        } else {
            Some(self.chunk_as_with(g, ChunkId::Kinds, false, index, dir)?)
        };
        let mut keys = Vec::with_capacity((8 * n).min(1 << 20));
        for s in seqs
            .keys()
            .to_vec()
            .map_err(|r| self.corrupt_at(offset, r))?
        {
            keys.extend_from_slice(&row_key(s));
        }
        let slots = (0..m.slots)
            .map(|c| self.chunk_as_with(g, ChunkId::Slot(c), false, index, dir))
            .collect::<Result<Vec<_>>>()?;
        let block = Block {
            encoded_len: m.encoded_len(),
            values: Values::Chunks {
                n,
                keys: keys.into(),
                ts: tss,
                kinds,
                slots: slots.into(),
            },
            charge: 0,
            grown: std::sync::atomic::AtomicU64::new(0),
        };
        let last = n - 1;
        self.check_bounds_with(
            index,
            g,
            (block.key(0), block.ts(0)),
            (block.key(last), block.ts(last)),
        )
        .map_err(|r| self.corrupt_at(offset, r))?;
        Ok(block)
    }

    fn block_as(&self, i: usize, eager: bool) -> Result<Arc<Block>> {
        let index = self.load_index()?;
        self.block_as_with(i, eager, &index)
    }

    fn block_as_with(&self, i: usize, eager: bool, index: &Index) -> Result<Arc<Block>> {
        if self.grouped() {
            // The cache holds a format-2 run's chunks, never a decoded group. A group read as a
            // block (run cursors: compactions, GC, row reads; and tests) is read from the file
            // and checked whole, neither looked up nor inserted (cursors are isolated from the
            // cache).
            let dir = self.load_dir_with_index(true, Some(index))?;
            return Ok(Arc::new(self.read_block_as_with(
                i,
                eager,
                index,
                Some(&dir),
            )?));
        }
        let offset = index.entry(i).offset;
        if let Some(cache) = &self.cache
            && let Some(block) = cache.get(self.id(), offset)
        {
            return Ok(block);
        }
        let block = Arc::new(self.read_block_as_with(i, eager, index, None)?);
        if let Some(cache) = &self.cache {
            cache.insert(self.id(), offset, block.clone());
        }
        Ok(block)
    }

    /// Chunk `c` of group `g`, cached or read, fully checked and inserted (point reads,
    /// `multi_get` and fetches). Counted in `CacheStats::chunks_read`.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` naming the violated rule, or `Io`.
    pub fn chunk(&self, g: usize, c: ChunkId) -> Result<Arc<CheckedChunk>> {
        let index = self.load_index()?;
        let dir = self.load_dir_with_index(true, Some(&index))?;
        self.chunk_as_with(g, c, true, &index, &dir)
    }

    /// [`RunHandle::chunk`], counted in `chunks_read` if `count` (not the sequences a
    /// timestamps check reads for itself).
    fn chunk_as_with(
        &self,
        g: usize,
        c: ChunkId,
        count: bool,
        index: &Index,
        dir: &GroupDir,
    ) -> Result<Arc<CheckedChunk>> {
        self.chunk_as_with_cache(g, c, count, true, index, dir)
    }

    /// Like [`Self::chunk_as_with`], peeking and skipping cache insertion when `fill_cache` is
    /// false.
    pub(super) fn chunk_as_with_cache(
        &self,
        g: usize,
        c: ChunkId,
        count: bool,
        fill_cache: bool,
        index: &Index,
        dir: &GroupDir,
    ) -> Result<Arc<CheckedChunk>> {
        let offset = index.entry(g).offset;
        if let Some(cache) = &self.cache {
            if count {
                cache.count_chunk_read();
            }
            let hit = if fill_cache {
                cache.get_chunk(self.id(), offset, part_of(c))
            } else {
                cache.peek_chunk(self.id(), offset, part_of(c))
            };
            if let Some(chunk) = hit {
                return Ok(chunk);
            }
        }
        let mode = if fill_cache {
            ChunkMode::Cached
        } else {
            ChunkMode::NoFill
        };
        let chunk = Arc::new(self.read_chunk_with(g, c, mode, index, dir)?);
        if fill_cache && let Some(cache) = &self.cache {
            cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
        }
        Ok(chunk)
    }

    /// Without inserting: the cached chunk through `peek`, else read and structurally checked
    /// (for scan-resistant scans). Not counted in `CacheStats::chunks_read` (the point path's):
    /// a scan counts its chunks in `ScanStats::chunks_read`.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub fn chunk_for_scan(&self, g: usize, c: ChunkId) -> Result<Arc<CheckedChunk>> {
        Ok(self.chunk_for_scan_read(g, c, false)?.0)
    }

    /// [`RunHandle::chunk_for_scan`], and whether the chunk was read from the file (`true`:
    /// structurally checked, its CRC verified; `false`: peeked from the cache, fully checked).
    ///
    /// With `keep` (a scan of columns small against the cache; ADR-0034, amendment of
    /// 2026-12-05, a scan's chunks) the chunk is read through the cache as a point read's:
    /// a hit counts as a use, a miss is read, fully checked and inserted.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub fn chunk_for_scan_read(
        &self,
        g: usize,
        c: ChunkId,
        keep: bool,
    ) -> Result<(Arc<CheckedChunk>, bool)> {
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        self.chunk_for_scan_read_with(g, c, keep, &index, &dir)
    }

    fn chunk_for_scan_read_with(
        &self,
        g: usize,
        c: ChunkId,
        keep: bool,
        index: &Index,
        dir: &GroupDir,
    ) -> Result<(Arc<CheckedChunk>, bool)> {
        if let Some(cache) = &self.cache {
            let offset = index.entry(g).offset;
            if keep {
                if let Some(chunk) = cache.get_chunk(self.id(), offset, part_of(c)) {
                    return Ok((chunk, false));
                }
                let chunk = Arc::new(self.read_chunk_with(g, c, ChunkMode::Cached, index, dir)?);
                cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
                return Ok((chunk, true));
            }
            if let Some(chunk) = cache.peek_chunk(self.id(), offset, part_of(c)) {
                return Ok((chunk, false));
            }
        }
        Ok((
            Arc::new(self.read_chunk_with(g, c, ChunkMode::Scan, index, dir)?),
            true,
        ))
    }

    /// The chunks `cs` of group `g` a scan may read and the cache does not hold, read from the
    /// file at once and structurally checked (as [`RunHandle::chunk_for_scan_read`]): the span
    /// from the first to the last of them, when there are two or more, the span is at most
    /// [`COALESCE_SPAN`] bytes and at most four times theirs plus 4 KiB; otherwise none (the
    /// scan reads each when it needs it). As the point path's [`RunHandle::chunks`]: on a
    /// latency-bound disk (Cloud Run's image) a read costs about the same whatever its size
    /// below a few dozen KiB, and a group's chunks lie together. Each chunk gets its own
    /// bytes, and the span is dropped before this returns.
    /// With `keep`, each is fully checked and inserted into the cache instead
    /// ([`RunHandle::chunk_for_scan_read`]).
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`] (a short read is corruption).
    pub fn scan_chunks(
        &self,
        g: usize,
        cs: &[ChunkId],
        keep: bool,
    ) -> Result<Vec<(ChunkId, Arc<CheckedChunk>)>> {
        if !self.grouped() {
            return Ok(Vec::new());
        }
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        let Some(m) = dir.get(g) else {
            return Ok(Vec::new());
        };
        let offset = index.entry(g).offset;
        let cached = |c: ChunkId| {
            self.cache
                .as_ref()
                .is_some_and(|cache| cache.peek_chunk(self.id(), offset, part_of(c)).is_some())
        };
        // Each missed chunk's range in the file (in a cluster the chunks of a group lie apart,
        // and the gap/span rule below then reads each alone).
        let mut missed: Vec<(ChunkId, std::ops::Range<u64>)> = cs
            .iter()
            .map(|&c| (c, m.chunk_range(c)))
            .filter(|(c, r)| !r.is_empty() && !cached(*c))
            .map(|(c, r)| {
                let at = dir.chunk_at(&index, g, c);
                (c, at..at + r.len() as u64)
            })
            .collect();
        if missed.len() < 2 {
            return Ok(Vec::new());
        }
        missed.sort_unstable_by_key(|(_, r)| (r.start, r.end));
        let start = missed[0].1.start;
        let end = missed.iter().map(|(_, r)| r.end).max().unwrap_or(start);
        let span = usize::try_from(end - start).unwrap_or(usize::MAX);
        let mut max_gap = 0usize;
        let mut covered_end = missed[0].1.end;
        for (_, r) in &missed[1..] {
            let gap = usize::try_from(r.start.saturating_sub(covered_end)).unwrap_or(usize::MAX);
            max_gap = max_gap.max(gap);
            covered_end = covered_end.max(r.end);
        }
        // Not when an unwanted gap exceeds `COALESCE_SPAN`, total span exceeds
        // `COALESCE_MAX_SPAN`, or the chunks between them would be most of the read.
        let needed: usize = missed.iter().map(|(_, r)| (r.end - r.start) as usize).sum();
        if max_gap > COALESCE_SPAN || span > COALESCE_MAX_SPAN || span > 4 * needed + 4096 {
            return Ok(Vec::new());
        }
        let bytes = self.file_read_at(start, span)?;
        if bytes.len() != span {
            return Err(self.corrupt_at(offset, "G1: chunks truncated"));
        }
        missed
            .into_iter()
            .map(|(c, r)| {
                let own: Arc<[u8]> =
                    bytes[(r.start - start) as usize..(r.end - start) as usize].into();
                let mode = if keep {
                    ChunkMode::Cached
                } else {
                    ChunkMode::Scan
                };
                let chunk = Arc::new(self.check_chunk_with(g, c, mode, own, &index, &dir)?);
                if let (true, Some(cache)) = (keep, &self.cache) {
                    cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
                }
                Ok((c, chunk))
            })
            .collect()
    }

    /// Maximum bytes read in one coalesced cluster-column file read
    /// ([`RunHandle::read_cluster_column_bytes`]).
    pub const CLUSTER_READ_MAX_BYTES: usize = 1024 * 1024;

    /// Returns chunk `c` of group `g` if already present in the block cache (updating LRU when
    /// `keep` is true), without performing any file I/O.
    pub fn peek_scan_chunk(&self, g: usize, c: ChunkId, keep: bool) -> Option<Arc<CheckedChunk>> {
        let cache = self.cache.as_ref()?;
        let index = self.peek_index()?;
        let offset = index.entry(g).offset;
        if keep {
            cache.get_chunk(self.id(), offset, part_of(c))
        } else {
            cache.peek_chunk(self.id(), offset, part_of(c))
        }
    }

    /// Coalesced file read of one column's (`c`) uncached chunks across a prefix of `groups`
    /// (strictly ascending group indices belonging to the same multi-group cluster), bounded by
    /// `max_bytes.min(Self::CLUSTER_READ_MAX_BYTES)` and stopping before large gaps from skipped
    /// groups.
    ///
    /// Returns owned `(group_index, chunk_bytes)` entries only when at least two uncached chunks
    /// coalesce into one read (including `groups[0]`); the contiguous read buffer is dropped
    /// before returning so each group's bytes are freed as soon as that group is consumed.
    /// Validation and optional cache insertion happen lazily via
    /// [`RunHandle::check_prefetched_chunk`].
    ///
    /// # Errors
    ///
    /// A file read `Io` error, or `StorageCorrupted` on a short read.
    pub fn read_cluster_column_bytes(
        &self,
        groups: &[usize],
        c: ChunkId,
        max_bytes: usize,
    ) -> Result<Vec<(usize, Arc<[u8]>)>> {
        let cap = max_bytes.min(Self::CLUSTER_READ_MAX_BYTES);
        if groups.len() < 2 || cap == 0 || !self.grouped() {
            return Ok(Vec::new());
        }
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        let first_g = groups[0];
        let mut missed: Vec<(usize, std::ops::Range<u64>)> = Vec::with_capacity(groups.len());
        for &g in groups {
            let Some(m) = dir.get(g) else {
                continue;
            };
            let r = m.chunk_range(c);
            if r.is_empty() {
                continue;
            }
            let offset = index.entry(g).offset;
            let cached = self
                .cache
                .as_ref()
                .is_some_and(|cache| cache.peek_chunk(self.id(), offset, part_of(c)).is_some());
            if cached {
                continue;
            }
            let at = dir.chunk_at(&index, g, c);
            missed.push((g, at..at + r.len() as u64));
        }
        if missed.len() < 2 || missed[0].0 != first_g {
            return Ok(Vec::new());
        }
        let start = missed[0].1.start;
        let mut end = missed[0].1.end;
        let mut needed = (end - start) as usize;
        if needed > cap {
            return Ok(Vec::new());
        }
        let mut take_len = 1usize;
        for (_, r) in &missed[1..] {
            if r.start < end {
                break;
            }
            let next_end = r.end;
            let next_span = usize::try_from(next_end - start).unwrap_or(usize::MAX);
            let next_needed = needed.saturating_add((r.end - r.start) as usize);
            // Bound total bytes and never bridge large gaps left by zone-skipped groups.
            if next_span > cap || next_span > 2 * next_needed + 4096 {
                break;
            }
            end = next_end;
            needed = next_needed;
            take_len += 1;
        }
        if take_len < 2 {
            return Ok(Vec::new());
        }
        let span = usize::try_from(end - start).unwrap_or(usize::MAX);
        let bytes = self.file_read_at(start, span)?;
        if bytes.len() != span {
            return Err(
                self.corrupt_at(index.entry(first_g).offset, "G1: cluster chunks truncated")
            );
        }
        Ok(missed[..take_len]
            .iter()
            .map(|(g, r)| {
                let own: Arc<[u8]> =
                    bytes[(r.start - start) as usize..(r.end - start) as usize].into();
                (*g, own)
            })
            .collect())
    }

    /// Validates and (when `keep` is set) caches a chunk whose raw bytes were read earlier by
    /// [`RunHandle::read_cluster_column_bytes`], matching [`RunHandle::chunk_for_scan_read`]'s
    /// exact checks, cache entries, and `(chunk, read_from_file)` return value.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk_for_scan_read`].
    pub fn check_prefetched_chunk(
        &self,
        g: usize,
        c: ChunkId,
        own: Arc<[u8]>,
        keep: bool,
    ) -> Result<(Arc<CheckedChunk>, bool)> {
        if let Some(chunk) = self.peek_scan_chunk(g, c, keep) {
            return Ok((chunk, false));
        }
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        let mode = if keep {
            ChunkMode::Cached
        } else {
            ChunkMode::Scan
        };
        let chunk = Arc::new(self.check_chunk_with(g, c, mode, own, &index, &dir)?);
        if let (true, Some(cache)) = (keep, &self.cache) {
            let offset = index.entry(g).offset;
            cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
        }
        Ok((chunk, true))
    }

    /// A read-ahead hint for chunks `cs` of group `g` (those not cached, not empty): the file
    /// system may read them in the background ([`rizzdb_log::VfsReadFile::will_need`]), so a
    /// scan's next groups are in flight while it decodes this one (`file_hints` counts the
    /// ranges). Nothing is read here, and an error (the file not opened) is ignored: the later
    /// read reports it.
    pub fn will_need(&self, g: usize, cs: &[ChunkId]) {
        let (Some(index), Some(dir)) = (self.peek_index(), self.peek_dir()) else {
            return;
        };
        self.will_need_with(&index, &dir, g, cs);
    }

    pub(in crate::run) fn will_need_with(
        &self,
        index: &Index,
        dir: &GroupDir,
        g: usize,
        cs: &[ChunkId],
    ) {
        let Some(m) = dir.get(g) else {
            return;
        };
        let offset = index.entry(g).offset;
        for &c in cs {
            let r = m.chunk_range(c);
            let cached = self
                .cache
                .as_ref()
                .is_some_and(|cache| cache.peek_chunk(self.id(), offset, part_of(c)).is_some());
            if !r.is_empty() && !cached {
                rizzdb_core::profile::count(rizzdb_core::profile::Counter::FileHints, 1);
                self.file_will_need(dir.chunk_at(index, g, c), r.len() as u64);
            }
        }
    }

    /// A read-ahead hint for entries block `b` when not cached (`file_hints` counts the
    /// range), overlapping upcoming block reads on a latency-bound disk.
    pub(super) fn will_need_block_with(&self, index: &Index, b: usize) {
        let entry = index.entry(b);
        let cached = self
            .cache
            .as_ref()
            .is_some_and(|cache| cache.peek(self.id(), entry.offset).is_some());
        if entry.len > 0 && !cached {
            rizzdb_core::profile::count(rizzdb_core::profile::Counter::FileHints, 1);
            self.file_will_need(entry.offset, u64::from(entry.len));
        }
    }

    /// **Test support** (corruption tests): the file offset of chunk `c` of group `g`.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn chunk_offset(&self, g: usize, c: ChunkId) -> u64 {
        let index = self.load_index().expect("chunk_offset index");
        let dir = self
            .load_dir_with_index(true, Some(&index))
            .expect("chunk_offset dir");
        dir.chunk_at(&index, g, c)
    }

    /// Debug checks only: chunk `c` of group `g` read and fully checked, without the cache
    /// and without counters.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    #[cfg(debug_assertions)]
    pub fn read_chunk_unaccounted(&self, g: usize, c: ChunkId) -> Result<CheckedChunk> {
        let index = self.load_index_as(false)?;
        let dir = self.load_dir_with_index(false, Some(&index))?;
        self.read_chunk_with(g, c, ChunkMode::Unaccounted, &index, &dir)
    }

    /// Reads and checks chunk `c` of group `g` (rules G1, G3–G14 by chunk; the full check in
    /// every mode but `Scan`).
    pub(super) fn read_chunk_with(
        &self,
        g: usize,
        c: ChunkId,
        mode: ChunkMode,
        index: &Index,
        dir: &GroupDir,
    ) -> Result<CheckedChunk> {
        let offset = index.entry(g).offset;
        let corrupt = |r: String| self.corrupt_at(offset, format!("{r} (chunk {c:?})"));
        let (Some(m), BlockFormat::Columns(_)) = (dir.get(g), &self.format) else {
            return Err(self.corrupt_at(offset, "a chunk of a run without groups"));
        };
        let range = m.chunk_range(c);
        if range.is_empty() {
            return Err(corrupt("G1: the chunk is absent".into()));
        }
        let mut bytes: Arc<[u8]> = std::iter::repeat_n(0u8, range.len()).collect();
        let buf = Arc::get_mut(&mut bytes).expect("unique chunk buffer");
        if self.file_read_into(dir.chunk_at(index, g, c), buf)? != range.len() {
            return Err(corrupt("G1: chunk truncated".into()));
        }
        self.check_chunk_with(g, c, mode, bytes, index, dir)
    }

    /// Streams and verifies every metadata block (index, Bloom filter, group directory) and every
    /// data block / column chunk in this run in bounded memory without populating `BlockCache`,
    /// returning the verified run byte length.
    ///
    /// # Errors
    ///
    /// `Error::StorageCorrupted` or `Error::Io` on any checksum, framing, or structural failure.
    pub fn verify_all_blocks(&self) -> Result<u64> {
        self.verify_all_blocks_cancellable(&|| Ok(()))
    }

    /// Like [`Self::verify_all_blocks`], polling `check_cancel` before each metadata block,
    /// column chunk, or data block so engine close or caller cancellation aborts promptly
    /// (`ADR-0101`).
    ///
    /// # Errors
    ///
    /// As [`Self::verify_all_blocks`], plus any error returned by `check_cancel`.
    pub fn verify_all_blocks_cancellable(
        &self,
        check_cancel: &dyn Fn() -> Result<()>,
    ) -> Result<u64> {
        check_cancel()?;
        let index = self.load_index_as(false)?;
        check_cancel()?;
        let _filter = self.load_filter_as(false)?;
        if self.meta.grouped {
            check_cancel()?;
            let dir = self.load_dir_with_index(false, Some(&index))?;
            for g in 0..dir.len() {
                check_cancel()?;
                let m = &dir[g];
                for ci in 0..m.chunk_lens.len() {
                    if m.chunk_lens[ci] == 0 {
                        continue;
                    }
                    check_cancel()?;
                    let cid = match ci {
                        0 => ChunkId::Sequences,
                        1 => ChunkId::Timestamps,
                        2 => ChunkId::Kinds,
                        n => ChunkId::Slot(u16::try_from(n - 3).expect("slot index fits u16")),
                    };
                    let _ = self.read_chunk_with(g, cid, ChunkMode::Unaccounted, &index, &dir)?;
                }
            }
        } else {
            for b in 0..self.meta.block_count {
                check_cancel()?;
                let _ = self.read_block_as_with(b, false, &index, None)?;
            }
        }
        Ok(self.run.file.len)
    }

    /// Chunks `cs` of group `g` (distinct), cached or read, fully checked and inserted, in the
    /// order asked: [`RunHandle::chunk`] for each, probing the cache once per chunk and reading
    /// missed chunks through greedily coalesced spans (up to [`COALESCE_SPAN`] bytes and
    /// `4 * needed + 4096`) via `RunHandle::file_read_many_with`. Each chunk is counted
    /// once in `CacheStats::chunks_read`.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub fn chunks(&self, g: usize, cs: &[ChunkId]) -> Result<Vec<Arc<CheckedChunk>>> {
        self.chunks_with_cache(g, cs, true)
    }

    /// Like [`Self::chunks`], peeking the cache and skipping cache insertion on misses when
    /// `fill_cache` is `false`.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub(crate) fn chunks_with_cache(
        &self,
        g: usize,
        cs: &[ChunkId],
        fill_cache: bool,
    ) -> Result<Vec<Arc<CheckedChunk>>> {
        let index = self.load_index_as(fill_cache)?;
        let dir = self.load_dir_as(fill_cache)?;
        let offset = index.entry(g).offset;
        let mut out: Vec<Option<Arc<CheckedChunk>>> = Vec::with_capacity(cs.len());
        for &c in cs {
            let hit = self.cache.as_ref().and_then(|cache| {
                cache.count_chunk_read();
                if fill_cache {
                    cache.get_chunk(self.id(), offset, part_of(c))
                } else {
                    cache.peek_chunk(self.id(), offset, part_of(c))
                }
            });
            out.push(hit);
        }
        let missed: Vec<usize> = (0..cs.len()).filter(|&i| out[i].is_none()).collect();
        if missed.is_empty() {
            return Ok(out
                .into_iter()
                .map(|c| c.expect("every chunk hit"))
                .collect());
        }
        let mode = if fill_cache {
            ChunkMode::Cached
        } else {
            ChunkMode::NoFill
        };
        let Some(m) = dir.get(g) else {
            for &i in &missed {
                let chunk = Arc::new(self.read_chunk_with(g, cs[i], mode, &index, &dir)?);
                if fill_cache && let Some(cache) = &self.cache {
                    cache.insert_chunk(self.id(), offset, part_of(cs[i]), chunk.clone());
                }
                out[i] = Some(chunk);
            }
            return Ok(out
                .into_iter()
                .map(|c| c.expect("every chunk read"))
                .collect());
        };
        let mut to_read: Vec<(usize, std::ops::Range<u64>)> = Vec::with_capacity(missed.len());
        for &i in &missed {
            let r = m.chunk_range(cs[i]);
            if r.is_empty() {
                let chunk = Arc::new(self.read_chunk_with(g, cs[i], mode, &index, &dir)?);
                if fill_cache && let Some(cache) = &self.cache {
                    cache.insert_chunk(self.id(), offset, part_of(cs[i]), chunk.clone());
                }
                out[i] = Some(chunk);
            } else {
                let at = dir.chunk_at(&index, g, cs[i]);
                to_read.push((i, at..at + r.len() as u64));
            }
        }
        if !to_read.is_empty() {
            let spans = coalesce_chunk_ranges(to_read);
            let reqs: Vec<(u64, usize)> = spans
                .iter()
                .map(|s| (s.start, (s.end - s.start) as usize))
                .collect();
            let mut batch_err: Option<Error> = None;
            self.file_read_many_with(&reqs, |span_idx, res| {
                let span = &spans[span_idx];
                let bytes = match res {
                    Ok(b) => b,
                    Err(e) => {
                        batch_err = Some(e);
                        return std::ops::ControlFlow::Break(());
                    }
                };
                let want = (span.end - span.start) as usize;
                if bytes.len() != want {
                    batch_err = Some(self.corrupt_at(offset, "G1: chunks truncated"));
                    return std::ops::ControlFlow::Break(());
                }
                for (i, r) in &span.items {
                    let own: Arc<[u8]> = bytes
                        [(r.start - span.start) as usize..(r.end - span.start) as usize]
                        .into();
                    match self.check_chunk_with(g, cs[*i], mode, own, &index, &dir) {
                        Ok(checked) => {
                            let chunk = Arc::new(checked);
                            if fill_cache && let Some(cache) = &self.cache {
                                cache.insert_chunk(
                                    self.id(),
                                    offset,
                                    part_of(cs[*i]),
                                    chunk.clone(),
                                );
                            }
                            out[*i] = Some(chunk);
                        }
                        Err(e) => {
                            batch_err = Some(e);
                            return std::ops::ControlFlow::Break(());
                        }
                    }
                }
                std::ops::ControlFlow::Continue(())
            })?;
            if let Some(e) = batch_err {
                return Err(e);
            }
        }
        Ok(out
            .into_iter()
            .map(|c| c.expect("every chunk read"))
            .collect())
    }

    /// Prefetches distinct `(group, chunk)` pairs of this column run in one greedily coalesced
    /// [`RunHandle::file_read_many_with`] batch. Each distinct `(g, c)` is probed in the cache once
    /// (counted in `CacheStats::chunks_read`), validated with [`RunHandle::check_chunk_with`],
    /// inserted on a miss when `fill_cache` is true, and returned in a map for immediate use
    /// without a second cache lookup.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub(crate) fn prefetch_group_chunks_with_cache(
        &self,
        items: &[(usize, ChunkId)],
        fill_cache: bool,
    ) -> Result<FxMap<(usize, ChunkId), Arc<CheckedChunk>>> {
        let mode = if fill_cache {
            ChunkMode::Cached
        } else {
            ChunkMode::NoFill
        };
        let index = self.load_index_as(fill_cache)?;
        let dir = self.load_dir_as(fill_cache)?;
        let mut seen = FxSet::with_capacity(items.len());
        let mut out = FxMap::with_capacity(items.len());
        let mut to_read: Vec<((usize, ChunkId), std::ops::Range<u64>)> = Vec::new();
        for &(g, c) in items {
            if !seen.insert((g, c)) {
                continue;
            }
            let offset = index.entry(g).offset;
            if let Some(cache) = &self.cache {
                cache.count_chunk_read();
                let hit = if fill_cache {
                    cache.get_chunk(self.id(), offset, part_of(c))
                } else {
                    cache.peek_chunk(self.id(), offset, part_of(c))
                };
                if let Some(chunk) = hit {
                    out.insert((g, c), chunk);
                    continue;
                }
            }
            let Some(m) = dir.get(g) else {
                let chunk = Arc::new(self.read_chunk_with(g, c, mode, &index, &dir)?);
                if fill_cache && let Some(cache) = &self.cache {
                    cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
                }
                out.insert((g, c), chunk);
                continue;
            };
            let r = m.chunk_range(c);
            if r.is_empty() {
                let chunk = Arc::new(self.read_chunk_with(g, c, mode, &index, &dir)?);
                if fill_cache && let Some(cache) = &self.cache {
                    cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
                }
                out.insert((g, c), chunk);
                continue;
            }
            let at = dir.chunk_at(&index, g, c);
            to_read.push(((g, c), at..at + r.len() as u64));
        }
        if !to_read.is_empty() {
            let spans = coalesce_chunk_ranges(to_read);
            let reqs: Vec<(u64, usize)> = spans
                .iter()
                .map(|s| (s.start, (s.end - s.start) as usize))
                .collect();
            let mut batch_err: Option<Error> = None;
            self.file_read_many_with(&reqs, |span_idx, res| {
                let bytes = match res {
                    Ok(b) => b,
                    Err(e) => {
                        batch_err = Some(e);
                        return std::ops::ControlFlow::Break(());
                    }
                };
                if let Err(e) = self.finish_coalesced_chunk_span(
                    &spans[span_idx],
                    bytes,
                    &index,
                    &dir,
                    fill_cache,
                    &mut out,
                ) {
                    batch_err = Some(e);
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            })?;
            if let Some(e) = batch_err {
                return Err(e);
            }
        }
        Ok(out)
    }

    /// Validates, caches (when `fill_cache` is true), and inserts every `(group, chunk)` of a
    /// coalesced span slice read directly from an `IoBatch` `WorkSlab` into `out`.
    fn finish_coalesced_chunk_span(
        &self,
        span: &CoalescedSpan<(usize, ChunkId)>,
        bytes: &[u8],
        index: &Index,
        dir: &GroupDir,
        fill_cache: bool,
        out: &mut FxMap<(usize, ChunkId), Arc<CheckedChunk>>,
    ) -> Result<()> {
        let mode = if fill_cache {
            ChunkMode::Cached
        } else {
            ChunkMode::NoFill
        };
        let want = (span.end - span.start) as usize;
        if bytes.len() != want {
            let g = span.items[0].0.0;
            return Err(self.corrupt_at(index.entry(g).offset, "G1: chunks truncated"));
        }
        for ((g, c), r) in &span.items {
            let own: Arc<[u8]> =
                bytes[(r.start - span.start) as usize..(r.end - span.start) as usize].into();
            let chunk = Arc::new(self.check_chunk_with(*g, *c, mode, own, index, dir)?);
            if fill_cache && let Some(cache) = &self.cache {
                let offset = index.entry(*g).offset;
                cache.insert_chunk(self.id(), offset, part_of(*c), chunk.clone());
            }
            out.insert((*g, *c), chunk);
        }
        Ok(())
    }

    /// Prefetches distinct `(group, chunk)` pairs across multiple column runs in one cross-file
    /// [`RunHandle::file_read_many_files_with`] batch, coalescing adjacent misses within each run.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    #[allow(clippy::type_complexity)]
    pub(crate) fn prefetch_runs_group_chunks_with_cache(
        per_run: &[(&Arc<RunHandle>, Vec<(usize, ChunkId)>)],
        fill_cache: bool,
    ) -> Result<
        Vec<(
            rizzdb_log::files::FileId,
            FxMap<(usize, ChunkId), Arc<CheckedChunk>>,
        )>,
    > {
        if per_run.len() == 1 {
            let (run, items) = &per_run[0];
            return Ok(vec![(
                run.id(),
                run.prefetch_group_chunks_with_cache(items, fill_cache)?,
            )]);
        }
        let mode = if fill_cache {
            ChunkMode::Cached
        } else {
            ChunkMode::NoFill
        };
        let mut maps: Vec<FxMap<(usize, ChunkId), Arc<CheckedChunk>>> = per_run
            .iter()
            .map(|(_, items)| FxMap::with_capacity(items.len()))
            .collect();
        let mut run_meta: Vec<(Arc<Index>, Arc<GroupDir>)> = Vec::with_capacity(per_run.len());
        let mut reqs: Vec<(Arc<dyn rizzdb_log::VfsReadFile>, u64, usize)> = Vec::new();
        let mut pending: Vec<(usize, CoalescedSpan<(usize, ChunkId)>)> = Vec::new();
        for (run_idx, (run, items)) in per_run.iter().enumerate() {
            let index = run.load_index_as(fill_cache)?;
            let dir = run.load_dir_as(fill_cache)?;
            let out = &mut maps[run_idx];
            let mut seen = FxSet::with_capacity(items.len());
            let mut to_read: Vec<((usize, ChunkId), std::ops::Range<u64>)> = Vec::new();
            for &(g, c) in items {
                if !seen.insert((g, c)) {
                    continue;
                }
                let offset = index.entry(g).offset;
                if let Some(cache) = &run.cache {
                    cache.count_chunk_read();
                    let hit = if fill_cache {
                        cache.get_chunk(run.id(), offset, part_of(c))
                    } else {
                        cache.peek_chunk(run.id(), offset, part_of(c))
                    };
                    if let Some(chunk) = hit {
                        out.insert((g, c), chunk);
                        continue;
                    }
                }
                let Some(m) = dir.get(g) else {
                    let chunk = Arc::new(run.read_chunk_with(g, c, mode, &index, &dir)?);
                    if fill_cache && let Some(cache) = &run.cache {
                        cache.insert_chunk(run.id(), offset, part_of(c), chunk.clone());
                    }
                    out.insert((g, c), chunk);
                    continue;
                };
                let r = m.chunk_range(c);
                if r.is_empty() {
                    let chunk = Arc::new(run.read_chunk_with(g, c, mode, &index, &dir)?);
                    if fill_cache && let Some(cache) = &run.cache {
                        cache.insert_chunk(run.id(), offset, part_of(c), chunk.clone());
                    }
                    out.insert((g, c), chunk);
                    continue;
                }
                let at = dir.chunk_at(&index, g, c);
                to_read.push(((g, c), at..at + r.len() as u64));
            }
            if !to_read.is_empty() {
                let file = run.read_file()?;
                for span in coalesce_chunk_ranges(to_read) {
                    reqs.push((
                        Arc::clone(&file),
                        span.start,
                        (span.end - span.start) as usize,
                    ));
                    pending.push((run_idx, span));
                }
            }
            run_meta.push((index, dir));
        }
        if !reqs.is_empty() {
            let mem = per_run
                .iter()
                .find_map(|(run, _)| run.cache.as_ref().map(|c| c.memory()));
            let mut batch_err: Option<Error> = None;
            Self::file_read_many_files_with(mem, &reqs, |req_idx, res| {
                let (run_idx, ref span) = pending[req_idx];
                let bytes = match res {
                    Ok(b) => b,
                    Err(e) => {
                        batch_err = Some(e);
                        return std::ops::ControlFlow::Break(());
                    }
                };
                let (ref index, ref dir) = run_meta[run_idx];
                if let Err(e) = per_run[run_idx].0.finish_coalesced_chunk_span(
                    span,
                    bytes,
                    index,
                    dir,
                    fill_cache,
                    &mut maps[run_idx],
                ) {
                    batch_err = Some(e);
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            })?;
            if let Some(e) = batch_err {
                return Err(e);
            }
        }
        Ok(per_run
            .iter()
            .zip(maps)
            .map(|((run, _), map)| (run.id(), map))
            .collect())
    }

    /// Checks chunk `c` of group `g` from its `bytes` (rules G1, G3–G14 by chunk; the full
    /// check in every mode but `Scan`).
    fn check_chunk_with(
        &self,
        g: usize,
        c: ChunkId,
        mode: ChunkMode,
        bytes: Arc<[u8]>,
        index: &Index,
        dir: &GroupDir,
    ) -> Result<CheckedChunk> {
        let offset = index.entry(g).offset;
        let (Some(m), BlockFormat::Columns(specs)) = (dir.get(g), &self.format) else {
            return Err(self.corrupt_at(offset, "a chunk of a run without groups"));
        };
        if bytes.len() != m.chunk_range(c).len() {
            return Err(self.corrupt_at(offset, format!("G1: chunk truncated (chunk {c:?})")));
        }
        let full = mode != ChunkMode::Scan;
        let n = m.entries as usize;
        let keys = |bytes: Arc<[u8]>| {
            if full {
                PackedU64::full(bytes, n)
            } else {
                PackedU64::structural(bytes, n)
            }
        };
        Ok(match c {
            ChunkId::Sequences => {
                let k = keys(bytes)
                    .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?;
                check_sequences(&k, m)
                    .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?;
                CheckedChunk::Keys(k)
            }
            ChunkId::Timestamps => {
                let k = keys(bytes)
                    .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?;
                // Within a sequence's entries the timestamps descend: they need the sequences.
                let seqs = if m.distinct < m.entries {
                    Some(match mode {
                        ChunkMode::Cached => {
                            self.chunk_as_with(g, ChunkId::Sequences, false, index, dir)?
                        }
                        ChunkMode::NoFill => self.chunk_as_with_cache(
                            g,
                            ChunkId::Sequences,
                            false,
                            false,
                            index,
                            dir,
                        )?,
                        ChunkMode::Scan => {
                            self.chunk_for_scan_read_with(g, ChunkId::Sequences, false, index, dir)?
                                .0
                        }
                        ChunkMode::Unaccounted => Arc::new(self.read_chunk_with(
                            g,
                            ChunkId::Sequences,
                            mode,
                            index,
                            dir,
                        )?),
                    })
                } else {
                    None
                };
                check_timestamps(&k, seqs.as_deref().map(CheckedChunk::keys), m)
                    .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?;
                // G4 with the index: across a continuation the first is below the previous
                // group's last; the last is the index entry's.
                if m.continues
                    && k.get(0)
                        .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?
                        >= index.entry(g - 1).last_ts.get()
                {
                    return Err(self.corrupt_at(
                        offset,
                        format!("G4: a continuation's timestamp does not descend (chunk {c:?})"),
                    ));
                }
                let last = k
                    .get(n - 1)
                    .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?;
                if last != index.entry(g).last_ts.get() {
                    return Err(self.corrupt_at(
                        offset,
                        format!("G4: the last timestamp differs from the index (chunk {c:?})"),
                    ));
                }
                CheckedChunk::Keys(k)
            }
            ChunkId::Kinds => CheckedChunk::Kinds(
                PutBits::structural(bytes, n, m.puts as usize)
                    .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?,
            ),
            ChunkId::Slot(slot) => {
                let spec = specs[usize::from(slot)];
                let mut v = if full {
                    ValueChunk::full_zoned(bytes, spec, m.puts, m.zone(specs, usize::from(slot)))
                        .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?
                } else {
                    ValueChunk::structural(bytes, spec, m.puts)
                        .map_err(|r| self.corrupt_at(offset, format!("{r} (chunk {c:?})")))?
                };
                if v.encoding() == crate::encoding::Encoding::BlobMixed
                    && let Some(reader) = &self.blobs
                {
                    v.attach_blob_reader(Arc::clone(reader));
                }
                CheckedChunk::Slot(v)
            }
        })
    }

    /// Group `i`'s raw bytes with its directory entry (G1 for its length), read from the file
    /// without the cache (the cache holds chunks, not groups). Column runs only.
    pub fn read_raw(&self, i: usize) -> Result<RawGroup> {
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        let e = index.entry(i);
        let Some(meta) = dir.get(i) else {
            return Err(self.corrupt_at(e.offset, "read_raw of an entries run"));
        };
        let bytes = self.read_block_bytes_with(i, &index, Some(&dir))?;
        RawGroup::new(bytes.into(), meta.clone()).map_err(|r| self.corrupt_at(e.offset, r))
    }

    /// Checks a group's keys against the run (G3 and G4 with the index): the last entry is the
    /// index entry's, the first follows the previous group's last (across a continuation too:
    /// a lower timestamp), group 0 starts at `min_key`.
    pub fn check_keys(&self, i: usize, keys: &crate::colblock::BlockKeys) -> Result<()> {
        let index = self.load_index()?;
        let offset = index.entry(i).offset;
        let n = keys.sequences.len();
        let (first, last) = (row_key(keys.sequences[0]), row_key(keys.sequences[n - 1]));
        self.check_bounds_with(&index, i, (&first, keys.ts[0]), (&last, keys.ts[n - 1]))
            .map_err(|r| Error::StorageCorrupted {
                file: self.name.clone(),
                offset,
                reason: format!("G4: {r}"),
            })?;
        for &ts in &keys.ts {
            self.check_ts_range(ts)
                .map_err(|r| Error::StorageCorrupted {
                    file: self.name.clone(),
                    offset,
                    reason: format!("G4: {r}"),
                })?;
        }
        Ok(())
    }

    /// Checks that an entry timestamp falls within the run's declared `[min_ts, max_ts]` range.
    #[inline]
    fn check_ts_range(&self, ts: Timestamp) -> std::result::Result<(), &'static str> {
        if ts < self.props.min_ts || ts > self.props.max_ts {
            return Err("entry timestamp outside run [min_ts, max_ts]");
        }
        Ok(())
    }

    /// Checks block `i`'s first and last entries against the run (rule C4): the last is the
    /// index entry's, the first follows the previous block's last, and block 0 starts at
    /// `min_key` (the last block's last key is `max_key` through the index, checked at open).
    fn check_bounds_with(
        &self,
        index: &Index,
        i: usize,
        first: (&[u8], Timestamp),
        last: (&[u8], Timestamp),
    ) -> std::result::Result<(), &'static str> {
        let e = index.entry(i);
        if last.0 != e.last_key || last.1 != e.last_ts {
            return Err("last entry differs from the index");
        }
        if i > 0 {
            let p = index.entry(i - 1);
            if entry_cmp((p.last_key, p.last_ts), first) != Ordering::Less {
                return Err("first entry not after the previous block");
            }
        } else if first.0 != &*self.props.min_key {
            return Err("first key differs from min_key");
        }
        Ok(())
    }

    /// Whether an index tree's run may hold an entry starting with `prefix` (a tuple prefix;
    /// `hash` is [`key_hash`]`(prefix)`): its key range reaches keys with the prefix and its
    /// filter, over the entries' prefixes, passes it (counted as a filter probe).
    ///
    /// # Errors
    ///
    /// `Io` or `StorageCorrupted` if the Bloom filter must be reloaded and fails verification.
    pub fn may_contain_prefix(&self, prefix: &[u8], hash: u64) -> Result<bool> {
        let p = &self.props;
        if *p.max_key < *prefix || (*p.min_key > *prefix && !p.min_key.starts_with(prefix)) {
            return Ok(false);
        }
        let filter = self.load_filter_as(true)?;
        let passed = filter.may_contain(hash);
        if let Some(cache) = &self.cache {
            cache.count_filter_probe(passed);
        }
        Ok(passed)
    }

    /// Whether `key` may be in the run: inside `[min_key, max_key]` and passing the filter.
    ///
    /// # Errors
    ///
    /// `Io` or `StorageCorrupted` if the Bloom filter must be reloaded and fails verification.
    pub fn may_contain(&self, key: &[u8], hash: u64) -> Result<bool> {
        if !(*self.props.min_key <= *key && *key <= *self.props.max_key) {
            return Ok(false);
        }
        Ok(self.load_filter_as(true)?.may_contain(hash))
    }

    /// `StorageCorrupted` naming this run and data block `i`'s offset (a decode failure).
    /// Peeks cached/pinned index without disk I/O (falls back to offset `0` if evicted).
    pub fn corrupt_block(&self, i: usize, reason: impl std::fmt::Display) -> Error {
        let offset = self
            .peek_index()
            .filter(|idx| i < idx.count)
            .map_or(0, |idx| idx.entry(i).offset);
        Error::StorageCorrupted {
            file: self.name.clone(),
            offset,
            reason: reason.to_string(),
        }
    }

    /// Maps a [`rizzdb_core::DecodeError`] on data block `i` into [`Error`], preserving
    /// operational blob errors instead of wrapping them as [`Error::StorageCorrupted`].
    pub fn decode_err_block(&self, i: usize, err: rizzdb_core::DecodeError) -> Error {
        err.into_error(|reason| self.corrupt_block(i, reason))
    }

    /// Reads data block `i` into a buffer of its index length (one read directly into the
    /// caller's buffer, with no intermediate copy).
    fn read_block_bytes_with(
        &self,
        i: usize,
        index: &Index,
        dir: Option<&GroupDir>,
    ) -> Result<Vec<u8>> {
        let e = index.entry(i);
        // alloc-bounded: e.len is validated against run file length in Index::decode
        let mut bytes = vec![0; e.len as usize];
        if let Some(dir) = dir
            && !dir.group_is_contiguous(i)
        {
            // A group of a cluster: its chunks, each from its column's place.
            let m = &dir[i];
            for c in 0..m.chunk_lens.len() {
                let c = match c {
                    0 => ChunkId::Sequences,
                    1 => ChunkId::Timestamps,
                    2 => ChunkId::Kinds,
                    s => ChunkId::Slot(u16::try_from(s - 3).expect("slots fit a u16")),
                };
                let r = m.chunk_range(c);
                if r.is_empty() {
                    continue;
                }
                let want = r.len();
                if self.file_read_into(dir.chunk_at(index, i, c), &mut bytes[r])? != want {
                    return Err(self.corrupt_at(e.offset, "block truncated"));
                }
            }
            return Ok(bytes);
        }
        let n = self.file_read_into(e.offset, &mut bytes)?;
        if n != bytes.len() {
            return Err(self.corrupt_at(e.offset, "block truncated"));
        }
        Ok(bytes)
    }

    /// Reads and decodes data block `i` (one read, bypassing the cache); a CRC or decode failure,
    /// or a last entry that differs from the index's, is `StorageCorrupted` with the block's
    /// offset.
    pub fn read_block(&self, i: usize) -> Result<Block> {
        let index = self.load_index()?;
        let dir = if self.grouped() {
            Some(self.load_dir_as(true)?)
        } else {
            None
        };
        self.read_block_as_with(i, false, &index, dir.as_deref())
    }

    pub(super) fn read_block_as_with(
        &self,
        i: usize,
        eager: bool,
        index: &Index,
        dir: Option<&GroupDir>,
    ) -> Result<Block> {
        let bytes = self.read_block_bytes_with(i, index, dir)?;
        self.decode_block_with(i, bytes, eager, index, dir)
    }

    /// Data block `i` of a run of entries if the cache holds it: the lookup of
    /// [`RunHandle::block`] (counted as a hit or a miss, a hit promoted), without its read.
    pub fn block_if_cached(&self, i: usize) -> Option<Arc<Block>> {
        if self.grouped() {
            return None;
        }
        let cache = self.cache.as_ref()?;
        let index = self.peek_index()?;
        cache.get(self.id(), index.entry(i).offset)
    }

    pub(in crate::run) fn block_if_cached_with(
        &self,
        i: usize,
        index: &Index,
    ) -> Option<Arc<Block>> {
        if self.grouped() {
            return None;
        }
        self.cache.as_ref()?.get(self.id(), index.entry(i).offset)
    }

    /// Reads into `buf` (reused between calls: grown, never shrunk here) the data blocks of a
    /// run of entries from `first` on that lie one after another in the file, block `first`
    /// and then as many as fit `max` bytes, in one read. Returns each block's range in `buf`;
    /// none for a run of row groups (its scan reads chunks).
    ///
    /// # Errors
    ///
    /// `Io`; a short read is `StorageCorrupted` at block `first`.
    pub fn read_block_span(
        &self,
        first: usize,
        max: usize,
        buf: &mut Vec<u8>,
    ) -> Result<Vec<std::ops::Range<usize>>> {
        if self.grouped() || first >= self.block_count() {
            return Ok(Vec::new());
        }
        let index = self.load_index()?;
        self.read_block_span_with(first, max, buf, &index)
    }

    pub(in crate::run) fn read_block_span_with(
        &self,
        first: usize,
        max: usize,
        buf: &mut Vec<u8>,
        index: &Index,
    ) -> Result<Vec<std::ops::Range<usize>>> {
        if self.grouped() || first >= index.count {
            return Ok(Vec::new());
        }
        let start = index.entry(first).offset;
        let mut ranges = Vec::new();
        let mut end = start;
        for i in first..index.count {
            let e = index.entry(i);
            let len = u64::from(e.len);
            if e.offset != end || (i > first && end - start + len > max as u64) {
                break;
            }
            let at = usize::try_from(end - start).expect("a span fits usize");
            ranges.push(at..at + e.len as usize);
            end += len;
        }
        let span = usize::try_from(end - start).expect("a span fits usize");
        if buf.len() < span {
            // alloc-bounded: span is bounded by caller max (or single validated block e.len)
            buf.resize(span, 0);
        }
        if self.file_read_into(start, &mut buf[..span])? != span {
            return Err(self.corrupt_at(start, "block truncated"));
        }
        Ok(ranges)
    }

    /// Data block `i` of a run of entries from its `bytes` (read by
    /// [`RunHandle::read_block_span`]): decoded and checked as [`RunHandle::block`] does
    /// after its read, and inserted into the cache if `keep` ([`RunHandle::scan_keeps`]).
    ///
    /// # Errors
    ///
    /// As [`RunHandle::block`].
    pub fn block_from(&self, i: usize, bytes: Vec<u8>, keep: bool) -> Result<Arc<Block>> {
        let index = self.load_index()?;
        self.block_from_with(i, bytes, keep, &index)
    }

    pub(in crate::run) fn block_from_with(
        &self,
        i: usize,
        bytes: Vec<u8>,
        keep: bool,
        index: &Index,
    ) -> Result<Arc<Block>> {
        let block = Arc::new(self.decode_block_with(i, bytes, false, index, None)?);
        if keep && let Some(cache) = &self.cache {
            cache.insert(self.id(), index.entry(i).offset, block.clone());
        }
        Ok(block)
    }

    /// Decodes an uncached row-tree entries block `i` directly from `bytes` into `out` without
    /// copying the block or inserting it into the block cache, running the exact same CRC-32C,
    /// entry-order, row-framing and index-bound checks as [`RunHandle::block_from`].
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` naming block `i` and the check that failed.
    pub fn decode_row_block_into(
        &self,
        i: usize,
        bytes: &[u8],
        out: &mut super::super::RowBlockScratch,
    ) -> Result<()> {
        debug_assert!(self.tree == Tree::Rows && !self.grouped());
        let index = self.load_index()?;
        let offset = index.entry(i).offset;
        if self.entries_format == super::super::ENTRIES_COMPRESSED_FORMAT {
            out.decode_into_v3(bytes)
                .map_err(|r| self.corrupt_at(offset, r))?;
        } else {
            out.decode_into(bytes)
                .map_err(|r| self.corrupt_at(offset, r))?;
        }
        let last = out.len() - 1;
        let first_key = crate::key::row_key(out.seqs[0]);
        let last_key = crate::key::row_key(out.seqs[last]);
        self.check_bounds_with(
            &index,
            i,
            (&first_key, out.ts(0)),
            (&last_key, out.ts(last)),
        )
        .map_err(|r| self.corrupt_at(offset, r))?;
        for j in 0..out.len() {
            self.check_ts_range(out.ts(j))
                .map_err(|r| self.corrupt_at(offset, r))?;
        }
        Ok(())
    }

    /// Records `n` decoded row values in the block cache's stats counter, if a cache is attached.
    #[inline]
    pub fn count_entry_values_decoded(&self, n: u64) {
        if let Some(cache) = &self.cache {
            cache
                .entry_values_counter()
                .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Whether a scan of runs of `table_bytes` data bytes in all ([`RunHandle::data_bytes`])
    /// leaves its blocks in this run's cache: only when they take at most one part in
    /// [`SCAN_CACHE_SHARE`] of the capacity. The next scan of such a table finds its blocks;
    /// a scan of a larger one would pay an insert and an eviction per block and push out the
    /// blocks the point reads use, to keep a part that the next scan cannot rely on.
    pub fn scan_keeps(&self, table_bytes: u64) -> bool {
        self.cache
            .as_ref()
            .is_some_and(|cache| table_bytes.saturating_mul(SCAN_CACHE_SHARE) <= cache.capacity())
    }

    /// The bytes of chunks a scan may leave in this run's cache: one part in
    /// [`SCAN_CACHE_SHARE`] of its capacity (`0` without a cache).
    pub fn scan_cache_room(&self) -> u64 {
        self.cache
            .as_ref()
            .map_or(0, |cache| cache.scan_chunk_room())
    }

    fn finish_decoded_block(
        &self,
        i: usize,
        mut block: Block,
        eager: bool,
        index: &Index,
        offset: u64,
    ) -> Result<Block> {
        if !matches!(
            (&self.format, self.tree),
            (BlockFormat::Columns(_), Tree::Rows)
        ) && let Some(cache) = &self.cache
        {
            if eager && self.tree == Tree::Rows {
                let puts = (0..block.len()).filter(|j| block.is_put(*j)).count();
                cache
                    .entry_values_counter()
                    .fetch_add(puts as u64, std::sync::atomic::Ordering::Relaxed);
            }
            block.count_decodes_in(cache.entry_values_counter());
        }
        let last = block.len() - 1;
        self.check_bounds_with(
            index,
            i,
            (block.key(0), block.ts(0)),
            (block.key(last), block.ts(last)),
        )
        .map_err(|r| self.corrupt_at(offset, r))?;
        for j in 0..block.len() {
            self.check_ts_range(block.ts(j))
                .map_err(|r| self.corrupt_at(offset, r))?;
        }
        Ok(block)
    }

    pub(super) fn decode_block_slice(
        &self,
        i: usize,
        bytes: &[u8],
        eager: bool,
        index: &Index,
        dir: Option<&GroupDir>,
    ) -> Result<Block> {
        let offset = index.entry(i).offset;
        let block = match (&self.format, self.tree) {
            (BlockFormat::Columns(specs), Tree::Rows) => {
                let meta = dir
                    .and_then(|d| d.get(i))
                    .ok_or_else(|| self.corrupt_at(offset, "a group beyond the directory"))?;
                Block::decode_group(Arc::<[u8]>::from(bytes), specs, meta)
                    .map_err(|r| self.decode_err_at(offset, r))?
            }
            _ => match self.entries_format {
                super::super::ENTRIES_DELTA_FORMAT => Block::decode_v4_slice(bytes, self.tree)
                    .map_err(|r| self.corrupt_at(offset, r))?,
                super::super::ENTRIES_COMPRESSED_FORMAT => {
                    Block::decode_v3_slice(bytes, self.tree, eager)
                        .map_err(|r| self.corrupt_at(offset, r))?
                }
                _ => {
                    if eager {
                        Block::decode_eager(bytes.to_vec(), self.tree)
                            .map_err(|r| self.corrupt_at(offset, r))?
                    } else {
                        Block::decode_owned(bytes.to_vec(), self.tree)
                            .map_err(|r| self.corrupt_at(offset, r))?
                    }
                }
            },
        };
        self.finish_decoded_block(i, block, eager, index, offset)
    }

    pub(super) fn decode_block_with(
        &self,
        i: usize,
        bytes: Vec<u8>,
        eager: bool,
        index: &Index,
        dir: Option<&GroupDir>,
    ) -> Result<Block> {
        let offset = index.entry(i).offset;
        let block = match (&self.format, self.tree) {
            (BlockFormat::Columns(specs), Tree::Rows) => {
                let meta = dir
                    .and_then(|d| d.get(i))
                    .ok_or_else(|| self.corrupt_at(offset, "a group beyond the directory"))?;
                Block::decode_group(bytes.into(), specs, meta)
                    .map_err(|r| self.decode_err_at(offset, r))?
            }
            _ => match self.entries_format {
                super::super::ENTRIES_DELTA_FORMAT => Block::decode_v4_owned(bytes, self.tree)
                    .map_err(|r| self.corrupt_at(offset, r))?,
                super::super::ENTRIES_COMPRESSED_FORMAT => {
                    if eager {
                        Block::decode_v3_eager(bytes, self.tree)
                            .map_err(|r| self.corrupt_at(offset, r))?
                    } else {
                        Block::decode_v3_owned(bytes, self.tree)
                            .map_err(|r| self.corrupt_at(offset, r))?
                    }
                }
                _ => {
                    if eager {
                        Block::decode_eager(bytes, self.tree)
                            .map_err(|r| self.corrupt_at(offset, r))?
                    } else {
                        Block::decode_owned(bytes, self.tree)
                            .map_err(|r| self.corrupt_at(offset, r))?
                    }
                }
            },
        };
        self.finish_decoded_block(i, block, eager, index, offset)
    }
}
