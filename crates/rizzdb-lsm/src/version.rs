//! Levels and versions: the open runs of a table's trees, shaped as the manifest's levels.
//!
//! Level 0 lists runs **newest first**, with disjoint timestamp ranges (`min_ts` of a run above
//! `max_ts` of the next one: flushes and spills cover consecutive freeze intervals, and a GC
//! rewrite keeps its run's place); levels ≥ 1 hold runs sorted by key with disjoint key ranges.
//! Together with the memtables these shapes carry the **source order invariant**: for every
//! key, every entry in a newer source has a larger `commit_ts` than every entry of that key in
//! an older source, in the order active memtable → frozen memtables → L0 (newest first) → L1 →
//! … → L6. The shapes are checked whenever levels are built ([`Levels::new`],
//! [`Levels::from_tree`], [`LevelEdit::apply`]); the full invariant, which needs the entries,
//! by [`Levels::verify_source_order`] (tests).
//!
//! A [`Version`] is immutable and shared (`Arc`) by every root that names it; installs build a
//! new one (O(runs), outside the root-publication mutex).

use rizzdb_core::FxMap;
use std::sync::Arc;

use rizzdb_core::{Error, Result, TableId, Timestamp};
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{LsmTree, MAX_LSM_LEVELS, RunRef};

use crate::run::{RunCursor, RunHandle, RunValue, Seek, Tree};

/// Levels of a tree (L0–L6).
pub const LEVELS: usize = MAX_LSM_LEVELS;

/// The open runs of one tree, level by level.
#[derive(Clone, Debug)]
pub struct Levels {
    tree: Tree,
    table: TableId,
    /// Exactly [`LEVELS`] levels; level 0 newest first, levels ≥ 1 by key.
    levels: Vec<Vec<Arc<RunHandle>>>,
    /// Run id → (level, index): [`Levels::find`] in O(1), so a rebuild resolving every run of
    /// the manifest through the current version is O(runs), not O(runs²) (it runs under the
    /// manifest mutex).
    index: FxMap<FileId, (usize, usize)>,
    /// Tree-wide key bounds across all runs (O(1) out-of-range skip for point reads and
    /// bulk-load uniqueness probes).
    min_key: Option<Box<[u8]>>,
    max_key: Option<Box<[u8]>>,
}

/// The fingerprint of the levels ≥ 1 of a tree given as `(level, run id)` pairs in level
/// order: XXH64 over the pairs. Run ids are never reused, so two trees with the same runs at
/// the same deep levels, and only those, share it (up to a 64-bit collision).
fn fingerprint<'a>(deep: impl Iterator<Item = (usize, &'a FileId)>) -> u64 {
    let mut bytes = Vec::new();
    for (l, id) in deep {
        bytes.extend_from_slice(&(l as u64).to_le_bytes());
        bytes.extend_from_slice(&id.0.to_le_bytes());
    }
    crate::hash::xxh64(&bytes, 0x13b4)
}

/// The fingerprint of the levels ≥ 1 of a manifest tree (see [`LevelEdit::deep`]).
pub fn deep_fingerprint(tree: &LsmTree) -> u64 {
    fingerprint(
        tree.levels
            .iter()
            .enumerate()
            .skip(1)
            .flat_map(|(l, runs)| runs.iter().map(move |r| (l, &r.file.id))),
    )
}

/// Zero-allocation `Copy` error for LSM level-shape and [`LevelEdit::apply`] validation
/// (`ADR-0124`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelShapeError {
    /// Tree has more than [`LEVELS`] levels.
    TooManyLevels {
        /// Representative run file ID.
        file: FileId,
        /// Observed level count.
        count: usize,
    },
    /// Same run file ID appears more than once in the tree.
    DuplicateRun(FileId),
    /// Run's key range or timestamp range is inverted.
    InvertedRange {
        /// Offending run file ID.
        file: FileId,
        /// Level index.
        level: usize,
    },
    /// Level 0 run timestamps are not newer than the next run's (source order violation).
    Level0NotNewer(FileId),
    /// Runs in a level ≥ 1 are not sorted by key or overlap.
    LevelNotSortedOrOverlapping {
        /// Offending run file ID.
        file: FileId,
        /// Level index.
        level: usize,
    },
    /// Edit's input runs or deep-level fingerprint no longer match the tree.
    StaleEdit,
    /// Edit's output level is ≥ [`LEVELS`].
    OutputLevelOutOfRange(usize),
    /// A run listed for removal is absent from its level.
    RemovedRunMissing(FileId),
}

impl LevelShapeError {
    /// Offending run file ID, when the violation names a specific run.
    #[must_use]
    pub const fn file_id(self) -> Option<FileId> {
        match self {
            Self::TooManyLevels { file, .. }
            | Self::DuplicateRun(file)
            | Self::InvertedRange { file, .. }
            | Self::Level0NotNewer(file)
            | Self::LevelNotSortedOrOverlapping { file, .. }
            | Self::RemovedRunMissing(file) => Some(file),
            Self::StaleEdit | Self::OutputLevelOutOfRange(_) => None,
        }
    }

    fn fmt_reason(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::TooManyLevels { count, .. } => write!(f, "{count} levels, at most {LEVELS}"),
            Self::DuplicateRun(_) => f.write_str("run named twice"),
            Self::InvertedRange { level, .. } => write!(f, "level {level}: run range inverted"),
            Self::Level0NotNewer(_) => {
                f.write_str("level 0: timestamps not newer than the next run's (source order)")
            }
            Self::LevelNotSortedOrOverlapping { level, .. } => {
                write!(f, "level {level}: runs not sorted by key or overlapping")
            }
            Self::StaleEdit => {
                f.write_str("stale edit: an input run left the tree or a level ≥ 1 changed")
            }
            Self::OutputLevelOutOfRange(level) => {
                write!(f, "output level {level} beyond {}", LEVELS - 1)
            }
            Self::RemovedRunMissing(_) => f.write_str("a removed run is missing"),
        }
    }
}

impl std::fmt::Display for LevelShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = self.file_id()
            && !matches!(self, Self::RemovedRunMissing(_))
        {
            write!(f, "run {}: ", id.0)?;
        }
        self.fmt_reason(f)
    }
}

impl std::error::Error for LevelShapeError {}

/// Source-order violation discovered by [`Levels::verify_source_order`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceOrderViolation {
    /// Index of the offending source.
    pub source: usize,
    /// Run filename within that source.
    pub run_name: String,
    /// Offending encoded key bytes.
    pub key: Box<[u8]>,
    /// Timestamp found in the older source.
    pub ts: Timestamp,
    /// Smallest timestamp previously observed for `key` in a newer source.
    pub newer_ts: Timestamp,
}

impl std::fmt::Display for SourceOrderViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "source {} ({}): key {:?} at {} not older than {} in a newer source",
            self.source, self.run_name, self.key, self.ts, self.newer_ts
        )
    }
}

impl std::error::Error for SourceOrderViolation {}

/// Checks the level shapes over the runs' references: at most [`LEVELS`] levels; every run's
/// key and timestamp range ordered; level 0 newest first with disjoint timestamp ranges; levels
/// ≥ 1 sorted by key without overlap; no file named twice.
fn check_shape(levels: &[Vec<&RunRef>]) -> std::result::Result<(), LevelShapeError> {
    let first = || {
        levels
            .iter()
            .flatten()
            .next()
            .map_or(FileId(0), |r| r.file.id)
    };
    if levels.len() > LEVELS {
        return Err(LevelShapeError::TooManyLevels {
            file: first(),
            count: levels.len(),
        });
    }
    let mut seen = FxMap::new();
    for (l, level) in levels.iter().enumerate() {
        for run in level {
            if seen.insert(run.file.id, l).is_some() {
                return Err(LevelShapeError::DuplicateRun(run.file.id));
            }
            if run.min_key > run.max_key || run.min_ts > run.max_ts {
                return Err(LevelShapeError::InvertedRange {
                    file: run.file.id,
                    level: l,
                });
            }
        }
        for pair in level.windows(2) {
            if l == 0 {
                // Chunked commits (ADR-0081) can flush multiple L0 runs at the same single
                // commit timestamp; every entry within one commit has a distinct key.
                let same_single_ts = pair[0].min_ts == pair[0].max_ts
                    && pair[1].min_ts == pair[1].max_ts
                    && pair[0].min_ts == pair[1].max_ts;
                if pair[0].min_ts <= pair[1].max_ts && !same_single_ts {
                    return Err(LevelShapeError::Level0NotNewer(pair[0].file.id));
                }
            } else if pair[0].max_key >= pair[1].min_key {
                return Err(LevelShapeError::LevelNotSortedOrOverlapping {
                    file: pair[1].file.id,
                    level: l,
                });
            }
        }
    }
    Ok(())
}

impl Levels {
    /// A tree without runs.
    pub fn empty(tree: Tree, table: TableId) -> Self {
        Self {
            tree,
            table,
            levels: vec![Vec::new(); LEVELS],
            index: FxMap::new(),
            min_key: None,
            max_key: None,
        }
    }

    /// Whether `key` falls within `[min_key, max_key]` of any run in this tree (`false` if empty).
    #[inline]
    pub fn key_in_range(&self, key: &[u8]) -> bool {
        let (Some(min), Some(max)) = (self.min_key.as_deref(), self.max_key.as_deref()) else {
            return false;
        };
        key >= min && key <= max
    }

    /// Levels of open runs (level 0 first; fewer than [`LEVELS`] are padded with empty ones).
    ///
    /// # Errors
    ///
    /// `StorageCorrupted` naming the offending run if the shapes break the rules above, a run
    /// belongs to another tree or table, or there are more than [`LEVELS`] levels.
    pub fn new(tree: Tree, table: TableId, mut levels: Vec<Vec<Arc<RunHandle>>>) -> Result<Self> {
        let refs: Vec<Vec<&RunRef>> = levels
            .iter()
            .map(|l| l.iter().map(|h| h.run()).collect())
            .collect();
        let named = |levels: &[Vec<Arc<RunHandle>>], id: FileId, reason: String| {
            let file = levels
                .iter()
                .flatten()
                .find(|h| h.id() == id)
                .map_or_else(|| format!("{}.run", id.0), |h| h.name().to_owned());
            Error::StorageCorrupted {
                file,
                offset: 0,
                reason,
            }
        };
        if let Err(e) = check_shape(&refs) {
            let id = e.file_id().unwrap_or(FileId(0));
            return Err(named(&levels, id, e.to_string()));
        }
        if let Some(h) = levels
            .iter()
            .flatten()
            .find(|h| h.tree() != tree || h.table() != table)
        {
            let reason = format!(
                "run of {:?} table {} in {tree:?} of table {table}",
                h.tree(),
                h.table()
            );
            return Err(named(&levels, h.id(), reason));
        }
        levels.resize_with(LEVELS, Vec::new);
        let index = levels
            .iter()
            .enumerate()
            .flat_map(|(l, runs)| runs.iter().enumerate().map(move |(i, h)| (h.id(), (l, i))))
            .collect();
        let mut min_key: Option<&[u8]> = None;
        let mut max_key: Option<&[u8]> = None;
        for run in levels.iter().flatten() {
            let p = run.props();
            if min_key.is_none_or(|m| &*p.min_key < m) {
                min_key = Some(&p.min_key);
            }
            if max_key.is_none_or(|m| &*p.max_key > m) {
                max_key = Some(&p.max_key);
            }
        }
        let min_key = min_key.map(Box::<[u8]>::from);
        let max_key = max_key.map(Box::<[u8]>::from);
        Ok(Self {
            tree,
            table,
            levels,
            index,
            min_key,
            max_key,
        })
    }

    /// The levels of a manifest tree, each run's handle given by `resolve` (an existing handle
    /// of the current version, or a newly opened one).
    ///
    /// # Errors
    ///
    /// `resolve`'s error, or [`Levels::new`]'s.
    pub fn from_tree(
        tree: Tree,
        table: TableId,
        levels: &LsmTree,
        mut resolve: impl FnMut(&RunRef) -> Result<Arc<RunHandle>>,
    ) -> Result<Self> {
        let mut out = Vec::with_capacity(levels.levels.len());
        for level in &levels.levels {
            out.push(level.iter().map(&mut resolve).collect::<Result<Vec<_>>>()?);
        }
        Self::new(tree, table, out)
    }

    /// The manifest form: every level up to the deepest non-empty one (at least level 0).
    pub fn to_tree(&self) -> LsmTree {
        let depth = self
            .levels
            .iter()
            .rposition(|l| !l.is_empty())
            .map_or(1, |d| d + 1);
        LsmTree {
            levels: self.levels[..depth]
                .iter()
                .map(|l| l.iter().map(|h| h.run().clone()).collect())
                .collect(),
        }
    }

    /// The tree.
    pub fn tree(&self) -> Tree {
        self.tree
    }

    /// The table.
    pub fn table(&self) -> TableId {
        self.table
    }

    /// The runs of level `l` (level 0 newest first, others by key).
    ///
    /// # Panics
    ///
    /// Panics if `l ≥ LEVELS`.
    pub fn level(&self, l: usize) -> &[Arc<RunHandle>] {
        &self.levels[l]
    }

    /// Every run with its level, level by level.
    pub fn runs(&self) -> impl Iterator<Item = (usize, &Arc<RunHandle>)> + '_ {
        self.levels
            .iter()
            .enumerate()
            .flat_map(|(l, runs)| runs.iter().map(move |r| (l, r)))
    }

    /// Estimates how many entries of the tree's runs have a key in `[lower, upper]`
    /// ([`RunHandle::estimate_entries`] summed; memtables not counted).
    pub fn estimate_entries(
        &self,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> u64 {
        self.runs()
            .map(|(_, r)| r.estimate_entries(lower, upper))
            .sum()
    }

    /// Number of runs.
    pub fn run_count(&self) -> usize {
        self.levels.iter().map(Vec::len).sum()
    }

    /// The handle of run `id`, if this tree names it (O(1)).
    pub fn find(&self, id: FileId) -> Option<&Arc<RunHandle>> {
        self.index.get(&id).map(|&(l, i)| &self.levels[l][i])
    }

    /// The fingerprint of the levels ≥ 1 (equal to [`deep_fingerprint`] of [`Levels::to_tree`]).
    pub fn deep_fingerprint(&self) -> u64 {
        fingerprint(
            self.levels
                .iter()
                .enumerate()
                .skip(1)
                .flat_map(|(l, runs)| runs.iter().map(move |r| (l, &r.run().file.id))),
        )
    }

    /// On-disk bytes of level `l` (compaction scores).
    pub fn level_bytes(&self, l: usize) -> u64 {
        self.levels[l].iter().map(|h| h.run().file.len).sum()
    }

    /// The largest `ts` of any run (`Timestamp::ZERO` without runs): every memtable entry of
    /// the tree must be newer (the source order invariant between memtables and runs; checked
    /// at installs in debug builds).
    pub fn max_ts(&self) -> Timestamp {
        self.runs()
            .map(|(_, h)| h.props().max_ts)
            .max()
            .unwrap_or(Timestamp::ZERO)
    }

    /// Entries in all runs (`version_count`, physical).
    pub fn entries(&self) -> u64 {
        self.runs().map(|(_, h)| h.props().entries).sum()
    }

    /// Pinned run metadata in bytes (`LsmStats::metadata_bytes`).
    pub fn metadata_bytes(&self) -> usize {
        self.runs().map(|(_, h)| h.metadata_bytes()).sum()
    }

    /// The index of the run of level `l ≥ 1` whose key range contains `key`.
    fn covering(&self, l: usize, key: &[u8]) -> Option<usize> {
        let runs = &self.levels[l];
        let i = runs.partition_point(|r| *r.props().max_key < *key);
        (i < runs.len() && *runs[i].props().min_key <= *key).then_some(i)
    }

    /// The index range of the runs of level `l` whose key ranges intersect `[min, max]`:
    /// binary searches for levels ≥ 1 (sorted by key, disjoint); `None` for level 0.
    fn overlap_range(&self, l: usize, min: &[u8], max: &[u8]) -> Option<std::ops::Range<usize>> {
        if l == 0 {
            return None;
        }
        let runs = &self.levels[l];
        let from = runs.partition_point(|r| *r.props().max_key < *min);
        let to = runs.partition_point(|r| *r.props().min_key <= *max);
        Some(from..to.max(from))
    }

    /// The runs of level `l` whose key ranges intersect `[min, max]` (level 0: in list order,
    /// a linear scan; levels ≥ 1: a contiguous range by key, found by binary search).
    pub fn overlapping(&self, l: usize, min: &[u8], max: &[u8]) -> Vec<Arc<RunHandle>> {
        match self.overlap_range(l, min, max) {
            Some(range) => self.levels[l][range].to_vec(),
            None => self.levels[l]
                .iter()
                .filter(|r| *r.props().min_key <= *max && *min <= *r.props().max_key)
                .cloned()
                .collect(),
        }
    }

    /// Whether a run of level `l` intersects `[min, max]` (levels ≥ 1: O(log runs), nothing
    /// allocated).
    pub fn overlaps(&self, l: usize, min: &[u8], max: &[u8]) -> bool {
        match self.overlap_range(l, min, max) {
            Some(range) => !range.is_empty(),
            None => self.levels[l]
                .iter()
                .any(|r| *r.props().min_key <= *max && *min <= *r.props().max_key),
        }
    }

    /// The point read of the runs: the newest entry of `key` with `ts ≤ at` in the first run
    /// that has one (level 0 newest first, then the one covering run of each level ≥ 1; by the
    /// source order invariant it is the newest of the tree). `None` = no entry, `Some((t,
    /// None))` = a tombstone. `hash` is [`crate::key_hash`]`(key)`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn get(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
    ) -> Result<Option<(Timestamp, Option<RunValue>)>> {
        for run in &self.levels[0] {
            if let Some(found) = run.get(key, hash, at)? {
                return Ok(Some(found));
            }
        }
        for l in 1..LEVELS {
            if let Some(i) = self.covering(l, key)
                && let Some(found) = self.levels[l][i].get(key, hash, at)?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// [`Levels::get`] without the entry's timestamp ([`RunHandle::get_value`]: a clean
    /// format-2 group reads no timestamps; review of A5, 8). `Some(None)` is a tombstone.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn get_value(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
    ) -> Result<Option<Option<RunValue>>> {
        for run in &self.levels[0] {
            if let Some(found) = run.get_value(key, hash, at)? {
                return Ok(Some(found));
            }
        }
        for l in 1..LEVELS {
            if let Some(i) = self.covering(l, key)
                && let Some(found) = self.levels[l][i].get_value(key, hash, at)?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Probes an ordered-index `Levels` for a live owner matching exact tuple `prefix` at `at`,
    /// visiting level 0 newest first then every overlapping run of levels ≥ 1 (ADR-0090).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn probe_prefix(
        &self,
        prefix: &[u8],
        hash: u64,
        at: Timestamp,
        dead_seqs: &mut Vec<u64>,
    ) -> Result<Option<u64>> {
        for run in &self.levels[0] {
            if let Some(owner) = run.probe_prefix(prefix, hash, at, dead_seqs)? {
                return Ok(Some(owner));
            }
        }
        for level in &self.levels[1..] {
            if level.is_empty() {
                continue;
            }
            let start = level.partition_point(|r| *r.props().max_key < *prefix);
            for run in &level[start..] {
                let min_key = &*run.props().min_key;
                if min_key > prefix && !min_key.starts_with(prefix) {
                    break;
                }
                if let Some(owner) = run.probe_prefix(prefix, hash, at, dead_seqs)? {
                    return Ok(Some(owner));
                }
            }
        }
        Ok(None)
    }

    /// Batched sorted prefix probe over an ordered-index `Levels`, visiting level 0 newest first
    /// then each deeper level with cross-run parallel block prefetch (`ADR-0090`).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn multi_probe_prefix(
        &self,
        prefixes: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        dead_seqs: &mut [Vec<u64>],
        out: &mut [Option<u64>],
    ) -> Result<()> {
        let pending = |out: &[Option<u64>]| -> Vec<usize> {
            (0..prefixes.len()).filter(|k| out[*k].is_none()).collect()
        };
        for run in &self.levels[0] {
            let p = pending(out);
            if p.is_empty() {
                return Ok(());
            }
            run.probe_prefixes_sorted(prefixes, hashes, &p, at, dead_seqs, out)?;
        }
        for runs in &self.levels[1..] {
            if runs.is_empty() {
                continue;
            }
            let p = pending(out);
            if p.is_empty() {
                return Ok(());
            }
            let mut per_run: Vec<Vec<usize>> = vec![Vec::new(); runs.len()];
            let mut r = 0;
            for k in p {
                let prefix = prefixes[k];
                while r < runs.len() && *runs[r].props().max_key < *prefix {
                    r += 1;
                }
                for (j, run) in runs.iter().enumerate().skip(r) {
                    let min_key = &*run.props().min_key;
                    if min_key > prefix && !min_key.starts_with(prefix) {
                        break;
                    }
                    per_run[j].push(k);
                }
            }
            let run_groups: Vec<(&Arc<RunHandle>, Vec<usize>)> = runs
                .iter()
                .zip(per_run)
                .filter(|(_, g)| !g.is_empty())
                .collect();
            let parallel = run_groups.len() >= 2
                && run_groups
                    .iter()
                    .any(|(run, _)| run.supports_parallel_reads());
            if parallel {
                RunHandle::probe_prefixes_multi_run(
                    &run_groups,
                    prefixes,
                    hashes,
                    at,
                    dead_seqs,
                    out,
                )?;
            } else {
                for (run, group) in &run_groups {
                    run.probe_prefixes_sorted(prefixes, hashes, group, at, dead_seqs, out)?;
                }
            }
        }
        Ok(())
    }

    /// Like [`Levels::get_value`], decoding only the requested column `slots`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn get_value_projected(
        &self,
        key: &[u8],
        hash: u64,
        at: Timestamp,
        slots: &[usize],
    ) -> Result<Option<Option<RunValue>>> {
        for run in &self.levels[0] {
            if let Some(found) = run.get_value_projected(key, hash, at, slots)? {
                return Ok(Some(found));
            }
        }
        for l in 1..LEVELS {
            if let Some(i) = self.covering(l, key)
                && let Some(found) = self.levels[l][i].get_value_projected(key, hash, at, slots)?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The batched point read over the runs: `out[k]` is set for each key still `None` from the
    /// first run holding an entry of it at or below `at`, level 0 newest first, then each deeper
    /// level (its keys grouped by the one run covering them). Each run is visited once, for the
    /// keys not yet resolved ([`RunHandle::get_sorted`]).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::type_complexity)]
    pub fn get_sorted(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: Option<&[usize]>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        self.get_sorted_with_cache(keys, hashes, at, slots, true, out)
    }

    /// Like [`Levels::get_sorted`], skipping `BlockCache` insertion on misses when `fill_cache`
    /// is `false`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::type_complexity)]
    pub fn get_sorted_with_cache(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        self.get_sorted_with_cache_blobs(keys, hashes, at, slots, fill_cache, None, out)
    }

    /// Like [`Levels::get_sorted_with_cache`], resolving projected out-of-row `.blb` values
    /// through `blobs_override` when provided (`ADR-0089`).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted`, `Io`, `MemoryBudgetExceeded`, or `QueryCancelled`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub fn get_sorted_with_cache_blobs(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
        blobs_override: Option<&dyn rizzdb_core::BlobReader>,
        out: &mut [Option<(Timestamp, Option<RunValue>)>],
    ) -> Result<()> {
        let pending = |out: &[Option<_>]| -> Vec<usize> {
            (0..keys.len()).filter(|k| out[*k].is_none()).collect()
        };
        for run in &self.levels[0] {
            let p = pending(out);
            if p.is_empty() {
                return Ok(());
            }
            run.get_sorted_with_cache_blobs(
                keys,
                hashes,
                &p,
                at,
                slots,
                fill_cache,
                blobs_override,
                out,
            )?;
        }
        for runs in &self.levels[1..] {
            if runs.is_empty() {
                continue;
            }
            let p = pending(out);
            if p.is_empty() {
                return Ok(());
            }
            // Runs of a deeper level are sorted and disjoint: one forward walk groups the keys
            // by the run whose range covers them, then dispatches across all touched runs.
            let mut run_groups: Vec<(&Arc<RunHandle>, Vec<usize>)> = Vec::new();
            let mut r = 0;
            let mut group: Vec<usize> = Vec::new();
            for k in p {
                let key = keys[k];
                let at_run = r;
                while r < runs.len() && *runs[r].props().max_key < *key {
                    r += 1;
                }
                if r != at_run && !group.is_empty() {
                    run_groups.push((&runs[at_run], std::mem::take(&mut group)));
                }
                if r == runs.len() {
                    break;
                }
                if *runs[r].props().min_key <= *key {
                    group.push(k);
                }
            }
            if !group.is_empty() {
                run_groups.push((&runs[r], group));
            }
            let parallel_entries = run_groups.len() >= 2
                && run_groups
                    .iter()
                    .any(|(run, _)| !run.grouped() && run.supports_parallel_reads());
            if parallel_entries {
                RunHandle::get_sorted_multi_run_with_cache(
                    &run_groups,
                    keys,
                    hashes,
                    at,
                    slots,
                    fill_cache,
                    blobs_override,
                    out,
                )?;
            } else {
                for (run, group) in &run_groups {
                    run.get_sorted_with_cache_blobs(
                        keys,
                        hashes,
                        group,
                        at,
                        slots,
                        fill_cache,
                        blobs_override,
                        out,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Batched columnar point read across format-1 entries runs, newest first, appending
    /// projected columns directly into `cols` via [`RunHandle::get_sorted_entries_columns`].
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn get_sorted_entries_columns(
        &self,
        keys: &[&[u8]],
        hashes: &[u64],
        at: Timestamp,
        slots: &[usize],
        wanted: &[(usize, usize)],
        fill_cache: bool,
        resolved: &mut [bool],
        gathered: &mut [bool],
        gathered_keys: &mut Vec<usize>,
        cols: &mut [rizzdb_core::Column],
        read: &mut Vec<(usize, Timestamp, Option<RunValue>)>,
        blobs: Option<&dyn rizzdb_core::BlobReader>,
    ) -> Result<()> {
        let pending = |resolved: &[bool]| -> Vec<usize> {
            (0..keys.len()).filter(|k| !resolved[*k]).collect()
        };
        for run in &self.levels[0] {
            let p = pending(resolved);
            if p.is_empty() {
                return Ok(());
            }
            run.get_sorted_entries_columns(
                keys,
                hashes,
                &p,
                at,
                slots,
                wanted,
                fill_cache,
                resolved,
                gathered,
                gathered_keys,
                cols,
                read,
                blobs,
            )?;
        }
        for runs in &self.levels[1..] {
            if runs.is_empty() {
                continue;
            }
            let p = pending(resolved);
            if p.is_empty() {
                return Ok(());
            }
            let mut run_groups: Vec<(&Arc<RunHandle>, Vec<usize>)> = Vec::new();
            let mut r = 0;
            let mut group: Vec<usize> = Vec::new();
            for k in p {
                let key = keys[k];
                let at_run = r;
                while r < runs.len() && *runs[r].props().max_key < *key {
                    r += 1;
                }
                if r != at_run && !group.is_empty() {
                    run_groups.push((&runs[at_run], std::mem::take(&mut group)));
                }
                if r == runs.len() {
                    break;
                }
                if *runs[r].props().min_key <= *key {
                    group.push(k);
                }
            }
            if !group.is_empty() {
                run_groups.push((&runs[r], group));
            }
            let parallel_entries = run_groups.len() >= 2
                && run_groups
                    .iter()
                    .any(|(run, _)| run.supports_parallel_reads());
            if parallel_entries {
                RunHandle::get_sorted_entries_columns_multi_run(
                    &run_groups,
                    keys,
                    hashes,
                    at,
                    slots,
                    wanted,
                    fill_cache,
                    resolved,
                    gathered,
                    gathered_keys,
                    cols,
                    read,
                    blobs,
                )?;
            } else {
                for (run, group) in &run_groups {
                    run.get_sorted_entries_columns(
                        keys,
                        hashes,
                        group,
                        at,
                        slots,
                        wanted,
                        fill_cache,
                        resolved,
                        gathered,
                        gathered_keys,
                        cols,
                        read,
                        blobs,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Every entry of `key` in the runs, newest first (`retained_values`); runs whose filter or
    /// key range excludes `key` are skipped.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn versions(&self, key: &[u8], hash: u64) -> Result<Vec<(Timestamp, Option<RunValue>)>> {
        let mut out = Vec::new();
        let mut collect = |run: &Arc<RunHandle>| -> Result<()> {
            if !run.may_contain(key, hash)? {
                return Ok(());
            }
            if run.is_grouped() {
                // Read format 2 via the point path rather than a cursor that would rebuild the
                // key's group.
                out.extend(run.versions_of(key)?);
                return Ok(());
            }
            let mut c = RunCursor::seek(run.clone(), Seek::At(key, Timestamp::new(u64::MAX)))?;
            while let Some(e) = c.entry() {
                if e.key != key {
                    break;
                }
                out.push((e.ts, e.value().cloned()));
                c.advance()?;
            }
            Ok(())
        };
        for run in &self.levels[0] {
            collect(run)?;
        }
        for l in 1..LEVELS {
            if let Some(i) = self.covering(l, key) {
                collect(&self.levels[l][i])?;
            }
        }
        Ok(out)
    }

    /// Checks the full source order invariant over the runs: for every key, every entry of a
    /// newer run (level 0 in list order, then by level) has a larger `ts` than every entry of
    /// that key in an older run, and runs are internally ordered. Reads every block: for tests
    /// and debug checks only. `Ok(Err(reason))` names the first violation.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn verify_source_order(&self) -> Result<std::result::Result<(), SourceOrderViolation>> {
        // Per key, the smallest ts seen in newer sources.
        let mut oldest_newer: FxMap<Box<[u8]>, Timestamp> = FxMap::new();
        let sources: Vec<Vec<&Arc<RunHandle>>> = self.levels[0]
            .iter()
            .map(|r| vec![r])
            .chain(self.levels[1..].iter().map(|l| l.iter().collect()))
            .collect();
        for (s, runs) in sources.iter().enumerate() {
            let mut here: FxMap<Box<[u8]>, Timestamp> = FxMap::new();
            for run in runs {
                let mut c = RunCursor::seek((*run).clone(), Seek::First)?;
                while let Some(e) = c.entry() {
                    if let Some(newer) = oldest_newer.get(e.key)
                        && e.ts >= *newer
                    {
                        return Ok(Err(SourceOrderViolation {
                            source: s,
                            run_name: run.name().to_owned(),
                            key: e.key.into(),
                            ts: e.ts,
                            newer_ts: *newer,
                        }));
                    }
                    let slot = here.entry(e.key.into()).or_insert(e.ts);
                    *slot = (*slot).min(e.ts);
                    c.advance()?;
                }
            }
            for (k, t) in here {
                let slot = oldest_newer.entry(k).or_insert(t);
                *slot = (*slot).min(t);
            }
        }
        Ok(Ok(()))
    }
}

/// The trees every version lists first, in order ([`Tree::PRIMARY`]: rows).
pub const PRIMARY_TREES: usize = Tree::PRIMARY.len();

/// The runs of a table's trees: what a reader's root names besides the memtables — a list of
/// trees with the row tree first (always present), followed by ordered-index trees by id
/// (including the primary key index for keyed tables, ADR-0090), each tree at most once; flush,
/// compaction and install iterate it.
#[derive(Clone, Debug)]
pub struct Version {
    trees: Vec<Levels>,
}

impl Version {
    /// The primary trees without runs.
    pub fn empty(table: TableId) -> Self {
        Self::from_trees(
            Tree::PRIMARY
                .iter()
                .map(|t| Levels::empty(*t, table))
                .collect(),
        )
    }

    /// A version of `trees`, in list order.
    ///
    /// # Panics
    ///
    /// Panics unless the row tree is first, every tree is of one table, and no tree is listed
    /// twice.
    pub fn from_trees(trees: Vec<Levels>) -> Self {
        assert!(
            trees.len() >= PRIMARY_TREES && trees[0].tree() == Tree::Rows,
            "the row tree first"
        );
        assert!(
            trees.iter().all(|t| t.table() == trees[0].table()),
            "one table"
        );
        for (i, t) in trees.iter().enumerate() {
            assert!(
                trees[..i].iter().all(|u| u.tree() != t.tree()),
                "tree {:?} listed twice",
                t.tree()
            );
        }
        Self { trees }
    }

    /// The table's trees, in list order.
    #[inline]
    pub fn trees(&self) -> &[Levels] {
        &self.trees
    }

    /// The ordered-index trees (every tree after the primary ones), by id.
    #[inline]
    pub fn index_trees(&self) -> &[Levels] {
        &self.trees[PRIMARY_TREES..]
    }

    /// The tree `tree`, if the table has it.
    #[inline]
    pub fn get(&self, tree: Tree) -> Option<&Levels> {
        self.trees.iter().find(|t| t.tree() == tree)
    }

    /// The tree `tree`.
    ///
    /// # Panics
    ///
    /// Panics if the table has no such tree.
    #[inline]
    pub fn tree(&self, tree: Tree) -> &Levels {
        self.get(tree)
            .unwrap_or_else(|| panic!("engine bug: no {tree:?} tree"))
    }

    /// This version with `levels` in place of its tree of the same kind (appended if the
    /// table has none yet).
    ///
    /// # Panics
    ///
    /// Panics if `levels` is of another table.
    #[must_use]
    pub fn with_tree(&self, levels: Levels) -> Self {
        assert_eq!(levels.table(), self.trees[0].table(), "one table");
        let mut v = self.clone();
        match v.trees.iter_mut().find(|t| t.tree() == levels.tree()) {
            Some(t) => *t = levels,
            None => {
                v.trees.push(levels);
                v.trees[PRIMARY_TREES..].sort_by_key(Levels::tree);
            }
        }
        v
    }

    /// This version plus every tree of `current` it lacks (an install built from an older tree
    /// list keeps an index tree added meanwhile, `index_added`).
    #[must_use]
    pub fn with_trees_of(mut self, current: &Version) -> Self {
        let missing: Vec<Levels> = current
            .trees
            .iter()
            .filter(|t| self.get(t.tree()).is_none())
            .cloned()
            .collect();
        if !missing.is_empty() {
            self.trees.extend(missing);
            self.trees[PRIMARY_TREES..].sort_by_key(Levels::tree);
        }
        self
    }

    /// This version with only the trees `keep` accepts (the row tree always stays; a dropped
    /// index's tree leaves).
    #[must_use]
    pub fn retain_trees(mut self, keep: impl Fn(Tree) -> bool) -> Self {
        let mut i = 0;
        self.trees.retain(|t| {
            i += 1;
            i <= PRIMARY_TREES || keep(t.tree())
        });
        self
    }

    /// The row tree.
    #[inline]
    pub fn rows(&self) -> &Levels {
        &self.trees[0]
    }

    /// The handle of run `id` in any tree.
    pub fn find(&self, id: FileId) -> Option<&Arc<RunHandle>> {
        self.trees.iter().find_map(|t| t.find(id))
    }

    /// Pinned run metadata of every tree.
    pub fn metadata_bytes(&self) -> usize {
        self.trees.iter().map(Levels::metadata_bytes).sum()
    }
}

/// A change of one tree's levels: remove runs, add runs to one level (a compaction's or a trivial
/// move's install). Applied to the manifest entry current at install time.
///
/// **One compaction per tree** (the authority's per-tree compaction mutex): between a
/// compaction's pick and its install only flushes and spills change the tree, and they add
/// level-0 runs in front (newer sources, which the drop rule needs not check). The edit records
/// the [`deep_fingerprint`] of the tree when picked; any change of a level ≥ 1 since (another
/// edit, which the assumption excludes) makes it stale, since the drop rule's base-level
/// sources were fixed at pick time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelEdit {
    /// Runs removed, with their levels.
    pub removed: Vec<(usize, FileId)>,
    /// The level the runs are added to.
    pub level: usize,
    /// Runs added (by key for levels ≥ 1; for level 0 a GC rewrite's output, which takes its
    /// input's place).
    pub added: Vec<RunRef>,
    /// The [`deep_fingerprint`] of the tree the edit was planned on.
    pub deep: u64,
}

impl LevelEdit {
    /// Whether the levels ≥ 1 of `tree` are those the edit was planned on and every removed
    /// run is still at its level (else the edit is stale: its outputs are retired). O(runs).
    pub fn is_current(&self, tree: &LsmTree) -> bool {
        deep_fingerprint(tree) == self.deep
            && self.removed.iter().all(|(l, id)| {
                tree.levels
                    .get(*l)
                    .is_some_and(|runs| runs.iter().any(|r| r.file.id == *id))
            })
    }

    /// `tree` with the edit applied: the removed runs taken out; the added runs put in their
    /// level by key (levels ≥ 1) or at the place of the first removed level-0 run (level 0,
    /// the front if none). Trailing empty levels are dropped (at least level 0 stays).
    ///
    /// # Errors
    ///
    /// The reason, if the edit is stale ([`LevelEdit::is_current`]) or the result breaks a
    /// level shape (an engine bug).
    pub fn apply(&self, tree: &LsmTree) -> std::result::Result<LsmTree, LevelShapeError> {
        if !self.is_current(tree) {
            return Err(LevelShapeError::StaleEdit);
        }
        if self.level >= LEVELS {
            return Err(LevelShapeError::OutputLevelOutOfRange(self.level));
        }
        let mut levels = tree.levels.clone();
        levels.resize_with(LEVELS, Vec::new);
        let mut l0_at = None;
        for (l, id) in &self.removed {
            let runs = &mut levels[*l];
            let i = runs
                .iter()
                .position(|r| r.file.id == *id)
                .ok_or(LevelShapeError::RemovedRunMissing(*id))?;
            runs.remove(i);
            if *l == 0 {
                l0_at = Some(l0_at.map_or(i, |a: usize| a.min(i)));
            }
        }
        let target = &mut levels[self.level];
        if self.level == 0 {
            let at = l0_at.unwrap_or(0);
            target.splice(at..at, self.added.iter().cloned());
        } else {
            target.extend(self.added.iter().cloned());
            target.sort_by(|a, b| a.min_key.cmp(&b.min_key));
        }
        let depth = levels
            .iter()
            .rposition(|l| !l.is_empty())
            .map_or(1, |d| d + 1);
        levels.truncate(depth);
        let refs: Vec<Vec<&RunRef>> = levels.iter().map(|l| l.iter().collect()).collect();
        check_shape(&refs)?;
        Ok(LsmTree { levels })
    }
}
