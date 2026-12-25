//! The key log: the key tree's memtable, applying the delta log's single-writer discipline
//! (ADR-0016) to byte keys.
//!
//! Entries `(key, ts, owner)` (owner a `RowId.sequence`, or [`TOMBSTONE`]) live in an
//! append-only set-once [`Arena`] in log order (= commit order). The single writer sets an
//! entry's slot before it publishes a [`KeyLogRoot`] covering it; readers read only the entries
//! below the root's length, so the release of the root cell that publishes the root orders every
//! slot a reader reads. The tail of unsorted entries is sealed into a [`KeyRun`] sorted by
//! `(key ascending, ts descending)` whenever it reaches `tail_bound` entries, and runs merge in
//! tiers with the delta log's [`RunMergePolicy`] (computed outside every lock, installed by the
//! writer in O(runs)).
//!
//! **One commit can hold a tombstone and a put of one key at one timestamp** (a transaction
//! deletes the row owning a key and inserts another row with that key). The put wins: it is the
//! key's state after the commit, and no snapshot sees the state between the two. Two puts of one
//! key at one timestamp cannot happen (uniqueness). Seals, merges and reads resolve such pairs,
//! also when a seal split them across sources.

use std::cmp::{Ordering, Reverse};
use std::collections::VecDeque;
use std::ops::Bound;
use std::sync::Arc;

use crate::memtable::{Arena, ArenaWriter, RunMergePolicy, SealStats};
use rizzdb_core::Timestamp;

/// The owner value of a tombstone.
pub const TOMBSTONE: u64 = u64::MAX;

/// One key-log entry: `(key, ts, owner | TOMBSTONE)`.
pub type KeyEntry = (Arc<[u8]>, u64, u64);

/// Entry order: key ascending, ts descending, a put before a tombstone at one `(key, ts)`.
fn entry_order(a: &KeyEntry, b: &KeyEntry) -> Ordering {
    a.0.cmp(&b.0)
        .then(b.1.cmp(&a.1))
        .then((a.2 == TOMBSTONE).cmp(&(b.2 == TOMBSTONE)))
}

/// Sorts `entries` in entry order and keeps one entry per `(key, ts)` (the put, if any).
fn sort_resolved(mut entries: Vec<KeyEntry>) -> Vec<KeyEntry> {
    entries.sort_unstable_by(entry_order);
    entries.dedup_by(|later, first| first.0 == later.0 && first.1 == later.1);
    entries
}

fn owner_of(owner: u64) -> Option<u64> {
    (owner != TOMBSTONE).then_some(owner)
}

/// The entries of a contiguous slice of the log, sorted in entry order, one per `(key, ts)`.
#[derive(Debug)]
pub struct KeyRun {
    entries: Box<[KeyEntry]>,
    /// 0 for a sealed tail; a merge of `F` runs of tier `t` has tier `t + 1`.
    tier: u32,
}

impl KeyRun {
    fn new(entries: Vec<KeyEntry>, tier: u32) -> Self {
        let entries = sort_resolved(entries);
        Self {
            entries: entries.into(),
            tier,
        }
    }

    /// Entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the run is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The tier.
    pub fn tier(&self) -> u32 {
        self.tier
    }

    /// The newest entry of `key` with `ts ≤ at`.
    fn newest(&self, key: &[u8], at: u64) -> Option<&KeyEntry> {
        let first = self.entries.first()?;
        let last = self.entries.last()?;
        if key < &*first.0 || key > &*last.0 {
            return None;
        }
        let p = self
            .entries
            .partition_point(|e| (&*e.0, Reverse(e.1)) < (key, Reverse(at)));
        self.entries.get(p).filter(|e| &*e.0 == key)
    }

    /// The position of the first entry with a key in `from`'s range.
    fn start(&self, from: Bound<&[u8]>) -> usize {
        start_of(&self.entries, from)
    }
}

fn start_of(entries: &[KeyEntry], from: Bound<&[u8]>) -> usize {
    match from {
        Bound::Unbounded => 0,
        Bound::Included(k) => entries.partition_point(|e| &*e.0 < k),
        Bound::Excluded(k) => entries.partition_point(|e| &*e.0 <= k),
    }
}

/// A key-run merge computed outside every lock, to install with
/// [`KeyLogWriter::install_merged_run`].
#[derive(Debug)]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct MergedKeyRun {
    inputs: Vec<Arc<KeyRun>>,
    run: Arc<KeyRun>,
}

impl MergedKeyRun {
    /// Runs the install replaces.
    pub fn inputs(&self) -> usize {
        self.inputs.len()
    }

    /// Entries of the merged run.
    pub fn len(&self) -> usize {
        self.run.len()
    }

    /// Whether the merged run is empty.
    pub fn is_empty(&self) -> bool {
        self.run.is_empty()
    }

    /// The merged run's tier.
    pub fn tier(&self) -> u32 {
        self.run.tier
    }
}

/// The single writer of a key log (the commit section, under the authority's writer mutex).
pub struct KeyLogWriter {
    log: ArenaWriter<KeyEntry>,
    tail_bound: usize,
    /// Entries `[sealed, len)` are the unsorted tail.
    sealed: usize,
    runs: Arc<[Arc<KeyRun>]>,
    last_ts: u64,
    key_bytes: usize,
    seals: SealStats,
    min_key: Option<Arc<[u8]>>,
    max_key: Option<Arc<[u8]>>,
}

impl KeyLogWriter {
    /// An empty key log with arena chunks of `chunk_entries` slots, sealing its tail at
    /// `tail_bound` entries.
    ///
    /// # Panics
    ///
    /// Panics if `chunk_entries` or `tail_bound` is 0.
    pub fn new(chunk_entries: usize, tail_bound: usize) -> Self {
        assert!(tail_bound > 0, "the tail holds at least one entry");
        Self {
            log: ArenaWriter::new(chunk_entries),
            tail_bound,
            sealed: 0,
            runs: Arc::new([]),
            last_ts: 0,
            key_bytes: 0,
            seals: SealStats::default(),
            min_key: None,
            max_key: None,
        }
    }

    /// Appends `(key, ts, owner)` (`owner` `None`: a tombstone) with `ts ≥` every earlier
    /// entry's (log order = commit order). Invisible until a [`KeyLogWriter::root`] taken after
    /// it is published. Seals the tail into a run whenever it reaches `tail_bound` entries (a
    /// sort of ≤ `tail_bound`, counted in [`SealStats`]).
    ///
    /// # Panics
    ///
    /// Panics if `owner` is [`TOMBSTONE`]'s value, or (debug) `ts` is below the previous entry's.
    pub fn append(&mut self, key: Arc<[u8]>, ts: Timestamp, owner: Option<u64>) {
        assert_ne!(owner, Some(TOMBSTONE), "u64::MAX is the tombstone");
        debug_assert!(ts.get() >= self.last_ts, "log order is commit order");
        self.last_ts = ts.get();
        self.key_bytes += key.len();
        if self.min_key.as_deref().is_none_or(|m| &*key < m) {
            self.min_key = Some(Arc::clone(&key));
        }
        if self.max_key.as_deref().is_none_or(|m| &*key > m) {
            self.max_key = Some(Arc::clone(&key));
        }
        self.log.push((key, ts.get(), owner.unwrap_or(TOMBSTONE)));
        if self.log.len() - self.sealed >= self.tail_bound {
            self.seal();
        }
    }

    fn seal(&mut self) {
        let arena = self.log.arena();
        let tail: Vec<KeyEntry> = (self.sealed..self.log.len())
            .map(|i| arena.get(i))
            .collect();
        self.seals.seals += 1;
        self.seals.max_sorted = self.seals.max_sorted.max(tail.len());
        self.sealed = self.log.len();
        let run = Arc::new(KeyRun::new(tail, 0));
        self.runs = self.runs.iter().cloned().chain([run]).collect();
    }

    /// The root covering every entry appended so far; O(1).
    pub fn root(&self) -> KeyLogRoot {
        KeyLogRoot {
            log: self.log.arena(),
            len: self.log.len(),
            sealed: self.sealed,
            runs: self.runs.clone(),
            key_bytes: self.key_bytes,
            min_key: self.min_key.clone(),
            max_key: self.max_key.clone(),
        }
    }

    /// Entries appended.
    pub fn len(&self) -> usize {
        self.log.len()
    }

    /// Whether no entry was appended.
    pub fn is_empty(&self) -> bool {
        self.log.is_empty()
    }

    /// What the tail seals did so far.
    pub fn seal_stats(&self) -> SealStats {
        self.seals
    }

    /// Replaces the contiguous slice `merged.inputs` of the runs if it is still present
    /// (`Arc::ptr_eq`); O(runs). Returns whether it installed.
    pub fn install_merged_run(&mut self, merged: MergedKeyRun) -> bool {
        let n = merged.inputs.len();
        if n == 0 {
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

/// What a reader loads: an immutable view of the key log (`Arc` clones); never changes,
/// whatever the writer appends later.
#[derive(Clone)]
pub struct KeyLogRoot {
    log: Arena<KeyEntry>,
    len: usize,
    sealed: usize,
    runs: Arc<[Arc<KeyRun>]>,
    key_bytes: usize,
    min_key: Option<Arc<[u8]>>,
    max_key: Option<Arc<[u8]>>,
}

impl std::fmt::Debug for KeyLogRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyLogRoot")
            .field("len", &self.len)
            .field("sealed", &self.sealed)
            .field("runs", &self.runs.len())
            .finish_non_exhaustive()
    }
}

impl KeyLogRoot {
    /// The newest entry of `key` with `ts ≤ at`: `None` = no entry, `Some((t, None))` = a
    /// tombstone, `Some((t, Some(owner)))` = a put. One pass over the tail (at most
    /// `tail_bound` entries) and one binary search per run; a put wins over a tombstone at the
    /// same timestamp, in whichever sources they are.
    pub fn newest_at(&self, key: &[u8], at: Timestamp) -> Option<(Timestamp, Option<u64>)> {
        // O(1) out-of-range skip (e.g. monotonic bulk-load uniqueness probes).
        if self.len == 0
            || self.max_key.as_deref().is_some_and(|m| key > m)
            || self.min_key.as_deref().is_some_and(|m| key < m)
        {
            return None;
        }
        let at = at.get();
        let better = |best: &Option<(u64, u64)>, (ts, _): (u64, u64)| match best {
            None => true,
            Some((bts, bowner)) => ts > *bts || (ts == *bts && *bowner == TOMBSTONE),
        };
        let mut best: Option<(u64, u64)> = None;
        // Borrow each tail entry instead of cloning its `Arc` (avoiding an atomic increment and
        // decrement per entry), and reject on the first eight bytes before a full comparison.
        let head = key.first_chunk::<8>();
        self.log
            .for_each_in(self.sealed, self.len, |(k, ts, owner)| {
                if let (Some(a), Some(b)) = (k.first_chunk::<8>(), head)
                    && a != b
                {
                    return;
                }
                if **k == *key && *ts <= at && better(&best, (*ts, *owner)) {
                    best = Some((*ts, *owner));
                }
            });
        // Log order = commit order: if the tail already holds a visible PUT, no older run can
        // beat it (same-ts puts cannot happen, and a put beats a tombstone at the same ts).
        if let Some((ts, owner)) = best
            && owner != TOMBSTONE
        {
            return Some((Timestamp::new(ts), Some(owner)));
        }
        for run in self.runs.iter().rev() {
            if let Some((_, ts, owner)) = run.newest(key, at)
                && better(&best, (*ts, *owner))
            {
                best = Some((*ts, *owner));
                if *owner != TOMBSTONE {
                    break;
                }
            }
        }
        best.map(|(ts, owner)| (Timestamp::new(ts), owner_of(owner)))
    }

    /// Probes an ordered-index key log (`tuple ‖ seq_be_8 → seq`) for a live owner matching exact
    /// tuple `prefix` at `at` (ADR-0090). `dead_seqs` carries `RowId` sequences already decided
    /// as tombstones in newer sources and is updated with any tombstones decided here so older
    /// sources skip them. Zero-allocation in the common case (no tombstones and ≤ 1 matching key
    /// in the unsealed tail).
    pub fn probe_prefix(
        &self,
        prefix: &[u8],
        at: Timestamp,
        dead_seqs: &mut Vec<u64>,
    ) -> Option<u64> {
        if self.len == 0
            || self.max_key.as_deref().is_some_and(|m| m < prefix)
            || self
                .min_key
                .as_deref()
                .is_some_and(|m| m > prefix && !m.starts_with(prefix))
        {
            return None;
        }
        let at = at.get();
        let target_len = prefix.len() + 8;
        let head = prefix.first_chunk::<8>();
        let better = |(bts, bowner): (u64, u64), (ts, _): (u64, u64)| {
            ts > bts || (ts == bts && bowner == TOMBSTONE)
        };
        let mut first: Option<(u64, u64, u64)> = None;
        let mut extra: Vec<(u64, u64, u64)> = Vec::new();
        if self.sealed < self.len {
            let mut record = |k: &[u8], ts: u64, owner: u64| {
                let seq = u64::from_be_bytes(k[prefix.len()..].try_into().expect("8 bytes"));
                if !dead_seqs.is_empty() && dead_seqs.contains(&seq) {
                    return;
                }
                match &mut first {
                    None => first = Some((seq, ts, owner)),
                    Some(slot) if slot.0 == seq => {
                        if better((slot.1, slot.2), (ts, owner)) {
                            slot.1 = ts;
                            slot.2 = owner;
                        }
                    }
                    Some(_) => {
                        if let Some(slot) = extra.iter_mut().find(|e| e.0 == seq) {
                            if better((slot.1, slot.2), (ts, owner)) {
                                slot.1 = ts;
                                slot.2 = owner;
                            }
                        } else {
                            extra.push((seq, ts, owner));
                        }
                    }
                }
            };
            if let Some(head) = head {
                let rest = &prefix[8..];
                self.log
                    .for_each_in(self.sealed, self.len, |(k, ts, owner)| {
                        // Reject non-matching entries on the first 8 bytes before loading `ts` or
                        // checking the remainder of the key.
                        if k.first_chunk::<8>() != Some(head) {
                            return;
                        }
                        if k.len() != target_len || *ts > at || &k[8..prefix.len()] != rest {
                            return;
                        }
                        record(k, *ts, *owner);
                    });
            } else {
                self.log
                    .for_each_in(self.sealed, self.len, |(k, ts, owner)| {
                        if k.len() != target_len || !k.starts_with(prefix) || *ts > at {
                            return;
                        }
                        record(k, *ts, *owner);
                    });
            }
        }
        for (seq, _, owner) in first.into_iter().chain(extra) {
            if owner != TOMBSTONE {
                return Some(owner);
            }
            dead_seqs.push(seq);
        }
        for run in self.runs.iter().rev() {
            let (Some(lo), Some(hi)) = (run.entries.first(), run.entries.last()) else {
                continue;
            };
            if &*hi.0 < prefix || (&*lo.0 > prefix && !lo.0.starts_with(prefix)) {
                continue;
            }
            let p = run.start(Bound::Included(prefix));
            for (k, ts, owner) in &run.entries[p..] {
                if !k.starts_with(prefix) {
                    break;
                }
                if k.len() != target_len || *ts > at {
                    continue;
                }
                let seq = u64::from_be_bytes(k[prefix.len()..].try_into().expect("8 bytes"));
                if dead_seqs.contains(&seq) {
                    continue;
                }
                if *owner != TOMBSTONE {
                    return Some(*owner);
                }
                dead_seqs.push(seq);
            }
        }
        None
    }

    /// The entries of keys in `from`'s range (`Included(k)`: keys `≥ k`; `Excluded(k)`: keys
    /// `> k`) in entry order, one per `(key, ts)`: a merge of the runs and a sorted copy of the
    /// tail.
    pub fn cursor(&self, from: Bound<&[u8]>) -> KeyLogCursor {
        self.cursor_bounded(from, Bound::Unbounded)
    }

    /// Like [`KeyLogRoot::cursor`], but skips unsealed tail entries outside `[from, upper]`
    /// before cloning or sorting (avoids cloning/sorting the whole tail on short range scans).
    pub fn cursor_bounded(&self, from: Bound<&[u8]>, upper: Bound<&[u8]>) -> KeyLogCursor {
        let mut tail_entries = Vec::new();
        if self.sealed < self.len {
            self.log
                .for_each_in(self.sealed, self.len, |(k, ts, owner)| {
                    let above_lo = match from {
                        Bound::Included(lo) => &**k >= lo,
                        Bound::Excluded(lo) => &**k > lo,
                        Bound::Unbounded => true,
                    };
                    if !above_lo {
                        return;
                    }
                    let below_hi = match upper {
                        Bound::Included(hi) => &**k <= hi,
                        Bound::Excluded(hi) => &**k < hi,
                        Bound::Unbounded => true,
                    };
                    if below_hi {
                        tail_entries.push((Arc::clone(k), *ts, *owner));
                    }
                });
        }
        let tail = sort_resolved(tail_entries);
        let mut pos: Vec<usize> = self.runs.iter().map(|r| r.start(from)).collect();
        pos.push(0);
        KeyLogCursor {
            runs: self.runs.clone(),
            tail: tail.into(),
            pos,
            pending: VecDeque::new(),
        }
    }

    /// A reverse cursor over entries in `[from, upper]`, yielding keys in descending key order
    /// (and within each key, newest timestamp first).
    pub fn cursor_rev(&self, from: Bound<&[u8]>, upper: Bound<&[u8]>) -> KeyLogRevCursor {
        let mut tail_entries = Vec::new();
        if self.sealed < self.len {
            self.log
                .for_each_in(self.sealed, self.len, |(k, ts, owner)| {
                    let above_lo = match from {
                        Bound::Included(lo) => &**k >= lo,
                        Bound::Excluded(lo) => &**k > lo,
                        Bound::Unbounded => true,
                    };
                    if !above_lo {
                        return;
                    }
                    let below_hi = match upper {
                        Bound::Included(hi) => &**k <= hi,
                        Bound::Excluded(hi) => &**k < hi,
                        Bound::Unbounded => true,
                    };
                    if below_hi {
                        tail_entries.push((Arc::clone(k), *ts, *owner));
                    }
                });
        }
        let tail = sort_resolved(tail_entries);
        let mut end: Vec<usize> = self
            .runs
            .iter()
            .map(|r| match upper {
                Bound::Unbounded => r.entries.len(),
                Bound::Included(hi) => r.entries.partition_point(|e| &*e.0 <= hi),
                Bound::Excluded(hi) => r.entries.partition_point(|e| &*e.0 < hi),
            })
            .collect();
        end.push(tail.len());
        KeyLogRevCursor {
            runs: self.runs.clone(),
            tail: tail.into(),
            end,
            pending: VecDeque::new(),
        }
    }

    /// Entries published (`key_count` and `version_count` statistics).
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the log is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Entries not yet sealed into a run.
    pub fn tail_len(&self) -> usize {
        self.len - self.sealed
    }

    /// Tiers of the runs, in log order.
    pub fn run_tiers(&self) -> Vec<u32> {
        self.runs.iter().map(|r| r.tier).collect()
    }

    /// The next merge of the tiered policy, if any: the first `fan_in` adjacent runs of one
    /// tier, merged (outside every lock, O(entries merged)).
    ///
    /// # Panics
    ///
    /// Panics if `policy.fan_in < 2`.
    pub fn merge_runs(&self, policy: RunMergePolicy) -> Option<MergedKeyRun> {
        let f = policy.fan_in;
        assert!(f >= 2, "a run merge has at least two inputs");
        let i = self
            .runs
            .windows(f)
            .position(|w| w.iter().all(|r| r.tier == w[0].tier))?;
        let inputs: Vec<Arc<KeyRun>> = self.runs[i..i + f].to_vec();
        let entries = inputs
            .iter()
            .flat_map(|r| r.entries.iter().cloned())
            .collect();
        let run = Arc::new(KeyRun::new(entries, inputs[0].tier + 1));
        Some(MergedKeyRun { inputs, run })
    }

    /// Heap bytes (counted against the write buffer): the arena's slots and chunk-pointer slice,
    /// the keys (with their `Arc` headers), and the runs' headers and entries. An estimate from
    /// slot sizes, O(runs).
    pub fn heap_bytes(&self) -> usize {
        let slot = std::mem::size_of::<crate::memtable::SetOnce<KeyEntry>>();
        let chunk_ptr = std::mem::size_of::<Arc<[crate::memtable::SetOnce<KeyEntry>]>>();
        let entry = std::mem::size_of::<KeyEntry>();
        let run_hdr = 16 + std::mem::size_of::<KeyRun>() + std::mem::size_of::<Arc<KeyRun>>();
        let run_entries: usize = self.runs.iter().map(|r| r.len()).sum();
        self.log.chunks() * (self.log.chunk_entries() * slot + chunk_ptr)
            + self.key_bytes
            + 16 * self.len
            + self.runs.len() * run_hdr
            + run_entries * entry
    }
}

/// A cursor over a key log root's entries in entry order (see [`KeyLogRoot::cursor`]),
/// yielding `(key, ts, owner)` with `owner` `None` for a tombstone.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct KeyLogCursor {
    runs: Arc<[Arc<KeyRun>]>,
    tail: Box<[KeyEntry]>,
    /// Per source (the runs, then the tail), the position of its next entry.
    pos: Vec<usize>,
    /// The current key's entries, newest first.
    pending: VecDeque<KeyEntry>,
}

impl std::fmt::Debug for KeyLogCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyLogCursor")
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl KeyLogCursor {
    fn source(&self, s: usize) -> &[KeyEntry] {
        match self.runs.get(s) {
            Some(r) => &r.entries,
            None => &self.tail,
        }
    }

    /// Returns the index of a source whose next entry has the smallest key, or `None` at EOF.
    fn min_source(&self) -> Option<usize> {
        let mut best: Option<(usize, &[u8])> = None;
        for s in 0..self.pos.len() {
            let Some(e) = self.source(s).get(self.pos[s]) else {
                continue;
            };
            let k = &*e.0;
            if best.is_none_or(|(_, bk)| k < bk) {
                best = Some((s, k));
            }
        }
        best.map(|(s, _)| s)
    }

    /// Gathers the next key's entries into `pending`; false at the end.
    fn fill(&mut self) -> bool {
        if !self.pending.is_empty() {
            return true;
        }
        let Some(min_s) = self.min_source() else {
            return false;
        };
        let key = Arc::clone(&self.source(min_s)[self.pos[min_s]].0);
        let mut entries = Vec::new();
        for s in 0..self.pos.len() {
            let src = self.source(s);
            let from = self.pos[s];
            let n = src[from..].iter().take_while(|e| e.0 == key).count();
            entries.extend(src[from..from + n].iter().cloned());
            self.pos[s] = from + n;
        }
        self.pending.extend(sort_resolved(entries));
        true
    }
}

impl Iterator for KeyLogCursor {
    type Item = (Arc<[u8]>, Timestamp, Option<u64>);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some((key, ts, owner)) = self.pending.pop_front() {
            return Some((key, Timestamp::new(ts), owner_of(owner)));
        }
        let min_s = self.min_source()?;
        let pos_min = self.pos[min_s];
        let min_src = self.source(min_s);
        let min_key: &[u8] = &min_src[pos_min].0;
        // Fast path: the minimum key has a single entry in `min_s` and appears in no other
        // source. Avoids Vec allocation, sort_resolved, and VecDeque push/pop.
        let single_in_min = min_src
            .get(pos_min + 1)
            .is_none_or(|next| &*next.0 != min_key);
        let in_other = (0..self.pos.len()).any(|s| {
            s != min_s
                && self
                    .source(s)
                    .get(self.pos[s])
                    .is_some_and(|e| &*e.0 == min_key)
        });
        if single_in_min && !in_other {
            let e = &self.source(min_s)[pos_min];
            let out = (Arc::clone(&e.0), Timestamp::new(e.1), owner_of(e.2));
            self.pos[min_s] = pos_min + 1;
            return Some(out);
        }
        if !self.fill() {
            return None;
        }
        let (key, ts, owner) = self.pending.pop_front()?;
        Some((key, Timestamp::new(ts), owner_of(owner)))
    }
}

/// Reverse cursor over a [`KeyLogRoot`], yielding `(key, ts, owner)` in `(key DESC, ts DESC)`
/// order.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct KeyLogRevCursor {
    runs: Arc<[Arc<KeyRun>]>,
    tail: Box<[KeyEntry]>,
    /// Per source (the runs, then the tail), the exclusive end index (`0` = exhausted).
    end: Vec<usize>,
    /// The current key's entries, newest first.
    pending: VecDeque<KeyEntry>,
}

impl std::fmt::Debug for KeyLogRevCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyLogRevCursor")
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

impl KeyLogRevCursor {
    fn source(&self, s: usize) -> &[KeyEntry] {
        match self.runs.get(s) {
            Some(r) => &r.entries,
            None => &self.tail,
        }
    }

    fn max_source(&self) -> Option<usize> {
        let mut best: Option<(usize, &[u8])> = None;
        for s in 0..self.end.len() {
            let e_idx = self.end[s];
            if e_idx == 0 {
                continue;
            }
            let k = &*self.source(s)[e_idx - 1].0;
            if best.is_none_or(|(_, bk)| k > bk) {
                best = Some((s, k));
            }
        }
        best.map(|(s, _)| s)
    }

    fn fill(&mut self) -> bool {
        if !self.pending.is_empty() {
            return true;
        }
        let Some(max_s) = self.max_source() else {
            return false;
        };
        let key = Arc::clone(&self.source(max_s)[self.end[max_s] - 1].0);
        let mut entries = Vec::new();
        for s in 0..self.end.len() {
            let src = self.source(s);
            let mut end = self.end[s];
            let orig = end;
            while end > 0 && src[end - 1].0 == key {
                end -= 1;
            }
            if end < orig {
                entries.extend(src[end..orig].iter().cloned());
                self.end[s] = end;
            }
        }
        self.pending.extend(sort_resolved(entries));
        true
    }
}

impl Iterator for KeyLogRevCursor {
    type Item = (Arc<[u8]>, Timestamp, Option<u64>);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some((key, ts, owner)) = self.pending.pop_front() {
            return Some((key, Timestamp::new(ts), owner_of(owner)));
        }
        let max_s = self.max_source()?;
        let last_idx = self.end[max_s] - 1;
        let max_src = self.source(max_s);
        let max_key: &[u8] = &max_src[last_idx].0;
        let single_in_max = last_idx == 0 || &*max_src[last_idx - 1].0 != max_key;
        let in_other = (0..self.end.len()).any(|s| {
            s != max_s && self.end[s] > 0 && &*self.source(s)[self.end[s] - 1].0 == max_key
        });
        if single_in_max && !in_other {
            let e = &self.source(max_s)[last_idx];
            let out = (Arc::clone(&e.0), Timestamp::new(e.1), owner_of(e.2));
            self.end[max_s] = last_idx;
            return Some(out);
        }
        if !self.fill() {
            return None;
        }
        let (key, ts, owner) = self.pending.pop_front()?;
        Some((key, Timestamp::new(ts), owner_of(owner)))
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;

    /// The model: per `(key, ts)` the resolved state (put wins).
    type Model = BTreeMap<(Vec<u8>, Reverse<u64>), Option<u64>>;

    fn apply(model: &mut Model, key: &[u8], ts: u64, owner: Option<u64>) {
        let slot = model.entry((key.to_vec(), Reverse(ts))).or_insert(owner);
        if owner.is_some() {
            *slot = owner;
        }
    }

    fn check(root: &KeyLogRoot, model: &Model, last: u64) -> Result<(), TestCaseError> {
        let keys: Vec<Vec<u8>> = ["", "a", "ab", "b", "ba", "c", "d"]
            .iter()
            .map(|k| k.as_bytes().to_vec())
            .collect();
        for k in &keys {
            for at in 0..=last + 1 {
                let expected = model
                    .range((k.clone(), Reverse(at))..)
                    .next()
                    .filter(|((mk, _), _)| mk == k)
                    .map(|((_, t), o)| (Timestamp::new(t.0), *o));
                prop_assert_eq!(
                    root.newest_at(k, Timestamp::new(at)),
                    expected,
                    "{:?} at {}",
                    k,
                    at
                );
            }
        }
        let all: Vec<(Vec<u8>, Timestamp, Option<u64>)> = model
            .iter()
            .map(|((k, t), o)| (k.clone(), Timestamp::new(t.0), *o))
            .collect();
        let got = |from: Bound<&[u8]>| -> Vec<(Vec<u8>, Timestamp, Option<u64>)> {
            root.cursor(from)
                .map(|(k, t, o)| (k.to_vec(), t, o))
                .collect()
        };
        prop_assert_eq!(got(Bound::Unbounded), all.clone());
        for k in &keys {
            let incl: Vec<_> = all.iter().filter(|e| e.0 >= *k).cloned().collect();
            let excl: Vec<_> = all.iter().filter(|e| e.0 > *k).cloned().collect();
            prop_assert_eq!(got(Bound::Included(k)), incl);
            prop_assert_eq!(got(Bound::Excluded(k)), excl);
        }
        Ok(())
    }

    /// One commit: puts and tombstones of distinct keys, and delete-then-insert pairs of one
    /// key (appended in either order).
    fn commits() -> impl Strategy<Value = Vec<Vec<(String, Option<u64>, bool)>>> {
        prop::collection::vec(
            prop::collection::vec(
                ("[a-c]{0,2}", prop::option::of(0u64..1_000), any::<bool>()),
                0..5,
            ),
            0..30,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, ..rizzdb_seed::proptest_config() })]

        /// The key log answers `newest_at` and cursors like a `BTreeMap` model, on random
        /// histories with seals and tiered merges at random points (installed at once, later,
        /// or never), from the final root and from roots loaded earlier.
        #[test]
        fn key_log_equals_the_model(
            chunk_entries in 1usize..=8,
            tail_bound in 1usize..=8,
            fan_in in 2usize..=4,
            commits in commits(),
            steps in prop::collection::vec(0u8..6, 30),
        ) {
            let mut w = KeyLogWriter::new(chunk_entries, tail_bound);
            let mut model = Model::new();
            let policy = RunMergePolicy { fan_in };
            let mut saved = Vec::new();
            let mut pending = Vec::new();
            let mut last = 0;
            for (n, commit) in commits.iter().enumerate() {
                last = 1 + n as u64;
                let t = Timestamp::new(last);
                let mut seen = std::collections::BTreeSet::new();
                for (key, owner, pair) in commit {
                    if !seen.insert(key.clone()) {
                        continue;
                    }
                    let k: Arc<[u8]> = key.as_bytes().into();
                    if *pair {
                        // Delete the old owner and insert a new one, in either order.
                        let new = owner.unwrap_or(7);
                        if new % 2 == 0 {
                            w.append(k.clone(), t, None);
                            w.append(k.clone(), t, Some(new));
                        } else {
                            w.append(k.clone(), t, Some(new));
                            w.append(k.clone(), t, None);
                        }
                        apply(&mut model, key.as_bytes(), last, None);
                        apply(&mut model, key.as_bytes(), last, Some(new));
                    } else {
                        w.append(k, t, *owner);
                        apply(&mut model, key.as_bytes(), last, *owner);
                    }
                }
                match steps[n] {
                    0 | 1 => {
                        if let Some(m) = w.root().merge_runs(policy) {
                            prop_assert!(w.install_merged_run(m));
                        }
                    }
                    2 => pending.extend(w.root().merge_runs(policy)),
                    3 => {
                        for m in pending.drain(..) {
                            w.install_merged_run(m);
                        }
                    }
                    4 => saved.push((w.root(), model.clone(), last)),
                    _ => {}
                }
            }
            check(&w.root(), &model, last)?;
            for (root, model, last) in &saved {
                check(root, model, *last)?;
            }
            while let Some(m) = w.root().merge_runs(policy) {
                prop_assert!(w.install_merged_run(m));
            }
            let tiers = w.root().run_tiers();
            prop_assert!(tiers.windows(2).all(|t| t[0] >= t[1]), "{:?}", tiers);
            check(&w.root(), &model, last)?;
            prop_assert!(w.seal_stats().max_sorted <= tail_bound);
            prop_assert!(w.root().tail_len() < tail_bound);
        }
    }

    /// A root does not change when the writer moves on; stale merges are refused; heap bytes
    /// grow with the log.
    #[test]
    fn roots_are_immutable_and_merges_check_inputs() {
        let mut w = KeyLogWriter::new(2, 2);
        for t in 1..=4u64 {
            w.append(Arc::from(&b"k"[..]), Timestamp::new(t), Some(t));
        }
        let root = w.root();
        let h = root.heap_bytes();
        let policy = RunMergePolicy { fan_in: 2 };
        let first = root.merge_runs(policy).unwrap();
        let again = root.merge_runs(policy).unwrap();
        assert_eq!((first.inputs(), first.len(), first.tier()), (2, 4, 1));
        assert!(w.install_merged_run(first));
        assert!(!w.install_merged_run(again));
        for t in 5..=40u64 {
            w.append(Arc::from(&b"j"[..]), Timestamp::new(t), None);
        }
        assert_eq!(
            root.newest_at(b"k", Timestamp::new(100)),
            Some((Timestamp::new(4), Some(4)))
        );
        assert_eq!(root.newest_at(b"j", Timestamp::new(100)), None);
        assert_eq!(root.cursor(Bound::Unbounded).count(), 4);
        assert!(w.root().heap_bytes() > h);
        assert_eq!(
            w.root().newest_at(b"j", Timestamp::new(100)),
            Some((Timestamp::new(40), None))
        );
    }
}

/// Loom model of the key log's publication (the delta log's slot rule over the shared `Arena`).
#[cfg(all(test, loom))]
mod loom_tests {
    use std::ops::Bound;
    use std::sync::Arc;

    use loom::sync::Mutex;
    use rizzdb_core::Timestamp;

    use super::KeyLogWriter;

    /// What a root of the first `len` entries of the model's log answers: `newest_at` of keys
    /// `a` and `b`, and the cursor's entries.
    fn check(root: &super::KeyLogRoot) {
        let at = Timestamp::new(10);
        let (a, b) = (root.newest_at(b"a", at), root.newest_at(b"b", at));
        let entries: Vec<_> = root.cursor(Bound::Unbounded).collect();
        let t = Timestamp::new;
        let expected = match root.len() {
            1 => (Some((t(1), Some(1))), None),
            2 => (Some((t(1), Some(1))), Some((t(2), Some(2)))),
            3 => (Some((t(3), None)), Some((t(2), Some(2)))),
            n => panic!("a root of {n} entries"),
        };
        assert_eq!((a, b), expected, "root of {} entries", root.len());
        assert_eq!(entries.len(), root.len());
    }

    /// Publication mid-chunk (review of 13b items 2–3: the first model explored almost
    /// nothing). Arena chunks of 2 slots, a seal at 3 entries. The writer publishes a root of 1
    /// entry (slot 0 of chunk 0) through a mutex, then appends into the same, shared chunk
    /// (slot 1) after the publication, publishes 2 entries, appends a third (a new chunk and a
    /// seal) and publishes 3. A reader loads two roots while the writer runs: each answers
    /// exactly its own entries (never a slot set after it, never an unset one), the second
    /// covers the first, and the first still answers the same after the second is loaded.
    /// Checked by hand: fails (unset slot) when the writer publishes a root covering an entry
    /// before appending it (`root.len += 1` before `append`).
    #[test]
    fn loom_key_log_publishes_whole_commits() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let mut writer = KeyLogWriter::new(2, 3);
            writer.append(Arc::from(&b"a"[..]), Timestamp::new(1), Some(1));
            let cell = Arc::new(Mutex::new(writer.root()));
            let published = cell.clone();
            let thread = loom::thread::spawn(move || {
                // Slot 1 of the chunk the published root shares.
                writer.append(Arc::from(&b"b"[..]), Timestamp::new(2), Some(2));
                *published.lock().unwrap() = writer.root();
                // A new chunk; the tail of 3 entries is sealed into a run.
                writer.append(Arc::from(&b"a"[..]), Timestamp::new(3), None);
                assert_eq!(writer.seal_stats().seals, 1);
                *published.lock().unwrap() = writer.root();
            });
            let first = cell.lock().unwrap().clone();
            check(&first);
            let second = cell.lock().unwrap().clone();
            check(&second);
            assert!(second.len() >= first.len());
            check(&first);
            thread.join().unwrap();
        });
    }
}
