//! Reads of a run through the cache: blocks, chunks, point reads, and fetches.

mod io;
mod lookup;
mod search;

#[cfg(doc)]
use super::RunHandle;
use crate::group::ChunkId;

pub(in crate::run) use search::count_row_materialized;
pub use search::{FETCH_HINT_AHEAD, FetchSearch, sparse_row};
#[cfg(feature = "testing")]
pub use search::{rows_materialized, set_fetch_search};

/// How a chunk is read ([`RunHandle::read_chunk`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkMode {
    /// Fully checked, for the cache.
    Cached,
    /// Fully checked, not inserted into the cache (`ReadCache::NoFill`).
    NoFill,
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
