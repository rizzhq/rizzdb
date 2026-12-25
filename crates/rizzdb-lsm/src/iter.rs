//! Point reads and merging iterators over a tree's sources.
//!
//! A tree's sources, newest first: the memtables (active, then frozen newest first; a
//! [`Mem`] each), then the runs of its [`Levels`] (level 0 newest first, then one sorted level
//! after another). By the source order invariant, the newest entry of a key at or below `T` is
//! in the first source that has any entry of that key at or below `T`, so a point read stops
//! there ([`point_read`]) and a merge over all sources in entry order (key ascending, `ts`
//! descending) meets, per key, the deciding entry first ([`MergeCursor::next_key`]). Point reads
//! and scans therefore return the same version of every key at one snapshot (Invariant 1).
//!
//! Values are [`RunValue`]s whatever the source: a row-tree memtable entry becomes a `Row`
//! built from its column values, a key-tree entry its owner sequence.

use std::cmp::Ordering;
use std::ops::Bound;
use std::sync::Arc;

use crate::memtable::{DeltaCursor, DeltaRoot};
use rizzdb_core::{Result, Row, Timestamp};

use crate::bloom::key_hash;
use crate::key::{entry_cmp, row_key, row_sequence};
use crate::keylog::{KeyLogCursor, KeyLogRevCursor, KeyLogRoot};
use crate::run::{EntryRef, RunCursor, RunHandle, RunValue, Seek, Tree};
use crate::version::{LEVELS, Levels};

/// The largest timestamp (a seek to the first entry of a key).
const NEWEST: Timestamp = Timestamp::new(u64::MAX);

/// A published memtable root of one tree (a read source).
#[derive(Clone, Copy, Debug)]
pub enum Mem<'a> {
    /// The row tree's delta log (keys: [`row_key`]s).
    Rows(&'a DeltaRoot),
    /// The key tree's key log.
    Keys(&'a KeyLogRoot),
}

/// The row-tree key bound of `from` as a delta-log cursor's `after`.
fn after_of(from: Bound<&[u8]>) -> Option<u64> {
    fn lex_bound(k: &[u8], included: bool) -> Option<u64> {
        if let Some(seq) = row_sequence(k) {
            return if included {
                seq.checked_sub(1)
            } else {
                Some(seq)
            };
        }
        // Non-8-byte key compared lexicographically against 8-byte big-endian row keys.
        if k.len() < 8 {
            let mut buf = [0u8; 8];
            buf[..k.len()].copy_from_slice(k);
            let seq = u64::from_be_bytes(buf);
            // Any 8-byte key with prefix `k` is strictly > `k`, so both Included(k) and
            // Excluded(k) start at `seq`.
            seq.checked_sub(1)
        } else {
            let seq = u64::from_be_bytes([k[0], k[1], k[2], k[3], k[4], k[5], k[6], k[7]]);
            // Any 8-byte key with prefix `k[..8]` is strictly < `k`, so both Included(k) and
            // Excluded(k) skip `seq` and start strictly after `seq`.
            Some(seq)
        }
    }
    match from {
        Bound::Unbounded => None,
        Bound::Included(k) => lex_bound(k, true),
        Bound::Excluded(k) => lex_bound(k, false),
    }
}

fn row_value(root: &DeltaRoot, entry: Option<u32>) -> Option<RunValue> {
    entry.map(|e| RunValue::Row(root.row(e)))
}

impl<'a> Mem<'a> {
    /// Whether this memtable matches `tree` (`Rows` vs key-form `Index(_)`).
    pub fn matches_tree(&self, tree: Tree) -> bool {
        match self {
            Mem::Rows(_) => !tree.is_key_form(),
            Mem::Keys(_) => tree.is_key_form(),
        }
    }

    /// The newest entry of `key` with `ts ≤ at`: `None` = no entry, `Some((t, None))` = a
    /// tombstone, `Some((t, Some(v)))` = a put.
    pub fn newest_at(&self, key: &[u8], at: Timestamp) -> Option<(Timestamp, Option<RunValue>)> {
        match self {
            Mem::Rows(root) => {
                let seq = row_sequence(key)?;
                root.newest_at(seq, at)
                    .map(|(t, e)| (t, row_value(root, e)))
            }
            Mem::Keys(root) => root
                .newest_at(key, at)
                .map(|(t, o)| (t, o.map(RunValue::Owner))),
        }
    }

    /// Every entry of `key`, newest first.
    pub fn versions(&self, key: &[u8]) -> Vec<(Timestamp, Option<RunValue>)> {
        match self {
            Mem::Rows(root) => {
                let Some(seq) = row_sequence(key) else {
                    return Vec::new();
                };
                root.versions_of(seq)
                    .into_iter()
                    .map(|(t, e)| (t, row_value(root, e)))
                    .collect()
            }
            Mem::Keys(root) => root
                .cursor(Bound::Included(key))
                .take_while(|(k, _, _)| **k == *key)
                .map(|(_, t, o)| (t, o.map(RunValue::Owner)))
                .collect(),
        }
    }

    /// A cursor over the entries of keys in `from`'s range, in entry order.
    pub fn cursor(&self, from: Bound<&[u8]>) -> MemCursor {
        self.cursor_bounded(from, Bound::Unbounded)
    }

    /// Like [`Mem::cursor`], pruning unsealed key-log tail entries outside `[from, upper]`.
    pub fn cursor_bounded(&self, from: Bound<&[u8]>, upper: Bound<&[u8]>) -> MemCursor {
        let inner = match self {
            Mem::Rows(root) => {
                MemInner::Rows(Box::new(((*root).clone(), root.cursor(after_of(from)))))
            }
            Mem::Keys(root) => MemInner::Keys(root.cursor_bounded(from, upper)),
        };
        let mut c = MemCursor {
            inner,
            current: None,
        };
        c.advance();
        c
    }

    /// Whether the memtable holds no entry.
    pub fn is_empty(&self) -> bool {
        match self {
            Mem::Rows(root) => root.version_count() == 0,
            Mem::Keys(root) => root.is_empty(),
        }
    }
}

enum MemInner {
    /// Boxed: a delta root and its cursor are large.
    Rows(Box<(DeltaRoot, DeltaCursor)>),
    Keys(KeyLogCursor),
}

enum MemKey {
    Row([u8; 8]),
    Shared(Arc<[u8]>),
}

impl MemKey {
    fn as_bytes(&self) -> &[u8] {
        match self {
            MemKey::Row(b) => b,
            MemKey::Shared(b) => b,
        }
    }
}

/// A cursor over one memtable's entries in entry order (owns clones of the root's parts).
pub struct MemCursor {
    inner: MemInner,
    current: Option<(MemKey, Timestamp, Option<RunValue>)>,
}

impl std::fmt::Debug for MemCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemCursor")
            .field(
                "current",
                &self.current.as_ref().map(|c| (c.0.as_bytes(), c.1)),
            )
            .finish_non_exhaustive()
    }
}

impl MemCursor {
    /// The current entry, `None` at the end.
    pub fn entry(&self) -> Option<EntryRef<'_>> {
        self.current
            .as_ref()
            .map(|(key, ts, value)| EntryRef::new(key.as_bytes(), *ts, value.as_ref()))
    }

    /// Moves to the next entry.
    pub fn advance(&mut self) {
        self.current = match &mut self.inner {
            MemInner::Rows(rows) => {
                let (root, cursor) = &mut **rows;
                cursor
                    .next()
                    .map(|(seq, ts, e)| (MemKey::Row(row_key(seq)), ts, row_value(root, e)))
            }
            MemInner::Keys(cursor) => cursor
                .next()
                .map(|(key, ts, o)| (MemKey::Shared(key), ts, o.map(RunValue::Owner))),
        };
    }
}

/// A cursor over the runs of one level ≥ 1 (sorted, disjoint key ranges), one run at a time.
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct LevelCursor {
    runs: Vec<Arc<RunHandle>>,
    /// The run the cursor is in (`runs.len()` at the end).
    at: usize,
    cursor: Option<RunCursor>,
    /// Whether this cursor is a compaction's input (run cursors outside the cache).
    isolated: bool,
    lazy_values: bool,
}

impl LevelCursor {
    /// A cursor over `runs` (sorted by key, disjoint) at the first entry of a key in `from`'s
    /// range.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn new(runs: Vec<Arc<RunHandle>>, from: Bound<&[u8]>) -> Result<Self> {
        Self::new_as(runs, from, false)
    }

    fn new_as(runs: Vec<Arc<RunHandle>>, from: Bound<&[u8]>, isolated: bool) -> Result<Self> {
        Self::new_mode(runs, from, isolated, false)
    }

    fn new_mode(
        runs: Vec<Arc<RunHandle>>,
        from: Bound<&[u8]>,
        isolated: bool,
        lazy_values: bool,
    ) -> Result<Self> {
        let (at, seek) = match from {
            Bound::Unbounded => (0, Seek::First),
            Bound::Included(k) => (
                runs.partition_point(|r| *r.props().max_key < *k),
                Seek::At(k, NEWEST),
            ),
            Bound::Excluded(k) => (
                runs.partition_point(|r| *r.props().max_key <= *k),
                Seek::AfterKey(k),
            ),
        };
        let mut c = Self {
            runs,
            at,
            cursor: None,
            isolated,
            lazy_values,
        };
        if let Some(run) = c.runs.get(at) {
            c.cursor = Some(RunCursor::seek_mode(
                run.clone(),
                seek,
                isolated,
                lazy_values,
            )?);
            c.skip_ended()?;
        }
        Ok(c)
    }

    /// Moves past ended run cursors to the first entry of the next run.
    fn skip_ended(&mut self) -> Result<()> {
        while self.cursor.as_ref().is_some_and(|c| c.entry().is_none()) {
            self.at += 1;
            self.cursor = match self.runs.get(self.at) {
                Some(run) => Some(RunCursor::seek_mode(
                    run.clone(),
                    Seek::First,
                    self.isolated,
                    self.lazy_values,
                )?),
                None => None,
            };
        }
        Ok(())
    }

    /// The current entry, `None` at the end.
    pub fn entry(&self) -> Option<EntryRef<'_>> {
        self.cursor.as_ref()?.entry()
    }

    /// Moves to the next entry.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn advance(&mut self) -> Result<()> {
        if let Some(c) = &mut self.cursor {
            c.advance()?;
            self.skip_ended()?;
        }
        Ok(())
    }
}

/// One source of a merge.
#[derive(Debug)]
enum Source {
    Mem(MemCursor),
    Run(RunCursor),
    Level(LevelCursor),
}

impl Source {
    fn entry(&self) -> Option<EntryRef<'_>> {
        match self {
            Source::Mem(c) => c.entry(),
            Source::Run(c) => c.entry(),
            Source::Level(c) => c.entry(),
        }
    }

    fn advance(&mut self) -> Result<()> {
        match self {
            Source::Mem(c) => {
                c.advance();
                Ok(())
            }
            Source::Run(c) => c.advance(),
            Source::Level(c) => c.advance(),
        }
    }
}

/// The deciding entry of one key at a read timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyVersion {
    /// The key.
    pub key: Box<[u8]>,
    /// The newest entry of the key with `ts ≤ T`: `None` if every entry is newer than `T`,
    /// `Some((t, None))` a tombstone, `Some((t, Some(v)))` a put.
    pub version: Option<(Timestamp, Option<RunValue>)>,
}

impl KeyVersion {
    /// The visible put's value, if the key is live at `T`.
    pub fn visible(&self) -> Option<&RunValue> {
        self.version.as_ref()?.1.as_ref()
    }
}

/// A merge of sources (newest first) in entry order: key ascending, then `ts` descending. A
/// linear minimum over the sources per entry (at most a few dozen: memtables, level-0 runs and
/// six levels).
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct MergeCursor {
    /// Newest first.
    sources: Vec<Source>,
    /// The source holding the smallest current entry.
    min: Option<usize>,
    read: u64,
}

impl MergeCursor {
    /// A merge of `mems` (newest first) and the runs of `levels`, from the first entry of a key
    /// in `from`'s range (`scan_chunk`, `scan_key_range`).
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn new(mems: &[Mem<'_>], levels: &Levels, from: Bound<&[u8]>) -> Result<Self> {
        Self::with_bounds(mems, levels, from, Bound::Unbounded)
    }

    /// Like [`MergeCursor::new`], but prunes unsealed key-log tail entries and L0 runs whose key
    /// range does not overlap `[from, upper]`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn with_bounds(
        mems: &[Mem<'_>],
        levels: &Levels,
        from: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<Self> {
        let mut sources: Vec<Source> = Vec::with_capacity(mems.len() + levels.level(0).len() + 2);
        for m in mems {
            if !m.is_empty() {
                let c = m.cursor_bounded(from, upper);
                if c.entry().is_some() {
                    sources.push(Source::Mem(c));
                }
            }
        }
        let overlaps = |run: &RunHandle| {
            let props = run.props();
            let below_from = match from {
                Bound::Included(lo) => *props.max_key < *lo,
                Bound::Excluded(lo) => *props.max_key <= *lo,
                Bound::Unbounded => false,
            };
            let above_upper = match upper {
                Bound::Included(hi) => *props.min_key > *hi,
                Bound::Excluded(hi) => *props.min_key >= *hi,
                Bound::Unbounded => false,
            };
            !below_from && !above_upper
        };
        for run in levels.level(0) {
            if overlaps(run) {
                let c = run_cursor(run.clone(), from)?;
                if c.entry().is_some() {
                    sources.push(Source::Run(c));
                }
            }
        }
        for l in 1..LEVELS {
            let level = levels.level(l);
            if level.is_empty() {
                continue;
            }
            let start = match from {
                Bound::Unbounded => 0,
                Bound::Included(k) => level.partition_point(|r| *r.props().max_key < *k),
                Bound::Excluded(k) => level.partition_point(|r| *r.props().max_key <= *k),
            };
            if start >= level.len() {
                continue;
            }
            let end = match upper {
                Bound::Unbounded => level.len(),
                Bound::Included(k) => level.partition_point(|r| *r.props().min_key <= *k),
                Bound::Excluded(k) => level.partition_point(|r| *r.props().min_key < *k),
            };
            if end <= start {
                continue;
            }
            if end - start == 1 {
                let c = run_cursor(level[start].clone(), from)?;
                if c.entry().is_some() {
                    sources.push(Source::Run(c));
                }
            } else {
                let c = LevelCursor::new(level[start..end].to_vec(), from)?;
                if c.entry().is_some() {
                    sources.push(Source::Level(c));
                }
            }
        }
        Self::from_sources(sources)
    }

    /// A merge of `mems` and the runs of `levels` that may hold an entry starting with `prefix`
    /// (ADR-0029 decision 3), from the first entry at or after `prefix`. A run is skipped when
    /// its key range ends below `prefix` or starts above every key with it, or its Bloom filter
    /// (over the entries' tuple prefixes) excludes `prefix` ([`RunHandle::may_contain_prefix`]).
    /// Only the entries starting with `prefix` are complete: the caller stops at the first entry
    /// that does not start with it.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn with_prefix(mems: &[Mem<'_>], levels: &Levels, prefix: &[u8]) -> Result<Self> {
        let from = Bound::Included(prefix);
        let upper_buf = prefix_succ(prefix);
        let upper = match upper_buf.as_deref() {
            Some(hi) => Bound::Excluded(hi),
            None => Bound::Unbounded,
        };
        let hash = key_hash(prefix);
        let mut sources: Vec<Source> = mems
            .iter()
            .map(|m| Source::Mem(m.cursor_bounded(from, upper)))
            .collect();
        for run in levels.level(0) {
            if run.may_contain_prefix(prefix, hash)? {
                sources.push(Source::Run(run_cursor(run.clone(), from)?));
            }
        }
        for l in 1..LEVELS {
            let mut runs = Vec::new();
            for r in levels.level(l) {
                if r.may_contain_prefix(prefix, hash)? {
                    runs.push(r.clone());
                }
            }
            if !runs.is_empty() {
                sources.push(Source::Level(LevelCursor::new(runs, from)?));
            }
        }
        Self::from_sources(sources)
    }

    /// A merge of single runs (newest first, e.g. level-0 inputs) followed by sorted levels
    /// (each a list of disjoint runs by key), from the first entry (compaction inputs). Its
    /// run cursors are isolated ([`RunCursor::seek_isolated`]): they read format-2 groups
    /// outside the cache and expose their columns.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn over_runs(runs: &[Arc<RunHandle>], levels: &[Vec<Arc<RunHandle>>]) -> Result<Self> {
        let mut sources = Vec::with_capacity(runs.len() + levels.len());
        for run in runs {
            sources.push(Source::Run(RunCursor::seek_isolated(
                run.clone(),
                Seek::First,
            )?));
        }
        for level in levels {
            if !level.is_empty() {
                sources.push(Source::Level(LevelCursor::new_as(
                    level.clone(),
                    Bound::Unbounded,
                    true,
                )?));
            }
        }
        Self::from_sources(sources)
    }

    fn from_sources(sources: Vec<Source>) -> Result<Self> {
        let mut m = Self {
            sources,
            min: None,
            read: 0,
        };
        m.find_min()?;
        Ok(m)
    }

    fn find_min(&mut self) -> Result<()> {
        if self.sources.len() == 1 {
            self.min = self.sources[0].entry().map(|_| 0);
            return Ok(());
        }
        let mut min: Option<(usize, EntryRef<'_>)> = None;
        for (s, src) in self.sources.iter().enumerate() {
            let Some(e) = src.entry() else { continue };
            let smaller = match &min {
                None => true,
                Some((_, m)) => {
                    let order = entry_cmp((e.key, e.ts), (m.key, m.ts));
                    // Equal (key, ts) in two sources breaks the source order invariant and would
                    // otherwise feed duplicate (key, ts) entries into compaction in release builds.
                    if order == Ordering::Equal {
                        return Err(rizzdb_core::Error::StorageCorrupted {
                            file: "merge".to_owned(),
                            offset: 0,
                            reason: format!(
                                "duplicate (key, ts) at ts {} across overlapping sources",
                                e.ts.get()
                            ),
                        });
                    }
                    order == Ordering::Less
                }
            };
            if smaller {
                min = Some((s, e));
            }
        }
        self.min = min.map(|(s, _)| s);
        Ok(())
    }

    /// The current entry, `None` at the end.
    pub fn entry(&self) -> Option<EntryRef<'_>> {
        self.sources[self.min?].entry()
    }

    /// Moves to the next entry.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn advance(&mut self) -> Result<()> {
        if let Some(s) = self.min {
            self.sources[s].advance()?;
            self.read += 1;
            self.find_min()?;
        }
        Ok(())
    }

    /// Entries passed by [`MergeCursor::advance`] so far (step accounting).
    pub fn entries_read(&self) -> u64 {
        self.read
    }

    /// Passes every entry of the next key and returns its deciding entry at `at`: the first
    /// with `ts ≤ at` (by the invariant the newest across sources). `None` at the end. Work:
    /// the key's entries.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn next_key(&mut self, at: Timestamp) -> Result<Option<KeyVersion>> {
        let Some(e) = self.entry() else {
            return Ok(None);
        };
        let key: Box<[u8]> = e.key.into();
        let mut version = None;
        while let Some(e) = self.entry() {
            if *e.key != *key {
                break;
            }
            if version.is_none() && e.ts <= at {
                version = Some((e.ts, e.value().cloned()));
            }
            self.advance()?;
        }
        Ok(Some(KeyVersion { key, version }))
    }

    /// Like [`MergeCursor::next_key`], reusing `key_buf` to avoid allocating a `Box<[u8]>` per
    /// key. Returns `Ok(None)` at EOF, else `Ok(Some(version))` with the key's bytes written
    /// into `key_buf`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::type_complexity)]
    pub fn next_key_into(
        &mut self,
        at: Timestamp,
        key_buf: &mut Vec<u8>,
    ) -> Result<Option<Option<(Timestamp, Option<RunValue>)>>> {
        let Some(e) = self.entry() else {
            return Ok(None);
        };
        key_buf.clear();
        key_buf.extend_from_slice(e.key);
        let mut version = None;
        while let Some(e) = self.entry() {
            if e.key != key_buf.as_slice() {
                break;
            }
            if version.is_none() && e.ts <= at {
                version = Some((e.ts, e.value().cloned()));
            }
            self.advance()?;
        }
        Ok(Some(version))
    }

    /// Like [`MergeCursor::new`] with unbounded range, reading run blocks outside the block
    /// cache and leaving row-format entries un-decoded on advance so a filtered row scan only
    /// decodes filter slots for non-matching rows.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn new_lazy(mems: &[Mem<'_>], levels: &Levels) -> Result<Self> {
        let mut sources: Vec<Source> = Vec::with_capacity(mems.len() + levels.level(0).len() + 2);
        for m in mems {
            if !m.is_empty() {
                let c = m.cursor(Bound::Unbounded);
                if c.entry().is_some() {
                    sources.push(Source::Mem(c));
                }
            }
        }
        let open_runs = levels.level(0).len().saturating_add(1);
        let per_run_span = ((2 << 20) / open_runs).clamp(32 << 10, 256 << 10);
        for run in levels.level(0) {
            let c = RunCursor::seek_lazy_capped(run.clone(), Seek::First, per_run_span)?;
            if c.entry().is_some() {
                sources.push(Source::Run(c));
            }
        }
        for l in 1..LEVELS {
            let level = levels.level(l);
            if level.is_empty() {
                continue;
            }
            if level.len() == 1 {
                let c = RunCursor::seek_lazy_capped(level[0].clone(), Seek::First, per_run_span)?;
                if c.entry().is_some() {
                    sources.push(Source::Run(c));
                }
            } else {
                let c = LevelCursor::new_mode(level.to_vec(), Bound::Unbounded, true, true)?;
                if c.entry().is_some() {
                    sources.push(Source::Level(c));
                }
            }
        }
        Self::from_sources(sources)
    }

    /// Like [`MergeCursor::next_key_into`], evaluating `pred` on the newest visible put before
    /// decoding its full [`RunValue`]. Returns `Ok(None)` at EOF, `Ok(Some(None))` when the
    /// key has no visible put or fails `pred`, or `Ok(Some(Some((ts, row))))` when it matches.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`, or an error from `pred`.
    #[allow(clippy::type_complexity)]
    pub fn next_key_filtered_row(
        &mut self,
        at: Timestamp,
        key_buf: &mut Vec<u8>,
        mut pred: impl FnMut(&EntryRef<'_>) -> Result<bool>,
    ) -> Result<Option<Option<(Timestamp, Row)>>> {
        let Some(e) = self.entry() else {
            return Ok(None);
        };
        key_buf.clear();
        key_buf.extend_from_slice(e.key);
        let mut decided = false;
        let mut matched = None;
        while let Some(e) = self.entry() {
            if e.key != key_buf.as_slice() {
                break;
            }
            if !decided && e.ts <= at {
                decided = true;
                if e.is_put() && pred(&e)? {
                    let val =
                        e.try_value()
                            .map_err(|reason| rizzdb_core::Error::StorageCorrupted {
                                file: "row scan".to_owned(),
                                offset: 0,
                                reason,
                            })?;
                    if let Some(RunValue::Row(row)) = val {
                        matched = Some((e.ts, row.clone()));
                    }
                }
            }
            self.advance()?;
        }
        Ok(Some(matched))
    }
}

/// Reverse cursor over a key-log memtable.
#[derive(Debug)]
struct MemRevCursor {
    inner: KeyLogRevCursor,
    current: Option<(Arc<[u8]>, Timestamp, Option<RunValue>)>,
}

impl MemRevCursor {
    fn new(root: &KeyLogRoot, from: Bound<&[u8]>, upper: Bound<&[u8]>) -> Self {
        let mut inner = root.cursor_rev(from, upper);
        let current = inner
            .next()
            .map(|(k, ts, o)| (k, ts, o.map(RunValue::Owner)));
        Self { inner, current }
    }

    fn entry(&self) -> Option<EntryRef<'_>> {
        let (k, ts, v) = self.current.as_ref()?;
        Some(EntryRef::new(k, *ts, v.as_ref()))
    }

    fn retreat(&mut self) {
        self.current = self
            .inner
            .next()
            .map(|(k, ts, o)| (k, ts, o.map(RunValue::Owner)));
    }
}

/// Reverse cursor over a non-overlapping sorted level's runs.
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct RevLevelCursor {
    runs: Vec<Arc<RunHandle>>,
    /// Index of the current run in `runs` (walks downwards to 0).
    idx: usize,
    cursor: Option<RunCursor>,
}

impl RevLevelCursor {
    fn new(runs: Vec<Arc<RunHandle>>, upper: Bound<&[u8]>) -> Result<Self> {
        let mut idx = runs.len();
        let mut cursor = None;
        while idx > 0 {
            idx -= 1;
            let c = RunCursor::seek_last(runs[idx].clone(), upper)?;
            if c.entry().is_some() {
                cursor = Some(c);
                break;
            }
        }
        Ok(Self { runs, idx, cursor })
    }

    fn entry(&self) -> Option<EntryRef<'_>> {
        self.cursor.as_ref()?.entry()
    }

    fn retreat(&mut self) -> Result<()> {
        let Some(c) = &mut self.cursor else {
            return Ok(());
        };
        c.retreat()?;
        if c.entry().is_some() {
            return Ok(());
        }
        self.cursor = None;
        while self.idx > 0 {
            self.idx -= 1;
            let c = RunCursor::seek_last(self.runs[self.idx].clone(), Bound::Unbounded)?;
            if c.entry().is_some() {
                self.cursor = Some(c);
                break;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
enum RevSource {
    Mem(MemRevCursor),
    Run(RunCursor),
    Level(RevLevelCursor),
}

impl RevSource {
    fn entry(&self) -> Option<EntryRef<'_>> {
        match self {
            RevSource::Mem(c) => c.entry(),
            RevSource::Run(c) => c.entry(),
            RevSource::Level(c) => c.entry(),
        }
    }

    fn retreat(&mut self) -> Result<()> {
        match self {
            RevSource::Mem(c) => {
                c.retreat();
                Ok(())
            }
            RevSource::Run(c) => c.retreat(),
            RevSource::Level(c) => c.retreat(),
        }
    }
}

/// Reverse merge cursor over key-tree memtables and LSM levels, yielding keys in strictly
/// descending key order with exact MVCC visibility at `at`.
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct RevMergeCursor {
    /// Newest first.
    sources: Vec<RevSource>,
}

impl RevMergeCursor {
    /// A reverse merge of key-tree `mems` (newest first) and `levels`, over keys in
    /// `[from, upper]`, starting from the largest key satisfying `upper`.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn new(
        mems: &[Mem<'_>],
        levels: &Levels,
        from: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<Self> {
        let mut sources: Vec<RevSource> =
            Vec::with_capacity(mems.len() + levels.level(0).len() + 2);
        for m in mems {
            if !m.is_empty()
                && let Mem::Keys(root) = m
            {
                let c = MemRevCursor::new(root, from, upper);
                if c.entry().is_some() {
                    sources.push(RevSource::Mem(c));
                }
            }
        }
        let overlaps = |run: &RunHandle| {
            let props = run.props();
            let below_from = match from {
                Bound::Included(lo) => *props.max_key < *lo,
                Bound::Excluded(lo) => *props.max_key <= *lo,
                Bound::Unbounded => false,
            };
            let above_upper = match upper {
                Bound::Included(hi) => *props.min_key > *hi,
                Bound::Excluded(hi) => *props.min_key >= *hi,
                Bound::Unbounded => false,
            };
            !below_from && !above_upper
        };
        for run in levels.level(0) {
            if overlaps(run) {
                let c = RunCursor::seek_last(run.clone(), upper)?;
                if c.entry().is_some() {
                    sources.push(RevSource::Run(c));
                }
            }
        }
        for l in 1..LEVELS {
            let level = levels.level(l);
            if level.is_empty() {
                continue;
            }
            let start = match from {
                Bound::Unbounded => 0,
                Bound::Included(k) => level.partition_point(|r| *r.props().max_key < *k),
                Bound::Excluded(k) => level.partition_point(|r| *r.props().max_key <= *k),
            };
            if start >= level.len() {
                continue;
            }
            let end = match upper {
                Bound::Unbounded => level.len(),
                Bound::Included(k) => level.partition_point(|r| *r.props().min_key <= *k),
                Bound::Excluded(k) => level.partition_point(|r| *r.props().min_key < *k),
            };
            if end <= start {
                continue;
            }
            if end - start == 1 {
                let c = RunCursor::seek_last(level[start].clone(), upper)?;
                if c.entry().is_some() {
                    sources.push(RevSource::Run(c));
                }
            } else {
                let c = RevLevelCursor::new(level[start..end].to_vec(), upper)?;
                if c.entry().is_some() {
                    sources.push(RevSource::Level(c));
                }
            }
        }
        Ok(Self { sources })
    }

    /// Passes every entry of the next-largest key and returns its deciding entry at `at`
    /// (the newest version with `ts <= at` across all sources). `None` at the end.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    pub fn prev_key(&mut self, at: Timestamp) -> Result<Option<KeyVersion>> {
        let mut buf = Vec::new();
        let Some(version) = self.prev_key_into(at, &mut buf)? else {
            return Ok(None);
        };
        Ok(Some(KeyVersion {
            key: buf.into_boxed_slice(),
            version,
        }))
    }

    /// Like [`Self::prev_key`], reusing `key_out` instead of allocating a `Box<[u8]>` per key.
    ///
    /// # Errors
    ///
    /// A block's `StorageCorrupted` or `Io`.
    #[allow(clippy::type_complexity)]
    pub fn prev_key_into(
        &mut self,
        at: Timestamp,
        key_out: &mut Vec<u8>,
    ) -> Result<Option<Option<(Timestamp, Option<RunValue>)>>> {
        let mut max_key: Option<&[u8]> = None;
        for src in &self.sources {
            if let Some(e) = src.entry()
                && max_key.is_none_or(|mk| e.key > mk)
            {
                max_key = Some(e.key);
            }
        }
        let Some(mk) = max_key else {
            return Ok(None);
        };
        key_out.clear();
        key_out.extend_from_slice(mk);
        let mut best: Option<(Timestamp, Option<RunValue>)> = None;
        for src in &mut self.sources {
            while let Some(e) = src.entry() {
                if e.key != key_out.as_slice() {
                    break;
                }
                if e.ts <= at && best.as_ref().is_none_or(|(bt, _)| e.ts > *bt) {
                    best = Some((e.ts, e.value().cloned()));
                }
                src.retreat()?;
            }
        }
        Ok(Some(best))
    }
}

/// A run cursor at the first entry of a key in `from`'s range.
fn run_cursor(run: Arc<RunHandle>, from: Bound<&[u8]>) -> Result<RunCursor> {
    match from {
        Bound::Unbounded => RunCursor::seek(run, Seek::First),
        Bound::Included(k) => RunCursor::seek(run, Seek::At(k, NEWEST)),
        Bound::Excluded(k) => RunCursor::seek(run, Seek::AfterKey(k)),
    }
}

/// The point read at `at` of `key` over `mems` (newest first) and `levels`: the first source
/// with an entry of `key` at or below `at` decides (`get`, `key_owner`). `None` = no entry,
/// `Some((t, None))` = a tombstone (absent), `Some((t, Some(v)))` = the visible put.
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
pub fn point_read(
    mems: &[Mem<'_>],
    levels: &Levels,
    key: &[u8],
    at: Timestamp,
) -> Result<Option<(Timestamp, Option<RunValue>)>> {
    for m in mems {
        debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
        if let Some(found) = m.newest_at(key, at) {
            return Ok(Some(found));
        }
    }
    if !levels.key_in_range(key) {
        return Ok(None);
    }
    levels.get(key, key_hash(levels.tree().filter_key(key)), at)
}

/// [`point_read`] of a row's value without its timestamp: a clean format-2 group with
/// `max_ts ≤ at` reads no timestamps. `Some(None)` is a tombstone.
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
pub fn point_read_value(
    mems: &[Mem<'_>],
    levels: &Levels,
    key: &[u8],
    at: Timestamp,
) -> Result<Option<Option<RunValue>>> {
    for m in mems {
        debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
        if let Some((_, v)) = m.newest_at(key, at) {
            return Ok(Some(v));
        }
    }
    if !levels.key_in_range(key) {
        return Ok(None);
    }
    levels.get_value(key, key_hash(levels.tree().filter_key(key)), at)
}

/// Like [`point_read_value`], decoding only the requested column `slots` from runs (memtable
/// hits return the whole row).
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
pub fn point_read_value_projected(
    mems: &[Mem<'_>],
    levels: &Levels,
    key: &[u8],
    at: Timestamp,
    slots: &[usize],
) -> Result<Option<Option<RunValue>>> {
    for m in mems {
        debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
        if let Some((_, v)) = m.newest_at(key, at) {
            return Ok(Some(v));
        }
    }
    if !levels.key_in_range(key) {
        return Ok(None);
    }
    levels.get_value_projected(key, key_hash(levels.tree().filter_key(key)), at, slots)
}

/// Smallest byte string strictly greater than every key starting with `prefix` (`None` if
/// `prefix` is empty or all `0xFF` bytes).
fn prefix_succ(prefix: &[u8]) -> Option<Vec<u8>> {
    let i = prefix.iter().rposition(|&b| b != 0xFF)?;
    let mut out = prefix[..=i].to_vec();
    out[i] += 1;
    Some(out)
}

/// Zero-allocation point probe on an ordered-index tree (`Tree::Index(_)`: `tuple ‖ seq_be_8 → seq`)
/// for a live owner matching exact tuple `prefix` at `at` (ADR-0090).
///
/// Visits memtables newest first, then level 0 newest first, then overlapping runs of levels ≥ 1,
/// tracking tombstoned `RowId` sequences so historical delete-and-reinsert cycles resolve with
/// exact MVCC visibility and zero heap allocation in the common case.
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
pub fn prefix_probe(
    mems: &[Mem<'_>],
    levels: &Levels,
    prefix: &[u8],
    at: Timestamp,
) -> Result<Option<u64>> {
    debug_assert!(levels.tree().is_key_form(), "prefix_probe on index tree");
    let mut dead_seqs = Vec::new();
    for m in mems {
        debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
        if let Mem::Keys(root) = m
            && let Some(owner) = root.probe_prefix(prefix, at, &mut dead_seqs)
        {
            return Ok(Some(owner));
        }
    }
    levels.probe_prefix(prefix, key_hash(prefix), at, &mut dead_seqs)
}

/// Batched [`prefix_probe`] over `prefixes`, writing one `Option<u64>` per prefix into `out`
/// in input order (ADR-0090). Reuses a single scratch vector across probes.
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
pub fn multi_prefix_probe(
    mems: &[Mem<'_>],
    levels: &Levels,
    prefixes: &[&[u8]],
    at: Timestamp,
    out: &mut Vec<Option<u64>>,
) -> Result<()> {
    debug_assert!(
        levels.tree().is_key_form(),
        "multi_prefix_probe on index tree"
    );
    out.clear();
    if prefixes.is_empty() {
        return Ok(());
    }
    let sorted = prefixes.windows(2).all(|w| w[0] <= w[1]);
    if sorted {
        out.resize(prefixes.len(), None);
        let mut dead_seqs = vec![Vec::new(); prefixes.len()];
        let mut any_pending = false;
        for (k, &prefix) in prefixes.iter().enumerate() {
            for m in mems {
                debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
                if let Mem::Keys(root) = m
                    && let Some(owner) = root.probe_prefix(prefix, at, &mut dead_seqs[k])
                {
                    out[k] = Some(owner);
                    break;
                }
            }
            if out[k].is_none() {
                any_pending = true;
            }
        }
        if any_pending {
            let hashes: Vec<u64> = prefixes.iter().map(|p| key_hash(p)).collect();
            levels.multi_probe_prefix(prefixes, &hashes, at, &mut dead_seqs, out)?;
        }
        return Ok(());
    }
    let mut order: Vec<usize> = (0..prefixes.len()).collect();
    order.sort_by(|&a, &b| prefixes[a].cmp(prefixes[b]));
    let sorted_prefixes: Vec<&[u8]> = order.iter().map(|&i| prefixes[i]).collect();
    let mut sorted_out = vec![None; prefixes.len()];
    let mut dead_seqs = vec![Vec::new(); prefixes.len()];
    let mut any_pending = false;
    for (k, &prefix) in sorted_prefixes.iter().enumerate() {
        for m in mems {
            debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
            if let Mem::Keys(root) = m
                && let Some(owner) = root.probe_prefix(prefix, at, &mut dead_seqs[k])
            {
                sorted_out[k] = Some(owner);
                break;
            }
        }
        if sorted_out[k].is_none() {
            any_pending = true;
        }
    }
    if any_pending {
        let hashes: Vec<u64> = sorted_prefixes.iter().map(|p| key_hash(p)).collect();
        levels.multi_probe_prefix(
            &sorted_prefixes,
            &hashes,
            at,
            &mut dead_seqs,
            &mut sorted_out,
        )?;
    }
    out.resize(prefixes.len(), None);
    for (k, orig) in order.into_iter().enumerate() {
        out[orig] = sorted_out[k];
    }
    Ok(())
}

/// The batched point read at `at` of `keys` (strictly ascending) over `mems` (newest first)
/// and `levels`: `out` gets one entry per key, as [`point_read`] of that key would return it.
/// One pass over the sources, newest first; each source is asked only for the keys not yet
/// resolved; a run touches each block it needs once ([`Levels::get_sorted`]).
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
#[allow(clippy::type_complexity)]
pub fn multi_point_read(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    multi_point_read_projected(mems, levels, keys, at, None, out)
}

/// [`multi_point_read`] decoding run values of the row tree projected to `slots`
/// ([`crate::Block::value_columns`]): a found row holds the requested slots as
/// [`crate::run::sparse_row`] packs them (memtable rows are whole). `None`: whole values.
///
/// With `slots`, a row found in a clean format-2 group with `max_ts ≤ at` reports the group's
/// `max_ts` as its timestamp (no timestamps chunk is read): an upper bound, not the version's
/// own. A projected read (`Projection::Columns`) drops it.
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
#[allow(clippy::type_complexity)]
pub fn multi_point_read_projected(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    slots: Option<&[usize]>,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    multi_point_read_projected_with_cache(mems, levels, keys, at, slots, true, out)
}

/// Like [`multi_point_read_projected`], skipping `BlockCache` insertion on misses when
/// `fill_cache` is `false` (still reading warm cached blocks).
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
#[allow(clippy::type_complexity)]
pub fn multi_point_read_projected_with_cache(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    slots: Option<&[usize]>,
    fill_cache: bool,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    // Always assert ordering: one pass is cheaper than sorting, and a batched read of unsorted
    // keys would return wrong results silently.
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "multi_point_read keys strictly ascending"
    );
    out.clear();
    out.resize(keys.len(), None);
    for m in mems {
        debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
        if m.is_empty() {
            continue;
        }
        for (k, key) in keys.iter().enumerate() {
            if out[k].is_none() {
                out[k] = m.newest_at(key, at);
            }
        }
    }
    if out.iter().all(Option::is_some) {
        return Ok(());
    }
    let hashes: Vec<u64> = keys
        .iter()
        .map(|k| key_hash(levels.tree().filter_key(k)))
        .collect();
    levels.get_sorted_with_cache(keys, &hashes, at, slots, fill_cache, out)
}

/// The answer of [`multi_point_read_columns`].
#[derive(Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct ColumnFetch {
    /// Per key: whether its put was gathered into [`ColumnFetch::columns`].
    pub gathered: Vec<bool>,
    /// The other keys a memtable or the per-key path ([`multi_point_read_projected`]) found
    /// an entry of at `at`: the key's index, the entry's timestamp and value (`None`: a
    /// tombstone), in key order. A key neither gathered nor here has no entry at `at`.
    pub read: Vec<(usize, Timestamp, Option<RunValue>)>,
    /// One per requested slot: the gathered keys' values, in key order.
    pub columns: Vec<rizzdb_core::Column>,
}

/// Where a key's newest version at `at` lies, as far as the gather decides it.
enum Probe {
    /// At position `p` of group `g` of the run: dense (so clean), `max_ts ≤ at`, every
    /// requested slot within the group's.
    Gather(usize, u32),
    /// Not in this source: the next one decides.
    Absent,
    /// The per-key path decides.
    PerKey,
}

/// `k` against the row key of `s` (`row_key`, big-endian: an 8-byte key compares as its
/// number, without a byte comparison).
fn cmp_row_key(k: &[u8], s: u64) -> std::cmp::Ordering {
    match <[u8; 8]>::try_from(k) {
        Ok(k) => u64::from_be_bytes(k).cmp(&s),
        Err(_) => k.cmp(&row_key(s)[..]),
    }
}

/// Probes `run` for sequence `s` from its group cursor `g` (advanced; the keys ascend), lazily
/// loading and reusing `dir_slot` once per touched run.
fn probe(
    run: &RunHandle,
    dir_slot: &mut Option<Arc<crate::run::GroupDir>>,
    g: &mut usize,
    s: u64,
    at: Timestamp,
    slots: &[usize],
) -> Result<Probe> {
    if !run.is_grouped() {
        // A run without groups (entries-format): use the per-key path.
        return Ok(Probe::PerKey);
    }
    if cmp_row_key(&run.props().min_key, s).is_gt() || cmp_row_key(&run.props().max_key, s).is_lt()
    {
        return Ok(Probe::Absent);
    }
    let groups = match dir_slot {
        Some(dir) => dir,
        None => dir_slot.insert(run.groups()?),
    };
    while *g < groups.len() && groups[*g].last_seq < s {
        *g += 1;
    }
    // A sequence between two groups' ranges, or past the last, has no entry in the run.
    let Some(m) = groups.get(*g).filter(|m| m.first_seq <= s) else {
        return Ok(Probe::Absent);
    };
    // Dense implies clean (one put per sequence, no continuation).
    if m.dense() && m.max_ts <= at && slots.iter().all(|c| *c < usize::from(m.slots)) {
        let p = u32::try_from(s - m.first_seq).expect("a group's entries fit u32");
        Ok(Probe::Gather(*g, p))
    } else {
        Ok(Probe::PerKey)
    }
}

/// The newest put of each of `seqs` (row-tree sequences, strictly ascending) visible at `at`,
/// projected to `slots` (each of type `types[i]`), answered by one typed gather per touched
/// group where the newest version lies in a clean, dense group with `max_ts ≤ at` holding every
/// requested slot, and by [`multi_point_read_projected`] for every other key (a memtable entry,
/// a run without groups, an unclean or non-dense group, `max_ts > at`, a slot past the group's).
/// Sources are probed newest first (memtables, level 0's runs, then each deeper level's covering
/// run); a key whose sequence no group's range holds is absent from that source. Each gathered
/// value is checked as the per-key path checks it (`ValueChunk::gather`), each touched group's
/// slot chunk is read once (counted in `CacheStats::chunks_read`), and the gathered values are
/// counted in `CacheStats::column_values_decoded`. Debug builds check a gathered group's density
/// once (G15, as the per-key path does).
///
/// # Errors
///
/// A chunk's `StorageCorrupted` or `Io`.
///
/// # Panics
///
/// If `seqs` is not strictly ascending, or `types` and `slots` differ in length.
pub fn multi_point_read_columns(
    mems: &[Mem<'_>],
    levels: &Levels,
    seqs: &[u64],
    at: Timestamp,
    slots: &[usize],
    types: &[rizzdb_core::DataType],
) -> Result<ColumnFetch> {
    multi_point_read_columns_with_json(mems, levels, seqs, at, slots, types, &[])
}

/// Like [`multi_point_read_columns`], also gathering typed JSON path projections (`json_projs`,
/// each `(json_slot, proj)`) directly from shredded JSON subcolumns on clean, dense column groups
/// (`ValueChunk::gather_json_subcolumn`) without reconstructing full JSON documents.
///
/// Output `columns` holds `slots` followed by `json_projs` (each typed as `proj.target_type`).
/// Keys answered through memtables, entries-format runs, or per-key fallbacks are returned in
/// `read` with all regular and JSON source slots projected so the caller can resolve blobs and
/// evaluate `JsonPathProj::eval`.
///
/// # Errors
///
/// A chunk's `StorageCorrupted` or `Io`.
///
/// # Panics
///
/// If `seqs` is not strictly ascending, or `types` and `slots` differ in length.
pub fn multi_point_read_columns_with_json(
    mems: &[Mem<'_>],
    levels: &Levels,
    seqs: &[u64],
    at: Timestamp,
    slots: &[usize],
    types: &[rizzdb_core::DataType],
    json_projs: &[(usize, &rizzdb_core::JsonPathProj)],
) -> Result<ColumnFetch> {
    use crate::group::ChunkId;
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "multi_point_read_columns sequences strictly ascending"
    );
    assert_eq!(slots.len(), types.len(), "a type per slot");
    let mut unique_slots: Vec<usize> = Vec::with_capacity(slots.len() + json_projs.len());
    let mut slot_chunk_idx: Vec<usize> = Vec::with_capacity(slots.len());
    for &c in slots {
        let idx = unique_slots
            .iter()
            .position(|&u| u == c)
            .unwrap_or_else(|| {
                unique_slots.push(c);
                unique_slots.len() - 1
            });
        slot_chunk_idx.push(idx);
    }
    let mut proj_chunk_idx: Vec<usize> = Vec::with_capacity(json_projs.len());
    for &(c, _) in json_projs {
        let idx = unique_slots
            .iter()
            .position(|&u| u == c)
            .unwrap_or_else(|| {
                unique_slots.push(c);
                unique_slots.len() - 1
            });
        proj_chunk_idx.push(idx);
    }
    let all_types: Vec<rizzdb_core::DataType> = types
        .iter()
        .copied()
        .chain(json_projs.iter().map(|(_, jp)| jp.target_type))
        .collect();
    if !levels.runs().any(|(_, r)| r.is_grouped()) {
        let keys: Vec<[u8; 8]> = seqs.iter().map(|s| row_key(*s)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        if !json_projs.is_empty() {
            // Entries runs (or memtables only) do not store shredded JSON subcolumns: fetch the
            // projected rows so the caller resolves blobs and evaluates `JsonPathProj::eval`.
            let mut found = Vec::with_capacity(seqs.len());
            multi_point_read_projected(mems, levels, &refs, at, Some(&unique_slots), &mut found)?;
            let read: Vec<_> = found
                .into_iter()
                .enumerate()
                .filter_map(|(k, f)| f.map(|(t, v)| (k, t, v)))
                .collect();
            let columns = all_types
                .iter()
                .map(|t| rizzdb_core::Column::empty(*t))
                .collect();
            return Ok(ColumnFetch {
                gathered: vec![false; seqs.len()],
                read,
                columns,
            });
        }
        // Entries runs (or memtables only): append projected columns directly from lazy row
        // bytes without materializing an intermediate `Row` per hit.
        let mut resolved = vec![false; seqs.len()];
        let mut is_gathered = vec![false; seqs.len()];
        let mut read = Vec::new();
        for m in mems {
            debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
            if m.is_empty() {
                continue;
            }
            for (k, key) in refs.iter().enumerate() {
                if !resolved[k]
                    && let Some((t, v)) = m.newest_at(key, at)
                {
                    resolved[k] = true;
                    read.push((k, t, v));
                }
            }
        }
        let mut columns: Vec<rizzdb_core::Column> = types
            .iter()
            .map(|t| rizzdb_core::Column::with_capacity(*t, seqs.len()))
            .collect();
        let mut gathered_keys = Vec::with_capacity(seqs.len());
        if !resolved.iter().all(|&r| r) {
            let mut wanted: Vec<(usize, usize)> =
                slots.iter().enumerate().map(|(c, &s)| (s, c)).collect();
            wanted.sort_unstable();
            let hashes: Vec<u64> = refs.iter().map(|k| key_hash(k)).collect();
            levels.get_sorted_entries_columns(
                &refs,
                &hashes,
                at,
                slots,
                &wanted,
                &mut resolved,
                &mut is_gathered,
                &mut gathered_keys,
                &mut columns,
                &mut read,
            )?;
        }
        if !gathered_keys.windows(2).all(|w| w[0] < w[1]) && !columns.is_empty() {
            let mut order: Vec<usize> = (0..gathered_keys.len()).collect();
            order.sort_unstable_by_key(|&pos| gathered_keys[pos]);
            let mut ordered: Vec<rizzdb_core::Column> = types
                .iter()
                .map(|t| rizzdb_core::Column::with_capacity(*t, order.len()))
                .collect();
            let mut i = 0;
            while i < order.len() {
                let start = order[i];
                let mut j = i + 1;
                while j < order.len() && order[j] == start + (j - i) {
                    j += 1;
                }
                let end = start + (j - i);
                for (dst, src) in ordered.iter_mut().zip(&columns) {
                    dst.append(src, start..end);
                }
                i = j;
            }
            columns = ordered;
        }
        read.sort_unstable_by_key(|(k, ..)| *k);
        return Ok(ColumnFetch {
            gathered: is_gathered,
            read,
            columns,
        });
    }
    let mems: Vec<&Mem<'_>> = mems.iter().filter(|m| !m.is_empty()).collect();
    let l0 = levels.level(0);
    let mut l0_groups = vec![0usize; l0.len()];
    let mut l0_dirs: Vec<Option<Arc<crate::run::GroupDir>>> = vec![None; l0.len()];
    // Per deeper level: the covering run's index, its group cursor, and its hoisted directory.
    let mut deep = [(0usize, 0usize); LEVELS];
    let mut deep_dirs: [Option<Arc<crate::run::GroupDir>>; LEVELS] = std::array::from_fn(|_| None);
    let mut is_gathered = vec![false; seqs.len()];
    // The entries found per key (memtables, then the per-key path), by key index.
    let mut found_at: Vec<(usize, Timestamp, Option<RunValue>)> = Vec::new();
    // The touched groups (run, group, the keys' positions), in first-touch order.
    let mut batches: Vec<(&Arc<RunHandle>, usize, Vec<u32>)> = Vec::new();
    // Per source (level 0's runs, then each deeper level), the batch of its current group:
    // group cursors only advance, so a group's batch is the last one its source opened.
    let mut l0_batch: Vec<Option<(usize, usize)>> = vec![None; l0.len()];
    let mut deep_batch: [Option<(usize, usize, usize)>; LEVELS] = [None; LEVELS];
    // Each gathered key's batch.
    let mut gathered: Vec<usize> = Vec::new();
    let mut per_key: Vec<usize> = Vec::new();
    for (k, &s) in seqs.iter().enumerate() {
        let key = row_key(s);
        if let Some(found) = mems.iter().find_map(|m| m.newest_at(&key, at)) {
            found_at.push((k, found.0, found.1));
            continue;
        }
        // The deciding run, its probe, and its source (`None`: level 0's run `r`; else the
        // deeper level and its run's index).
        let mut decided: Option<(&Arc<RunHandle>, Probe, usize, Option<usize>)> = None;
        for (r, run) in l0.iter().enumerate() {
            match probe(
                run,
                &mut l0_dirs[r],
                &mut l0_groups[r],
                s,
                at,
                &unique_slots,
            )? {
                Probe::Absent => {}
                other => {
                    decided = Some((run, other, r, None));
                    break;
                }
            }
        }
        if decided.is_none() {
            for (l, cursor) in deep.iter_mut().enumerate().skip(1) {
                let runs = levels.level(l);
                let (ri, gi) = cursor;
                let before = *ri;
                while *ri < runs.len() && cmp_row_key(&runs[*ri].props().max_key, s).is_lt() {
                    *ri += 1;
                }
                if *ri != before {
                    *gi = 0;
                    deep_dirs[l] = None;
                }
                let Some(run) = runs.get(*ri) else {
                    continue;
                };
                if cmp_row_key(&run.props().min_key, s).is_gt() {
                    continue;
                }
                match probe(run, &mut deep_dirs[l], gi, s, at, &unique_slots)? {
                    Probe::Absent => {}
                    other => {
                        decided = Some((run, other, l, Some(*ri)));
                        break;
                    }
                }
            }
        }
        match decided {
            None => {}
            Some((_, Probe::PerKey, ..)) => {
                per_key.push(k);
            }
            Some((run, Probe::Gather(g, p), src, ri)) => {
                let open = match ri {
                    None => l0_batch[src].filter(|(bg, _)| *bg == g).map(|(_, b)| b),
                    Some(ri) => deep_batch[src]
                        .filter(|(br, bg, _)| (*br, *bg) == (ri, g))
                        .map(|(.., b)| b),
                };
                let b = open.unwrap_or_else(|| {
                    batches.push((run, g, Vec::new()));
                    let b = batches.len() - 1;
                    match ri {
                        None => l0_batch[src] = Some((g, b)),
                        Some(ri) => deep_batch[src] = Some((ri, g, b)),
                    }
                    b
                });
                batches[b].2.push(p);
                gathered.push(b);
                is_gathered[k] = true;
            }
            Some((_, Probe::Absent, ..)) => unreachable!("absent sources are passed over"),
        }
    }
    // The per-key keys, in one batched point read.
    if !per_key.is_empty() {
        let keys: Vec<[u8; 8]> = per_key.iter().map(|k| row_key(seqs[*k])).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let all: Vec<Mem<'_>> = Vec::new();
        let mut found = Vec::new();
        // The memtables held none of these keys at `at` (probed above).
        multi_point_read_projected(&all, levels, &refs, at, Some(&unique_slots), &mut found)?;
        for (k, f) in per_key.into_iter().zip(found) {
            if let Some((t, v)) = f {
                found_at.push((k, t, v));
            }
        }
        found_at.sort_unstable_by_key(|(k, ..)| *k);
    }
    // One gather per touched group and slot. Batches are numbered in first-touch order, so
    // when no group's keys are interleaved with another's (`gathered` non-decreasing: the
    // usual case) each batch is gathered straight into the output, in key order; otherwise
    // each into its own columns, then appended stretch by stretch.
    let in_order = gathered.windows(2).all(|w| w[0] <= w[1]);
    let new_columns = |n: usize| -> Vec<rizzdb_core::Column> {
        all_types
            .iter()
            .map(|t| rizzdb_core::Column::with_capacity(*t, n))
            .collect()
    };
    let mut columns = new_columns(gathered.len());
    let mut parts: Vec<Vec<rizzdb_core::Column>> = Vec::new();
    let ids: Vec<ChunkId> = unique_slots
        .iter()
        .map(|&c| ChunkId::Slot(u16::try_from(c).expect("slots fit")))
        .collect();
    #[allow(clippy::too_many_arguments)]
    fn gather_group<'a>(
        run: &Arc<RunHandle>,
        g: usize,
        positions: &[u32],
        slots: &[usize],
        slot_chunk_idx: &[usize],
        json_projs: &[(usize, &rizzdb_core::JsonPathProj)],
        proj_chunk_idx: &[usize],
        outs: &mut [rizzdb_core::Column],
        get_vc: impl Fn(usize) -> &'a crate::encoding::ValueChunk,
    ) -> Result<()> {
        for (i, (&c, &ci)) in slots.iter().zip(slot_chunk_idx).enumerate() {
            get_vc(ci).gather(positions, &mut outs[i]).map_err(|r| {
                run.decode_err_block(g, r.map_corrupt(|m| format!("{m} (chunk Slot({c}))")))
            })?;
        }
        for (j, (&(c, jp), &ci)) in json_projs.iter().zip(proj_chunk_idx).enumerate() {
            get_vc(ci)
                .gather_json_subcolumn(
                    &jp.path,
                    jp.target_type,
                    positions,
                    &mut outs[slots.len() + j],
                )
                .map_err(|r| {
                    run.decode_err_block(g, r.map_corrupt(|m| format!("{m} (chunk Slot({c}))")))
                })?;
        }
        Ok(())
    }
    let total_out_cols = slots.len() + json_projs.len();
    let use_parallel = batches.len() >= 2
        && !ids.is_empty()
        && batches
            .iter()
            .any(|(run, ..)| run.supports_parallel_reads());
    if use_parallel {
        type RunChunks<'a> = (&'a Arc<RunHandle>, Vec<(usize, ChunkId)>);
        for window in batches.chunks(crate::run::PARALLEL_PREFETCH_GROUPS) {
            let mut per_run: Vec<RunChunks<'_>> = Vec::new();
            for (run, g, _) in window {
                if !run.supports_parallel_reads() {
                    run.will_need(*g, &ids);
                    continue;
                }
                let entry = match per_run.iter_mut().find(|(r, _)| r.id() == run.id()) {
                    Some((_, items)) => items,
                    None => {
                        per_run.push((run, Vec::with_capacity(ids.len())));
                        &mut per_run.last_mut().expect("pushed above").1
                    }
                };
                for &c in &ids {
                    entry.push((*g, c));
                }
            }
            let prefetched = RunHandle::prefetch_runs_group_chunks(&per_run)?;
            for (run, g, positions) in window {
                #[cfg(debug_assertions)]
                run.read_chunk_unaccounted(*g, ChunkId::Sequences)?;
                let mut part = if in_order {
                    Vec::new()
                } else {
                    new_columns(positions.len())
                };
                let outs = if in_order { &mut columns } else { &mut part };
                if let Some((_, map)) = prefetched.iter().find(|(id, _)| *id == run.id()) {
                    gather_group(
                        run,
                        *g,
                        positions,
                        slots,
                        &slot_chunk_idx,
                        json_projs,
                        &proj_chunk_idx,
                        outs,
                        |ci| map[&(*g, ids[ci])].slot(),
                    )?;
                } else {
                    let chunks = run.chunks(*g, &ids)?;
                    gather_group(
                        run,
                        *g,
                        positions,
                        slots,
                        &slot_chunk_idx,
                        json_projs,
                        &proj_chunk_idx,
                        outs,
                        |ci| chunks[ci].slot(),
                    )?;
                }
                run.count_column_values((positions.len() * total_out_cols) as u64);
                if !in_order {
                    parts.push(part);
                }
            }
        }
    } else {
        // The touched groups' chunks hinted a few groups ahead of the gather (reads in flight
        // together on a latency-bound disk: `RunHandle::will_need`). Skip hints on handles
        // whose `read_many` already parallelizes the chunks directly.
        let hint = |b: Option<&(&Arc<RunHandle>, usize, Vec<u32>)>| {
            if let Some((run, g, _)) = b
                && !run.supports_parallel_reads()
            {
                run.will_need(*g, &ids);
            }
        };
        for b in batches.iter().take(crate::run::FETCH_HINT_AHEAD) {
            hint(Some(b));
        }
        for (i, (run, g, positions)) in batches.iter().enumerate() {
            hint(batches.get(i + crate::run::FETCH_HINT_AHEAD));
            #[cfg(debug_assertions)]
            run.read_chunk_unaccounted(*g, ChunkId::Sequences)?;
            let mut part = if in_order {
                Vec::new()
            } else {
                new_columns(positions.len())
            };
            let outs = if in_order { &mut columns } else { &mut part };
            let chunks = run.chunks(*g, &ids)?;
            gather_group(
                run,
                *g,
                positions,
                slots,
                &slot_chunk_idx,
                json_projs,
                &proj_chunk_idx,
                outs,
                |ci| chunks[ci].slot(),
            )?;
            run.count_column_values((positions.len() * total_out_cols) as u64);
            if !in_order {
                parts.push(part);
            }
        }
    }
    if !in_order {
        // The gathered values in key order: a stretch of keys from one batch is one append.
        let mut next = vec![0usize; batches.len()];
        let mut i = 0;
        while i < gathered.len() {
            let b = gathered[i];
            let mut j = i + 1;
            while j < gathered.len() && gathered[j] == b {
                j += 1;
            }
            let from = next[b];
            let to = from + (j - i);
            for (out, part) in columns.iter_mut().zip(&parts[b]) {
                out.append(part, from..to);
            }
            next[b] = to;
            i = j;
        }
    }
    Ok(ColumnFetch {
        gathered: is_gathered,
        read: found_at,
        columns,
    })
}

/// Every entry of `key` over `mems` (newest first) and `levels`, newest first
/// (`retained_values`).
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
pub fn versions(
    mems: &[Mem<'_>],
    levels: &Levels,
    key: &[u8],
) -> Result<Vec<(Timestamp, Option<RunValue>)>> {
    let mut out: Vec<_> = mems.iter().flat_map(|m| m.versions(key)).collect();
    out.extend(levels.versions(key, key_hash(key))?);
    debug_assert!(
        out.windows(2).all(|w| w[0].0 > w[1].0),
        "versions newest first across sources"
    );
    Ok(out)
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    /// `cmp_row_key` orders as the byte comparison with the row key, for 8-byte keys and others.
    #[test]
    fn cmp_row_key_is_the_byte_order() {
        let keys: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![0, 0, 0, 0, 0, 0, 0, 5],
            vec![0, 0, 0, 0, 0, 0, 0, 5, 0],
            vec![0, 0, 0, 0, 0, 0, 1, 0],
            vec![1],
            u64::MAX.to_be_bytes().to_vec(),
            vec![0xFF; 9],
        ];
        for k in &keys {
            for s in [0, 4, 5, 6, 255, 256, 1 << 56, u64::MAX] {
                assert_eq!(cmp_row_key(k, s), k[..].cmp(&row_key(s)[..]), "{k:?} {s}");
            }
        }
    }

    #[test]
    fn after_of_handles_non_8_byte_keys_without_panicking() {
        assert_eq!(after_of(Bound::Included(&[])), None);
        assert_eq!(after_of(Bound::Excluded(&[])), None);
        assert_eq!(after_of(Bound::Included(&[1u8])), Some((1u64 << 56) - 1));
        assert_eq!(
            after_of(Bound::Included(&[0, 0, 0, 0, 0, 0, 0, 5, 0])),
            Some(5)
        );
        assert_eq!(
            after_of(Bound::Excluded(&[0, 0, 0, 0, 0, 0, 0, 5, 9])),
            Some(5)
        );
    }
}
