//! Object-safe cache bridge for decoded derived-index segment blocks (`ADR-0083`).
//!
//! `rizzdb-index` cannot depend on `rizzdb-lsm` (`cargo xtask check-disallowed`). Instead,
//! `rizzdb-seg` implements [`SegmentCache`] over the engine's shared `BlockCache` (governed
//! by `MemoryManager`, `ADR-0088`), while background merge/compaction readers pass
//! [`NoopSegmentCache`] so sequential merges never pollute the cache.

use std::any::Any;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use rizzdb_core::{MemoryClass, MemoryGuard, MemoryManager, Result};
use rizzdb_log::files::{FileId, FileKind};
use rizzdb_log::{FilePool, VfsReadFile};

/// Cache interface for decoded segment blocks keyed by `(file, offset, part)`.
pub trait SegmentCache: Send + Sync + fmt::Debug {
    /// Looks up a previously cached entry under `(file, offset, part)`.
    fn get_any(&self, file: FileId, offset: u64, part: u32) -> Option<Arc<dyn Any + Send + Sync>>;

    /// Inserts a cached entry with fixed decoded heap charge `charge` bytes.
    fn insert_any(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        value: Arc<dyn Any + Send + Sync>,
        charge: u64,
    );

    /// Evicts all listed `(offset, part)` keys of `file` when a retired segment is dropped.
    fn evict_file(&self, file: FileId, keys: &[(u64, u32)]);

    /// Evicts every cached entry belonging to `file` (used by segment readers with variable
    /// posting/position offsets such as FTS).
    fn evict_all_of_file(&self, file: FileId);

    /// Engine [`MemoryManager`] governing metered Roaring bitmap deserialization (`ADR-0113`).
    fn memory(&self) -> Arc<MemoryManager>;

    /// Optional shared [`FilePool`] bounding open `.run` and `.seg` OS file handles (`ADR-0106`).
    fn file_pool(&self) -> Option<Arc<FilePool>> {
        None
    }
}

/// Raw segment read buffer paired with its [`MemoryGuard`] so no `.seg` VFS read can allocate
/// an unbounded byte buffer without reserving in `MemoryManager` first (`ADR-0113`).
///
/// Backed by a fixed-capacity `Box<[u8]>` so the buffer can never grow beyond the bytes reserved
/// in `_guard`.
pub(crate) struct MeteredBuf {
    data: Box<[u8]>,
    len: usize,
    _guard: MemoryGuard,
}

impl MeteredBuf {
    pub(crate) fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }
}

impl Deref for MeteredBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

/// File-handle source for an immutable `.seg` reader (`ADR-0106`).
///
/// When a shared [`FilePool`] is attached via [`SegmentCache::file_pool`], the reader keeps its
/// compact metadata resident and borrows its OS handle from the pool on demand (so `.run` and
/// `.seg` files share one global FD cap). Otherwise (uncached streaming merges and standalone
/// unit tests), it owns its [`VfsReadFile`] directly.
pub(crate) enum SegmentFile {
    Owned(Box<dyn VfsReadFile>),
    Pooled {
        pool: Arc<FilePool>,
        id: FileId,
        len: u64,
    },
}

impl SegmentFile {
    pub(crate) fn from_open(
        cache: &dyn SegmentCache,
        id: FileId,
        len: u64,
        file: Box<dyn VfsReadFile>,
    ) -> Self {
        if let Some(pool) = cache.file_pool() {
            pool.insert(id, FileKind::IndexSegment, Arc::from(file));
            Self::Pooled { pool, id, len }
        } else {
            Self::Owned(file)
        }
    }

    /// Reserves `len` bytes for a transient raw VFS read buffer: prefers `MemoryClass::Cache`
    /// when caching is enabled (reclaiming cold cache blocks so 32 KiB+ raw reads do not starve
    /// tight decoded `Query`/`MaintenanceRecovery` shares), and falls back to `fallback` when
    /// `share(Cache) == 0` or `Cache` is temporarily throttled by post-spike hysteresis.
    pub(crate) fn reserve_raw_io(
        mem: &Arc<MemoryManager>,
        fallback: MemoryClass,
        len: u64,
    ) -> Result<rizzdb_core::MemoryGuard> {
        if fallback != MemoryClass::Cache
            && mem.share(MemoryClass::Cache) > 0
            && let Some(guard) = mem.try_reserve(MemoryClass::Cache, len)
        {
            return Ok(guard);
        }
        mem.reserve_hard(fallback, len)
    }

    /// Reserves `len` bytes in `mem` before reading from VFS, returning a [`MeteredBuf`] that
    /// releases the reservation on drop (`ADR-0113`).
    pub(crate) fn read_at(
        &self,
        offset: u64,
        len: usize,
        mem: &Arc<MemoryManager>,
    ) -> Result<MeteredBuf> {
        self.read_at_in(offset, len, mem, MemoryClass::Query)
    }

    /// Like [`Self::read_at`], falling back to `class` for raw read buffering when `Cache` is
    /// disabled (`share(Cache) == 0`) or throttled by hysteresis.
    pub(crate) fn read_at_in(
        &self,
        offset: u64,
        len: usize,
        mem: &Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<MeteredBuf> {
        let guard = Self::reserve_raw_io(mem, class, len as u64)?;
        let data = match self {
            Self::Owned(f) => f.read_at(offset, len)?,
            Self::Pooled {
                pool,
                id,
                len: file_len,
            } => {
                let f = pool.get(*id, FileKind::IndexSegment, *file_len)?;
                f.read_at(offset, len)?
            }
        };
        let actual_len = data.len();
        Ok(MeteredBuf {
            data: data.into_boxed_slice(),
            len: actual_len,
            _guard: guard,
        })
    }

    fn dispatch_batch<F>(
        reqs: &[(&dyn VfsReadFile, u64, usize)],
        mem: &Arc<MemoryManager>,
        on_complete: F,
    ) -> Result<rizzdb_log::IoBatchSummary>
    where
        F: FnMut(usize, Result<&[u8]>) -> std::ops::ControlFlow<()>,
    {
        const MAX_SEG_WORK_SLABS: usize = 4;
        let arb = mem.arbitrator();
        let slab_len = arb.slab_bytes().max(1);
        let eligible_bytes = reqs
            .iter()
            .map(|&(_, _, len)| len)
            .filter(|&len| len <= slab_len)
            .fold(0usize, usize::saturating_add);
        let want = if eligible_bytes == 0 {
            0
        } else {
            eligible_bytes
                .div_ceil(slab_len)
                .clamp(1, MAX_SEG_WORK_SLABS)
        };
        let mut slabs = Vec::with_capacity(want.min(MAX_SEG_WORK_SLABS));
        for _ in 0..want {
            match arb.try_claim_work_slab() {
                Ok(slab) => slabs.push(slab),
                Err(_) => break,
            }
        }
        // Any request that cannot fit into a claimed WorkSlab (either because no slab could be
        // claimed or because `len > max_slab_len`) falls back to one sequential `read_at` buffer
        // at a time inside `read_batch_into_slabs`; reserve the peak fallback buffer up front so
        // `ADR-0113` stays enforced even under tight budgets.
        let max_slab = slabs
            .iter()
            .map(rizzdb_core::WorkSlab::len)
            .max()
            .unwrap_or(0);
        let fallback_peak = reqs
            .iter()
            .map(|&(_, _, len)| len)
            .filter(|&len| len > max_slab)
            .max()
            .unwrap_or(0);
        let _fallback_guard = if fallback_peak > 0 {
            let class = if mem.share(MemoryClass::Cache) > 0 {
                MemoryClass::Cache
            } else {
                MemoryClass::Query
            };
            Some(mem.reserve_hard(class, fallback_peak as u64)?)
        } else {
            None
        };
        rizzdb_log::read_batch_into_slabs(reqs, &mut slabs, on_complete)
    }

    /// Reads multiple `(offset, len)` ranges from this `.seg` file via closure-scoped `IoBatch`
    /// over pre-reserved `WorkSlab`s (`ADR-0123`), delivering zero-copy `&[u8]` slices out of
    /// order to `on_complete`.
    pub(crate) fn read_many_into_slabs<F>(
        &self,
        ranges: &[(u64, usize)],
        mem: &Arc<MemoryManager>,
        on_complete: F,
    ) -> Result<rizzdb_log::IoBatchSummary>
    where
        F: FnMut(usize, Result<&[u8]>) -> std::ops::ControlFlow<()>,
    {
        const STACK_REQ_CAP: usize = 64;
        if ranges.is_empty() {
            return Ok(rizzdb_log::IoBatchSummary::default());
        }
        let pooled_guard;
        let file_ref: &dyn VfsReadFile = match self {
            Self::Owned(f) => &**f,
            Self::Pooled {
                pool,
                id,
                len: file_len,
            } => {
                pooled_guard = pool.get(*id, FileKind::IndexSegment, *file_len)?;
                &*pooled_guard
            }
        };
        if ranges.len() <= STACK_REQ_CAP {
            let mut stack_reqs = [(file_ref, 0u64, 0usize); STACK_REQ_CAP];
            for (dst, &(off, len)) in stack_reqs.iter_mut().zip(ranges.iter()) {
                *dst = (file_ref, off, len);
            }
            Self::dispatch_batch(&stack_reqs[..ranges.len()], mem, on_complete)
        } else {
            let reqs: Vec<(&dyn VfsReadFile, u64, usize)> = ranges
                .iter()
                .map(|&(off, len)| (file_ref, off, len))
                .collect();
            Self::dispatch_batch(&reqs, mem, on_complete)
        }
    }

    /// Reads `(segment_file, offset, len)` spans across one or more `.seg` files via
    /// closure-scoped `IoBatch` over pre-reserved `WorkSlab`s (`ADR-0123`).
    #[cfg(all(test, not(loom)))]
    pub(crate) fn read_many_files_into_slabs<F>(
        requests: &[(&SegmentFile, u64, usize)],
        mem: &Arc<MemoryManager>,
        on_complete: F,
    ) -> Result<rizzdb_log::IoBatchSummary>
    where
        F: FnMut(usize, Result<&[u8]>) -> std::ops::ControlFlow<()>,
    {
        if requests.is_empty() {
            return Ok(rizzdb_log::IoBatchSummary::default());
        }
        // Pin pooled `Arc<dyn VfsReadFile>` handles for the full closure scope.
        let mut pinned: Vec<Option<Arc<dyn VfsReadFile>>> = Vec::with_capacity(requests.len());
        for &(seg, _, _) in requests {
            match seg {
                Self::Owned(_) => pinned.push(None),
                Self::Pooled {
                    pool,
                    id,
                    len: file_len,
                } => pinned.push(Some(pool.get(*id, FileKind::IndexSegment, *file_len)?)),
            }
        }
        let mut reqs: Vec<(&dyn VfsReadFile, u64, usize)> = Vec::with_capacity(requests.len());
        for (idx, &(seg, off, len)) in requests.iter().enumerate() {
            let file_ref: &dyn VfsReadFile = match seg {
                Self::Owned(f) => &**f,
                Self::Pooled { .. } => &**pinned[idx].as_ref().expect("pinned handle"),
            };
            reqs.push((file_ref, off, len));
        }
        Self::dispatch_batch(&reqs, mem, on_complete)
    }

    pub(crate) fn close(self) {
        drop(self);
    }
}

impl Drop for SegmentFile {
    fn drop(&mut self) {
        if let Self::Pooled { pool, id, .. } = self {
            pool.forget(*id, FileKind::IndexSegment);
        }
    }
}

/// Typed lookup helper over [`SegmentCache`].
#[inline]
pub fn get_cached<T: Send + Sync + 'static>(
    cache: &dyn SegmentCache,
    file: FileId,
    offset: u64,
    part: u32,
) -> Option<Arc<T>> {
    cache
        .get_any(file, offset, part)
        .and_then(|v| v.downcast::<T>().ok())
}

/// Typed insert helper over [`SegmentCache`].
#[inline]
pub fn insert_cached<T: Send + Sync + 'static>(
    cache: &dyn SegmentCache,
    file: FileId,
    offset: u64,
    part: u32,
    value: Arc<T>,
    charge: u64,
) {
    cache.insert_any(file, offset, part, value, charge);
}

/// A cache that never stores anything (used by uncached compaction/merge streams, verification, and
/// unit tests), while still metering decoded Roaring bitmaps against `memory` (`ADR-0113`) and
/// optionally sharing the engine's [`FilePool`] (`ADR-0106`).
#[derive(Debug)]
pub struct NoopSegmentCache {
    memory: Arc<MemoryManager>,
    file_pool: Option<Arc<FilePool>>,
}

impl NoopSegmentCache {
    /// Creates an uncached segment adapter governed by `memory`.
    #[must_use]
    pub fn new(memory: Arc<MemoryManager>) -> Self {
        Self {
            memory,
            file_pool: None,
        }
    }

    /// Creates an uncached segment adapter governed by `memory` and borrowing OS handles from
    /// `file_pool` so sequential builds and verification respect `LsmConfig::max_open_runs`.
    #[must_use]
    pub fn with_file_pool(memory: Arc<MemoryManager>, file_pool: Arc<FilePool>) -> Self {
        Self {
            memory,
            file_pool: Some(file_pool),
        }
    }

    /// Creates an unbounded uncached adapter for standalone unit tests.
    #[cfg(test)]
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            memory: MemoryManager::unlimited(),
            file_pool: None,
        }
    }
}

impl SegmentCache for NoopSegmentCache {
    fn get_any(
        &self,
        _file: FileId,
        _offset: u64,
        _part: u32,
    ) -> Option<Arc<dyn Any + Send + Sync>> {
        None
    }

    fn insert_any(
        &self,
        _file: FileId,
        _offset: u64,
        _part: u32,
        _value: Arc<dyn Any + Send + Sync>,
        _charge: u64,
    ) {
    }

    fn evict_file(&self, _file: FileId, _keys: &[(u64, u32)]) {}

    fn evict_all_of_file(&self, _file: FileId) {}

    fn memory(&self) -> Arc<MemoryManager> {
        Arc::clone(&self.memory)
    }

    fn file_pool(&self) -> Option<Arc<FilePool>> {
        self.file_pool.clone()
    }
}
