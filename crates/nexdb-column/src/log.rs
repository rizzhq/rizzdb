//! The chunked append-only delta log and its single writer (Phase 11 spec, "Delta log";
//! ADR 0016; RFC 0001 section 8.4).
//!
//! Entries live in fixed-size [`Chunk`]s of atomic `u64` slots that are never reallocated.
//! The single writer writes an entry's slots (Relaxed) before it publishes a [`DeltaRoot`] that
//! covers it; readers read only the entries below the root's length, so the release of the
//! root cell that publishes the root orders every slot a reader reads. Overflow strings and
//! JSON values live in append-only set-once [`Arena`]s. The tail of unsorted entries is sealed
//! into a [`SortedRun`] whenever it reaches `tail_bound` entries. A [`RowSet`] (a bit per row
//! with an entry in the generation, set before the root covering the entry is published) lets
//! a fetch skip the runs for rows the log does not hold.

use std::collections::HashMap;
use std::sync::Arc;

use nexdb_core::{DataType, F64, Json, Physical, PhysicalType, RowId, Timestamp, Value};

use crate::runs::{MergedRun, RunEntry, SortedRun};
use crate::segment::Segment;
use crate::sync::{AtomicU64, Ordering, SetOnce};
use crate::view::DeltaRoot;

/// Entries per chunk (N in production; tests and loom use 2–8).
pub const CHUNK_ENTRIES: usize = 1_024;

fn atomics(n: usize) -> Box<[AtomicU64]> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
}

/// Bit `i` of a bit array.
fn bit(words: &[AtomicU64], i: usize) -> bool {
    words[i / 64].load(Ordering::Relaxed) & (1 << (i % 64)) != 0
}

/// Sets bit `i` (the writer sets each bit at most once and never clears one, so a reader's
/// load of a word holds every bit published before it, whatever later bits it sees).
fn set_bit(words: &[AtomicU64], i: usize) {
    words[i / 64].fetch_or(1 << (i % 64), Ordering::Relaxed);
}

/// Number of set bits among the first `n`.
fn count_bits(words: &[AtomicU64], n: usize) -> u64 {
    let full = n / 64;
    let mut count: u64 = words[..full]
        .iter()
        .map(|w| u64::from(w.load(Ordering::Relaxed).count_ones()))
        .sum();
    if !n.is_multiple_of(64) {
        let mask = (1u64 << (n % 64)) - 1;
        count += u64::from((words[full].load(Ordering::Relaxed) & mask).count_ones());
    }
    count
}

/// Words per [`RowSet`] page (64 rows each): 256 rows in production, 64 in this crate's tests
/// and loom models, so test histories span several pages.
const ROW_PAGE_WORDS: usize = if cfg!(any(test, loom)) { 1 } else { 4 };
const ROW_PAGE_BITS: u32 = (ROW_PAGE_WORDS * 64).trailing_zeros();
/// Child slots per inner [`RowSet`] node: 16 in production, 2 in tests and loom models, so
/// test histories span several nodes and grow the tree.
const NODE_SLOTS: usize = if cfg!(any(test, loom)) { 2 } else { 16 };
const NODE_BITS: u32 = NODE_SLOTS.trailing_zeros();

/// A node of a [`RowSet`]: an inner node of set-once child slots, or a page of bits.
#[derive(Clone)]
enum RowNode {
    Inner(Arc<[SetOnce<RowNode>; NODE_SLOTS]>),
    Page(Arc<[AtomicU64; ROW_PAGE_WORDS]>),
}

impl RowNode {
    fn inner() -> Arc<[SetOnce<RowNode>; NODE_SLOTS]> {
        Arc::new(std::array::from_fn(|_| SetOnce::new()))
    }
}

/// Bytes of one inner node and one page (slots plus the `Arc` counts).
pub(crate) const INNER_BYTES: usize = NODE_SLOTS * std::mem::size_of::<SetOnce<RowNode>>() + 16;
pub(crate) const PAGE_BYTES: usize = ROW_PAGE_WORDS * 8 + 16;

/// The rows with an entry in one generation: a bit per row sequence, in a radix tree of
/// set-once slots that are never reallocated: inner nodes of `NODE_SLOTS` child slots over
/// pages of `ROW_PAGE_ROWS` bits, `height` inner levels. Lookups and inserts walk `height`
/// levels (at most 7 for 2³² rows in production, O(log₁₆ of the largest sequence)). The tree
/// grows at the top: when a row lies beyond it, the writer adds a root whose slot 0 is the old
/// root (one node, nothing copied). Memory follows the rows touched, not the largest sequence
/// (review of 13b items 2–3, 2026-11-03: the two-level radix allocated a 24 KiB leaf per
/// touched Mi rows, so an LSM memtable of sparse updates froze after ~700 updates): a page
/// (48 B) and at most one inner node per level (400 B) per touched row, shared by the rows of
/// a dense range (about 50 B per 256 dense rows).
///
/// Publication (as for chunk slots): the single writer sets every slot on a row's path and its
/// bit (Relaxed) before it publishes a root covering the row's first entry, so the bit of every
/// row with an entry below a root's `len` is visible to a reader of that root. A reader may
/// also see bits, pages and nodes set after its root (nothing is ever cleared), so a set bit
/// means "may have an entry" and the reader then searches its own root's tail and runs, which
/// are exact. A clear bit, an unset slot, or a row beyond the tree of the root's row set (the
/// tree it was cloned with; later roots are new nodes it does not see) means no entry below
/// `len`.
#[derive(Clone, Default)]
pub(crate) struct RowSet {
    root: Option<RowNode>,
    /// Inner levels above the pages (0 while `root` is `None`).
    height: u32,
    /// Pages and inner nodes allocated (writer statistics: tests, heap accounting).
    pages: usize,
    inner: usize,
}

/// Whether `row` lies in a tree of `height` inner levels.
fn row_fits(row: u64, height: u32) -> bool {
    let bits = ROW_PAGE_BITS + NODE_BITS * height;
    bits >= 64 || row >> bits == 0
}

/// The child slot of `row` in an inner node of level `level` (1: just above the pages).
fn row_digit(row: u64, level: u32) -> usize {
    // Below `NODE_SLOTS`.
    #[allow(clippy::cast_possible_truncation)]
    let digit = ((row >> (ROW_PAGE_BITS + NODE_BITS * (level - 1))) as usize) & (NODE_SLOTS - 1);
    digit
}

/// The bit of `row` in its page.
fn row_bit(row: u64) -> usize {
    // Below the page's row count.
    #[allow(clippy::cast_possible_truncation)]
    let b = (row & ((1 << ROW_PAGE_BITS) - 1)) as usize;
    b
}

impl RowSet {
    /// Adds `row`; returns whether it was absent (writer only: exact for the writer).
    fn insert(&mut self, row: u64) -> bool {
        if self.root.is_none() {
            self.root = Some(RowNode::Inner(RowNode::inner()));
            self.height = 1;
            self.inner += 1;
        }
        while !row_fits(row, self.height) {
            // Grow at the top: a new root over the old one; O(1), nothing copied.
            let root = RowNode::inner();
            root[0].set(self.root.take().expect("set above"));
            self.root = Some(RowNode::Inner(root));
            self.height += 1;
            self.inner += 1;
        }
        let mut node = self.root.clone().expect("set above");
        for level in (1..=self.height).rev() {
            let RowNode::Inner(slots) = node else {
                unreachable!("inner nodes above the pages")
            };
            let slot = &slots[row_digit(row, level)];
            node = slot.get().unwrap_or_else(|| {
                let child = if level == 1 {
                    self.pages += 1;
                    RowNode::Page(Arc::new(std::array::from_fn(|_| AtomicU64::new(0))))
                } else {
                    self.inner += 1;
                    RowNode::Inner(RowNode::inner())
                };
                slot.set(child.clone());
                child
            });
        }
        let RowNode::Page(words) = node else {
            unreachable!("pages below the inner nodes")
        };
        let b = row_bit(row);
        let absent = !bit(&words[..], b);
        if absent {
            set_bit(&words[..], b);
        }
        absent
    }

    /// Whether `row` may have an entry (see the publication rule). O(height), in any order.
    pub(crate) fn contains(&self, row: u64) -> bool {
        let Some(mut node) = self.root.clone() else {
            return false;
        };
        if !row_fits(row, self.height) {
            return false;
        }
        for level in (1..=self.height).rev() {
            let RowNode::Inner(slots) = node else {
                unreachable!("inner nodes above the pages")
            };
            match slots[row_digit(row, level)].get() {
                Some(child) => node = child,
                None => return false,
            }
        }
        match node {
            RowNode::Page(words) => bit(&words[..], row_bit(row)),
            RowNode::Inner(_) => unreachable!("pages below the inner nodes"),
        }
    }

    /// Heap bytes of the inner nodes and pages (an estimate: slot sizes and `Arc` counts, no
    /// allocator overhead).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.inner * INNER_BYTES + self.pages * PAGE_BYTES
    }

    /// Number of pages allocated (tests).
    #[cfg(test)]
    pub(crate) fn pages(&self) -> usize {
        self.pages
    }

    /// Number of inner nodes allocated (tests).
    #[cfg(test)]
    pub(crate) fn inner_nodes(&self) -> usize {
        self.inner
    }

    /// Inner levels of the tree (tests).
    #[cfg(test)]
    pub(crate) fn height(&self) -> u32 {
        self.height
    }
}

/// One projected column of a chunk: typed values as `u64` (Int64 `as u64`, Float64
/// `to_bits`, Bool 0/1, Text a dictionary code: below the segment dictionary's length a
/// segment code, else the segment dictionary's length plus an overflow arena index, Json an
/// arena index) and a validity bit per entry.
pub(crate) struct ChunkColumn {
    values: Box<[AtomicU64]>,
    valid: Box<[AtomicU64]>,
}

/// A fixed-size block of log entries, never reallocated. Slots are written once by the single
/// writer (Relaxed) before the root that covers them is published.
pub(crate) struct Chunk {
    /// `RowId.sequence`.
    row: Box<[AtomicU64]>,
    /// Commit timestamp.
    ts: Box<[AtomicU64]>,
    /// Bit per entry: 1 = row image, 0 = tombstone.
    put: Box<[AtomicU64]>,
    /// Bit per entry: the row had an older entry in this generation.
    shadows: Box<[AtomicU64]>,
    columns: Box<[ChunkColumn]>,
}

impl Chunk {
    fn new(entries: usize, columns: usize) -> Self {
        let words = entries.div_ceil(64);
        Self {
            row: atomics(entries),
            ts: atomics(entries),
            put: atomics(words),
            shadows: atomics(words),
            columns: (0..columns)
                .map(|_| ChunkColumn {
                    values: atomics(entries),
                    valid: atomics(words),
                })
                .collect(),
        }
    }

    pub(crate) fn row(&self, i: usize) -> u64 {
        self.row[i].load(Ordering::Relaxed)
    }

    pub(crate) fn ts(&self, i: usize) -> u64 {
        self.ts[i].load(Ordering::Relaxed)
    }

    pub(crate) fn put(&self, i: usize) -> bool {
        bit(&self.put, i)
    }

    /// Shadowing entries among the first `n`.
    pub(crate) fn shadows_below(&self, n: usize) -> u64 {
        count_bits(&self.shadows, n)
    }

    /// The raw value of column `c` (`None`: NULL).
    pub(crate) fn value(&self, c: usize, i: usize) -> Option<u64> {
        let col = &self.columns[c];
        bit(&col.valid, i).then(|| col.values[i].load(Ordering::Relaxed))
    }
}

/// Append-only, set-once slots in fixed chunks (overflow strings, JSON values; the key log's
/// entries in `nexdb-lsm`): what a root holds. Readers read only indexes below the length
/// published with the root (the single writer sets a slot before it publishes a root covering
/// it, so the publication's release orders the slot).
pub struct Arena<T> {
    chunks: Arc<[Arc<[SetOnce<T>]>]>,
    chunk_entries: usize,
}

impl<T> Clone for Arena<T> {
    fn clone(&self) -> Self {
        Self {
            chunks: self.chunks.clone(),
            chunk_entries: self.chunk_entries,
        }
    }
}

impl<T: Clone> Arena<T> {
    /// The value at `i`.
    ///
    /// # Panics
    ///
    /// Panics if the slot is not set: the root covering `i` was published before it was
    /// written, an engine bug (memory stays safe).
    pub fn get(&self, i: usize) -> T {
        let slot = self.chunks[i / self.chunk_entries][i % self.chunk_entries].get();
        debug_assert!(slot.is_some(), "arena slot {i} set before its root");
        slot.expect("arena slot set before the root that covers it")
    }

    /// `f` of the value at `i`, borrowed (no clone).
    ///
    /// # Panics
    ///
    /// As [`Arena::get`].
    #[inline]
    pub fn with<R>(&self, i: usize, f: impl FnOnce(&T) -> R) -> R {
        self.chunks[i / self.chunk_entries][i % self.chunk_entries]
            .with(|slot| f(slot.expect("arena slot set before the root that covers it")))
    }

    /// `f` of each value at `start..end`, in order, borrowed (no clone; one chunk lookup per
    /// chunk, not per slot).
    ///
    /// # Panics
    ///
    /// As [`Arena::get`].
    #[inline]
    pub fn for_each_in(&self, start: usize, end: usize, mut f: impl FnMut(&T)) {
        let ce = self.chunk_entries;
        let mut i = start;
        while i < end {
            let (chunk, at) = (i / ce, i % ce);
            let n = (ce - at).min(end - i);
            for slot in &self.chunks[chunk][at..at + n] {
                slot.with(|v| f(v.expect("arena slot set before the root that covers it")));
            }
            i += n;
        }
    }

    /// Slots per chunk.
    pub fn chunk_entries(&self) -> usize {
        self.chunk_entries
    }

    /// Chunks allocated (heap accounting: each holds `chunk_entries` slots).
    pub fn chunks(&self) -> usize {
        self.chunks.len()
    }
}

/// The writer side of an [`Arena`] (single writer).
pub struct ArenaWriter<T> {
    arena: Arena<T>,
    len: usize,
}

impl<T: Clone> ArenaWriter<T> {
    /// An empty arena of chunks of `chunk_entries` slots.
    ///
    /// # Panics
    ///
    /// Panics if `chunk_entries` is 0.
    pub fn new(chunk_entries: usize) -> Self {
        assert!(chunk_entries > 0, "chunks hold at least one slot");
        Self {
            arena: Arena {
                chunks: Arc::new([]),
                chunk_entries,
            },
            len: 0,
        }
    }

    /// Appends `value`; returns its index. Readers see it once a root taken after this call
    /// (with [`ArenaWriter::arena`] and [`ArenaWriter::len`]) is published.
    pub fn push(&mut self, value: T) -> usize {
        let ce = self.arena.chunk_entries;
        if self.len.is_multiple_of(ce) {
            let chunk: Arc<[SetOnce<T>]> = (0..ce).map(|_| SetOnce::new()).collect();
            let chunks = self.arena.chunks.iter().cloned().chain([chunk]).collect();
            self.arena.chunks = chunks;
        }
        self.arena.chunks[self.len / ce][self.len % ce].set(value);
        self.len += 1;
        self.len - 1
    }

    /// The arena (cheap: `Arc` clones), to publish with [`ArenaWriter::len`].
    pub fn arena(&self) -> Arena<T> {
        self.arena.clone()
    }

    /// Slots written.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no slot was written.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// What tail seals did (the commit-section work of the writer; Phase 11 spec, lock-hold
/// invariant: `max_seal`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SealStats {
    /// Tails sealed into runs.
    pub seals: u64,
    /// Most entries sorted by one seal.
    pub max_sorted: usize,
}

/// The single writer of one generation of the delta log (lives in the commit section once
/// attached; private during a build).
pub struct DeltaWriter {
    generation: u64,
    segment: Arc<Segment>,
    types: Vec<DataType>,
    /// Per column, the segment dictionary of a `Text` column.
    dicts: Vec<Option<Arc<[Arc<str>]>>>,
    chunk_entries: usize,
    tail_bound: usize,
    chunks: Arc<[Arc<Chunk>]>,
    len: usize,
    /// Entries `[sealed, len)`, unsorted.
    tail: Vec<RunEntry>,
    runs: Arc<[Arc<SortedRun>]>,
    text: ArenaWriter<Arc<str>>,
    /// Overflow strings interned: arena index.
    text_codes: HashMap<Arc<str>, u64>,
    json: ArenaWriter<Json>,
    /// Bytes of the overflow strings and JSON texts stored (heap accounting).
    value_bytes: usize,
    /// Rows with an entry in this generation (published with the root).
    rows: RowSet,
    /// Per full chunk, the cumulative number of shadowing entries (leading 0).
    shadow_prefix: Arc<[u64]>,
    /// Shadowing entries in the chunk being filled.
    shadows_open: u64,
    last_ts: Timestamp,
    seals: SealStats,
    /// Raw values of the entry being appended.
    scratch: Vec<Option<u64>>,
}

impl DeltaWriter {
    /// An empty generation over `segment`.
    ///
    /// # Panics
    ///
    /// Panics if `chunk_entries` or `tail_bound` is 0.
    pub fn new(
        segment: Arc<Segment>,
        generation: u64,
        chunk_entries: usize,
        tail_bound: usize,
    ) -> Self {
        assert!(chunk_entries > 0, "chunks hold at least one entry");
        assert!(tail_bound > 0, "the tail holds at least one entry");
        let types = segment.types().to_vec();
        let dicts = (0..types.len())
            .map(|c| segment.dictionary(c).cloned())
            .collect();
        Self {
            generation,
            segment,
            types,
            dicts,
            chunk_entries,
            tail_bound,
            chunks: Arc::new([]),
            len: 0,
            tail: Vec::new(),
            runs: Arc::new([]),
            text: ArenaWriter::new(chunk_entries),
            text_codes: HashMap::new(),
            json: ArenaWriter::new(chunk_entries),
            value_bytes: 0,
            rows: RowSet::default(),
            shadow_prefix: Arc::new([0]),
            shadows_open: 0,
            last_ts: Timestamp::ZERO,
            seals: SealStats::default(),
            scratch: Vec::new(),
        }
    }

    /// Appends one version (`None`: tombstone) with `ts ≥` every earlier entry's ts (log
    /// order = commit order; at most one entry per row and timestamp). Invisible until a
    /// [`DeltaWriter::root`] taken after it is published. Seals the tail into a run whenever
    /// it reaches `tail_bound` entries (sort ≤ `tail_bound`; counted in [`SealStats`]).
    ///
    /// # Panics
    ///
    /// Panics if a value does not fit its column, the entry
    /// space (`u32`) is exhausted, or (debug) `ts` is below the previous entry's.
    pub fn append(&mut self, row: RowId, ts: Timestamp, values: Option<&[Value]>) {
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        if let Some(values) = values {
            assert_eq!(values.len(), self.types.len(), "one value per column");
            for (c, v) in values.iter().enumerate() {
                let raw = self.encode(c, v);
                scratch.push(raw);
            }
        }
        self.push(row.sequence, ts, values.is_some(), &scratch);
        self.scratch = scratch;
    }

    /// Appends entry `i` of `from` (any generation over any segment with the same column
    /// types), re-encoding text against this generation's dictionary and arenas.
    pub(crate) fn copy_entry(&mut self, from: &DeltaRoot, i: usize) {
        let (row, ts) = from.entry(i);
        let put = from.put(i);
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        if put {
            for c in 0..self.types.len() {
                let raw = from.raw(c, i).map(|raw| match self.types[c].physical() {
                    PhysicalType::Text => {
                        let s = from.text(c, raw);
                        self.text_code(c, &s)
                    }
                    PhysicalType::Json => {
                        let j = from.json_value(raw);
                        self.value_bytes += j.as_str().len();
                        self.json.push(j) as u64
                    }
                    PhysicalType::I64 | PhysicalType::F64 | PhysicalType::Bool => raw,
                });
                scratch.push(raw);
            }
        }
        self.push(row, Timestamp::new(ts), put, &scratch);
        self.scratch = scratch;
    }

    /// The raw value of `v` in column `c` (the physical value: the integer of every `I64`
    /// type, ADR 0026).
    fn encode(&mut self, c: usize, v: &Value) -> Option<u64> {
        let t = self.types[c];
        debug_assert!(*v == Value::Null || t.admits(v), "{v:?} in a {t:?} column");
        match (t.physical(), v.physical()) {
            (_, Physical::Null) => None,
            // Two's complement: the reader casts back.
            (PhysicalType::I64, Physical::I64(x)) => Some(x as u64),
            (PhysicalType::F64, Physical::F64(x)) => Some(x.get().to_bits()),
            (PhysicalType::Bool, Physical::Bool(x)) => Some(u64::from(x)),
            (PhysicalType::Text, Physical::Text(_)) => {
                let Value::Text(s) = v else {
                    unreachable!("physical text is a text value")
                };
                Some(self.text_code(c, s))
            }
            (PhysicalType::Json, Physical::Json(j)) => {
                self.value_bytes += j.as_str().len();
                Some(self.json.push(j.clone()) as u64)
            }
            (t, v) => panic!("{v:?} does not fit column {c} of type {t:?}"),
        }
    }

    /// The code of `s` in `Text` column `c`: its segment code, else the dictionary's length
    /// plus its overflow index (interned once per generation).
    fn text_code(&mut self, c: usize, s: &Arc<str>) -> u64 {
        let dict = self.dicts[c].as_deref().unwrap_or(&[]);
        if let Ok(code) = dict.binary_search(s) {
            return code as u64;
        }
        let base = dict.len() as u64;
        let index = match self.text_codes.get(s) {
            Some(i) => *i,
            None => {
                self.value_bytes += s.len();
                let i = self.text.push(s.clone()) as u64;
                self.text_codes.insert(s.clone(), i);
                i
            }
        };
        base + index
    }

    fn push(&mut self, row: u64, ts: Timestamp, put: bool, values: &[Option<u64>]) {
        debug_assert!(ts >= self.last_ts, "log order is commit order");
        self.last_ts = ts;
        let index = u32::try_from(self.len).expect("log entries fit in u32");
        let ce = self.chunk_entries;
        let (c, i) = (self.len / ce, self.len % ce);
        if i == 0 {
            let chunk = Arc::new(Chunk::new(ce, self.types.len()));
            self.chunks = self.chunks.iter().cloned().chain([chunk]).collect();
        }
        let chunk = &self.chunks[c];
        chunk.row[i].store(row, Ordering::Relaxed);
        chunk.ts[i].store(ts.get(), Ordering::Relaxed);
        if put {
            set_bit(&chunk.put, i);
            for (col, raw) in chunk.columns.iter().zip(values) {
                if let Some(raw) = raw {
                    col.values[i].store(*raw, Ordering::Relaxed);
                    set_bit(&col.valid, i);
                }
            }
        }
        // Before the root covering this entry is published (`RowSet` publication rule).
        if !self.rows.insert(row) {
            set_bit(&chunk.shadows, i);
            self.shadows_open += 1;
        }
        self.len += 1;
        self.tail.push((row, ts.get(), index));
        if self.len.is_multiple_of(ce) {
            let total = self.shadow_prefix.last().copied().unwrap_or(0) + self.shadows_open;
            self.shadow_prefix = self.shadow_prefix.iter().copied().chain([total]).collect();
            self.shadows_open = 0;
        }
        if self.tail.len() >= self.tail_bound {
            self.seal();
        }
    }

    /// Sorts the tail into a run of tier 0.
    fn seal(&mut self) {
        let mut entries = std::mem::take(&mut self.tail);
        entries.sort_unstable();
        self.seals.seals += 1;
        self.seals.max_sorted = self.seals.max_sorted.max(entries.len());
        let run = Arc::new(SortedRun::new(entries.into(), 0));
        self.runs = self.runs.iter().cloned().chain([run]).collect();
    }

    /// The root covering every entry appended so far; O(1) (`Arc` clones and lengths).
    pub fn root(&self) -> DeltaRoot {
        DeltaRoot {
            generation: self.generation,
            segment: self.segment.clone(),
            chunk_entries: self.chunk_entries,
            chunks: self.chunks.clone(),
            len: self.len,
            runs: self.runs.clone(),
            sealed: self.len - self.tail.len(),
            text: self.text.arena.clone(),
            text_len: self.text.len,
            json: self.json.arena.clone(),
            json_len: self.json.len,
            shadow_prefix: self.shadow_prefix.clone(),
            rows: self.rows.clone(),
            value_bytes: self.value_bytes,
        }
    }

    /// Entries appended.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no entry was appended.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The generation this writer appends to.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The segment of this generation.
    pub fn segment(&self) -> &Arc<Segment> {
        &self.segment
    }

    /// Entries per chunk.
    pub fn chunk_entries(&self) -> usize {
        self.chunk_entries
    }

    /// The tail length that triggers a seal.
    pub fn tail_bound(&self) -> usize {
        self.tail_bound
    }

    /// What the tail seals did so far.
    pub fn seal_stats(&self) -> SealStats {
        self.seals
    }

    /// Replaces the contiguous slice `merged.inputs` of the runs if it is still present
    /// (`Arc::ptr_eq`) and the generation matches; O(runs). Returns whether it installed.
    pub fn install_merged_run(&mut self, merged: MergedRun) -> bool {
        let n = merged.inputs.len();
        if merged.generation != self.generation || n == 0 {
            return false;
        }
        let Some(i) = self
            .runs
            .windows(n)
            .position(|w| w.iter().zip(&merged.inputs).all(|(a, b)| Arc::ptr_eq(a, b)))
        else {
            return false;
        };
        self.runs = self.runs[..i]
            .iter()
            .cloned()
            .chain([merged.run])
            .chain(self.runs[i + n..].iter().cloned())
            .collect();
        true
    }
}

/// The raw value of a `Float64` as a canonical float.
pub(crate) fn float_of(raw: u64) -> F64 {
    F64::new(f64::from_bits(raw))
}

#[cfg(all(test, not(loom)))]
mod arena_tests {
    use super::ArenaWriter;

    /// Phase 23 item 13b: `Arena::for_each_in` and `Arena::with` see what `Arena::get` sees,
    /// across chunk boundaries and for empty ranges.
    #[test]
    fn borrowed_reads_equal_get() {
        let mut w = ArenaWriter::new(4);
        for v in 0..11u64 {
            w.push(v * 10);
        }
        let a = w.arena();
        for (start, end) in [(0, 11), (3, 9), (4, 8), (5, 5), (10, 11), (0, 0)] {
            let mut seen = Vec::new();
            a.for_each_in(start, end, |v| seen.push(*v));
            let want: Vec<u64> = (start..end).map(|i| a.get(i)).collect();
            assert_eq!(seen, want, "{start}..{end}");
        }
        assert!((0..11).all(|i| a.with(i, |v| *v) == a.get(i)));
    }
}
