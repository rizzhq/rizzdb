//! Native inverted roaring-bitmap Full-Text Search index with true per-document term frequency
//! (`tf`) Okapi BM25 ranking and exact phrase search (`"exact phrase"`).
//!
//! Designed for embedded HTAP and faceted catalog search under tight memory budgets
//! (e.g. 1,000,000 products with unique SKU tokens inside 512 MiB RAM):
//!
//! - **Normalization:** ASCII lowercasing, Latin diacritics folding (`á→a`, `č→c`, `ř→r`,
//!   `ü→u`, `é→e`, …), light English plural stemming, and hyphen/slash compound folding so
//!   `"wifi"` matches `"Wi-Fi 7"` and `"usbc"` matches `"USB-C"`.
//! - **Lazy disk-backed blocked dictionary (`RZFTS\0\0\x05`, format v5, `ADR-0046`):** Persisted
//!   `.fts` segments store a compact front-coded sorted term dictionary in 128-term CRC32C-checked
//!   blocks with a tiny sparse index + per-block 1024-bit Bloom filters loaded at open
//!   (`O(vocab / 128)` RAM). Singleton postings (`df == 1, tf == 1`, such as unique SKUs) inline
//!   `(doc_id, pos)` directly inside the dictionary entry (zero extra disk I/O), while multi-doc
//!   postings+TF and lazy position lists are loaded on demand into bounded caches. Live commits
//!   write into an in-memory delta + tombstone bitmap merged lazily on query and streamed out in
//!   one sequential pass on checkpoint.
//! - **Matching:** Multi-token AND, exact phrase clauses (`"term1 term2"`), exact + prefix
//!   expansion, and Damerau-Levenshtein edit-distance-1 typo fallback when an unquoted token
//!   (len ≥ 4) has no exact or prefix match.
//! - **Ranking:** Exact Okapi BM25 (`k1 = 1.2`, `b = 0.75`) with true per-document `tf`, 2×
//!   title-field weighting (`tf_body + 2 * tf_title`), and exact Block-Max WAND over 128-doc
//!   blocks.

use rizzdb_core::ctx::Resources;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc as StdArc;

use rizzdb_core::{Error, Result};
use rizzdb_log::VfsReadFile;
use rizzdb_sync::sync::{Arc, Mutex};
use roaring::RoaringBitmap;

/// Immutable shared term key for in-memory FTS deltas and their per-doc forward index.
/// Uses `std::sync::Arc` rather than the loom shim because term slices are immutable once created.
pub(crate) type TermKey = StdArc<str>;

/// Maximum prefix terms expanded per query token (prevents 1-char prefixes from unioning the
/// entire vocabulary).
const MAX_PREFIX_EXPANSIONS: usize = 64;

/// Magic header & footer tag for lazy disk-backed blocked `.fts` files (ADR-0046, ADR-0053).
const MAGIC_V5: &[u8; 8] = b"RZFTS\0\0\x05";

/// The `.fts` file format version: 5 adds compact per-document term frequencies (`extra_tf`),
/// `TITLE_SAME_AS_ALL` deduplication, and lazy CRC32C-checked delta-varint token position blobs
/// for exact phrase search; older versions (1–4) rebuild automatically on open.
const FORMAT_VERSION: u32 = 5;

/// Number of sorted terms packed into each front-coded dictionary block.
const DICT_BLOCK_TERMS: usize = 128;

/// Fixed footer length in bytes at the end of a v5 `.fts` file.
const FOOTER_LEN: usize = 76;

/// Header length in bytes at offset 0 of a v5 `.fts` file (`MAGIC_V5` + `FORMAT_VERSION`).
const HEADER_LEN: usize = 12;

/// Maximum decoded dictionary blocks retained in the per-segment bounded cache.
const MAX_CACHED_DICT_BLOCKS: usize = 256;

/// Maximum deserialized posting+TF lists retained in the per-segment bounded posting cache.
const MAX_CACHED_POSTINGS: usize = 256;

/// Maximum aggregate bytes retained in the per-segment bounded posting cache.
const MAX_CACHED_POSTING_BYTES: usize = 8 * 1024 * 1024;

/// Maximum deserialized position lists retained in the per-segment bounded position cache.
const MAX_CACHED_POSITIONS: usize = 128;

/// Maximum aggregate bytes retained in the per-segment bounded position cache.
const MAX_CACHED_POSITION_BYTES: usize = 4 * 1024 * 1024;

/// Maximum typo-matched vocabulary terms unioned per query token.
const MAX_TYPO_EXPANSIONS: usize = 16;

/// Upper bound on the dense `doc_lengths: Vec<u16>` array (`4M * 2 B = 8 MiB`). Documents with
/// `doc_id >= MAX_DENSE_DOC_LENGTHS` are stored in `sparse_doc_lengths` so sparse high row IDs
/// cannot force gigabyte allocations.
pub(super) const MAX_DENSE_DOC_LENGTHS: usize = 4 * 1024 * 1024;

/// Upper bound on sparse `doc_lengths` entries read from a `.fts` sidecar (`4M * 6 B = 24 MiB`).
pub(super) const MAX_SPARSE_DOC_LENGTHS: usize = 4 * 1024 * 1024;

/// Upper bound on the sparse dictionary index section read on `.fts` open (`64 MiB`).
pub(super) const MAX_DICT_INDEX_LEN: usize = 64 * 1024 * 1024;

/// Upper bound on a single lazy dictionary block (`128` terms; `2 MiB` is ~100x realistic max).
pub(super) const MAX_DICT_BLOCK_LEN: usize = 2 * 1024 * 1024;

/// Upper bound on a single lazy posting blob read on demand (`64 MiB`).
pub(super) const MAX_POSTING_BLOB_LEN: usize = 64 * 1024 * 1024;

/// Upper bound on a single lazy position-list blob read on demand (`64 MiB`).
pub(super) const MAX_POSITIONS_BLOB_LEN: usize = 64 * 1024 * 1024;

/// Upper bound on total `.fts` sidecar file size accepted by `open_reader` (`1 GiB`).
pub(super) const MAX_FTS_FILE_LEN: u64 = 1024 * 1024 * 1024;

pub(crate) mod automaton;
mod bulk;
pub(crate) mod disk;
pub(crate) mod tokenize;
mod wand;

pub use bulk::{FtsBulkBuilder, SortedFtsShard};
pub use tokenize::{stem, tokenize, within_edit_distance_one};

use automaton::{
    BLOCK_BLOOM_BYTES, BlockBloom, Lev1Automaton, collect_btree_typo_terms,
    for_each_edit_distance_one,
};
use disk::{
    BaseTermCursor, BoundedCache, DictEntry, DiskFtsSegment, PositionList, PostingList,
    SliceReadFile, SparseBlockRef, StreamWriter, flush_dict_block, write_term_blobs_buf,
    write_v5_header_and_doc_lengths, write_v5_sparse_and_footer,
};
use tokenize::{FIELD_POS_GAP, ParsedQuery, TokenizeScratch, parse_query};
use wand::{
    ResolvedToken, TokenBitmap, WAND_BLOCK_SHIFT, rebuild_block_min_dl, recompute_global_min,
    recompute_single_block_min, score_top_k, score_top_k_with_dl_fn, score_top_k_with_ties,
    score_top_k_with_ties_dl_fn,
};

/// Result of [`FtsIndex::search`].
#[derive(Clone, Debug)]
pub struct FtsSearchResult {
    /// Exact total number of matching documents (after intersecting with `filter`, if any).
    pub total_hits: u64,
    /// Exact roaring bitmap of all matching document IDs (for zero-scan facet intersection).
    pub matched: RoaringBitmap,
    /// Up to `limit` top-ranked `(doc_id, bm25_score)` pairs in descending score order.
    pub top_docs: Vec<(u32, f32)>,
    /// Whether any query token used typo-tolerance fallback.
    pub used_typo_fallback: bool,
}

/// Result tuple `(total_hits, top_docs, used_typo_fallback)` returned by
/// [`FtsIndex::search_top_k`] and [`FtsIndex::search_top_k_with_overlay`].
pub type FtsTopKResult = (u64, Vec<(u32, f32)>, bool);

/// Compact in-memory posting set that avoids heap-allocating a `RoaringBitmap` for singleton
/// terms (such as unique SKU codes).
#[derive(Clone, Debug)]
pub(super) enum PostingSet {
    One(u32),
    Many(RoaringBitmap),
}

impl PostingSet {
    pub(super) fn insert(&mut self, doc_id: u32) {
        match self {
            Self::One(existing) => {
                if *existing != doc_id {
                    let mut bm = RoaringBitmap::new();
                    bm.insert(*existing);
                    bm.insert(doc_id);
                    *self = Self::Many(bm);
                }
            }
            Self::Many(bm) => {
                bm.insert(doc_id);
            }
        }
    }

    #[inline]
    fn insert_sorted(&mut self, doc_id: u32) {
        match self {
            Self::One(existing) => {
                if *existing != doc_id {
                    let mut bm = RoaringBitmap::new();
                    if *existing < doc_id {
                        bm.push(*existing);
                        bm.push(doc_id);
                    } else {
                        bm.push(doc_id);
                        bm.push(*existing);
                    }
                    *self = Self::Many(bm);
                }
            }
            Self::Many(bm) => {
                if !bm.push(doc_id) {
                    bm.insert(doc_id);
                }
            }
        }
    }

    pub(super) fn remove(&mut self, doc_id: u32) -> bool {
        match self {
            Self::One(existing) => *existing != doc_id,
            Self::Many(bm) => {
                bm.remove(doc_id);
                if bm.len() == 1
                    && let Some(only) = bm.iter().next()
                {
                    *self = Self::One(only);
                    return true;
                }
                !bm.is_empty()
            }
        }
    }

    fn len(&self) -> u64 {
        match self {
            Self::One(_) => 1,
            Self::Many(bm) => bm.len(),
        }
    }

    pub(super) fn to_bitmap(&self) -> RoaringBitmap {
        match self {
            Self::One(id) => {
                let mut bm = RoaringBitmap::new();
                bm.insert(*id);
                bm
            }
            Self::Many(bm) => bm.clone(),
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Many(bm) => bm.serialized_size(),
        }
    }
}

/// Compact in-memory per-document position storage for live delta terms: singletons (`df == 1,
/// tf == 1`) stay inline with zero heap allocation.
#[derive(Clone, Debug)]
pub(super) enum DeltaPositions {
    One(u32, u32),
    Many(BTreeMap<u32, Vec<u32>>),
}

impl DeltaPositions {
    fn singleton_owned(doc_id: u32, positions: Vec<u32>) -> Self {
        if positions.len() == 1 {
            Self::One(doc_id, positions[0])
        } else {
            let mut m = BTreeMap::new();
            m.insert(doc_id, positions);
            Self::Many(m)
        }
    }

    pub(in crate::fts) fn from_position_list(pl: &PositionList) -> Self {
        if pl.doc_ids.len() == 1 && pl.positions.len() == 1 {
            return Self::One(pl.doc_ids[0], pl.positions[0]);
        }
        let mut m = BTreeMap::new();
        for (i, &d) in pl.doc_ids.iter().enumerate() {
            let s = pl.offsets[i] as usize;
            let e = pl.offsets[i + 1] as usize;
            m.insert(d, pl.positions[s..e].to_vec());
        }
        Self::Many(m)
    }

    fn insert_owned(&mut self, doc_id: u32, positions: Vec<u32>) {
        match self {
            Self::One(prev_d, prev_p) => {
                if *prev_d == doc_id {
                    *self = Self::singleton_owned(doc_id, positions);
                } else {
                    let mut m = BTreeMap::new();
                    m.insert(*prev_d, vec![*prev_p]);
                    m.insert(doc_id, positions);
                    *self = Self::Many(m);
                }
            }
            Self::Many(m) => {
                m.insert(doc_id, positions);
            }
        }
    }

    fn remove(&mut self, doc_id: u32) {
        if let Self::Many(m) = self {
            m.remove(&doc_id);
            if m.len() == 1
                && let Some((&only_d, only_ps)) = m.iter().next()
                && only_ps.len() == 1
            {
                *self = Self::One(only_d, only_ps[0]);
            }
        }
    }

    fn to_position_list(&self) -> PositionList {
        match self {
            Self::One(d, p) => PositionList::singleton(*d, *p),
            Self::Many(m) => {
                let mut doc_ids = Vec::with_capacity(m.len());
                let mut offsets = Vec::with_capacity(m.len() + 1);
                let total_pos: usize = m.values().map(Vec::len).sum();
                let mut positions = Vec::with_capacity(total_pos);
                offsets.push(0);
                for (&d, ps) in m {
                    doc_ids.push(d);
                    positions.extend_from_slice(ps);
                    offsets.push(positions.len() as u32);
                }
                PositionList {
                    doc_ids,
                    offsets,
                    positions,
                }
            }
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::One(_, _) => 0,
            Self::Many(m) => m.values().map(|v| 48 + v.len() * 4).sum(),
        }
    }
}

/// Live in-memory delta posting entry for `all` occurrences of a term (bitmap + sparse `tf >= 2` +
/// positions).
#[derive(Clone, Debug)]
pub(super) struct DeltaAllPosting {
    pub(super) docs: PostingSet,
    pub(super) extra_tf: Option<BTreeMap<u32, u16>>,
    pub(super) positions: DeltaPositions,
}

impl DeltaAllPosting {
    pub(super) fn singleton(doc_id: u32, positions: &[u32]) -> Self {
        Self::singleton_owned(doc_id, positions.to_vec())
    }

    pub(super) fn singleton_owned(doc_id: u32, positions: Vec<u32>) -> Self {
        let tf = positions.len().min(u16::MAX as usize) as u16;
        let extra_tf = if tf >= 2 {
            let mut m = BTreeMap::new();
            m.insert(doc_id, tf);
            Some(m)
        } else {
            None
        };
        Self {
            docs: PostingSet::One(doc_id),
            extra_tf,
            positions: DeltaPositions::singleton_owned(doc_id, positions),
        }
    }

    fn insert(&mut self, doc_id: u32, positions: &[u32]) {
        self.insert_owned(doc_id, positions.to_vec());
    }

    fn insert_owned(&mut self, doc_id: u32, positions: Vec<u32>) {
        self.docs.insert(doc_id);
        let tf = positions.len().min(u16::MAX as usize) as u16;
        if tf >= 2 {
            self.extra_tf
                .get_or_insert_with(BTreeMap::new)
                .insert(doc_id, tf);
        } else if let Some(m) = &mut self.extra_tf {
            m.remove(&doc_id);
            if m.is_empty() {
                self.extra_tf = None;
            }
        }
        self.positions.insert_owned(doc_id, positions);
    }

    fn remove(&mut self, doc_id: u32) -> bool {
        let still_live = self.docs.remove(doc_id);
        if let Some(m) = &mut self.extra_tf {
            m.remove(&doc_id);
            if m.is_empty() {
                self.extra_tf = None;
            }
        }
        self.positions.remove(doc_id);
        still_live
    }

    fn len(&self) -> u64 {
        self.docs.len()
    }

    fn to_posting_list(&self) -> PostingList {
        let bm = self.docs.to_bitmap();
        let extra: Vec<(u32, u16)> = self
            .extra_tf
            .as_ref()
            .map_or_else(Vec::new, |m| m.iter().map(|(&d, &tf)| (d, tf)).collect());
        PostingList::from_parts(bm, extra)
    }

    fn to_position_list(&self) -> PositionList {
        self.positions.to_position_list()
    }

    fn approx_bytes(&self) -> usize {
        self.docs.approx_bytes()
            + self.extra_tf.as_ref().map_or(0, |m| m.len() * 24)
            + self.positions.approx_bytes()
    }
}

/// Live in-memory delta posting entry for `title` occurrences of a term (bitmap + sparse `tf >= 2`).
#[derive(Clone, Debug)]
pub(super) struct DeltaTitlePosting {
    pub(super) docs: PostingSet,
    pub(super) extra_tf: Option<BTreeMap<u32, u16>>,
}

impl DeltaTitlePosting {
    pub(super) fn singleton(doc_id: u32, tf_title: u16) -> Self {
        let extra_tf = if tf_title >= 2 {
            let mut m = BTreeMap::new();
            m.insert(doc_id, tf_title);
            Some(m)
        } else {
            None
        };
        Self {
            docs: PostingSet::One(doc_id),
            extra_tf,
        }
    }

    fn insert(&mut self, doc_id: u32, tf_title: u16) {
        self.docs.insert(doc_id);
        if tf_title >= 2 {
            self.extra_tf
                .get_or_insert_with(BTreeMap::new)
                .insert(doc_id, tf_title);
        } else if let Some(m) = &mut self.extra_tf {
            m.remove(&doc_id);
            if m.is_empty() {
                self.extra_tf = None;
            }
        }
    }

    fn remove(&mut self, doc_id: u32) -> bool {
        let still_live = self.docs.remove(doc_id);
        if let Some(m) = &mut self.extra_tf {
            m.remove(&doc_id);
            if m.is_empty() {
                self.extra_tf = None;
            }
        }
        still_live
    }

    fn to_posting_list(&self) -> PostingList {
        let bm = self.docs.to_bitmap();
        let extra: Vec<(u32, u16)> = self
            .extra_tf
            .as_ref()
            .map_or_else(Vec::new, |m| m.iter().map(|(&d, &tf)| (d, tf)).collect());
        PostingList::from_parts(bm, extra)
    }

    fn approx_bytes(&self) -> usize {
        self.docs.approx_bytes() + self.extra_tf.as_ref().map_or(0, |m| m.len() * 24)
    }
}

/// Compact hybrid inverted roaring-bitmap Full-Text Search index: an optional lazy disk-backed
/// base segment (`RZFTS\0\0\x05`) overlaid with a small in-memory delta and tombstone bitmap for
/// recent commits.
#[derive(Clone, Debug, Default)]
pub struct FtsIndex {
    /// Immutable lazy disk-backed segment (populated on `open_reader` / after `persist_one`).
    base: Option<Arc<DiskFtsSegment>>,
    /// In-memory delta: term -> posting set + TF + positions added/updated since `base`.
    postings: BTreeMap<TermKey, DeltaAllPosting>,
    /// In-memory delta: term -> title-field posting set + TF since `base`.
    title_postings: BTreeMap<TermKey, DeltaTitlePosting>,
    /// Forward index for documents currently present in `postings` / `title_postings`: maps
    /// `doc_id -> (all_terms, title_term_count)` where `&all_terms[..title_term_count]` are in
    /// `title_postings` and all entries are in `postings`. Empty after lazy `open_reader`.
    delta_docs: HashMap<u32, (Box<[TermKey]>, u32)>,
    /// Document IDs deleted or replaced since `base` (subtracted from `base` postings on read).
    tombstones: RoaringBitmap,
    /// Dense document word-slot lengths indexed by `doc_id < MAX_DENSE_DOC_LENGTHS` (`0` = absent).
    doc_lengths: Vec<u16>,
    /// Overflow document word-slot lengths for sparse `doc_id >= MAX_DENSE_DOC_LENGTHS`.
    sparse_doc_lengths: HashMap<u32, u16>,
    /// Minimum non-zero `doc_lengths[d]` per 128-doc block (`0` = no live docs in block).
    block_min_dl: Vec<u16>,
    /// Global minimum non-zero `doc_lengths[d]` across all live docs (`0` = empty index).
    global_min_dl: u16,
    /// Number of live indexed documents.
    doc_count: u64,
    /// Sum of token lengths across all live documents (for BM25 `avgdl`).
    total_doc_len: u64,
}

/// Pre-parsed query term filter used by bounded snapshot-scan FTS fallbacks to retain only
/// terms that can affect the query's result or BM25 score (exact, prefix, phrase, and 1-edit
/// typo candidates).
pub struct FtsQueryFilter {
    parsed: ParsedQuery,
}

impl FtsQueryFilter {
    /// Parses `query` using the same tokenizer/stemmer rules as [`FtsIndex::search`].
    pub fn from_query(query: &str) -> Self {
        Self {
            parsed: parse_query(query),
        }
    }

    /// Returns `true` when the query contains no searchable terms or phrases.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.parsed.is_empty()
    }

    /// Returns `true` if normalized token `cand` can match any free token (exact, prefix, or
    /// 1-edit typo fallback) or phrase clause in the query.
    #[inline]
    pub fn matches_term(&self, cand: &str) -> bool {
        for phrase in &self.parsed.phrases {
            if phrase.iter().any(|t| t == cand) {
                return true;
            }
        }
        for (tok, _explicit_prefix, exact_only) in &self.parsed.free_tokens {
            if cand == tok {
                return true;
            }
            if !*exact_only
                && (cand.starts_with(tok.as_str())
                    || (tok.len() >= 4 && within_edit_distance_one(tok.as_str(), cand)))
            {
                return true;
            }
        }
        false
    }
}

/// Reusable scratch buffers for [`FtsIndex::insert_doc_with_scratch`], amortizing tokenization
/// and term-list allocations across batched commits.
#[derive(Default)]
pub struct FtsInsertScratch {
    tok: TokenizeScratch,
    pos_buf: Vec<u32>,
}

impl FtsIndex {
    /// Creates an empty full-text index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live indexed documents.
    pub fn doc_count(&self) -> u64 {
        self.doc_count
    }

    /// Token length of `doc_id` (`0` if absent).
    #[inline]
    pub fn doc_len(&self, doc_id: u32) -> u16 {
        let idx = doc_id as usize;
        if idx < self.doc_lengths.len() {
            self.doc_lengths[idx]
        } else if !self.sparse_doc_lengths.is_empty() {
            self.sparse_doc_lengths.get(&doc_id).copied().unwrap_or(0)
        } else {
            0
        }
    }

    /// Approximate number of distinct normalized terms in the vocabulary.
    pub fn vocab_size(&self) -> usize {
        match &self.base {
            None => self.postings.len(),
            Some(seg) => {
                if self.postings.is_empty() {
                    seg.vocab_size
                } else {
                    seg.vocab_size.max(self.postings.len())
                }
            }
        }
    }

    /// Creates a lightweight persistable snapshot sharing the immutable lazy disk base (`O(1)`
    /// `Arc` clone) and cloning only the live in-memory delta, tombstones, and document lengths
    /// (skipping `delta_docs` and `block_min_dl`, which [`Self::write_with_ts`] does not need).
    /// Callers can release the index lock immediately before streaming to disk.
    pub fn snapshot_for_persist(&self) -> Self {
        Self {
            base: self.base.clone(),
            postings: self.postings.clone(),
            title_postings: self.title_postings.clone(),
            delta_docs: HashMap::new(),
            tombstones: self.tombstones.clone(),
            doc_lengths: self.doc_lengths.clone(),
            sparse_doc_lengths: self.sparse_doc_lengths.clone(),
            block_min_dl: Vec::new(),
            global_min_dl: self.global_min_dl,
            doc_count: self.doc_count,
            total_doc_len: self.total_doc_len,
        }
    }

    /// Inserts `doc_id` with its sorted `positions` into `self.postings` for `tok`, returning a
    /// shared [`TermKey`] that reuses the existing key allocation whenever `tok` is already in
    /// the delta.
    #[inline]
    fn insert_delta_posting(&mut self, tok: &str, doc_id: u32, positions: &[u32]) -> TermKey {
        if let Some((existing_key, _)) = self.postings.get_key_value(tok) {
            let key = StdArc::clone(existing_key);
            if let Some(dp) = self.postings.get_mut(tok) {
                dp.insert(doc_id, positions);
            }
            return key;
        }
        let key: TermKey = StdArc::from(tok);
        self.postings.insert(
            StdArc::clone(&key),
            DeltaAllPosting::singleton(doc_id, positions),
        );
        key
    }
}

/// One pre-tokenized term entry produced during commit preparation outside the global commit lock.
#[derive(Clone, Debug)]
pub struct PreparedFtsTerm {
    /// Normalized term key.
    pub term: TermKey,
    /// Sorted token positions across title and body.
    pub positions: Vec<u32>,
    /// Occurrences in the title field (`0` for body-only terms).
    pub tf_title: u16,
}

/// Pre-tokenized document delta ready to install into [`FtsIndex`] without tokenizing under the
/// global commit lock.
#[derive(Clone, Debug)]
pub struct PreparedFtsDoc {
    /// Clamped document length (`>= 1`, `<= u16::MAX`).
    pub doc_len: u16,
    /// Distinct terms, with all title terms (`tf_title > 0`) ordered first.
    pub terms: Vec<PreparedFtsTerm>,
    /// Number of leading entries in `terms` with `tf_title > 0`.
    pub title_count: u32,
    /// Approximate heap memory bytes occupied by this prepared document.
    pub approx_bytes: usize,
}

impl PreparedFtsDoc {
    /// Tokenizes, sorts, deduplicates, and groups `title` and `body` into a [`PreparedFtsDoc`]
    /// reusing `scratch`.
    pub fn from_text(title: &str, body: &str, scratch: &mut FtsInsertScratch) -> Self {
        scratch.tok.clear();
        let title_slots = scratch.tok.tokenize_field(title, true, 0);
        let body_base = if title_slots > 0 {
            title_slots.saturating_add(FIELD_POS_GAP)
        } else {
            0
        };
        let body_slots = scratch.tok.tokenize_field(body, false, body_base);
        let total_slots = title_slots.saturating_add(body_slots);

        let tok_buf = scratch.tok.tok_buf.as_str();
        scratch.tok.doc_tokens.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    tok_buf[a.1 as usize..a.2 as usize].cmp(&tok_buf[b.1 as usize..b.2 as usize])
                })
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| b.4.cmp(&a.4))
        });
        scratch.tok.doc_tokens.dedup_by(|later, earlier| {
            later.0 == earlier.0
                && later.3 == earlier.3
                && tok_buf[later.1 as usize..later.2 as usize]
                    == tok_buf[earlier.1 as usize..earlier.2 as usize]
        });

        let mut title_terms: Vec<PreparedFtsTerm> = Vec::new();
        let mut body_terms: Vec<PreparedFtsTerm> = Vec::new();
        let mut approx_bytes = 64usize;

        let mut i = 0usize;
        while i < scratch.tok.doc_tokens.len() {
            let (h, s, e, _, _) = scratch.tok.doc_tokens[i];
            let tok = &scratch.tok.tok_buf[s as usize..e as usize];
            let mut positions = Vec::new();
            let mut tf_title: u32 = 0;
            while i < scratch.tok.doc_tokens.len() {
                let (h2, s2, e2, pos, is_title) = scratch.tok.doc_tokens[i];
                if h2 != h || &scratch.tok.tok_buf[s2 as usize..e2 as usize] != tok {
                    break;
                }
                positions.push(pos);
                if is_title {
                    tf_title = tf_title.saturating_add(1);
                }
                i += 1;
            }
            let term: TermKey = StdArc::from(tok);
            approx_bytes = approx_bytes.saturating_add(
                48usize
                    .saturating_add(term.len())
                    .saturating_add(positions.len().saturating_mul(4)),
            );
            let tf_t = tf_title.min(u32::from(u16::MAX)) as u16;
            let entry = PreparedFtsTerm {
                term,
                positions,
                tf_title: tf_t,
            };
            if tf_t > 0 {
                title_terms.push(entry);
            } else {
                body_terms.push(entry);
            }
        }
        let title_count = u32::try_from(title_terms.len()).unwrap_or(u32::MAX);
        title_terms.append(&mut body_terms);
        let doc_len = total_slots.max(1).min(u32::from(u16::MAX)) as u16;
        Self {
            doc_len,
            terms: title_terms,
            title_count,
            approx_bytes,
        }
    }

    /// Computes only the clamped BM25 document length (`1..=u16::MAX`) for `(title, body)` without
    /// allocating per-term position vectors. Used during commit preparation to compute exact
    /// signed `total_doc_len_delta` on `UPDATE`/`DELETE` pre-images.
    pub fn doc_len_of_text(title: &str, body: &str, scratch: &mut FtsInsertScratch) -> u16 {
        scratch.tok.clear();
        let title_slots = scratch.tok.tokenize_field(title, true, 0);
        let body_base = if title_slots > 0 {
            title_slots.saturating_add(FIELD_POS_GAP)
        } else {
            0
        };
        let body_slots = scratch.tok.tokenize_field(body, false, body_base);
        let total_slots = title_slots.saturating_add(body_slots);
        total_slots.max(1).min(u32::from(u16::MAX)) as u16
    }
}

impl FtsIndex {
    /// Installs a pre-tokenized [`PreparedFtsDoc`] (built during commit preparation outside the
    /// global commit lock) for `doc_id`.
    pub fn insert_prepared_doc(&mut self, doc_id: u32, doc: PreparedFtsDoc) {
        if self.doc_len(doc_id) > 0 {
            self.remove_doc(doc_id);
        }
        let PreparedFtsDoc {
            doc_len: dl,
            terms,
            title_count,
            ..
        } = doc;
        let mut doc_terms: Vec<TermKey> = Vec::with_capacity(terms.len());
        for PreparedFtsTerm {
            term,
            positions,
            tf_title,
        } in terms
        {
            let key = match self.postings.entry(term) {
                std::collections::btree_map::Entry::Occupied(mut e) => {
                    let key = StdArc::clone(e.key());
                    e.get_mut().insert_owned(doc_id, positions);
                    key
                }
                std::collections::btree_map::Entry::Vacant(e) => {
                    let key = StdArc::clone(e.key());
                    e.insert(DeltaAllPosting::singleton_owned(doc_id, positions));
                    key
                }
            };
            if tf_title > 0 {
                if let Some(tp) = self.title_postings.get_mut(&key) {
                    tp.insert(doc_id, tf_title);
                } else {
                    self.title_postings.insert(
                        StdArc::clone(&key),
                        DeltaTitlePosting::singleton(doc_id, tf_title),
                    );
                }
            }
            doc_terms.push(key);
        }

        if !doc_terms.is_empty() {
            self.delta_docs
                .insert(doc_id, (doc_terms.into_boxed_slice(), title_count));
        }

        let idx = doc_id as usize;
        if idx < MAX_DENSE_DOC_LENGTHS {
            if idx >= self.doc_lengths.len() {
                self.doc_lengths.resize(idx + 1, 0);
            }
            self.doc_lengths[idx] = dl;
            let block = (doc_id >> WAND_BLOCK_SHIFT) as usize;
            if block >= self.block_min_dl.len() {
                self.block_min_dl.resize(block + 1, 0);
            }
            if self.block_min_dl[block] == 0 || dl < self.block_min_dl[block] {
                self.block_min_dl[block] = dl;
            }
            if self.global_min_dl == 0 || dl < self.global_min_dl {
                self.global_min_dl = dl;
            }
        } else {
            self.sparse_doc_lengths.insert(doc_id, dl);
        }
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);
    }

    /// Inserts or replaces document `doc_id` with `title` (2× BM25 boost) and `body` text.
    pub fn insert_doc(&mut self, doc_id: u32, title: &str, body: &str) {
        let mut scratch = FtsInsertScratch::default();
        self.insert_doc_with_scratch(doc_id, title, body, &mut scratch);
    }

    /// Inserts or replaces document `doc_id` reusing caller-owned tokenization buffers across
    /// batched commits.
    pub fn insert_doc_with_scratch(
        &mut self,
        doc_id: u32,
        title: &str,
        body: &str,
        scratch: &mut FtsInsertScratch,
    ) {
        let prepared = PreparedFtsDoc::from_text(title, body, scratch);
        self.insert_prepared_doc(doc_id, prepared);
    }

    /// Inserts `doc_id` into an ephemeral query-evaluation index, retaining only terms relevant
    /// to `filter` (exact, prefix, phrase, and 1-edit typo candidates) while always accumulating
    /// exact corpus statistics (`doc_count`, `total_doc_len`) for BM25 parity.
    ///
    /// Returns `Ok(true)` if the document contained at least one term matching `filter` (and was
    /// therefore recorded in `postings` and `sparse_doc_lengths`), `Ok(false)` if skipped with
    /// zero retained heap allocation, or `Err(Error::MemoryBudgetExceeded)` if `*approx_bytes`
    /// exceeds `max_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_doc_for_query_bounded(
        &mut self,
        doc_id: u32,
        title: &str,
        body: &str,
        filter: &FtsQueryFilter,
        scratch: &mut FtsInsertScratch,
        approx_bytes: &mut usize,
        max_bytes: usize,
    ) -> Result<bool> {
        scratch.tok.clear();
        let title_slots = scratch.tok.tokenize_field(title, true, 0);
        let body_base = if title_slots > 0 {
            title_slots.saturating_add(FIELD_POS_GAP)
        } else {
            0
        };
        let body_slots = scratch.tok.tokenize_field(body, false, body_base);
        let total_slots = title_slots.saturating_add(body_slots);
        let dl = total_slots.max(1).min(u32::from(u16::MAX)) as u16;
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);

        if scratch.tok.doc_tokens.is_empty() || filter.is_empty() {
            return Ok(false);
        }

        let tok_buf = scratch.tok.tok_buf.as_str();
        scratch.tok.doc_tokens.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    tok_buf[a.1 as usize..a.2 as usize].cmp(&tok_buf[b.1 as usize..b.2 as usize])
                })
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| b.4.cmp(&a.4))
        });
        scratch.tok.doc_tokens.dedup_by(|later, earlier| {
            later.0 == earlier.0
                && later.3 == earlier.3
                && tok_buf[later.1 as usize..later.2 as usize]
                    == tok_buf[earlier.1 as usize..earlier.2 as usize]
        });

        let mut matched_any = false;
        let mut i = 0usize;
        while i < scratch.tok.doc_tokens.len() {
            let (h, s, e, _, _) = scratch.tok.doc_tokens[i];
            let tok = &scratch.tok.tok_buf[s as usize..e as usize];
            if !filter.matches_term(tok) {
                while i < scratch.tok.doc_tokens.len() {
                    let (h2, s2, e2, _, _) = scratch.tok.doc_tokens[i];
                    if h2 != h || &scratch.tok.tok_buf[s2 as usize..e2 as usize] != tok {
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            scratch.pos_buf.clear();
            let mut tf_title: u32 = 0;
            while i < scratch.tok.doc_tokens.len() {
                let (h2, s2, e2, pos, is_title) = scratch.tok.doc_tokens[i];
                if h2 != h || &scratch.tok.tok_buf[s2 as usize..e2 as usize] != tok {
                    break;
                }
                scratch.pos_buf.push(pos);
                if is_title {
                    tf_title = tf_title.saturating_add(1);
                }
                i += 1;
            }
            let new_term = !self.postings.contains_key(tok);
            let posting_delta = (if new_term { tok.len() + 64 } else { 0 })
                .saturating_add(24 + scratch.pos_buf.len().saturating_mul(4));
            *approx_bytes = approx_bytes.saturating_add(posting_delta);
            if *approx_bytes > max_bytes {
                return Err(Error::MemoryBudgetExceeded {
                    used: *approx_bytes,
                    budget: max_bytes,
                });
            }
            let key = self.insert_delta_posting(tok, doc_id, &scratch.pos_buf);
            if tf_title > 0 {
                let new_title_term = !self.title_postings.contains_key(tok);
                let title_delta = if new_title_term { tok.len() + 64 } else { 16 };
                *approx_bytes = approx_bytes.saturating_add(title_delta);
                if *approx_bytes > max_bytes {
                    return Err(Error::MemoryBudgetExceeded {
                        used: *approx_bytes,
                        budget: max_bytes,
                    });
                }
                let tf_t = tf_title.min(u32::from(u16::MAX)) as u16;
                if let Some(tp) = self.title_postings.get_mut(tok) {
                    tp.insert(doc_id, tf_t);
                } else {
                    self.title_postings.insert(
                        StdArc::clone(&key),
                        DeltaTitlePosting::singleton(doc_id, tf_t),
                    );
                }
            }
            matched_any = true;
        }

        if matched_any {
            *approx_bytes = approx_bytes.saturating_add(16);
            if *approx_bytes > max_bytes {
                return Err(Error::MemoryBudgetExceeded {
                    used: *approx_bytes,
                    budget: max_bytes,
                });
            }
            self.sparse_doc_lengths.insert(doc_id, dl);
            if self.global_min_dl == 0 || dl < self.global_min_dl {
                self.global_min_dl = dl;
            }
        }
        Ok(matched_any)
    }

    /// Removes `doc_id` from the index (if present) in $O(\text{terms in doc})$ time for
    /// in-memory delta docs and $O(1)$ tombstone insertion for disk-base docs.
    pub fn remove_doc(&mut self, doc_id: u32) {
        let idx = doc_id as usize;
        let dl = if idx < MAX_DENSE_DOC_LENGTHS {
            if idx >= self.doc_lengths.len() || self.doc_lengths[idx] == 0 {
                return;
            }
            let dl = self.doc_lengths[idx];
            self.doc_lengths[idx] = 0;
            let block = (doc_id >> WAND_BLOCK_SHIFT) as usize;
            if block < self.block_min_dl.len() && self.block_min_dl[block] == dl {
                self.block_min_dl[block] = recompute_single_block_min(&self.doc_lengths, block);
                if self.global_min_dl == dl {
                    self.global_min_dl = recompute_global_min(&self.block_min_dl);
                }
            }
            dl
        } else {
            let Some(dl) = self.sparse_doc_lengths.remove(&doc_id) else {
                return;
            };
            dl
        };
        self.doc_count = self.doc_count.saturating_sub(1);
        self.total_doc_len = self.total_doc_len.saturating_sub(u64::from(dl));
        if self.base.is_some() {
            self.tombstones.insert(doc_id);
        }
        if let Some((terms, title_count)) = self.delta_docs.remove(&doc_id) {
            let t_end = (title_count as usize).min(terms.len());
            for term in &terms[..t_end] {
                let empty = self
                    .title_postings
                    .get_mut(term.as_ref())
                    .is_some_and(|ps| !ps.remove(doc_id));
                if empty {
                    self.title_postings.remove(term.as_ref());
                }
            }
            for term in terms.iter() {
                let empty = self
                    .postings
                    .get_mut(term.as_ref())
                    .is_some_and(|ps| !ps.remove(doc_id));
                if empty {
                    self.postings.remove(term.as_ref());
                }
            }
        }
    }

    /// Shrinks internal vector allocations after bulk loading.
    pub fn shrink_to_fit(&mut self) {
        self.doc_lengths.shrink_to_fit();
        self.sparse_doc_lengths.shrink_to_fit();
        self.block_min_dl.shrink_to_fit();
    }

    /// Approximate heap memory footprint in bytes (including sparse index and bounded caches).
    pub fn memory_bytes(&self) -> usize {
        let all_bytes: usize = self
            .postings
            .iter()
            .map(|(k, ps)| k.len() + 48 + ps.approx_bytes())
            .sum();
        let title_bytes: usize = self
            .title_postings
            .iter()
            .map(|(k, ps)| k.len() + 48 + ps.approx_bytes())
            .sum();
        let forward_bytes: usize = self
            .delta_docs
            .values()
            .map(|(ts, _)| 32 + ts.len() * std::mem::size_of::<TermKey>())
            .sum();
        let base_bytes = self.base.as_ref().map_or(0, |s| s.memory_bytes());
        base_bytes
            + all_bytes
            + title_bytes
            + forward_bytes
            + self.tombstones.serialized_size()
            + self.doc_lengths.capacity() * std::mem::size_of::<u16>()
            + self.sparse_doc_lengths.capacity() * 16
            + self.block_min_dl.capacity() * std::mem::size_of::<u16>()
    }

    /// Streams this [`FtsIndex`] (merging any lazy disk base + live delta + tombstones in O(1)
    /// memory) and its `persisted_ts` into an append-only byte sink in format v5 (`RZFTS\0\0\x05`).
    ///
    /// # Errors
    ///
    /// Propagates sink I/O errors or disk-segment read errors.
    pub fn write_with_ts<F>(&self, persisted_ts: u64, mut sink: F) -> Result<()>
    where
        F: FnMut(&[u8]) -> Result<()>,
    {
        let mut w = StreamWriter::new(&mut sink);
        let (doc_lengths_offset, sparse_doc_lengths_count) =
            write_v5_header_and_doc_lengths(&mut w, &self.doc_lengths, &self.sparse_doc_lengths)?;

        // 3. Streaming 2-way merge of base disk segment (minus tombstones) and live delta.
        let mut base_cur = self.base.as_deref().map(BaseTermCursor::new);
        let mut base_next = match base_cur.as_mut() {
            Some(c) => c.next_entry()?,
            None => None,
        };
        let mut delta_iter = self.postings.iter().peekable();

        let mut vocab_size: u32 = 0;
        let mut sparse_index: Vec<SparseBlockRef> = Vec::new();
        let mut pending_block: Vec<DictEntry> = Vec::with_capacity(DICT_BLOCK_TERMS);
        let mut tmp_buf: Vec<u8> = Vec::new();

        loop {
            enum Pick {
                Base,
                Delta,
                Both,
                Done,
            }
            let pick = match (&base_next, delta_iter.peek()) {
                (Some(b), Some((d, _))) => match b.term.as_ref().cmp(d.as_ref()) {
                    Ordering::Less => Pick::Base,
                    Ordering::Greater => Pick::Delta,
                    Ordering::Equal => Pick::Both,
                },
                (Some(_), None) => Pick::Base,
                (None, Some(_)) => Pick::Delta,
                (None, None) => Pick::Done,
            };

            let maybe_entry: Option<DictEntry> = match pick {
                Pick::Done => break,
                Pick::Delta => {
                    let (term, dp) = delta_iter.next().expect("peeked");
                    let all_pl = dp.to_posting_list();
                    let pos_list = dp.to_position_list();
                    let title_pl = self
                        .title_postings
                        .get(term.as_ref())
                        .map(DeltaTitlePosting::to_posting_list);
                    write_term_blobs_buf(
                        &mut w,
                        &all_pl,
                        &pos_list,
                        title_pl.as_ref(),
                        &mut tmp_buf,
                    )?
                    .map(|(all, title)| DictEntry {
                        term: Box::from(term.as_ref()),
                        all,
                        title,
                    })
                }
                Pick::Base => {
                    let b = base_next.take().expect("base_next");
                    base_next = match base_cur.as_mut() {
                        Some(c) => c.next_entry()?,
                        None => None,
                    };
                    let seg = self.base.as_deref().expect("base seg");
                    let raw_all = seg.read_all_posting(b.all)?;
                    let Some(all_pl) = raw_all.subtract_docs(&self.tombstones) else {
                        continue;
                    };
                    let raw_pos = seg.read_positions(b.all, &raw_all.bm)?;
                    let pos_list = raw_pos.filter_out(&self.tombstones);
                    let title_pl = match b.title {
                        Some(tr) => {
                            let raw_t = seg.read_title_posting(tr, &raw_all)?;
                            raw_t.subtract_docs(&self.tombstones)
                        }
                        None => None,
                    };
                    write_term_blobs_buf(
                        &mut w,
                        &all_pl,
                        &pos_list,
                        title_pl.as_ref(),
                        &mut tmp_buf,
                    )?
                    .map(|(all, title)| DictEntry {
                        term: b.term,
                        all,
                        title,
                    })
                }
                Pick::Both => {
                    let b = base_next.take().expect("base_next");
                    base_next = match base_cur.as_mut() {
                        Some(c) => c.next_entry()?,
                        None => None,
                    };
                    let (term, dp) = delta_iter.next().expect("peeked");
                    let seg = self.base.as_deref().expect("base seg");
                    let raw_all = seg.read_all_posting(b.all)?;
                    let base_all = raw_all.subtract_docs(&self.tombstones);
                    let delta_all = dp.to_posting_list();
                    let merged_all = match base_all {
                        Some(ba) => ba.merge_disjoint(&delta_all),
                        None => delta_all,
                    };
                    let raw_pos = seg.read_positions(b.all, &raw_all.bm)?;
                    let base_pos = raw_pos.filter_out(&self.tombstones);
                    let delta_pos = dp.to_position_list();
                    let merged_pos = PositionList::merge_disjoint(&base_pos, &delta_pos);

                    let base_title = match b.title {
                        Some(tr) => {
                            let raw_t = seg.read_title_posting(tr, &raw_all)?;
                            raw_t.subtract_docs(&self.tombstones)
                        }
                        None => None,
                    };
                    let delta_title = self
                        .title_postings
                        .get(term.as_ref())
                        .map(DeltaTitlePosting::to_posting_list);
                    let merged_title = match (base_title, delta_title) {
                        (None, None) => None,
                        (Some(t), None) | (None, Some(t)) => Some(t),
                        (Some(bt), Some(dt)) => Some(bt.merge_disjoint(&dt)),
                    };
                    write_term_blobs_buf(
                        &mut w,
                        &merged_all,
                        &merged_pos,
                        merged_title.as_ref(),
                        &mut tmp_buf,
                    )?
                    .map(|(all, title)| DictEntry {
                        term: Box::from(term.as_ref()),
                        all,
                        title,
                    })
                }
            };

            if let Some(entry) = maybe_entry {
                vocab_size += 1;
                pending_block.push(entry);
                if pending_block.len() >= DICT_BLOCK_TERMS {
                    flush_dict_block(&mut w, &mut pending_block, &mut sparse_index)?;
                }
            }
        }
        flush_dict_block(&mut w, &mut pending_block, &mut sparse_index)?;

        let doc_lengths_len =
            u32::try_from(self.doc_lengths.len()).map_err(|_| Error::InvalidQuery {
                message: "FTS doc_lengths exceeds u32::MAX".to_owned(),
            })?;
        write_v5_sparse_and_footer(
            &mut w,
            persisted_ts,
            self.doc_count,
            self.total_doc_len,
            doc_lengths_len,
            doc_lengths_offset,
            sparse_doc_lengths_count,
            vocab_size,
            &sparse_index,
        )
    }

    /// Encodes this [`FtsIndex`] and its covered `persisted_ts` into a self-describing,
    /// CRC32C-checked v5 (`RZFTS\0\0\x05`) binary buffer.
    pub fn encode_with_ts(&self, persisted_ts: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.memory_bytes().min(16 * 1024 * 1024));
        let _ = self.write_with_ts(persisted_ts, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        });
        out
    }

    /// Lazily opens a persisted v5 (`RZFTS\0\0\x05`) `.fts` file from a random-access
    /// [`VfsReadFile`]: reads only the 12-byte header, 76-byte footer, `doc_lengths`, and the
    /// tiny sparse block index (`O(vocab / 128)`), leaving dictionary blocks, postings+TF, and
    /// positions on disk until queried.
    ///
    /// # Errors
    ///
    /// Returns [`Error::StorageCorrupted`] on bad magic, unsupported version, checksum mismatch,
    /// or truncated metadata, or propagates VFS read errors.
    pub fn open_reader(file: &str, reader: Box<dyn VfsReadFile>) -> Result<(u64, Self)> {
        let corrupt = |offset: u64, reason: &str| Error::StorageCorrupted {
            file: file.to_owned(),
            offset,
            reason: reason.to_owned(),
        };

        let file_len = reader.len()?;
        if file_len < (HEADER_LEN + FOOTER_LEN) as u64 {
            return Err(corrupt(0, "truncated fts file"));
        }
        if file_len > MAX_FTS_FILE_LEN {
            return Err(corrupt(0, "fts file exceeds maximum supported size"));
        }

        // 1. Verify leading magic & format version.
        let hdr = reader.read_at(0, HEADER_LEN)?;
        if hdr.len() != HEADER_LEN || &hdr[0..8] != MAGIC_V5 {
            return Err(corrupt(0, "invalid fts magic"));
        }
        let hdr_ver = u32::from_le_bytes(hdr[8..12].try_into().expect("u32"));
        if hdr_ver != FORMAT_VERSION {
            return Err(corrupt(8, "unsupported fts format version"));
        }

        // 2. Verify trailing 76-byte footer & CRC32C.
        let footer_off = file_len - FOOTER_LEN as u64;
        let footer = reader.read_at(footer_off, FOOTER_LEN)?;
        if footer.len() != FOOTER_LEN {
            return Err(corrupt(footer_off, "truncated fts footer"));
        }
        let expected_fcrc = u32::from_le_bytes(footer[72..76].try_into().expect("crc"));
        if rizzdb_log::crc32c(&footer[..72]) != expected_fcrc {
            return Err(corrupt(footer_off + 72, "fts footer crc32c mismatch"));
        }
        if &footer[56..64] != MAGIC_V5 {
            return Err(corrupt(footer_off + 56, "invalid fts footer magic"));
        }
        let f_ver = u32::from_le_bytes(footer[64..68].try_into().expect("ver"));
        if f_ver != FORMAT_VERSION {
            return Err(corrupt(footer_off + 64, "unsupported fts footer version"));
        }

        let persisted_ts = u64::from_le_bytes(footer[0..8].try_into().expect("u64"));
        let doc_count = u64::from_le_bytes(footer[8..16].try_into().expect("u64"));
        let total_doc_len = u64::from_le_bytes(footer[16..24].try_into().expect("u64"));
        let dl_len = u32::from_le_bytes(footer[24..28].try_into().expect("u32")) as usize;
        let dl_offset = u64::from_le_bytes(footer[28..36].try_into().expect("u64"));
        let vocab_size = u32::from_le_bytes(footer[36..40].try_into().expect("u32")) as usize;
        let dict_block_count = u32::from_le_bytes(footer[40..44].try_into().expect("u32")) as usize;
        let dict_index_offset = u64::from_le_bytes(footer[44..52].try_into().expect("u64"));
        let dict_index_len = u32::from_le_bytes(footer[52..56].try_into().expect("u32")) as usize;
        let sparse_dl_count = u32::from_le_bytes(footer[68..72].try_into().expect("u32")) as usize;

        // 3. Read & verify dense doc_lengths section.
        if dl_len > MAX_DENSE_DOC_LENGTHS {
            return Err(corrupt(dl_offset, "doc_lengths exceeds dense cap"));
        }
        let dl_bytes = dl_len
            .checked_mul(2)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| corrupt(dl_offset, "doc_lengths overflow"))?;
        let dl_end = dl_offset
            .checked_add(dl_bytes as u64)
            .filter(|&end| dl_offset >= HEADER_LEN as u64 && end <= footer_off)
            .ok_or_else(|| corrupt(dl_offset, "doc_lengths out of bounds"))?;
        let dl_raw = reader.read_at(dl_offset, dl_bytes)?;
        if dl_raw.len() != dl_bytes {
            return Err(corrupt(dl_offset, "truncated doc_lengths"));
        }
        let dl_body = dl_bytes - 4;
        let dl_crc = u32::from_le_bytes(dl_raw[dl_body..].try_into().expect("crc"));
        if rizzdb_log::crc32c(&dl_raw[..dl_body]) != dl_crc {
            return Err(corrupt(
                dl_offset + dl_body as u64,
                "fts doc_lengths crc mismatch",
            ));
        }
        let mut doc_lengths = Vec::with_capacity(dl_len);
        for &chunk in dl_raw[..dl_body].as_chunks::<2>().0 {
            doc_lengths.push(u16::from_le_bytes(chunk));
        }

        // 3b. Read & verify optional sparse doc_lengths section.
        let mut sparse_doc_lengths = HashMap::new();
        if sparse_dl_count > 0 {
            if sparse_dl_count > MAX_SPARSE_DOC_LENGTHS {
                return Err(corrupt(dl_end, "sparse doc_lengths exceeds cap"));
            }
            let sp_bytes = sparse_dl_count
                .checked_mul(6)
                .and_then(|n| n.checked_add(4))
                .ok_or_else(|| corrupt(dl_end, "sparse doc_lengths overflow"))?;
            if dl_end
                .checked_add(sp_bytes as u64)
                .is_none_or(|end| end > footer_off)
            {
                return Err(corrupt(dl_end, "sparse doc_lengths out of bounds"));
            }
            let sp_raw = reader.read_at(dl_end, sp_bytes)?;
            if sp_raw.len() != sp_bytes {
                return Err(corrupt(dl_end, "truncated sparse doc_lengths"));
            }
            let sp_body = sp_bytes - 4;
            let sp_crc = u32::from_le_bytes(sp_raw[sp_body..].try_into().expect("crc"));
            if rizzdb_log::crc32c(&sp_raw[..sp_body]) != sp_crc {
                return Err(corrupt(
                    dl_end + sp_body as u64,
                    "fts sparse doc_lengths crc mismatch",
                ));
            }
            sparse_doc_lengths.reserve(sparse_dl_count);
            for &chunk in sp_raw[..sp_body].as_chunks::<6>().0 {
                let doc_id = u32::from_le_bytes(chunk[0..4].try_into().expect("u32"));
                let dl = u16::from_le_bytes(chunk[4..6].try_into().expect("u16"));
                sparse_doc_lengths.insert(doc_id, dl);
            }
        }

        // 4. Read & verify sparse dictionary block index (including per-block 1024-bit Bloom).
        if dict_index_len > MAX_DICT_INDEX_LEN {
            return Err(corrupt(dict_index_offset, "dict_index exceeds cap"));
        }
        if dict_index_len < 4
            || dict_index_offset < HEADER_LEN as u64
            || dict_index_offset.checked_add(dict_index_len as u64) != Some(footer_off)
        {
            return Err(corrupt(dict_index_offset, "dict_index out of bounds"));
        }
        let idx_raw = reader.read_at(dict_index_offset, dict_index_len)?;
        if idx_raw.len() != dict_index_len {
            return Err(corrupt(dict_index_offset, "truncated dict_index"));
        }
        let idx_body = dict_index_len - 4;
        let idx_crc = u32::from_le_bytes(idx_raw[idx_body..].try_into().expect("crc"));
        if rizzdb_log::crc32c(&idx_raw[..idx_body]) != idx_crc {
            return Err(corrupt(
                dict_index_offset + idx_body as u64,
                "fts dict_index crc mismatch",
            ));
        }

        let min_sparse_entry = 2 + 12 + BLOCK_BLOOM_BYTES;
        if dict_block_count > idx_body / min_sparse_entry {
            return Err(corrupt(
                dict_index_offset,
                "dict_block_count exceeds dict_index bytes",
            ));
        }
        let mut blocks: Vec<SparseBlockRef> = Vec::with_capacity(dict_block_count);
        let mut pos = 0usize;
        for _ in 0..dict_block_count {
            let tlen_end = pos
                .checked_add(2)
                .filter(|&end| end <= idx_body)
                .ok_or_else(|| {
                    corrupt(dict_index_offset + pos as u64, "truncated sparse term len")
                })?;
            let tlen = u16::from_le_bytes(idx_raw[pos..tlen_end].try_into().expect("u16")) as usize;
            if tlen > tokenize::MAX_TOKEN_BYTES {
                return Err(corrupt(
                    dict_index_offset + pos as u64,
                    "sparse index term exceeds MAX_TOKEN_BYTES",
                ));
            }
            pos = tlen_end;
            let entry_end = pos
                .checked_add(tlen)
                .and_then(|p| p.checked_add(12 + BLOCK_BLOOM_BYTES))
                .filter(|&end| end <= idx_body)
                .ok_or_else(|| {
                    corrupt(
                        dict_index_offset + pos as u64,
                        "truncated sparse index entry",
                    )
                })?;
            let term = std::str::from_utf8(&idx_raw[pos..pos + tlen]).map_err(|_| {
                corrupt(dict_index_offset + pos as u64, "invalid utf8 in dict_index")
            })?;
            if let Some(prev) = blocks.last()
                && term <= prev.first_term.as_ref()
            {
                return Err(corrupt(
                    dict_index_offset + pos as u64,
                    "non-increasing sparse block first_term in dict_index",
                ));
            }
            pos += tlen;
            let block_off = u64::from_le_bytes(idx_raw[pos..pos + 8].try_into().expect("u64"));
            pos += 8;
            let block_len = u32::from_le_bytes(idx_raw[pos..pos + 4].try_into().expect("u32"));
            pos += 4;
            let bloom_bytes: [u8; BLOCK_BLOOM_BYTES] =
                idx_raw[pos..entry_end].try_into().expect("128-byte bloom");
            pos = entry_end;
            if block_len < 6
                || block_off < HEADER_LEN as u64
                || block_off
                    .checked_add(u64::from(block_len))
                    .is_none_or(|end| end > dict_index_offset)
            {
                return Err(corrupt(
                    dict_index_offset + pos as u64,
                    "dict block offset out of bounds",
                ));
            }
            blocks.push(SparseBlockRef {
                first_term: term.into(),
                block_off,
                block_len,
                bloom: BlockBloom(bloom_bytes),
            });
        }
        if pos != idx_body {
            return Err(corrupt(
                dict_index_offset + pos as u64,
                "trailing bytes in dict_index",
            ));
        }

        let seg = Arc::new(DiskFtsSegment {
            file_name: file.to_owned(),
            reader,
            file_len,
            vocab_size,
            blocks,
            block_cache: Mutex::new(BoundedCache::new(
                MAX_CACHED_DICT_BLOCKS,
                MAX_CACHED_DICT_BLOCKS * 16 * 1024,
            )),
            posting_cache: Mutex::new(BoundedCache::new(
                MAX_CACHED_POSTINGS,
                MAX_CACHED_POSTING_BYTES,
            )),
            position_cache: Mutex::new(BoundedCache::new(
                MAX_CACHED_POSITIONS,
                MAX_CACHED_POSITION_BYTES,
            )),
        });

        let (block_min_dl, global_min_dl) = rebuild_block_min_dl(&doc_lengths);
        Ok((
            persisted_ts,
            Self {
                base: Some(seg),
                postings: BTreeMap::new(),
                title_postings: BTreeMap::new(),
                delta_docs: HashMap::new(),
                tombstones: RoaringBitmap::new(),
                doc_lengths,
                sparse_doc_lengths,
                block_min_dl,
                global_min_dl,
                doc_count,
                total_doc_len,
            },
        ))
    }

    /// Decodes a CRC32C-checked v5 (`RZFTS\0\0\x05`) buffer written by [`FtsIndex::encode_with_ts`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::StorageCorrupted`] on bad magic, unsupported version, checksum mismatch,
    /// or truncated payload.
    pub fn decode_with_ts(file: &str, bytes: &[u8]) -> Result<(u64, Self)> {
        let reader: Box<dyn VfsReadFile> = Box::new(SliceReadFile(bytes.into()));
        Self::open_reader(file, reader)
    }

    /// Merges a pre-looked-up disk [`DictEntry`] (minus tombstones) with any live in-memory delta
    /// for the same term. Skips reading `title` postings when `need_title` is `false`.
    fn resolve_entry(
        &self,
        base_entry: Option<&DictEntry>,
        delta_all: Option<&DeltaAllPosting>,
        delta_title: Option<&DeltaTitlePosting>,
        need_title: bool,
    ) -> Result<Option<PostingPair>> {
        match (base_entry, delta_all) {
            (None, None) => Ok(None),
            (None, Some(dp)) => {
                let all = dp.to_posting_list();
                let title = if need_title {
                    delta_title.map(DeltaTitlePosting::to_posting_list)
                } else {
                    None
                };
                Ok(Some((all, title)))
            }
            (Some(be), None) => {
                let Some(seg) = self.base.as_deref() else {
                    return Ok(None);
                };
                let raw_all = seg.read_all_posting(be.all)?;
                let Some(all) = raw_all.subtract_docs(&self.tombstones) else {
                    return Ok(None);
                };
                let title = if need_title {
                    match be.title {
                        Some(disk::DiskTitleRef::SameAsAll) => Some(all.clone()),
                        Some(tp) => {
                            let raw_t = seg.read_title_posting(tp, &raw_all)?;
                            raw_t.subtract_docs(&self.tombstones)
                        }
                        None => None,
                    }
                } else {
                    None
                };
                Ok(Some((all, title)))
            }
            (Some(be), Some(dp)) => {
                let Some(seg) = self.base.as_deref() else {
                    return Ok(None);
                };
                let raw_all = seg.read_all_posting(be.all)?;
                let base_all = raw_all.subtract_docs(&self.tombstones);
                let delta_pl = dp.to_posting_list();
                let all = match base_all {
                    Some(ba) => ba.merge_disjoint(&delta_pl),
                    None => delta_pl,
                };
                if all.bm.is_empty() {
                    return Ok(None);
                }
                let title = if need_title {
                    let base_t = match be.title {
                        Some(tp) => {
                            let raw_t = seg.read_title_posting(tp, &raw_all)?;
                            raw_t.subtract_docs(&self.tombstones)
                        }
                        None => None,
                    };
                    let delta_t = delta_title.map(DeltaTitlePosting::to_posting_list);
                    match (base_t, delta_t) {
                        (None, None) => None,
                        (Some(t), None) | (None, Some(t)) => Some(t),
                        (Some(bt), Some(dt)) => Some(bt.merge_disjoint(&dt)),
                    }
                } else {
                    None
                };
                Ok(Some((all, title)))
            }
        }
    }

    /// Resolves the live `(all_posting, optional_title_posting)` for one exact normalized `term`.
    fn resolve_exact_term(&self, term: &str, need_title: bool) -> Result<Option<PostingPair>> {
        let base_entry = match self.base.as_deref() {
            Some(seg) => seg.lookup_entry(term)?,
            None => None,
        };
        let delta_all = self.postings.get(term);
        let delta_title = if need_title {
            self.title_postings.get(term)
        } else {
            None
        };
        self.resolve_entry(base_entry.as_ref(), delta_all, delta_title, need_title)
    }

    /// Lazily resolves the live [`PositionList`] for one exact normalized `term` (merging the
    /// disk segment minus tombstones with the in-memory delta). Called only for phrase clauses.
    fn resolve_exact_positions(&self, term: &str) -> Result<Option<Arc<PositionList>>> {
        let base_pos = match self.base.as_deref() {
            Some(seg) => match seg.lookup_entry(term)? {
                Some(be) => {
                    let raw_all = seg.read_all_posting(be.all)?;
                    let pos_arc = seg.read_positions(be.all, &raw_all.bm)?;
                    if self.tombstones.is_empty() {
                        Some(pos_arc)
                    } else {
                        let filtered = pos_arc.filter_out(&self.tombstones);
                        (!filtered.doc_ids.is_empty()).then(|| Arc::new(filtered))
                    }
                }
                None => None,
            },
            None => None,
        };
        let delta_pos = self
            .postings
            .get(term)
            .map(DeltaAllPosting::to_position_list);

        match (base_pos, delta_pos) {
            (None, None) => Ok(None),
            (Some(bp), None) => Ok(Some(bp)),
            (None, Some(dp)) => Ok(Some(Arc::new(dp))),
            (Some(bp), Some(dp)) => Ok(Some(Arc::new(PositionList::merge_disjoint(&bp, &dp)))),
        }
    }

    /// Lazily resolves the [`PositionList`] over `(self \ affected) ∪ overlay` for one phrase term.
    fn resolve_exact_positions_with_overlay(
        &self,
        term: &str,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
    ) -> Result<Option<Arc<PositionList>>> {
        let base_pos = self.resolve_exact_positions(term)?.and_then(|p| {
            if affected.is_empty() {
                Some(p)
            } else {
                let filtered = p.filter_out(affected);
                (!filtered.doc_ids.is_empty()).then(|| Arc::new(filtered))
            }
        });
        let ov_pos = overlay.resolve_exact_positions(term)?;
        match (base_pos, ov_pos) {
            (None, None) => Ok(None),
            (Some(p), None) | (None, Some(p)) => Ok(Some(p)),
            (Some(bp), Some(op)) => Ok(Some(Arc::new(PositionList::merge_disjoint(&bp, &op)))),
        }
    }

    /// Resolves up to `max` prefix-matching `(term, all, title)` entries in a single sequential
    /// pass across the disk dictionary blocks and live delta, optionally excluding `exclude` docs.
    fn resolve_prefix_postings(
        &self,
        prefix: &str,
        max: usize,
        skip_exact: bool,
        need_title: bool,
        exclude: Option<&RoaringBitmap>,
        res: &dyn Resources,
    ) -> Result<Vec<(Box<str>, PostingPair)>> {
        let mut out: Vec<(Box<str>, PostingPair)> = Vec::new();
        let has_delta = !self.postings.is_empty();
        let mut seen_from_base: HashSet<Box<str>> = HashSet::new();

        if let Some(seg) = self.base.as_deref()
            && !seg.blocks.is_empty()
        {
            let mut bi = seg.first_block_for_prefix(prefix);
            'blocks: while bi < seg.blocks.len() {
                res.check_cancel()?;
                if bi > 0
                    && !seg.blocks[bi].first_term.starts_with(prefix)
                    && seg.blocks[bi].first_term.as_ref() > prefix
                {
                    break;
                }
                let block = seg.read_dict_block(bi)?;
                for e in block.iter() {
                    let t = e.term.as_ref();
                    if t < prefix {
                        continue;
                    }
                    if !t.starts_with(prefix) {
                        break 'blocks;
                    }
                    if skip_exact && t == prefix {
                        continue;
                    }
                    let delta_all = if has_delta {
                        self.postings.get(t)
                    } else {
                        None
                    };
                    let delta_title = if has_delta && need_title {
                        self.title_postings.get(t)
                    } else {
                        None
                    };
                    if let Some(pair) =
                        self.resolve_entry(Some(e), delta_all, delta_title, need_title)?
                    {
                        if has_delta {
                            seen_from_base.insert(e.term.clone());
                        }
                        if let Some(filtered) = subtract_opt_docs(pair, exclude) {
                            out.push((e.term.clone(), filtered));
                            if out.len() >= max {
                                if !has_delta {
                                    return Ok(out);
                                }
                                break 'blocks;
                            }
                        }
                    }
                }
                bi += 1;
            }
        }

        if has_delta {
            let mut delta_added = 0usize;
            for (scanned, (term, dp)) in self
                .postings
                .range::<str, _>((
                    std::ops::Bound::Included(prefix),
                    std::ops::Bound::Unbounded,
                ))
                .enumerate()
            {
                if (scanned & 0xff) == 0 {
                    res.check_cancel()?;
                }
                if !term.starts_with(prefix) {
                    break;
                }
                if skip_exact && term.as_ref() == prefix {
                    continue;
                }
                if seen_from_base.contains(term.as_ref()) {
                    continue;
                }
                let delta_title = if need_title {
                    self.title_postings.get(term.as_ref())
                } else {
                    None
                };
                if let Some(pair) = self.resolve_entry(None, Some(dp), delta_title, need_title)?
                    && let Some(filtered) = subtract_opt_docs(pair, exclude)
                {
                    out.push((Box::from(term.as_ref()), filtered));
                    delta_added += 1;
                    if delta_added >= max {
                        break;
                    }
                }
            }
            if delta_added > 0 {
                out.sort_by(|a, b| a.0.cmp(&b.0));
                out.truncate(max);
            }
        }

        Ok(out)
    }

    fn collect_prefix_terms(
        &self,
        prefix: &str,
        max: usize,
        skip_exact: bool,
    ) -> Result<Vec<(String, u64)>> {
        let mut seen: BTreeMap<String, u64> = BTreeMap::new();

        if let Some(seg) = self.base.as_deref()
            && !seg.blocks.is_empty()
        {
            let mut bi = seg.first_block_for_prefix(prefix);
            'blocks: while bi < seg.blocks.len() {
                if bi > 0
                    && !seg.blocks[bi].first_term.starts_with(prefix)
                    && seg.blocks[bi].first_term.as_ref() > prefix
                {
                    break;
                }
                let block = seg.read_dict_block(bi)?;
                for e in block.iter() {
                    let t = e.term.as_ref();
                    if t < prefix {
                        continue;
                    }
                    if !t.starts_with(prefix) {
                        break 'blocks;
                    }
                    if skip_exact && t == prefix {
                        continue;
                    }
                    seen.insert(t.to_owned(), e.all.df());
                    if seen.len() >= max {
                        break 'blocks;
                    }
                }
                bi += 1;
            }
        }

        for (term, dp) in self.postings.range::<str, _>((
            std::ops::Bound::Included(prefix),
            std::ops::Bound::Unbounded,
        )) {
            if !term.starts_with(prefix) {
                break;
            }
            if skip_exact && term.as_ref() == prefix {
                continue;
            }
            seen.entry(term.to_string())
                .and_modify(|df| *df += dp.len())
                .or_insert_with(|| dp.len());
            if seen.len() >= max * 2 {
                break;
            }
        }

        Ok(seen.into_iter().take(max).collect())
    }

    /// Returns up to `limit` vocabulary terms starting with the normalized `prefix`, ordered by
    /// descending document frequency.
    ///
    /// # Errors
    ///
    /// Propagates lazy disk dictionary corruption or VFS I/O errors.
    pub fn suggest_terms(&self, prefix: &str, limit: usize) -> Result<Vec<(String, u64)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let tokens = tokenize(prefix, false);
        let Some(last) = tokens.last() else {
            return Ok(Vec::new());
        };
        let mut hits =
            self.collect_prefix_terms(last.as_str(), MAX_PREFIX_EXPANSIONS * 2, false)?;
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(limit);
        Ok(hits)
    }

    fn collect_typo_matches(
        &self,
        tok: &str,
        need_title: bool,
        exclude: Option<&RoaringBitmap>,
        res: &dyn Resources,
    ) -> Result<Vec<(Box<str>, PostingPair)>> {
        let mut matches: Vec<(Box<str>, PostingPair)> = Vec::new();
        let mut visited: HashSet<Box<str>> = HashSet::new();

        if let Some(seg) = self.base.as_deref()
            && !seg.blocks.is_empty()
        {
            if tok.len() <= 30 && tok.is_ascii() {
                let mut hit_blocks: Vec<usize> = Vec::new();
                for_each_edit_distance_one(tok, |cand| {
                    if let Some(bi) = seg.block_for_term(cand)
                        && seg.blocks[bi].bloom.may_contain(cand)
                        && !hit_blocks.contains(&bi)
                    {
                        hit_blocks.push(bi);
                    }
                    true
                });

                hit_blocks.sort_unstable();
                let auto = Lev1Automaton::new(tok.as_bytes());
                for bi in hit_blocks {
                    res.check_cancel()?;
                    let block = seg.read_dict_block(bi)?;
                    for e in block.iter() {
                        let is_hit = match &auto {
                            Some(a) => {
                                let mut st = a.start();
                                let mut alive = true;
                                for &b in e.term.as_bytes() {
                                    st = a.accept(st, b);
                                    if !a.can_match(st) {
                                        alive = false;
                                        break;
                                    }
                                }
                                alive && a.is_match(st)
                            }
                            None => within_edit_distance_one(tok, e.term.as_ref()),
                        };
                        if is_hit && visited.insert(e.term.clone()) {
                            let delta_all = self.postings.get(e.term.as_ref());
                            let delta_title = if need_title {
                                self.title_postings.get(e.term.as_ref())
                            } else {
                                None
                            };
                            if let Some(pair) =
                                self.resolve_entry(Some(e), delta_all, delta_title, need_title)?
                                && let Some(filtered) = subtract_opt_docs(pair, exclude)
                            {
                                matches.push((e.term.clone(), filtered));
                                if matches.len() >= MAX_TYPO_EXPANSIONS {
                                    return Ok(matches);
                                }
                            }
                        }
                    }
                }
            } else {
                for bi in 0..seg.blocks.len() {
                    res.check_cancel()?;
                    let block = seg.read_dict_block(bi)?;
                    for e in block.iter() {
                        if within_edit_distance_one(tok, e.term.as_ref())
                            && visited.insert(e.term.clone())
                        {
                            let delta_all = self.postings.get(e.term.as_ref());
                            let delta_title = if need_title {
                                self.title_postings.get(e.term.as_ref())
                            } else {
                                None
                            };
                            if let Some(pair) =
                                self.resolve_entry(Some(e), delta_all, delta_title, need_title)?
                                && let Some(filtered) = subtract_opt_docs(pair, exclude)
                            {
                                matches.push((e.term.clone(), filtered));
                                if matches.len() >= MAX_TYPO_EXPANSIONS {
                                    return Ok(matches);
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut delta_err: Option<Error> = None;
        collect_btree_typo_terms(
            &self.postings,
            tok,
            |term| {
                if !visited.contains(term) {
                    match self.resolve_exact_term(term, need_title) {
                        Ok(Some(pair)) => {
                            visited.insert(Box::from(term));
                            if let Some(filtered) = subtract_opt_docs(pair, exclude) {
                                matches.push((Box::from(term), filtered));
                                if matches.len() >= MAX_TYPO_EXPANSIONS {
                                    return false;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            delta_err = Some(e);
                            return false;
                        }
                    }
                }
                true
            },
            res,
        )?;
        if let Some(e) = delta_err {
            return Err(e);
        }

        Ok(matches)
    }

    /// Resolves free tokens and exact phrase clauses into sorted [`ResolvedToken`]s plus the list
    /// of multi-term phrase clauses to verify positionally after bitmap intersection.
    fn resolve_query_tokens(
        &self,
        query: &str,
        need_title: bool,
        res: &dyn Resources,
    ) -> Result<Option<ResolvedQuery>> {
        let parsed = parse_query(query);
        if parsed.is_empty() || self.doc_count == 0 {
            return Ok(None);
        }

        let mut resolved: Vec<ResolvedToken> =
            Vec::with_capacity(parsed.free_tokens.len() + parsed.phrases.len() * 2);
        let mut used_typo_fallback = false;

        for (tok, explicit_prefix, exact_only) in &parsed.free_tokens {
            res.check_cancel()?;
            let exact = self.resolve_exact_term(tok.as_str(), need_title)?;
            let mut expanded = Vec::new();

            if !*exact_only {
                let should_prefix = *explicit_prefix || exact.is_none();
                if should_prefix {
                    let prefix_hits = self.resolve_prefix_postings(
                        tok.as_str(),
                        MAX_PREFIX_EXPANSIONS,
                        exact.is_some(),
                        need_title,
                        None,
                        res,
                    )?;
                    for (_, (post, title_post)) in prefix_hits {
                        expanded.push((post, title_post, 0.75));
                    }
                }

                if exact.is_none() && expanded.is_empty() && tok.len() >= 4 {
                    let typos = self.collect_typo_matches(tok.as_str(), need_title, None, res)?;
                    if !typos.is_empty() {
                        used_typo_fallback = true;
                        for (_, (post, title_post)) in typos {
                            expanded.push((post, title_post, 0.55));
                        }
                    }
                }
            }

            let Some(rt) = build_resolved_token(exact, expanded) else {
                return Ok(None);
            };
            resolved.push(rt);
        }

        for phrase in &parsed.phrases {
            for term in phrase {
                res.check_cancel()?;
                let Some(exact) = self.resolve_exact_term(term.as_str(), need_title)? else {
                    return Ok(None);
                };
                let Some(rt) = build_resolved_token(Some(exact), Vec::new()) else {
                    return Ok(None);
                };
                resolved.push(rt);
            }
        }

        resolved.sort_by_key(ResolvedToken::bitmap_len);
        Ok(Some((resolved, parsed.phrases, used_typo_fallback)))
    }

    fn resolve_query_tokens_with_overlay(
        &self,
        query: &str,
        need_title: bool,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
        eff_doc_count: u64,
        res: &dyn Resources,
    ) -> Result<Option<ResolvedQuery>> {
        let parsed = parse_query(query);
        if parsed.is_empty() || eff_doc_count == 0 {
            return Ok(None);
        }

        let mut resolved: Vec<ResolvedToken> =
            Vec::with_capacity(parsed.free_tokens.len() + parsed.phrases.len() * 2);
        let mut used_typo_fallback = false;

        for (tok, explicit_prefix, exact_only) in &parsed.free_tokens {
            res.check_cancel()?;
            let base_exact = self
                .resolve_exact_term(tok.as_str(), need_title)?
                .and_then(|p| subtract_opt_docs(p, Some(affected)));
            let ov_exact = overlay.resolve_exact_term(tok.as_str(), need_title)?;
            let exact = merge_posting_pairs(base_exact, ov_exact);

            let mut expanded = Vec::new();
            if !*exact_only {
                let should_prefix = *explicit_prefix || exact.is_none();
                if should_prefix {
                    let base_pref = self.resolve_prefix_postings(
                        tok.as_str(),
                        MAX_PREFIX_EXPANSIONS,
                        exact.is_some(),
                        need_title,
                        Some(affected),
                        res,
                    )?;
                    let ov_pref = overlay.resolve_prefix_postings(
                        tok.as_str(),
                        MAX_PREFIX_EXPANSIONS,
                        exact.is_some(),
                        need_title,
                        None,
                        res,
                    )?;
                    for (post, title_post) in
                        merge_named_postings(base_pref, ov_pref, MAX_PREFIX_EXPANSIONS)
                    {
                        expanded.push((post, title_post, 0.75));
                    }
                }

                if exact.is_none() && expanded.is_empty() && tok.len() >= 4 {
                    let base_typos =
                        self.collect_typo_matches(tok.as_str(), need_title, Some(affected), res)?;
                    let ov_typos =
                        overlay.collect_typo_matches(tok.as_str(), need_title, None, res)?;
                    let merged_typos =
                        merge_named_postings(base_typos, ov_typos, MAX_TYPO_EXPANSIONS);
                    if !merged_typos.is_empty() {
                        used_typo_fallback = true;
                        for (post, title_post) in merged_typos {
                            expanded.push((post, title_post, 0.55));
                        }
                    }
                }
            }

            let Some(rt) = build_resolved_token(exact, expanded) else {
                return Ok(None);
            };
            resolved.push(rt);
        }

        for phrase in &parsed.phrases {
            for term in phrase {
                res.check_cancel()?;
                let base_exact = self
                    .resolve_exact_term(term.as_str(), need_title)?
                    .and_then(|p| subtract_opt_docs(p, Some(affected)));
                let ov_exact = overlay.resolve_exact_term(term.as_str(), need_title)?;
                let Some(exact) = merge_posting_pairs(base_exact, ov_exact) else {
                    return Ok(None);
                };
                let Some(rt) = build_resolved_token(Some(exact), Vec::new()) else {
                    return Ok(None);
                };
                resolved.push(rt);
            }
        }

        resolved.sort_by_key(ResolvedToken::bitmap_len);
        Ok(Some((resolved, parsed.phrases, used_typo_fallback)))
    }

    /// Filters candidate `matched` bitmap to documents satisfying every contiguous phrase clause.
    fn filter_phrases(
        &self,
        mut matched: RoaringBitmap,
        phrases: &[Vec<String>],
        overlay: Option<(&RoaringBitmap, &FtsIndex)>,
        res: &dyn Resources,
    ) -> Result<RoaringBitmap> {
        if phrases.is_empty() || matched.is_empty() {
            return Ok(matched);
        }
        let mut pos_cache: HashMap<&str, Arc<PositionList>> = HashMap::new();
        for phrase in phrases {
            if matched.is_empty() {
                break;
            }
            for term in phrase {
                if !pos_cache.contains_key(term.as_str()) {
                    let loaded = match overlay {
                        Some((affected, ov)) => {
                            self.resolve_exact_positions_with_overlay(term, affected, ov)?
                        }
                        None => self.resolve_exact_positions(term)?,
                    };
                    let Some(pl) = loaded else {
                        return Ok(RoaringBitmap::new());
                    };
                    pos_cache.insert(term.as_str(), pl);
                }
            }
            let lists: Vec<&PositionList> = phrase
                .iter()
                .map(|t| pos_cache[t.as_str()].as_ref())
                .collect();
            let mut next_matched = RoaringBitmap::new();
            for (idx, doc_id) in matched.iter().enumerate() {
                if (idx & 0x3f) == 0 {
                    res.check_cancel()?;
                }
                if doc_matches_phrase(doc_id, &lists, res)? {
                    next_matched.push(doc_id);
                }
            }
            matched = next_matched;
        }
        Ok(matched)
    }

    /// Computes exact `(eff_doc_count, eff_total_doc_len)` for `(self \ affected) ∪ overlay`.
    fn overlay_corpus_stats(&self, affected: &RoaringBitmap, overlay: &FtsIndex) -> (u64, u64) {
        let mut eff_docs = self.doc_count;
        let mut eff_total_len = self.total_doc_len;
        for doc_id in affected.iter() {
            let old_dl = self.doc_len(doc_id);
            if old_dl > 0 {
                eff_docs = eff_docs.saturating_sub(1);
                eff_total_len = eff_total_len.saturating_sub(u64::from(old_dl));
            }
        }
        (
            eff_docs.saturating_add(overlay.doc_count),
            eff_total_len.saturating_add(overlay.total_doc_len),
        )
    }

    /// Searches the index for `query`, optionally intersecting with a pre-computed `filter`
    /// roaring bitmap, and returns both the exact `matched` bitmap and up to `limit` exact
    /// Block-Max WAND Okapi BM25-ranked document IDs.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult> {
        if filter.is_some_and(RoaringBitmap::is_empty) {
            return Ok(FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            });
        }
        let need_title = limit > 0;
        let Some((mut resolved, phrases, used_typo_fallback)) =
            self.resolve_query_tokens(query, need_title, res)?
        else {
            return Ok(FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            });
        };

        let mut matched = if let Some(f) = filter {
            intersect_with_filter(&resolved, f, res)?
        } else if resolved.len() == 1 {
            if limit == 0 && phrases.is_empty() {
                let only = resolved.pop().expect("len == 1");
                let matched = only.bitmap.into_owned();
                let total_hits = matched.len();
                return Ok(FtsSearchResult {
                    total_hits,
                    matched,
                    top_docs: Vec::new(),
                    used_typo_fallback,
                });
            }
            resolved[0].bitmap.as_ref().clone()
        } else {
            intersect_resolved(&resolved, res)?
        };

        if !phrases.is_empty() {
            matched = self.filter_phrases(matched, &phrases, None, res)?;
        }

        let total_hits = matched.len();
        if total_hits == 0 || limit == 0 {
            return Ok(FtsSearchResult {
                total_hits,
                matched,
                top_docs: Vec::new(),
                used_typo_fallback,
            });
        }

        let top_docs = if self.sparse_doc_lengths.is_empty() {
            score_top_k(
                &matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                &self.doc_lengths,
                &self.block_min_dl,
                self.global_min_dl,
                limit,
                res,
            )?
        } else {
            score_top_k_with_dl_fn(
                &matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                |d| self.doc_len(d),
                limit,
                res,
            )?
        };

        Ok(FtsSearchResult {
            total_hits,
            matched,
            top_docs,
            used_typo_fallback,
        })
    }

    /// Searches the index for `query` and returns `(total_hits, top_docs, used_typo_fallback)`
    /// without cloning the full `matched` bitmap for single-token unfiltered non-phrase queries.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search_top_k(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult> {
        self.search_top_k_inner(query, filter, limit, false, res)
    }

    /// Like [`Self::search_top_k`], retaining every document whose BM25 score equals the `limit`-th
    /// highest score so callers can resolve secondary `ORDER BY` tie-breakers without scanning
    /// lower-scoring matches.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search_top_k_with_ties(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult> {
        self.search_top_k_inner(query, filter, limit, true, res)
    }

    fn search_top_k_inner(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        include_ties: bool,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult> {
        if filter.is_some_and(RoaringBitmap::is_empty) {
            return Ok((0, Vec::new(), false));
        }
        let need_title = limit > 0;
        let Some((resolved, phrases, used_typo_fallback)) =
            self.resolve_query_tokens(query, need_title, res)?
        else {
            return Ok((0, Vec::new(), false));
        };

        let owned_matched;
        let matched: &RoaringBitmap = if !phrases.is_empty() {
            let cand = if let Some(f) = filter {
                intersect_with_filter(&resolved, f, res)?
            } else if resolved.len() == 1 {
                resolved[0].bitmap.as_ref().clone()
            } else {
                intersect_resolved(&resolved, res)?
            };
            owned_matched = self.filter_phrases(cand, &phrases, None, res)?;
            &owned_matched
        } else if let Some(f) = filter {
            owned_matched = intersect_with_filter(&resolved, f, res)?;
            &owned_matched
        } else if resolved.len() == 1 {
            resolved[0].bitmap.as_ref()
        } else {
            owned_matched = intersect_resolved(&resolved, res)?;
            &owned_matched
        };

        let total_hits = matched.len();
        if total_hits == 0 || limit == 0 {
            return Ok((total_hits, Vec::new(), used_typo_fallback));
        }

        let top_docs = if self.sparse_doc_lengths.is_empty() {
            if include_ties {
                score_top_k_with_ties(
                    matched,
                    &resolved,
                    self.doc_count,
                    self.total_doc_len,
                    &self.doc_lengths,
                    &self.block_min_dl,
                    self.global_min_dl,
                    limit,
                    res,
                )?
            } else {
                score_top_k(
                    matched,
                    &resolved,
                    self.doc_count,
                    self.total_doc_len,
                    &self.doc_lengths,
                    &self.block_min_dl,
                    self.global_min_dl,
                    limit,
                    res,
                )?
            }
        } else if include_ties {
            score_top_k_with_ties_dl_fn(
                matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                |d| self.doc_len(d),
                limit,
                res,
            )?
        } else {
            score_top_k_with_dl_fn(
                matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                |d| self.doc_len(d),
                limit,
                res,
            )?
        };

        Ok((total_hits, top_docs, used_typo_fallback))
    }

    /// Searches the exact MVCC snapshot view `(self \ affected) ∪ overlay`, adjusting membership,
    /// document frequencies, corpus statistics (`doc_count`, `total_doc_len`), true per-doc `tf`,
    /// exact phrases, and BM25 top-K ranking for rows mutated after the snapshot or in the
    /// transaction's own write set.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search_with_overlay(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
        res: &dyn Resources,
    ) -> Result<FtsSearchResult> {
        if affected.is_empty() && overlay.doc_count == 0 {
            return self.search(query, filter, limit, res);
        }
        if filter.is_some_and(RoaringBitmap::is_empty) {
            return Ok(FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            });
        }
        let (eff_doc_count, eff_total_doc_len) = self.overlay_corpus_stats(affected, overlay);
        let need_title = limit > 0;
        let Some((mut resolved, phrases, used_typo_fallback)) = self
            .resolve_query_tokens_with_overlay(
                query,
                need_title,
                affected,
                overlay,
                eff_doc_count,
                res,
            )?
        else {
            return Ok(FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            });
        };

        let mut matched = if let Some(f) = filter {
            intersect_with_filter(&resolved, f, res)?
        } else if resolved.len() == 1 {
            if limit == 0 && phrases.is_empty() {
                let only = resolved.pop().expect("len == 1");
                let matched = only.bitmap.into_owned();
                let total_hits = matched.len();
                return Ok(FtsSearchResult {
                    total_hits,
                    matched,
                    top_docs: Vec::new(),
                    used_typo_fallback,
                });
            }
            resolved[0].bitmap.as_ref().clone()
        } else {
            intersect_resolved(&resolved, res)?
        };

        if !phrases.is_empty() {
            matched = self.filter_phrases(matched, &phrases, Some((affected, overlay)), res)?;
        }

        let total_hits = matched.len();
        if total_hits == 0 || limit == 0 {
            return Ok(FtsSearchResult {
                total_hits,
                matched,
                top_docs: Vec::new(),
                used_typo_fallback,
            });
        }

        let top_docs = score_top_k_with_dl_fn(
            &matched,
            &resolved,
            eff_doc_count,
            eff_total_doc_len,
            |d| {
                let ov_dl = overlay.doc_len(d);
                if ov_dl > 0 {
                    ov_dl
                } else if affected.contains(d) {
                    0
                } else {
                    self.doc_len(d)
                }
            },
            limit,
            res,
        )?;

        Ok(FtsSearchResult {
            total_hits,
            matched,
            top_docs,
            used_typo_fallback,
        })
    }

    /// Top-K variant of [`Self::search_with_overlay`] that avoids cloning the full match bitmap
    /// for single-token unfiltered non-phrase queries.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search_top_k_with_overlay(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult> {
        self.search_top_k_with_overlay_inner(query, filter, limit, affected, overlay, false, res)
    }

    /// Like [`Self::search_top_k_with_overlay`], retaining every document whose BM25 score equals
    /// the `limit`-th highest score.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search_top_k_with_ties_overlay(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult> {
        self.search_top_k_with_overlay_inner(query, filter, limit, affected, overlay, true, res)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_top_k_with_overlay_inner(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
        include_ties: bool,
        res: &dyn Resources,
    ) -> Result<FtsTopKResult> {
        if affected.is_empty() && overlay.doc_count == 0 {
            return self.search_top_k_inner(query, filter, limit, include_ties, res);
        }
        if filter.is_some_and(RoaringBitmap::is_empty) {
            return Ok((0, Vec::new(), false));
        }
        let (eff_doc_count, eff_total_doc_len) = self.overlay_corpus_stats(affected, overlay);
        let need_title = limit > 0;
        let Some((resolved, phrases, used_typo_fallback)) = self
            .resolve_query_tokens_with_overlay(
                query,
                need_title,
                affected,
                overlay,
                eff_doc_count,
                res,
            )?
        else {
            return Ok((0, Vec::new(), false));
        };

        let owned_matched;
        let matched: &RoaringBitmap = if !phrases.is_empty() {
            let cand = if let Some(f) = filter {
                intersect_with_filter(&resolved, f, res)?
            } else if resolved.len() == 1 {
                resolved[0].bitmap.as_ref().clone()
            } else {
                intersect_resolved(&resolved, res)?
            };
            owned_matched = self.filter_phrases(cand, &phrases, Some((affected, overlay)), res)?;
            &owned_matched
        } else if let Some(f) = filter {
            owned_matched = intersect_with_filter(&resolved, f, res)?;
            &owned_matched
        } else if resolved.len() == 1 {
            resolved[0].bitmap.as_ref()
        } else {
            owned_matched = intersect_resolved(&resolved, res)?;
            &owned_matched
        };

        let total_hits = matched.len();
        if total_hits == 0 || limit == 0 {
            return Ok((total_hits, Vec::new(), used_typo_fallback));
        }

        let dl_fn = |d| {
            let ov_dl = overlay.doc_len(d);
            if ov_dl > 0 {
                ov_dl
            } else if affected.contains(d) {
                0
            } else {
                self.doc_len(d)
            }
        };
        let top_docs = if include_ties {
            score_top_k_with_ties_dl_fn(
                matched,
                &resolved,
                eff_doc_count,
                eff_total_doc_len,
                dl_fn,
                limit,
                res,
            )?
        } else {
            score_top_k_with_dl_fn(
                matched,
                &resolved,
                eff_doc_count,
                eff_total_doc_len,
                dl_fn,
                limit,
                res,
            )?
        };

        Ok((total_hits, top_docs, used_typo_fallback))
    }
}

/// Returns `true` if `doc_id` contains consecutive positions `p, p+1, ..., p+(k-1)` across `lists`.
#[inline]
fn doc_matches_phrase(doc_id: u32, lists: &[&PositionList], res: &dyn Resources) -> Result<bool> {
    debug_assert!(lists.len() >= 2);
    let p0 = lists[0].positions_of(doc_id);
    if p0.is_empty() {
        return Ok(false);
    }
    let rest: Vec<&[u32]> = lists[1..].iter().map(|l| l.positions_of(doc_id)).collect();
    if rest.iter().any(|s| s.is_empty()) {
        return Ok(false);
    }
    'outer: for (pi, &start_pos) in p0.iter().enumerate() {
        if (pi & 0xff) == 0 {
            res.check_cancel()?;
        }
        for (offset_idx, slice) in rest.iter().enumerate() {
            let Some(target) = start_pos.checked_add((offset_idx + 1) as u32) else {
                continue 'outer;
            };
            if slice.binary_search(&target).is_err() {
                continue 'outer;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

type PostingPair = (PostingList, Option<PostingList>);
type ResolvedQuery = (Vec<ResolvedToken>, Vec<Vec<String>>, bool);

fn subtract_opt_docs(pair: PostingPair, exclude: Option<&RoaringBitmap>) -> Option<PostingPair> {
    let Some(ex) = exclude else {
        return Some(pair);
    };
    if ex.is_empty() {
        return Some(pair);
    }
    let (all_pl, title_opt) = pair;
    let all = all_pl.subtract_docs(ex)?;
    let title = title_opt.and_then(|t| t.subtract_docs(ex));
    Some((all, title))
}

fn merge_posting_pairs(a: Option<PostingPair>, b: Option<PostingPair>) -> Option<PostingPair> {
    match (a, b) {
        (None, None) => None,
        (Some(p), None) | (None, Some(p)) => Some(p),
        (Some((a_all, a_title)), Some((b_all, b_title))) => {
            let all = a_all.merge_disjoint(&b_all);
            let title = match (a_title, b_title) {
                (None, None) => None,
                (Some(t), None) | (None, Some(t)) => Some(t),
                (Some(at), Some(bt)) => Some(at.merge_disjoint(&bt)),
            };
            Some((all, title))
        }
    }
}

fn merge_named_postings(
    a: Vec<(Box<str>, PostingPair)>,
    b: Vec<(Box<str>, PostingPair)>,
    max: usize,
) -> Vec<PostingPair> {
    if b.is_empty() {
        return a.into_iter().take(max).map(|(_, p)| p).collect();
    }
    if a.is_empty() {
        return b.into_iter().take(max).map(|(_, p)| p).collect();
    }
    let mut map: BTreeMap<Box<str>, PostingPair> = BTreeMap::new();
    for (term, pair) in a.into_iter().chain(b) {
        match map.remove(&term) {
            Some(existing) => {
                if let Some(merged) = merge_posting_pairs(Some(existing), Some(pair)) {
                    map.insert(term, merged);
                }
            }
            None => {
                map.insert(term, pair);
            }
        }
    }
    map.into_values().take(max).collect()
}

fn build_resolved_token(
    exact: Option<PostingPair>,
    expanded: Vec<(PostingList, Option<PostingList>, f32)>,
) -> Option<ResolvedToken> {
    let bitmap = match (&exact, expanded.as_slice()) {
        (None, []) => return None,
        (Some((exact_all, _)), []) => TokenBitmap::Shared(Arc::clone(&exact_all.bm)),
        (None, [(only_all, _, _)]) => TokenBitmap::Shared(Arc::clone(&only_all.bm)),
        (Some((exact_all, _)), _) => {
            let mut bm = exact_all.bm.as_ref().clone();
            for (post, _, _) in &expanded {
                bm |= post.bm.as_ref();
            }
            TokenBitmap::Owned(bm)
        }
        (None, _) => {
            let mut bm = expanded[0].0.bm.as_ref().clone();
            for (post, _, _) in &expanded[1..] {
                bm |= post.bm.as_ref();
            }
            TokenBitmap::Owned(bm)
        }
    };
    if bitmap.as_ref().is_empty() {
        return None;
    }
    Some(ResolvedToken {
        bitmap,
        exact,
        expanded,
    })
}

fn intersect_with_filter(
    resolved: &[ResolvedToken],
    filter: &RoaringBitmap,
    res: &dyn Resources,
) -> Result<RoaringBitmap> {
    let mut m = resolved[0].bitmap.as_ref() & filter;
    for (idx, rt) in resolved[1..].iter().enumerate() {
        if (idx & 0x3f) == 0 {
            res.check_cancel()?;
        }
        if m.is_empty() {
            break;
        }
        m &= rt.bitmap.as_ref();
    }
    Ok(m)
}

fn intersect_resolved(resolved: &[ResolvedToken], res: &dyn Resources) -> Result<RoaringBitmap> {
    let mut m = resolved[0].bitmap.as_ref() & resolved[1].bitmap.as_ref();
    for (idx, rt) in resolved[2..].iter().enumerate() {
        if (idx & 0x3f) == 0 {
            res.check_cancel()?;
        }
        if m.is_empty() {
            break;
        }
        m &= rt.bitmap.as_ref();
    }
    Ok(m)
}

impl ResolvedToken {
    #[inline]
    fn bitmap_len(&self) -> u64 {
        self.bitmap.len()
    }
}

#[cfg(test)]
mod tests;
