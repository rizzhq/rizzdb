//! Arena-based parallel bulk FTS builder (`FtsBulkBuilder` and `SortedFtsShard`) streaming
//! directly to `.fts` v5 (`RZFTS\0\0\x05`) with per-document term frequencies and positions.

use std::collections::{BTreeMap, HashMap};

use rizzdb_base::sync::Arc;
use rizzdb_core::Result;
use roaring::RoaringBitmap;

use super::disk::{
    DiskAllRef, DiskTitleRef, PositionList, PostingList, SparseBlockRef, StreamWriter,
    flush_dict_block_entries, write_term_blobs_buf, write_v5_header_and_doc_lengths,
    write_v5_sparse_and_footer,
};
use super::tokenize::{FIELD_POS_GAP, TokenizeScratch};
use super::{
    DICT_BLOCK_TERMS, DeltaAllPosting, DeltaTitlePosting, FtsIndex, MAX_DENSE_DOC_LENGTHS,
    PostingSet,
};

/// Fast deterministic 32-bit hash with full avalanche (including on sequential ASCII suffixes
/// such as `sku-00000001`).
#[inline]
pub(super) fn hash_term32(bytes: &[u8]) -> u32 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (bytes.len() as u64);
    let mut i = 0usize;
    while i + 8 <= bytes.len() {
        let word = u64::from_le_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 8;
    }
    if i + 4 <= bytes.len() {
        let word = u64::from(u32::from_le_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
        ]));
        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        i += 4;
    }
    while i < bytes.len() {
        h = (h.rotate_left(5) ^ u64::from(bytes[i])).wrapping_mul(K);
        i += 1;
    }
    // SplitMix64 finalizer so low and high bits both have full entropy.
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    (h ^ (h >> 32)) as u32
}

/// First 8 UTF-8 bytes packed big-endian (zero-padded on the right) as an order-preserving
/// sort prefix key for lexicographic term sorting.
#[inline]
fn prefix_key8(bytes: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    let n = bytes.len().min(8);
    buf[..n].copy_from_slice(&bytes[..n]);
    u64::from_be_bytes(buf)
}

struct BulkGeneralPostings {
    all: PostingSet,
    all_extra_tf: Vec<(u32, u16)>,
    title: Option<PostingSet>,
    title_extra_tf: Vec<(u32, u16)>,
    /// `(doc_id, pos)` occurrences; sorted before serialization/conversion.
    positions: Vec<(u32, u32)>,
}

/// Compact per-term posting staging inside [`FtsBulkBuilder`]: singleton terms (`df == 1, tf == 1`,
/// such as unique SKUs) stay inline without allocating a `RoaringBitmap` or position vector.
enum BulkPostings {
    Empty,
    BothOne { doc_id: u32, pos: u32 },
    BodyOne { doc_id: u32, pos: u32 },
    General(Box<BulkGeneralPostings>),
}

impl BulkPostings {
    #[inline]
    fn add_doc_term(&mut self, doc_id: u32, positions: &[u32], tf_title: u16) {
        debug_assert!(!positions.is_empty());
        let tf_all = positions.len().min(u16::MAX as usize) as u16;
        match self {
            Self::Empty => {
                if tf_all == 1 && (tf_title == 0 || tf_title == 1) {
                    *self = if tf_title == 1 {
                        Self::BothOne {
                            doc_id,
                            pos: positions[0],
                        }
                    } else {
                        Self::BodyOne {
                            doc_id,
                            pos: positions[0],
                        }
                    };
                } else {
                    let mut g = Box::new(BulkGeneralPostings {
                        all: PostingSet::One(doc_id),
                        all_extra_tf: if tf_all >= 2 {
                            vec![(doc_id, tf_all)]
                        } else {
                            Vec::new()
                        },
                        title: (tf_title > 0).then_some(PostingSet::One(doc_id)),
                        title_extra_tf: if tf_title >= 2 {
                            vec![(doc_id, tf_title)]
                        } else {
                            Vec::new()
                        },
                        positions: positions.iter().map(|&p| (doc_id, p)).collect(),
                    });
                    let _ = &mut g;
                    *self = Self::General(g);
                }
            }
            Self::BothOne {
                doc_id: prev_doc,
                pos: prev_pos,
            } => {
                let (pd, pp) = (*prev_doc, *prev_pos);
                let mut all = PostingSet::One(pd);
                all.insert_sorted(doc_id);
                let mut title = PostingSet::One(pd);
                if tf_title > 0 {
                    title.insert_sorted(doc_id);
                }
                let mut all_extra_tf = Vec::new();
                if tf_all >= 2 {
                    all_extra_tf.push((doc_id, tf_all));
                }
                let mut title_extra_tf = Vec::new();
                if tf_title >= 2 {
                    title_extra_tf.push((doc_id, tf_title));
                }
                let mut pos_vec = Vec::with_capacity(1 + positions.len());
                pos_vec.push((pd, pp));
                pos_vec.extend(positions.iter().map(|&p| (doc_id, p)));
                *self = Self::General(Box::new(BulkGeneralPostings {
                    all,
                    all_extra_tf,
                    title: Some(title),
                    title_extra_tf,
                    positions: pos_vec,
                }));
            }
            Self::BodyOne {
                doc_id: prev_doc,
                pos: prev_pos,
            } => {
                let (pd, pp) = (*prev_doc, *prev_pos);
                let mut all = PostingSet::One(pd);
                all.insert_sorted(doc_id);
                let title = (tf_title > 0).then_some(PostingSet::One(doc_id));
                let mut all_extra_tf = Vec::new();
                if tf_all >= 2 {
                    all_extra_tf.push((doc_id, tf_all));
                }
                let mut title_extra_tf = Vec::new();
                if tf_title >= 2 {
                    title_extra_tf.push((doc_id, tf_title));
                }
                let mut pos_vec = Vec::with_capacity(1 + positions.len());
                pos_vec.push((pd, pp));
                pos_vec.extend(positions.iter().map(|&p| (doc_id, p)));
                *self = Self::General(Box::new(BulkGeneralPostings {
                    all,
                    all_extra_tf,
                    title,
                    title_extra_tf,
                    positions: pos_vec,
                }));
            }
            Self::General(g) => {
                g.all.insert_sorted(doc_id);
                if tf_all >= 2 {
                    g.all_extra_tf.push((doc_id, tf_all));
                }
                if tf_title > 0 {
                    match &mut g.title {
                        Some(tps) => tps.insert_sorted(doc_id),
                        None => g.title = Some(PostingSet::One(doc_id)),
                    }
                    if tf_title >= 2 {
                        g.title_extra_tf.push((doc_id, tf_title));
                    }
                }
                g.positions.extend(positions.iter().map(|&p| (doc_id, p)));
            }
        }
    }

    fn into_general(self) -> Option<BulkGeneralPostings> {
        match self {
            Self::Empty => None,
            Self::BothOne { doc_id, pos } => Some(BulkGeneralPostings {
                all: PostingSet::One(doc_id),
                all_extra_tf: Vec::new(),
                title: Some(PostingSet::One(doc_id)),
                title_extra_tf: Vec::new(),
                positions: vec![(doc_id, pos)],
            }),
            Self::BodyOne { doc_id, pos } => Some(BulkGeneralPostings {
                all: PostingSet::One(doc_id),
                all_extra_tf: Vec::new(),
                title: None,
                title_extra_tf: Vec::new(),
                positions: vec![(doc_id, pos)],
            }),
            Self::General(g) => Some(*g),
        }
    }

    fn merge_from(&mut self, other: Self) {
        if matches!(other, Self::Empty) {
            return;
        }
        if matches!(self, Self::Empty) {
            *self = other;
            return;
        }
        let Some(mut a) = std::mem::replace(self, Self::Empty).into_general() else {
            *self = other;
            return;
        };
        let Some(b) = other.into_general() else {
            *self = Self::General(Box::new(a));
            return;
        };
        merge_posting_sets(&mut a.all, b.all);
        a.all_extra_tf.extend(b.all_extra_tf);
        match (&mut a.title, b.title) {
            (Some(at), Some(bt)) => merge_posting_sets(at, bt),
            (None, Some(bt)) => a.title = Some(bt),
            (_, None) => {}
        }
        a.title_extra_tf.extend(b.title_extra_tf);
        a.positions.extend(b.positions);
        *self = Self::General(Box::new(a));
    }
}

pub(super) fn merge_posting_sets(dst: &mut PostingSet, src: PostingSet) {
    match (dst, src) {
        (dst @ PostingSet::One(_), PostingSet::One(b)) => {
            if let PostingSet::One(a) = *dst
                && a != b
            {
                let mut bm = RoaringBitmap::new();
                bm.insert(a);
                bm.insert(b);
                *dst = PostingSet::Many(bm);
            }
        }
        (dst @ PostingSet::One(_), PostingSet::Many(mut bm)) => {
            if let PostingSet::One(a) = *dst {
                bm.insert(a);
                *dst = PostingSet::Many(bm);
            }
        }
        (PostingSet::Many(bm), PostingSet::One(b)) => {
            bm.insert(b);
        }
        (PostingSet::Many(a), PostingSet::Many(b)) => {
            *a |= b;
        }
    }
}

fn build_position_list_from_pairs(pairs: &[(u32, u32)]) -> PositionList {
    if pairs.is_empty() {
        return PositionList::default();
    }
    let mut sorted = pairs.to_vec();
    sorted.sort_unstable();
    let mut doc_ids = Vec::new();
    let mut offsets = Vec::new();
    let mut positions = Vec::with_capacity(sorted.len());
    offsets.push(0);
    let mut i = 0usize;
    while i < sorted.len() {
        let d = sorted[i].0;
        doc_ids.push(d);
        while i < sorted.len() && sorted[i].0 == d {
            positions.push(sorted[i].1);
            i += 1;
        }
        offsets.push(positions.len() as u32);
    }
    PositionList {
        doc_ids,
        offsets,
        positions,
    }
}

fn write_bulk_postings<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    postings: &BulkPostings,
    tmp: &mut Vec<u8>,
) -> Result<Option<(DiskAllRef, Option<DiskTitleRef>)>> {
    match postings {
        BulkPostings::Empty => Ok(None),
        BulkPostings::BothOne { doc_id, pos } => Ok(Some((
            DiskAllRef::Singleton {
                doc_id: *doc_id,
                pos: *pos,
            },
            Some(DiskTitleRef::SameAsAll),
        ))),
        BulkPostings::BodyOne { doc_id, pos } => Ok(Some((
            DiskAllRef::Singleton {
                doc_id: *doc_id,
                pos: *pos,
            },
            None,
        ))),
        BulkPostings::General(g) => {
            let mut all_extra = g.all_extra_tf.clone();
            all_extra.sort_unstable_by_key(|&(d, _)| d);
            let all_pl = PostingList::from_parts(g.all.to_bitmap(), all_extra);
            let pos_list = build_position_list_from_pairs(&g.positions);
            let title_pl = g.title.as_ref().map(|tps| {
                let mut t_extra = g.title_extra_tf.clone();
                t_extra.sort_unstable_by_key(|&(d, _)| d);
                PostingList::from_parts(tps.to_bitmap(), t_extra)
            });
            write_term_blobs_buf(w, &all_pl, &pos_list, title_pl.as_ref(), tmp)
        }
    }
}

const EMPTY_BUCKET: u32 = u32::MAX;

struct TermEntry {
    postings: BulkPostings,
    off: u32,
    len: u32,
}

/// Arena-backed open-addressed hash table mapping unique UTF-8 terms to [`BulkPostings`] with
/// zero per-term `Box<str>` heap allocations and single-probe insert.
#[derive(Default)]
struct BulkTermTable {
    arena: String,
    entries: Vec<TermEntry>,
    hashes: Vec<u32>,
    buckets: Vec<u32>,
}

impl BulkTermTable {
    #[cold]
    fn grow(&mut self) {
        let new_cap = (self.buckets.len() * 2).max(1024);
        let mask = new_cap - 1;
        let mut new_buckets = vec![EMPTY_BUCKET; new_cap];
        for (id, &h) in self.hashes.iter().enumerate() {
            let mut slot = (h as usize) & mask;
            while new_buckets[slot] != EMPTY_BUCKET {
                slot = (slot + 1) & mask;
            }
            new_buckets[slot] = id as u32;
        }
        self.buckets = new_buckets;
    }

    #[inline]
    fn intern(&mut self, h: u32, tok: &str) -> u32 {
        if (self.entries.len() + 1) * 20 >= self.buckets.len() * 13 {
            self.grow();
        }
        let mask = self.buckets.len() - 1;
        let mut slot = (h as usize) & mask;
        loop {
            let id = self.buckets[slot];
            if id == EMPTY_BUCKET {
                let new_id = self.entries.len() as u32;
                let off = u32::try_from(self.arena.len()).expect("FTS term arena exceeds 4 GiB");
                let len = u32::try_from(tok.len()).expect("FTS term exceeds 4 GiB");
                self.arena.push_str(tok);
                self.entries.push(TermEntry {
                    postings: BulkPostings::Empty,
                    off,
                    len,
                });
                self.hashes.push(h);
                self.buckets[slot] = new_id;
                return new_id;
            }
            let idx = id as usize;
            if self.hashes[idx] == h {
                let e = &self.entries[idx];
                let start = e.off as usize;
                if &self.arena[start..start + e.len as usize] == tok {
                    return id;
                }
            }
            slot = (slot + 1) & mask;
        }
    }
}

/// A finalized, lexicographically sorted FTS bulk shard produced by
/// [`FtsBulkBuilder::into_sorted_shard`] for parallel sharded builds and K-way v5 streaming
/// via [`FtsBulkBuilder::write_merged_with_ts`].
pub struct SortedFtsShard {
    arena: String,
    entries: Vec<TermEntry>,
    order: Vec<(u64, u32)>,
    doc_lengths: Vec<u16>,
    sparse_doc_lengths: HashMap<u32, u16>,
    doc_count: u64,
    total_doc_len: u64,
}

impl SortedFtsShard {
    #[inline]
    fn term_str(&self, id: u32) -> &str {
        let e = &self.entries[id as usize];
        &self.arena[e.off as usize..e.off as usize + e.len as usize]
    }

    #[inline]
    fn term_bytes(&self, id: u32) -> &[u8] {
        self.term_str(id).as_bytes()
    }
}

/// Fast single-pass bulk builder for [`FtsIndex`] over unique snapshot documents.
///
/// Stages postings (bitmaps, per-document term frequencies, and token positions) in a single
/// arena-backed hash table with reusable tokenization buffers and streams directly to format v5
/// (`RZFTS\0\0\x05`) via one prefix-keyed sort at finish.
#[derive(Default)]
pub struct FtsBulkBuilder {
    terms: BulkTermTable,
    doc_lengths: Vec<u16>,
    sparse_doc_lengths: HashMap<u32, u16>,
    doc_count: u64,
    total_doc_len: u64,
    scratch: TokenizeScratch,
    /// `(term_id, pos, is_title)` accumulator for the streaming `begin_doc`..`finish_doc` API.
    doc_term_ids: Vec<(u32, u32, bool)>,
    /// Reusable per-term position scratch for `finish_doc` / `add_doc`.
    term_pos_scratch: Vec<u32>,
    /// Streaming position cursor across `add_text_field` / `add_interned_terms`.
    cur_pos: u32,
    /// Total word slots emitted for the active document.
    cur_word_slots: u32,
    /// Last field kind emitted in the active document (`None` before first non-empty field).
    last_is_title: Option<bool>,
}

impl FtsBulkBuilder {
    /// Creates an empty bulk builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Approximate heap bytes currently held by this bulk builder (O(1) estimate covering term
    /// arena, hash table, doc-length arrays, and accumulated postings/positions).
    pub fn estimated_bytes(&self) -> usize {
        let terms_bytes = self
            .terms
            .arena
            .capacity()
            .saturating_add(self.terms.entries.capacity() * std::mem::size_of::<TermEntry>())
            .saturating_add(self.terms.hashes.capacity() * std::mem::size_of::<u32>())
            .saturating_add(self.terms.buckets.capacity() * std::mem::size_of::<u32>());
        let doc_bytes = (self.doc_lengths.capacity() * std::mem::size_of::<u16>())
            .saturating_add(self.sparse_doc_lengths.capacity() * 16);
        let posting_bytes = usize::try_from(self.total_doc_len)
            .unwrap_or(usize::MAX)
            .saturating_mul(16);
        terms_bytes
            .saturating_add(doc_bytes)
            .saturating_add(posting_bytes)
    }

    #[inline]
    fn record_doc_len(&mut self, doc_id: u32, dl: u16) {
        let idx = doc_id as usize;
        if idx < MAX_DENSE_DOC_LENGTHS {
            if idx >= self.doc_lengths.len() {
                self.doc_lengths.resize(idx + 1, 0);
            }
            self.doc_lengths[idx] = dl;
        } else {
            self.sparse_doc_lengths.insert(doc_id, dl);
        }
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);
    }

    /// Starts accumulating fields for the next unique snapshot document.
    #[inline]
    pub fn begin_doc(&mut self) {
        self.doc_term_ids.clear();
        self.cur_pos = 0;
        self.cur_word_slots = 0;
        self.last_is_title = None;
    }

    #[inline]
    fn prepare_field_pos(&mut self, is_title: bool) -> u32 {
        if let Some(prev_is_title) = self.last_is_title
            && prev_is_title != is_title
        {
            self.cur_pos = self.cur_pos.saturating_add(FIELD_POS_GAP);
        }
        self.cur_pos
    }

    /// Tokenizes `text`, interns every token into this builder's vocabulary, and appends
    /// `(term_id, rel_pos)` pairs to `out` (for caching dictionary-encoded column entries once
    /// per distinct code instead of re-tokenizing per row).
    pub fn intern_text_into(&mut self, text: &str, out: &mut Vec<(u32, u32)>) {
        if text.is_empty() {
            return;
        }
        self.scratch.clear();
        let _slots = self.scratch.tokenize_field(text, false, 0);
        let tok_buf = &self.scratch.tok_buf;
        for &(h, s, e, rel_pos, _) in &self.scratch.doc_tokens {
            let tok = &tok_buf[s as usize..e as usize];
            out.push((self.terms.intern(h, tok), rel_pos));
        }
    }

    /// Appends pre-interned `(term_id, rel_pos)` pairs (produced by [`Self::intern_text_into`])
    /// to the current document started with [`Self::begin_doc`].
    #[inline]
    pub fn add_interned_terms(&mut self, terms: &[(u32, u32)], is_title: bool) {
        if terms.is_empty() {
            return;
        }
        let base_pos = self.prepare_field_pos(is_title);
        let mut max_rel = 0u32;
        for &(id, rel_pos) in terms {
            if rel_pos > max_rel {
                max_rel = rel_pos;
            }
            self.doc_term_ids
                .push((id, base_pos.saturating_add(rel_pos), is_title));
        }
        let slots = max_rel.saturating_add(1);
        self.cur_pos = self.cur_pos.saturating_add(slots);
        self.cur_word_slots = self.cur_word_slots.saturating_add(slots);
        self.last_is_title = Some(is_title);
    }

    /// Tokenizes `text` and appends its interned tokens and positions to the current document
    /// started with [`Self::begin_doc`].
    pub fn add_text_field(&mut self, text: &str, is_title: bool) {
        if text.is_empty() {
            return;
        }
        let base_pos = self.prepare_field_pos(is_title);
        self.scratch.clear();
        let slots = self.scratch.tokenize_field(text, is_title, base_pos);
        if slots == 0 {
            return;
        }
        let tok_buf = &self.scratch.tok_buf;
        for &(h, s, e, pos, _) in &self.scratch.doc_tokens {
            let tok = &tok_buf[s as usize..e as usize];
            let id = self.terms.intern(h, tok);
            self.doc_term_ids.push((id, pos, is_title));
        }
        self.cur_pos = self.cur_pos.saturating_add(slots);
        self.cur_word_slots = self.cur_word_slots.saturating_add(slots);
        self.last_is_title = Some(is_title);
    }

    /// Groups accumulated `(term_id, pos, is_title)` tokens by term (deduping identical
    /// `(term_id, pos)` pairs from same-slot compound emission), records exact `tf` and sorted
    /// positions per term, and stores the document's word-slot length for `doc_id`.
    pub fn finish_doc(&mut self, doc_id: u32) {
        self.doc_term_ids.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        self.doc_term_ids
            .dedup_by(|later, earlier| later.0 == earlier.0 && later.1 == earlier.1);

        let mut i = 0usize;
        while i < self.doc_term_ids.len() {
            let id = self.doc_term_ids[i].0;
            self.term_pos_scratch.clear();
            let mut tf_title: u32 = 0;
            while i < self.doc_term_ids.len() && self.doc_term_ids[i].0 == id {
                let (_, pos, is_title) = self.doc_term_ids[i];
                self.term_pos_scratch.push(pos);
                if is_title {
                    tf_title = tf_title.saturating_add(1);
                }
                i += 1;
            }
            let tf_title_u16 = tf_title.min(u32::from(u16::MAX)) as u16;
            self.terms.entries[id as usize].postings.add_doc_term(
                doc_id,
                &self.term_pos_scratch,
                tf_title_u16,
            );
        }
        let dl = self.cur_word_slots.max(1).min(u32::from(u16::MAX)) as u16;
        self.record_doc_len(doc_id, dl);
    }

    /// Indexes one unique snapshot document `doc_id` with `title` (2× BM25 boost) and `body`.
    pub fn add_doc(&mut self, doc_id: u32, title: &str, body: &str) {
        self.scratch.clear();
        let title_slots = self.scratch.tokenize_field(title, true, 0);
        let body_base = if title_slots > 0 {
            title_slots.saturating_add(FIELD_POS_GAP)
        } else {
            0
        };
        let body_slots = self.scratch.tokenize_field(body, false, body_base);
        let total_slots = title_slots.saturating_add(body_slots);

        let tok_buf = &self.scratch.tok_buf;
        self.scratch.doc_tokens.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    tok_buf[a.1 as usize..a.2 as usize].cmp(&tok_buf[b.1 as usize..b.2 as usize])
                })
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| b.4.cmp(&a.4))
        });
        self.scratch.doc_tokens.dedup_by(|later, earlier| {
            later.0 == earlier.0
                && later.3 == earlier.3
                && tok_buf[later.1 as usize..later.2 as usize]
                    == tok_buf[earlier.1 as usize..earlier.2 as usize]
        });

        let mut i = 0usize;
        while i < self.scratch.doc_tokens.len() {
            let (h, s, e, _, _) = self.scratch.doc_tokens[i];
            let tok = &tok_buf[s as usize..e as usize];
            let term_id = self.terms.intern(h, tok);
            self.term_pos_scratch.clear();
            let mut tf_title: u32 = 0;
            while i < self.scratch.doc_tokens.len() {
                let (h2, s2, e2, pos, is_title) = self.scratch.doc_tokens[i];
                if h2 != h || &tok_buf[s2 as usize..e2 as usize] != tok {
                    break;
                }
                self.term_pos_scratch.push(pos);
                if is_title {
                    tf_title = tf_title.saturating_add(1);
                }
                i += 1;
            }
            let tf_title_u16 = tf_title.min(u32::from(u16::MAX)) as u16;
            self.terms.entries[term_id as usize].postings.add_doc_term(
                doc_id,
                &self.term_pos_scratch,
                tf_title_u16,
            );
        }

        let dl = total_slots.max(1).min(u32::from(u16::MAX)) as u16;
        self.record_doc_len(doc_id, dl);
    }

    /// Finalizes this shard by dropping hash tables and sorting its term vocabulary
    /// lexicographically (prefix-keyed), ready for single- or multi-shard v5 streaming via
    /// [`FtsBulkBuilder::write_merged_with_ts`].
    pub fn into_sorted_shard(self) -> SortedFtsShard {
        let BulkTermTable {
            arena,
            entries,
            hashes,
            buckets,
        } = self.terms;
        drop(hashes);
        drop(buckets);

        let mut order: Vec<(u64, u32)> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let s = e.off as usize;
                let pk = prefix_key8(&arena.as_bytes()[s..s + e.len as usize]);
                (pk, i as u32)
            })
            .collect();
        order.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                let ea = &entries[a.1 as usize];
                let eb = &entries[b.1 as usize];
                let sa = &arena.as_bytes()[ea.off as usize..ea.off as usize + ea.len as usize];
                let sb = &arena.as_bytes()[eb.off as usize..eb.off as usize + eb.len as usize];
                sa.cmp(sb)
            })
        });

        SortedFtsShard {
            arena,
            entries,
            order,
            doc_lengths: self.doc_lengths,
            sparse_doc_lengths: self.sparse_doc_lengths,
            doc_count: self.doc_count,
            total_doc_len: self.total_doc_len,
        }
    }

    /// Streams one or more pre-sorted disjoint-document [`SortedFtsShard`]s directly into a
    /// format v5 (`RZFTS\0\0\x05`) byte sink via K-way merge, producing byte-for-byte identical
    /// output to building a single [`FtsBulkBuilder`].
    ///
    /// # Errors
    ///
    /// Propagates sink I/O errors.
    pub fn write_merged_with_ts<F>(
        mut shards: Vec<SortedFtsShard>,
        persisted_ts: u64,
        mut sink: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8]) -> Result<()>,
    {
        let mut doc_lengths: Vec<u16> = Vec::new();
        let mut sparse_doc_lengths: HashMap<u32, u16> = HashMap::new();
        let mut doc_count: u64 = 0;
        let mut total_doc_len: u64 = 0;
        for shard in &mut shards {
            doc_count += shard.doc_count;
            total_doc_len += shard.total_doc_len;
            if doc_lengths.is_empty() {
                doc_lengths = std::mem::take(&mut shard.doc_lengths);
            } else {
                if shard.doc_lengths.len() > doc_lengths.len() {
                    doc_lengths.resize(shard.doc_lengths.len(), 0);
                }
                for (i, &dl) in shard.doc_lengths.iter().enumerate() {
                    if dl != 0 {
                        doc_lengths[i] = dl;
                    }
                }
                shard.doc_lengths = Vec::new();
            }
            if !shard.sparse_doc_lengths.is_empty() {
                sparse_doc_lengths.extend(shard.sparse_doc_lengths.drain());
            }
        }

        let mut w = StreamWriter::new(&mut sink);
        let (doc_lengths_offset, sparse_doc_lengths_count) =
            write_v5_header_and_doc_lengths(&mut w, &doc_lengths, &sparse_doc_lengths)?;
        let doc_lengths_len = doc_lengths.len() as u32;
        drop(doc_lengths);
        drop(sparse_doc_lengths);

        let mut vocab_size: u32 = 0;
        let mut sparse_index: Vec<SparseBlockRef> = Vec::new();
        let mut blk_buf: Vec<u8> = Vec::with_capacity(DICT_BLOCK_TERMS * 32 + 8);
        let mut tmp_buf: Vec<u8> = Vec::new();

        if shards.len() == 1 {
            let shard = &shards[0];
            let mut pending: Vec<(&str, DiskAllRef, Option<DiskTitleRef>)> =
                Vec::with_capacity(DICT_BLOCK_TERMS);
            for &(_, id) in &shard.order {
                let entry = &shard.entries[id as usize];
                let term =
                    &shard.arena[entry.off as usize..entry.off as usize + entry.len as usize];
                if let Some((all, title)) =
                    write_bulk_postings(&mut w, &entry.postings, &mut tmp_buf)?
                {
                    vocab_size += 1;
                    pending.push((term, all, title));
                    if pending.len() >= DICT_BLOCK_TERMS {
                        flush_dict_block_entries(
                            &mut w,
                            pending.iter().copied(),
                            &mut blk_buf,
                            &mut sparse_index,
                        )?;
                        pending.clear();
                    }
                }
            }
            if !pending.is_empty() {
                flush_dict_block_entries(
                    &mut w,
                    pending.iter().copied(),
                    &mut blk_buf,
                    &mut sparse_index,
                )?;
                pending.clear();
            }
        } else if !shards.is_empty() {
            let mut pos = vec![0usize; shards.len()];
            let mut matched: Vec<usize> = Vec::with_capacity(shards.len());
            let mut pending: Vec<(usize, u32, DiskAllRef, Option<DiskTitleRef>)> =
                Vec::with_capacity(DICT_BLOCK_TERMS);
            loop {
                matched.clear();
                let mut best_pk = u64::MAX;
                let mut best_shard = usize::MAX;
                let mut best_id = 0u32;
                for (si, shard) in shards.iter().enumerate() {
                    let p = pos[si];
                    if p >= shard.order.len() {
                        continue;
                    }
                    let (pk, id) = shard.order[p];
                    if best_shard == usize::MAX {
                        best_pk = pk;
                        best_shard = si;
                        best_id = id;
                        matched.push(si);
                    } else {
                        let ord = pk.cmp(&best_pk).then_with(|| {
                            shard
                                .term_bytes(id)
                                .cmp(shards[best_shard].term_bytes(best_id))
                        });
                        match ord {
                            std::cmp::Ordering::Less => {
                                best_pk = pk;
                                best_shard = si;
                                best_id = id;
                                matched.clear();
                                matched.push(si);
                            }
                            std::cmp::Ordering::Equal => {
                                matched.push(si);
                            }
                            std::cmp::Ordering::Greater => {}
                        }
                    }
                }
                if best_shard == usize::MAX {
                    break;
                }
                let written = if matched.len() == 1 {
                    pos[best_shard] += 1;
                    write_bulk_postings(
                        &mut w,
                        &shards[best_shard].entries[best_id as usize].postings,
                        &mut tmp_buf,
                    )?
                } else {
                    let mut merged = BulkPostings::Empty;
                    for &si in &matched {
                        let id = shards[si].order[pos[si]].1;
                        pos[si] += 1;
                        let part = std::mem::replace(
                            &mut shards[si].entries[id as usize].postings,
                            BulkPostings::Empty,
                        );
                        merged.merge_from(part);
                    }
                    write_bulk_postings(&mut w, &merged, &mut tmp_buf)?
                };
                if let Some((all, title)) = written {
                    vocab_size += 1;
                    pending.push((best_shard, best_id, all, title));
                    if pending.len() >= DICT_BLOCK_TERMS {
                        flush_dict_block_entries(
                            &mut w,
                            pending
                                .iter()
                                .map(|&(si, eid, a, t)| (shards[si].term_str(eid), a, t)),
                            &mut blk_buf,
                            &mut sparse_index,
                        )?;
                        pending.clear();
                    }
                }
            }
            if !pending.is_empty() {
                flush_dict_block_entries(
                    &mut w,
                    pending
                        .iter()
                        .map(|&(si, eid, a, t)| (shards[si].term_str(eid), a, t)),
                    &mut blk_buf,
                    &mut sparse_index,
                )?;
                pending.clear();
            }
        }

        write_v5_sparse_and_footer(
            &mut w,
            persisted_ts,
            doc_count,
            total_doc_len,
            doc_lengths_len,
            doc_lengths_offset,
            sparse_doc_lengths_count,
            vocab_size,
            &sparse_index,
        )
    }

    /// Streams this bulk-built index and its `persisted_ts` directly into a format v5
    /// (`RZFTS\0\0\x05`) byte sink, consuming the builder so staging memory is freed on return.
    ///
    /// # Errors
    ///
    /// Propagates sink I/O errors.
    pub fn write_with_ts<F>(self, persisted_ts: u64, sink: F) -> Result<()>
    where
        F: FnMut(&[u8]) -> Result<()>,
    {
        Self::write_merged_with_ts(vec![self.into_sorted_shard()], persisted_ts, sink)
    }

    /// Encodes this bulk-built index into a format v5 (`RZFTS\0\0\x05`) byte buffer.
    pub fn encode_with_ts(self, persisted_ts: u64) -> Vec<u8> {
        let mut out = Vec::new();
        let _ = self.write_with_ts(persisted_ts, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        });
        out
    }

    /// Converts this builder into an in-memory [`FtsIndex`] (used only as a fallback when no
    /// disk reader is available).
    pub fn into_index(self) -> FtsIndex {
        let mut postings: BTreeMap<super::TermKey, DeltaAllPosting> = BTreeMap::new();
        let mut title_postings: BTreeMap<super::TermKey, DeltaTitlePosting> = BTreeMap::new();
        let mut doc_title: HashMap<u32, Vec<super::TermKey>> = HashMap::new();
        let mut doc_body: HashMap<u32, Vec<super::TermKey>> = HashMap::new();
        let arena = &self.terms.arena;
        for entry in self.terms.entries {
            let term: super::TermKey = std::sync::Arc::from(
                &arena[entry.off as usize..entry.off as usize + entry.len as usize],
            );
            match entry.postings {
                BulkPostings::Empty => {}
                BulkPostings::BothOne { doc_id, pos } => {
                    doc_title
                        .entry(doc_id)
                        .or_default()
                        .push(std::sync::Arc::clone(&term));
                    title_postings.insert(
                        std::sync::Arc::clone(&term),
                        DeltaTitlePosting::singleton(doc_id, 1),
                    );
                    postings.insert(term, DeltaAllPosting::singleton(doc_id, &[pos]));
                }
                BulkPostings::BodyOne { doc_id, pos } => {
                    doc_body
                        .entry(doc_id)
                        .or_default()
                        .push(std::sync::Arc::clone(&term));
                    postings.insert(term, DeltaAllPosting::singleton(doc_id, &[pos]));
                }
                BulkPostings::General(g) => {
                    let is_in_title = |id: u32| -> bool {
                        match &g.title {
                            None => false,
                            Some(PostingSet::One(tid)) => *tid == id,
                            Some(PostingSet::Many(tbm)) => tbm.contains(id),
                        }
                    };
                    if let Some(ref tps) = g.title {
                        let mut t_extra: Option<BTreeMap<u32, u16>> = None;
                        if !g.title_extra_tf.is_empty() {
                            let mut m = BTreeMap::new();
                            for &(d, tf) in &g.title_extra_tf {
                                m.insert(d, tf);
                            }
                            t_extra = Some(m);
                        }
                        match tps {
                            PostingSet::One(id) => {
                                doc_title
                                    .entry(*id)
                                    .or_default()
                                    .push(std::sync::Arc::clone(&term));
                            }
                            PostingSet::Many(bm) => {
                                for id in bm.iter() {
                                    doc_title
                                        .entry(id)
                                        .or_default()
                                        .push(std::sync::Arc::clone(&term));
                                }
                            }
                        }
                        title_postings.insert(
                            std::sync::Arc::clone(&term),
                            DeltaTitlePosting {
                                docs: tps.clone(),
                                extra_tf: t_extra,
                            },
                        );
                    }
                    match &g.all {
                        PostingSet::One(id) => {
                            if !is_in_title(*id) {
                                doc_body
                                    .entry(*id)
                                    .or_default()
                                    .push(std::sync::Arc::clone(&term));
                            }
                        }
                        PostingSet::Many(bm) => {
                            for id in bm.iter() {
                                if !is_in_title(id) {
                                    doc_body
                                        .entry(id)
                                        .or_default()
                                        .push(std::sync::Arc::clone(&term));
                                }
                            }
                        }
                    }
                    let mut all_extra: Option<BTreeMap<u32, u16>> = None;
                    if !g.all_extra_tf.is_empty() {
                        let mut m = BTreeMap::new();
                        for &(d, tf) in &g.all_extra_tf {
                            m.insert(d, tf);
                        }
                        all_extra = Some(m);
                    }
                    let pos_list = build_position_list_from_pairs(&g.positions);
                    let positions = super::DeltaPositions::from_position_list(&pos_list);
                    postings.insert(
                        term,
                        DeltaAllPosting {
                            docs: g.all,
                            extra_tf: all_extra,
                            positions,
                        },
                    );
                }
            }
        }
        let mut delta_docs = HashMap::with_capacity(doc_title.len().max(doc_body.len()));
        for (doc_id, mut terms) in doc_title {
            let title_count = u32::try_from(terms.len()).unwrap_or(u32::MAX);
            if let Some(body) = doc_body.remove(&doc_id) {
                terms.extend(body);
            }
            delta_docs.insert(doc_id, (terms.into_boxed_slice(), title_count));
        }
        for (doc_id, body) in doc_body {
            delta_docs.insert(doc_id, (body.into_boxed_slice(), 0));
        }
        let (block_min_dl, global_min_dl) = super::wand::rebuild_block_min_dl(&self.doc_lengths);
        let _ = Arc::new(());
        FtsIndex {
            base: None,
            postings,
            title_postings,
            delta_docs,
            tombstones: RoaringBitmap::new(),
            doc_lengths: self.doc_lengths,
            sparse_doc_lengths: self.sparse_doc_lengths,
            block_min_dl,
            global_min_dl,
            doc_count: self.doc_count,
            total_doc_len: self.total_doc_len,
        }
    }
}
