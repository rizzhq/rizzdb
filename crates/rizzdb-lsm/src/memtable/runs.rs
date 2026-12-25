//! Sorted runs: the `RowId` index over the sealed entries of the delta log, merged in tiers.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

/// One indexed log entry: `(row sequence, commit ts, entry index)`.
pub(super) type RunEntry = (u64, u64, u32);

/// The entries of a contiguous slice of the log, sorted by `(row, ts, entry index)`.
#[derive(Debug)]
pub struct SortedRun {
    entries: Box<[RunEntry]>,
    /// 0 for a sealed tail; a merge of `F` runs of tier `t` has tier `t + 1`.
    tier: u32,
}

impl SortedRun {
    pub(super) fn new(entries: Box<[RunEntry]>, tier: u32) -> Self {
        debug_assert!(entries.windows(2).all(|w| w[0] < w[1]), "sorted, distinct");
        Self { entries, tier }
    }

    pub(super) fn entries(&self) -> &[RunEntry] {
        &self.entries
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the run has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The run's tier (0: a sealed tail of `tail_bound` entries).
    pub fn tier(&self) -> u32 {
        self.tier
    }

    /// The newest entry of `row` with `ts ≤ at`, if the run has one.
    pub(super) fn newest(&self, row: u64, at: u64) -> Option<RunEntry> {
        let p = self
            .entries
            .partition_point(|(r, ts, _)| (*r, *ts) <= (row, at));
        p.checked_sub(1)
            .map(|p| self.entries[p])
            .filter(|(r, _, _)| *r == row)
    }
}

/// The tiered run merge policy: `fan_in` adjacent runs of one tier merge into one run of the next
/// tier, so each entry is merged `O(log_F(len / N))` times.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunMergePolicy {
    /// Runs merged at once (at least 2).
    pub fan_in: usize,
}

impl Default for RunMergePolicy {
    fn default() -> Self {
        Self { fan_in: 4 }
    }
}

/// A run merged outside every lock, to install with [`crate::memtable::DeltaWriter::install_merged_run`].
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct MergedRun {
    pub(super) generation: u64,
    pub(super) inputs: Vec<Arc<SortedRun>>,
    pub(super) run: Arc<SortedRun>,
}

impl MergedRun {
    /// Runs the install replaces.
    pub fn inputs(&self) -> usize {
        self.inputs.len()
    }

    /// Entries of the merged run.
    pub fn len(&self) -> usize {
        self.run.len()
    }

    /// Whether the merged run has no entries.
    pub fn is_empty(&self) -> bool {
        self.run.is_empty()
    }

    /// Tier of the merged run.
    pub fn tier(&self) -> u32 {
        self.run.tier
    }
}

/// Visits the entries of sorted `sources` that pass `keep`, in `(row, ts, index)` order
/// (k-way merge).
pub(super) fn merge_sorted(
    sources: &[&[RunEntry]],
    keep: impl Fn(&RunEntry) -> bool,
    mut visit: impl FnMut(RunEntry),
) {
    let next = |s: usize, from: usize| {
        sources[s][from..]
            .iter()
            .position(&keep)
            .map(|i| (sources[s][from + i], s, from + i))
    };
    let mut heap: BinaryHeap<Reverse<(RunEntry, usize, usize)>> = (0..sources.len())
        .filter_map(|s| next(s, 0))
        .map(Reverse)
        .collect();
    while let Some(Reverse((entry, s, i))) = heap.pop() {
        visit(entry);
        if let Some(n) = next(s, i + 1) {
            heap.push(Reverse(n));
        }
    }
}

/// The first window of `fan_in` adjacent runs of one tier, merged (`None` if there is none).
pub(super) fn next_merge(
    runs: &[Arc<SortedRun>],
    generation: u64,
    policy: RunMergePolicy,
) -> Option<MergedRun> {
    let f = policy.fan_in;
    assert!(f >= 2, "a run merge has at least two inputs");
    let i = runs
        .windows(f)
        .position(|w| w.iter().all(|r| r.tier == w[0].tier))?;
    let inputs: Vec<Arc<SortedRun>> = runs[i..i + f].to_vec();
    let mut entries =
        Vec::with_capacity(inputs.iter().map(|r| r.len()).sum::<usize>().min(1 << 20));
    let sources: Vec<&[RunEntry]> = inputs.iter().map(|r| r.entries()).collect();
    merge_sorted(&sources, |_| true, |e| entries.push(e));
    let run = Arc::new(SortedRun::new(entries.into(), inputs[0].tier + 1));
    Some(MergedRun {
        generation,
        inputs,
        run,
    })
}
