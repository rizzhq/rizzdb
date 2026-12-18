//! Object-safe cache bridge for decoded derived-index segment blocks (`ADR-0083`).
//!
//! `rizzdb-index` cannot depend on `rizzdb-lsm` (`cargo xtask check-disallowed`). Instead,
//! `rizzdb-txn` implements [`SegmentCache`] over the engine's shared `BlockCache` (governed
//! by `MemoryManager`, `ADR-0088`), while background merge/compaction readers pass
//! [`NoopSegmentCache`] so sequential merges never pollute the cache.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use rizzdb_log::files::FileId;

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

/// A cache that never stores anything (used by uncached compaction/merge streams and unit tests).
#[derive(Debug, Default)]
pub struct NoopSegmentCache;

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
}
