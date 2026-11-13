//! What a reader loads: an immutable view of one generation of the delta log (Phase 11 spec,
//! "Delta log", reads).

use std::collections::VecDeque;
use std::sync::Arc;

use nexdb_core::{
    Batch, Column, ColumnVec, DataType, Json, PartitionId, RowId, Timestamp, Value, ValueRange,
};

use crate::log::{Arena, Chunk, RowSet, float_of};
use crate::merge::{Overlay, ScanStats, Stored, merge_segment};
use crate::runs::{MergedRun, RunEntry, RunMergePolicy, SortedRun, merge_sorted, next_merge};
use crate::segment::Segment;

/// An immutable view of one generation of the delta log: the entries below `len` of the
/// writer's chunks, the runs indexing `[0, sealed)` and the overflow arenas up to their
/// lengths. Cheap to clone (`Arc`s); never changes, whatever the writer appends later.
#[derive(Clone)]
pub struct DeltaRoot {
    /// The generation (a compaction or rewrite starts the next one).
    pub generation: u64,
    /// The segment; `t0 = segment.t0()`.
    pub segment: Arc<Segment>,
    pub(crate) chunk_entries: usize,
    pub(crate) chunks: Arc<[Arc<Chunk>]>,
    /// Entries published.
    pub(crate) len: usize,
    /// Index over the entries `[0, sealed)`, in log order.
    pub(crate) runs: Arc<[Arc<SortedRun>]>,
    pub(crate) sealed: usize,
    /// Overflow dictionary (strings not in the segment dictionary).
    pub(crate) text: Arena<Arc<str>>,
    pub(crate) text_len: usize,
    pub(crate) json: Arena<Json>,
    pub(crate) json_len: usize,
    /// Per full chunk, the cumulative number of entries that shadow an older entry of their
    /// row (bit `shadows` in `Chunk`); see [`DeltaRoot::reclaimable_at`].
    pub(crate) shadow_prefix: Arc<[u64]>,
    /// Rows that may have an entry below `len` (a superset; exact for absent rows): the
    /// writer's [`RowSet`] shared, see its publication rule.
    pub(crate) rows: RowSet,
    /// Bytes of the overflow strings and JSON texts below the arenas' lengths.
    pub(crate) value_bytes: usize,
}

impl std::fmt::Debug for DeltaRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaRoot")
            .field("generation", &self.generation)
            .field("t0", &self.segment.t0())
            .field("len", &self.len)
            .field("sealed", &self.sealed)
            .field("runs", &self.runs.len())
            .finish_non_exhaustive()
    }
}

impl DeltaRoot {
    fn chunk(&self, i: usize) -> (&Chunk, usize) {
        debug_assert!(i < self.len, "entry {i} published");
        (&self.chunks[i / self.chunk_entries], i % self.chunk_entries)
    }

    /// `(row sequence, ts)` of entry `i`.
    pub(crate) fn entry(&self, i: usize) -> (u64, u64) {
        let (chunk, j) = self.chunk(i);
        (chunk.row(j), chunk.ts(j))
    }

    /// Whether entry `i` is a row image (not a tombstone).
    pub(crate) fn put(&self, i: usize) -> bool {
        let (chunk, j) = self.chunk(i);
        chunk.put(j)
    }

    /// The raw value of column `c` of entry `i` (`None`: NULL).
    pub(crate) fn raw(&self, c: usize, i: usize) -> Option<u64> {
        let (chunk, j) = self.chunk(i);
        chunk.value(c, j)
    }

    fn dict_len(&self, c: usize) -> u64 {
        self.segment.dictionary(c).map_or(0, |d| d.len() as u64)
    }

    /// The string of `Text` code `code` in column `c`.
    pub(crate) fn text(&self, c: usize, code: u64) -> Arc<str> {
        match self.segment.dictionary(c) {
            Some(d) if code < d.len() as u64 => d[code as usize].clone(),
            _ => {
                let i = (code - self.dict_len(c)) as usize;
                debug_assert!(i < self.text_len, "overflow code {code} published");
                self.text.get(i)
            }
        }
    }

    /// The JSON value of arena index `raw`.
    pub(crate) fn json_value(&self, raw: u64) -> Json {
        debug_assert!((raw as usize) < self.json_len, "JSON {raw} published");
        self.json.get(raw as usize)
    }

    /// Column `c` of entry `i` as a value.
    fn value(&self, c: usize, i: usize) -> Value {
        let Some(raw) = self.raw(c, i) else {
            return Value::Null;
        };
        match self.segment.types()[c] {
            // Two's complement of the appended value.
            #[allow(clippy::cast_possible_wrap)]
            DataType::Int64 => Value::Int64(raw as i64),
            DataType::Float64 => Value::Float64(float_of(raw)),
            DataType::Bool => Value::Bool(raw != 0),
            DataType::Text => Value::Text(self.text(c, raw)),
            DataType::Json => Value::Json(self.json_value(raw)),
        }
    }

    /// The tail `[sealed, len)` filtered by `keep` and sorted by `(row, ts, index)`.
    fn sorted_tail(&self, keep: impl Fn(&RunEntry) -> bool) -> Vec<RunEntry> {
        let mut tail: Vec<RunEntry> = (self.sealed..self.len)
            .map(|i| {
                let (row, ts) = self.entry(i);
                // Entry indexes fit in u32 (asserted by the writer).
                #[allow(clippy::cast_possible_truncation)]
                (row, ts, i as u32)
            })
            .filter(keep)
            .collect();
        tail.sort_unstable();
        tail
    }

    /// Each row's newest entry in `(t0, ts]`, ascending row: `(row sequence, entry index)`.
    fn newest(&self, ts: Timestamp) -> Vec<(u64, u32)> {
        let (t0, at) = (self.segment.t0().get(), ts.get());
        let visible = |e: &RunEntry| t0 < e.1 && e.1 <= at;
        let tail = self.sorted_tail(visible);
        let mut sources: Vec<&[RunEntry]> = self.runs.iter().map(|r| r.entries()).collect();
        sources.push(&tail);
        let mut out: Vec<(u64, u32)> = Vec::new();
        // Within a row, entries come in (ts, index) order: the last one is the newest.
        merge_sorted(&sources, visible, |(row, _, i)| match out.last_mut() {
            Some(last) if last.0 == row => last.1 = i,
            _ => out.push((row, i)),
        });
        out
    }

    /// ADR 0007 merge: segment rows without a visible delta version in `(t0, ts]`, plus each
    /// row's newest such version unless a tombstone, plus the overlay; zone maps prune segment
    /// blocks only. Same output as `oracle::DeltaStore::merge_scan`.
    pub fn merge_scan(
        &self,
        ts: Timestamp,
        columns: &[usize],
        filter: Option<(usize, &ValueRange)>,
        overlay: &Overlay,
    ) -> (Batch, ScanStats) {
        let changed = self
            .newest(ts)
            .into_iter()
            .map(|(row, i)| {
                let id = RowId::new(PartitionId::ZERO, row);
                (id, self.put(i as usize).then_some(i))
            })
            .collect();
        merge_segment(&self.segment, self, changed, columns, filter, overlay)
    }

    /// Values of `ids` (each visible at `ts`) at `ts`, from the delta or the segment; `None`
    /// if one is in neither (as the oracle; the caller then reads the row store). Ascending
    /// ids are the cheap case (the segment search gallops forward); ids out of order are
    /// answered the same, restarting the segment search. An id without an entry in the
    /// generation costs one row-set test (O(1)), whatever the number of runs; an id with one,
    /// one binary search per run plus, on the first such id, one pass over the tail.
    pub fn fetch(&self, ts: Timestamp, ids: &[RowId], columns: &[usize]) -> Option<Batch> {
        let (t0, at) = (self.segment.t0().get(), ts.get());
        let mut tail: Option<SortedRun> = None;
        let segment = &self.segment;
        let mut out: Vec<Column> = columns
            .iter()
            .map(|c| segment.empty_column(*c, ids.len()))
            .collect();
        let mut from = 0;
        let mut prev: Option<RowId> = None;
        for id in ids {
            // Ids out of order restart the segment search (the documented order is a cost
            // contract only; the answer never depends on it).
            if prev.is_some_and(|p| *id < p) {
                from = 0;
            }
            prev = Some(*id);
            // The newest source holding the row decides (log order = ts order).
            let newest = (id.partition_id == PartitionId::ZERO && self.rows.contains(id.sequence))
                .then(|| {
                    let tail = tail.get_or_insert_with(|| {
                        SortedRun::new(self.sorted_tail(|e| e.1 <= at).into(), 0)
                    });
                    std::iter::once(&*tail)
                        .chain(self.runs.iter().rev().map(|r| &**r))
                        .find_map(|r| r.newest(id.sequence, at))
                })
                .flatten()
                .filter(|(_, ts, _)| *ts > t0);
            match newest {
                Some((_, _, i)) if self.put(i as usize) => {
                    for (col, c) in out.iter_mut().zip(columns) {
                        Stored::push(self, i, *c, col);
                    }
                }
                Some(_) => return None,
                None => {
                    from = segment.insertion_point(*id, from);
                    if from == segment.len() || segment.row_id(from) != *id {
                        return None;
                    }
                    for (col, c) in out.iter_mut().zip(columns) {
                        segment.copy_slot(*c, from, col);
                    }
                }
            }
        }
        Some(Batch {
            row_ids: ids.to_vec(),
            columns: out,
        })
    }

    /// Entries with `ts ≤ t` (binary search: the log is in ts order).
    pub fn entries_at_or_below(&self, t: Timestamp) -> usize {
        let (mut lo, mut hi) = (0, self.len);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.entry(mid).1 <= t.get() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Entries a rewrite at `h` would drop: entries whose shadowing successor has `ts ≤ h`,
    /// i.e. the `shadows` entries with `ts ≤ h` (each drops exactly its predecessor).
    /// O(log len + `CHUNK_ENTRIES` / 64): binary search, chunk prefix, popcount.
    pub fn reclaimable_at(&self, h: Timestamp) -> usize {
        let e = self.entries_at_or_below(h);
        let (full, rest) = (e / self.chunk_entries, e % self.chunk_entries);
        let mut n = self.shadow_prefix[full];
        if rest > 0 {
            n += self.chunks[full].shadows_below(rest);
        }
        usize::try_from(n).expect("entry counts fit in usize")
    }

    /// The next merge of the tiered policy, if any: the first `fan_in` adjacent runs of one
    /// tier, merged (outside every lock, O(entries merged)).
    ///
    /// # Panics
    ///
    /// Panics if `policy.fan_in < 2`.
    pub fn merge_runs(&self, policy: RunMergePolicy) -> Option<MergedRun> {
        next_merge(&self.runs, self.generation, policy)
    }

    /// The newest entry of row `seq` (partition `ZERO`) with `t0 < ts ≤ at` (Phase 13b, the
    /// tri-state an LSM source needs): `None` = no entry, `Some((t, None))` = a tombstone (the
    /// search stops in older sources), `Some((t, Some(e)))` = entry `e` (see
    /// [`DeltaRoot::values`]). An absent row costs one row-set test; else one pass over the
    /// tail (at most `tail_bound` entries) and one binary search per run, newest first.
    pub fn newest_at(&self, seq: u64, at: Timestamp) -> Option<(Timestamp, Option<u32>)> {
        if !self.rows.contains(seq) {
            return None;
        }
        let (t0, at) = (self.segment.t0().get(), at.get());
        let in_tail = (self.sealed..self.len)
            .filter_map(|i| {
                let (row, ts) = self.entry(i);
                (row == seq && t0 < ts && ts <= at).then_some((ts, i))
            })
            .max();
        // Log order = ts order: the tail is newer than every run, later runs newer than
        // earlier ones.
        let newest = in_tail.or_else(|| {
            self.runs.iter().rev().find_map(|r| {
                r.newest(seq, at)
                    .filter(|(_, ts, _)| *ts > t0)
                    .map(|(_, ts, i)| (ts, i as usize))
            })
        })?;
        let (ts, i) = newest;
        // Entry indexes fit in u32 (asserted by the writer).
        #[allow(clippy::cast_possible_truncation)]
        let entry = self.put(i).then_some(i as u32);
        Some((Timestamp::new(ts), entry))
    }

    /// Every column of entry `entry` (a put of this root, from [`DeltaRoot::newest_at`],
    /// [`DeltaRoot::versions_of`] or a [`DeltaCursor`]) as values; a `Row` is built from them.
    pub fn values(&self, entry: u32) -> Vec<Value> {
        self.values_unchecked(entry)
    }

    /// Column `c` of entry `entry` (a put of this root) as a value: what a columnar scan reads,
    /// one column at a time (Phase 15).
    pub fn value_of(&self, c: usize, entry: u32) -> Value {
        debug_assert!(self.put(entry as usize), "a value of a put");
        self.value(c, entry as usize)
    }

    fn values_unchecked(&self, entry: u32) -> Vec<Value> {
        let i = entry as usize;
        debug_assert!(self.put(i), "values of a put");
        (0..self.segment.types().len())
            .map(|c| self.value(c, i))
            .collect()
    }

    /// Every entry of row `seq` with `ts > t0`, newest first: `(ts, None)` for a tombstone,
    /// `(ts, Some(entry))` for a put (`retained_values`).
    pub fn versions_of(&self, seq: u64) -> Vec<(Timestamp, Option<u32>)> {
        if !self.rows.contains(seq) {
            return Vec::new();
        }
        let t0 = self.segment.t0().get();
        let mut out: Vec<(u64, u32)> = self
            .runs
            .iter()
            .flat_map(|r| {
                let e = r.entries();
                let from = e.partition_point(|x| x.0 < seq);
                e[from..]
                    .iter()
                    .take_while(|x| x.0 == seq)
                    .map(|x| (x.1, x.2))
            })
            .collect();
        out.extend((self.sealed..self.len).filter_map(|i| {
            let (row, ts) = self.entry(i);
            // Entry indexes fit in u32 (asserted by the writer).
            #[allow(clippy::cast_possible_truncation)]
            (row == seq).then_some((ts, i as u32))
        }));
        out.retain(|(ts, _)| *ts > t0);
        out.sort_unstable_by(|a, b| b.cmp(a));
        out.into_iter()
            .map(|(ts, i)| (Timestamp::new(ts), self.put(i as usize).then_some(i)))
            .collect()
    }

    /// The entries with `ts > t0` of the rows after `after` (all rows for `None`), in `(row
    /// ascending, ts descending)` order: a k-way merge of the runs and a sorted copy of the tail
    /// (flushes and LSM scans).
    pub fn cursor(&self, after: Option<u64>) -> DeltaCursor {
        DeltaCursor::new(self.clone(), after)
    }

    /// The rows visible at `ts` (segment rows without a newer delta version in `(t0, ts]`, plus
    /// each changed row's newest such version unless a tombstone), in ascending `RowId` order,
    /// read in chunks (Phase 14: the source of a checkpoint's segment file). A [`DeltaCursor`]
    /// (k-way merge of the runs and one sorted copy of the tail, at most `tail_bound` entries)
    /// beside a segment position: no per-chunk work in the delta's size and no vector of every
    /// changed row. Concatenated chunks equal [`DeltaRoot::merge_scan`] of every column at `ts`
    /// without filter or overlay. `ts` must be covered (at or above the root's lower bound,
    /// which is at or above the segment's `t0`).
    pub fn merge_cursor(&self, ts: Timestamp) -> MergeCursor {
        debug_assert!(
            ts >= self.segment.t0(),
            "a merge cursor below its segment's t0"
        );
        MergeCursor {
            root: self.clone(),
            delta: self.cursor(None),
            at: ts.get(),
            change: None,
            decided: None,
            delta_done: false,
            pos: 0,
        }
    }

    /// Heap bytes of this root's structures (Phase 13b: counted against the write buffer): the
    /// chunks, the overflow arenas and their values, the runs, the tail, the row set and the
    /// shadow prefix. An estimate from slot sizes and lengths, O(1) in the entries; the writer's
    /// interning map is counted as one 32-byte slot per overflow string.
    pub fn heap_bytes(&self) -> usize {
        let ce = self.chunk_entries;
        let words = ce.div_ceil(64);
        let columns = self.segment.types().len();
        let chunk = 16 * ce + 16 * words + columns * (8 * ce + 8 * words);
        let arena_slot = std::mem::size_of::<crate::sync::SetOnce<Arc<str>>>()
            .max(std::mem::size_of::<crate::sync::SetOnce<Json>>());
        let arenas = (self.text.chunks() + self.json.chunks()) * ce * arena_slot
            + self.value_bytes
            + 32 * self.text_len;
        let entry = std::mem::size_of::<RunEntry>();
        self.chunks.len() * chunk
            + arenas
            + self.len * entry
            + self.rows.heap_bytes()
            + 8 * self.shadow_prefix.len()
    }

    /// Number of entries (= versions held).
    pub fn version_count(&self) -> usize {
        self.len
    }

    /// Tiers of the runs, in log order (statistics and tests).
    pub fn run_tiers(&self) -> Vec<u32> {
        self.runs.iter().map(|r| r.tier()).collect()
    }

    /// Entries not yet sealed into a run.
    pub fn tail_len(&self) -> usize {
        self.len - self.sealed
    }
}

/// A cursor over a root's entries in `(row ascending, ts descending)` order (see
/// [`DeltaRoot::cursor`]), yielding `(row sequence, ts, entry)` with `entry` `None` for a
/// tombstone. Owns its root (a clone) and a sorted copy of the tail.
pub struct DeltaCursor {
    root: DeltaRoot,
    tail: Box<[RunEntry]>,
    /// Per source (the runs, then the tail), the position of its next entry.
    pos: Vec<usize>,
    /// The current row's entries, newest first.
    pending: VecDeque<(u64, u64, u32)>,
    /// Entries passed over so far (yielded or skipped at or below `t0`): the work done.
    visited: usize,
}

impl DeltaCursor {
    fn new(root: DeltaRoot, after: Option<u64>) -> Self {
        let tail: Box<[RunEntry]> = root.sorted_tail(|_| true).into();
        let start = |e: &[RunEntry]| after.map_or(0, |a| e.partition_point(|x| x.0 <= a));
        let mut pos: Vec<usize> = root.runs.iter().map(|r| start(r.entries())).collect();
        pos.push(start(&tail));
        Self {
            root,
            tail,
            pos,
            pending: VecDeque::new(),
            visited: 0,
        }
    }

    fn source(&self, s: usize) -> &[RunEntry] {
        match self.root.runs.get(s) {
            Some(r) => r.entries(),
            None => &self.tail,
        }
    }

    /// Gathers the next row's entries above `t0` into `pending` (none if every entry of the
    /// row is at or below `t0`); false at the end. Visits that row's entries only.
    fn gather(&mut self) -> bool {
        let t0 = self.root.segment.t0().get();
        let row = (0..self.pos.len())
            .filter_map(|s| self.source(s).get(self.pos[s]).map(|e| e.0))
            .min();
        let Some(row) = row else {
            return false;
        };
        let mut entries = Vec::new();
        for s in 0..self.pos.len() {
            let src = self.source(s);
            let from = self.pos[s];
            let n = src[from..].iter().take_while(|e| e.0 == row).count();
            entries.extend(src[from..from + n].iter().filter(|e| e.1 > t0).copied());
            self.pos[s] = from + n;
            self.visited += n;
        }
        entries.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
        self.pending.extend(entries);
        true
    }

    /// One bounded step: the next entry (`Some(Some(_))`), a row whose entries are all at or
    /// below `t0` passed over (`Some(None)`), or the end (`None`).
    fn step(&mut self) -> Option<Option<<Self as Iterator>::Item>> {
        if self.pending.is_empty() && !self.gather() {
            return None;
        }
        Some(self.pending.pop_front().map(|e| self.item(e)))
    }

    fn item(&self, (row, ts, i): (u64, u64, u32)) -> <Self as Iterator>::Item {
        (
            row,
            Timestamp::new(ts),
            self.root.put(i as usize).then_some(i),
        )
    }
}

impl Iterator for DeltaCursor {
    type Item = (u64, Timestamp, Option<u32>);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(item) = self.step()? {
                return Some(item);
            }
        }
    }
}

impl std::fmt::Debug for DeltaCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaCursor")
            .field("root", &self.root)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

/// The visible rows of a root at one snapshot in `RowId` order, chunk by chunk (see
/// [`DeltaRoot::merge_cursor`]). Owns its root (a clone).
pub struct MergeCursor {
    root: DeltaRoot,
    delta: DeltaCursor,
    at: u64,
    /// The next changed row and its newest version at `at` (`None`: a tombstone).
    change: Option<(u64, Option<u32>)>,
    /// The last changed row decided: its older entries are passed over.
    decided: Option<u64>,
    delta_done: bool,
    /// The next segment position.
    pos: usize,
}

impl MergeCursor {
    /// Whether every row was returned: the next [`MergeCursor::next_chunk`] is empty.
    pub fn is_done(&self) -> bool {
        self.delta_done && self.change.is_none() && self.pos >= self.root.segment.len()
    }

    /// Up to `max` next rows with every column's value, in O(`max`) work (review of Phase 14
    /// item 1, L3): the call stops once it returned `max` rows or its steps plus the delta
    /// entries it gathered reach `max`. A step passes one segment row (returned or hidden by
    /// a change) or one delta entry (returned, a tombstone, a version newer than the snapshot
    /// or older than the row's deciding one); gathering takes one row's entries from every
    /// run at once (those at or below `t0` are dropped there), so a call may exceed `max` by
    /// one row's entries. A chunk may therefore be shorter than `max`, even empty, before the
    /// end (a run of tombstones or hidden versions); the end is [`MergeCursor::is_done`].
    /// With `max ≥ 1` every call makes progress.
    pub fn next_chunk(&mut self, max: usize) -> Vec<(RowId, Vec<Value>)> {
        self.chunk(max, None)
    }

    /// [`MergeCursor::next_chunk`] with only the values of `columns`, in that order (the
    /// segment file writer's dictionary pass reads its `Text` columns only).
    pub(crate) fn next_chunk_of(
        &mut self,
        max: usize,
        columns: &[usize],
    ) -> Vec<(RowId, Vec<Value>)> {
        self.chunk(max, Some(columns))
    }

    fn chunk(&mut self, max: usize, columns: Option<&[usize]>) -> Vec<(RowId, Vec<Value>)> {
        let segment_row = |root: &DeltaRoot, pos: usize| match columns {
            None => root.segment.row(pos),
            Some(cs) => cs.iter().map(|c| root.segment.value(*c, pos)).collect(),
        };
        let delta_row = |root: &DeltaRoot, e: u32| match columns {
            None => root.values(e),
            Some(cs) => cs.iter().map(|c| root.value(*c, e as usize)).collect(),
        };
        let mut out = Vec::with_capacity(max.min(4_096));
        let visited = self.delta.visited;
        let mut steps = 0usize;
        while out.len() < max && steps + (self.delta.visited - visited) < max {
            steps += 1;
            if self.change.is_none() && !self.delta_done {
                match self.delta.step() {
                    None => self.delta_done = true,
                    // A row's entries come newest first: the first one at or below `at`
                    // decides; the newer ones and the older ones are passed over.
                    Some(Some((row, ts, entry)))
                        if self.decided != Some(row) && ts.get() <= self.at =>
                    {
                        self.decided = Some(row);
                        self.change = Some((row, entry));
                    }
                    Some(_) => continue,
                }
            }
            let segment = &self.root.segment;
            let seg_next = (self.pos < segment.len()).then(|| segment.row_id(self.pos));
            match (seg_next, self.change) {
                (None, None) => break,
                (Some(id), None) => {
                    out.push((id, segment_row(&self.root, self.pos)));
                    self.pos += 1;
                }
                (Some(id), Some((row, _))) if id.sequence < row => {
                    out.push((id, segment_row(&self.root, self.pos)));
                    self.pos += 1;
                }
                (seg_next, Some((row, entry))) => {
                    // The changed row hides its segment version (segments hold partition 0).
                    if seg_next.is_some_and(|id| id.sequence == row) {
                        self.pos += 1;
                    }
                    self.change = None;
                    if let Some(e) = entry {
                        out.push((RowId::new(PartitionId::ZERO, row), delta_row(&self.root, e)));
                    }
                }
            }
        }
        out
    }
}

impl std::fmt::Debug for MergeCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeCursor")
            .field("root", &self.root)
            .field("at", &self.at)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl Stored for DeltaRoot {
    /// An entry index.
    type Slot = u32;

    fn matches(&self, slot: u32, c: usize, range: &ValueRange) -> bool {
        range.matches(&self.value(c, slot as usize))
    }

    fn push(&self, slot: u32, c: usize, out: &mut Column) {
        let i = slot as usize;
        let Some(raw) = self.raw(c, i) else {
            out.push(&Value::Null);
            return;
        };
        match &mut out.data {
            #[allow(clippy::cast_possible_wrap)]
            ColumnVec::Int64(v) => v.push(raw as i64),
            ColumnVec::Float64(v) => v.push(float_of(raw)),
            ColumnVec::Bool(v) => v.push(raw != 0),
            // Segment codes stay; overflow strings get a code of the output column.
            #[allow(clippy::cast_possible_truncation)]
            ColumnVec::Dict(d) if raw < d.dict.len() as u64 => d.codes.push(raw as u32),
            ColumnVec::Dict(d) => {
                let code = d.code_of(&self.text(c, raw));
                d.codes.push(code);
            }
            ColumnVec::Text(_) | ColumnVec::Json(_) => {
                out.push(&self.value(c, i));
                return;
            }
        }
        out.validity.push(true);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::ops::Bound;

    use nexdb_core::{ColumnId, PartitionId};
    use proptest::prelude::*;

    use super::*;
    use crate::log::DeltaWriter;
    use crate::oracle::DeltaStore;

    pub(crate) const TYPES: [DataType; 5] = [
        DataType::Int64,
        DataType::Text,
        DataType::Float64,
        DataType::Bool,
        DataType::Json,
    ];

    pub(crate) fn id(n: u64) -> RowId {
        RowId::new(PartitionId::ZERO, n)
    }

    pub(crate) fn ts(n: u64) -> Timestamp {
        Timestamp::new(n)
    }

    /// Values of a column type; `text` is the alphabet of `Text` values (segment strings use
    /// `a-d`, delta strings `a-f`, so some delta strings overflow the segment dictionary).
    fn value_of(t: DataType, text: &'static str) -> BoxedStrategy<Value> {
        let v = match t {
            DataType::Int64 => prop_oneof![-4i64..4, Just(i64::MIN), Just(i64::MAX)]
                .prop_map(Value::Int64)
                .boxed(),
            DataType::Text => text.prop_map(|s| Value::text(&s)).boxed(),
            DataType::Float64 => prop_oneof![-2.0f64..2.0, Just(f64::NAN), Just(-0.0)]
                .prop_map(Value::float)
                .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Json => prop_oneof![Just("1"), Just("[true]"), Just("{\"a\":2}")]
                .prop_map(|j| Value::Json(Json::parse(j).unwrap()))
                .boxed(),
        };
        prop_oneof![1 => Just(Value::Null), 4 => v].boxed()
    }

    /// A row of the five types; `text` as in `value_of`.
    pub(crate) fn row(text: &'static str) -> impl Strategy<Value = Vec<Value>> {
        TYPES.iter().map(|t| value_of(*t, text)).collect::<Vec<_>>()
    }

    pub(crate) fn version() -> impl Strategy<Value = Option<Vec<Value>>> {
        prop_oneof![1 => Just(None), 3 => row("[a-f]{0,2}").prop_map(Some)]
    }

    pub(crate) fn filter() -> impl Strategy<Value = Option<(usize, ValueRange)>> {
        let bound = |v: BoxedStrategy<Value>| {
            prop_oneof![
                Just(Bound::Unbounded),
                v.clone().prop_map(Bound::Included),
                v.prop_map(Bound::Excluded),
            ]
        };
        let non_null = |t: DataType| {
            value_of(t, "[a-f]{0,2}")
                .prop_filter("bound", |v| *v != Value::Null)
                .boxed()
        };
        let on = |c: usize, t: DataType| {
            (bound(non_null(t)), bound(non_null(t))).prop_map(move |(lower, upper)| {
                Some((
                    c,
                    ValueRange {
                        column: ColumnId::new(c as u16),
                        lower,
                        upper,
                    },
                ))
            })
        };
        prop_oneof![
            Just(None),
            on(0, DataType::Int64),
            on(1, DataType::Text),
            on(2, DataType::Float64),
            on(3, DataType::Bool),
        ]
    }

    /// A segment at `t0` over rows with even sequence numbers.
    pub(crate) fn segment_at(t0: u64, base: Vec<Vec<Value>>, block: usize) -> Arc<Segment> {
        Arc::new(Segment::build(
            ts(t0),
            &TYPES,
            block,
            base.into_iter()
                .enumerate()
                .map(|(i, v)| (id(2 * i as u64), v))
                .collect(),
        ))
    }

    fn segment(base: Vec<Vec<Value>>, block: usize) -> Arc<Segment> {
        segment_at(5, base, block)
    }

    /// One commit per element, at ts 6, 7, ...: distinct rows, each a version.
    pub(crate) fn commits() -> impl Strategy<Value = Vec<BTreeMap<u64, Option<Vec<Value>>>>> {
        prop::collection::vec(
            prop::collection::btree_map(0u64..40, version(), 0..5),
            0..30,
        )
    }

    /// Checks `root` against the oracle `d` (over `seg`, which may differ from the root's
    /// segment after a compaction) at every `T` from `from` to `last + 1`: merge scans with
    /// `columns`, `filter` and `overlay` (rows, and statistics if `stats`), fetches of the
    /// visible rows and a refused fetch.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_reads(
        root: &DeltaRoot,
        d: &DeltaStore,
        seg: &Segment,
        (from, last): (u64, u64),
        columns: &[usize],
        filter: Option<(usize, &ValueRange)>,
        overlay: &Overlay,
        stats: bool,
    ) -> Result<(), TestCaseError> {
        for t in from..=last + 1 {
            let (expected, expected_stats) = d.merge_scan(seg, ts(t), columns, filter, overlay);
            let (batch, got_stats) = root.merge_scan(ts(t), columns, filter, overlay);
            prop_assert_eq!(batch.rows(), expected.rows(), "scan at {}", t);
            if stats {
                prop_assert_eq!(got_stats, expected_stats);
            }
            let all: Vec<usize> = (0..TYPES.len()).collect();
            let (visible, _) = d.merge_scan(seg, ts(t), &all, None, &Overlay::new());
            let fetched = root.fetch(ts(t), &visible.row_ids, columns);
            prop_assert_eq!(
                fetched.map(|b| b.rows()),
                d.fetch(seg, ts(t), &visible.row_ids, columns)
                    .map(|b| b.rows())
            );
            if let Some(gone) = (0..42)
                .map(id)
                .find(|r| visible.row_ids.binary_search(r).is_err())
            {
                prop_assert!(root.fetch(ts(t), &[gone], columns).is_none());
            }
        }
        Ok(())
    }

    /// [`check_reads`] from `T0` with statistics, plus the counts: `version_count`,
    /// `entries_at_or_below` and `reclaimable_at` (the entries the oracle's prune drops).
    fn check(
        root: &DeltaRoot,
        d: &DeltaStore,
        last: u64,
        columns: &[usize],
        filter: Option<(usize, &ValueRange)>,
        overlay: &Overlay,
    ) -> Result<(), TestCaseError> {
        prop_assert_eq!(root.version_count(), d.version_count());
        check_reads(
            root,
            d,
            &root.segment,
            (5, last),
            columns,
            filter,
            overlay,
            true,
        )?;
        for t in 0..=last + 1 {
            let at_or_below = d
                .versions()
                .flat_map(|(_, chain)| chain)
                .filter(|(vts, _)| vts.get() <= t)
                .count();
            prop_assert_eq!(root.entries_at_or_below(ts(t)), at_or_below);
            let mut pruned = d.clone();
            pruned.prune(ts(t));
            prop_assert_eq!(
                root.reclaimable_at(ts(t)),
                d.version_count() - pruned.version_count(),
                "reclaimable at {}",
                t
            );
        }
        Ok(())
    }

    /// Applies every merge the policy offers; checks the tiered bound: at most `F − 1` runs
    /// per tier, tiers non-increasing in log order.
    pub(crate) fn drain_merges(
        w: &mut DeltaWriter,
        policy: RunMergePolicy,
    ) -> Result<(), TestCaseError> {
        while let Some(m) = w.root().merge_runs(policy) {
            prop_assert!(w.install_merged_run(m));
        }
        let tiers = w.root().run_tiers();
        prop_assert!(tiers.windows(2).all(|t| t[0] >= t[1]), "{:?}", tiers);
        for t in &tiers {
            let n = tiers.iter().filter(|x| *x == t).count();
            prop_assert!(n < policy.fan_in, "tier {} has {} runs: {:?}", t, n, tiers);
        }
        let levels = tiers.first().map_or(1, |t| *t as usize + 1);
        prop_assert!(tiers.len() <= (policy.fan_in - 1) * levels);
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

        /// Phase 11 exit criterion 3 (without swaps): the delta log answers every scan and
        /// fetch like the oracle on random histories with seals and tiered run merges at
        /// random points (installed at once, later, or never), for every snapshot, from the
        /// final root and from roots loaded earlier.
        #[test]
        fn delta_log_equals_the_oracle(
            base in prop::collection::vec(row("[a-d]{0,2}"), 0..60),
            block in prop_oneof![Just(1usize), Just(4), Just(1024)],
            chunk_entries in 1usize..=8,
            tail_bound in 1usize..=8,
            fan_in in 2usize..=4,
            commits in commits(),
            steps in prop::collection::vec(0u8..6, 30),
            columns in prop::collection::vec(0usize..5, 0..6),
            filter in filter(),
            own in prop::collection::btree_map(0u64..42, version(), 0..6),
        ) {
            let seg = segment(base, block);
            let mut w = DeltaWriter::new(seg.clone(), 0, chunk_entries, tail_bound);
            let mut d = DeltaStore::for_segment(&seg);
            let policy = RunMergePolicy { fan_in };
            let mut saved: Vec<(DeltaRoot, DeltaStore, u64)> = Vec::new();
            let mut pending: Vec<MergedRun> = Vec::new();
            let mut last = 5;
            for (k, commit) in commits.iter().enumerate() {
                last = 6 + k as u64;
                for (r, v) in commit {
                    w.append(id(*r), ts(last), v.as_deref());
                    d.apply(id(*r), ts(last), v.as_deref());
                }
                match steps[k] {
                    // Merge now.
                    0 | 1 => {
                        if let Some(m) = w.root().merge_runs(policy) {
                            prop_assert!(w.install_merged_run(m));
                        }
                    }
                    // Merge from this root, install after later commits (or never).
                    2 => pending.extend(w.root().merge_runs(policy)),
                    3 => {
                        for m in pending.drain(..) {
                            w.install_merged_run(m);
                        }
                    }
                    4 => saved.push((w.root(), d.clone(), last)),
                    _ => {}
                }
            }
            let overlay: Overlay = own.into_iter().map(|(r, v)| (id(r), v)).collect();
            let f = filter.as_ref().map(|(c, r)| (*c, r));
            check(&w.root(), &d, last, &columns, f, &overlay)?;
            for (root, d, last) in &saved {
                check(root, d, *last, &columns, f, &overlay)?;
            }
            drain_merges(&mut w, policy)?;
            check(&w.root(), &d, last, &columns, f, &Overlay::new())?;
            prop_assert!(w.seal_stats().max_sorted <= tail_bound);
            prop_assert!(w.root().tail_len() < tail_bound);
        }
    }

    /// Phase 13b item 3: `newest_at`, `values`, `versions_of` and `cursor` of `root` equal the
    /// oracle `d` (versions after the segment's `t0`) for every row and snapshot.
    fn check_lsm_reads(root: &DeltaRoot, d: &DeltaStore, last: u64) -> Result<(), TestCaseError> {
        let chains: BTreeMap<u64, Vec<crate::oracle::DeltaVersion>> =
            d.versions().map(|(r, chain)| (r.sequence, chain)).collect();
        let resolve = |v: Option<u32>| v.map(|e| root.values(e));
        for r in 0..42u64 {
            let chain = chains.get(&r).cloned().unwrap_or_default();
            for t in 0..=last + 1 {
                let expected = chain.iter().rev().find(|(vts, _)| vts.get() <= t).cloned();
                let got = root.newest_at(r, ts(t)).map(|(vt, e)| (vt, resolve(e)));
                prop_assert_eq!(got, expected, "row {} at {}", r, t);
            }
            let versions: Vec<_> = root
                .versions_of(r)
                .into_iter()
                .map(|(vt, e)| (vt, resolve(e)))
                .collect();
            let expected: Vec<_> = chain.iter().rev().cloned().collect();
            prop_assert_eq!(versions, expected, "versions of {}", r);
        }
        let flat: Vec<(u64, Timestamp, Option<Vec<Value>>)> = chains
            .iter()
            .flat_map(|(r, chain)| chain.iter().rev().map(move |(vt, v)| (*r, *vt, v.clone())))
            .collect();
        for after in std::iter::once(None).chain((0..43).map(Some)) {
            let got: Vec<_> = root
                .cursor(after)
                .map(|(r, vt, e)| (r, vt, resolve(e)))
                .collect();
            let expected: Vec<_> = flat
                .iter()
                .filter(|(r, _, _)| after.is_none_or(|a| *r > a))
                .cloned()
                .collect();
            prop_assert_eq!(got, expected, "cursor after {:?}", after);
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

        /// Phase 13b item 3: the delta-log read additions answer like the oracle on random
        /// histories with seals and tiered run merges at random points, over an empty segment
        /// at `t0 = 0` (the LSM memtable) and over a segment with rows at `t0 = 5`, from the
        /// final root and from roots loaded earlier; `heap_bytes` grows with the log.
        #[test]
        fn lsm_reads_equal_the_oracle(
            with_base in any::<bool>(),
            base in prop::collection::vec(row("[a-d]{0,2}"), 0..20),
            chunk_entries in 1usize..=8,
            tail_bound in 1usize..=8,
            fan_in in 2usize..=4,
            commits in commits(),
            steps in prop::collection::vec(0u8..5, 30),
        ) {
            let seg = if with_base { segment(base, 4) } else { segment_at(0, Vec::new(), 4) };
            let mut w = DeltaWriter::new(seg.clone(), 0, chunk_entries, tail_bound);
            let mut d = DeltaStore::for_segment(&seg);
            let policy = RunMergePolicy { fan_in };
            let mut saved = Vec::new();
            let mut last = 5;
            let mut heap = w.root().heap_bytes();
            for (k, commit) in commits.iter().enumerate() {
                last = 6 + k as u64;
                for (r, v) in commit {
                    w.append(id(*r), ts(last), v.as_deref());
                    d.apply(id(*r), ts(last), v.as_deref());
                }
                let now = w.root().heap_bytes();
                prop_assert!(now >= heap, "heap bytes {} after {}", now, heap);
                heap = now;
                match steps[k] {
                    0 | 1 => {
                        if let Some(m) = w.root().merge_runs(policy) {
                            prop_assert!(w.install_merged_run(m));
                        }
                    }
                    2 => saved.push((w.root(), d.clone(), last)),
                    _ => {}
                }
            }
            check_lsm_reads(&w.root(), &d, last)?;
            for (root, d, last) in &saved {
                check_lsm_reads(root, d, *last)?;
            }
            drain_merges(&mut w, policy)?;
            check_lsm_reads(&w.root(), &d, last)?;
        }
    }

    /// `heap_bytes` follows real sizes: 10 000 entries of five columns with distinct overflow
    /// strings cost at least the chunk slots and the strings, and at most a few times that.
    #[test]
    fn heap_bytes_is_proportional() {
        let seg = segment_at(0, Vec::new(), 4);
        let mut w = DeltaWriter::new(seg, 0, 1_024, 1_024);
        let empty = w.root().heap_bytes();
        for n in 0..10_000u64 {
            let mut v = image(n);
            v[1] = Value::text(&format!("text value number {n:08}"));
            w.append(id(n), ts(6 + n), Some(&v));
        }
        let h = w.root().heap_bytes() - empty;
        // Per entry: row, ts (16 B), five columns (40 B), a 25-byte string, a run entry (24 B).
        let floor = 10_000 * (16 + 40 + 25 + 24);
        assert!(h >= floor && h <= 4 * floor, "{h} vs {floor}");
    }

    /// Review of 13b items 2–3 (2026-11-03): an LSM memtable over an empty segment gets sparse
    /// updates of old rows. The row set's heap follows the distinct rows touched, not the
    /// largest sequence: at most a page and one inner node per level per touched row, so ten
    /// times the rows cost about ten times the bytes, and a hundredfold wider spread adds only
    /// levels; dense rows share their pages and nodes.
    #[test]
    fn row_set_heap_follows_rows_touched() {
        use crate::log::{INNER_BYTES, PAGE_BYTES, RowSet};
        let set_of = |rows: &mut dyn Iterator<Item = u64>| {
            let seg = segment_at(0, Vec::new(), 4);
            let mut w = DeltaWriter::new(seg, 0, 64, 64);
            for r in rows {
                w.append(id(r), ts(6), None);
            }
            w.root()
        };
        let bytes = |rows: &RowSet| rows.heap_bytes();
        // Per touched row: one page plus one inner node per level.
        let per_row = |rows: &RowSet| PAGE_BYTES + INNER_BYTES * rows.height() as usize;
        for stride in [1_000_003u64, 100_000_007] {
            let small = set_of(&mut (0..1_000).map(|r| r * stride));
            let large = set_of(&mut (0..10_000).map(|r| r * stride));
            assert_eq!(small.rows.pages(), 1_000);
            assert_eq!(large.rows.pages(), 10_000);
            assert!(bytes(&small.rows) <= 1_000 * per_row(&small.rows));
            assert!(bytes(&large.rows) <= 10_000 * per_row(&large.rows));
            // Linear in the rows touched (the shared upper levels only make it cheaper).
            assert!(bytes(&large.rows) <= 11 * bytes(&small.rows));
            // The whole root: the row set does not dominate the entries by more than its path.
            let h = large.heap_bytes();
            assert!(h <= 10_000 * (100 + per_row(&large.rows)), "{h}");
        }
        // Dense rows: a page per 64 rows and about one inner node per page (2 slots in tests).
        let dense = set_of(&mut (0..64_000));
        assert_eq!(dense.rows.pages(), 1_000);
        assert!(
            bytes(&dense.rows) <= 1_000 * PAGE_BYTES + 1_100 * INNER_BYTES,
            "{}",
            bytes(&dense.rows)
        );
    }

    /// Row `r` spread over many `RowSet` pages (64 rows each in tests); ascending in `r`.
    fn spread(r: u64) -> u64 {
        r * r * 13 + r
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

        /// Bisect fix (2026-11-03): with rows spread over many row-set pages (added out of
        /// order), scans and fetches equal the oracle at every snapshot, from the final root
        /// (after run merges) and from a root loaded halfway, and the row set holds exactly
        /// the rows with an entry.
        #[test]
        fn sparse_rows_equal_the_oracle(
            base in prop::collection::vec(row("[a-d]{0,2}"), 0..30),
            chunk_entries in 1usize..=4,
            tail_bound in 1usize..=4,
            commits in commits(),
            columns in prop::collection::vec(0usize..5, 0..6),
        ) {
            let seg = Arc::new(Segment::build(
                ts(5),
                &TYPES,
                4,
                base.into_iter()
                    .enumerate()
                    .map(|(i, v)| (id(spread(2 * i as u64)), v))
                    .collect(),
            ));
            let mut w = DeltaWriter::new(seg.clone(), 0, chunk_entries, tail_bound);
            let mut d = DeltaStore::for_segment(&seg);
            let mut saved = None;
            let mut last = 5;
            for (k, commit) in commits.iter().enumerate() {
                last = 6 + k as u64;
                for (r, v) in commit {
                    w.append(id(spread(*r)), ts(last), v.as_deref());
                    d.apply(id(spread(*r)), ts(last), v.as_deref());
                }
                if k == commits.len() / 2 {
                    saved = Some((w.root(), d.clone(), last));
                }
            }
            drain_merges(&mut w, RunMergePolicy { fan_in: 2 })?;
            let root = w.root();
            let held: std::collections::BTreeSet<u64> =
                d.versions().map(|(r, _)| r.sequence).collect();
            for r in 0..42 {
                prop_assert_eq!(
                    root.rows.contains(spread(r)),
                    held.contains(&spread(r))
                );
            }
            prop_assert!(root.rows.pages() <= held.len());
            check_reads(&root, &d, &seg, (5, last), &columns, None, &Overlay::new(), true)?;
            if let Some((root, d, last)) = saved {
                check_reads(&root, &d, &seg, (5, last), &columns, None, &Overlay::new(), true)?;
            }
        }
    }

    /// Review of the bisect fix (2026-11-03): a fetch answers ids in any order like the
    /// ascending fetch (the old row-set cursor assumed ascending ids and could return stale
    /// segment values otherwise), and the row set grows its tree at the top (2 slots per inner
    /// node and pages of 64 rows in tests) with one page per touched 64 rows.
    #[test]
    fn fetch_in_any_order_and_row_set_growth() {
        let base: Vec<Vec<Value>> = (0..200)
            .map(|n| {
                let mut r = vec![Value::Null; 5];
                r[0] = Value::Int64(-n);
                r
            })
            .collect();
        // Segment rows 0, 2, ..., 398.
        let seg = segment(base, 4);
        let mut w = DeltaWriter::new(seg, 0, 4, 3);
        let mut d = DeltaStore::for_segment(&w.root().segment);
        let mut t = 6;
        // Pages 0, 2, 3, 6, ...: the tree grows from 1 to 2 (row 130) and 3 (row 398) levels.
        for r in [0u64, 130, 200, 398, 64, 2, 396] {
            w.append(id(r), ts(t), Some(&image(r)));
            d.apply(id(r), ts(t), Some(&image(r)));
            t += 1;
        }
        let root = w.root();
        // Rows 0..=398 span 7 pages, rows 0, 2, 64, 130, 200, 396, 398 touch pages 0, 1, 2, 3, 6.
        assert_eq!(root.rows.pages(), 5);
        assert_eq!(root.rows.height(), 3, "grown to the page of row 398");
        // Roots of heights 1, 2, 3; the level-1 node of pages 2–3; the path to page 6.
        assert_eq!(root.rows.inner_nodes(), 6);
        for r in 0..450 {
            assert_eq!(
                root.rows.contains(r),
                [0, 2, 64, 130, 200, 396, 398].contains(&r),
                "row {r}"
            );
        }
        let all = [0, 1, 2, 3, 4];
        let ascending: Vec<RowId> = [0u64, 2, 4, 64, 130, 200, 202, 396, 398]
            .into_iter()
            .map(id)
            .collect();
        let expected = root.fetch(ts(t), &ascending, &all).unwrap();
        assert_eq!(
            expected.rows(),
            d.fetch(&root.segment, ts(t), &ascending, &all)
                .unwrap()
                .rows()
        );
        let shuffled: Vec<RowId> = [398u64, 4, 200, 0, 396, 130, 2, 202, 64]
            .into_iter()
            .map(id)
            .collect();
        let got = root.fetch(ts(t), &shuffled, &all).unwrap();
        let mut rows = got.rows();
        rows.sort_by_key(|(i, _)| *i);
        assert_eq!(rows, expected.rows());
        assert_eq!(got.row_ids, shuffled);
    }

    pub(crate) fn image(n: u64) -> Vec<Value> {
        vec![
            Value::Int64(n as i64),
            Value::text(&format!("s{}", n % 5)),
            Value::float(0.5),
            Value::Bool(n.is_multiple_of(2)),
            Value::Json(Json::parse("[1]").unwrap()),
        ]
    }

    /// Review of Phase 14 item 1 (L3): tombstones and versions newer than the snapshot count
    /// toward a `next_chunk` call's work, so a stretch of them returns short (even empty)
    /// chunks before the end instead of one call passing the whole delta.
    #[test]
    fn merge_cursor_calls_are_bounded_by_max() {
        let seg = segment((0..1_000).map(image).collect(), 64);
        let mut live = DeltaWriter::new(seg, 0, 64, 256);
        // Rows 0, 2, .., 1 998 (the segment) deleted at 6; 400 inserts at 7, above the snapshot.
        for n in 0..1_000 {
            live.append(id(2 * n), ts(6), None);
        }
        for n in 0..400 {
            live.append(id(1 + 2 * n), ts(7), Some(&image(n)));
        }
        let root = live.root();
        let mut cursor = root.merge_cursor(ts(6));
        let mut calls = 0;
        while !cursor.is_done() {
            assert!(
                cursor.next_chunk(10).is_empty(),
                "every row is deleted at 6"
            );
            calls += 1;
        }
        // 1 000 segment rows, 1 000 tombstones and 400 newer versions, at most 10 per call.
        assert!(calls >= 240, "{calls} calls");
        let mut cursor = root.merge_cursor(ts(7));
        let mut got = Vec::new();
        while !cursor.is_done() {
            let chunk = cursor.next_chunk(10);
            assert!(chunk.len() <= 10);
            got.extend(chunk);
        }
        assert_eq!(got.len(), 400);
    }

    /// A root loaded before 100 appends, seals and run merges still answers as before.
    #[test]
    fn a_root_does_not_change_when_the_writer_moves_on() {
        let seg = segment(
            (0..10)
                .map(|n| {
                    let mut r = vec![Value::Null; 5];
                    r[0] = Value::Int64(n);
                    r
                })
                .collect(),
            4,
        );
        let mut w = DeltaWriter::new(seg.clone(), 7, 4, 3);
        let mut d = DeltaStore::for_segment(&seg);
        for t in 6..20u64 {
            let values = (t % 3 != 0).then(|| image(t));
            w.append(id(t % 7), ts(t), values.as_deref());
            d.apply(id(t % 7), ts(t), values.as_deref());
        }
        let root = w.root();
        let all = [0, 1, 2, 3, 4];
        let before: Vec<_> = (5..21)
            .map(|t| root.merge_scan(ts(t), &all, None, &Overlay::new()).0)
            .collect();
        for t in 20..120u64 {
            w.append(id(t % 13), ts(t), Some(&image(t * 3)));
            if let Some(m) = w.root().merge_runs(RunMergePolicy { fan_in: 2 }) {
                assert!(w.install_merged_run(m));
            }
        }
        assert!(w.seal_stats().seals > 30);
        assert!(w.root().run_tiers().iter().any(|t| *t > 1), "merged");
        for (t, expected) in (5..21).zip(&before) {
            let (now, _) = root.merge_scan(ts(t), &all, None, &Overlay::new());
            assert_eq!(&now, expected, "at {t}");
            let (oracle, _) = d.merge_scan(&seg, ts(t), &all, None, &Overlay::new());
            assert_eq!(now.rows(), oracle.rows());
        }
        assert_eq!(root.version_count(), 14);
        assert_eq!(root.generation, 7);
    }

    /// A merge installs only if its inputs are still present and the generation matches.
    #[test]
    fn stale_merges_are_refused() {
        let seg = segment(Vec::new(), 4);
        let mut w = DeltaWriter::new(seg.clone(), 1, 2, 1);
        for t in 6..10 {
            w.append(id(t), ts(t), None);
        }
        let policy = RunMergePolicy { fan_in: 2 };
        let first = w.root().merge_runs(policy).unwrap();
        let again = w.root().merge_runs(policy).unwrap();
        assert_eq!((first.inputs(), first.len(), first.tier()), (2, 2, 1));
        assert!(w.install_merged_run(first));
        assert!(!w.install_merged_run(again), "inputs replaced already");
        assert_eq!(w.root().run_tiers(), vec![1, 0, 0]);
        let mut other = DeltaWriter::new(seg, 2, 2, 1);
        for t in 6..8 {
            other.append(id(t), ts(t), None);
        }
        let foreign = other.root().merge_runs(policy).unwrap();
        assert!(!w.install_merged_run(foreign), "another generation");
        assert_eq!(w.root().run_tiers(), vec![1, 0, 0]);
    }

    /// `reclaimable_at` counts exactly the entries a prune at the horizon drops, across chunk
    /// boundaries, and `entries_at_or_below` follows the timestamps.
    #[test]
    fn reclaimable_entries_follow_the_horizon() {
        let seg = segment(Vec::new(), 4);
        let mut w = DeltaWriter::new(seg, 0, 3, 8);
        // Row 1 at 6, 7, 9; row 2 at 7, 8; row 3 at 9.
        for (r, t) in [(1, 6), (1, 7), (2, 7), (2, 8), (1, 9), (3, 9)] {
            w.append(id(r), ts(t), None);
        }
        let root = w.root();
        let at = |t| (root.entries_at_or_below(ts(t)), root.reclaimable_at(ts(t)));
        assert_eq!(at(5), (0, 0));
        assert_eq!(at(6), (1, 0));
        assert_eq!(at(7), (3, 1));
        assert_eq!(at(8), (4, 2));
        assert_eq!(at(9), (6, 3));
        assert_eq!(at(100), (6, 3));
    }

    /// Rows outside partition `ZERO` are never in the log; text overflow strings are stored
    /// once per generation.
    #[test]
    fn overflow_strings_are_interned() {
        let seg = segment(
            vec![vec![
                Value::Null,
                Value::text("a"),
                Value::Null,
                Value::Null,
                Value::Null,
            ]],
            4,
        );
        let mut w = DeltaWriter::new(seg, 0, 2, 4);
        let text = |s: &str| {
            vec![
                Value::Null,
                Value::text(s),
                Value::Null,
                Value::Null,
                Value::Null,
            ]
        };
        for (t, s) in [(6, "a"), (7, "zz"), (8, "zz"), (9, "y")] {
            w.append(id(t), ts(t), Some(&text(s)));
        }
        let root = w.root();
        assert_eq!(root.text_len, 2, "zz and y");
        let (batch, _) = root.merge_scan(ts(9), &[1], None, &Overlay::new());
        assert_eq!(
            batch
                .rows()
                .into_iter()
                .map(|(_, v)| v[0].clone())
                .collect::<Vec<_>>(),
            ["a", "a", "zz", "zz", "y"].map(Value::text)
        );
        let other = RowId::new(PartitionId::new(1), 6);
        assert!(root.fetch(ts(9), &[other], &[1]).is_none());
    }
}

/// Loom smoke model of the `crate::sync` shim (the publication models drive these types from
/// `nexdb-txn`, Phase 11 items 6 and 7).
#[cfg(all(test, loom))]
mod loom_tests {
    use std::sync::Arc;

    use loom::sync::Mutex;
    use nexdb_core::{DataType, PartitionId, RowId, Timestamp, Value};

    use crate::{DeltaWriter, Overlay, Segment};

    /// A two-entry commit (crossing a chunk boundary, sealed, with two overflow strings)
    /// published through a mutex is seen whole or not at all, and never as an unset slot.
    #[test]
    fn loom_root_publishes_whole_commits() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let types = [DataType::Int64, DataType::Text];
            let segment = Arc::new(Segment::build(Timestamp::new(1), &types, 4, Vec::new()));
            let mut writer = DeltaWriter::new(segment, 0, 1, 2);
            let cell = Arc::new(Mutex::new(writer.root()));
            let published = cell.clone();
            let thread = loom::thread::spawn(move || {
                for (row, text) in [(1, "x"), (2, "y")] {
                    let values = [Value::Int64(row as i64), Value::text(text)];
                    writer.append(
                        RowId::new(PartitionId::ZERO, row),
                        Timestamp::new(2),
                        Some(&values),
                    );
                }
                *published.lock().unwrap() = writer.root();
            });
            let root = cell.lock().unwrap().clone();
            let (batch, _) = root.merge_scan(Timestamp::new(2), &[0, 1], None, &Overlay::new());
            let rows = batch.rows();
            assert!(rows.is_empty() || rows.len() == 2, "{rows:?}");
            for (id, values) in rows {
                let text = if id.sequence == 1 { "x" } else { "y" };
                assert_eq!(
                    values,
                    [Value::Int64(id.sequence as i64), Value::text(text)]
                );
            }
            thread.join().unwrap();
        });
    }

    /// `RowSet` publication (bisect fix, 2026-11-03; model strengthened by its review): the
    /// writer appends row 1, publishes root R, then appends rows 2 (row 1's page) and 130 (a new
    /// page and, under loom, a new root that grows the tree by a level) after the publication. A
    /// reader takes a root from the mutex while the writer may still be appending and fetches
    /// rows 1, 2 and 130 (out of order too): the empty root answers the three segment values;
    /// R answers the new value of row 1 and the segment values of rows 2 and 130, even when it
    /// sees the bits, pages and nodes the writer set after it. Checked by hand: fails when
    /// `RowSet::insert` skips `set_bit`, and when `fetch` treats a set bit as an entry
    /// (`contains` true → no tail/run search → value taken as absent).
    #[test]
    fn loom_fetch_sees_the_row_set_of_its_root() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let types = [DataType::Int64];
            let id = |n| RowId::new(PartitionId::ZERO, n);
            let base = vec![
                (id(1), vec![Value::Int64(-1)]),
                (id(2), vec![Value::Int64(-2)]),
                (id(130), vec![Value::Int64(-130)]),
            ];
            let segment = Arc::new(Segment::build(Timestamp::new(1), &types, 4, base));
            let mut writer = DeltaWriter::new(segment, 0, 1, 1);
            let cell = Arc::new(Mutex::new(writer.root()));
            let published = cell.clone();
            let thread = loom::thread::spawn(move || {
                writer.append(id(1), Timestamp::new(2), Some(&[Value::Int64(1)]));
                *published.lock().unwrap() = writer.root();
                // Appends after the publication, which no published root covers.
                writer.append(id(2), Timestamp::new(3), Some(&[Value::Int64(2)]));
                writer.append(id(130), Timestamp::new(3), Some(&[Value::Int64(130)]));
            });
            let root = cell.lock().unwrap().clone();
            let first = if root.version_count() == 0 { -1 } else { 1 };
            for order in [[1u64, 2, 130], [130, 1, 2]] {
                let ids: Vec<RowId> = order.into_iter().map(id).collect();
                let batch = root
                    .fetch(Timestamp::new(3), &ids, &[0])
                    .expect("all rows visible");
                for (row, values) in batch.rows() {
                    let expected = match row.sequence {
                        1 => first,
                        n => -(n as i64),
                    };
                    assert_eq!(
                        values[0],
                        Value::Int64(expected),
                        "row {} from a root of {} entries",
                        row.sequence,
                        root.version_count()
                    );
                }
            }
            thread.join().unwrap();
        });
    }
}
