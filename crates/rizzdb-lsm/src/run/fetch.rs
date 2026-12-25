//! Reads of a run through the cache: blocks, chunks, point reads and fetches.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rizzdb_core::{Column, Error, Result, Row, Timestamp, Value};

use super::{Block, GroupDir, Index, RunHandle, RunValue, Seek, Tree, Values};
#[cfg(doc)]
use crate::bloom::key_hash;
use crate::colblock::BlockFormat;
use crate::encoding::{PackedU64, ValueChunk};
use crate::group::{
    CheckedChunk, ChunkId, GroupMeta, PutBits, RawGroup, check_sequences, check_timestamps,
};
use crate::key::{entry_cmp, row_key, row_sequence};

/// How a chunk is read ([`RunHandle::read_chunk`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkMode {
    /// Fully checked, for the cache.
    Cached,
    /// Structurally checked, not inserted (scans).
    Scan,
    /// Fully checked, outside the cache and the counters (verification and debug checks).
    Unaccounted,
}

/// The widest skipped gap between adjacent requested chunks that [`RunHandle::chunks`] and
/// [`RunHandle::scan_chunks`] will bridge into one coalesced read.
pub const COALESCE_SPAN: usize = 64 * 1024;

/// Maximum total byte span of a single coalesced chunk read, bounding per-read memory while
/// allowing adjacent large chunks (e.g., FSST text slots in 2 MiB row groups) to coalesce.
pub const COALESCE_MAX_SPAN: usize = 512 * 1024;

/// Maximum distinct entries-run blocks loaded in one parallel `read_many` wave so memory stays
/// bounded even on wide batched lookups.
const PARALLEL_BLOCK_WINDOW: usize = 32;

/// Maximum touched row groups prefetched in one parallel `read_many` wave in
/// `multi_point_read_columns`, keeping peak chunk memory bounded.
pub(crate) const PARALLEL_PREFETCH_GROUPS: usize = 16;

/// One coalesced file read span covering one or more non-empty chunk ranges.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct CoalescedSpan<T> {
    start: u64,
    end: u64,
    needed: usize,
    items: Vec<(T, std::ops::Range<u64>)>,
}

/// Groups non-empty chunk file ranges into coalesced spans: sorts by file offset and greedily
/// merges consecutive ranges while the skipped gap stays within [`COALESCE_SPAN`], the combined
/// span stays within [`COALESCE_MAX_SPAN`], and `span <= 4 * needed + 4096`.
fn coalesce_chunk_ranges<T>(mut items: Vec<(T, std::ops::Range<u64>)>) -> Vec<CoalescedSpan<T>> {
    if items.is_empty() {
        return Vec::new();
    }
    items.sort_unstable_by_key(|(_, r)| (r.start, r.end));
    let mut spans: Vec<CoalescedSpan<T>> = Vec::new();
    for (tag, r) in items {
        let r_len = usize::try_from(r.end - r.start).unwrap_or(usize::MAX);
        if let Some(last) = spans.last_mut() {
            let gap = usize::try_from(r.start.saturating_sub(last.end)).unwrap_or(usize::MAX);
            let new_end = last.end.max(r.end);
            let new_span = usize::try_from(new_end - last.start).unwrap_or(usize::MAX);
            let new_needed = last.needed.saturating_add(r_len);
            if gap <= COALESCE_SPAN
                && new_span <= COALESCE_MAX_SPAN
                && new_span <= 4 * new_needed + 4096
            {
                last.end = new_end;
                last.needed = new_needed;
                last.items.push((tag, r));
                continue;
            }
        }
        spans.push(CoalescedSpan {
            start: r.start,
            end: r.end,
            needed: r_len,
            items: vec![(tag, r)],
        });
    }
    spans
}

/// The cache part of chunk `c` (`1 +` its index; part 0 is an entries block).
fn part_of(c: ChunkId) -> u32 {
    match c {
        ChunkId::Sequences => 1,
        ChunkId::Timestamps => 2,
        ChunkId::Kinds => 3,
        ChunkId::Slot(s) => 4 + u32::from(s),
    }
}

/// A scan leaves its blocks in the cache when the data blocks of the table's runs take at
/// most one part in this many of the cache's capacity: decoded blocks are charged about twice
/// their stored bytes, and the cache serves other tables and the point reads.
pub const SCAN_CACHE_SHARE: u64 = 4;

impl RunHandle {
    /// Data block `i`: from the cache if attached and cached, else read with
    /// [`RunHandle::read_block`] and inserted.
    pub fn block(&self, i: usize) -> Result<Arc<Block>> {
        self.block_as(i, false)
    }

    pub(super) fn block_with(&self, i: usize, index: &Index) -> Result<Arc<Block>> {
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
    pub(super) fn block_for_cursor_with(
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
        let corrupt = |r: String| self.corrupt_at(offset, r);
        let seqs = self.chunk_as_with(g, ChunkId::Sequences, false, index, dir)?;
        let tss = self.chunk_as_with(g, ChunkId::Timestamps, false, index, dir)?;
        let kinds = if m.clean {
            None
        } else {
            Some(self.chunk_as_with(g, ChunkId::Kinds, false, index, dir)?)
        };
        let mut keys = Vec::with_capacity((8 * n).min(1 << 20));
        for s in seqs.keys().to_vec().map_err(corrupt)? {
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
        .map_err(|r| corrupt(r.into()))?;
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
    fn chunk_as_with_cache(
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
        let chunk = Arc::new(self.read_chunk_with(g, c, ChunkMode::Cached, index, dir)?);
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
            return Err(self.corrupt_at(offset, "G1: chunks truncated".into()));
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
            return Err(self.corrupt_at(
                index.entry(first_g).offset,
                "G1: cluster chunks truncated".into(),
            ));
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

    pub(super) fn will_need_with(&self, index: &Index, dir: &GroupDir, g: usize, cs: &[ChunkId]) {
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
    fn will_need_block_with(&self, index: &Index, b: usize) {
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
    fn read_chunk_with(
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
            return Err(self.corrupt_at(offset, "a chunk of a run without groups".into()));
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
        let index = self.load_index_as(false)?;
        let _filter = self.load_filter_as(false)?;
        if self.meta.grouped {
            let dir = self.load_dir_with_index(false, Some(&index))?;
            for g in 0..dir.len() {
                let m = &dir[g];
                for ci in 0..m.chunk_lens.len() {
                    if m.chunk_lens[ci] == 0 {
                        continue;
                    }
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
                let _ = self.read_block(b)?;
            }
        }
        Ok(self.run.file.len)
    }

    /// Chunks `cs` of group `g` (distinct), cached or read, fully checked and inserted, in the
    /// order asked: [`RunHandle::chunk`] for each, probing the cache once per chunk and reading
    /// missed chunks through greedily coalesced spans (up to [`COALESCE_SPAN`] bytes and
    /// `4 * needed + 4096`) via [`rizzdb_log::VfsReadFile::read_many`]. Each chunk is counted
    /// once in `CacheStats::chunks_read`.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub fn chunks(&self, g: usize, cs: &[ChunkId]) -> Result<Vec<Arc<CheckedChunk>>> {
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        let offset = index.entry(g).offset;
        let mut out: Vec<Option<Arc<CheckedChunk>>> = Vec::with_capacity(cs.len());
        for &c in cs {
            let hit = self.cache.as_ref().and_then(|cache| {
                cache.count_chunk_read();
                cache.get_chunk(self.id(), offset, part_of(c))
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
        let Some(m) = dir.get(g) else {
            for &i in &missed {
                let chunk =
                    Arc::new(self.read_chunk_with(g, cs[i], ChunkMode::Cached, &index, &dir)?);
                if let Some(cache) = &self.cache {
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
                let chunk =
                    Arc::new(self.read_chunk_with(g, cs[i], ChunkMode::Cached, &index, &dir)?);
                if let Some(cache) = &self.cache {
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
            let buffers = self.file_read_many(&reqs)?;
            for (span, bytes) in spans.into_iter().zip(buffers) {
                let want = (span.end - span.start) as usize;
                if bytes.len() != want {
                    return Err(self.corrupt_at(offset, "G1: chunks truncated".into()));
                }
                if span.items.len() == 1 {
                    let (i, _) = span.items[0];
                    let chunk = Arc::new(self.check_chunk_with(
                        g,
                        cs[i],
                        ChunkMode::Cached,
                        bytes.into(),
                        &index,
                        &dir,
                    )?);
                    if let Some(cache) = &self.cache {
                        cache.insert_chunk(self.id(), offset, part_of(cs[i]), chunk.clone());
                    }
                    out[i] = Some(chunk);
                } else {
                    for (i, r) in span.items {
                        let own: Arc<[u8]> = bytes
                            [(r.start - span.start) as usize..(r.end - span.start) as usize]
                            .into();
                        let chunk = Arc::new(self.check_chunk_with(
                            g,
                            cs[i],
                            ChunkMode::Cached,
                            own,
                            &index,
                            &dir,
                        )?);
                        if let Some(cache) = &self.cache {
                            cache.insert_chunk(self.id(), offset, part_of(cs[i]), chunk.clone());
                        }
                        out[i] = Some(chunk);
                    }
                }
            }
        }
        Ok(out
            .into_iter()
            .map(|c| c.expect("every chunk read"))
            .collect())
    }

    /// Prefetches distinct `(group, chunk)` pairs of this column run in one greedily coalesced
    /// [`RunHandle::file_read_many`] batch. Each distinct `(g, c)` is probed in the cache once
    /// (counted in `CacheStats::chunks_read`), validated with [`RunHandle::check_chunk_with`],
    /// inserted on a miss, and returned in a map for immediate use without a second cache lookup.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    pub(crate) fn prefetch_group_chunks(
        &self,
        items: &[(usize, ChunkId)],
    ) -> Result<HashMap<(usize, ChunkId), Arc<CheckedChunk>>> {
        let index = self.load_index()?;
        let dir = self.load_dir_as(true)?;
        let mut seen = HashSet::with_capacity(items.len());
        let mut out = HashMap::with_capacity(items.len());
        let mut to_read: Vec<((usize, ChunkId), std::ops::Range<u64>)> = Vec::new();
        for &(g, c) in items {
            if !seen.insert((g, c)) {
                continue;
            }
            let offset = index.entry(g).offset;
            if let Some(cache) = &self.cache {
                cache.count_chunk_read();
                if let Some(chunk) = cache.get_chunk(self.id(), offset, part_of(c)) {
                    out.insert((g, c), chunk);
                    continue;
                }
            }
            let Some(m) = dir.get(g) else {
                let chunk =
                    Arc::new(self.read_chunk_with(g, c, ChunkMode::Cached, &index, &dir)?);
                if let Some(cache) = &self.cache {
                    cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
                }
                out.insert((g, c), chunk);
                continue;
            };
            let r = m.chunk_range(c);
            if r.is_empty() {
                let chunk =
                    Arc::new(self.read_chunk_with(g, c, ChunkMode::Cached, &index, &dir)?);
                if let Some(cache) = &self.cache {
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
            let buffers = self.file_read_many(&reqs)?;
            for (span, bytes) in spans.into_iter().zip(buffers) {
                self.finish_coalesced_chunk_span(span, bytes, &index, &dir, &mut out)?;
            }
        }
        Ok(out)
    }

    /// Validates, caches, and inserts every `(group, chunk)` of a coalesced span read into `out`.
    fn finish_coalesced_chunk_span(
        &self,
        span: CoalescedSpan<(usize, ChunkId)>,
        bytes: Vec<u8>,
        index: &Index,
        dir: &GroupDir,
        out: &mut HashMap<(usize, ChunkId), Arc<CheckedChunk>>,
    ) -> Result<()> {
        let want = (span.end - span.start) as usize;
        if bytes.len() != want {
            let g = span.items[0].0.0;
            return Err(self.corrupt_at(index.entry(g).offset, "G1: chunks truncated".into()));
        }
        if span.items.len() == 1 {
            let ((g, c), _) = span.items[0];
            let chunk = Arc::new(self.check_chunk_with(
                g,
                c,
                ChunkMode::Cached,
                bytes.into(),
                index,
                dir,
            )?);
            if let Some(cache) = &self.cache {
                let offset = index.entry(g).offset;
                cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
            }
            out.insert((g, c), chunk);
        } else {
            for ((g, c), r) in span.items {
                let own: Arc<[u8]> =
                    bytes[(r.start - span.start) as usize..(r.end - span.start) as usize].into();
                let chunk =
                    Arc::new(self.check_chunk_with(g, c, ChunkMode::Cached, own, index, dir)?);
                if let Some(cache) = &self.cache {
                    let offset = index.entry(g).offset;
                    cache.insert_chunk(self.id(), offset, part_of(c), chunk.clone());
                }
                out.insert((g, c), chunk);
            }
        }
        Ok(())
    }

    /// Prefetches distinct `(group, chunk)` pairs across multiple column runs in one cross-file
    /// [`RunHandle::file_read_many_files`] batch, coalescing adjacent misses within each run.
    ///
    /// # Errors
    ///
    /// As [`RunHandle::chunk`].
    #[allow(clippy::type_complexity)]
    pub(crate) fn prefetch_runs_group_chunks(
        per_run: &[(&Arc<RunHandle>, Vec<(usize, ChunkId)>)],
    ) -> Result<
        Vec<(
            rizzdb_log::files::FileId,
            HashMap<(usize, ChunkId), Arc<CheckedChunk>>,
        )>,
    > {
        if per_run.len() == 1 {
            let (run, items) = &per_run[0];
            return Ok(vec![(run.id(), run.prefetch_group_chunks(items)?)]);
        }
        let mut maps: Vec<HashMap<(usize, ChunkId), Arc<CheckedChunk>>> = per_run
            .iter()
            .map(|(_, items)| HashMap::with_capacity(items.len()))
            .collect();
        let mut run_meta: Vec<(Arc<Index>, Arc<GroupDir>)> = Vec::with_capacity(per_run.len());
        let mut reqs: Vec<(Arc<dyn rizzdb_log::VfsReadFile>, u64, usize)> = Vec::new();
        let mut pending: Vec<(usize, CoalescedSpan<(usize, ChunkId)>)> = Vec::new();
        for (run_idx, (run, items)) in per_run.iter().enumerate() {
            let index = run.load_index()?;
            let dir = run.load_dir_as(true)?;
            let out = &mut maps[run_idx];
            let mut seen = HashSet::with_capacity(items.len());
            let mut to_read: Vec<((usize, ChunkId), std::ops::Range<u64>)> = Vec::new();
            for &(g, c) in items {
                if !seen.insert((g, c)) {
                    continue;
                }
                let offset = index.entry(g).offset;
                if let Some(cache) = &run.cache {
                    cache.count_chunk_read();
                    if let Some(chunk) = cache.get_chunk(run.id(), offset, part_of(c)) {
                        out.insert((g, c), chunk);
                        continue;
                    }
                }
                let Some(m) = dir.get(g) else {
                    let chunk =
                        Arc::new(run.read_chunk_with(g, c, ChunkMode::Cached, &index, &dir)?);
                    if let Some(cache) = &run.cache {
                        cache.insert_chunk(run.id(), offset, part_of(c), chunk.clone());
                    }
                    out.insert((g, c), chunk);
                    continue;
                };
                let r = m.chunk_range(c);
                if r.is_empty() {
                    let chunk =
                        Arc::new(run.read_chunk_with(g, c, ChunkMode::Cached, &index, &dir)?);
                    if let Some(cache) = &run.cache {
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
            let buffers = Self::file_read_many_files(&reqs)?;
            for ((run_idx, span), bytes) in pending.into_iter().zip(buffers) {
                let (ref index, ref dir) = run_meta[run_idx];
                per_run[run_idx].0.finish_coalesced_chunk_span(
                    span,
                    bytes,
                    index,
                    dir,
                    &mut maps[run_idx],
                )?;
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
        let corrupt = |r: String| self.corrupt_at(offset, format!("{r} (chunk {c:?})"));
        let (Some(m), BlockFormat::Columns(specs)) = (dir.get(g), &self.format) else {
            return Err(self.corrupt_at(offset, "a chunk of a run without groups".into()));
        };
        if bytes.len() != m.chunk_range(c).len() {
            return Err(corrupt("G1: chunk truncated".into()));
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
                let k = keys(bytes).map_err(corrupt)?;
                check_sequences(&k, m).map_err(corrupt)?;
                CheckedChunk::Keys(k)
            }
            ChunkId::Timestamps => {
                let k = keys(bytes).map_err(corrupt)?;
                // Within a sequence's entries the timestamps descend: they need the sequences.
                let seqs = if m.distinct < m.entries {
                    Some(match mode {
                        ChunkMode::Cached => {
                            self.chunk_as_with(g, ChunkId::Sequences, false, index, dir)?
                        }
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
                    .map_err(corrupt)?;
                // G4 with the index: across a continuation the first is below the previous
                // group's last; the last is the index entry's.
                if m.continues && k.get(0).map_err(corrupt)? >= index.entry(g - 1).last_ts.get() {
                    return Err(corrupt(
                        "G4: a continuation's timestamp does not descend".into(),
                    ));
                }
                let last = k.get(n - 1).map_err(corrupt)?;
                if last != index.entry(g).last_ts.get() {
                    return Err(corrupt(
                        "G4: the last timestamp differs from the index".into(),
                    ));
                }
                CheckedChunk::Keys(k)
            }
            ChunkId::Kinds => CheckedChunk::Kinds(
                PutBits::structural(bytes, n, m.puts as usize).map_err(corrupt)?,
            ),
            ChunkId::Slot(slot) => {
                let spec = specs[usize::from(slot)];
                let mut v = if full {
                    ValueChunk::full_zoned(bytes, spec, m.puts, m.zone(specs, usize::from(slot)))
                        .map_err(corrupt)?
                } else {
                    ValueChunk::structural(bytes, spec, m.puts).map_err(corrupt)?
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
        let corrupt = |reason: String| Error::StorageCorrupted {
            file: self.name.clone(),
            offset: e.offset,
            reason,
        };
        let Some(meta) = dir.get(i) else {
            return Err(corrupt("read_raw of an entries run".into()));
        };
        let bytes = self.read_block_bytes_with(i, &index, Some(&dir))?;
        RawGroup::new(bytes.into(), meta.clone()).map_err(corrupt)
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
    pub fn corrupt_block(&self, i: usize, reason: String) -> Error {
        let offset = self
            .peek_index()
            .filter(|idx| i < idx.count)
            .map_or(0, |idx| idx.entry(i).offset);
        Error::StorageCorrupted {
            file: self.name.clone(),
            offset,
            reason,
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
                    return Err(self.corrupt_at(e.offset, "block truncated".into()));
                }
            }
            return Ok(bytes);
        }
        let n = self.file_read_into(e.offset, &mut bytes)?;
        if n != bytes.len() {
            return Err(self.corrupt_at(e.offset, "block truncated".into()));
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

    fn read_block_as_with(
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

    pub(super) fn block_if_cached_with(&self, i: usize, index: &Index) -> Option<Arc<Block>> {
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

    pub(super) fn read_block_span_with(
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
            buf.resize(span, 0);
        }
        if self.file_read_into(start, &mut buf[..span])? != span {
            return Err(self.corrupt_at(start, "block truncated".into()));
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

    pub(super) fn block_from_with(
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
        out: &mut super::RowBlockScratch,
    ) -> Result<()> {
        debug_assert!(self.tree == Tree::Rows && !self.grouped());
        let index = self.load_index()?;
        let offset = index.entry(i).offset;
        let corrupt = |reason: String| self.corrupt_at(offset, reason);
        if self.entries_format == super::ENTRIES_COMPRESSED_FORMAT {
            out.decode_into_v3(bytes).map_err(corrupt)?;
        } else {
            out.decode_into(bytes).map_err(corrupt)?;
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
        .map_err(|r| corrupt(r.into()))?;
        for j in 0..out.len() {
            self.check_ts_range(out.ts(j))
                .map_err(|r| corrupt(r.into()))?;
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

    fn decode_block_with(
        &self,
        i: usize,
        bytes: Vec<u8>,
        eager: bool,
        index: &Index,
        dir: Option<&GroupDir>,
    ) -> Result<Block> {
        let offset = index.entry(i).offset;
        let corrupt = |reason: String| self.corrupt_at(offset, reason);
        let block = match (&self.format, self.tree) {
            (BlockFormat::Columns(specs), Tree::Rows) => {
                let meta = dir
                    .and_then(|d| d.get(i))
                    .ok_or_else(|| corrupt("a group beyond the directory".into()))?;
                Block::decode_group(bytes.into(), specs, meta).map_err(corrupt)?
            }
            _ => {
                let mut block = match self.entries_format {
                    super::ENTRIES_DELTA_FORMAT => {
                        Block::decode_v4_owned(bytes, self.tree).map_err(corrupt)?
                    }
                    super::ENTRIES_COMPRESSED_FORMAT => {
                        if eager {
                            Block::decode_v3_eager(bytes, self.tree).map_err(corrupt)?
                        } else {
                            Block::decode_v3_owned(bytes, self.tree).map_err(corrupt)?
                        }
                    }
                    _ => {
                        if eager {
                            Block::decode_eager(bytes, self.tree).map_err(corrupt)?
                        } else {
                            Block::decode_owned(bytes, self.tree).map_err(corrupt)?
                        }
                    }
                };
                if let Some(cache) = &self.cache {
                    if eager && self.tree == Tree::Rows {
                        // An eager decode decodes every put value now (counted as decodes).
                        let puts = (0..block.len()).filter(|i| block.is_put(*i)).count();
                        cache
                            .entry_values_counter()
                            .fetch_add(puts as u64, std::sync::atomic::Ordering::Relaxed);
                    }
                    block.count_decodes_in(cache.entry_values_counter());
                }
                block
            }
        };
        let last = block.len() - 1;
        self.check_bounds_with(
            index,
            i,
            (block.key(0), block.ts(0)),
            (block.key(last), block.ts(last)),
        )
        .map_err(|r| corrupt(r.into()))?;
        for j in 0..block.len() {
            self.check_ts_range(block.ts(j))
                .map_err(|r| corrupt(r.into()))?;
        }
        Ok(block)
    }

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
                        None => block.build_row(i).map_err(|r| self.corrupt_at(offset, r))?,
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
    /// uncached blocks via `file_read_many_files`.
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
    /// misses are read in one [`RunHandle::file_read_many`] call (decoded and optionally inserted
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
            let buffers = self.file_read_many(&reqs)?;
            for ((pos, b, offset, want), bytes) in missed.into_iter().zip(buffers) {
                if bytes.len() != want {
                    return Err(self.corrupt_at(offset, "block truncated".into()));
                }
                let block = Arc::new(self.decode_block_with(b, bytes, false, index, None)?);
                if fill_cache && let Some(cache) = &self.cache {
                    cache.insert(self.id(), offset, block.clone());
                }
                out[pos] = Some(block);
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
        if self.supports_parallel_reads() && blocks.len() >= 2 {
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
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        let offset = index.entry(b).offset;
        let mut start_i = 0;
        for &(k, probed) in slice {
            let key = keys[k];
            let seek = Seek::At(key, at);
            let before = seek.before();
            let i = block.search_from(start_i, &before);
            start_i = i;
            if i < block.len() && block.key(i) == key {
                let value = match slots {
                    None => block.build_row(i).map_err(|r| self.corrupt_at(offset, r))?,
                    Some(slots) => block
                        .value_columns_with_blobs(i, slots, self.blobs.as_deref())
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
    /// [`RunHandle::file_read_many_files`].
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
                let buffers = Self::file_read_many_files(&reqs)?;
                for ((pos, run_idx, b, offset, want), bytes) in missed.into_iter().zip(buffers) {
                    let (run, ref index, _, _) = plans[run_idx];
                    if bytes.len() != want {
                        return Err(run.corrupt_at(offset, "block truncated".into()));
                    }
                    let block = Arc::new(run.decode_block_with(b, bytes, false, index, None)?);
                    if fill_cache && let Some(cache) = &run.cache {
                        cache.insert(run.id(), offset, block.clone());
                    }
                    loaded[pos] = Some(block);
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

    /// Cross-run batched [`RunHandle::get_sorted_with_cache`] over multiple disjoint entries runs
    /// of one level, prefetching uncached entry blocks across runs in parallel waves.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn get_sorted_multi_run_with_cache(
        run_groups: &[(&Arc<RunHandle>, Vec<usize>)],
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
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
        resolved: &mut [bool],
        gathered: &mut [bool],
        gathered_keys: &mut Vec<usize>,
        cols: &mut [Column],
        read: &mut Vec<(usize, Timestamp, Option<RunValue>)>,
    ) -> Result<()> {
        debug_assert!(!self.grouped(), "entries runs only");
        let (Some(index), hit_keys, blocks) =
            self.plan_entry_blocks(keys, hashes, pending, at, true)?
        else {
            return Ok(());
        };
        let mut missing = Vec::new();
        self.for_each_entry_block(&index, &blocks, true, |b, start, end, block| {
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
        resolved: &mut [bool],
        gathered: &mut [bool],
        gathered_keys: &mut Vec<usize>,
        cols: &mut [Column],
        read: &mut Vec<(usize, Timestamp, Option<RunValue>)>,
    ) -> Result<()> {
        let mut entry_plans = Vec::with_capacity(run_groups.len());
        for (run, group) in run_groups {
            debug_assert!(!run.grouped(), "entries runs only");
            if let (Some(index), hit_keys, blocks) =
                run.plan_entry_blocks(keys, hashes, group, at, true)?
                && !blocks.is_empty()
            {
                entry_plans.push((*run, index, hit_keys, blocks));
            }
        }
        let mut missing = Vec::new();
        Self::for_each_multi_run_entry_block(&entry_plans, true, |run_idx, b, start, end, block| {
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
            )
        })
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
    ) -> Result<()> {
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
                    .append_columns_with_blobs(i, wanted, cols, missing, self.blobs.as_deref())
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
                            .value_columns_with_blobs(i, slots, self.blobs.as_deref())
                            .map_err(|r| self.decode_err_at(offset, r))?
                            .map(|v| RunValue::Row(sparse_row(slots, v)));
                        resolved[k] = true;
                        read.push((k, block.ts(i), value));
                    }
                } else {
                    let value = if block.is_put(i) {
                        block
                            .value_columns_with_blobs(i, slots, self.blobs.as_deref())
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

/// Groups the column gather of a fetch (`multi_point_read_columns`) hints ahead of the one it
/// reads ([`RunHandle::will_need`]); as deep as a scan's hints.
pub const FETCH_HINT_AHEAD: usize = 8;

/// How a fetch finds its keys' positions in a group that is not dense (test hook:
/// `galloping_and_linear_fetch_agree`).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchSearch {
    /// By the rule (`k_g < distinct / 16`: galloping, else linear).
    Auto,
    /// Always galloping in the sequences chunk.
    Gallop,
    /// Always one linear pass over the decoded sequences.
    Linear,
}

// The two test hooks below exist only with the `testing` feature; their call sites go through
// `fetch_search` and `count_row_materialized`, which without it return the rule and do nothing.
#[cfg(feature = "testing")]
thread_local! {
    static FETCH_SEARCH: std::cell::Cell<FetchSearch> = const {
        std::cell::Cell::new(FetchSearch::Auto)
    };
    static ROWS_MATERIALIZED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// **Test only:** forces this thread's fetches to one way of finding positions.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn set_fetch_search(mode: FetchSearch) {
    FETCH_SEARCH.with(|m| m.set(mode));
}

/// **Test only:** rows this thread materialized from decoded row groups (run cursors'
/// `EntryRef::value`; `compaction_copies_values_without_rows`).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn rows_materialized() -> u64 {
    ROWS_MATERIALIZED.with(std::cell::Cell::get)
}

/// This thread's way of finding positions: [`FetchSearch::Auto`] unless a test forced one.
#[inline]
fn fetch_search() -> FetchSearch {
    #[cfg(feature = "testing")]
    return FETCH_SEARCH.with(std::cell::Cell::get);
    #[cfg(not(feature = "testing"))]
    FetchSearch::Auto
}

/// Counts a row materialized from a decoded row group (a no-op without `testing`).
#[inline]
pub(super) fn count_row_materialized() {
    #[cfg(feature = "testing")]
    ROWS_MATERIALIZED.with(|n| n.set(n.get() + 1));
}

/// One group touched by a point read or a fetch: the chunks it has needed so far, read once
/// each and held while the group serves its keys, and the search position.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct Touched<'a> {
    run: &'a RunHandle,
    index: &'a Index,
    dir: &'a GroupDir,
    g: usize,
    fill_cache: bool,
    /// Whether positions are found by one linear pass (`linear`) or by galloping.
    linear_wanted: bool,
    linear: Option<Vec<u64>>,
    seqs: Option<Arc<CheckedChunk>>,
    ts: Option<Arc<CheckedChunk>>,
    kinds: Option<Arc<CheckedChunk>>,
    slots: Vec<Option<Arc<CheckedChunk>>>,
    /// The previous key's position (galloping and the linear pass start there).
    from: usize,
    #[cfg(debug_assertions)]
    dense_checked: bool,
}

impl<'a> Touched<'a> {
    /// Group `g` of `run`, which is to serve about `k_g` keys.
    fn new(
        run: &'a RunHandle,
        index: &'a Index,
        dir: &'a GroupDir,
        g: usize,
        k_g: usize,
        fill_cache: bool,
    ) -> Self {
        let m = &dir[g];
        let linear_wanted = match fetch_search() {
            FetchSearch::Auto => k_g >= (m.distinct as usize) / 16 && k_g > 1,
            FetchSearch::Gallop => false,
            FetchSearch::Linear => true,
        };
        Self {
            run,
            index,
            dir,
            g,
            fill_cache,
            linear_wanted,
            linear: None,
            seqs: None,
            ts: None,
            kinds: None,
            slots: vec![None; usize::from(m.slots)],
            from: 0,
            #[cfg(debug_assertions)]
            dense_checked: false,
        }
    }

    fn meta(&self) -> &'a GroupMeta {
        &self.dir[self.g]
    }

    fn corrupt(&self, reason: String) -> Error {
        self.run.corrupt_at(self.index.entry(self.g).offset, reason)
    }

    fn held(
        run: &RunHandle,
        index: &Index,
        dir: &GroupDir,
        g: usize,
        fill_cache: bool,
        cell: &mut Option<Arc<CheckedChunk>>,
        c: ChunkId,
    ) -> Result<Arc<CheckedChunk>> {
        if let Some(chunk) = cell {
            return Ok(chunk.clone());
        }
        let chunk = run.chunk_as_with_cache(g, c, true, fill_cache, index, dir)?;
        *cell = Some(chunk.clone());
        Ok(chunk)
    }

    fn seqs(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.seqs,
            ChunkId::Sequences,
        )
    }

    fn ts(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.ts,
            ChunkId::Timestamps,
        )
    }

    fn kinds(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.kinds,
            ChunkId::Kinds,
        )
    }

    fn slot(&mut self, c: usize) -> Result<Arc<CheckedChunk>> {
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit"));
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.slots[c],
            id,
        )
    }

    /// The sequence at entry `i`.
    fn seq_at(&mut self, i: usize) -> Result<u64> {
        let m = self.meta();
        if m.dense() {
            return Ok(m.first_seq + i as u64);
        }
        if let Some(v) = &self.linear {
            return Ok(v[i]);
        }
        let seqs = self.seqs()?;
        seqs.keys().get(i).map_err(|r| self.corrupt(r))
    }

    /// The first entry at or after the previous key's position whose sequence is `≥ s`.
    fn position(&mut self, s: u64) -> Result<usize> {
        if self.linear_wanted && self.linear.is_none() {
            let seqs = self.seqs()?;
            let k = seqs.keys();
            let v = (0..k.len())
                .map(|i| k.get(i))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|r| self.corrupt(r))?;
            self.linear = Some(v);
        }
        let from = self.from;
        if let Some(v) = &self.linear {
            let mut p = from;
            while p < v.len() && v[p] < s {
                p += 1;
            }
            return Ok(p);
        }
        let seqs = self.seqs()?;
        seqs.keys().gallop(from, s).map_err(|r| self.corrupt(r))
    }

    /// Debug builds (G15): a dense group's sequences are `first_seq + i`, checked once
    /// per touched group by an unaccounted read of its sequences chunk (G3 with `distinct =
    /// entries` and the ends implies it).
    #[cfg(debug_assertions)]
    fn check_dense(&mut self) -> Result<()> {
        if !self.dense_checked {
            self.run.read_chunk_with(
                self.g,
                ChunkId::Sequences,
                ChunkMode::Unaccounted,
                self.index,
                self.dir,
            )?;
            self.dense_checked = true;
        }
        Ok(())
    }

    /// The first entry of sequence `s` in this group, if it holds one: its computed position
    /// in a dense group, else found from the previous key's position.
    fn locate(&mut self, s: u64) -> Result<Option<usize>> {
        let m = self.meta();
        if s < m.first_seq || s > m.last_seq {
            return Ok(None);
        }
        if m.dense() {
            #[cfg(debug_assertions)]
            self.check_dense()?;
            return Ok(Some(
                usize::try_from(s - m.first_seq).expect("within the group"),
            ));
        }
        let p = self.position(s)?;
        self.from = p;
        Ok((p < m.entries as usize && self.seq_at(p)? == s).then_some(p))
    }

    /// Entry `i`'s timestamp, from the timestamps chunk.
    fn ts_at(&mut self, i: usize) -> Result<Timestamp> {
        let ts = self.ts()?;
        ts.keys()
            .get(i)
            .map(Timestamp::new)
            .map_err(|r| self.corrupt(r))
    }

    /// The entry of sequence `s` deciding a read at `at` in this group, with its timestamp:
    /// the first of `s`'s entries with `ts ≤ at`. A clean group with `max_ts ≤ at` reads no
    /// timestamps and no kinds; its timestamp is then `max_ts` unless `need_ts` asks for the
    /// entry's own and `min_ts < max_ts` (a projected read does not use it).
    fn find(&mut self, s: u64, at: Timestamp, need_ts: bool) -> Result<Option<(usize, Timestamp)>> {
        let Some(p) = self.locate(s)? else {
            return Ok(None);
        };
        let m = self.meta();
        if m.clean {
            if m.max_ts <= at {
                let t = if need_ts && m.min_ts != m.max_ts {
                    self.ts_at(p)?
                } else {
                    m.max_ts
                };
                return Ok(Some((p, t)));
            }
            let t = self.ts_at(p)?;
            return Ok((t <= at).then_some((p, t)));
        }
        let n = m.entries as usize;
        let mut i = p;
        while i < n && self.seq_at(i)? == s {
            let t = self.ts_at(i)?;
            if t <= at {
                return Ok(Some((i, t)));
            }
            i += 1;
        }
        Ok(None)
    }

    /// Entry `i`'s value: `None` for a tombstone; else its row of the group's slots, or with
    /// `slots` those slots packed by [`sparse_row`] (a slot at or beyond the group's reads as
    /// absent: the default). Each value is decoded and checked as it is handed out
    /// (`ValueChunk::get`), and counted in `CacheStats::column_values_decoded`.
    fn value(&mut self, i: usize, slots: Option<&[usize]>) -> Result<Option<RunValue>> {
        let m = self.meta();
        let j = if m.clean {
            i
        } else {
            let kinds = self.kinds()?;
            let k = kinds.kinds();
            if !k.is_put(i) {
                return Ok(None);
            }
            k.rank(i)
        };
        let width = usize::from(m.slots);
        // The held chunk read in place (no `Arc` clone per value): preserve out-of-row `BlobRef`s
        // without reading `.blb` files (`ADR-0089`) so `update_columns` patches and `RowCache`
        // avoid unnecessary blob I/O and resolve only at the public `Txn` read boundary.
        let get =
            |t: &mut Self,
             c: usize|
             -> Result<(Value, Option<(rizzdb_core::BlobKind, rizzdb_core::BlobRef)>)> {
                if t.slots[c].is_none() {
                    t.slot(c)?;
                }
                let chunk = t.slots[c].as_ref().expect("held above");
                let vc = chunk.slot();
                if let Some(b) = vc.blob_ref_at(j) {
                    return Ok((Value::Null, Some(b)));
                }
                let v = vc
                    .get(j)
                    .map_err(|r| t.corrupt(format!("{r} (slot {c})")))?;
                Ok((v, None))
            };
        // A group of a cluster holds each column's chunk in another place: the chunks this
        // row still needs are hinted together, so a latency-bound disk has them in flight
        // while they are read one after another (ADR-0034, amendment of 2026-12-04).
        if !self.dir.group_is_contiguous(self.g) && self.slots.iter().any(Option::is_none) {
            let all: Vec<usize> = match slots {
                None => (0..width).collect(),
                Some(slots) => slots.iter().copied().filter(|c| *c < width).collect(),
            };
            let wanted: Vec<ChunkId> = all
                .into_iter()
                .filter(|c| self.slots[*c].is_none())
                .map(|c| ChunkId::Slot(u16::try_from(c).expect("slots fit")))
                .collect();
            if wanted.len() > 1 {
                self.run
                    .will_need_with(self.index, self.dir, self.g, &wanted);
            }
        }
        let (row, decoded) = match slots {
            None => {
                let mut values = Vec::with_capacity(width.min(4096));
                let mut blobs = Vec::new();
                for c in 0..width {
                    let (v, b) = get(self, c)?;
                    values.push(v);
                    if let Some((kind, bref)) = b {
                        blobs.push((u16::try_from(c).expect("slots fit"), kind, bref));
                    }
                }
                let row = if blobs.is_empty() {
                    Row::new(values)
                } else {
                    Row::with_blobs(values, blobs)
                };
                (row, width)
            }
            // The sparse row built in place (one allocation): as wide as the group's slots
            // allow up to the first slot past them, `sparse_row`'s rule.
            Some(slots) => {
                let row_width = slots
                    .iter()
                    .filter(|c| **c >= width)
                    .min()
                    .copied()
                    .unwrap_or_else(|| slots.iter().max().map_or(0, |m| m + 1));
                let mut row = vec![Value::Null; row_width];
                let mut blobs = Vec::new();
                let mut decoded = 0;
                for &c in slots {
                    if c < width {
                        let (v, b) = get(self, c)?;
                        if c < row_width {
                            row[c] = v;
                            if let Some((kind, bref)) = b {
                                blobs.push((u16::try_from(c).expect("slots fit"), kind, bref));
                            }
                        }
                        decoded += 1;
                    }
                }
                let row = if blobs.is_empty() {
                    Row::new(row)
                } else {
                    Row::with_blobs(row, blobs)
                };
                (row, decoded)
            }
        };
        if let Some(cache) = &self.run.cache {
            cache.count_column_values(decoded as u64);
        }
        Ok(Some(RunValue::Row(row)))
    }
}

/// A row holding the projected `values` of `slots` ([`Block::value_columns`]: `None` past the
/// stored row's width) such that [`Row::slot`](rizzdb_core::Row::slot) reads every requested
/// slot as it would on the whole row: the row is as wide as the stored one up to the first
/// slot past it (those read the default), and slots not requested hold `Null`.
pub fn sparse_row(slots: &[usize], values: Vec<Option<Value>>) -> Row {
    let width = slots
        .iter()
        .zip(&values)
        .filter(|(_, v)| v.is_none())
        .map(|(s, _)| *s)
        .min()
        .unwrap_or_else(|| slots.iter().max().map_or(0, |m| m + 1));
    let mut row = vec![Value::Null; width];
    for (s, v) in slots.iter().zip(values) {
        if let Some(v) = v
            && *s < width
        {
            row[*s] = v;
        }
    }
    Row::new(row)
}
