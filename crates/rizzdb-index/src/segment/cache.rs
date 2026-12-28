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

    /// Reserves `len` bytes in `mem` before reading from VFS, returning a [`MeteredBuf`] that
    /// releases the reservation on drop (`ADR-0113`).
    ///
    /// Charges `MemoryClass::Cache` when the engine has a non-zero cache share (so cold cached
    /// blocks reclaim on demand and raw 32 KiB block reads do not starve decoded `Query` buffers
    /// on tight budgets), falling back to `MemoryClass::Query` when caching is disabled
    /// (`share(Cache) == 0`).
    pub(crate) fn read_at(
        &self,
        offset: u64,
        len: usize,
        mem: &Arc<MemoryManager>,
    ) -> Result<MeteredBuf> {
        let class = if mem.share(MemoryClass::Cache) > 0 {
            MemoryClass::Cache
        } else {
            MemoryClass::Query
        };
        let guard = mem.reserve_hard(class, len as u64)?;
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
