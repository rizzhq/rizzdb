//! Leveled compaction in bounded steps (LevelDB `version_set.cc`
//! `Finalize`/`PickCompaction`/`IsTrivialMove`, `db_impl.cc` `DoCompactionWork`). Pure: runs in,
//! runs out; the authority owns the per-tree compaction mutex holding a [`Compaction`], the
//! install of its [`LevelEdit`] and the retire of stale or failed outputs. Per tree,
//! independently.
//!
//! **Picking** ([`Picker::pick`]), from the in-memory [`Levels`] and the version horizon `H`:
//!
//! 1. **Score:** `Li` (1 ≤ i < 6) `bytes(Li) / (level_base_bytes × level_ratio^(i−1))`; level
//!    0 by [`level0_rule`] and [`level0_score`] (ADR-0037 decision 2, below). The
//!    highest score ≥ 1 is compacted (ties: the lower level). Inputs: `Li` — the first run after
//!    the level's round-robin cursor (by `min_key`, wrapping) plus the overlapping `Li+1` runs,
//!    output level `i + 1`; level 0 — its rule's runs. Inputs without overlap in the output
//!    level, pairwise key-disjoint (several L0 runs, e.g. insert-only flushes of increasing keys)
//!    and without shadowed entries or tombstones are a **trivial move** (an edit only;
//!    key-disjoint inputs keep the source order in one level).
//! 2. **GC** (no score ≥ 1): a run's *droppable* count ([`droppable`]) is a lower bound of what
//!    rewriting it drops: its shadowed entries if `max_shadow_ts ≤ H`, and its tombstones if it
//!    is **at its base level** ([`at_base`]: no older run overlaps its key range) and `max_ts ≤
//!    H`; the two sets may overlap, so the larger of the two counts. A run with `droppable > 0`
//!    and `droppable ≥ entries / 4` is rewritten in place (**GC compaction**, one output). A run
//!    not at its base level with `max_ts ≤ H` and `tombstones > 0`, `tombstones ≥ entries / 4`
//!    is **pushed down** (a merge into the next level; from L0 every L0 run with the
//!    overlapping L1), until its tombstones are at their base level or at the bottom. A
//!    push-down whose inputs have no overlap in the next level is a trivial move even with
//!    garbage: a rewrite could drop only shadowed entries there, and the drops are deferred to
//!    the base level. A push-down from level 0 that is not a trivial move runs only when the
//!    tree is **idle by volume** and within its **cost limit** ([`TreeActivity`]).
//!
//! **Level 0** (ADR-0037 decision 2; `r1..rn` newest first, `B0` its bytes, `O` the bytes of the
//! level-1 runs overlapping its key hull):
//! 1. **L0 → L1** (every L0 run with the overlapping L1, a merge or a trivial move) when `n ≥ 1`
//!    and `O = 0`, or `n ≥ l0_trigger` and `B0 × l0_overlap_ratio ≥ O`. Only this rule merges
//!    into level 1, so it costs at most `1 + l0_overlap_ratio` per level-0 byte.
//! 2. Else, with `n ≥ max(l0_trigger, 2)`, a **tiered intra-L0 merge**: from the newest start
//!    whose contiguous group of at least `max(l0_trigger, 2)` runs has its largest at most 4 ×
//!    its smallest, the maximal such group, merged into **one** level-0 run at its place (never
//!    split). A group never has one run, so it always lowers the run count.
//! 3. Else, with `n ≥ l0_stop − 2` (**the cap**), the adjacent pair with the smallest sum,
//!    merged into one level-0 run at its place (never split).
//!
//! Intra-L0 merges ([`CompactionKind::IntraL0`]) keep a tombstone unless no older run (the
//! older level-0 runs outside the merged ones, and every level ≥ 1) overlaps its key. Level 0's
//! score is `B0 × l0_overlap_ratio / O` under rule 1 (`O = 0` counts as ∞), `n / l0_trigger`
//! under rule 2, `n / min(l0_trigger, n)` (at least 1) under rule 3, and 0 otherwise, so a level
//! 0 without work blocks neither the deeper levels nor GC.
//!
//! **Termination without new writes** (ADR-0037): the measure `(Σ over entries of (LEVELS −
//! level), number of level-0 runs)` decreases lexicographically at every step. Merges,
//! push-downs and trivial moves move entries down and GC rewrites drop `droppable > 0` entries,
//! so the first component decreases (drops never add entries); intra-L0 merges take at least two
//! runs into one, so they leave it unchanged or lower and lower the second by at least 1. A GC rewrite leaves `droppable = 0`
//! for its output at the same `H` (every shadowed entry kept is shadowed by an entry `> H`; a
//! base-level run with `max_ts ≤ H` keeps no tombstone).
//!
//! **One compaction per tree:** the plan fixes the base-level sources at pick time; its edit
//! carries the [`Levels::deep_fingerprint`] and is stale ([`LevelEdit::is_current`]) if a level
//! ≥ 1 changed before the install.
//!
//! **Compaction drop rule** at `H` (read once when the compaction is planned; inputs are
//! immutable): for each key keep every entry with `ts > H` and the newest entry with `ts ≤ H`,
//! unless that one is a tombstone and the key is at its base level (no run older than the
//! output — levels below the output level, and for a level-0 output the older level-0 runs —
//! has `min_key ≤ k ≤ max_key`), in which case it is dropped too; drop every older entry.
//! Sources newer than the inputs hold only newer entries (source order invariant), so they need
//! no check. Hence no snapshot at or above `H` loses a version it reads (Invariant 6).
//!
//! **Steps** read at most [`MAX_BLOCK_ENTRIES`] input entries **and** write at most one output
//! block (dropped entries count). Outputs of merges split when the current one reaches
//! `run_target_bytes`, only between two keys; a GC rewrite and an intra-L0 merge have one output.

use std::sync::Arc;

use rizzdb_core::{Result, Timestamp, Value};
use rizzdb_log::Vfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;

use crate::flush::{StepWork, WriteStats, failed_earlier};
use crate::iter::MergeCursor;
use crate::run::{
    DEFAULT_BLOCK_BYTES, DEFAULT_BLOOM_BITS_PER_KEY, MAX_BLOCK_ENTRIES, Origin, RunHandle,
    RunOptions, RunValue, RunWriter, Tree,
};
use crate::version::{LEVELS, LevelEdit, Levels};

/// The default `l0_overlap_ratio` (ADR-0037 decision 2): chosen over the real level-0 rules
/// (`tests/l0_policy.rs`, `l0_cost_per_flushed_byte`).
pub const DEFAULT_L0_OVERLAP_RATIO: u64 = 2;

/// The largest run of an intra-L0 group is at most this many times its smallest (ADR-0037).
pub const L0_GROUP_FACTOR: u64 = 4;

/// Compaction settings (`LsmConfig`'s compaction part).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionConfig {
    /// The least L0 runs of an L0 → L1 merge under the byte rule and of an intra-L0 group (4).
    pub l0_trigger: usize,
    /// L0 runs that stall writes (12); the cap merges pairs from `l0_stop − 2` runs on.
    pub l0_stop: usize,
    /// Level 0 is merged into level 1 once `B0 × l0_overlap_ratio ≥ O` (ADR-0037).
    pub l0_overlap_ratio: u64,
    /// `checkpoint_wal_bytes` (64 MiB): the least WAL of an idle push-down's cost limit.
    pub idle_wal_bytes: u64,
    /// Target bytes of L1 (32 MiB).
    pub level_base_bytes: u64,
    /// Growth of the target per level (10).
    pub level_ratio: u64,
    /// An output run is closed at the next key once it reaches this size (8 MiB).
    pub run_target_bytes: u64,
    /// Data block target of outputs.
    pub block_bytes: usize,
    /// Bloom density of outputs.
    pub bloom_bits_per_key: u32,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            l0_trigger: 4,
            l0_stop: 12,
            l0_overlap_ratio: DEFAULT_L0_OVERLAP_RATIO,
            idle_wal_bytes: 64 << 20,
            level_base_bytes: 32 << 20,
            level_ratio: 10,
            run_target_bytes: 8 << 20,
            block_bytes: DEFAULT_BLOCK_BYTES,
            bloom_bits_per_key: DEFAULT_BLOOM_BITS_PER_KEY,
        }
    }
}

/// What a compaction does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompactionKind {
    /// A score-picked merge into the next level.
    Merge,
    /// Runs moved to the next level by an edit only.
    TrivialMove,
    /// A run rewritten in its level to drop garbage.
    Gc,
    /// A tombstone-heavy run merged into the next level (GC picking).
    PushDown,
    /// Level-0 runs merged into one level-0 run (a tiered group or the cap's pair; ADR-0037).
    IntraL0,
}

impl CompactionKind {
    /// Every kind, in the order of the counters' arrays (`LsmStats::compactions_by_kind`).
    pub const ALL: [CompactionKind; 5] = [
        CompactionKind::Merge,
        CompactionKind::TrivialMove,
        CompactionKind::Gc,
        CompactionKind::PushDown,
        CompactionKind::IntraL0,
    ];

    /// The kind's index in [`CompactionKind::ALL`].
    pub fn index(self) -> usize {
        match self {
            CompactionKind::Merge => 0,
            CompactionKind::TrivialMove => 1,
            CompactionKind::Gc => 2,
            CompactionKind::PushDown => 3,
            CompactionKind::IntraL0 => 4,
        }
    }
}

/// What a tree's writes and flushes allow GC picking to do with level 0 (ADR-0037 decision 2,
/// rule 4), given by the authority, which holds the marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeActivity {
    /// The traffic flag: this tree's part of the memtables holds an entry, so a flush into its
    /// level 0 is coming.
    pub traffic: bool,
    /// `Some(w)` when the tree is **idle by volume** (no traffic, and no write into or
    /// run-writing flush of this tree for `checkpoint_wal_bytes` of global WAL): `w` is the WAL
    /// appended since the tree's previous idle push-down (or since open). An idle push-down
    /// from level 0 needs `w ≥ max(idle_wal_bytes, 4 × (B0 + O))` (the cost limit). `None`:
    /// not idle.
    pub idle_wal: Option<u64>,
}

impl TreeActivity {
    /// No traffic and idle without a cost limit (tests and tools without WAL).
    pub const IDLE: TreeActivity = TreeActivity {
        traffic: false,
        idle_wal: Some(u64::MAX),
    };

    /// Write traffic: not idle.
    pub const TRAFFIC: TreeActivity = TreeActivity {
        traffic: true,
        idle_wal: None,
    };

    /// Whether an idle push-down from level 0 rewriting `bytes` (`B0 + O`) is allowed.
    pub fn allows_idle_push_down(&self, bytes: u64, config: &CompactionConfig) -> bool {
        !self.traffic
            && self.idle_wal.is_some_and(|w| {
                w >= config
                    .idle_wal_bytes
                    .max(bytes.saturating_mul(L0_GROUP_FACTOR))
            })
    }
}

/// What level 0's rules ask for (ADR-0037 decision 2; indices into level 0, newest first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Level0Rule {
    /// Rule 1: every level-0 run into level 1.
    IntoLevel1,
    /// Rule 2: the tiered group `runs` merged into one level-0 run.
    Group(std::ops::Range<usize>),
    /// Rule 3, the cap: runs `i` and `i + 1` merged into one level-0 run.
    Pair(usize),
}

/// Level 0's rule over its run sizes (`sizes`, newest first: bytes) and `overlap` (`O`, the
/// bytes of the level-1 runs overlapping its key hull); `None` when no rule applies (see the
/// module documentation). The picker calls it on the tree's level 0, and the cost simulation
/// (`tests/l0_policy.rs`) on synthetic sizes. O(runs × l0_trigger).
pub fn level0_rule(sizes: &[u64], overlap: u64, config: &CompactionConfig) -> Option<Level0Rule> {
    let n = sizes.len();
    let trigger = config.l0_trigger.max(1);
    let b0: u64 = sizes.iter().sum();
    if n >= 1 && overlap == 0
        || n >= trigger && b0.saturating_mul(config.l0_overlap_ratio.max(1)) >= overlap
    {
        return Some(Level0Rule::IntoLevel1);
    }
    // An intra-L0 group has at least two runs, so every intra-L0 merge lowers the run count
    // (review of 26a/4: with `l0_trigger` 1 a one-run "group" rewrote one run forever).
    let group = trigger.max(2);
    if n >= group {
        let similar = |runs: &[u64]| {
            let (lo, hi) = runs
                .iter()
                .fold((u64::MAX, 0), |(lo, hi), s| (lo.min(*s), hi.max(*s)));
            hi <= lo.saturating_mul(L0_GROUP_FACTOR)
        };
        // A window that fails stays failed when it grows, so the newest start is the first
        // whose `max(l0_trigger, 2)` runs qualify, and its group extends while the rule holds.
        if let Some(i) = (0..=n - group).find(|&i| similar(&sizes[i..i + group])) {
            let mut j = i + group;
            while j < n && similar(&sizes[i..=j]) {
                j += 1;
            }
            return Some(Level0Rule::Group(i..j));
        }
    }
    if n >= level0_cap(config) {
        // The first (newest) pair of the smallest sum.
        let i = (0..n - 1)
            .min_by_key(|&i| sizes[i].saturating_add(sizes[i + 1]))
            .expect("at least two runs");
        return Some(Level0Rule::Pair(i));
    }
    None
}

/// The run count from which the cap merges pairs: `l0_stop − 2` (at least 2).
pub fn level0_cap(config: &CompactionConfig) -> usize {
    config.l0_stop.saturating_sub(2).max(2)
}

/// Level 0's score for `rule` (ADR-0037 decision 2, rule 5): `B0 × l0_overlap_ratio / O` under
/// rule 1 (`O = 0`: 2^64), `n / l0_trigger` under rules 2 and 3, else 0. The cap's score is at
/// least 1 even when `l0_trigger` exceeds the cap (`n / min(l0_trigger, n)`), so the cap fires
/// at `l0_stop − 2` runs whatever the trigger (review of 26a/4).
pub fn level0_score(
    rule: Option<&Level0Rule>,
    sizes: &[u64],
    overlap: u64,
    config: &CompactionConfig,
) -> Score {
    match rule {
        Some(Level0Rule::IntoLevel1) if overlap == 0 => (1 << 64, 1),
        Some(Level0Rule::IntoLevel1) => {
            let b0: u64 = sizes.iter().sum();
            (
                u128::from(b0) * u128::from(config.l0_overlap_ratio.max(1)),
                u128::from(overlap),
            )
        }
        Some(Level0Rule::Group(_)) => (sizes.len() as u128, config.l0_trigger.max(1) as u128),
        Some(Level0Rule::Pair(_)) => {
            let n = sizes.len().max(1);
            (n as u128, config.l0_trigger.clamp(1, n) as u128)
        }
        None => (0, 1),
    }
}

/// Level 0's run sizes (newest first) and `O`, the bytes of the level-1 runs overlapping its
/// key hull.
pub fn level0_shape(levels: &Levels) -> (Vec<u64>, u64) {
    let l0 = levels.level(0);
    let sizes = l0.iter().map(|r| r.run().file.len).collect();
    let min = l0.iter().map(|r| &r.props().min_key).min();
    let max = l0.iter().map(|r| &r.props().max_key).max();
    let overlap = match (min, max) {
        (Some(min), Some(max)) => levels
            .overlapping(1, min, max)
            .iter()
            .map(|r| r.run().file.len)
            .sum(),
        _ => 0,
    };
    (sizes, overlap)
}

/// A score as a fraction `num / den`.
pub type Score = (u128, u128);

/// The score of level `l` (L0: [`level0_score`]; `Li`, 1 ≤ i < 6: bytes over the level's
/// target); `None` for the last level.
pub fn score(levels: &Levels, l: usize, config: &CompactionConfig) -> Option<(u128, u128)> {
    if l + 1 >= LEVELS {
        return None;
    }
    if l == 0 {
        let (sizes, overlap) = level0_shape(levels);
        let rule = level0_rule(&sizes, overlap, config);
        return Some(level0_score(rule.as_ref(), &sizes, overlap, config));
    }
    let exp = u32::try_from(l - 1).expect("few levels");
    let target = u128::from(config.level_base_bytes.max(1))
        .saturating_mul(u128::from(config.level_ratio.max(1)).saturating_pow(exp));
    Some((u128::from(levels.level_bytes(l)), target))
}

/// Whether run `i` of level `l` is at its base level: no older run (later level-0 runs for
/// `l = 0`, every run of the deeper levels) overlaps its key range.
pub fn at_base(levels: &Levels, l: usize, i: usize) -> bool {
    let p = levels.level(l)[i].props();
    let (min, max) = (&*p.min_key, &*p.max_key);
    let overlaps = |r: &Arc<RunHandle>| *r.props().min_key <= *max && *min <= *r.props().max_key;
    let older_l0 = l == 0 && levels.level(0)[i + 1..].iter().any(overlaps);
    // Binary searches per deeper level (`Levels::overlaps`): O(levels × log runs).
    !older_l0 && (l + 1..LEVELS).all(|d| !levels.overlaps(d, min, max))
}

/// The GC count of run `i` of level `l` at `horizon`: a lower bound of the entries a rewrite in
/// place drops (see the module documentation).
pub fn droppable(levels: &Levels, l: usize, i: usize, horizon: Timestamp) -> u64 {
    let p = levels.level(l)[i].props();
    let shadowed = if p.max_shadow_ts <= horizon {
        p.shadowed
    } else {
        0
    };
    let tombstones = if p.tombstones > 0 && p.max_ts <= horizon && at_base(levels, l, i) {
        p.tombstones
    } else {
        0
    };
    shadowed.max(tombstones)
}

/// A planned compaction: its inputs, output level and the drop rule's horizon and base-level
/// sources, fixed when picked.
#[derive(Clone, Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct CompactionPlan {
    /// The tree.
    pub tree: Tree,
    /// What it does (a push-down without overlap is a [`CompactionKind::TrivialMove`]).
    pub kind: CompactionKind,
    /// The input level.
    pub level: usize,
    /// The output level (`level` for a GC rewrite and an intra-L0 merge, else `level + 1`).
    pub output_level: usize,
    /// Input runs of `level` (level 0: newest first).
    pub inputs: Vec<Arc<RunHandle>>,
    /// Input runs of the output level (sorted by key; none for a GC rewrite).
    pub overlaps: Vec<Arc<RunHandle>>,
    /// The drop rule's horizon (the version horizon when picked).
    pub horizon: Timestamp,
    /// Older level-0 runs than the output (a level-0 GC rewrite or intra-L0 merge).
    older_l0: Vec<Arc<RunHandle>>,
    /// The levels below the output level, each sorted by key.
    older_levels: Vec<Vec<Arc<RunHandle>>>,
    /// [`Levels::deep_fingerprint`] when picked (the edit's staleness check).
    deep: u64,
    /// Whether the tree is an index tree in `Building` (ADR-0030 decision 3): no key is at its
    /// base level for the drop rule, so no tombstone is dropped (shadowed versions are).
    pub keep_tombstones: bool,
}

impl CompactionPlan {
    fn new(
        levels: &Levels,
        kind: CompactionKind,
        level: usize,
        inputs: Vec<Arc<RunHandle>>,
        overlaps: Vec<Arc<RunHandle>>,
        horizon: Timestamp,
        older_l0: Vec<Arc<RunHandle>>,
    ) -> Self {
        let output_level = if matches!(kind, CompactionKind::Gc | CompactionKind::IntraL0) {
            level
        } else {
            level + 1
        };
        #[cfg(debug_assertions)]
        {
            assert!(
                !inputs.is_empty(),
                "compaction plan requires at least one input"
            );
            let level_runs = levels.level(level);
            let first = level_runs
                .iter()
                .position(|r| r.id() == inputs[0].id())
                .expect("compaction input missing from level");
            assert!(
                first + inputs.len() <= level_runs.len()
                    && level_runs[first..first + inputs.len()]
                        .iter()
                        .zip(&inputs)
                        .all(|(a, b)| a.id() == b.id()),
                "compaction inputs must be a contiguous span of level {level}"
            );
            if level == 0 && output_level == 0 {
                let expected_older = &level_runs[first + inputs.len()..];
                assert!(
                    expected_older.len() == older_l0.len()
                        && expected_older
                            .iter()
                            .zip(&older_l0)
                            .all(|(a, b)| a.id() == b.id()),
                    "in-place level-0 compaction must include all older L0 runs in older_l0"
                );
            }
            if !overlaps.is_empty() {
                let out_runs = levels.level(output_level);
                let ov_first = out_runs
                    .iter()
                    .position(|r| r.id() == overlaps[0].id())
                    .expect("compaction overlap missing from output level");
                assert!(
                    ov_first + overlaps.len() <= out_runs.len()
                        && out_runs[ov_first..ov_first + overlaps.len()]
                            .iter()
                            .zip(&overlaps)
                            .all(|(a, b)| a.id() == b.id()),
                    "compaction overlaps must be a contiguous span of level {output_level}"
                );
            }
        }
        Self {
            tree: levels.tree(),
            kind,
            level,
            output_level,
            inputs,
            overlaps,
            horizon,
            older_l0,
            older_levels: (output_level + 1..LEVELS)
                .map(|d| levels.level(d).to_vec())
                .collect(),
            deep: levels.deep_fingerprint(),
            keep_tombstones: false,
        }
    }

    /// A merge (or trivial move) of `inputs` of `level` with the overlapping runs of the next
    /// level. Trivial if nothing overlaps in the next level, the inputs are pairwise
    /// key-disjoint and either free of garbage or pushed down (drops deferred to the base
    /// level).
    fn down(
        levels: &Levels,
        kind: CompactionKind,
        level: usize,
        inputs: Vec<Arc<RunHandle>>,
        horizon: Timestamp,
    ) -> Self {
        let min = inputs
            .iter()
            .map(|r| &r.props().min_key)
            .min()
            .expect("inputs")
            .clone();
        let max = inputs
            .iter()
            .map(|r| &r.props().max_key)
            .max()
            .expect("inputs")
            .clone();
        let overlaps = levels.overlapping(level + 1, &min, &max);
        let trivial = overlaps.is_empty()
            && key_disjoint(&inputs)
            && (kind == CompactionKind::PushDown
                || inputs
                    .iter()
                    .all(|r| r.props().shadowed == 0 && r.props().tombstones == 0));
        let kind = if trivial {
            CompactionKind::TrivialMove
        } else {
            kind
        };
        Self::new(levels, kind, level, inputs, overlaps, horizon, Vec::new())
    }

    /// The bytes of the inputs and the overlapping runs (what a merge rewrites).
    pub fn input_bytes(&self) -> u64 {
        self.inputs
            .iter()
            .chain(&self.overlaps)
            .map(|r| r.run().file.len)
            .sum()
    }

    /// Whether `key` is at its base level for this compaction's output: no older run's key
    /// range contains it.
    pub fn at_base(&self, key: &[u8]) -> bool {
        if self.keep_tombstones {
            return false;
        }
        let contains =
            |r: &Arc<RunHandle>| *r.props().min_key <= *key && *key <= *r.props().max_key;
        if self.older_l0.iter().any(contains) {
            return false;
        }
        self.older_levels.iter().all(|runs| {
            let i = runs.partition_point(|r| *r.props().max_key < *key);
            !(i < runs.len() && contains(&runs[i]))
        })
    }

    /// The edit that installs `outputs`: inputs and overlaps removed, outputs added to the
    /// output level; stale if a level ≥ 1 changes before its install.
    pub fn edit(&self, added: Vec<RunRef>) -> LevelEdit {
        LevelEdit {
            removed: self
                .inputs
                .iter()
                .map(|r| (self.level, r.id()))
                .chain(self.overlaps.iter().map(|r| (self.output_level, r.id())))
                .collect(),
            level: self.output_level,
            added,
            deep: self.deep,
        }
    }
}

/// Whether the runs' key ranges are pairwise disjoint.
fn key_disjoint(runs: &[Arc<RunHandle>]) -> bool {
    let mut sorted: Vec<&Arc<RunHandle>> = runs.iter().collect();
    sorted.sort_by(|a, b| a.props().min_key.cmp(&b.props().min_key));
    sorted
        .windows(2)
        .all(|w| w[0].props().max_key < w[1].props().min_key)
}

/// Picks compactions of one tree; holds the per-level round-robin cursors (in memory).
#[derive(Clone, Debug, Default)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct Picker {
    cursors: Vec<Option<Box<[u8]>>>,
}

impl Picker {
    /// A picker with every cursor at the start.
    pub fn new() -> Self {
        Self {
            cursors: vec![None; LEVELS],
        }
    }

    /// The next compaction of `levels` at the version horizon `horizon`, if any (see the module
    /// documentation for the rules), for an idle tree without a cost limit: [`Picker::pick_with`]
    /// with [`TreeActivity::IDLE`].
    pub fn pick(
        &mut self,
        levels: &Levels,
        horizon: Timestamp,
        config: &CompactionConfig,
    ) -> Option<CompactionPlan> {
        self.pick_with(levels, horizon, config, TreeActivity::IDLE)
    }

    /// The next compaction of `levels` at the version horizon `horizon`, if any. GC picking
    /// pushes level 0 down (every level-0 run with the overlapping level 1) only when that is
    /// a trivial move or `activity` allows an idle push-down
    /// ([`TreeActivity::allows_idle_push_down`]; ADR-0037 rule 4): a tree that keeps flushing
    /// takes its level-0 tombstones down only with the byte rule's L0 → L1 merge. Every other
    /// rule is unchanged.
    pub fn pick_with(
        &mut self,
        levels: &Levels,
        horizon: Timestamp,
        config: &CompactionConfig,
        activity: TreeActivity,
    ) -> Option<CompactionPlan> {
        self.pick_rules(levels, horizon, config, activity, false)
    }

    /// [`Picker::pick_with`] with the rules for an index tree in `Building` (ADR-0030 decision 3)
    /// when `building`: the last level is reserved for the backfill, so level `LEVELS − 2`
    /// (whose output it is) is never picked by score or pushed down; no run counts tombstones as
    /// droppable, and the plan keeps every tombstone ([`CompactionPlan::keep_tombstones`]).
    /// Shadowed versions are still dropped.
    pub fn pick_rules(
        &mut self,
        levels: &Levels,
        horizon: Timestamp,
        config: &CompactionConfig,
        activity: TreeActivity,
        building: bool,
    ) -> Option<CompactionPlan> {
        let mut plan = self.pick_inner(levels, horizon, config, activity, building)?;
        plan.keep_tombstones = building;
        Some(plan)
    }
}

/// Exact overflow-free `u128 × u128 -> (u128, u128)` widening product `(hi, lo)`.
#[inline]
fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
    let a_lo = a & 0xFFFF_FFFF_FFFF_FFFF;
    let a_hi = a >> 64;
    let b_lo = b & 0xFFFF_FFFF_FFFF_FFFF;
    let b_hi = b >> 64;

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let (mid, carry1) = lh.overflowing_add(hl);
    let (lo, carry2) = ll.overflowing_add(mid << 64);
    let hi = hh + (mid >> 64) + (u128::from(carry1) << 64) + u128::from(carry2);
    (hi, lo)
}

/// Exact overflow-free comparison `num / den > bn / bd` for positive denominators.
#[inline]
fn ratio_gt(num: u128, den: u128, bn: u128, bd: u128) -> bool {
    mul_u128_wide(num, bd) > mul_u128_wide(bn, den)
}

impl Picker {
    fn pick_inner(
        &mut self,
        levels: &Levels,
        horizon: Timestamp,
        config: &CompactionConfig,
        activity: TreeActivity,
        building: bool,
    ) -> Option<CompactionPlan> {
        self.cursors.resize(LEVELS, None);
        let (sizes, overlap) = level0_shape(levels);
        let l0_rule = level0_rule(&sizes, overlap, config);
        let mut best: Option<(usize, Score)> = None;
        for l in 0..LEVELS {
            if building && l + 2 == LEVELS {
                continue; // its output is the reserved last level
            }
            let (num, den) = if l == 0 {
                level0_score(l0_rule.as_ref(), &sizes, overlap, config)
            } else {
                let Some(s) = score(levels, l, config) else {
                    continue;
                };
                s
            };
            if num == 0 || num < den {
                continue;
            }
            // Strictly higher wins, so ties keep the lower level.
            if best.is_none_or(|(_, (bn, bd))| ratio_gt(num, den, bn, bd)) {
                best = Some((l, (num, den)));
            }
        }
        if let Some((l, _)) = best {
            let inputs = if l == 0 {
                match l0_rule.expect("a level-0 score has a rule") {
                    Level0Rule::IntoLevel1 => levels.level(0).to_vec(),
                    Level0Rule::Group(range) => {
                        return Picker::intra_l0(levels, range, horizon);
                    }
                    Level0Rule::Pair(i) => return Picker::intra_l0(levels, i..i + 2, horizon),
                }
            } else {
                let runs = levels.level(l);
                let i = match &self.cursors[l] {
                    Some(c) => {
                        let i = runs.partition_point(|r| *r.props().min_key <= **c);
                        if i == runs.len() { 0 } else { i }
                    }
                    None => 0,
                };
                self.cursors[l] = Some(runs[i].props().min_key.clone());
                vec![runs[i].clone()]
            };
            return Some(CompactionPlan::down(
                levels,
                CompactionKind::Merge,
                l,
                inputs,
                horizon,
            ));
        }
        for l in 0..LEVELS {
            for (i, run) in levels.level(l).iter().enumerate() {
                let p = run.props();
                let d = if building {
                    if p.max_shadow_ts <= horizon {
                        p.shadowed
                    } else {
                        0
                    }
                } else {
                    droppable(levels, l, i, horizon)
                };
                if d > 0 && d.saturating_mul(4) >= p.entries {
                    let older_l0 = if l == 0 {
                        levels.level(0)[i + 1..].to_vec()
                    } else {
                        Vec::new()
                    };
                    return Some(CompactionPlan::new(
                        levels,
                        CompactionKind::Gc,
                        l,
                        vec![run.clone()],
                        Vec::new(),
                        horizon,
                        older_l0,
                    ));
                }
                let push = l + 1 < LEVELS
                    && !(building && l + 2 >= LEVELS)
                    && p.tombstones > 0
                    && p.tombstones.saturating_mul(4) >= p.entries
                    && p.max_ts <= horizon
                    && !at_base(levels, l, i);
                if push {
                    let inputs = if l == 0 {
                        levels.level(0).to_vec()
                    } else {
                        vec![run.clone()]
                    };
                    let plan =
                        CompactionPlan::down(levels, CompactionKind::PushDown, l, inputs, horizon);
                    // ADR-0037 rule 4: level 0 is pushed down only by a trivial move (work
                    // item 9's exception) or when the tree is idle within the cost limit; else
                    // the byte rule's L0 → L1 merge takes its tombstones down. A level-0
                    // push-down takes every level-0 run; the later runs are still looked at for
                    // GC rewrites.
                    if l == 0
                        && plan.kind != CompactionKind::TrivialMove
                        && !activity.allows_idle_push_down(plan.input_bytes(), config)
                    {
                        continue;
                    }
                    return Some(plan);
                }
            }
        }
        None
    }
}

impl Picker {
    /// The intra-L0 merge of level 0's runs `range` (newest first; contiguous, so level 0 keeps
    /// its source order) into one level-0 run at their place (ADR-0037 rules 2 and 3): the older
    /// level-0 runs after it and every level ≥ 1 count for the drop rule. `None` if `range` is
    /// empty or beyond level 0. The picker's rules choose `range`; tests call it directly.
    ///
    /// Never splits a contiguous same-timestamp L0 run group emitted by one chunked commit
    /// (`ADR-0081`): `range` is expanded across any `l0[k].min_ts == l0[k + 1].max_ts` tie so
    /// the resulting merged run strictly preserves L0 timestamp order.
    pub fn intra_l0(
        levels: &Levels,
        range: std::ops::Range<usize>,
        horizon: Timestamp,
    ) -> Option<CompactionPlan> {
        let l0 = levels.level(0);
        if range.is_empty() || range.end > l0.len() {
            return None;
        }
        let (start, end) = expand_l0_same_ts(l0, range.start, range.end);
        Some(CompactionPlan::new(
            levels,
            CompactionKind::IntraL0,
            0,
            l0[start..end].to_vec(),
            Vec::new(),
            horizon,
            l0[end..].to_vec(),
        ))
    }

    /// The compaction of every level-0 run into level 1 whatever the score (a merge, or a
    /// trivial move under the usual rule), if level 0 holds a run. Measurement only: the
    /// latency harness drains level 0 after its window to count the compaction work the window
    /// left owed.
    pub fn level0(levels: &Levels, horizon: Timestamp) -> Option<CompactionPlan> {
        let inputs = levels.level(0).to_vec();
        (!inputs.is_empty())
            .then(|| CompactionPlan::down(levels, CompactionKind::Merge, 0, inputs, horizon))
    }

    /// An in-place rewrite of the contiguous span of `level` covering every run that `include`
    /// selects (a GC rewrite, never a trivial move), if any run matches: what `lsm_compact_all`
    /// runs per level so a dropped column's data leaves every run.
    ///
    /// Selecting the contiguous slice `runs[first..=last]` (including any intermediate runs)
    /// preserves the sorted non-overlapping invariant at levels ≥ 1 and newest-first source order
    /// at level 0, while passing `runs[last + 1..]` as `older_l0` when `level == 0` so tombstones
    /// shadowing older level-0 runs are never dropped.
    pub fn rewrite(
        levels: &Levels,
        level: usize,
        horizon: Timestamp,
        include: impl Fn(&RunHandle) -> bool,
    ) -> Option<CompactionPlan> {
        let runs = levels.level(level);
        let first = runs.iter().position(|r| include(r))?;
        let last = runs.iter().rposition(|r| include(r))?;
        let (start, end) = if level == 0 {
            expand_l0_same_ts(runs, first, last + 1)
        } else {
            (first, last + 1)
        };
        let inputs = runs[start..end].to_vec();
        let older_l0 = if level == 0 {
            runs[end..].to_vec()
        } else {
            Vec::new()
        };
        Some(CompactionPlan::new(
            levels,
            CompactionKind::Gc,
            level,
            inputs,
            Vec::new(),
            horizon,
            older_l0,
        ))
    }
}

/// Expands an L0 half-open range `start..end` across adjacent runs that share a boundary timestamp
/// (`ADR-0081` single-timestamp chunked runs) so no in-place L0 merge leaves `[older, ts]`
/// adjacent to `[ts, ts]`.
fn expand_l0_same_ts(
    l0: &[std::sync::Arc<RunHandle>],
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    while start > 0 && l0[start - 1].props().min_ts == l0[start].props().max_ts {
        start -= 1;
    }
    while end < l0.len() && l0[end - 1].props().min_ts == l0[end].props().max_ts {
        end += 1;
    }
    (start, end)
}

/// What a finished compaction installs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionOutput {
    /// The edit of the tree (its `added` runs are the outputs, or the moved run).
    pub edit: LevelEdit,
    /// Every file allocated during this compaction (empty for a trivial move).
    pub files: Box<[FileId]>,
    /// Counters.
    pub stats: WriteStats,
}

/// A compaction in progress: the input cursors, the current output writer and the outputs so
/// far. Every file it creates is listed by [`Compaction::files`] (retired by the caller if the
/// compaction fails, is cancelled or its install is stale). After a step's error the
/// compaction is failed: further steps return an error.
#[must_use = "Compaction must be finished or its allocated files retired via take_files/disarm"]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct Compaction {
    plan: CompactionPlan,
    options: RunOptions,
    run_target_bytes: u64,
    schema_columns: u32,
    /// Slots written as `Null` in every kept put (dropped columns whose drop no snapshot
    /// predates any more; the caller decides).
    nulled: Vec<usize>,
    cursor: Option<MergeCursor>,
    writer: Option<RunWriter>,
    outputs: Vec<RunRef>,
    files: Vec<FileId>,
    key: Option<Box<[u8]>>,
    last_written_ts: Option<Timestamp>,
    kept_at_or_below: bool,
    synced: bool,
    failed: bool,
    stats: WriteStats,
    bomb: rizzdb_core::DropBomb,
}

impl std::fmt::Debug for Compaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compaction")
            .field("plan", &self.plan)
            .field("outputs", &self.outputs)
            .field("files", &self.files)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl Compaction {
    /// Writes the outputs of a row-tree compaction in `format` (column-primary tables); the key
    /// tree's outputs stay entries-format. Sets the group bounds by output level: `bounds[0]`
    /// (shallow) for level 0 and `bounds[1]` (deep) for a rewrite into level 1 and below.
    pub fn with_format(
        mut self,
        format: crate::colblock::BlockFormat,
        bounds: [crate::group::GroupBounds; 2],
    ) -> Self {
        self.options.format = format;
        let b = bounds[usize::from(self.plan.output_level >= 1)];
        self.options.group_entries = b.group_entries;
        self.options.group_bytes = b.group_bytes;
        self.options.max_group_entries = b.max_group_entries;
        self.options.max_group_bytes = b.max_group_bytes;
        self
    }

    /// The bound of the outputs' clusters of groups (`RunOptions::cluster_bytes`).
    pub fn with_cluster_bytes(mut self, cluster_bytes: usize) -> Self {
        self.options.cluster_bytes = cluster_bytes;
        self
    }

    /// Writes `Null` in `slots` of every kept put (data removal of dropped columns). The caller
    /// passes only slots no reader can read.
    pub fn with_nulled(mut self, mut slots: Vec<usize>) -> Self {
        slots.sort_unstable();
        slots.dedup();
        self.nulled = slots;
        self
    }

    /// A compaction of `plan`, writing with `config`'s block and Bloom settings. A trivial move
    /// is done at once. Outputs record the largest `schema_columns` of the inputs (ADR-0020:
    /// rows keep their own slot counts, and the newest schema among them covers every row).
    pub fn new(plan: CompactionPlan, config: &CompactionConfig) -> Self {
        let schema_columns = plan
            .inputs
            .iter()
            .chain(&plan.overlaps)
            .map(|r| r.props().schema_columns)
            .max()
            .unwrap_or(0);
        let synced = plan.kind == CompactionKind::TrivialMove;
        Self {
            plan,
            options: RunOptions {
                block_bytes: config.block_bytes,
                bloom_bits_per_key: config.bloom_bits_per_key,
                origin: Origin::Compaction,
                ..RunOptions::default()
            },
            run_target_bytes: config.run_target_bytes,
            schema_columns,
            nulled: Vec::new(),
            cursor: None,
            writer: None,
            outputs: Vec::new(),
            files: Vec::new(),
            key: None,
            last_written_ts: None,
            kept_at_or_below: false,
            synced,
            failed: false,
            stats: WriteStats::default(),
            bomb: rizzdb_core::DropBomb::disarmed("Compaction"),
        }
    }

    /// The plan.
    pub fn plan(&self) -> &CompactionPlan {
        &self.plan
    }

    /// Bytes of the outputs finished so far (all of them once done).
    pub fn bytes_written(&self) -> u64 {
        self.stats.bytes_written
    }

    /// Every file the compaction created so far (finished or not).
    pub fn files(&self) -> &[FileId] {
        &self.files
    }

    /// Takes ownership of every allocated file id for retirement and disarms the debug drop-bomb.
    pub fn take_files(&mut self) -> Vec<FileId> {
        self.bomb.disarm();
        std::mem::take(&mut self.files)
    }

    /// Explicitly disarms the debug drop-bomb after the caller has handled or retired all files.
    pub fn disarm(&mut self) {
        self.bomb.disarm();
    }

    /// Whether every output is written and synced and the directory synced.
    pub fn is_done(&self) -> bool {
        self.synced
    }

    /// One step: at most [`MAX_BLOCK_ENTRIES`] input entries read and at most one output block
    /// written (or the final directory sync). `allocate` gives the ids of new runs. A step on a
    /// done compaction does nothing.
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` or `Io` of an input block (the tree's compaction stops, spec
    /// "Corrupt trees"), `Io` of an output or of `allocate`; the compaction is failed
    /// afterwards.
    pub fn step(
        &mut self,
        vfs: &dyn Vfs,
        allocate: &mut dyn FnMut() -> Result<FileId>,
    ) -> Result<StepWork> {
        if self.failed {
            return Err(failed_earlier("compaction"));
        }
        let r = self.step_inner(vfs, allocate);
        match &r {
            Ok(w) => {
                self.stats.steps += 1;
                self.stats.entries_read += w.entries_read as u64;
            }
            Err(_) => self.failed = true,
        }
        r
    }

    fn open(&self) -> Result<MergeCursor> {
        let p = &self.plan;
        if p.level == 0 {
            MergeCursor::over_runs(&p.inputs, std::slice::from_ref(&p.overlaps))
        } else {
            MergeCursor::over_runs(&[], &[p.inputs.clone(), p.overlaps.clone()])
        }
    }

    fn finish_output(&mut self) -> Result<()> {
        if let Some(w) = self.writer.take() {
            let run = w.finish()?;
            self.stats.bytes_written += run.file.len;
            self.outputs.push(run);
        }
        Ok(())
    }

    fn step_inner(
        &mut self,
        vfs: &dyn Vfs,
        allocate: &mut dyn FnMut() -> Result<FileId>,
    ) -> Result<StepWork> {
        let mut work = StepWork::default();
        if self.synced {
            return Ok(work);
        }
        if self.cursor.is_none() {
            self.cursor = Some(self.open()?);
        }
        // A GC rewrite keeps its run's boundaries; a multi-run level-≥1 rewrite
        // (`Picker::rewrite`) splits like a merge. Level-0 in-place merges/rewrites emit one
        // output (ADR-0037: splitting would hand level 0 multiple runs).
        let split = match self.plan.kind {
            CompactionKind::Gc => self.plan.level >= 1 && self.plan.inputs.len() > 1,
            CompactionKind::IntraL0 => false,
            _ => true,
        };
        let h = self.plan.horizon;
        loop {
            let cursor = self.cursor.as_mut().expect("opened above");
            let Some(e) = cursor.entry() else {
                if self.writer.is_some() {
                    self.finish_output()?;
                    work.blocks_written += 1;
                    return Ok(work);
                }
                if !self.files.is_empty() {
                    vfs.sync_dir()?;
                }
                self.synced = true;
                return Ok(work);
            };
            if work.entries_read == MAX_BLOCK_ENTRIES {
                return Ok(work);
            }
            let new_key = self.key.as_deref() != Some(e.key);
            if new_key
                && split
                && self
                    .writer
                    .as_ref()
                    .is_some_and(|w| w.bytes() >= self.run_target_bytes)
            {
                // Outputs split only between keys; the entry is read by the next step.
                self.finish_output()?;
                work.blocks_written += 1;
                return Ok(work);
            }
            work.entries_read += 1;
            if new_key {
                self.key = Some(e.key.into());
                self.last_written_ts = None;
                self.kept_at_or_below = false;
            }
            let at_base = !e.is_put() && self.plan.at_base(e.key);
            let (keep, next_kept, dropped_tombstone) =
                rizzdb_wire::mvcc::should_keep_compaction_version(
                    e.ts.get(),
                    h.get(),
                    self.kept_at_or_below,
                    e.is_put(),
                    at_base,
                );
            self.kept_at_or_below = next_kept;
            if dropped_tombstone {
                self.stats.tombstones_dropped += 1;
            }
            if !keep {
                self.stats.entries_dropped += 1;
                cursor.advance()?;
                continue;
            }
            if !new_key
                && let Some(prev) = self.last_written_ts
                && e.ts >= prev
            {
                return Err(rizzdb_core::Error::StorageCorrupted {
                    file: "compaction".to_owned(),
                    offset: 0,
                    reason: format!(
                        "non-descending timestamp {} after {} for the same key",
                        e.ts.get(),
                        prev.get()
                    ),
                });
            }
            let entry_ts = e.ts;
            if self.writer.is_none() {
                let id = allocate()?;
                self.files.push(id);
                self.bomb.arm();
                let table = self.plan.inputs[0].table();
                self.writer = Some(RunWriter::new(
                    vfs,
                    id,
                    self.plan.tree,
                    table,
                    self.schema_columns,
                    self.options.clone(),
                )?);
            }
            let cursor = self.cursor.as_mut().expect("opened above");
            let e = cursor.entry().expect("the entry above");
            let w = self.writer.as_mut().expect("created above");
            let before = w.blocks_written();
            if let Some((columns, j)) = e.columns() {
                // A row group's put is copied by index into the output group
                // (`Column::push_from`), building no `Row`.
                let nulled = self
                    .nulled
                    .iter()
                    .any(|c| columns.get(*c).is_some_and(|col| col.validity()[j]));
                if nulled {
                    self.stats.values_nulled += 1;
                }
                w.push_columns(e.key, e.ts, columns, j, &self.nulled)?;
            } else if let Some(bytes) = e
                .stored_bytes()
                .filter(|_| self.nulled.is_empty() && w.is_entries())
            {
                // An input of entries into an output of entries: the cursor checked the
                // bytes as a decode does, and the codec is canonical, so they are what an
                // encode of the decoded row writes.
                w.push(e.key, e.ts, Some(bytes))?;
            } else {
                let nulled = match e.value() {
                    Some(RunValue::Row(row))
                        if self.nulled.iter().any(|c| {
                            row.values().get(*c).is_some_and(|v| *v != Value::Null)
                                || row.blob_at(*c).is_some()
                        }) =>
                    {
                        let mut values = row.values().to_vec();
                        for c in &self.nulled {
                            if let Some(v) = values.get_mut(*c) {
                                *v = Value::Null;
                            }
                        }
                        self.stats.values_nulled += 1;
                        let new_row = if row.has_blobs() {
                            let kept_blobs: Vec<_> = row
                                .blobs()
                                .iter()
                                .copied()
                                .filter(|(s, _, _)| !self.nulled.contains(&usize::from(*s)))
                                .collect();
                            rizzdb_core::Row::with_blobs(values, kept_blobs)
                        } else {
                            rizzdb_core::Row::new(values)
                        };
                        Some(RunValue::Row(new_row))
                    }
                    _ => None,
                };
                w.push_value(e.key, e.ts, nulled.as_ref().or(e.value()))?;
            }
            self.last_written_ts = Some(entry_ts);
            self.stats.entries_written += 1;
            let wrote = w.blocks_written() > before;
            cursor.advance()?;
            if wrote {
                work.blocks_written += 1;
                return Ok(work);
            }
        }
    }

    /// The edit installing the outputs (or the moved runs, by key).
    ///
    /// # Panics
    ///
    /// Panics if the compaction is not done.
    pub fn finish(mut self) -> CompactionOutput {
        assert!(self.is_done(), "finish a done compaction");
        self.bomb.disarm();
        let added = if self.plan.kind == CompactionKind::TrivialMove {
            let mut moved: Vec<RunRef> = self.plan.inputs.iter().map(|r| r.run().clone()).collect();
            moved.sort_by(|a, b| a.min_key.cmp(&b.min_key));
            moved
        } else {
            self.outputs
        };
        CompactionOutput {
            edit: self.plan.edit(added),
            files: self.files.into_boxed_slice(),
            stats: self.stats,
        }
    }
}
