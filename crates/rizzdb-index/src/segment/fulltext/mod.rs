//! Manifest-registered segmented Full-Text Search index (`IndexSegmentFamily::Fulltext`,
//! `ADR-0083`, `docs/internals/indexes-and-segments.md`) with native 64-bit `RowId` identity throughout.
//!
//! Replaces the `u32`-limited resident/sidecar `FtsIndex` + `fts-*.fts` lifecycle with:
//! - Bounded in-memory deltas (`FtsDelta`) with exact signed `doc_count_delta` and
//!   `total_doc_len_delta`, `deleted` / `written` 64-bit bitmaps, and timestamped `dirty_by_ts`;
//! - Immutable `.seg` files (`RZSEG\0\0\x01`, `IndexSegmentFamily::Fulltext`, 48-byte `RZSF`
//!   footer) storing front-coded 128-term CRC-32C dictionary blocks with per-block 1024-bit Bloom
//!   filters, 64-bit posting+TF blobs, lazy phrase position blobs, and 4,096-doc chunked CRC-32C
//!   document-length blocks — with no 1 GiB file cap and no `u32` document-ID cap;
//! - Shared `SegmentCache` (`BlockCache`) reads for dictionary, posting, position, and doc-length
//!   blocks;
//! - Streaming uncached k-way merge (`plan_merge`: max 1 base + 4 deltas, 2% base-merge);
//! - Wait-free O(1) `FtsSnapshot` evaluation with exact global BM25 statistics summed over
//!   segments, exact prefix/typo/phrase parity, and 64-bit Block-Max WAND scoring.

use rizzdb_core::FxMap;
use std::cmp::Ordering;
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{MemoryClass, MemoryManager, Result, Timestamp};
use rizzdb_log::crc32c;
use rizzdb_log::files::corrupted;

use crate::fts::tokenize::{FIELD_POS_GAP, MAX_TOKEN_BYTES, TokenizeScratch};
use crate::fts::{
    FtsInsertScratch, PreparedFtsDoc, PreparedFtsTerm, TermKey, decode_uvarint, decode_uvarint64,
    encode_uvarint, encode_uvarint64,
};
use crate::pbitmap::{Candidates, PBitmap};
use crate::pmap::PMap;
use crate::segment::container::{decode_candidates_varint_guarded, encode_candidates_varint};

pub mod eval;
pub mod format;

pub use eval::{FtsSearchResult64, FtsSnapshot, FtsTopKResult64};
pub use format::{
    FtsSegmentExpect, FtsSegmentMeta, FtsSegmentReader, flush_fts_delta_to_segment,
    merge_fts_segments, merge_fts_segments_with_sync, write_fts_bulk_to_segment,
    write_fts_scattered_to_segment, write_fts_shards_to_segment,
};

/// Number of sorted terms packed into each front-coded dictionary block.
pub(crate) const DICT_BLOCK_TERMS: usize = 128;

/// Number of documents stored per chunked CRC-32C document-length block (`4,096 * 2 B = 8 KiB`).
pub(crate) const DOC_LEN_BLOCK_DOCS: usize = 4_096;

/// Number of contiguous `doc_id`s per Block-Max WAND sub-block (`1 << 7 = 128`).
pub(crate) const WAND_BLOCK_SHIFT: u32 = 7;

/// Loaded 64-bit posting list for one term: 64-bit roaring bitmap (`Candidates`) plus compact
/// sparse term frequencies strictly for documents with `tf >= 2` (`extra_tf` is empty whenever
/// `max_tf <= 1`).
#[derive(Clone, Debug)]
pub struct PostingList64 {
    /// All matching 64-bit `RowId` sequences.
    pub bm: Arc<Candidates>,
    /// Sorted by `doc_id: u64`; contains only documents with `tf >= 2`.
    pub extra_tf: Arc<Vec<(u64, u16)>>,
    /// Maximum term frequency across all documents in `bm` (`0` iff `bm.is_empty()`).
    pub max_tf: u16,
}

impl PostingList64 {
    /// Creates a singleton (`df == 1, tf == 1`) posting list.
    #[inline]
    pub fn singleton(doc_id: u64) -> Self {
        let mut bm = Candidates::new();
        bm.insert(doc_id);
        Self {
            bm: Arc::new(bm),
            extra_tf: Arc::new(Vec::new()),
            max_tf: 1,
        }
    }

    /// Constructs a posting list from its bitmap and sorted `extra_tf` pairs.
    pub fn from_parts(bm: Candidates, extra_tf: Vec<(u64, u16)>) -> Self {
        let max_tf = if bm.is_empty() {
            0
        } else {
            extra_tf.iter().map(|&(_, tf)| tf).fold(1u16, u16::max)
        };
        Self {
            bm: Arc::new(bm),
            extra_tf: Arc::new(extra_tf),
            max_tf,
        }
    }

    /// Returns true term frequency for `doc_id` assuming `doc_id` is present in `self.bm`.
    #[inline]
    pub fn tf_present(&self, doc_id: u64) -> u16 {
        if self.extra_tf.is_empty() {
            return 1;
        }
        match self.extra_tf.binary_search_by_key(&doc_id, |&(d, _)| d) {
            Ok(i) => self.extra_tf[i].1,
            Err(_) => 1,
        }
    }

    /// Returns true term frequency for `doc_id` (`0` if `doc_id` is absent).
    #[inline]
    pub fn tf_of(&self, doc_id: u64) -> u16 {
        if !self.bm.contains(doc_id) {
            return 0;
        }
        self.tf_present(doc_id)
    }

    /// Approximate heap footprint in bytes for `SegmentCache` billing.
    pub fn approx_bytes(&self) -> u64 {
        let bm_bytes = self.bm.heap_bytes();
        let tf_bytes = (self.extra_tf.len() as u64).saturating_mul(12);
        bm_bytes.saturating_add(tf_bytes).saturating_add(64)
    }

    /// Returns a copy with all documents in `exclude` removed, or `None` if empty.
    pub fn subtract_docs(&self, exclude: &Candidates) -> Option<Self> {
        if exclude.is_empty() {
            return Some(self.clone());
        }
        let mut bm = self.bm.as_ref().clone();
        bm.and_not_assign(exclude);
        if bm.is_empty() {
            return None;
        }
        let extra: Vec<(u64, u16)> = if self.extra_tf.is_empty() {
            Vec::new()
        } else {
            self.extra_tf
                .iter()
                .copied()
                .filter(|&(d, _)| !exclude.contains(d))
                .collect()
        };
        Some(Self::from_parts(bm, extra))
    }

    /// Merges two posting lists (on identical `doc_id`, keeps the right-hand entry).
    pub fn merge_disjoint(&self, other: &Self) -> Self {
        let mut bm = self.bm.as_ref().clone();
        bm.or_assign(other.bm.as_ref());
        let extra = if self.extra_tf.is_empty() {
            other.extra_tf.as_ref().clone()
        } else {
            let filtered: Vec<(u64, u16)> = self
                .extra_tf
                .iter()
                .copied()
                .filter(|&(d, _)| !other.bm.contains(d))
                .collect();
            merge_sorted_extra_tf64(&filtered, &other.extra_tf)
        };
        Self::from_parts(bm, extra)
    }
}

/// Merges two sorted `(doc_id: u64, tf)` slices (on identical `doc_id`, keeps right-hand entry).
pub(crate) fn merge_sorted_extra_tf64(a: &[(u64, u16)], b: &[(u64, u16)]) -> Vec<(u64, u16)> {
    if a.is_empty() {
        return b.to_vec();
    }
    if b.is_empty() {
        return a.to_vec();
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            Ordering::Equal => {
                out.push(b[j]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// Compact CSR-encoded per-document sorted position lists for one term (64-bit `doc_id`, loaded
/// lazily only on exact phrase queries).
#[derive(Clone, Debug, Default)]
pub struct PositionList64 {
    /// Sorted 64-bit document IDs.
    pub doc_ids: Vec<u64>,
    /// Length `doc_ids.len() + 1`; positions for `doc_ids[i]` are `positions[offsets[i]..offsets[i+1]]`.
    pub offsets: Vec<u32>,
    /// Flat token positions.
    pub positions: Vec<u32>,
}

impl PositionList64 {
    /// Creates a singleton (`df == 1, tf == 1`) position list.
    pub fn singleton(doc_id: u64, pos: u32) -> Self {
        Self {
            doc_ids: vec![doc_id],
            offsets: vec![0, 1],
            positions: vec![pos],
        }
    }

    /// Returns the sorted token positions for `doc_id` (empty slice if absent).
    #[inline]
    pub fn positions_of(&self, doc_id: u64) -> &[u32] {
        match self.doc_ids.binary_search(&doc_id) {
            Ok(i) => {
                let s = self.offsets[i] as usize;
                let e = self.offsets[i + 1] as usize;
                &self.positions[s..e]
            }
            Err(_) => &[],
        }
    }

    /// Approximate heap bytes for `SegmentCache` billing.
    pub fn approx_bytes(&self) -> u64 {
        (self.doc_ids.len() as u64)
            .saturating_mul(8)
            .saturating_add((self.offsets.len() as u64).saturating_mul(4))
            .saturating_add((self.positions.len() as u64).saturating_mul(4))
            .saturating_add(64)
    }

    /// Returns a filtered copy excluding all documents in `exclude`.
    pub fn filter_out(&self, exclude: &Candidates) -> Self {
        if exclude.is_empty() {
            return self.clone();
        }
        let mut doc_ids = Vec::with_capacity(self.doc_ids.len());
        let mut offsets = Vec::with_capacity(self.offsets.len());
        let mut positions = Vec::with_capacity(self.positions.len());
        offsets.push(0);
        for (i, &d) in self.doc_ids.iter().enumerate() {
            if exclude.contains(d) {
                continue;
            }
            let s = self.offsets[i] as usize;
            let e = self.offsets[i + 1] as usize;
            doc_ids.push(d);
            positions.extend_from_slice(&self.positions[s..e]);
            offsets.push(positions.len() as u32);
        }
        Self {
            doc_ids,
            offsets,
            positions,
        }
    }

    /// Merges two sorted position lists (on identical `doc_id`, keeps right-hand entry).
    pub fn merge_disjoint(a: &Self, b: &Self) -> Self {
        if a.doc_ids.is_empty() {
            return b.clone();
        }
        if b.doc_ids.is_empty() {
            return a.clone();
        }
        let mut doc_ids = Vec::with_capacity(a.doc_ids.len() + b.doc_ids.len());
        let mut offsets = Vec::with_capacity(a.doc_ids.len() + b.doc_ids.len() + 1);
        let mut positions = Vec::with_capacity(a.positions.len() + b.positions.len());
        offsets.push(0);
        let (mut i, mut j) = (0usize, 0usize);
        while i < a.doc_ids.len() && j < b.doc_ids.len() {
            match a.doc_ids[i].cmp(&b.doc_ids[j]) {
                Ordering::Less => {
                    let s = a.offsets[i] as usize;
                    let e = a.offsets[i + 1] as usize;
                    doc_ids.push(a.doc_ids[i]);
                    positions.extend_from_slice(&a.positions[s..e]);
                    offsets.push(positions.len() as u32);
                    i += 1;
                }
                Ordering::Greater => {
                    let s = b.offsets[j] as usize;
                    let e = b.offsets[j + 1] as usize;
                    doc_ids.push(b.doc_ids[j]);
                    positions.extend_from_slice(&b.positions[s..e]);
                    offsets.push(positions.len() as u32);
                    j += 1;
                }
                Ordering::Equal => {
                    let s = b.offsets[j] as usize;
                    let e = b.offsets[j + 1] as usize;
                    doc_ids.push(b.doc_ids[j]);
                    positions.extend_from_slice(&b.positions[s..e]);
                    offsets.push(positions.len() as u32);
                    i += 1;
                    j += 1;
                }
            }
        }
        while i < a.doc_ids.len() {
            let s = a.offsets[i] as usize;
            let e = a.offsets[i + 1] as usize;
            doc_ids.push(a.doc_ids[i]);
            positions.extend_from_slice(&a.positions[s..e]);
            offsets.push(positions.len() as u32);
            i += 1;
        }
        while j < b.doc_ids.len() {
            let s = b.offsets[j] as usize;
            let e = b.offsets[j + 1] as usize;
            doc_ids.push(b.doc_ids[j]);
            positions.extend_from_slice(&b.positions[s..e]);
            offsets.push(positions.len() as u32);
            j += 1;
        }
        Self {
            doc_ids,
            offsets,
            positions,
        }
    }
}

/// Decoded chunked document-length block (up to `DOC_LEN_BLOCK_DOCS` = 4,096 documents) cached
/// in the shared `SegmentCache` (`BlockCache`).
#[derive(Clone, Debug)]
pub enum DocLenBlock {
    /// Contiguous range `[first_doc_id .. first_doc_id + lengths.len())` with O(1) indexing.
    Dense {
        /// First `doc_id` in this block.
        first_doc_id: u64,
        /// Per-document clamped length (`1..=u16::MAX`).
        lengths: Vec<u16>,
        /// Per-128-doc minimum length for exact Block-Max WAND pruning.
        sub_min_dl: Vec<u16>,
    },
    /// Arbitrary sorted 64-bit `(doc_id, dl)` pairs with O(log N) binary search.
    Sparse {
        /// Sorted document IDs.
        doc_ids: Vec<u64>,
        /// Matching document lengths.
        lengths: Vec<u16>,
    },
}

impl DocLenBlock {
    /// Looks up `doc_id`'s length inside this block, returning `None` if absent.
    #[inline]
    pub fn get(&self, doc_id: u64) -> Option<u16> {
        match self {
            Self::Dense {
                first_doc_id,
                lengths,
                ..
            } => {
                let off = doc_id.checked_sub(*first_doc_id)?;
                lengths.get(usize::try_from(off).ok()?).copied()
            }
            Self::Sparse { doc_ids, lengths } => {
                doc_ids.binary_search(&doc_id).ok().map(|i| lengths[i])
            }
        }
    }

    /// Number of document entries in this block.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Dense { lengths, .. } | Self::Sparse { lengths, .. } => lengths.len(),
        }
    }

    /// Whether this block is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Approximate heap bytes for `SegmentCache` billing.
    pub fn approx_bytes(&self) -> u64 {
        match self {
            Self::Dense {
                lengths,
                sub_min_dl,
                ..
            } => ((lengths.len() + sub_min_dl.len()) as u64)
                .saturating_mul(2)
                .saturating_add(64),
            Self::Sparse { doc_ids, lengths } => (doc_ids.len() as u64)
                .saturating_mul(10)
                .saturating_add((lengths.len() as u64).saturating_mul(2))
                .saturating_add(64),
        }
    }

    /// Builds a `DocLenBlock` from sorted `(doc_id, dl)` entries (automatically choosing `Dense`
    /// when `doc_ids` are contiguous).
    pub fn from_sorted_pairs(pairs: &[(u64, u16)]) -> (Self, u16) {
        debug_assert!(!pairs.is_empty());
        let first = pairs[0].0;
        let last = pairs[pairs.len() - 1].0;
        let min_dl = pairs
            .iter()
            .map(|&(_, dl)| dl)
            .filter(|&dl| dl > 0)
            .min()
            .unwrap_or(0);
        let is_contiguous = last
            .checked_sub(first)
            .is_some_and(|span| span.checked_add(1) == Some(pairs.len() as u64));
        if is_contiguous {
            let lengths: Vec<u16> = pairs.iter().map(|&(_, dl)| dl).collect();
            let n_sub = lengths.len().div_ceil(1 << WAND_BLOCK_SHIFT);
            let mut sub_min_dl = Vec::with_capacity(n_sub);
            for chunk in lengths.chunks(1 << WAND_BLOCK_SHIFT) {
                let bmin = chunk.iter().copied().filter(|&v| v > 0).min().unwrap_or(0);
                sub_min_dl.push(bmin);
            }
            (
                Self::Dense {
                    first_doc_id: first,
                    lengths,
                    sub_min_dl,
                },
                min_dl,
            )
        } else {
            let doc_ids: Vec<u64> = pairs.iter().map(|&(d, _)| d).collect();
            let lengths: Vec<u16> = pairs.iter().map(|&(_, dl)| dl).collect();
            (Self::Sparse { doc_ids, lengths }, min_dl)
        }
    }
}

/// Prepared full-text row change computed outside `CommitSection`.
#[derive(Clone, Debug)]
pub struct FtsRowChange {
    /// 64-bit row sequence (`RowId::sequence`).
    pub row_id: u64,
    /// Previous document's clamped length (`Some(old_dl)` on `UPDATE`/`DELETE`, `None` on `INSERT`).
    pub old_doc_len: Option<u16>,
    /// New tokenized document (`Some(doc)` on `INSERT`/`UPDATE`, `None` on `DELETE`).
    pub new_doc: Option<PreparedFtsDoc>,
}

/// Per-term inverted postings inside an in-memory [`FtsDelta`] backed by persistent [`PMap`]s so
/// `FtsDelta::clone()` is strictly O(1) and per-document updates are O(log N) instead of cloning
/// whole posting maps.
#[derive(Clone, Debug, Default)]
pub struct DeltaTermData {
    /// Sorted `doc_id -> token positions` (non-empty for every present doc).
    pub positions: PMap<u64, Arc<[u32]>>,
    /// Sorted `doc_id -> title term frequency` (only entries with `tf_title > 0`).
    pub title_tf: PMap<u64, u16>,
}

impl DeltaTermData {
    /// Converts `all` postings into a [`PostingList64`].
    pub fn to_all_posting(&self) -> PostingList64 {
        let mut bm = Candidates::new();
        let mut extra_tf = Vec::new();
        for (&doc_id, pos) in self.positions.iter() {
            bm.insert(doc_id);
            let tf = pos.len().min(usize::from(u16::MAX)) as u16;
            if tf >= 2 {
                extra_tf.push((doc_id, tf));
            }
        }
        PostingList64::from_parts(bm, extra_tf)
    }

    /// Converts `all` positions into a [`PositionList64`].
    pub fn to_position_list(&self) -> PositionList64 {
        let mut doc_ids = Vec::with_capacity(self.positions.len());
        let mut offsets = Vec::with_capacity(self.positions.len() + 1);
        let mut positions = Vec::new();
        offsets.push(0);
        for (&doc_id, pos) in self.positions.iter() {
            doc_ids.push(doc_id);
            positions.extend_from_slice(pos);
            offsets.push(positions.len() as u32);
        }
        PositionList64 {
            doc_ids,
            offsets,
            positions,
        }
    }

    /// Converts `title` postings into `Option<PostingList64>`.
    pub fn to_title_posting(&self) -> Option<PostingList64> {
        if self.title_tf.is_empty() {
            return None;
        }
        let mut bm = Candidates::new();
        let mut extra_tf = Vec::new();
        for (&doc_id, &tf) in self.title_tf.iter() {
            bm.insert(doc_id);
            if tf >= 2 {
                extra_tf.push((doc_id, tf));
            }
        }
        Some(PostingList64::from_parts(bm, extra_tf))
    }

    /// Approximate heap bytes for this term's delta postings.
    pub fn approx_bytes(&self) -> u64 {
        let pos_bytes: u64 = self
            .positions
            .iter()
            .map(|(_, v)| (v.len() as u64).saturating_mul(4).saturating_add(32))
            .sum();
        let title_bytes = (self.title_tf.len() as u64).saturating_mul(24);
        pos_bytes.saturating_add(title_bytes).saturating_add(64)
    }
}

/// One batched document posting entry `(doc_id, positions, title_tf)` accumulated per term.
type BatchTermPosting = (u64, Arc<[u32]>, u16);

/// Persistent O(1)-cloneable in-memory full-text delta (`ADR-0083`).
///
/// Tracks:
/// - `terms`: inverted postings + positions + title TF for docs added/updated in this delta;
/// - `doc_terms`: forward term list per written doc inside this delta (so updating/deleting a doc
///   that was written earlier in the SAME delta cleanly removes its stale terms);
/// - `doc_lengths`: clamped `doc_len` for each doc written in this delta;
/// - `written`: 64-bit bitmap of docs currently live in this delta;
/// - `deleted`: 64-bit tombstone bitmap masking older versions in earlier segments;
/// - `doc_count_delta` / `total_doc_len_delta`: exact signed BM25 corpus deltas;
/// - `dirty_by_ts`: exact per-commit mutated row sets for MVCC `dirty_after(read_ts)`.
#[derive(Clone, Debug, Default)]
pub struct FtsDelta {
    /// Inverted postings keyed by normalized term.
    pub terms: PMap<TermKey, DeltaTermData>,
    /// Forward term list per written document inside this delta.
    pub doc_terms: PMap<u64, Arc<Vec<TermKey>>>,
    /// Document length for each document written in this delta.
    pub doc_lengths: PMap<u64, u16>,
    /// 64-bit bitmap of documents written (and still live) in this delta.
    pub written: PBitmap,
    /// 64-bit tombstone bitmap of documents updated or deleted against older segments.
    pub deleted: PBitmap,
    /// Exact signed change in live document count contributed by this delta.
    pub doc_count_delta: i64,
    /// Exact signed change in total document length contributed by this delta.
    pub total_doc_len_delta: i64,
    /// Timestamped dirty row sets (`ts -> rows mutated at ts`) for MVCC historical snapshots.
    pub dirty_by_ts: PMap<Timestamp, PBitmap>,
    /// Minimum commit timestamp applied to this delta (`Timestamp::ZERO` if empty).
    pub min_ts: Timestamp,
    /// Maximum commit timestamp applied to this delta (`Timestamp::ZERO` if empty).
    pub max_ts: Timestamp,
    /// Total row mutation entries applied (used for `plan_merge` 2% base-merge threshold).
    pub row_entries: u64,
    /// Approximate resident heap memory in bytes.
    approx_bytes: u64,
}

impl FtsDelta {
    /// Creates an empty delta.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Whether this delta has no document writes, tombstones, or dirty records.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.written.is_empty()
            && self.deleted.is_empty()
            && self.terms.is_empty()
            && self.dirty_by_ts.is_empty()
    }

    /// Approximate resident heap memory of this delta in bytes.
    #[inline]
    pub fn approx_bytes(&self) -> u64 {
        self.approx_bytes
    }

    /// Minimum non-zero `doc_len` among documents written in this delta (`0` if empty).
    pub fn min_doc_len(&self) -> u16 {
        self.doc_lengths
            .iter()
            .map(|(_, &dl)| dl)
            .filter(|&dl| dl > 0)
            .min()
            .unwrap_or(0)
    }

    fn note_ts(&mut self, ts: Timestamp) {
        if self.min_ts == Timestamp::ZERO || ts < self.min_ts {
            self.min_ts = ts;
        }
        if ts > self.max_ts {
            self.max_ts = ts;
        }
    }

    fn record_dirty(&mut self, ts: Timestamp, row_id: u64) {
        let mut added = false;
        let mut new_ts = false;
        self.dirty_by_ts.update(ts, |opt| {
            let mut bm = match opt {
                Some(b) => b.clone(),
                None => {
                    new_ts = true;
                    PBitmap::new()
                }
            };
            added = bm.insert(row_id);
            (Some(bm), ())
        });
        if new_ts {
            self.approx_bytes = self.approx_bytes.saturating_add(64);
        } else if added {
            self.approx_bytes = self.approx_bytes.saturating_add(4);
        }
    }

    fn record_dirty_bitmap(&mut self, ts: Timestamp, dirty: PBitmap) {
        if dirty.is_empty() {
            return;
        }
        let mut added_bytes = 0u64;
        self.dirty_by_ts.update(ts, |opt| match opt {
            Some(existing) => {
                let old_len = existing.len();
                let merged = existing.or(&dirty);
                added_bytes = merged.len().saturating_sub(old_len).saturating_mul(4);
                (Some(merged), ())
            }
            None => {
                added_bytes = 64u64.saturating_add(dirty.len().saturating_sub(1).saturating_mul(4));
                (Some(dirty), ())
            }
        });
        self.approx_bytes = self.approx_bytes.saturating_add(added_bytes);
    }

    /// Removes a previously written document from THIS delta's own maps (without altering
    /// `doc_count_delta`/`total_doc_len_delta`, which the caller adjusts once).
    fn remove_local_doc(&mut self, row_id: u64) -> Option<u16> {
        let old_dl = self.doc_lengths.remove(&row_id)?;
        self.written.remove(row_id);
        self.approx_bytes = self.approx_bytes.saturating_sub(24);
        if let Some(prev_terms) = self.doc_terms.remove(&row_id) {
            self.approx_bytes = self.approx_bytes.saturating_sub(
                (prev_terms.len() as u64)
                    .saturating_mul(16)
                    .saturating_add(32),
            );
            for term in prev_terms.iter() {
                let mut freed = 0u64;
                let remove_term = self.terms.update(Arc::clone(term), |opt| {
                    let Some(existing) = opt else {
                        return (None, false);
                    };
                    let mut td = existing.clone();
                    if let Some(pos) = td.positions.remove(&row_id) {
                        freed = freed.saturating_add(
                            (pos.len() as u64).saturating_mul(4).saturating_add(32),
                        );
                    }
                    if td.title_tf.remove(&row_id).is_some() {
                        freed = freed.saturating_add(24);
                    }
                    if td.positions.is_empty() {
                        freed = freed.saturating_add(term.len() as u64 + 64);
                        (None, true)
                    } else {
                        (Some(td), false)
                    }
                });
                if remove_term {
                    self.terms.remove(term);
                }
                self.approx_bytes = self.approx_bytes.saturating_sub(freed);
            }
        }
        Some(old_dl)
    }

    /// Inserts `doc` for `row_id` into THIS delta's own maps (without altering global signed
    /// deltas, which the caller adjusts).
    fn insert_local_doc(&mut self, row_id: u64, doc: &PreparedFtsDoc) {
        self.written.insert(row_id);
        self.doc_lengths.insert(row_id, doc.doc_len);
        let mut forward: Vec<TermKey> = Vec::with_capacity(doc.terms.len());
        let mut added_bytes = 24u64
            .saturating_add(32)
            .saturating_add((doc.terms.len() as u64).saturating_mul(16));
        for PreparedFtsTerm {
            term,
            positions,
            tf_title,
        } in &doc.terms
        {
            forward.push(Arc::clone(term));
            let pos_arc: Arc<[u32]> = Arc::from(positions.as_slice());
            let tf_t = *tf_title;
            let mut term_added = (pos_arc.len() as u64).saturating_mul(4).saturating_add(32);
            if tf_t > 0 {
                term_added = term_added.saturating_add(24);
            }
            self.terms.update(Arc::clone(term), |opt| {
                let mut td = match opt {
                    Some(existing) => existing.clone(),
                    None => {
                        term_added = term_added.saturating_add(term.len() as u64 + 64);
                        DeltaTermData::default()
                    }
                };
                td.positions.insert(row_id, pos_arc);
                if tf_t > 0 {
                    td.title_tf.insert(row_id, tf_t);
                }
                (Some(td), ())
            });
            added_bytes = added_bytes.saturating_add(term_added);
        }
        self.doc_terms.insert(row_id, Arc::new(forward));
        self.approx_bytes = self.approx_bytes.saturating_add(added_bytes);
    }

    fn apply_row_change_no_dirty(&mut self, change: &FtsRowChange) -> bool {
        if change.old_doc_len.is_none() && change.new_doc.is_none() {
            return false;
        }
        let row_id = change.row_id;
        let local_prev = self.remove_local_doc(row_id);
        match (change.old_doc_len, &change.new_doc) {
            (None, None) => unreachable!("checked above"),
            (None, Some(new_doc)) => {
                // Pure insert (or re-insert after local delete).
                self.insert_local_doc(row_id, new_doc);
                self.doc_count_delta += 1;
                self.total_doc_len_delta += i64::from(new_doc.doc_len);
            }
            (Some(old_dl), None) => {
                // Delete of an existing document.
                if self.deleted.insert(row_id) {
                    self.approx_bytes = self.approx_bytes.saturating_add(4);
                }
                let eff_old = local_prev.unwrap_or(old_dl);
                self.doc_count_delta -= 1;
                self.total_doc_len_delta -= i64::from(eff_old);
            }
            (Some(old_dl), Some(new_doc)) => {
                // Update of an existing document: mask any older segment copy and install new doc.
                if self.deleted.insert(row_id) {
                    self.approx_bytes = self.approx_bytes.saturating_add(4);
                }
                self.insert_local_doc(row_id, new_doc);
                let eff_old = local_prev.unwrap_or(old_dl);
                self.total_doc_len_delta += i64::from(new_doc.doc_len) - i64::from(eff_old);
            }
        }
        self.row_entries = self.row_entries.saturating_add(1);
        true
    }

    /// Applies one prepared row change at `ts`.
    pub fn apply_row_change(&mut self, ts: Timestamp, change: &FtsRowChange) {
        if self.apply_row_change_no_dirty(change) {
            self.note_ts(ts);
            self.record_dirty(ts, change.row_id);
        }
    }

    /// Applies a batch of prepared row changes at `ts`, updating `dirty_by_ts` once for the batch.
    pub fn apply_batch(&mut self, ts: Timestamp, changes: &[FtsRowChange]) -> u64 {
        if changes.is_empty() {
            return 0;
        }
        let strictly_unique =
            changes.len() > 1 && changes.windows(2).all(|w| w[0].row_id < w[1].row_id);
        let mut dirty = PBitmap::new();
        let mut applied = 0u64;

        if strictly_unique {
            let mut term_adds: FxMap<TermKey, Vec<BatchTermPosting>> = FxMap::new();
            for ch in changes {
                if ch.old_doc_len.is_none() && ch.new_doc.is_none() {
                    continue;
                }
                let row_id = ch.row_id;
                let local_prev = self.remove_local_doc(row_id);
                match (ch.old_doc_len, &ch.new_doc) {
                    (None, None) => unreachable!("checked above"),
                    (None, Some(new_doc)) => {
                        self.doc_count_delta += 1;
                        self.total_doc_len_delta += i64::from(new_doc.doc_len);
                        self.stage_local_doc_for_batch(row_id, new_doc, &mut term_adds);
                    }
                    (Some(old_dl), None) => {
                        if self.deleted.insert(row_id) {
                            self.approx_bytes = self.approx_bytes.saturating_add(4);
                        }
                        let eff_old = local_prev.unwrap_or(old_dl);
                        self.doc_count_delta -= 1;
                        self.total_doc_len_delta -= i64::from(eff_old);
                    }
                    (Some(old_dl), Some(new_doc)) => {
                        if self.deleted.insert(row_id) {
                            self.approx_bytes = self.approx_bytes.saturating_add(4);
                        }
                        let eff_old = local_prev.unwrap_or(old_dl);
                        self.total_doc_len_delta += i64::from(new_doc.doc_len) - i64::from(eff_old);
                        self.stage_local_doc_for_batch(row_id, new_doc, &mut term_adds);
                    }
                }
                self.row_entries = self.row_entries.saturating_add(1);
                dirty.insert(row_id);
                applied += 1;
            }
            for (term, postings) in term_adds {
                let term_len = term.len() as u64;
                let mut term_added = 0u64;
                self.terms.update(term, |opt| {
                    let mut td = match opt {
                        Some(existing) => existing.clone(),
                        None => {
                            term_added = term_added.saturating_add(term_len + 64);
                            DeltaTermData::default()
                        }
                    };
                    for (row_id, pos_arc, tf_t) in postings {
                        term_added = term_added
                            .saturating_add((pos_arc.len() as u64).saturating_mul(4))
                            .saturating_add(32);
                        td.positions.insert(row_id, pos_arc);
                        if tf_t > 0 {
                            term_added = term_added.saturating_add(24);
                            td.title_tf.insert(row_id, tf_t);
                        }
                    }
                    (Some(td), ())
                });
                self.approx_bytes = self.approx_bytes.saturating_add(term_added);
            }
        } else {
            for ch in changes {
                if self.apply_row_change_no_dirty(ch) {
                    dirty.insert(ch.row_id);
                    applied += 1;
                }
            }
        }

        if applied > 0 {
            self.note_ts(ts);
            self.record_dirty_bitmap(ts, dirty);
        }
        applied
    }

    fn stage_local_doc_for_batch(
        &mut self,
        row_id: u64,
        doc: &PreparedFtsDoc,
        term_adds: &mut FxMap<TermKey, Vec<BatchTermPosting>>,
    ) {
        self.written.insert(row_id);
        self.doc_lengths.insert(row_id, doc.doc_len);
        let mut forward: Vec<TermKey> = Vec::with_capacity(doc.terms.len());
        let added_bytes = 24u64
            .saturating_add(32)
            .saturating_add((doc.terms.len() as u64).saturating_mul(16));
        for PreparedFtsTerm {
            term,
            positions,
            tf_title,
        } in &doc.terms
        {
            forward.push(Arc::clone(term));
            let pos_arc: Arc<[u32]> = Arc::from(positions.as_slice());
            term_adds
                .entry(Arc::clone(term))
                .or_default()
                .push((row_id, pos_arc, *tf_title));
        }
        self.doc_terms.insert(row_id, Arc::new(forward));
        self.approx_bytes = self.approx_bytes.saturating_add(added_bytes);
    }

    /// Inserts a standalone document directly into an ephemeral overlay delta (no tombstone /
    /// no dirty tracking).
    pub fn insert_overlay_doc(&mut self, row_id: u64, doc: &PreparedFtsDoc) {
        if let Some(old_dl) = self.remove_local_doc(row_id) {
            self.doc_count_delta -= 1;
            self.total_doc_len_delta -= i64::from(old_dl);
        }
        self.insert_local_doc(row_id, doc);
        self.doc_count_delta += 1;
        self.total_doc_len_delta += i64::from(doc.doc_len);
    }

    /// Merges a newer delta `other` into `self` in memory (used for chunked/spilled commits).
    pub fn merge_from(&mut self, other: &Self) {
        if other.is_empty() {
            return;
        }
        // Any doc deleted or rewritten in `other` must be removed from `self`'s local tables and
        // added to `self.deleted` if it was in `other.deleted`.
        for r in other.deleted.iter() {
            self.remove_local_doc(r);
            if self.deleted.insert(r) {
                self.approx_bytes = self.approx_bytes.saturating_add(4);
            }
        }
        for r in other.written.iter() {
            self.remove_local_doc(r);
        }
        // Copy written docs from `other` into `self`.
        for (&doc_id, &dl) in other.doc_lengths.iter() {
            self.written.insert(doc_id);
            self.doc_lengths.insert(doc_id, dl);
            if let Some(ft) = other.doc_terms.get(&doc_id) {
                self.doc_terms.insert(doc_id, Arc::clone(ft));
            }
        }
        for (term, td_other) in other.terms.iter() {
            self.terms.update(Arc::clone(term), |opt| {
                let mut td = match opt {
                    Some(existing) => existing.clone(),
                    None => DeltaTermData::default(),
                };
                for (&doc_id, pos) in td_other.positions.iter() {
                    td.positions.insert(doc_id, Arc::clone(pos));
                }
                for (&doc_id, &tf) in td_other.title_tf.iter() {
                    td.title_tf.insert(doc_id, tf);
                }
                (Some(td), ())
            });
        }
        self.doc_count_delta += other.doc_count_delta;
        self.total_doc_len_delta += other.total_doc_len_delta;
        for (&ts, bm) in other.dirty_by_ts.iter() {
            self.record_dirty_bitmap(ts, bm.clone());
        }
        if other.min_ts != Timestamp::ZERO {
            self.note_ts(other.min_ts);
        }
        if other.max_ts != Timestamp::ZERO {
            self.note_ts(other.max_ts);
        }
        self.row_entries = self.row_entries.saturating_add(other.row_entries);
        self.recompute_approx_bytes();
    }

    /// Accumulates all rows mutated strictly after `read_ts` (`ts > read_ts`) into `out`.
    pub fn accumulate_dirty_after(&self, read_ts: Timestamp, out: &mut Candidates) {
        for (_, bm) in self
            .dirty_by_ts
            .range((Bound::Excluded(read_ts), Bound::Unbounded))
        {
            out.or_assign_pbitmap(bm);
        }
    }

    /// Recomputes `approx_bytes` directly from current delta contents so cancellations and prunes
    /// never ratchet `approx_bytes` upward.
    pub fn recompute_approx_bytes(&mut self) {
        let mut bytes = self
            .deleted
            .len()
            .saturating_mul(4)
            .saturating_add(self.doc_lengths.len() as u64 * 24);
        for (_, ft) in self.doc_terms.iter() {
            bytes = bytes.saturating_add((ft.len() as u64).saturating_mul(16).saturating_add(32));
        }
        for (term, td) in self.terms.iter() {
            bytes = bytes
                .saturating_add(term.len() as u64)
                .saturating_add(td.approx_bytes());
        }
        for (_, bm) in self.dirty_by_ts.iter() {
            bytes = bytes
                .saturating_add(64u64.saturating_add(bm.len().saturating_sub(1).saturating_mul(4)));
        }
        self.approx_bytes = bytes;
    }

    /// Prunes dirty timestamps settled at or below `horizon`.
    pub fn prune_dirty_up_to(&mut self, horizon: Timestamp) {
        let to_remove: Vec<Timestamp> = self
            .dirty_by_ts
            .range(..=horizon)
            .map(|(ts, _)| *ts)
            .collect();
        if to_remove.is_empty() {
            return;
        }
        for ts in to_remove {
            let _ = self.dirty_by_ts.remove(&ts);
        }
        self.recompute_approx_bytes();
    }
}

/// Encodes a `PostingList64` payload + trailing 4-byte CRC-32C into `out`.
pub(crate) fn encode_posting64_blob(pl: &PostingList64, out: &mut Vec<u8>) {
    let start = out.len();
    encode_candidates_varint(&pl.bm, out);
    encode_uvarint(pl.extra_tf.len() as u32, out);
    let mut prev_doc = 0u64;
    for (i, &(doc_id, tf)) in pl.extra_tf.iter().enumerate() {
        let delta = if i == 0 { doc_id } else { doc_id - prev_doc };
        encode_uvarint64(delta, out);
        encode_uvarint(u32::from(tf.saturating_sub(2)), out);
        prev_doc = doc_id;
    }
    let crc = crc32c(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

/// Decodes a CRC-32C-checked `PostingList64` blob, validating chunk bounds and metering Roaring
/// deserialization against `memory` under `MemoryClass::Query` (`ADR-0113`).
pub fn decode_posting64_blob(
    file: &str,
    raw: &[u8],
    memory: &Arc<MemoryManager>,
) -> Result<PostingList64> {
    decode_posting64_blob_in(file, raw, memory, MemoryClass::Query)
}

/// Decodes a CRC-32C-checked `PostingList64` blob, metering Roaring deserialization against
/// `memory` under `class` (`ADR-0113`).
pub fn decode_posting64_blob_in(
    file: &str,
    raw: &[u8],
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<PostingList64> {
    if raw.len() < 5 {
        return Err(corrupted(file, "truncated fts posting blob"));
    }
    let body_len = raw.len() - 4;
    let expected = u32::from_le_bytes(raw[body_len..].try_into().expect("4 bytes"));
    if crc32c(&raw[..body_len]) != expected {
        return Err(corrupted(file, "fts posting blob CRC mismatch"));
    }
    let body = &raw[..body_len];
    let mut pos = 0usize;
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    let bm = decode_candidates_varint_guarded(body, &mut pos, file, memory, class, &mut guard)?;
    let extra_n = decode_uvarint(body, &mut pos)
        .ok_or_else(|| corrupted(file, "truncated fts extra_tf count"))? as usize;
    if extra_n > bm.len() as usize {
        return Err(corrupted(
            file,
            "fts extra_tf count exceeds bitmap cardinality",
        ));
    }
    let max_entries = body.len().saturating_sub(pos) / 2;
    if extra_n > max_entries {
        return Err(corrupted(file, "truncated fts extra_tf payload"));
    }
    let extra_bytes = (extra_n as u64).saturating_mul(std::mem::size_of::<(u64, u16)>() as u64);
    if !guard.try_grow(extra_bytes) {
        return Err(guard.budget_exceeded_error(extra_bytes));
    }
    let mut extra_tf = Vec::with_capacity(extra_n.min(max_entries));
    let mut prev_doc = 0u64;
    for i in 0..extra_n {
        let delta = decode_uvarint64(body, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts extra_tf doc delta"))?;
        let doc_id = if i == 0 {
            delta
        } else {
            if delta == 0 {
                return Err(corrupted(
                    file,
                    "fts extra_tf doc_ids not strictly ascending",
                ));
            }
            prev_doc
                .checked_add(delta)
                .ok_or_else(|| corrupted(file, "fts extra_tf doc_id overflow"))?
        };
        if !bm.contains(doc_id) {
            return Err(corrupted(
                file,
                format!("fts extra_tf doc_id {doc_id} absent from posting bitmap"),
            ));
        }
        let tf_m2 = decode_uvarint(body, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts extra_tf value"))?;
        let tf = tf_m2
            .checked_add(2)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| corrupted(file, "fts extra_tf overflow"))?;
        extra_tf.push((doc_id, tf));
        prev_doc = doc_id;
    }
    if pos != body_len {
        return Err(corrupted(file, "trailing bytes in fts posting blob"));
    }
    Ok(PostingList64::from_parts(bm, extra_tf))
}

/// Encodes a `PositionList64` payload + trailing 4-byte CRC-32C into `out`.
///
/// Document IDs are delta-varint encoded so the position blob is self-contained (can be decoded
/// directly without fetching the posting bitmap first).
pub(crate) fn encode_positions64_blob(pl: &PositionList64, out: &mut Vec<u8>) {
    let start = out.len();
    encode_uvarint(pl.doc_ids.len() as u32, out);
    let mut prev_doc = 0u64;
    for (i, &doc_id) in pl.doc_ids.iter().enumerate() {
        let delta = if i == 0 { doc_id } else { doc_id - prev_doc };
        encode_uvarint64(delta, out);
        prev_doc = doc_id;
        let s = pl.offsets[i] as usize;
        let e = pl.offsets[i + 1] as usize;
        let slice = &pl.positions[s..e];
        encode_uvarint(slice.len() as u32, out);
        let mut prev_p = 0u32;
        for (j, &p) in slice.iter().enumerate() {
            let pd = if j == 0 { p } else { p - prev_p };
            encode_uvarint(pd, out);
            prev_p = p;
        }
    }
    let crc = crc32c(&out[start..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

/// Decodes a CRC-32C-checked `PositionList64` blob while charging decoded vector bytes to
/// `memory` under `class`.
pub fn decode_positions64_blob_metered(
    file: &str,
    raw: &[u8],
    memory: &Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<PositionList64> {
    if raw.len() < 5 {
        return Err(corrupted(file, "truncated fts positions blob"));
    }
    let body_len = raw.len() - 4;
    let expected = u32::from_le_bytes(raw[body_len..].try_into().expect("4 bytes"));
    if crc32c(&raw[..body_len]) != expected {
        return Err(corrupted(file, "fts positions blob crc mismatch"));
    }
    let body = &raw[..body_len];
    let mut pos = 0usize;
    let n_docs = decode_uvarint(body, &mut pos)
        .ok_or_else(|| corrupted(file, "truncated fts positions doc count"))?
        as usize;
    let mut guard = rizzdb_core::MemoryGuard::empty(Arc::clone(memory), class);
    let cap_docs = n_docs.min(body.len().saturating_sub(pos) / 2);
    let init_bytes = cap_docs
        .saturating_mul(std::mem::size_of::<u64>() + std::mem::size_of::<u32>() * 2)
        .saturating_add(std::mem::size_of::<u32>()) as u64;
    if !guard.try_grow(init_bytes) {
        return Err(guard.budget_exceeded_error(init_bytes));
    }
    let mut doc_ids = Vec::with_capacity(cap_docs);
    let mut offsets = Vec::with_capacity(cap_docs + 1);
    let mut positions = Vec::with_capacity(cap_docs);
    offsets.push(0);
    let mut prev_doc = 0u64;
    for i in 0..n_docs {
        let delta = decode_uvarint64(body, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts positions doc delta"))?;
        let doc_id = if i == 0 {
            delta
        } else {
            if delta == 0 {
                return Err(corrupted(
                    file,
                    "fts positions doc_ids not strictly ascending",
                ));
            }
            prev_doc
                .checked_add(delta)
                .ok_or_else(|| corrupted(file, "fts positions doc_id overflow"))?
        };
        prev_doc = doc_id;
        let n_pos = decode_uvarint(body, &mut pos)
            .ok_or_else(|| corrupted(file, "truncated fts positions count"))?
            as usize;
        if n_pos == 0 {
            return Err(corrupted(file, "fts positions entry has zero positions"));
        }
        if n_pos > body.len().saturating_sub(pos) {
            return Err(corrupted(
                file,
                "fts positions count exceeds remaining bytes",
            ));
        }
        let add_bytes = (n_pos as u64)
            .saturating_mul(std::mem::size_of::<u32>() as u64)
            .saturating_add((std::mem::size_of::<u64>() + std::mem::size_of::<u32>()) as u64);
        let cur_need = (doc_ids.len() as u64 + 1)
            .saturating_mul((std::mem::size_of::<u64>() + std::mem::size_of::<u32>()) as u64)
            .saturating_add((positions.len() as u64).saturating_mul(4))
            .saturating_add(add_bytes);
        if cur_need > guard.bytes() {
            let grow = cur_need - guard.bytes();
            if !guard.try_grow(grow) {
                return Err(guard.budget_exceeded_error(grow));
            }
        }
        let mut prev_p = 0u32;
        for j in 0..n_pos {
            let pd = decode_uvarint(body, &mut pos)
                .ok_or_else(|| corrupted(file, "truncated fts position delta"))?;
            let p = if j == 0 {
                pd
            } else {
                if pd == 0 {
                    return Err(corrupted(
                        file,
                        "fts positions not strictly ascending within document",
                    ));
                }
                prev_p
                    .checked_add(pd)
                    .ok_or_else(|| corrupted(file, "fts position overflow"))?
            };
            prev_p = p;
            positions.push(p);
        }
        doc_ids.push(doc_id);
        offsets.push(
            u32::try_from(positions.len())
                .map_err(|_| corrupted(file, "fts positions offset exceeds u32"))?,
        );
    }
    if pos != body_len {
        return Err(corrupted(file, "trailing bytes in fts positions blob"));
    }
    Ok(PositionList64 {
        doc_ids,
        offsets,
        positions,
    })
}

/// One finished sorted term entry inside a [`SortedFtsShard64`].
pub struct ShardTermEntry64 {
    /// Normalized term bytes.
    pub term: String,
    /// All-field 64-bit posting list.
    pub all: PostingList64,
    /// All-field 64-bit positions list.
    pub positions: PositionList64,
    /// Optional title-field 64-bit posting list.
    pub title: Option<PostingList64>,
}

/// Disjoint-document sorted shard built by [`FtsBulkBuilder64`] for streaming parallel base
/// segment construction (`CREATE FULLTEXT INDEX`).
pub struct SortedFtsShard64 {
    /// Sorted `(doc_id: u64, doc_len: u16)` pairs.
    pub doc_lengths: Vec<(u64, u16)>,
    /// Sorted terms and their 64-bit postings/positions.
    pub terms: Vec<ShardTermEntry64>,
}

/// Packed 16-byte occurrence entry inside [`FtsBulkBuilder64`].
///
/// Bit 31 of `pos_title` stores `is_title`; bits `0..31` store the 0-based word position.
#[derive(Clone, Copy)]
pub(crate) struct BulkOcc64 {
    term_id: u32,
    pos_title: u32,
    doc_id: u64,
}

const HASH_EMPTY: u32 = u32::MAX;
pub(crate) const POS_MASK: u32 = 0x7FFF_FFFF;
pub(crate) const TITLE_BIT: u32 = 1 << 31;

#[inline]
fn hash_term_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^ (h >> 32)
}

/// Compact 64-bit bulk FTS shard builder supporting arbitrary `u64` `RowId`s and dictionary-column
/// term interning using a contiguous byte-arena vocabulary and `O(M)` counting-scatter.
pub struct FtsBulkBuilder64 {
    tok: TokenizeScratch,
    /// Open-addressed linear-probing hash table indexing into `vocab_spans` (`HASH_EMPTY` = empty).
    hash_table: Vec<u32>,
    /// Contiguous UTF-8 bytes of all interned terms (zero per-term `String` allocations).
    vocab_buf: Vec<u8>,
    /// `(byte_offset, byte_len)` per interned `term_id`.
    vocab_spans: Vec<(u32, u16)>,
    /// Total occurrences recorded per interned `term_id` (drives `O(M)` counting-scatter).
    term_occ_counts: Vec<u32>,
    /// Flat per-document packed 16-byte occurrence list.
    occurrences: Vec<BulkOcc64>,
    pub(crate) doc_lengths: Vec<(u64, u16)>,
    last_doc_id: Option<u64>,
    docs_sorted: bool,
    cur_doc_terms: Vec<(u32, u32, bool)>,
    cur_title_slots: u32,
    cur_body_slots: u32,
}

impl Default for FtsBulkBuilder64 {
    fn default() -> Self {
        Self::new()
    }
}

impl FtsBulkBuilder64 {
    /// Creates an empty 64-bit bulk shard builder.
    pub fn new() -> Self {
        Self {
            tok: TokenizeScratch::default(),
            hash_table: Vec::new(),
            vocab_buf: Vec::new(),
            vocab_spans: Vec::new(),
            term_occ_counts: Vec::new(),
            occurrences: Vec::new(),
            doc_lengths: Vec::new(),
            last_doc_id: None,
            docs_sorted: true,
            cur_doc_terms: Vec::new(),
            cur_title_slots: 0,
            cur_body_slots: 0,
        }
    }

    /// Whether no documents have been added yet.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.doc_lengths.is_empty()
    }

    /// Approximate heap memory currently consumed by this builder in bytes.
    pub fn estimated_bytes(&self) -> usize {
        self.vocab_buf
            .capacity()
            .saturating_add(
                self.vocab_spans
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(u32, u16)>()),
            )
            .saturating_add(
                self.term_occ_counts
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            )
            .saturating_add(
                self.hash_table
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            )
            .saturating_add(
                self.occurrences
                    .capacity()
                    .saturating_mul(std::mem::size_of::<BulkOcc64>()),
            )
            .saturating_add(
                self.doc_lengths
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(u64, u16)>()),
            )
    }

    #[inline]
    pub(crate) fn term_bytes(&self, id: u32) -> &[u8] {
        let (off, len) = self.vocab_spans[id as usize];
        let start = off as usize;
        &self.vocab_buf[start..start + len as usize]
    }

    #[inline]
    pub(crate) fn term_str(&self, id: u32) -> &str {
        std::str::from_utf8(self.term_bytes(id)).expect("interned terms are valid UTF-8")
    }

    fn grow_hash_table(&mut self) {
        let new_cap = (self.hash_table.len().saturating_mul(2)).max(1024);
        let mask = new_cap - 1;
        let mut new_table = vec![HASH_EMPTY; new_cap];
        for (id, &(off, len)) in self.vocab_spans.iter().enumerate() {
            let bytes = &self.vocab_buf[off as usize..off as usize + len as usize];
            let mut slot = (hash_term_bytes(bytes) as usize) & mask;
            while new_table[slot] != HASH_EMPTY {
                slot = (slot + 1) & mask;
            }
            new_table[slot] = id as u32;
        }
        self.hash_table = new_table;
    }

    #[inline]
    fn intern_term_bytes(&mut self, bytes: &[u8]) -> u32 {
        if (self.vocab_spans.len() + 1).saturating_mul(10)
            >= self.hash_table.len().saturating_mul(7)
        {
            self.grow_hash_table();
        }
        let mask = self.hash_table.len() - 1;
        let mut slot = (hash_term_bytes(bytes) as usize) & mask;
        loop {
            let entry = self.hash_table[slot];
            if entry == HASH_EMPTY {
                let id = self.vocab_spans.len() as u32;
                let off = self.vocab_buf.len() as u32;
                let len = bytes.len() as u16;
                self.vocab_buf.extend_from_slice(bytes);
                self.vocab_spans.push((off, len));
                self.term_occ_counts.push(0);
                self.hash_table[slot] = id;
                return id;
            }
            if self.term_bytes(entry) == bytes {
                return entry;
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Tokenizes and interns `text` once into `out` as `(term_id, rel_pos)` pairs (for
    /// dictionary-encoded text column caching). Returns the number of word slots emitted.
    pub fn intern_text_into(&mut self, text: &str, out: &mut Vec<(u32, u32)>) -> u32 {
        self.tok.clear();
        let slots = self.tok.tokenize_field(text, false, 0);
        let tok_count = self.tok.doc_tokens.len();
        let mut stack_buf = [0u8; MAX_TOKEN_BYTES];
        for idx in 0..tok_count {
            let (_, s, e, pos, _) = self.tok.doc_tokens[idx];
            let s = s as usize;
            let e = e as usize;
            let len = e - s;
            if len > MAX_TOKEN_BYTES {
                continue;
            }
            // Copy short token bytes onto stack to avoid borrowing `self.tok` across interning.
            stack_buf[..len].copy_from_slice(&self.tok.tok_buf.as_bytes()[s..e]);
            let tid = self.intern_term_bytes(&stack_buf[..len]);
            out.push((tid, pos));
        }
        slots
    }

    /// Begins a new document (pair with [`Self::add_text_field`] / [`Self::add_interned_terms`]
    /// and [`Self::finish_doc`]).
    #[inline]
    pub fn begin_doc(&mut self) {
        self.cur_doc_terms.clear();
        self.cur_title_slots = 0;
        self.cur_body_slots = 0;
    }

    /// Appends pre-interned `(term_id, rel_pos)` pairs with `slots` word slots to the current doc.
    pub fn add_interned_terms(&mut self, terms: &[(u32, u32)], slots: u32, is_title: bool) {
        let base = if is_title {
            let b = self.cur_title_slots;
            self.cur_title_slots = self.cur_title_slots.saturating_add(slots);
            b
        } else {
            let b = if self.cur_title_slots > 0 {
                self.cur_title_slots
                    .saturating_add(FIELD_POS_GAP)
                    .saturating_add(self.cur_body_slots)
            } else {
                self.cur_body_slots
            };
            self.cur_body_slots = self.cur_body_slots.saturating_add(slots);
            b
        };
        for &(tid, rel_pos) in terms {
            self.cur_doc_terms
                .push((tid, base.saturating_add(rel_pos), is_title));
        }
    }

    /// Tokenizes one field of the current document directly.
    pub fn add_text_field(&mut self, text: &str, is_title: bool) {
        if text.is_empty() {
            return;
        }
        let base = if is_title {
            self.cur_title_slots
        } else if self.cur_title_slots > 0 {
            self.cur_title_slots
                .saturating_add(FIELD_POS_GAP)
                .saturating_add(self.cur_body_slots)
        } else {
            self.cur_body_slots
        };
        self.tok.clear();
        let slots = self.tok.tokenize_field(text, is_title, base);
        if is_title {
            self.cur_title_slots = self.cur_title_slots.saturating_add(slots);
        } else {
            self.cur_body_slots = self.cur_body_slots.saturating_add(slots);
        }
        let tok_count = self.tok.doc_tokens.len();
        let mut stack_buf = [0u8; MAX_TOKEN_BYTES];
        for idx in 0..tok_count {
            let (_, s, e, pos, is_t) = self.tok.doc_tokens[idx];
            let s = s as usize;
            let e = e as usize;
            let len = e - s;
            if len > MAX_TOKEN_BYTES {
                continue;
            }
            stack_buf[..len].copy_from_slice(&self.tok.tok_buf.as_bytes()[s..e]);
            let tid = self.intern_term_bytes(&stack_buf[..len]);
            self.cur_doc_terms.push((tid, pos, is_t));
        }
    }

    /// Finishes the current document under 64-bit `doc_id`.
    pub fn finish_doc(&mut self, doc_id: u64) {
        if let Some(prev) = self.last_doc_id
            && doc_id <= prev
        {
            self.docs_sorted = false;
        }
        self.last_doc_id = Some(doc_id);
        let total_slots = self.cur_title_slots.saturating_add(self.cur_body_slots);
        let dl = total_slots.max(1).min(u32::from(u16::MAX)) as u16;
        self.doc_lengths.push((doc_id, dl));
        if self.cur_doc_terms.is_empty() {
            return;
        }
        // Deduplicate identical `(term_id, pos)` preferring `is_title = true` (matches
        // `PreparedFtsDoc::from_text` bit-for-bit).
        self.cur_doc_terms.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        self.cur_doc_terms
            .dedup_by(|later, earlier| later.0 == earlier.0 && later.1 == earlier.1);
        for &(tid, pos, is_t) in &self.cur_doc_terms {
            let pos_title = (pos & POS_MASK) | if is_t { TITLE_BIT } else { 0 };
            self.occurrences.push(BulkOcc64 {
                term_id: tid,
                pos_title,
                doc_id,
            });
            self.term_occ_counts[tid as usize] =
                self.term_occ_counts[tid as usize].saturating_add(1);
        }
    }

    /// Convenience helper adding a single `(title, body)` document for 64-bit `doc_id`.
    pub fn add_doc(&mut self, doc_id: u64, title: &str, body: &str) {
        self.begin_doc();
        self.add_text_field(title, true);
        self.add_text_field(body, false);
        self.finish_doc(doc_id);
    }

    /// Orders vocabulary lexicographically and performs an `O(M)` linear counting-scatter of all
    /// occurrences into per-term slices `(doc_id, pos_title)`, avoiding an `O(M log M)` global
    /// occurrence sort when documents arrived in ascending `doc_id` order.
    #[allow(clippy::type_complexity)]
    pub(crate) fn scatter_by_lex_term(&mut self) -> (Vec<u32>, Vec<usize>, Vec<(u64, u32)>, bool) {
        if !self.docs_sorted {
            self.doc_lengths.sort_unstable_by_key(|&(d, _)| d);
            self.doc_lengths.dedup_by(|a, b| a.0 == b.0);
        }
        let n_vocab = self.vocab_spans.len();
        if n_vocab == 0 || self.occurrences.is_empty() {
            return (Vec::new(), Vec::new(), Vec::new(), self.docs_sorted);
        }

        // Release hash table before allocating the scatter buffer to keep peak RAM low.
        self.hash_table = Vec::new();

        let mut order: Vec<u32> = (0..n_vocab as u32).collect();
        order.sort_unstable_by(|&a, &b| self.term_bytes(a).cmp(self.term_bytes(b)));

        let mut rank_starts = Vec::with_capacity(n_vocab + 1);
        let mut cursor_by_tid = vec![0usize; n_vocab];
        let mut total = 0usize;
        for &tid in &order {
            rank_starts.push(total);
            cursor_by_tid[tid as usize] = total;
            total += self.term_occ_counts[tid as usize] as usize;
        }
        rank_starts.push(total);

        debug_assert_eq!(total, self.occurrences.len());
        let mut scattered = vec![(0u64, 0u32); self.occurrences.len()];
        let occs = std::mem::take(&mut self.occurrences);
        for occ in occs {
            let dst = &mut cursor_by_tid[occ.term_id as usize];
            scattered[*dst] = (occ.doc_id, occ.pos_title);
            *dst += 1;
        }
        (order, rank_starts, scattered, self.docs_sorted)
    }

    /// Finalizes this builder into a sorted [`SortedFtsShard64`].
    pub fn into_sorted_shard(mut self) -> SortedFtsShard64 {
        let (order, rank_starts, mut scattered, docs_sorted) = self.scatter_by_lex_term();
        if order.is_empty() {
            return SortedFtsShard64 {
                doc_lengths: self.doc_lengths,
                terms: Vec::new(),
            };
        }

        let mut terms = Vec::with_capacity(order.len());
        for (r, &tid) in order.iter().enumerate() {
            let start = rank_starts[r];
            let end = rank_starts[r + 1];
            if start == end {
                continue;
            }
            let slice = &mut scattered[start..end];
            if !docs_sorted && slice.len() > 1 {
                slice.sort_unstable_by(|a, b| {
                    a.0.cmp(&b.0)
                        .then_with(|| (a.1 & POS_MASK).cmp(&(b.1 & POS_MASK)))
                });
            }
            let term = self.term_str(tid).to_owned();
            let mut all_bm = Candidates::new();
            let mut all_extra = Vec::new();
            let mut pos_doc_ids = Vec::new();
            let mut pos_offsets = vec![0u32];
            let mut pos_vals = Vec::new();
            let mut title_bm = Candidates::new();
            let mut title_extra = Vec::new();

            let mut i = 0usize;
            while i < slice.len() {
                let doc_id = slice[i].0;
                let mut tf_all: u32 = 0;
                let mut tf_title: u32 = 0;
                while i < slice.len() && slice[i].0 == doc_id {
                    let pt = slice[i].1;
                    pos_vals.push(pt & POS_MASK);
                    tf_all = tf_all.saturating_add(1);
                    if (pt & TITLE_BIT) != 0 {
                        tf_title = tf_title.saturating_add(1);
                    }
                    i += 1;
                }
                all_bm.insert(doc_id);
                let tf_a16 = tf_all.min(u32::from(u16::MAX)) as u16;
                if tf_a16 >= 2 {
                    all_extra.push((doc_id, tf_a16));
                }
                pos_doc_ids.push(doc_id);
                pos_offsets.push(pos_vals.len() as u32);
                if tf_title > 0 {
                    title_bm.insert(doc_id);
                    let tf_t16 = tf_title.min(u32::from(u16::MAX)) as u16;
                    if tf_t16 >= 2 {
                        title_extra.push((doc_id, tf_t16));
                    }
                }
            }
            let title = if title_bm.is_empty() {
                None
            } else {
                Some(PostingList64::from_parts(title_bm, title_extra))
            };
            terms.push(ShardTermEntry64 {
                term,
                all: PostingList64::from_parts(all_bm, all_extra),
                positions: PositionList64 {
                    doc_ids: pos_doc_ids,
                    offsets: pos_offsets,
                    positions: pos_vals,
                },
                title,
            });
        }

        SortedFtsShard64 {
            doc_lengths: self.doc_lengths,
            terms,
        }
    }
}

/// Pre-sorted and counting-scattered output of [`FtsBulkBuilder64`] ready to stream directly into
/// a `.seg` file without constructing intermediate `ShardTermEntry64` allocations.
pub struct ScatteredFtsShard64 {
    pub(crate) vocab_buf: Vec<u8>,
    pub(crate) vocab_spans: Vec<(u32, u16)>,
    pub(crate) order: Vec<u32>,
    pub(crate) rank_starts: Vec<usize>,
    pub(crate) scattered: Vec<(u64, u32)>,
    pub(crate) doc_lengths: Vec<(u64, u16)>,
    pub(crate) docs_sorted: bool,
}

impl ScatteredFtsShard64 {
    /// Whether this shard contains zero documents.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.doc_lengths.is_empty()
    }
}

impl FtsBulkBuilder64 {
    /// Orders vocabulary lexicographically and performs an `O(M)` linear counting-scatter of all
    /// occurrences into a [`ScatteredFtsShard64`] (safe to run concurrently across worker threads).
    pub fn into_scattered_shard(mut self) -> ScatteredFtsShard64 {
        let (order, rank_starts, scattered, docs_sorted) = self.scatter_by_lex_term();
        ScatteredFtsShard64 {
            vocab_buf: self.vocab_buf,
            vocab_spans: self.vocab_spans,
            order,
            rank_starts,
            scattered,
            doc_lengths: self.doc_lengths,
            docs_sorted,
        }
    }
}

/// Convenience helper for preparing an [`FtsRowChange`] directly from `(title, body)` text.
pub fn prepare_fts_doc(title: &str, body: &str, scratch: &mut FtsInsertScratch) -> PreparedFtsDoc {
    PreparedFtsDoc::from_text(title, body, scratch)
}

impl super::SegmentDelta for FtsDelta {
    type RowChange = FtsRowChange;

    fn delta_meta(&self) -> super::SegmentDeltaMeta {
        super::SegmentDeltaMeta {
            is_empty: self.is_empty(),
            approx_bytes: self.approx_bytes(),
            min_ts: (!self.is_empty()).then_some(self.min_ts),
            max_ts: self.max_ts,
            can_flush_as_base: self.deleted.is_empty(),
        }
    }

    fn apply_row_changes(&mut self, commit_ts: Timestamp, changes: &[Self::RowChange]) {
        for ch in changes {
            self.apply_row_change(commit_ts, ch);
        }
    }

    fn prune_horizon(&mut self, horizon: Timestamp) -> bool {
        let before = self.dirty_by_ts.len();
        self.prune_dirty_up_to(horizon);
        self.dirty_by_ts.len() != before
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_core::Error;

    fn build_posting_blob_from_chunks(chunks: &[(u64, roaring::RoaringBitmap)]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_uvarint(chunks.len() as u32, &mut out);
        let mut rbuf = Vec::new();
        for (hi, rb) in chunks {
            encode_uvarint64(*hi, &mut out);
            rbuf.clear();
            rb.serialize_into(&mut rbuf).expect("serialize");
            encode_uvarint(rbuf.len() as u32, &mut out);
            out.extend_from_slice(&rbuf);
        }
        encode_uvarint(0, &mut out); // extra_tf count = 0
        let crc = crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    #[test]
    fn fts_decode_posting_rejects_chunk_value_ge_65536() {
        let mut bad = roaring::RoaringBitmap::new();
        bad.insert(1 << 16);
        let raw = build_posting_blob_from_chunks(&[(0, bad)]);
        let mem = MemoryManager::unlimited();
        let err = decode_posting64_blob("corrupt.seg", &raw, &mem)
            .expect_err("chunk value >= 2^16 must be rejected without panic");
        assert!(
            matches!(err, Error::CheckpointCorrupted(_)),
            "expected CheckpointCorrupted, got {err:?}"
        );
    }

    #[test]
    fn fts_decode_posting_rejects_unsorted_or_duplicate_hi() {
        let mut c0 = roaring::RoaringBitmap::new();
        c0.insert(1);
        let mut c1 = roaring::RoaringBitmap::new();
        c1.insert(2);
        let mem = MemoryManager::unlimited();

        let dup = build_posting_blob_from_chunks(&[(5, c0.clone()), (5, c1.clone())]);
        assert!(matches!(
            decode_posting64_blob("dup.seg", &dup, &mem),
            Err(Error::CheckpointCorrupted(_))
        ));

        let desc = build_posting_blob_from_chunks(&[(5, c0), (3, c1)]);
        assert!(matches!(
            decode_posting64_blob("desc.seg", &desc, &mem),
            Err(Error::CheckpointCorrupted(_))
        ));
    }

    #[test]
    fn fts_decode_posting_enforces_memory_budget() {
        let mut bm = roaring::RoaringBitmap::new();
        for i in 0..2_000u32 {
            bm.insert(i * 2);
        }
        let raw = build_posting_blob_from_chunks(&[(0, bm)]);
        let tiny = MemoryManager::new(16);
        let err = decode_posting64_blob("tight.seg", &raw, &tiny)
            .expect_err("tight memory budget must reject roaring decode");
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded, got {err:?}"
        );
    }

    #[test]
    fn fts_decode_positions_metered_enforces_budget_and_ascending() {
        let mut doc_ids = Vec::with_capacity(200);
        let mut offsets = Vec::with_capacity(201);
        let mut positions = Vec::with_capacity(800);
        offsets.push(0);
        for doc in 1..=200u64 {
            doc_ids.push(doc);
            positions.extend_from_slice(&[0, 3, 7, 15]);
            offsets.push(positions.len() as u32);
        }
        let pl = PositionList64 {
            doc_ids,
            offsets,
            positions,
        };
        let mut raw = Vec::new();
        encode_positions64_blob(&pl, &mut raw);
        let tiny = MemoryManager::new(16);
        let err = decode_positions64_blob_metered("tight.seg", &raw, &tiny, MemoryClass::Query)
            .expect_err("tight budget must reject positions decode");
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded, got {err:?}"
        );
        let ok = decode_positions64_blob_metered(
            "ok.seg",
            &raw,
            &MemoryManager::unlimited(),
            MemoryClass::Query,
        )
        .expect("unlimited decode");
        assert_eq!(ok.doc_ids.len(), 200);

        // Craft duplicate doc_id (delta == 0 for i == 1).
        let mut dup = Vec::new();
        encode_uvarint(2, &mut dup); // n_docs = 2
        encode_uvarint64(5, &mut dup); // doc 0 = 5
        encode_uvarint(1, &mut dup); // 1 position
        encode_uvarint(0, &mut dup);
        encode_uvarint64(0, &mut dup); // doc 1 delta = 0 (invalid)
        encode_uvarint(1, &mut dup);
        encode_uvarint(1, &mut dup);
        let crc = crc32c(&dup);
        dup.extend_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            decode_positions64_blob_metered(
                "dup.seg",
                &dup,
                &MemoryManager::unlimited(),
                MemoryClass::Query,
            ),
            Err(Error::CheckpointCorrupted(_))
        ));
    }

    #[test]
    fn fts_decode_doc_len_rejects_overflow_and_zero_count() {
        // Dense block with first_doc_id = u64::MAX, count = 2 would wrap in FtsDocLenCursor.
        let mut dense_overflow = Vec::new();
        dense_overflow.push(0u8); // kind = dense
        dense_overflow.extend_from_slice(&u64::MAX.to_le_bytes());
        dense_overflow.extend_from_slice(&2u32.to_le_bytes());
        dense_overflow.extend_from_slice(&10u16.to_le_bytes());
        dense_overflow.extend_from_slice(&12u16.to_le_bytes());
        let crc = crc32c(&dense_overflow);
        dense_overflow.extend_from_slice(&crc.to_le_bytes());
        let mem = rizzdb_core::MemoryManager::unlimited();
        assert!(matches!(
            format::decode_doc_len_block("overflow.seg", &dense_overflow, &mem),
            Err(Error::StorageCorrupted(_))
        ));

        // Dense block with count = 0 must be rejected.
        let mut dense_zero = Vec::new();
        dense_zero.push(0u8);
        dense_zero.extend_from_slice(&0u64.to_le_bytes());
        dense_zero.extend_from_slice(&0u32.to_le_bytes());
        dense_zero.extend_from_slice(&0u16.to_le_bytes());
        let crc0 = crc32c(&dense_zero);
        dense_zero.extend_from_slice(&crc0.to_le_bytes());
        assert!(matches!(
            format::decode_doc_len_block("zero.seg", &dense_zero, &mem),
            Err(Error::StorageCorrupted(_))
        ));

        // Sparse block with duplicate doc_id (delta == 0 for i == 1) must be rejected.
        let mut sparse_dup = Vec::new();
        sparse_dup.push(1u8); // kind = sparse
        encode_uvarint(2, &mut sparse_dup);
        encode_uvarint64(7, &mut sparse_dup);
        sparse_dup.extend_from_slice(&5u16.to_le_bytes());
        encode_uvarint64(0, &mut sparse_dup); // duplicate doc_id
        sparse_dup.extend_from_slice(&6u16.to_le_bytes());
        let crc_s = crc32c(&sparse_dup);
        sparse_dup.extend_from_slice(&crc_s.to_le_bytes());
        assert!(matches!(
            format::decode_doc_len_block("sparse_dup.seg", &sparse_dup, &mem),
            Err(Error::StorageCorrupted(_))
        ));
    }

    #[test]
    fn fts_wand_u64_max_doc_len_dir_mismatch_and_extra_tf_metering() {
        use std::sync::Arc;

        use rizzdb_core::ctx::Unmetered;
        use rizzdb_core::{ColumnId, IndexId, MemoryManager, TableId, Timestamp};
        use rizzdb_log::SimVfs;
        use rizzdb_log::files::FileId;

        use crate::segment::cache::{NoopSegmentCache, SegmentCache};

        // 1. Dense WAND scoring at `doc_id == u64::MAX` must terminate and score accurately across
        // single-term, multi-term const-tf, and multi-term extra-tf paths.
        let vfs = SimVfs::new(0);
        let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());
        let idx = IndexId::new(1);
        let tbl = TableId::new(1);
        let cols = vec![ColumnId::new(1), ColumnId::new(2)];
        let mut bulk = FtsBulkBuilder64::new();
        bulk.add_doc(u64::MAX - 2, "alpha", "beta");
        bulk.add_doc(u64::MAX - 1, "alpha beta", "gamma");
        bulk.add_doc(u64::MAX, "alpha beta", "alpha alpha beta gamma");
        let shard = bulk.into_sorted_shard();
        let base_ref = format::write_fts_shards_to_segment(
            &vfs,
            FileId(1),
            idx,
            tbl,
            &cols,
            vec![shard],
            true,
            Timestamp::new(1),
        )
        .expect("write base");
        let expect = format::FtsSegmentExpect {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            is_base: true,
        };
        let reader = Arc::new(
            format::FtsSegmentReader::open(&vfs, &base_ref, &expect, Arc::clone(&cache))
                .expect("open"),
        );
        reader.verify_all_blocks().expect("verify valid");
        let snap = eval::FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols,
            base: Some(Arc::clone(&reader)),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower: Timestamp::ZERO,
            upper: Timestamp::new(1),
        };
        let res = Unmetered { micros: 0 };
        for q in ["alpha", "alpha gamma", "alpha beta"] {
            let sr = snap.search(q, None, 5, &res).expect("search u64::MAX");
            assert!(
                sr.top_docs.iter().any(|&(d, _)| d == u64::MAX),
                "expected u64::MAX in top_docs for {q:?}, got {:?}",
                sr.top_docs
            );
        }

        // 2. Corrupt the on-disk `DocLenBlock` payload (shifting `first_doc_id` with a valid
        // block CRC-32C) so it disagrees with `doc_len_dir[0]`; `verify_all_blocks` and
        // `read_doc_len_block_uncached` must reject it instead of panicking during WAND scoring.
        use rizzdb_log::Vfs;
        use rizzdb_log::files::{FileKind, file_name};
        let seg_name = file_name(FileId(1), FileKind::IndexSegment);
        let d0 = reader.meta().doc_len_dir[0];
        let full_len = base_ref.file.len as usize;
        let mut bytes = vfs
            .open_read(&seg_name)
            .expect("open_read")
            .read_at(0, full_len)
            .expect("read_at");
        let off = d0.block_off as usize;
        let len = d0.block_len as usize;
        // Dense DocLenBlock layout: [0u8 kind][first_doc_id: u64 LE][count: u32 LE]...[crc: u32 LE]
        let bad_first = d0.first_doc_id - 1;
        bytes[off + 1..off + 9].copy_from_slice(&bad_first.to_le_bytes());
        let body_end = off + len - 4;
        let new_crc = crc32c(&bytes[off..body_end]);
        bytes[body_end..off + len].copy_from_slice(&new_crc.to_le_bytes());
        let bad_vfs = SimVfs::new(1);
        let mut w = bad_vfs.create(&seg_name).expect("create");
        w.append(&bytes).expect("append");
        w.sync().expect("sync");
        drop(w);
        let bad_reader =
            format::FtsSegmentReader::open(&bad_vfs, &base_ref, &expect, Arc::clone(&cache))
                .expect("open bad");
        let err = bad_reader
            .verify_all_blocks()
            .expect_err("mismatched doc_len_dir range must fail");
        assert!(
            matches!(
                err,
                Error::StorageCorrupted(_) | Error::CheckpointCorrupted(_)
            ),
            "expected corruption error, got {err:?}"
        );

        // 3. `decode_posting64_blob` must charge `extra_tf` cumulatively against `MemoryClass::Query`.
        let mut bm = Candidates::new();
        let mut extra_tf = Vec::new();
        for d in 0..500u64 {
            bm.insert(d);
            extra_tf.push((d, 3u16));
        }
        let pl = PostingList64::from_parts(bm, extra_tf);
        let mut raw = Vec::new();
        encode_posting64_blob(&pl, &mut raw);
        let tight = MemoryManager::new(4 * 1024);
        let err = decode_posting64_blob("tight.seg", &raw, &tight)
            .expect_err("extra_tf exceeding Query budget must fail");
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded, got {err:?}"
        );
        let mem = MemoryManager::unlimited();
        let decoded = decode_posting64_blob("ok.seg", &raw, &mem).expect("unlimited decode");
        assert_eq!(decoded.extra_tf.len(), 500);
    }

    #[test]
    fn fts_dict_doc_len_metering_verify_cancel_and_eval_budget() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use rizzdb_core::ctx::Resources;
        use rizzdb_core::{ColumnId, IndexId, MemoryManager, TableId, Timestamp};
        use rizzdb_log::SimVfs;
        use rizzdb_log::files::FileId;

        use crate::segment::cache::{NoopSegmentCache, SegmentCache};

        struct BudgetRes {
            budget: usize,
            used: AtomicUsize,
            cancelled: AtomicBool,
        }
        impl Resources for BudgetRes {
            fn check_cancel(&self) -> Result<()> {
                if self.cancelled.load(Ordering::Relaxed) {
                    return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
                }
                Ok(())
            }
            fn reserve(&self, bytes: usize) -> Result<()> {
                let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
                let next = prev.saturating_add(bytes);
                if next > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: next,
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }

        // 1. `decode_doc_len_block` rejects count > DOC_LEN_BLOCK_DOCS (dense and sparse) and
        //    enforces MemoryManager budget.
        let unlimited = MemoryManager::unlimited();
        let over = (DOC_LEN_BLOCK_DOCS as u32) + 1;
        let mut dense_over = Vec::new();
        dense_over.push(0u8);
        dense_over.extend_from_slice(&0u64.to_le_bytes());
        dense_over.extend_from_slice(&over.to_le_bytes());
        let crc = crc32c(&dense_over);
        dense_over.extend_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            format::decode_doc_len_block("over.seg", &dense_over, &unlimited),
            Err(Error::StorageCorrupted(_))
        ));

        let mut sparse_over = Vec::new();
        sparse_over.push(1u8);
        sparse_over.extend_from_slice(&over.to_le_bytes());
        let crc_s = crc32c(&sparse_over);
        sparse_over.extend_from_slice(&crc_s.to_le_bytes());
        assert!(matches!(
            format::decode_doc_len_block("over_sparse.seg", &sparse_over, &unlimited),
            Err(Error::StorageCorrupted(_))
        ));

        // Valid dense block of 512 docs must fail under a tiny MemoryManager budget.
        let mut dense_ok = Vec::new();
        dense_ok.push(0u8);
        dense_ok.extend_from_slice(&0u64.to_le_bytes());
        dense_ok.extend_from_slice(&512u32.to_le_bytes());
        for _ in 0..512 {
            dense_ok.extend_from_slice(&5u16.to_le_bytes());
        }
        let n_sub = 512usize.div_ceil(1 << WAND_BLOCK_SHIFT) as u16;
        dense_ok.extend_from_slice(&n_sub.to_le_bytes());
        for _ in 0..n_sub {
            dense_ok.extend_from_slice(&5u16.to_le_bytes());
        }
        let crc_ok = crc32c(&dense_ok);
        dense_ok.extend_from_slice(&crc_ok.to_le_bytes());
        let tiny = MemoryManager::new(256);
        assert!(matches!(
            format::decode_doc_len_block("tiny.seg", &dense_ok, &tiny),
            Err(Error::MemoryBudgetExceeded { .. })
        ));

        // 2. Build a real FTS segment with many tied docs; test dict metering, verify cancel,
        //    TopKState::ties metering, and overlay_corpus_stats cancellation.
        let vfs = SimVfs::new(0x1337);
        let idx = IndexId::new(1);
        let tbl = TableId::new(1);
        let cols = vec![ColumnId::new(1)];
        let mut bulk = FtsBulkBuilder64::new();
        for doc_id in 0..200u64 {
            bulk.add_doc(doc_id, "", &format!("alpha term{doc_id:03}"));
        }
        let shard = bulk.into_sorted_shard();
        let base_ref = format::write_fts_shards_to_segment(
            &vfs,
            FileId(1),
            idx,
            tbl,
            &cols,
            vec![shard],
            true,
            Timestamp::new(1),
        )
        .expect("write base");
        let expect = format::FtsSegmentExpect {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            is_base: true,
        };
        let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());
        let reader = Arc::new(
            format::FtsSegmentReader::open(&vfs, &base_ref, &expect, Arc::clone(&cache))
                .expect("open"),
        );

        // `verify_all_blocks_cancellable` aborts immediately on cancel.
        let err = reader
            .verify_all_blocks_cancellable(&|| {
                Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
            })
            .expect_err("verify must cancel");
        assert!(matches!(err, Error::QueryCancelled { .. }));

        // `read_dict_block_uncached` fails under tight MemoryManager budget.
        let tiny_reader = format::FtsSegmentReader::open_uncached(
            &vfs,
            &base_ref,
            &expect,
            MemoryManager::new(256),
        );
        if let Ok(r) = tiny_reader {
            assert!(matches!(
                r.read_dict_block_uncached(0),
                Err(Error::MemoryBudgetExceeded { .. })
            ));
        }

        // `TopKState::ties` metered against Resources: 200 identical-score docs for "alpha" with
        // limit=1 + include_ties=true must reject under a 128-byte budget and release cleanly.
        let snap = eval::FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols,
            base: Some(Arc::clone(&reader)),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            lower: Timestamp::ZERO,
            upper: Timestamp::new(1),
        };
        let tight_res = BudgetRes {
            budget: 128,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        };
        let err = snap
            .search_top_k_with_ties("alpha", None, 1, &tight_res)
            .expect_err("200 tied docs must exceed 128B TopKState budget");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(tight_res.used.load(Ordering::Relaxed), 0);

        // `overlay_corpus_stats` honors cooperative cancellation.
        let mut aff = Candidates::new();
        for doc_id in 0..200u64 {
            aff.insert(doc_id);
        }
        let cancel_res = BudgetRes {
            budget: 1024 * 1024,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(true),
        };
        let err = snap
            .search_with_overlay("alpha", None, 10, &aff, &FtsDelta::empty(), &cancel_res)
            .expect_err("cancelled overlay search must fail");
        assert!(matches!(err, Error::QueryCancelled { .. }));
    }

    #[test]
    fn fts_meta_budget_long_non_ascii_typos_and_search_bounds() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use rizzdb_core::ctx::Resources;
        use rizzdb_core::{ColumnId, Error, IndexId, TableId};
        use rizzdb_log::SimVfs;
        use rizzdb_log::files::FileId;

        use crate::segment::cache::{NoopSegmentCache, SegmentCache};

        struct BudgetRes {
            budget: usize,
            used: AtomicUsize,
            cancelled: AtomicBool,
        }
        impl Resources for BudgetRes {
            fn check_cancel(&self) -> rizzdb_core::Result<()> {
                if self.cancelled.load(Ordering::Relaxed) {
                    return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
                }
                Ok(())
            }
            fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
                let next = self.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
                if next > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: next,
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }

        let vfs = SimVfs::new(0x4242);
        let idx = IndexId::new(2);
        let tbl = TableId::new(2);
        let cols = vec![ColumnId::new(1)];

        // Base segment: long (>30B) ASCII token, non-ASCII UTF-8 token, and 20 typo variants
        // `term00`..`term19` (`term` + 2 digits, 1-edit from `term1a`? Use `cat00`..`cat19` vs `cat0`?
        // Easier: 20 single-char substitutions of `alpha`: `blpha`..`ulpha` are all edit distance 1 from `zlpha`!).
        let mut base_bulk = FtsBulkBuilder64::new();
        base_bulk.add_doc(1, "", "supercalifragilisticexpialidocious quick brown fox");
        base_bulk.add_doc(2, "", "cafélatte espresso");
        for i in 0..10u8 {
            let lead = (b'a' + i) as char;
            base_bulk.add_doc(
                10 + u64::from(i),
                "",
                &format!("{lead}lpha quick brown fox"),
            );
        }
        let base_ref = format::write_fts_shards_to_segment(
            &vfs,
            FileId(10),
            idx,
            tbl,
            &cols,
            vec![base_bulk.into_sorted_shard()],
            true,
            Timestamp::new(1),
        )
        .expect("write base");

        let expect = format::FtsSegmentExpect {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            is_base: true,
        };

        // 1. `open_segment` + `decode_meta` enforces MemoryManager Query budget.
        let err = format::FtsSegmentReader::open_uncached(
            &vfs,
            &base_ref,
            &expect,
            MemoryManager::new(64),
        )
        .expect_err("segment open with 64B budget must reject oversized metadata");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));

        let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());
        let base_reader = Arc::new(
            format::FtsSegmentReader::open(&vfs, &base_ref, &expect, Arc::clone(&cache))
                .expect("open base"),
        );

        // Delta layer with additional 1-edit variants (`klpha`..`tlpha`) plus another non-ASCII term.
        let mut active = FtsDelta::empty();
        let mut scratch = FtsInsertScratch::default();
        for i in 10..20u8 {
            let lead = (b'a' + i) as char;
            let body = format!("{lead}lpha quick brown fox");
            let doc = PreparedFtsDoc::from_text("", &body, &mut scratch);
            active.apply_row_change(
                Timestamp::new(2),
                &FtsRowChange {
                    row_id: 10 + u64::from(i),
                    old_doc_len: None,
                    new_doc: Some(doc),
                },
            );
        }
        let doc3 = PreparedFtsDoc::from_text("", "naïveté", &mut scratch);
        active.apply_row_change(
            Timestamp::new(2),
            &FtsRowChange {
                row_id: 3,
                old_doc_len: None,
                new_doc: Some(doc3),
            },
        );

        let snap = eval::FtsSnapshot {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            base: Some(Arc::clone(&base_reader)),
            deltas: Vec::new(),
            frozen: Vec::new(),
            active,
            lower: Timestamp::ZERO,
            upper: Timestamp::new(2),
        };

        let ok_res = BudgetRes {
            budget: 8 * 1024 * 1024,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        };

        // 2a. Long (>30B) ASCII 1-edit typo fallback matches doc 1.
        let long_hit = snap
            .search("supercalifragilisticexpialidociouz", None, 10, &ok_res)
            .expect("long typo search");
        assert!(long_hit.used_typo_fallback);
        assert_eq!(long_hit.total_hits, 1);
        assert!(long_hit.matched.contains(1));

        // 2b. Non-ASCII UTF-8 1-char typo fallback matches across both Seg (doc 2) and Delta (doc 3).
        let utf8_seg = snap
            .search("cafélatta", None, 10, &ok_res)
            .expect("non-ascii seg typo");
        assert!(utf8_seg.used_typo_fallback);
        assert_eq!(utf8_seg.total_hits, 1);
        assert!(utf8_seg.matched.contains(2));

        let utf8_delta = snap
            .search("naïvetá", None, 10, &ok_res)
            .expect("non-ascii delta typo");
        assert!(utf8_delta.used_typo_fallback);
        assert_eq!(utf8_delta.total_hits, 1);
        assert!(utf8_delta.matched.contains(3));

        // 2c. Multi-layer ASCII typo selection (`zlpha` matches 20 terms `alpha`..`tlpha`, capped at
        // MAX_TYPO_EXPANSIONS=16) deterministically picks the lexicographically smallest 16 (`alpha`..`plpha`).
        let multi_typo = snap
            .search("zlpha", None, 32, &ok_res)
            .expect("multi-layer typo");
        assert!(multi_typo.used_typo_fallback);
        assert_eq!(multi_typo.total_hits, 16);
        for i in 0..16u64 {
            assert!(
                multi_typo.matched.contains(10 + i),
                "expected lexicographically smallest typo doc {}",
                10 + i
            );
        }
        for i in 16..20u64 {
            assert!(
                !multi_typo.matched.contains(10 + i),
                "unexpected doc {} beyond top-16 lexicographic cap",
                10 + i
            );
        }
        assert_eq!(ok_res.used.load(Ordering::Relaxed), 0);

        // 3. Phrase query and search reject cleanly under tiny budget and honor cancellation.
        let tiny_res = BudgetRes {
            budget: 32,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        };
        let err = snap
            .search("\"quick brown fox\"", None, 10, &tiny_res)
            .expect_err("tiny budget must reject phrase search");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(tiny_res.used.load(Ordering::Relaxed), 0);

        let cancel_res = BudgetRes {
            budget: 8 * 1024 * 1024,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(true),
        };
        let err = snap
            .search("zlpha", None, 10, &cancel_res)
            .expect_err("cancelled typo search must abort");
        assert!(matches!(err, Error::QueryCancelled { .. }));
    }

    #[test]
    fn fts_streaming_merge_and_verify_bypass_query_budget_and_preserve_positions() {
        use std::sync::Arc;

        use rizzdb_core::{ColumnId, IndexId, MemoryManager, MemoryShares, TableId, Timestamp};
        use rizzdb_log::SimVfs;
        use rizzdb_log::files::FileId;

        use crate::segment::cache::{NoopSegmentCache, SegmentCache};

        let vfs = SimVfs::new(0x55a1);
        let idx = IndexId::new(1);
        let tbl = TableId::new(1);
        let cols = vec![ColumnId::new(0)];
        let rep_body = "tok ".repeat(600); // 600 positions per doc

        // Segment 1: docs 1..=20 (12,000 positions = 48 KiB uncompressed `Vec<u32>`).
        let mut d1 = FtsDelta::empty();
        let mut scratch = FtsInsertScratch::default();
        for doc_id in 1..=20u64 {
            let doc = PreparedFtsDoc::from_text("", &format!("d{doc_id} {rep_body}"), &mut scratch);
            d1.apply_row_change(
                Timestamp::new(1),
                &FtsRowChange {
                    row_id: doc_id,
                    old_doc_len: None,
                    new_doc: Some(doc),
                },
            );
        }
        let s1_ref = flush_fts_delta_to_segment(
            &vfs,
            FileId(1),
            idx,
            tbl,
            &cols,
            &d1,
            true,
            Timestamp::ZERO,
            Timestamp::ZERO,
        )
        .expect("write seg 1");

        // Segment 2: overwrite docs 1..=5 with distinct token, delete doc 6, add docs 21..=30.
        let mut d2 = FtsDelta::empty();
        for doc_id in 1..=5u64 {
            let doc = PreparedFtsDoc::from_text("", &format!("over{doc_id} tok"), &mut scratch);
            d2.apply_row_change(
                Timestamp::new(2),
                &FtsRowChange {
                    row_id: doc_id,
                    old_doc_len: Some(601),
                    new_doc: Some(doc),
                },
            );
        }
        d2.apply_row_change(
            Timestamp::new(2),
            &FtsRowChange {
                row_id: 6,
                old_doc_len: Some(601),
                new_doc: None,
            },
        );
        for doc_id in 21..=30u64 {
            let doc = PreparedFtsDoc::from_text("", &format!("d{doc_id} {rep_body}"), &mut scratch);
            d2.apply_row_change(
                Timestamp::new(2),
                &FtsRowChange {
                    row_id: doc_id,
                    old_doc_len: None,
                    new_doc: Some(doc),
                },
            );
        }
        let s2_ref = flush_fts_delta_to_segment(
            &vfs,
            FileId(2),
            idx,
            tbl,
            &cols,
            &d2,
            false,
            Timestamp::new(1),
            Timestamp::ZERO,
        )
        .expect("write seg 2");

        // Tiny `Query` share (4 KiB << 58 KiB uncompressed merged `PositionList64`), while
        // `Cache` / `MaintenanceRecovery` have plenty of headroom: compaction and `verify` must
        // succeed via zero-expansion streaming position merge without touching `Query` budget.
        let tight_query_shares = MemoryShares::from_budget(4 << 20).with_query(4 * 1024);
        let tight_mem = MemoryManager::with_shares(4 << 20, tight_query_shares);
        let tight_cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::new(tight_mem));
        let expect_base = FtsSegmentExpect {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            is_base: true,
        };
        let expect_delta = FtsSegmentExpect {
            index: idx,
            table: tbl,
            columns: cols.clone(),
            is_base: false,
        };
        let r1 = FtsSegmentReader::open(&vfs, &s1_ref, &expect_base, Arc::clone(&tight_cache))
            .expect("open seg 1");
        let r2 = Arc::new(
            FtsSegmentReader::open(&vfs, &s2_ref, &expect_delta, Arc::clone(&tight_cache))
                .expect("open seg 2"),
        );

        let merged_ref = merge_fts_segments(
            &vfs,
            FileId(3),
            idx,
            tbl,
            &cols,
            Some(&r1),
            &[r2],
            true,
            Timestamp::new(2),
        )
        .expect("streaming merge must bypass Query budget and avoid PositionList64 expansion");

        let rm_tight =
            FtsSegmentReader::open(&vfs, &merged_ref, &expect_base, Arc::clone(&tight_cache))
                .expect("open merged under tight Query share");
        rm_tight
            .verify_all_blocks()
            .expect("verify_all_blocks must validate positions in O(1) RAM");

        // Read back with unlimited cache to verify exact merged positions and masking parity.
        let ok_cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());
        let rm = FtsSegmentReader::open(&vfs, &merged_ref, &expect_base, ok_cache)
            .expect("open merged with full cache");
        let tok_entry = rm
            .lookup_term("tok")
            .expect("lookup tok")
            .expect("tok present");
        let pos = rm
            .read_positions_uncached(tok_entry.all)
            .expect("decode merged positions");
        assert_eq!(pos.doc_ids.len(), 29, "docs 1..=30 minus deleted doc 6");
        assert_eq!(pos.positions_of(1), &[1], "overwritten doc 1 has 1 tok");
        assert!(pos.positions_of(6).is_empty(), "deleted doc 6 masked out");
        assert_eq!(
            pos.positions_of(7).len(),
            600,
            "surviving doc 7 kept 600 toks"
        );
        assert_eq!(pos.positions_of(30).len(), 600, "new doc 30 kept 600 toks");
    }
}
