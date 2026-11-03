//! Generation builds: the next generation of a delta log for a compaction or a rewrite, built
//! outside every lock and handed over as a synchronous follower (Phase 11 spec, "Generation
//! swaps"; ADR 0016 amendment 3).
//!
//! A build copies the retained entries of a published root ([`GenerationBuild::start`]),
//! catches up from newer roots of the same generation ([`GenerationBuild::catch_up`]) and,
//! under the commit section, copies the last entries from the live writer
//! ([`GenerationBuild::into_follower`]); from then on the caller appends every version to the
//! live writer and to the follower, and the swap installs the follower in O(1).

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use nexdb_core::Timestamp;

use crate::log::DeltaWriter;
use crate::segment::Segment;
use crate::view::DeltaRoot;

/// What the next generation holds.
#[derive(Clone, Debug)]
pub enum SwapKind {
    /// Compaction at `T'` (the build's horizon): `segment` was built from the authority at
    /// `T'`; the delta keeps the entries with `ts > T'`, re-encoded against its dictionary.
    Compact {
        /// The new segment (`t0 = T'`), with the source's column types.
        segment: Arc<Segment>,
    },
    /// Rewrite (the delta prune) at `H` (the build's horizon): the same segment; per row the
    /// newest entry `≤ H` (tombstones kept, ADR 0007) and every entry `> H`, with a new
    /// overflow arena.
    Rewrite,
}

/// The source generation is gone (a swap, reset or disconnect replaced it): the build is
/// dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;

impl fmt::Display for Stale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the source generation of a generation build is gone")
    }
}

impl std::error::Error for Stale {}

/// The next generation of a delta log under construction (outside every lock until
/// [`GenerationBuild::into_follower`]).
pub struct GenerationBuild {
    writer: DeltaWriter,
    /// Generation of the source log.
    source: u64,
    horizon: Timestamp,
    /// Compaction (skip entries `≤ horizon`) or rewrite.
    compact: bool,
    /// Source entries `[0, copied)` are handled.
    copied: usize,
}

impl GenerationBuild {
    /// Copies the retained entries of `from[..from.len]` (outside every lock) into generation
    /// `generation`. `horizon` is `T'` for a compaction and `H` for a rewrite; entries
    /// appended to the source later must have `ts > horizon` for a rewrite to drop exactly
    /// [`DeltaRoot::reclaimable_at`] entries (a later entry `≤ horizon` is kept, which is
    /// still exact for every read at or above the horizon).
    ///
    /// # Panics
    ///
    /// Panics if a compaction's segment has other column types than the source, or
    /// `tail_bound` is 0.
    pub fn start(
        from: &DeltaRoot,
        horizon: Timestamp,
        kind: SwapKind,
        generation: u64,
        tail_bound: usize,
    ) -> Self {
        let (segment, compact) = match kind {
            SwapKind::Compact { segment } => {
                assert_eq!(
                    segment.types(),
                    from.segment.types(),
                    "a compaction keeps the column types"
                );
                (segment, true)
            }
            SwapKind::Rewrite => (from.segment.clone(), false),
        };
        let writer = DeltaWriter::new(segment, generation, from.chunk_entries, tail_bound);
        let mut build = Self {
            writer,
            source: from.generation,
            horizon,
            compact,
            copied: 0,
        };
        if compact {
            build.copy(from, 0..from.len);
        } else {
            // Per row, the newest entry at or below the horizon (the log is in ts order).
            let e = from.entries_at_or_below(horizon);
            let mut newest: HashMap<u64, usize> = HashMap::new();
            for i in 0..e {
                newest.insert(from.entry(i).0, i);
            }
            for i in 0..e {
                if newest.get(&from.entry(i).0) == Some(&i) {
                    build.writer.copy_entry(from, i);
                }
            }
            build.copy(from, e..from.len);
        }
        build.copied = from.len;
        build
    }

    /// Copies the source entries `range` (a compaction skips those `≤ horizon`).
    fn copy(&mut self, from: &DeltaRoot, range: std::ops::Range<usize>) {
        for i in range {
            if !(self.compact && from.entry(i).1 <= self.horizon.get()) {
                self.writer.copy_entry(from, i);
            }
        }
    }

    /// Copies `from[copied..from.len]`; returns the number of source entries handled.
    ///
    /// # Errors
    ///
    /// [`Stale`] if `from` is another generation than the source (or shorter than what was
    /// copied).
    pub fn catch_up(&mut self, from: &DeltaRoot) -> Result<usize, Stale> {
        if from.generation != self.source || from.len < self.copied {
            return Err(Stale);
        }
        let n = from.len - self.copied;
        self.copy(from, self.copied..from.len);
        self.copied = from.len;
        Ok(n)
    }

    /// Entries the follower registration would copy from the live writer.
    ///
    /// # Errors
    ///
    /// [`Stale`] if `from` writes another generation than the source.
    pub fn remaining(&self, from: &DeltaWriter) -> Result<usize, Stale> {
        if from.generation() != self.source {
            return Err(Stale);
        }
        from.len().checked_sub(self.copied).ok_or(Stale)
    }

    /// Under the commit section: copies the rest from the live writer and returns the
    /// follower, which from now on receives every append the live writer receives.
    ///
    /// # Errors
    ///
    /// [`Stale`] if `from` writes another generation than the source.
    pub fn into_follower(mut self, from: &DeltaWriter) -> Result<DeltaWriter, Stale> {
        self.remaining(from)?;
        self.catch_up(&from.root())?;
        Ok(self.writer)
    }

    /// Source entries handled so far.
    pub fn copied(&self) -> usize {
        self.copied
    }

    /// The generation of the source log.
    pub fn source_generation(&self) -> u64 {
        self.source
    }

    /// `T'` (compaction) or `H` (rewrite).
    pub fn horizon(&self) -> Timestamp {
        self.horizon
    }

    /// The generation being built.
    pub fn generation(&self) -> u64 {
        self.writer.generation()
    }

    /// Entries of the new generation so far.
    pub fn len(&self) -> usize {
        self.writer.len()
    }

    /// Whether the new generation has no entries yet.
    pub fn is_empty(&self) -> bool {
        self.writer.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nexdb_core::{RowId, Value};
    use proptest::prelude::*;

    use super::*;
    use crate::merge::Overlay;
    use crate::oracle::DeltaStore;
    use crate::runs::RunMergePolicy;
    use crate::view::tests::{
        TYPES, check_reads, commits, filter, id, image, row, segment_at, ts, version,
    };

    /// Builds the compaction segment at `t` from the oracle (the authority's stand-in).
    fn segment_from(d: &DeltaStore, seg: &Segment, t: Timestamp, block: usize) -> Arc<Segment> {
        let all: Vec<usize> = (0..TYPES.len()).collect();
        let (rows, _) = d.merge_scan(seg, t, &all, None, &Overlay::new());
        Arc::new(Segment::build(t, &TYPES, block, rows.rows()))
    }

    type Commit = BTreeMap<u64, Option<Vec<Value>>>;

    fn apply(w: &mut DeltaWriter, d: &mut DeltaStore, commit: &Commit, t: u64) {
        for (r, v) in commit {
            w.append(id(*r), ts(t), v.as_deref());
            d.apply(id(*r), ts(t), v.as_deref());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

        /// Phase 11 exit criteria 3 and 7: `start`, `catch_up`, `into_follower` and follower
        /// appends at random split points (with run merges on the source) equal the oracle's
        /// `after(T')` (compaction) and `prune(H)` (rewrite) at every snapshot at or above the
        /// new lower bound; the source root still answers as before; a rewrite keeps exactly
        /// the entries `reclaimable_at(H)` does not count.
        #[test]
        fn generation_builds_equal_the_oracle(
            base in prop::collection::vec(row("[a-d]{0,2}"), 0..40),
            block in prop_oneof![Just(1usize), Just(4), Just(1024)],
            chunk_entries in 1usize..=8,
            tail_bound in 1usize..=8,
            new_tail_bound in 1usize..=8,
            commits in commits(),
            splits in (0usize..=30, 0usize..=30, 0usize..=30),
            horizon in 0u64..40,
            compact in any::<bool>(),
            merges in any::<bool>(),
            columns in prop::collection::vec(0usize..5, 0..6),
            filter in filter(),
            own in prop::collection::btree_map(0u64..42, version(), 0..6),
        ) {
            let n = commits.len();
            let mut cuts = [splits.0.min(n), splits.1.min(n), splits.2.min(n)];
            cuts.sort_unstable();
            let [s0, s1, s2] = cuts;
            let seg = segment_at(5, base, block);
            let mut live = DeltaWriter::new(seg.clone(), 3, chunk_entries, tail_bound);
            let mut d = DeltaStore::for_segment(&seg);
            let policy = RunMergePolicy { fan_in: 2 };
            let step = |live: &mut DeltaWriter, d: &mut DeltaStore, k: usize| {
                apply(live, d, &commits[k], 6 + k as u64);
                if merges && let Some(m) = live.root().merge_runs(policy) {
                    live.install_merged_run(m);
                }
            };
            for k in 0..s0 {
                step(&mut live, &mut d, k);
            }
            // The horizon is at most the last commit when the build starts.
            let last_at_start = 5 + s0 as u64;
            let h = ts(horizon.min(last_at_start));
            let source = live.root();
            let at_start = d.clone();
            // T' = max(H, t0) for a compaction; the new lower bound is max(H, old lower).
            let lower = h.max(ts(5));
            let (kind, expected) = if compact {
                let new_seg = segment_from(&d, &seg, lower, block);
                (SwapKind::Compact { segment: new_seg.clone() }, Some(new_seg))
            } else {
                (SwapKind::Rewrite, None)
            };
            let mut build = GenerationBuild::start(&source, h, kind, 4, new_tail_bound);
            prop_assert_eq!(build.copied(), source.version_count());
            for k in s0..s1 {
                step(&mut live, &mut d, k);
            }
            let handled = build.catch_up(&live.root()).unwrap();
            prop_assert_eq!(handled, live.len() - source.version_count());
            for k in s1..s2 {
                step(&mut live, &mut d, k);
            }
            prop_assert_eq!(build.remaining(&live), Ok(live.len() - build.copied()));
            let mut follower = build.into_follower(&live).unwrap();
            prop_assert_eq!(follower.generation(), 4);
            // Registered: every commit appends to both.
            for (k, commit) in commits.iter().enumerate().skip(s2) {
                let t = 6 + k as u64;
                apply(&mut live, &mut d, commit, t);
                for (r, v) in commit {
                    follower.append(id(*r), ts(t), v.as_deref());
                }
            }
            let last = 5 + n as u64;
            let overlay: Overlay = own.into_iter().map(|(r, v)| (id(r), v)).collect();
            let f = filter.as_ref().map(|(c, r)| (*c, r));
            let root = follower.root();
            // Same answers as the source generation at every snapshot it covers.
            check_reads(&root, &d, &seg, (lower.get(), last), &columns, f, &overlay, !compact)?;
            if let Some(new_seg) = expected {
                prop_assert!(Arc::ptr_eq(&root.segment, &new_seg));
                let after = d.after(lower, &new_seg);
                prop_assert_eq!(root.version_count(), after.version_count());
                check_reads(&root, &after, &new_seg, (lower.get(), last), &columns, f, &overlay, true)?;
            } else {
                prop_assert!(Arc::ptr_eq(&root.segment, &seg));
                let mut pruned = d.clone();
                pruned.prune(h);
                prop_assert_eq!(root.version_count(), pruned.version_count());
                prop_assert_eq!(
                    root.version_count(),
                    live.len() - live.root().reclaimable_at(h)
                );
                check_reads(&root, &pruned, &seg, (lower.get(), last), &columns, f, &overlay, true)?;
            }
            // The source root loaded at the start still answers as before the swap.
            check_reads(&source, &at_start, &seg, (5, last_at_start), &columns, f, &overlay, true)?;
            prop_assert!(follower.seal_stats().max_sorted <= new_tail_bound);
        }
    }

    /// Concatenates `root.merge_cursor(t)` read in chunks of `size` and compares it with
    /// `merge_scan` of every column at `t`.
    fn check_merge_cursor(root: &DeltaRoot, t: u64, size: usize) -> Result<(), TestCaseError> {
        let all: Vec<usize> = (0..TYPES.len()).collect();
        let (expected, _) = root.merge_scan(ts(t), &all, None, &Overlay::new());
        let mut cursor = root.merge_cursor(ts(t));
        let mut got = Vec::new();
        // Every call makes progress, so the calls are bounded by the rows and entries.
        let mut calls = 0;
        while !cursor.is_done() {
            let chunk = cursor.next_chunk(size);
            prop_assert!(chunk.len() <= size);
            got.extend(chunk);
            calls += 1;
            prop_assert!(calls <= 2 * (root.segment.len() + root.version_count()) + 1);
        }
        prop_assert!(cursor.next_chunk(size).is_empty(), "done stays done");
        prop_assert_eq!(
            got,
            expected.rows(),
            "merge cursor at {} in chunks of {}",
            t,
            size
        );
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

        /// Phase 14 item 1: `merge_cursor` chunks concatenated equal `merge_scan` at every
        /// covered snapshot and random chunk sizes, over random histories with run merges,
        /// compactions and rewrites (swapped in at random points), from the final root and
        /// from roots loaded earlier; and cursors opened mid-history, read one chunk per
        /// later step while the writer appends, merges runs and swaps generations, equal the
        /// `merge_scan` of their root taken when they were opened (review L4).
        #[test]
        fn merge_cursor_equals_merge_scan(
            base in prop::collection::vec(row("[a-d]{0,2}"), 0..40),
            block in prop_oneof![Just(1usize), Just(4), Just(1024)],
            chunk_entries in 1usize..=8,
            tail_bound in 1usize..=8,
            commits in commits(),
            steps in prop::collection::vec((0u8..8, 0u64..40), 30),
            sizes in prop::collection::vec(1usize..12, 1..4),
        ) {
            let seg = segment_at(5, base, block);
            let mut live = DeltaWriter::new(seg, 0, chunk_entries, tail_bound);
            let mut d = DeltaStore::for_segment(&live.root().segment);
            let policy = RunMergePolicy { fan_in: 2 };
            // Covered snapshots start at the lower bound (raised by every swap).
            let mut lower = 5;
            let mut saved: Vec<(DeltaRoot, u64, u64)> = Vec::new();
            let all: Vec<usize> = (0..TYPES.len()).collect();
            // Open cursors: the cursor, its chunk size, the rows read so far, the expected rows.
            type Open = (crate::MergeCursor, usize, Vec<(RowId, Vec<Value>)>, Vec<(RowId, Vec<Value>)>);
            let mut open: Vec<Open> = Vec::new();
            for (k, commit) in commits.iter().enumerate() {
                let last = 6 + k as u64;
                apply(&mut live, &mut d, commit, last);
                for (cursor, size, got, _) in &mut open {
                    got.extend(cursor.next_chunk(*size));
                }
                let (step, h) = steps[k];
                let h = ts(h.min(last));
                let generation = live.generation() + 1;
                match step {
                    0 | 1 => {
                        if let Some(m) = live.root().merge_runs(policy) {
                            live.install_merged_run(m);
                        }
                    }
                    // Compaction at T' = max(H, t0).
                    2 => {
                        let root = live.root();
                        let t = h.max(root.segment.t0());
                        let new_seg = segment_from(&d, &root.segment, t, block);
                        let build = GenerationBuild::start(
                            &root, t, SwapKind::Compact { segment: new_seg.clone() }, generation, tail_bound,
                        );
                        live = build.into_follower(&live).unwrap();
                        d = d.after(t, &new_seg);
                        lower = lower.max(t.get());
                    }
                    // Rewrite at H.
                    3 => {
                        let build = GenerationBuild::start(&live.root(), h, SwapKind::Rewrite, generation, tail_bound);
                        live = build.into_follower(&live).unwrap();
                        d.prune(h);
                        lower = lower.max(h.get());
                    }
                    4 => saved.push((live.root(), lower, last)),
                    5 | 6 => {
                        let root = live.root();
                        let t = ts(lower + steps[k].1 % (last + 2 - lower));
                        let (expected, _) = root.merge_scan(t, &all, None, &Overlay::new());
                        let size = sizes[k % sizes.len()];
                        let mut cursor = root.merge_cursor(t);
                        let got = cursor.next_chunk(size);
                        open.push((cursor, size, got, expected.rows()));
                    }
                    _ => {}
                }
            }
            for (mut cursor, size, mut got, expected) in open {
                while !cursor.is_done() {
                    got.extend(cursor.next_chunk(size));
                }
                prop_assert_eq!(got, expected);
            }
            let last = 5 + commits.len() as u64;
            saved.push((live.root(), lower, last));
            for (root, lower, last) in &saved {
                for t in *lower..=*last + 1 {
                    for size in &sizes {
                        check_merge_cursor(root, t, *size)?;
                    }
                }
            }
        }
    }

    /// `catch_up`, `remaining` and `into_follower` refuse another generation.
    #[test]
    fn a_changed_generation_is_stale() {
        let seg = segment_at(5, Vec::new(), 4);
        let mut live = DeltaWriter::new(seg.clone(), 1, 2, 2);
        live.append(id(1), ts(6), Some(&image(1)));
        let mut build = GenerationBuild::start(&live.root(), ts(6), SwapKind::Rewrite, 2, 2);
        assert_eq!(build.source_generation(), 1);
        assert_eq!((build.generation(), build.horizon()), (2, ts(6)));
        let mut swapped = DeltaWriter::new(seg, 2, 2, 2);
        swapped.append(id(1), ts(7), None);
        assert_eq!(build.catch_up(&swapped.root()), Err(Stale));
        assert_eq!(build.remaining(&swapped), Err(Stale));
        assert_eq!(build.catch_up(&live.root()), Ok(0));
        live.append(id(2), ts(7), None);
        assert_eq!(build.remaining(&live), Ok(1));
        assert!(build.into_follower(&swapped).is_err());
    }

    /// A compaction re-encodes text against the new dictionary: strings that overflowed the
    /// old segment's dictionary become segment codes, and the overflow arena keeps only
    /// strings still missing.
    #[test]
    fn compaction_re_encodes_text() {
        let text = |s: &str| {
            let mut r = vec![Value::Null; 5];
            r[1] = Value::text(s);
            r
        };
        let seg = segment_at(5, vec![text("a")], 4);
        let mut live = DeltaWriter::new(seg.clone(), 0, 2, 2);
        let mut d = DeltaStore::for_segment(&seg);
        for (r, t, s) in [(2, 6, "x"), (4, 7, "y"), (4, 8, "z"), (6, 9, "x")] {
            live.append(id(r), ts(t), Some(&text(s)));
            d.apply(id(r), ts(t), Some(&text(s)));
        }
        assert_eq!(live.root().text_len, 3);
        let new_seg = segment_from(&d, &seg, ts(7), 4);
        assert_eq!(new_seg.dictionary(1).unwrap().len(), 3, "a, x, y");
        let build = GenerationBuild::start(
            &live.root(),
            ts(7),
            SwapKind::Compact {
                segment: new_seg.clone(),
            },
            1,
            2,
        );
        let follower = build.into_follower(&live).unwrap();
        let root = follower.root();
        assert_eq!(root.version_count(), 2);
        assert_eq!(root.text_len, 1, "only z overflows the new dictionary");
        for t in 7..10 {
            let all = [0, 1, 2, 3, 4];
            let (got, _) = root.merge_scan(ts(t), &all, None, &Overlay::new());
            let (want, _) = d.merge_scan(&seg, ts(t), &all, None, &Overlay::new());
            assert_eq!(got.rows(), want.rows(), "at {t}");
        }
    }

    /// The rewrite trigger of the projection task (`reclaimable_at(H) ≥ max(N, len / 2)`),
    /// with a horizon that creeps forward by one commit per GC pass over a hot row (and a
    /// cold insert every fourth commit), rewrites at most log2 of the entries appended times,
    /// and does not repeat while the horizon is stuck.
    #[test]
    fn a_creeping_horizon_does_not_rewrite_on_every_pass() {
        const N: usize = 1_024;
        let seg = segment_at(1, Vec::new(), 4);
        let mut live = DeltaWriter::new(seg, 0, 64, N);
        let mut rewrites = 0u32;
        let commits = 5_000u64;
        let mut appended = 0u64;
        // One GC pass: rewrites if the rule holds.
        let gc = |live: &mut DeltaWriter, h: Timestamp| {
            let root = live.root();
            let fire = root.reclaimable_at(h) >= N.max(root.version_count() / 2);
            if fire {
                let generation = live.generation() + 1;
                let build = GenerationBuild::start(&root, h, SwapKind::Rewrite, generation, N);
                *live = build.into_follower(live).unwrap();
            }
            u32::from(fire)
        };
        let mut cold = 0;
        for t in 2..2 + commits {
            live.append(id(0), ts(t), Some(&image(t)));
            appended += 1;
            if t.is_multiple_of(4) {
                // Never reclaimable.
                live.append(id(t), ts(t), Some(&image(t)));
                appended += 1;
                cold += 1;
            }
            rewrites += gc(&mut live, ts(t - 1));
        }
        assert!(rewrites >= 2, "the hot row is reclaimed: {rewrites}");
        let bound = appended.ilog2();
        assert!(rewrites <= bound, "{rewrites} rewrites > {bound}");
        // A stuck horizon rewrites at most once more, then never again.
        let before = rewrites;
        let stuck = ts(commits);
        for _ in 0..100 {
            rewrites += gc(&mut live, stuck);
        }
        assert!(rewrites <= before + 1);
        let after_stuck = rewrites;
        for _ in 0..100 {
            rewrites += gc(&mut live, stuck);
        }
        assert_eq!(rewrites, after_stuck, "stuck horizon: no repeated rewrite");
        // The hot row's newest version and every cold row are still there.
        let root = live.root();
        let (rows, _) = root.merge_scan(ts(commits + 1), &[0], None, &Overlay::new());
        assert_eq!(rows.len(), cold + 1);
        assert_eq!(rows.rows()[0].1, vec![Value::Int64(commits as i64 + 1)]);
    }
}
