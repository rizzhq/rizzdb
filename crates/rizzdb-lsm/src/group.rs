//! Row groups of run format 2 (docs/internals/storage-and-wal.md decisions 1–3): the row tree of a column-primary table
//! is a sequence of groups, each a run of chunks with one CRC per chunk, described by one
//! directory entry in the run's meta region.
//!
//! ```text
//! group g (at index entry g's offset, len bytes; len = Σ chunk_len):
//!   chunk 0, sequences:   1u8 (FOR) | FOR_u64(entries)                         | crc32c u32
//!   chunk 1, timestamps:  1u8 (FOR) | FOR_u64(entries)                         | crc32c u32
//!   chunk 2, kinds:       absent (chunk_len 0, no CRC) if clean, else bitmap(entries) | crc32c u32
//!   chunk 3 + c, slot c:  a value chunk (crate::encoding)
//!
//! directory block:
//!   group_count u32
//!   per group g:
//!     first_seq u64 | entries u32 | distinct u32 | puts u32
//!     flags u8 (bit 0 clean, bit 1 continues, bit 2 continued; bits 3–7 zero)
//!     min_ts u64 | max_ts u64 | slots u16
//!     (3 + slots) × chunk_len u32
//!     zone entry: per zoned slot c < slots, Zone (nulls, flags, min, max)
//! ```
//!
//! A group splits only between sequences, except when its entries reach `max_group_entries`
//! inside a sequence (then `continued`, and the next group `continues`). Rules G2–G5, G14 and
//! G15 are checked here; the chunk rules G1 and G6–G16 by [`crate::encoding`].

use std::ops::Range;
use std::sync::Arc;

use rizzdb_core::{
    BLOB_REF_LEN, BlobKind, BlobRef, Column, ColumnVec, Json, Physical, PhysicalType, Row,
    Timestamp, Value,
};

use crate::colblock::{BlockKeys, ColumnSpec, Zone, zoned};
use crate::encoding::{
    ColumnDecodeError, Encoding, FusedCheck, PackedU64, ValueChunk, encode_slot,
    encode_slot_blob_mixed,
};

/// The format bound of a group's entries (G2); `RunOptions::max_group_entries` is at most it.
pub const MAX_GROUP_ENTRIES: usize = 1 << 20;
/// The format bound of a group's encoded byte length across all its chunks (G2; docs/internals/storage-and-wal.md);
/// `RunOptions::max_group_bytes` is at most it.
pub const MAX_GROUP_BYTES: usize = 64 << 20;

const FLAG_CLEAN: u8 = 1;
const FLAG_CONTINUES: u8 = 2;
const FLAG_CONTINUED: u8 = 4;
const FLAG_CLUSTERED: u8 = 8;

#[inline]
const fn r1(rule: &'static str, what: &'static str, a: u64) -> ColumnDecodeError {
    ColumnDecodeError::group_rule1(rule, what, a)
}

#[inline]
const fn r2(rule: &'static str, what: &'static str, a: u64, b: u64) -> ColumnDecodeError {
    ColumnDecodeError::group_rule2(rule, what, a, b)
}

/// One group's directory entry (docs/internals/storage-and-wal.md), pinned in the `RunHandle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMeta {
    /// The first sequence.
    pub first_seq: u64,
    /// The last sequence (from the index entry's `last_key`).
    pub last_seq: u64,
    /// Entries.
    pub entries: u32,
    /// Distinct sequences.
    pub distinct: u32,
    /// Puts.
    pub puts: u32,
    /// `distinct == entries == puts` and no continuation flag (G2).
    pub clean: bool,
    /// The group's first sequence continues from the previous group (flag bit 1).
    pub continues: bool,
    /// The group's last sequence continues into the next group (flag bit 2).
    pub continued: bool,
    /// The group belongs to the cluster of the group before it (flag bit 3; docs/internals/storage-and-wal.md,
    /// amendment of 2026-12-04): its chunks are written with theirs, column by column.
    pub clustered: bool,
    /// The smallest timestamp.
    pub min_ts: Timestamp,
    /// The largest timestamp.
    pub max_ts: Timestamp,
    /// Slots the group holds (≤ the run's).
    pub slots: u16,
    /// Each chunk's byte length, CRC included: sequences, timestamps, kinds (0 if clean), slots.
    pub chunk_lens: Box<[u32]>,
    /// One zone per zoned slot (`Zone`, Json excluded).
    pub zones: Box<[Zone]>,
}

/// A chunk of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChunkId {
    /// Chunk 0.
    Sequences,
    /// Chunk 1.
    Timestamps,
    /// Chunk 2.
    Kinds,
    /// Chunk `3 + c`.
    Slot(u16),
}

impl ChunkId {
    /// The chunk's place in a group's `chunk_lens`.
    pub(crate) fn index(self) -> usize {
        match self {
            ChunkId::Sequences => 0,
            ChunkId::Timestamps => 1,
            ChunkId::Kinds => 2,
            ChunkId::Slot(c) => 3 + usize::from(c),
        }
    }
}

impl GroupMeta {
    /// Whether the group's sequences are `first_seq, first_seq + 1, …` (clean and as many as
    /// the span): positions can be computed (items A5 and A6a).
    pub fn dense(&self) -> bool {
        self.clean
            && self
                .last_seq
                .checked_sub(self.first_seq)
                .and_then(|d| d.checked_add(1))
                == Some(u64::from(self.entries))
    }

    /// The group's length on disk.
    pub fn encoded_len(&self) -> usize {
        self.chunk_lens.iter().map(|l| *l as usize).sum()
    }

    /// Chunk `c`'s byte range within the group (an empty range at `encoded_len()` when `c` names
    /// a slot added after this group was written, matching absent `Kinds` chunks so cluster reads
    /// and `will_need` skip narrow groups cleanly; ADR-0020, docs/internals/storage-and-wal.md).
    pub fn chunk_range(&self, c: ChunkId) -> Range<usize> {
        let i = c.index();
        let Some(&len) = self.chunk_lens.get(i) else {
            let end = self.encoded_len();
            return end..end;
        };
        let start: usize = self.chunk_lens[..i].iter().map(|l| *l as usize).sum();
        start..start + len as usize
    }

    /// The zone of slot `c` (`None` for an unzoned type or a slot beyond the group's).
    pub fn zone(&self, specs: &[ColumnSpec], c: usize) -> Option<&Zone> {
        if c >= usize::from(self.slots) || !zoned(specs[c].data_type) {
            return None;
        }
        let k = specs[..c].iter().filter(|s| zoned(s.data_type)).count();
        self.zones.get(k)
    }

    /// Appends the directory entry.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.first_seq.to_le_bytes());
        out.extend_from_slice(&self.entries.to_le_bytes());
        out.extend_from_slice(&self.distinct.to_le_bytes());
        out.extend_from_slice(&self.puts.to_le_bytes());
        out.push(
            (u8::from(self.clean) * FLAG_CLEAN)
                | (u8::from(self.continues) * FLAG_CONTINUES)
                | (u8::from(self.continued) * FLAG_CONTINUED)
                | (u8::from(self.clustered) * FLAG_CLUSTERED),
        );
        out.extend_from_slice(&self.min_ts.get().to_le_bytes());
        out.extend_from_slice(&self.max_ts.get().to_le_bytes());
        out.extend_from_slice(&self.slots.to_le_bytes());
        for l in &self.chunk_lens {
            out.extend_from_slice(&l.to_le_bytes());
        }
        for z in &self.zones {
            z.encode(out);
        }
    }

    /// Decodes one directory entry at `*at` for a run of `specs` (G2's per-entry rules that
    /// need no neighbour: flags, counts, the zone entries' form; `last_seq` is set by the
    /// caller from the index).
    fn decode(
        bytes: &[u8],
        at: &mut usize,
        specs: &[ColumnSpec],
    ) -> Result<Self, ColumnDecodeError> {
        let mut take = |n: usize| -> Result<&[u8], ColumnDecodeError> {
            let s = bytes
                .get(*at..*at + n)
                .ok_or(ColumnDecodeError::Rule("G2: directory truncated"))?;
            *at += n;
            Ok(s)
        };
        let u32_of = |b: &[u8]| u32::from_le_bytes(b.try_into().expect("4"));
        let u64_of = |b: &[u8]| u64::from_le_bytes(b.try_into().expect("8"));
        let first_seq = u64_of(take(8)?);
        let entries = u32_of(take(4)?);
        let distinct = u32_of(take(4)?);
        let puts = u32_of(take(4)?);
        let flags = take(1)?[0];
        let min_ts = Timestamp::new(u64_of(take(8)?));
        let max_ts = Timestamp::new(u64_of(take(8)?));
        let slots = u16::from_le_bytes(take(2)?.try_into().expect("2"));
        if flags & !(FLAG_CLEAN | FLAG_CONTINUES | FLAG_CONTINUED | FLAG_CLUSTERED) != 0 {
            return Err(ColumnDecodeError::GroupFlags(flags));
        }
        if usize::from(slots) > specs.len() {
            return Err(r2("G2", "slots", u64::from(slots), specs.len() as u64));
        }
        let mut chunk_lens = Vec::with_capacity((3 + usize::from(slots)).min(3 + specs.len()));
        for _ in 0..3 + usize::from(slots) {
            chunk_lens.push(u32_of(take(4)?));
        }
        drop(take);
        let mut zones = Vec::new();
        for spec in &specs[..usize::from(slots)] {
            if zoned(spec.data_type) {
                let z = Zone::decode(bytes, at, spec.data_type)?;
                if z.nulls > puts {
                    return Err(r2(
                        "G2",
                        "zone nulls above puts",
                        u64::from(z.nulls),
                        u64::from(puts),
                    ));
                }
                if (z.nulls == puts) != z.min.is_none() {
                    return Err(r2(
                        "G2",
                        "zone presence disagrees with nulls",
                        u64::from(z.nulls),
                        u64::from(puts),
                    ));
                }
                if !spec.nullable && z.nulls != 0 {
                    return Err(r1(
                        "G2",
                        "non-nullable slot has zone nulls",
                        u64::from(z.nulls),
                    ));
                }
                zones.push(z);
            }
        }
        let meta = GroupMeta {
            first_seq,
            last_seq: first_seq,
            entries,
            distinct,
            puts,
            clean: flags & FLAG_CLEAN != 0,
            continues: flags & FLAG_CONTINUES != 0,
            continued: flags & FLAG_CONTINUED != 0,
            clustered: flags & FLAG_CLUSTERED != 0,
            min_ts,
            max_ts,
            slots,
            chunk_lens: chunk_lens.into(),
            zones: zones.into(),
        };
        meta.check_local()?;
        Ok(meta)
    }

    /// G2's rules within one entry.
    fn check_local(&self) -> Result<(), ColumnDecodeError> {
        let (n, d, p) = (self.entries, self.distinct, self.puts);
        if n == 0 || n as usize > MAX_GROUP_ENTRIES {
            return Err(r1("G2", "invalid entries", u64::from(n)));
        }
        if d == 0 || d > n || p > n {
            return Err(ColumnDecodeError::GroupEntryCounts {
                distinct: d,
                puts: p,
                entries: n,
            });
        }
        let counts_clean = d == n && p == n;
        if self.clean && (self.continues || self.continued) {
            return Err(ColumnDecodeError::Rule(
                "G2: a clean group with a continuation flag",
            ));
        }
        if self.clean != (counts_clean && !self.continues && !self.continued) {
            return Err(ColumnDecodeError::GroupEntryCounts {
                distinct: d,
                puts: p,
                entries: n,
            });
        }
        if self.min_ts > self.max_ts {
            return Err(ColumnDecodeError::Rule("G2: min_ts above max_ts"));
        }
        if (self.chunk_lens[2] == 0) != self.clean {
            return Err(ColumnDecodeError::Rule(
                "G1: the kinds chunk is present iff the group is not clean",
            ));
        }
        let total_bytes = self
            .chunk_lens
            .iter()
            .try_fold(0usize, |acc, &l| acc.checked_add(l as usize));
        match total_bytes {
            Some(bytes) if bytes <= MAX_GROUP_BYTES => {}
            Some(bytes) => {
                return Err(r2(
                    "G2",
                    "group encoded length above MAX_GROUP_BYTES",
                    bytes as u64,
                    MAX_GROUP_BYTES as u64,
                ));
            }
            None => return Err(ColumnDecodeError::Rule("G2: group chunk_lens overflow")),
        }
        Ok(())
    }

    /// G2 against the index entry and the previous group: `first_seq ≤ last_seq`, the span
    /// holds the distinct sequences, and the continuation flags pair with equal sequences.
    fn check_neighbours(&self, prev: Option<&GroupMeta>) -> Result<(), ColumnDecodeError> {
        if self.first_seq > self.last_seq {
            return Err(r2("G2", "first_seq", self.first_seq, self.last_seq));
        }
        // Checked (review of A3–A4, L5): a span of 2^64 sequences overflows a `u64`, and
        // holds any `distinct`.
        let span = (self.last_seq - self.first_seq).checked_add(1);
        if span.is_some_and(|s| s < u64::from(self.distinct)) {
            return Err(ColumnDecodeError::Rule(
                "G2: more distinct sequences than the span",
            ));
        }
        match prev {
            None if self.continues => Err(ColumnDecodeError::Rule("G2: the first group continues")),
            None if self.clustered => Err(ColumnDecodeError::Rule(
                "G2: the first group joins a cluster",
            )),
            None => Ok(()),
            Some(p) => {
                let equal = self.first_seq == p.last_seq;
                if equal != self.continues || self.continues != p.continued {
                    return Err(ColumnDecodeError::GroupContinuationMismatch {
                        first_seq: self.first_seq,
                        prev_last_seq: p.last_seq,
                        continues: self.continues,
                        prev_continued: p.continued,
                    });
                }
                if self.first_seq < p.last_seq {
                    return Err(ColumnDecodeError::Rule("G2: groups out of order"));
                }
                Ok(())
            }
        }
    }
}

/// Decodes and checks a run's directory block (G2 and the open checks; finding M1): one entry
/// per index entry, `last_seq` from each `last_key`. Returns the entries.
///
/// # Errors
///
/// The violated rule.
pub fn decode_directory(
    bytes: &[u8],
    specs: &[ColumnSpec],
    last_seqs: &[u64],
    group_lens: &[u32],
    entries: u64,
    distinct_keys: u64,
) -> Result<Vec<GroupMeta>, ColumnDecodeError> {
    let count = bytes
        .get(..4)
        .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
        .ok_or(ColumnDecodeError::Rule("G2: directory truncated"))?;
    if count != last_seqs.len() {
        return Err(r2(
            "G2",
            "group_count",
            count as u64,
            last_seqs.len() as u64,
        ));
    }
    let mut at = 4;
    let mut out: Vec<GroupMeta> = Vec::with_capacity(count.min(last_seqs.len()));
    for (&last, &len) in last_seqs.iter().zip(group_lens) {
        let mut m = GroupMeta::decode(bytes, &mut at, specs)?;
        m.last_seq = last;
        m.check_neighbours(out.last())?;
        if m.encoded_len() != len as usize {
            return Err(r2(
                "G1",
                "chunk_lens sum",
                len as u64,
                m.encoded_len() as u64,
            ));
        }
        out.push(m);
    }
    if out.last().is_some_and(|m| m.continued) {
        // G2 (review of A3–A4, M1): a continuation pairs with a next group in the same run.
        return Err(ColumnDecodeError::Rule("G2: the last group is continued"));
    }
    if at != bytes.len() {
        return Err(ColumnDecodeError::Rule("G2: directory not consumed"));
    }
    let sum: u64 = out.iter().map(|m| u64::from(m.entries)).sum();
    if sum != entries {
        return Err(r2("G2", "Σ entries", sum, entries));
    }
    let distinct: u64 = out.iter().map(|m| u64::from(m.distinct)).sum::<u64>()
        - out.iter().filter(|m| m.continues).count() as u64;
    if distinct != distinct_keys {
        return Err(r2("G2", "Σ distinct", distinct, distinct_keys));
    }
    Ok(out)
}

/// Appends the directory block of `groups`.
pub fn encode_directory(groups: &[u8], count: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(
        &u32::try_from(count)
            .expect("groups fit a u32")
            .to_le_bytes(),
    );
    out.extend_from_slice(groups);
}

// ---------------------------------------------------------------------------------------------
// Chunks (item A5: the chunk cache, point reads and fetches)

/// Puts per rank entry of a kinds bitmap.
const RANK_BITS: usize = 512;

/// The kinds chunk of a group that is not clean, read in place: `bitmap(entries) | crc32c`,
/// bit `i` set for a put, with its rank (one `u32` per 512 entries: the puts before them).
#[derive(Clone, Debug)]
pub struct PutBits {
    bytes: Arc<[u8]>,
    n: usize,
    puts: usize,
    rank: Box<[u32]>,
}

impl PutBits {
    /// The structural check of a kinds chunk of `n` entries and `puts` puts (G1, G5, G14):
    /// its length, CRC, padding bits and popcount. Total on any input.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn structural(bytes: Arc<[u8]>, n: usize, puts: usize) -> Result<Self, ColumnDecodeError> {
        let body = n.div_ceil(8);
        if bytes.len() != body + 4 {
            return Err(ColumnDecodeError::Rule("G5: kinds chunk length"));
        }
        if crate::sum::crc32c(&bytes[..body])
            != u32::from_le_bytes(bytes[body..].try_into().expect("4"))
        {
            return Err(ColumnDecodeError::Rule("G1: kinds chunk CRC"));
        }
        if !n.is_multiple_of(8) && bytes[body - 1] >> (n % 8) != 0 {
            return Err(ColumnDecodeError::Rule("G5: kinds padding bits"));
        }
        let mut rank = Vec::with_capacity(n.div_ceil(RANK_BITS).min(1 << 16));
        let mut count = 0u32;
        for (i, b) in bytes[..body].iter().enumerate() {
            if i % (RANK_BITS / 8) == 0 {
                rank.push(count);
            }
            count += b.count_ones();
        }
        if count as usize != puts {
            return Err(ColumnDecodeError::Rule(
                "G5: the kinds' puts differ from the directory",
            ));
        }
        Ok(Self {
            bytes,
            n,
            puts,
            rank: rank.into(),
        })
    }

    /// Entries.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Whether it holds no entry (never, for a checked chunk).
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Whether entry `i` is a put.
    ///
    /// # Panics
    ///
    /// If `i ≥ len()`.
    pub fn is_put(&self, i: usize) -> bool {
        assert!(i < self.n, "entry {i} of {}", self.n);
        self.bytes[i / 8] >> (i % 8) & 1 == 1
    }

    /// The puts before entry `i` (a put's index among the slots' values).
    ///
    /// # Panics
    ///
    /// If `i > len()`.
    pub fn rank(&self, i: usize) -> usize {
        assert!(i <= self.n, "entry {i} of {}", self.n);
        if i == self.n {
            return self.puts;
        }
        let block = i / RANK_BITS;
        let base = self.rank[block];
        let from = block * RANK_BITS / 8;
        let mut r = base as usize;
        for b in &self.bytes[from..i / 8] {
            r += b.count_ones() as usize;
        }
        if !i.is_multiple_of(8) {
            r += (self.bytes[i / 8] & ((1u8 << (i % 8)) - 1)).count_ones() as usize;
        }
        r
    }

    /// The chunk's bytes, CRC included.
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// Rank entries held.
    fn rank_len(&self) -> usize {
        self.rank.len()
    }
}

/// A checked chunk, held encoded (finding M3): the cache's form of a format-2 chunk.
#[derive(Clone, Debug)]
pub enum CheckedChunk {
    /// Sequences or timestamps: a FOR array read in place.
    Keys(PackedU64),
    /// The kinds bitmap with its rank (4 bytes per 512 entries).
    Kinds(PutBits),
    /// A slot's values.
    Slot(ValueChunk),
}

impl CheckedChunk {
    /// The cache's charge, fixed at insert (spec "Run handle, cursor, writer, cache"): the
    /// chunk struct plus its encoded bytes, plus the rank (4 bytes per 512 entries or puts)
    /// for the kinds and a slot.
    pub fn charge(&self) -> u64 {
        let base = std::mem::size_of::<Self>();
        (match self {
            CheckedChunk::Keys(k) => base + k.encoded_len(),
            CheckedChunk::Kinds(k) => base + k.encoded_len() + 4 * k.rank_len(),
            CheckedChunk::Slot(v) => {
                base + v.encoded_len() + 4 * v.len().div_ceil(512) + v.extra_heap_bytes()
            }
        }) as u64
    }

    /// The key array (a sequences or timestamps chunk).
    ///
    /// # Panics
    ///
    /// If the chunk is not one (a caller bug).
    pub fn keys(&self) -> &PackedU64 {
        match self {
            CheckedChunk::Keys(k) => k,
            _ => panic!("not a key chunk"),
        }
    }

    /// The kinds bitmap.
    ///
    /// # Panics
    ///
    /// If the chunk is not one.
    pub fn kinds(&self) -> &PutBits {
        match self {
            CheckedChunk::Kinds(k) => k,
            _ => panic!("not a kinds chunk"),
        }
    }

    /// The slot's values.
    ///
    /// # Panics
    ///
    /// If the chunk is not one.
    pub fn slot(&self) -> &ValueChunk {
        match self {
            CheckedChunk::Slot(v) => v,
            _ => panic!("not a slot chunk"),
        }
    }
}

/// G3 over a group's sequences chunk (structural: every read of it): non-decreasing, the
/// ends equal to the directory's, `distinct` distinct values.
///
/// # Errors
///
/// The violated rule.
pub fn check_sequences(seqs: &PackedU64, m: &GroupMeta) -> Result<(), ColumnDecodeError> {
    let n = m.entries as usize;
    let first = seqs.get(0)?;
    let mut prev = first;
    let mut distinct = 1;
    for i in 1..n {
        let s = seqs.get(i)?;
        if s < prev {
            return Err(r1("G3", "sequence decreases at entry", i as u64));
        }
        if s != prev {
            distinct += 1;
        }
        prev = s;
    }
    if first != m.first_seq || prev != m.last_seq {
        return Err(ColumnDecodeError::Rule(
            "G3: the sequences' ends differ from the directory",
        ));
    }
    if distinct != m.distinct as usize {
        return Err(r2(
            "G3",
            "distinct_seqs",
            distinct as u64,
            u64::from(m.distinct),
        ));
    }
    Ok(())
}

/// G4 over a group's timestamps chunk: the extremes equal `min_ts` and `max_ts`, and, given
/// the sequences (needed when a sequence has several entries: `distinct < entries`),
/// strictly descending within each sequence.
///
/// # Errors
///
/// The violated rule.
pub fn check_timestamps(
    ts: &PackedU64,
    seqs: Option<&PackedU64>,
    m: &GroupMeta,
) -> Result<(), ColumnDecodeError> {
    let n = m.entries as usize;
    let (mut lo, mut hi) = (u64::MAX, 0);
    let mut prev = None;
    for i in 0..n {
        let t = ts.get(i)?;
        lo = lo.min(t);
        hi = hi.max(t);
        if let Some(seqs) = seqs {
            let s = seqs.get(i)?;
            if let Some((ps, pt)) = prev
                && ps == s
                && t >= pt
            {
                return Err(r1("G4", "entry timestamp does not descend", i as u64));
            }
            prev = Some((s, t));
        }
    }
    if lo != m.min_ts.get() || hi != m.max_ts.get() {
        return Err(ColumnDecodeError::Rule(
            "G4: the timestamps' extremes differ from the directory",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Writing a group

/// The bounds a [`GroupBuilder`] closes groups at (`RunOptions`; the spec's "Closing a
/// group").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupBounds {
    /// A group closes at this many entries, at the next sequence boundary.
    pub group_entries: usize,
    /// A group closes when its estimate reaches this, at the next sequence boundary.
    pub group_bytes: usize,
    /// A group closes **inside** a sequence when its entries reach this (a hard cap, ≤
    /// [`MAX_GROUP_ENTRIES`]).
    pub max_group_entries: usize,
    /// A group closes **inside** a sequence when its estimated bytes reach this (a hard cap, ≤
    /// [`MAX_GROUP_BYTES`]).
    pub max_group_bytes: usize,
}

/// How the next entry is placed (`GroupBuilder::close_before`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Close {
    /// Into the current group.
    No,
    /// A new group, at a sequence boundary.
    Boundary,
    /// A new group continuing the current sequence (`continued` / `continues`).
    Continuation,
}

/// Builds one group: entries in entry order, typed per slot, with a deterministic size estimate
/// (keys at their FOR widths).
#[derive(Debug)]
pub struct GroupBuilder {
    specs: Arc<[ColumnSpec]>,
    /// The group's slot count, fixed by its first put.
    s: Option<usize>,
    sequences: Vec<u64>,
    ts: Vec<u64>,
    puts: Vec<bool>,
    /// Per slot, the puts' values.
    slots: Vec<Column>,
    /// Per slot, out-of-row `(put_index, BlobRef)` pairs in ascending `put_index` order (`ADR-0089`).
    slot_blobs: Vec<Vec<(usize, BlobRef)>>,
    continues: bool,
    /// Running estimate state: the key arrays' extremes (so the estimate is O(slots), not
    /// O(entries)), distinct sequences, and whether a tombstone or version was seen.
    seq_min: u64,
    seq_max: u64,
    ts_min: u64,
    ts_max: u64,
    distinct: usize,
    not_clean: bool,
    i64_range: Vec<Option<(u64, u64)>>,
    text_bytes: Vec<usize>,
    nonnull: Vec<usize>,
    /// Tracking for [`GroupBuilder::last_sequence_bytes`]: the first entry of the last sequence,
    /// and the puts, text bytes and non-NULL counts before it.
    last_start: usize,
    last_puts: usize,
    last_text_bytes: Vec<usize>,
    last_nonnull: Vec<usize>,
    /// Debug builds: the units of work [`GroupBuilder::estimate`] has done, one per entry or
    /// slot it visits (`group_estimate_is_constant_per_entry`).
    #[cfg(debug_assertions)]
    estimate_work: std::sync::atomic::AtomicU64,
}

impl GroupBuilder {
    /// An empty builder for a run of `specs`.
    pub fn new(specs: Arc<[ColumnSpec]>) -> Self {
        let n = specs.len();
        Self {
            slots: specs.iter().map(|s| Column::empty(s.data_type)).collect(),
            slot_blobs: vec![Vec::new(); n],
            specs,
            s: None,
            sequences: Vec::new(),
            ts: Vec::new(),
            puts: Vec::new(),
            continues: false,
            seq_min: u64::MAX,
            seq_max: 0,
            ts_min: u64::MAX,
            ts_max: 0,
            distinct: 0,
            not_clean: false,
            i64_range: vec![None; n],
            text_bytes: vec![0; n],
            nonnull: vec![0; n],
            last_start: 0,
            last_puts: 0,
            last_text_bytes: vec![0; n],
            last_nonnull: vec![0; n],
            #[cfg(debug_assertions)]
            estimate_work: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Debug builds: the units of work the estimate has done since the builder was made (one
    /// per entry or slot visited; it never folds the entries, so this grows by `1 + slots` a
    /// call).
    #[cfg(debug_assertions)]
    pub fn estimate_work(&self) -> u64 {
        self.estimate_work
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Entries pushed.
    pub fn len(&self) -> usize {
        self.sequences.len()
    }

    /// Whether no entry was pushed.
    pub fn is_empty(&self) -> bool {
        self.sequences.is_empty()
    }

    /// The last entry's sequence.
    pub fn last_sequence(&self) -> Option<u64> {
        self.sequences.last().copied()
    }

    /// The estimate (bytes) of the spec's "Writing a group", from running state: O(slots).
    pub fn estimate(&self) -> usize {
        let n = self.len();
        if n == 0 {
            return 0;
        }
        #[cfg(debug_assertions)]
        self.estimate_work.fetch_add(
            1 + self.slot_count() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let span = |lo: u64, hi: u64| usize::from(crate::colblock::width_of(hi - lo));
        let mut est = (n * (span(self.seq_min, self.seq_max) + span(self.ts_min, self.ts_max)))
            .div_ceil(8)
            + 18;
        if self.not_clean {
            est += n.div_ceil(8) + 4;
        }
        let puts = self.slots.first().map_or(0, Column::len);
        for (c, spec) in self.specs.iter().enumerate().take(self.slot_count()) {
            let q = self.nonnull[c];
            est += match spec.data_type.physical() {
                PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64 => {
                    let w = self.i64_range[c].map_or(0, |(lo, hi)| {
                        usize::from(crate::colblock::width_of(hi - lo))
                    });
                    (q * w).div_ceil(8) + 9
                }
                PhysicalType::I128 | PhysicalType::Interval => 16 * q,
                PhysicalType::F32 => 4 * q,
                PhysicalType::F64 => 8 * q,
                PhysicalType::Bool => q.div_ceil(8),
                PhysicalType::Text
                | PhysicalType::Json
                | PhysicalType::Bytes
                | PhysicalType::Array => self.text_bytes[c] + 4 * q,
            };
            if spec.nullable {
                est += puts.div_ceil(8);
            }
        }
        est
    }

    /// `L` of the scan's memory bound: the encoded bytes of the group's last sequence, as the
    /// estimate counts them at the group's current widths (its entries' sequences and timestamps,
    /// its kinds bits, its puts' values and validity). A group closes only between sequences, so a
    /// long last sequence carries it past `group_bytes` by about this much. O(slots).
    pub fn last_sequence_bytes(&self) -> usize {
        let n = self.len();
        if n == 0 {
            return 0;
        }
        let m = n - self.last_start;
        let span = |lo: u64, hi: u64| usize::from(crate::colblock::width_of(hi - lo));
        let mut bytes =
            (m * (span(self.seq_min, self.seq_max) + span(self.ts_min, self.ts_max))).div_ceil(8);
        if self.not_clean {
            bytes += m.div_ceil(8);
        }
        let puts = self.slots.first().map_or(0, Column::len) - self.last_puts;
        for (c, spec) in self.specs.iter().enumerate().take(self.slot_count()) {
            let q = self.nonnull[c] - self.last_nonnull[c];
            bytes += match spec.data_type.physical() {
                PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64 => {
                    let w = self.i64_range[c].map_or(0, |(lo, hi)| {
                        usize::from(crate::colblock::width_of(hi - lo))
                    });
                    (q * w).div_ceil(8)
                }
                PhysicalType::I128 | PhysicalType::Interval => 16 * q,
                PhysicalType::F32 => 4 * q,
                PhysicalType::F64 => 8 * q,
                PhysicalType::Bool => q.div_ceil(8),
                PhysicalType::Text
                | PhysicalType::Json
                | PhysicalType::Bytes
                | PhysicalType::Array => self.text_bytes[c] - self.last_text_bytes[c] + 4 * q,
            };
            if spec.nullable {
                bytes += puts.div_ceil(8);
            }
        }
        bytes
    }

    /// Marks the next entry as its sequence's first (`last_sequence_bytes`' starting point).
    fn begin_sequence(&mut self) {
        self.last_start = self.len();
        self.last_puts = self.slots.first().map_or(0, Column::len);
        self.last_text_bytes.clone_from(&self.text_bytes);
        self.last_nonnull.clone_from(&self.nonnull);
    }

    /// The group's slot count so far.
    pub fn slot_count(&self) -> usize {
        self.s.unwrap_or(self.specs.len())
    }

    /// Framing plus `sequences`/`timestamps`/`kinds` growth when pushing `(sequence, ts, is_put)`
    /// onto a non-empty group, so `self.estimate() + hint` is a strict upper bound on `finish()`.
    fn key_and_framing_headroom(&self, sequence: u64, ts: Timestamp, is_put: bool) -> usize {
        let n = self.len();
        if n == 0 {
            return 0;
        }
        let span = |lo: u64, hi: u64| usize::from(crate::colblock::width_of(hi - lo));
        // Per-chunk framing omitted by `estimate()`: up to 36 bytes across key/kinds chunks plus
        // up to 24 bytes per value slot (encoding tag, nulls flag, FOR offset header, CRC32C).
        let mut headroom = 36 + 24 * self.slot_count();
        let old_key =
            (n * (span(self.seq_min, self.seq_max) + span(self.ts_min, self.ts_max))).div_ceil(8);
        let new_seq_w = span(self.seq_min.min(sequence), self.seq_max.max(sequence));
        let t = ts.get();
        let new_ts_w = span(self.ts_min.min(t), self.ts_max.max(t));
        let new_key = ((n + 1) * (new_seq_w + new_ts_w)).div_ceil(8);
        headroom += new_key.saturating_sub(old_key);
        let becomes_dirty = !is_put || self.last_sequence() == Some(sequence);
        if !self.not_clean && becomes_dirty {
            headroom += (n + 1).div_ceil(8) + 8;
        } else if self.not_clean {
            headroom += 1;
        }
        headroom
    }

    fn i64_widening_bytes(&self, c: usize, val: i64) -> usize {
        let b = (val as u64) ^ (1 << 63);
        let q = self.nonnull.get(c).copied().unwrap_or(0);
        let Some((lo, hi)) = self.i64_range.get(c).copied().flatten() else {
            return 9;
        };
        let old_w = usize::from(crate::colblock::width_of(hi - lo));
        let new_w = usize::from(crate::colblock::width_of(hi.max(b) - lo.min(b)));
        (((q + 1) * new_w).div_ceil(8)).saturating_sub((q * old_w).div_ceil(8)) + 1
    }

    /// Upper-bound encoded byte delta (including chunk framing and `FOR` bit-width widening) of
    /// pushing `(sequence, ts, row)` into a non-empty group so `max_group_bytes` and
    /// [`MAX_GROUP_BYTES`] are never overshot.
    pub fn entry_bytes_hint(&self, sequence: u64, ts: Timestamp, row: Option<&Row>) -> usize {
        if self.is_empty() {
            return 0;
        }
        let mut bytes = self.key_and_framing_headroom(sequence, ts, row.is_some());
        let Some(row) = row else {
            return bytes;
        };
        for (c, v) in row.values().iter().enumerate() {
            let p = self
                .specs
                .get(c)
                .map_or_else(|| v.physical(), |s| v.physical_for(s.data_type));
            bytes += match p {
                Physical::Null => 1,
                Physical::I16(x) => self.i64_widening_bytes(c, i64::from(x)),
                Physical::I32(x) => self.i64_widening_bytes(c, i64::from(x)),
                Physical::I64(x) => self.i64_widening_bytes(c, x),
                Physical::I128(_) | Physical::Interval(_) => 17,
                Physical::F32(_) => 5,
                Physical::F64(_) => 9,
                Physical::Bool(_) => 2,
                Physical::Text(s) => 9 + s.len(),
                Physical::Json(j) => 9 + j.as_str().len(),
                Physical::Bytes(b) => 9 + b.len(),
                Physical::Array(a) => 9 + a.byte_len(),
            };
        }
        bytes
    }

    /// [`Self::entry_bytes_hint`] for put `j` of decoded `columns` (compaction copy path).
    pub fn columns_entry_bytes_hint(
        &self,
        sequence: u64,
        ts: Timestamp,
        columns: &[Column],
        j: usize,
        nulled: &[usize],
    ) -> usize {
        if self.is_empty() {
            return 0;
        }
        let mut bytes = self.key_and_framing_headroom(sequence, ts, true);
        for (c, col) in columns.iter().enumerate() {
            if nulled.contains(&c) || !col.validity()[j] {
                bytes += 1;
                continue;
            }
            bytes += match col.data() {
                ColumnVec::Int16(v) => self.i64_widening_bytes(c, i64::from(v[j])),
                ColumnVec::Int32(v) => self.i64_widening_bytes(c, i64::from(v[j])),
                ColumnVec::Int64(v) => self.i64_widening_bytes(c, v[j]),
                ColumnVec::Int128(_) | ColumnVec::Interval(_) => 17,
                ColumnVec::Float32(_) => 5,
                ColumnVec::Float64(_) => 9,
                ColumnVec::Bool(_) => 2,
                ColumnVec::Text(v) => 9 + v[j].len(),
                ColumnVec::Json(v) => 9 + v[j].as_str().len(),
                ColumnVec::Bytes(v) => 9 + v[j].len(),
                ColumnVec::Array(v) => 9 + v[j].byte_len(),
                ColumnVec::Dict(d) => 9 + d.string(d.codes[j]).len(),
            };
        }
        bytes
    }

    /// Where an entry of `sequence` (a put of `width` values, or a tombstone) goes under
    /// `bounds`: a boundary close before a new sequence at `group_entries`, at the estimate's
    /// `group_bytes` or at `max_group_entries`; a continuation inside a sequence at
    /// `max_group_entries` or `max_group_bytes`. A group's puts have one width, so a put of
    /// another width also closes it (a continuation inside a sequence).
    pub fn close_before(&self, sequence: u64, width: Option<usize>, bounds: &GroupBounds) -> Close {
        self.close_before_with_bytes(sequence, width, 0, bounds)
    }

    /// [`Self::close_before`] accounting for `added_bytes` of the incoming entry so a non-empty
    /// group closes before overshooting `max_group_bytes` inside a sequence or [`MAX_GROUP_BYTES`]
    /// across sequences. Calls [`Self::estimate`] at most once.
    pub fn close_before_with_bytes(
        &self,
        sequence: u64,
        width: Option<usize>,
        added_bytes: usize,
        bounds: &GroupBounds,
    ) -> Close {
        if self.is_empty() {
            return Close::No;
        }
        let width_change = width.is_some_and(|w| self.s.is_some_and(|s| s != w));
        let same = self.last_sequence() == Some(sequence);
        let full = self.len() >= bounds.max_group_entries.min(MAX_GROUP_ENTRIES);
        let max_bytes = bounds.max_group_bytes.min(MAX_GROUP_BYTES);
        if same {
            if full || width_change {
                return Close::Continuation;
            }
            let est = self.estimate();
            if est >= max_bytes || est.saturating_add(added_bytes) > max_bytes {
                Close::Continuation
            } else {
                Close::No
            }
        } else if full || width_change || self.len() >= bounds.group_entries {
            Close::Boundary
        } else {
            let est = self.estimate();
            if est >= bounds.group_bytes || est.saturating_add(added_bytes) > max_bytes {
                Close::Boundary
            } else {
                Close::No
            }
        }
    }

    /// Appends an entry (in entry order, the caller's order checked by the run writer). A put's
    /// row must type-check against the specs.
    ///
    /// # Errors
    ///
    /// A row that does not fit the format (a caller bug, reported, never a panic).
    pub fn push(
        &mut self,
        sequence: u64,
        ts: Timestamp,
        row: Option<&Row>,
    ) -> Result<(), ColumnDecodeError> {
        let first = self.last_sequence() != Some(sequence);
        if let Some(row) = row {
            let values = row.values();
            if values.len() > self.specs.len() || self.s.is_some_and(|s| s != values.len()) {
                return Err(ColumnDecodeError::GroupWriteRowLen {
                    found: values.len(),
                    expected: self.s.unwrap_or(self.specs.len()),
                });
            }
            for (i, (v, spec)) in values.iter().zip(self.specs.iter()).enumerate() {
                if let Some((kind, _)) = row.blob_at(i) {
                    if !kind.matches_data_type(spec.data_type) {
                        return Err(ColumnDecodeError::GroupWriteBlobKind {
                            kind,
                            data_type: spec.data_type,
                            column: i,
                        });
                    }
                    continue;
                }
                match v {
                    Value::Null if !spec.nullable => {
                        return Err(ColumnDecodeError::GroupWriteNull(i));
                    }
                    Value::Null => {}
                    v if !spec.data_type.admits(v) => {
                        return Err(ColumnDecodeError::GroupWriteTypeMismatch {
                            actual: v.kind_name(),
                            expected: spec.data_type,
                            column: i,
                        });
                    }
                    _ => {}
                }
            }
            self.s = Some(values.len());
            if first {
                self.begin_sequence();
            }
            for (c, v) in values.iter().enumerate() {
                if let Some((_, bref)) = row.blob_at(c) {
                    let put_idx = self.slots[c].len();
                    let placeholder = match self.specs[c].data_type {
                        rizzdb_core::DataType::Array(elem) => {
                            Value::Array(rizzdb_core::ArrayVal::empty(elem))
                        }
                        other => match other.physical() {
                            PhysicalType::Text => Value::text(""),
                            PhysicalType::Json => {
                                Value::Json(Json::parse("null").expect("valid json"))
                            }
                            PhysicalType::Bytes => Value::bytes(Vec::new()),
                            other => unreachable!("blob in non-varlen column {other:?}"),
                        },
                    };
                    self.slots[c].push(&placeholder);
                    self.slot_blobs[c].push((put_idx, bref));
                    self.text_bytes[c] += BLOB_REF_LEN;
                    self.nonnull[c] += 1;
                } else {
                    self.slots[c].push(v);
                    self.note(c, v);
                }
            }
        } else {
            if first {
                self.begin_sequence();
            }
            self.not_clean = true;
        }
        if first {
            self.distinct += 1;
        } else {
            self.not_clean = true;
        }
        self.push_keys(sequence, ts, row.is_some());
        Ok(())
    }

    /// [`GroupBuilder::push`] of put `j` of a decoded group's `columns` (a compaction's copy by
    /// index): each value is copied with `Column::push_from`, no `Row` built; the slots in
    /// `nulled` are written as NULL (dropped-column data removal). The columns must be of this
    /// run's slot types (a format's slots only append).
    ///
    /// # Errors
    ///
    /// Columns that do not fit the format (a caller bug, reported, never a panic).
    pub fn push_columns(
        &mut self,
        sequence: u64,
        ts: Timestamp,
        columns: &[Column],
        j: usize,
        nulled: &[usize],
    ) -> Result<(), ColumnDecodeError> {
        let width = columns.len();
        if width > self.specs.len() || self.s.is_some_and(|s| s != width) {
            return Err(ColumnDecodeError::GroupWriteRowLen {
                found: width,
                expected: self.s.unwrap_or(self.specs.len()),
            });
        }
        for (c, (col, spec)) in columns.iter().zip(self.specs.iter()).enumerate() {
            if col.data_type() != spec.data_type {
                return Err(ColumnDecodeError::GroupWriteColumnType {
                    found: col.data_type(),
                    expected: spec.data_type,
                    column: c,
                });
            }
            let null = nulled.contains(&c) || !col.validity()[j];
            if null && !spec.nullable {
                return Err(ColumnDecodeError::GroupWriteNull(c));
            }
        }
        self.s = Some(width);
        let first = self.last_sequence() != Some(sequence);
        if first {
            self.begin_sequence();
        }
        for (c, col) in columns.iter().enumerate() {
            if nulled.contains(&c) {
                self.slots[c].push(&Value::Null);
                continue;
            }
            self.slots[c].push_from(col, j);
            if col.validity()[j] {
                self.note_from(c, col, j);
            }
        }
        if first {
            self.distinct += 1;
        } else {
            self.not_clean = true;
        }
        self.push_keys(sequence, ts, true);
        Ok(())
    }

    /// The estimate's running state for a non-NULL value `j` of `col` in slot `c`, read in
    /// place ([`GroupBuilder::note`] without a `Value`).
    fn note_from(&mut self, c: usize, col: &Column, j: usize) {
        match col.data() {
            ColumnVec::Int16(v) => {
                let b = (i64::from(v[j]) as u64) ^ (1 << 63);
                let r = self.i64_range[c].get_or_insert((b, b));
                r.0 = r.0.min(b);
                r.1 = r.1.max(b);
            }
            ColumnVec::Int32(v) => {
                let b = (i64::from(v[j]) as u64) ^ (1 << 63);
                let r = self.i64_range[c].get_or_insert((b, b));
                r.0 = r.0.min(b);
                r.1 = r.1.max(b);
            }
            ColumnVec::Int64(v) => {
                let b = (v[j] as u64) ^ (1 << 63);
                let r = self.i64_range[c].get_or_insert((b, b));
                r.0 = r.0.min(b);
                r.1 = r.1.max(b);
            }
            ColumnVec::Text(v) => self.text_bytes[c] += v[j].len(),
            ColumnVec::Json(v) => self.text_bytes[c] += v[j].as_str().len(),
            ColumnVec::Bytes(v) => self.text_bytes[c] += v[j].len(),
            ColumnVec::Array(v) => self.text_bytes[c] += v[j].byte_len(),
            ColumnVec::Dict(d) => self.text_bytes[c] += d.string(d.codes[j]).len(),
            ColumnVec::Int128(_)
            | ColumnVec::Interval(_)
            | ColumnVec::Float32(_)
            | ColumnVec::Float64(_)
            | ColumnVec::Bool(_) => {}
        }
        self.nonnull[c] += 1;
    }

    fn push_keys(&mut self, sequence: u64, ts: Timestamp, put: bool) {
        self.seq_min = self.seq_min.min(sequence);
        self.seq_max = self.seq_max.max(sequence);
        self.ts_min = self.ts_min.min(ts.get());
        self.ts_max = self.ts_max.max(ts.get());
        self.sequences.push(sequence);
        self.ts.push(ts.get());
        self.puts.push(put);
    }

    fn note(&mut self, c: usize, v: &Value) {
        let p = self
            .specs
            .get(c)
            .map_or_else(|| v.physical(), |s| v.physical_for(s.data_type));
        match p {
            Physical::Null => return,
            Physical::I16(x) => {
                let b = (i64::from(x) as u64) ^ (1 << 63);
                let r = self.i64_range[c].get_or_insert((b, b));
                r.0 = r.0.min(b);
                r.1 = r.1.max(b);
            }
            Physical::I32(x) => {
                let b = (i64::from(x) as u64) ^ (1 << 63);
                let r = self.i64_range[c].get_or_insert((b, b));
                r.0 = r.0.min(b);
                r.1 = r.1.max(b);
            }
            Physical::I64(x) => {
                let b = (x as u64) ^ (1 << 63);
                let r = self.i64_range[c].get_or_insert((b, b));
                r.0 = r.0.min(b);
                r.1 = r.1.max(b);
            }
            Physical::Text(s) => self.text_bytes[c] += s.len(),
            Physical::Json(j) => self.text_bytes[c] += j.as_str().len(),
            Physical::Bytes(b) => self.text_bytes[c] += b.len(),
            Physical::Array(a) => self.text_bytes[c] += a.byte_len(),
            Physical::I128(_)
            | Physical::Interval(_)
            | Physical::F32(_)
            | Physical::F64(_)
            | Physical::Bool(_) => {}
        }
        self.nonnull[c] += 1;
    }

    /// Encodes the group (its chunks, in order) and its directory entry, and empties the
    /// builder; `continued`: the next group continues this one's last sequence.
    pub fn finish(&mut self, continued: bool) -> (Vec<u8>, GroupMeta) {
        let n = self.len();
        assert!(n > 0, "a group holds an entry");
        let puts = self.puts.iter().filter(|p| **p).count();
        let continues = self.continues;
        let clean = self.distinct == n && puts == n && !continues && !continued;
        let s = self.slot_count();
        let mut out = Vec::new();
        let mut lens = Vec::with_capacity((3 + s).min(4096));
        let chunk = |out: &mut Vec<u8>, f: &mut dyn FnMut(&mut Vec<u8>)| {
            let from = out.len();
            f(out);
            u32::try_from(out.len() - from).expect("a chunk fits a u32")
        };
        lens.push(chunk(&mut out, &mut |o| {
            PackedU64::encode(&self.sequences, o)
        }));
        lens.push(chunk(&mut out, &mut |o| PackedU64::encode(&self.ts, o)));
        lens.push(chunk(&mut out, &mut |o| {
            if !clean {
                let from = o.len();
                crate::colblock::pack(self.puts.iter().map(|p| u64::from(*p)), 1, o);
                let crc = crate::sum::crc32c(&o[from..]);
                o.extend_from_slice(&crc.to_le_bytes());
            }
        }));
        let mut zones = Vec::new();
        for (c, spec) in self.specs.iter().enumerate().take(s) {
            let col = &self.slots[c];
            let blobs = &self.slot_blobs[c];
            if blobs.is_empty() {
                lens.push(chunk(&mut out, &mut |o| {
                    encode_slot(*spec, col, o);
                }));
                if zoned(spec.data_type) {
                    zones.push(Zone::of_column(col));
                }
            } else {
                lens.push(chunk(&mut out, &mut |o| {
                    encode_slot_blob_mixed(*spec, col, blobs, o);
                }));
                if zoned(spec.data_type) {
                    let nulls = u32::try_from(col.validity().iter().filter(|v| !**v).count())
                        .expect("fits");
                    zones.push(Zone::unbounded_text(nulls));
                }
            }
        }
        let meta = GroupMeta {
            first_seq: self.sequences[0],
            last_seq: self.sequences[n - 1],
            entries: u32::try_from(n).expect("≤ 2^20"),
            distinct: u32::try_from(self.distinct).expect("≤ 2^20"),
            puts: u32::try_from(puts).expect("≤ 2^20"),
            clean,
            continues,
            continued,
            clustered: false, // the run writer's to set
            min_ts: Timestamp::new(self.ts_min),
            max_ts: Timestamp::new(self.ts_max),
            slots: u16::try_from(s).expect("slots fit"),
            chunk_lens: lens.into(),
            zones: zones.into(),
        };
        // The directory is exact (exit 1): in debug builds the group is decoded again and its
        // entry recomputed from its chunks.
        #[cfg(debug_assertions)]
        {
            let checked = CheckedGroup::check(out.clone().into(), &self.specs, &meta)
                .unwrap_or_else(|e| panic!("a group the writer encoded is invalid: {e}"));
            assert_eq!(
                checked.keys.sequences, self.sequences,
                "directory: sequences"
            );
        }
        self.sequences.clear();
        self.ts.clear();
        self.puts.clear();
        for (slot, spec) in self.slots.iter_mut().zip(self.specs.iter()) {
            *slot = Column::empty(spec.data_type);
        }
        for blobs in &mut self.slot_blobs {
            blobs.clear();
        }
        self.s = None;
        self.continues = continued;
        self.seq_min = u64::MAX;
        self.seq_max = 0;
        self.ts_min = u64::MAX;
        self.ts_max = 0;
        self.distinct = 0;
        self.not_clean = false;
        self.i64_range.iter_mut().for_each(|r| *r = None);
        self.text_bytes.iter_mut().for_each(|b| *b = 0);
        self.nonnull.iter_mut().for_each(|n| *n = 0);
        self.begin_sequence();
        (out, meta)
    }
}

// ---------------------------------------------------------------------------------------------
// Reading a group

/// A group's bytes with its directory entry (scans read slots from it; rules G1 for the group
/// length, G3–G5 for the keys, G15 at decode).
#[derive(Clone, Debug)]
pub struct RawGroup {
    bytes: Arc<[u8]>,
    meta: GroupMeta,
}

impl RawGroup {
    /// The group `bytes` described by `meta`.
    ///
    /// # Errors
    ///
    /// G1: the group's length is not its chunks'.
    pub fn new(bytes: Arc<[u8]>, meta: GroupMeta) -> Result<Self, ColumnDecodeError> {
        if bytes.len() != meta.encoded_len() {
            return Err(r2(
                "G1",
                "bytes len",
                bytes.len() as u64,
                meta.encoded_len() as u64,
            ));
        }
        Ok(Self { bytes, meta })
    }

    /// The directory entry.
    pub fn meta(&self) -> &GroupMeta {
        &self.meta
    }

    /// The group's length on disk.
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// The group's bytes.
    pub fn bytes(&self) -> &Arc<[u8]> {
        &self.bytes
    }

    /// Entries.
    pub fn entries(&self) -> usize {
        self.meta.entries as usize
    }

    /// Puts.
    pub fn puts(&self) -> usize {
        self.meta.puts as usize
    }

    /// Slots the group holds.
    pub fn slots(&self) -> usize {
        usize::from(self.meta.slots)
    }

    fn chunk(&self, c: ChunkId) -> Arc<[u8]> {
        self.bytes[self.meta.chunk_range(c)].into()
    }

    /// Decodes the sequences, timestamps and kinds (G3, G4 within the group, G5; G15 for the
    /// directory fields they describe), the key chunks structurally checked (scans; G7's
    /// full part is trusted under their CRCs).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn decode_keys(&self) -> Result<BlockKeys, ColumnDecodeError> {
        self.decode_keys_checked(false)
    }

    /// [`RawGroup::decode_keys`] with the key chunks fully checked (G7's full part: base the
    /// minimum, width minimal, padding 0; the cache path, review of A3–A4 L2).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn decode_keys_full(&self) -> Result<BlockKeys, ColumnDecodeError> {
        self.decode_keys_checked(true)
    }

    fn decode_keys_checked(&self, full: bool) -> Result<BlockKeys, ColumnDecodeError> {
        let m = &self.meta;
        let n = m.entries as usize;
        let check = if full {
            PackedU64::full
        } else {
            PackedU64::structural
        };
        let seqs = check(self.chunk(ChunkId::Sequences), n)?;
        let tss = check(self.chunk(ChunkId::Timestamps), n)?;
        let cap = n.min(1 << 16);
        let mut sequences = Vec::with_capacity(cap);
        let mut ts = Vec::with_capacity(cap);
        for i in 0..n {
            sequences.push(seqs.get(i)?);
            ts.push(tss.get(i)?);
        }
        let puts: Vec<bool> = if m.clean {
            vec![true; sequences.len()]
        } else {
            let k = self.chunk(ChunkId::Kinds);
            let body = k.len().checked_sub(4).filter(|b| *b == n.div_ceil(8));
            let Some(body) = body else {
                return Err(ColumnDecodeError::Rule("G5: kinds chunk length"));
            };
            if crate::sum::crc32c(&k[..body])
                != u32::from_le_bytes(k[body..].try_into().expect("4"))
            {
                return Err(ColumnDecodeError::Rule("G1: kinds chunk CRC"));
            }
            if !n.is_multiple_of(8) && k[body - 1] >> (n % 8) != 0 {
                return Err(ColumnDecodeError::Rule("G5: kinds padding bits"));
            }
            (0..n).map(|i| k[i / 8] >> (i % 8) & 1 == 1).collect()
        };
        // G3: non-decreasing, the ends and the distinct count; G4: strictly descending within
        // a sequence, the extremes; G5: the puts.
        if sequences[0] != m.first_seq || sequences[n - 1] != m.last_seq {
            return Err(ColumnDecodeError::Rule(
                "G3: the sequences' ends differ from the directory",
            ));
        }
        let mut distinct = 1;
        for i in 1..n {
            if sequences[i] < sequences[i - 1] {
                return Err(r1("G3", "sequence decreases at entry", i as u64));
            }
            if sequences[i] == sequences[i - 1] {
                if ts[i] >= ts[i - 1] {
                    return Err(r1("G4", "entry timestamp does not descend", i as u64));
                }
            } else {
                distinct += 1;
            }
        }
        if distinct != m.distinct as usize {
            return Err(r2(
                "G3",
                "distinct_seqs",
                distinct as u64,
                u64::from(m.distinct),
            ));
        }
        let (lo, hi) = ts
            .iter()
            .fold((u64::MAX, 0), |(a, b), t| (a.min(*t), b.max(*t)));
        if lo != m.min_ts.get() || hi != m.max_ts.get() {
            return Err(ColumnDecodeError::Rule(
                "G4: the timestamps' extremes differ from the directory",
            ));
        }
        if puts.iter().filter(|p| **p).count() != m.puts as usize {
            return Err(ColumnDecodeError::Rule(
                "G5: the kinds' puts differ from the directory",
            ));
        }
        if m.clean != (distinct == n && m.puts as usize == n && !m.continues && !m.continued) {
            return Err(ColumnDecodeError::Rule(
                "G15: the clean flag differs from the chunks",
            ));
        }
        Ok(BlockKeys {
            sequences,
            ts: ts.into_iter().map(Timestamp::new).collect(),
            puts,
        })
    }

    /// Slot `c` (`c < slots()`), structurally checked.
    ///
    /// # Errors
    ///
    /// The chunk's rule.
    pub fn slot(&self, c: usize, spec: ColumnSpec) -> Result<ValueChunk, ColumnDecodeError> {
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit"));
        ValueChunk::structural(self.chunk(id), spec, self.meta.puts)
    }

    /// Decodes slot `c` whole, every value checked, its per-chunk rules completed by a fused
    /// check over the whole chunk and, given the directory's `zone`, its zone checked (G13).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn decode_column(
        &self,
        c: usize,
        spec: ColumnSpec,
        zone: Option<&Zone>,
    ) -> Result<Column, rizzdb_core::DecodeError> {
        let chunk = self.slot(c, spec)?;
        let mut col = Column::with_capacity(spec.data_type, chunk.len());
        let mut fused = FusedCheck::new(&chunk);
        chunk.decode_range(0..chunk.len(), &mut col, Some(&mut fused))?;
        fused.finish(&chunk, zone)?;
        if zone.is_some()
            && matches!(
                spec.data_type.physical(),
                PhysicalType::Text | PhysicalType::Json
            )
            && matches!(
                chunk.encoding(),
                crate::encoding::Encoding::Plain | crate::encoding::Encoding::Fsst
            )
        {
            // PLAIN and FSST Text/Json are exempt from the fused G13 (R4-M4): checked here.
            chunk.check_zone(zone)?;
        }
        Ok(col)
    }

    /// Decodes slot `c` whole, attaching `blobs` to an [`Encoding::BlobMixed`] chunk so out-of-row
    /// values resolve on demand (`ADR-0089`).
    pub fn decode_column_resolved(
        &self,
        c: usize,
        spec: ColumnSpec,
        zone: Option<&Zone>,
        blobs: Option<&Arc<dyn rizzdb_core::BlobReader>>,
    ) -> Result<Column, rizzdb_core::DecodeError> {
        let mut chunk = self.slot(c, spec)?;
        if chunk.encoding() == Encoding::BlobMixed
            && let Some(reader) = blobs
        {
            chunk.attach_blob_reader(Arc::clone(reader));
        }
        let mut col = Column::with_capacity(spec.data_type, chunk.len());
        let mut fused = FusedCheck::new(&chunk);
        chunk.decode_range(0..chunk.len(), &mut col, Some(&mut fused))?;
        fused.finish(&chunk, zone)?;
        if zone.is_some()
            && matches!(
                spec.data_type.physical(),
                PhysicalType::Text | PhysicalType::Json
            )
            && matches!(chunk.encoding(), Encoding::Plain | Encoding::Fsst)
        {
            chunk.check_zone(zone)?;
        }
        Ok(col)
    }

    /// Decodes slot `c` whole WITHOUT reading `.blb` files (`ADR-0089`): for
    /// [`Encoding::BlobMixed`] chunks, validates the chunk (`ValueChunk::full_zoned`) and extracts
    /// inline values alongside `(put_index, BlobKind, BlobRef)`.
    pub fn decode_column_with_blobs(
        &self,
        c: usize,
        spec: ColumnSpec,
        zone: Option<&Zone>,
    ) -> Result<(Column, crate::encoding::ColumnBlobs), rizzdb_core::DecodeError> {
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit"));
        let raw_chunk = self.chunk(id);
        if raw_chunk.first() == Some(&(Encoding::BlobMixed as u8)) {
            let chunk = ValueChunk::full_zoned(raw_chunk, spec, self.meta.puts, zone)?;
            return chunk.extract_inline_and_blobs();
        }
        self.decode_column(c, spec, zone)
            .map(|col| (col, Vec::new()))
    }
}

/// A group checked completely (keys and every slot): rows materialize from it infallibly. The
/// cache's form of a group until item A5's chunk cache.
#[derive(Clone, Debug)]
pub struct CheckedGroup {
    /// The raw group.
    pub raw: RawGroup,
    /// Its keys.
    pub keys: BlockKeys,
    /// Per slot, its put values.
    pub columns: Vec<Column>,
    /// Per slot, out-of-row `(put_index, BlobKind, BlobRef)` sorted by `put_index` (`ADR-0089`).
    pub slot_blobs: Vec<Vec<(u32, BlobKind, BlobRef)>>,
    /// Put index of each entry (`u32::MAX` for a tombstone).
    pub put_of: Vec<u32>,
}

impl CheckedGroup {
    /// Decodes and checks a group of a run of `specs` described by `meta`.
    ///
    /// # Errors
    ///
    /// The first violated rule.
    pub fn check(
        bytes: Arc<[u8]>,
        specs: &[ColumnSpec],
        meta: &GroupMeta,
    ) -> Result<Self, rizzdb_core::DecodeError> {
        let raw = RawGroup::new(bytes, meta.clone())?;
        let keys = raw.decode_keys_full()?;
        let nslots = raw.slots().min(specs.len());
        let mut columns = Vec::with_capacity(nslots);
        let mut slot_blobs = Vec::with_capacity(nslots);
        for (c, spec) in specs.iter().enumerate().take(raw.slots()) {
            let (col, blobs) = raw.decode_column_with_blobs(c, *spec, meta.zone(specs, c))?;
            columns.push(col);
            slot_blobs.push(blobs);
        }
        let mut put_of = Vec::with_capacity(keys.puts.len());
        let mut j = 0u32;
        for p in &keys.puts {
            if *p {
                put_of.push(j);
                j += 1;
            } else {
                put_of.push(u32::MAX);
            }
        }
        Ok(Self {
            raw,
            keys,
            columns,
            slot_blobs,
            put_of,
        })
    }

    /// Whether any slot in this group carries out-of-row [`BlobRef`]s.
    #[must_use]
    pub fn has_blobs(&self) -> bool {
        self.slot_blobs.iter().any(|v| !v.is_empty())
    }

    /// **Test support** (the directory's exactness, exit 1): the directory entry recomputed
    /// from the group's decoded chunks, independently of the writer. The continuation flags
    /// and the chunk lengths are taken from `meta` (they describe neighbours and the layout).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn recomputed_meta(&self, specs: &[ColumnSpec], meta: &GroupMeta) -> GroupMeta {
        let k = &self.keys;
        let n = k.sequences.len();
        let distinct = 1
            + (1..n)
                .filter(|i| k.sequences[*i] != k.sequences[i - 1])
                .count();
        let puts = k.puts.iter().filter(|p| **p).count();
        let mut zones = Vec::new();
        for (c, col) in self.columns.iter().enumerate() {
            if zoned(specs[c].data_type) {
                if !self.slot_blobs[c].is_empty() {
                    let nulls = u32::try_from(col.validity().iter().filter(|v| !**v).count())
                        .expect("fits");
                    zones.push(Zone::unbounded_text(nulls));
                    continue;
                }
                let present: Vec<Value> = (0..col.len())
                    .map(|j| col.get(j))
                    .filter(|v| *v != Value::Null)
                    .collect();
                let refs: Vec<&Value> = present.iter().collect();
                let nulls = u32::try_from(col.len() - present.len()).expect("fits");
                zones.push(Zone::of_typed(specs[c].data_type, &refs, nulls));
            }
        }
        GroupMeta {
            first_seq: k.sequences[0],
            last_seq: k.sequences[n - 1],
            entries: u32::try_from(n).expect("≤ 2^20"),
            distinct: u32::try_from(distinct).expect("≤ 2^20"),
            puts: u32::try_from(puts).expect("≤ 2^20"),
            clean: distinct == n && puts == n && !meta.continues && !meta.continued,
            continues: meta.continues,
            continued: meta.continued,
            clustered: meta.clustered,
            min_ts: *k.ts.iter().min().expect("a group holds an entry"),
            max_ts: *k.ts.iter().max().expect("a group holds an entry"),
            slots: u16::try_from(self.columns.len()).expect("slots fit"),
            chunk_lens: meta.chunk_lens.clone(),
            zones: zones.into(),
        }
    }

    /// Whether entry `i` is a put.
    pub fn is_put(&self, i: usize) -> bool {
        self.put_of[i] != u32::MAX
    }

    /// The row of entry `i` (`None` for a tombstone), preserving any out-of-row [`BlobRef`]s.
    pub fn row(&self, i: usize) -> Option<Row> {
        let j = self.put_of[i];
        if j == u32::MAX {
            return None;
        }
        let ju = j as usize;
        if !self.has_blobs() {
            return Some(Row::new(self.columns.iter().map(|c| c.get(ju)).collect()));
        }
        let mut values = Vec::with_capacity(self.columns.len());
        let mut blobs = Vec::new();
        for (c, col) in self.columns.iter().enumerate() {
            let slot_b = &self.slot_blobs[c];
            if !slot_b.is_empty()
                && let Ok(idx) = slot_b.binary_search_by_key(&j, |(p, _, _)| *p)
            {
                let (_, kind, bref) = slot_b[idx];
                values.push(Value::Null);
                blobs.push((u16::try_from(c).expect("slot fits u16"), kind, bref));
            } else {
                values.push(col.get(ju));
            }
        }
        if blobs.is_empty() {
            Some(Row::new(values))
        } else {
            Some(Row::with_blobs(values, blobs))
        }
    }

    /// Heap bytes the decoded columns hold (the cache's charge; Text and Json values counted
    /// at their `Arc<str>`).
    pub fn heap_bytes(&self) -> usize {
        let n = self.keys.puts.len();
        let mut heap = n * (8 + 8 + 1 + 4);
        for col in &self.columns {
            heap += col.len();
            heap += match col.data() {
                ColumnVec::Int16(v) => 2 * v.len(),
                ColumnVec::Int32(v) => 4 * v.len(),
                ColumnVec::Int64(v) => 8 * v.len(),
                ColumnVec::Int128(v) => 16 * v.len(),
                ColumnVec::Interval(v) => 16 * v.len(),
                ColumnVec::Float32(v) => 4 * v.len(),
                ColumnVec::Float64(v) => 8 * v.len(),
                ColumnVec::Bool(v) => v.len(),
                ColumnVec::Text(v) => v
                    .iter()
                    .map(|s| 16 + (16 + s.len()).next_multiple_of(8))
                    .sum(),
                ColumnVec::Json(v) => v
                    .iter()
                    .map(|j| 16 + (16 + j.as_str().len()).next_multiple_of(8))
                    .sum(),
                ColumnVec::Bytes(v) => v
                    .iter()
                    .map(|b| 16 + (16 + b.len()).next_multiple_of(8))
                    .sum(),
                ColumnVec::Array(v) => v
                    .iter()
                    .map(|a| 16 + (16 + a.byte_len()).next_multiple_of(8))
                    .sum(),
                ColumnVec::Dict(d) => 4 * d.codes.len(),
            };
        }
        heap
    }
}
