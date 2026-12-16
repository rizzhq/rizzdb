//! Scan counters: what a table-columns scan and its batch stream (the engine's `BatchStream`)
//! did, summed engine-wide into the engine's LSM statistics (`LsmStats::scan`; Relaxed,
//! measurement only) and per query through [`capture_scan_stats`].

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

macro_rules! scan_stats {
    ($($(#[$doc:meta])* $field:ident,)*) => {
        /// Counters of one or more scans. Every field counts from zero; [`ScanStats::add`] sums
        /// two sets, and [`ScanStats::since`] takes a difference of two engine-wide snapshots.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct ScanStats {
            $($(#[$doc])* pub $field: u64,)*
        }

        impl ScanStats {
            const FIELDS: usize = [$(stringify!($field)),*].len();

            /// The field names, in declaration order (report lines).
            pub const NAMES: [&'static str; Self::FIELDS] = [$(stringify!($field)),*];

            /// The fields in declaration order.
            pub fn values(&self) -> [u64; Self::FIELDS] {
                [$(self.$field),*]
            }

            fn from_values(values: [u64; Self::FIELDS]) -> Self {
                let mut it = values.into_iter();
                Self { $($field: it.next().unwrap_or(0),)* }
            }
        }
    };
}

scan_stats! {
    /// Format-2 groups in the scan's root at creation.
    groups_total,
    /// Groups skipped whole by their zone (no chunk read).
    groups_skipped,
    /// The `distinct` sequences of skipped groups and of excluded slices.
    rows_skipped,
    /// Groups the scan loaded.
    groups_loaded,
    /// Groups with at least one bulk slice.
    groups_bulk,
    /// Sequences in bulk slices, before visibility and the filter.
    rows_bulk,
    /// Groups with at least one locally resolved slice.
    groups_local,
    /// Sequences in locally resolved slices, before visibility and the filter.
    rows_local,
    /// Sequences decided by the cross-source merge.
    rows_merged,
    /// `rows_bulk + rows_local + rows_merged + rows_skipped`.
    rows_examined,
    /// Rows the scan returned (after visibility and the filter).
    rows_emitted,
    /// Chunks read from the cache or the file (column chunks or entries blocks).
    chunks_read,
    /// Value slots decoded.
    values_decoded,
    /// Value slots skipped (zone-excluded).
    values_skipped,
    /// `Value`s built for run cells by the merge (0 by design for typed format-2 merges).
    values_boxed,
    /// `Value`s built for memtable cells.
    mem_values,
    /// `ValueRange::matches` evaluations of the scan's filter.
    filter_evaluations,
    /// Rows a `BatchStream` handed over by moving a chunk's batch through.
    stream_rows_moved,
    /// Rows a `BatchStream` appended in bulk (`Column::append`).
    stream_rows_bulk,
    /// Cursor rows a `BatchStream` copied one at a time.
    stream_rows_per_row,
    /// Values (puts) covered by a completed fused check.
    values_checked_fused,
    /// Values (puts) of cache-peeked fully checked chunks decoded to their end.
    values_checked_cached,
    /// Fused checks abandoned (a non-contiguous slice or a dropped stream).
    fused_abandoned,
    /// Chunks structurally checked.
    chunks_checked_structural,
    /// Bytes whose CRC the scan checked.
    crc_bytes,
}

impl ScanStats {
    /// Adds `other` to `self`, field by field.
    pub fn add(&mut self, other: &Self) {
        let mut v = self.values();
        for (a, b) in v.iter_mut().zip(other.values()) {
            *a += b;
        }
        *self = Self::from_values(v);
    }

    /// `self − earlier`, field by field (saturating): the counts between two snapshots.
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        let mut v = self.values();
        for (a, b) in v.iter_mut().zip(earlier.values()) {
            *a = a.saturating_sub(b);
        }
        Self::from_values(v)
    }

    /// The fields as `name value` pairs separated by commas (report lines).
    pub fn line(&self) -> String {
        Self::NAMES
            .iter()
            .zip(self.values())
            .map(|(n, v)| format!("{n} {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The engine-wide sums behind the engine's `LsmStats::scan` (Relaxed; measurement only).
#[derive(Debug)]
pub struct ScanCounters([AtomicU64; ScanStats::FIELDS]);

impl Default for ScanCounters {
    fn default() -> Self {
        Self(std::array::from_fn(|_| AtomicU64::new(0)))
    }
}

impl ScanCounters {
    /// Adds one scan's or stream's counts, and records them in this thread's captures.
    pub fn add(&self, s: &ScanStats) {
        for (c, v) in self.0.iter().zip(s.values()) {
            if v != 0 {
                c.fetch_add(v, Ordering::Relaxed);
            }
        }
        record(s);
    }

    /// The sums so far (Relaxed loads).
    pub fn snapshot(&self) -> ScanStats {
        ScanStats::from_values(std::array::from_fn(|i| self.0[i].load(Ordering::Relaxed)))
    }
}

// thread-local: opt-in diagnostic scan counters; they never change a result.
thread_local! {
    /// The open captures of this thread, innermost last.
    static CAPTURES: RefCell<Vec<ScanStats>> = const { RefCell::new(Vec::new()) };
}

/// Adds `s` to every open capture of this thread. A scan dropped while the thread's locals are
/// being destroyed records nothing (`try_with`).
fn record(s: &ScanStats) {
    use rizzdb_core::profile::{Counter, count};
    count(Counter::ScanRowsExamined, s.rows_examined);
    count(Counter::ScanChunksRead, s.chunks_read);
    count(Counter::ScanValuesDecoded, s.values_decoded);
    count(Counter::ScanGroupsSkipped, s.groups_skipped);
    let _ = CAPTURES.try_with(|c| {
        for open in c.borrow_mut().iter_mut() {
            open.add(s);
        }
    });
}

/// Runs `f` and returns its result with the counters of the scans and streams that **ended**
/// (were dropped) on the calling thread inside it: other threads' scans, and scans this thread
/// ran before or after, are excluded. Captures nest: an outer capture includes an inner one's
/// counts.
pub fn capture_scan_stats<R>(f: impl FnOnce() -> R) -> (R, ScanStats) {
    /// Closes the capture even if `f` panics.
    struct Close;
    impl Drop for Close {
        fn drop(&mut self) {
            CAPTURES.with(|c| {
                c.borrow_mut().pop();
            });
        }
    }
    CAPTURES.with(|c| c.borrow_mut().push(ScanStats::default()));
    let close = Close;
    let r = f();
    let stats = CAPTURES.with(|c| c.borrow().last().copied().unwrap_or_default());
    drop(close);
    (r, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::disallowed_methods)] // a second thread, outside the engine
    fn captures_nest_and_see_only_their_thread() {
        let counters = ScanCounters::default();
        let one = ScanStats {
            rows_merged: 1,
            ..ScanStats::default()
        };
        let (((), inner), outer) = capture_scan_stats(|| {
            counters.add(&one);
            let r = capture_scan_stats(|| counters.add(&one));
            std::thread::scope(|s| {
                s.spawn(|| counters.add(&one));
            });
            r
        });
        assert_eq!(inner.rows_merged, 1);
        assert_eq!(outer.rows_merged, 2, "the other thread's scan is excluded");
        assert_eq!(counters.snapshot().rows_merged, 3);
        assert_eq!(counters.snapshot().since(&outer).rows_merged, 1);
        assert!(outer.line().starts_with("groups_total 0, "));
    }
}
