//! The profile of one query, like RocksDB's `PerfContext` or ClickHouse's `ProfileEvents`:
//! what the query read and where its time went.
//!
//! A query runs on its caller's thread, so the profile is thread-local. Inside [`capture`] the
//! engine's read paths add to [`Counter`]s ([`count`]) and time [`Phase`]s ([`timer`]); outside
//! one both cost a thread-local load and a branch. A timer wraps a call or a batch, never a
//! row. Phase times are exclusive: a phase timed inside another (a file read inside a fetch)
//! is taken out of the outer one, so the phases of a query sum to at most its total, and the
//! rest ([`QueryProfile::other_nanos`]) is the code no phase covers.
//!
//! Measurement only (ADR-0017): the wall clock read here decides nothing in the engine.

use std::cell::Cell;
use std::fmt;
use std::time::Instant;

macro_rules! names {
    ($(#[$doc:meta])* $name:ident { $($(#[$vdoc:meta])* $variant:ident => $text:literal,)* }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vdoc])* $variant,)*
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: [Self; [$($text),*].len()] = [$(Self::$variant),*];

            /// The name in reports and span attributes (`snake_case`).
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }
        }
    };
}

names! {
    /// A part of a query whose time is measured (module docs: exclusive times).
    Phase {
        /// Parsing, binding, rewriting and planning.
        Plan => "plan",
        /// A table scan handing out batches (the storage's merge and decode).
        Scan => "scan",
        /// Reads of rows by primary key.
        PointRead => "point_read",
        /// Reads of ordered-index entries (with the rows they fetch, unless projected away).
        OrderedRead => "ordered_read",
        /// Building a row set from sorted entries or matches.
        SetBuild => "set_build",
        /// A bitmap scan: the candidates of its conditions and the fetch of their rows.
        BitmapScan => "bitmap_scan",
        /// Facet counts from bitmaps (the candidates and the per-value intersections).
        FacetCount => "facet_count",
        /// The candidate rows of a facet request, fetched.
        FacetCandidates => "facet_candidates",
        /// A full-text match: postings, typo fallback, scores.
        FtsMatch => "fts_match",
        /// Rows fetched by row id.
        Fetch => "fetch",
        /// Filters and projections over batches.
        FilterProject => "filter_project",
        /// Sorting and Top-K.
        Sort => "sort",
        /// Grouping and aggregation.
        Aggregate => "aggregate",
        /// A join's build side: its hash table (or its keys for a key lookup).
        JoinBuild => "join_build",
        /// A join's probe and its output.
        JoinProbe => "join_probe",
        /// The result set made into rows.
        Materialize => "materialize",
        /// Run-file reads (a block-cache miss), with the storage's read call.
        FileRead => "file_read",
    }
}

names! {
    /// What a query counted.
    Counter {
        /// Block-cache lookups that found the block or chunk.
        BlockCacheHits => "block_cache_hits",
        /// Block-cache lookups that did not.
        BlockCacheMisses => "block_cache_misses",
        /// Reads of run files.
        FileReads => "file_reads",
        /// Bytes those reads returned.
        FileReadBytes => "file_read_bytes",
        /// Read-ahead hints given for run-file ranges (`VfsReadFile::will_need`).
        FileHints => "file_hints",
        /// Rows asked by primary key.
        PointReads => "point_reads",
        /// Ordered-index entries read.
        OrderedEntries => "ordered_entries",
        /// Rows fetched by row id (index, bitmap and facet reads).
        RowsFetched => "rows_fetched",
        /// Rows table scans handed to the operators.
        ScanRows => "scan_rows",
        /// Sequences column-table scans examined (`ScanStats::rows_examined`).
        ScanRowsExamined => "scan_rows_examined",
        /// Chunks or blocks table scans read (`ScanStats::chunks_read`).
        ScanChunksRead => "scan_chunks_read",
        /// Values table scans decoded (`ScanStats::values_decoded`).
        ScanValuesDecoded => "scan_values_decoded",
        /// Row groups table scans skipped by their zone (`ScanStats::groups_skipped`).
        ScanGroupsSkipped => "scan_groups_skipped",
        /// Batches the operators took from storage.
        Batches => "batches",
        /// Rows of facet candidate sets (`|E|`, summed over requests).
        FacetCandidates => "facet_candidates",
        /// Values facet counts counted (per counted column and value).
        FacetValues => "facet_values",
        /// Documents full-text matches matched.
        FtsMatches => "fts_matches",
        /// Rows sorts and Top-Ks took in.
        SortRows => "sort_rows",
        /// Rows aggregates took in.
        AggregateRows => "aggregate_rows",
        /// Rows of join build sides.
        JoinBuildRows => "join_build_rows",
        /// Rows of join probe sides.
        JoinProbeRows => "join_probe_rows",
        /// Bytes the query charged to the query memory pool (its free allowance included).
        MemoryBytes => "memory_bytes",
        /// Bytes written to temporary query spill files (`ADR-0080`).
        SpillBytes => "spill_bytes",
        /// Temporary query spill files created (`ADR-0080`).
        SpillFiles => "spill_files",
    }
}

const PHASES: usize = Phase::ALL.len();
const COUNTERS: usize = Counter::ALL.len();

struct State {
    /// Open captures on this thread.
    depth: Cell<u32>,
    counters: [Cell<u64>; COUNTERS],
    nanos: [Cell<u64>; PHASES],
    calls: [Cell<u64>; PHASES],
    /// Time of the timers that ended inside the innermost running timer.
    child_nanos: Cell<u64>,
}

// Opt-in diagnostic counters and timers of `capture`, never read to cancel or refuse a statement.
// thread-local: diagnostics only; they never change a result.
thread_local! {
    static STATE: State = const {
        State {
            depth: Cell::new(0),
            counters: [const { Cell::new(0) }; COUNTERS],
            nanos: [const { Cell::new(0) }; PHASES],
            calls: [const { Cell::new(0) }; PHASES],
            child_nanos: Cell::new(0),
        }
    };
}

/// Whether a capture is open on this thread (callers skip preparing a count otherwise).
#[inline]
pub fn active() -> bool {
    STATE.try_with(|s| s.depth.get() > 0).unwrap_or(false)
}

/// Adds `n` to `counter` of the captures open on this thread.
#[inline]
pub fn count(counter: Counter, n: u64) {
    let _ = STATE.try_with(|s| {
        if s.depth.get() > 0 {
            let c = &s.counters[counter as usize];
            c.set(c.get().wrapping_add(n));
        }
    });
}

/// A running phase; its time is recorded when it drops.
#[must_use = "the phase ends when the timer drops"]
pub struct Timer {
    /// `None` outside a capture.
    start: Option<Instant>,
    phase: Phase,
    /// The enclosing timer's `child_nanos` when this one started.
    outer_children: u64,
}

/// Starts timing `phase` until the returned timer drops (a no-op outside a capture).
#[inline]
#[allow(clippy::disallowed_methods)] // measurement only (module docs)
pub fn timer(phase: Phase) -> Timer {
    let outer_children = STATE
        .try_with(|s| (s.depth.get() > 0).then(|| s.child_nanos.replace(0)))
        .ok()
        .flatten();
    Timer {
        start: outer_children.map(|_| Instant::now()),
        phase,
        outer_children: outer_children.unwrap_or(0),
    }
}

/// Runs `f` as `phase`.
#[inline]
pub fn timed<R>(phase: Phase, f: impl FnOnce() -> R) -> R {
    let _t = timer(phase);
    f()
}

impl Drop for Timer {
    fn drop(&mut self) {
        let Some(start) = self.start else { return };
        let elapsed = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let _ = STATE.try_with(|s| {
            if s.depth.get() == 0 {
                return; // the capture ended first
            }
            let own = elapsed.saturating_sub(s.child_nanos.get());
            let i = self.phase as usize;
            s.nanos[i].set(s.nanos[i].get().saturating_add(own));
            s.calls[i].set(s.calls[i].get() + 1);
            s.child_nanos
                .set(self.outer_children.saturating_add(elapsed));
        });
    }
}

/// What one query (or any closure) did: its counters, its phases and its total time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryProfile {
    counters: [u64; COUNTERS],
    nanos: [u64; PHASES],
    calls: [u64; PHASES],
    total_nanos: u64,
}

impl QueryProfile {
    fn snapshot(s: &State) -> Self {
        Self {
            counters: std::array::from_fn(|i| s.counters[i].get()),
            nanos: std::array::from_fn(|i| s.nanos[i].get()),
            calls: std::array::from_fn(|i| s.calls[i].get()),
            total_nanos: 0,
        }
    }

    fn since(&self, earlier: &Self, total_nanos: u64) -> Self {
        Self {
            counters: std::array::from_fn(|i| self.counters[i].wrapping_sub(earlier.counters[i])),
            nanos: std::array::from_fn(|i| self.nanos[i].saturating_sub(earlier.nanos[i])),
            calls: std::array::from_fn(|i| self.calls[i].saturating_sub(earlier.calls[i])),
            total_nanos,
        }
    }

    /// The value of `counter`.
    pub fn counter(&self, counter: Counter) -> u64 {
        self.counters[counter as usize]
    }

    /// The exclusive time of `phase` in nanoseconds.
    pub fn phase_nanos(&self, phase: Phase) -> u64 {
        self.nanos[phase as usize]
    }

    /// How many times `phase` was timed.
    pub fn phase_calls(&self, phase: Phase) -> u64 {
        self.calls[phase as usize]
    }

    /// The time of the whole capture in nanoseconds.
    pub fn total_nanos(&self) -> u64 {
        self.total_nanos
    }

    /// The time no phase covers.
    pub fn other_nanos(&self) -> u64 {
        self.total_nanos
            .saturating_sub(self.nanos.iter().fold(0u64, |a, &n| a.saturating_add(n)))
    }

    /// The phases that ran, in declaration order: `(phase, exclusive nanoseconds, calls)`.
    pub fn phases(&self) -> impl Iterator<Item = (Phase, u64, u64)> + '_ {
        Phase::ALL
            .into_iter()
            .map(|p| (p, self.nanos[p as usize], self.calls[p as usize]))
            .filter(|&(_, _, calls)| calls > 0)
    }

    /// The counters that are not zero, in declaration order.
    pub fn counters(&self) -> impl Iterator<Item = (Counter, u64)> + '_ {
        Counter::ALL
            .into_iter()
            .map(|c| (c, self.counters[c as usize]))
            .filter(|&(_, n)| n > 0)
    }
}

/// Milliseconds with three decimals.
fn ms(nanos: u64) -> String {
    format!("{}.{:03}", nanos / 1_000_000, nanos % 1_000_000 / 1_000)
}

/// The `EXPLAIN ANALYZE` form: the total, a line per phase (longest first) and the counters.
impl fmt::Display for QueryProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Total: {} ms", ms(self.total_nanos))?;
        let mut phases: Vec<_> = self.phases().collect();
        phases.sort_by_key(|a| std::cmp::Reverse(a.1));
        writeln!(f, "Phases (exclusive):")?;
        for (p, nanos, calls) in phases {
            writeln!(f, "  {:<18}{:>12} ms  calls {calls}", p.name(), ms(nanos))?;
        }
        writeln!(f, "  {:<18}{:>12} ms", "(other)", ms(self.other_nanos()))?;
        write!(f, "Counters:")?;
        for (c, n) in self.counters() {
            write!(f, "\n  {:<22}{n:>12}", c.name())?;
        }
        Ok(())
    }
}

/// Runs `f` and returns its result with the profile of what it did on the calling thread.
/// Captures nest: an outer capture includes an inner one's counts and times.
#[allow(clippy::disallowed_methods)] // measurement only (module docs)
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, QueryProfile) {
    /// Closes the capture even if `f` panics; the outermost one clears the thread's state.
    struct Close;
    impl Drop for Close {
        fn drop(&mut self) {
            let _ = STATE.try_with(|s| {
                let depth = s.depth.get().saturating_sub(1);
                s.depth.set(depth);
                if depth == 0 {
                    for c in &s.counters {
                        c.set(0);
                    }
                    for c in s.nanos.iter().chain(&s.calls) {
                        c.set(0);
                    }
                    s.child_nanos.set(0);
                }
            });
        }
    }
    let before = STATE.with(|s| {
        s.depth.set(s.depth.get() + 1);
        QueryProfile::snapshot(s)
    });
    let close = Close;
    let start = Instant::now();
    let r = f();
    let total = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let profile = STATE.with(|s| QueryProfile::snapshot(s).since(&before, total));
    drop(close);
    (r, profile)
}

/// Runs `f` without recording what it does in the calling thread's open captures (work done
/// beside the measured statement, such as a check run). Their counts and times are as before
/// `f`, whatever it records or captures itself.
pub fn unrecorded<R>(f: impl FnOnce() -> R) -> R {
    /// The thread's state before `f`, put back even if `f` panics.
    struct Saved {
        depth: u32,
        counters: [u64; COUNTERS],
        nanos: [u64; PHASES],
        calls: [u64; PHASES],
        child_nanos: u64,
    }
    impl Drop for Saved {
        fn drop(&mut self) {
            let _ = STATE.try_with(|s| {
                s.depth.set(self.depth);
                for (c, v) in s.counters.iter().zip(self.counters) {
                    c.set(v);
                }
                for (c, v) in s.nanos.iter().zip(self.nanos) {
                    c.set(v);
                }
                for (c, v) in s.calls.iter().zip(self.calls) {
                    c.set(v);
                }
                s.child_nanos.set(self.child_nanos);
            });
        }
    }
    let saved = STATE.with(|s| {
        let saved = Saved {
            depth: s.depth.get(),
            counters: std::array::from_fn(|i| s.counters[i].get()),
            nanos: std::array::from_fn(|i| s.nanos[i].get()),
            calls: std::array::from_fn(|i| s.calls[i].get()),
            child_nanos: s.child_nanos.get(),
        };
        s.depth.set(0);
        saved
    });
    let r = f();
    drop(saved);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrecorded_work_leaves_the_open_capture_as_it_was() {
        let ((), p) = capture(|| {
            count(Counter::FileReads, 1);
            unrecorded(|| {
                count(Counter::FileReads, 5);
                let ((), inner) = capture(|| count(Counter::FileReads, 2));
                assert_eq!(inner.counter(Counter::FileReads), 2);
            });
            count(Counter::FileReads, 1);
        });
        assert_eq!(p.counter(Counter::FileReads), 2);
    }

    fn spin(nanos: u64) {
        #[allow(clippy::disallowed_methods)] // the test measures real time
        let t = Instant::now();
        while u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX) < nanos {
            std::hint::spin_loop();
        }
    }

    #[test]
    fn nothing_is_recorded_outside_a_capture() {
        count(Counter::FileReads, 3);
        drop(timer(Phase::Scan));
        assert!(!active());
        let ((), p) = capture(|| {});
        assert_eq!(p.counters().count(), 0);
        assert_eq!(p.phases().count(), 0);
    }

    #[test]
    fn phase_times_are_exclusive_and_sum_to_at_most_the_total() {
        let ((), p) = capture(|| {
            let _fetch = timer(Phase::Fetch);
            spin(2_000_000);
            for _ in 0..2 {
                let _read = timer(Phase::FileRead);
                count(Counter::FileReads, 1);
                spin(1_000_000);
            }
        });
        assert_eq!(p.counter(Counter::FileReads), 2);
        assert_eq!(p.phase_calls(Phase::FileRead), 2);
        assert_eq!(p.phase_calls(Phase::Fetch), 1);
        let (fetch, read) = (p.phase_nanos(Phase::Fetch), p.phase_nanos(Phase::FileRead));
        assert!(read >= 2_000_000, "{read}");
        assert!(
            (2_000_000..p.total_nanos() - read + 1).contains(&fetch),
            "{fetch}"
        );
        assert!(fetch + read <= p.total_nanos());
        assert_eq!(p.other_nanos(), p.total_nanos() - fetch - read);
        let text = p.to_string();
        assert!(
            text.contains("fetch") && text.contains("file_reads"),
            "{text}"
        );
    }

    #[test]
    fn captures_nest_and_clear_the_thread() {
        let (((), inner), outer) = capture(|| {
            count(Counter::PointReads, 1);
            timed(Phase::PointRead, || ());
            capture(|| {
                count(Counter::PointReads, 2);
                timed(Phase::PointRead, || ());
            })
        });
        assert_eq!(inner.counter(Counter::PointReads), 2);
        assert_eq!(inner.phase_calls(Phase::PointRead), 1);
        assert_eq!(outer.counter(Counter::PointReads), 3);
        assert_eq!(outer.phase_calls(Phase::PointRead), 2);
        let ((), next) = capture(|| {});
        assert_eq!(next.counter(Counter::PointReads), 0);
    }

    #[test]
    fn a_timer_that_outlives_its_capture_records_nothing() {
        let (t, _) = capture(|| timer(Phase::Sort));
        drop(t);
        let ((), p) = capture(|| {});
        assert_eq!(p.phase_calls(Phase::Sort), 0);
    }
}
