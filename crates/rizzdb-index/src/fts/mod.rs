//! Native inverted roaring-bitmap Full-Text Search index.
//!
//! Designed for embedded HTAP and faceted catalog search under tight memory budgets
//! (e.g. 1,000,000 products with unique SKU tokens inside 512 MiB RAM):
//!
//! - **Normalization:** ASCII lowercasing, Latin diacritics folding (`á→a`, `č→c`, `ř→r`,
//!   `ü→u`, `é→e`, …), light English plural stemming, and hyphen/slash compound folding so
//!   `"wifi"` matches `"Wi-Fi 7"` and `"usbc"` matches `"USB-C"`.
//! - **Lazy disk-backed blocked dictionary (`RZFTS\0\0\x04`, format v4):** Persisted `.fts` segments
//!   store a compact front-coded sorted term dictionary in 128-term CRC32C-checked blocks with
//!   a tiny sparse index loaded at open (`O(vocab / 128)` RAM). Singleton postings (`df == 1`,
//!   such as unique SKUs) are stored inline as a 4-byte `doc_id` inside the dictionary entry
//!   (zero extra disk I/O), while multi-doc roaring bitmaps are loaded on demand into a bounded
//!   cache. Live commits write into a small in-memory delta + tombstone bitmap merged lazily on
//!   query and streamed out in a single sequential pass on checkpoint.
//! - **Matching:** Multi-token AND, exact + prefix expansion, and Damerau-Levenshtein
//!   edit-distance-1 typo fallback when a token (len ≥ 4) has no exact or prefix match.
//! - **Ranking:** BM25 (`k1 = 1.2`, `b = 0.75`) with 2× title-field boost and exact-match
//!   boost, bounded over top candidates so broad queries stay sub-5 ms even at 1M documents.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc as StdArc;

use rizzdb_base::sync::{Arc, Mutex};
use rizzdb_core::{Error, Result};

/// Immutable shared term key for in-memory FTS deltas and their per-doc forward index.
/// Uses `std::sync::Arc` rather than the loom shim because term slices are immutable once created.
pub(super) type TermKey = StdArc<str>;
use rizzdb_log::VfsReadFile;
use roaring::RoaringBitmap;

/// Maximum prefix terms expanded per query token (prevents 1-char prefixes from unioning the
/// entire vocabulary).
const MAX_PREFIX_EXPANSIONS: usize = 64;

/// Magic header & footer tag for lazy disk-backed blocked `.fts` files (ADR-0046, ADR-0053).
const MAGIC_V4: &[u8; 8] = b"RZFTS\0\0\x04";

/// The `.fts` file format version: 4 adds a 1024-bit per-block Bloom filter (`BLOCK_BLOOM_BYTES`
/// = 128 B) in the sparse block index for O(1) negative lookups and sub-millisecond automaton typo
/// pruning; older versions (1, 2, 3) and pre-unification magics are automatically rebuilt on open.
const FORMAT_VERSION: u32 = 4;

/// Number of sorted terms packed into each front-coded dictionary block.
const DICT_BLOCK_TERMS: usize = 128;

/// Fixed footer length in bytes at the end of a v4 `.fts` file.
const FOOTER_LEN: usize = 76;

/// Header length in bytes at offset 0 of a v4 `.fts` file (`MAGIC_V4` + `FORMAT_VERSION`).
const HEADER_LEN: usize = 12;

/// Maximum decoded dictionary blocks retained in the per-segment bounded cache.
const MAX_CACHED_DICT_BLOCKS: usize = 256;

/// Maximum deserialized roaring bitmaps retained in the per-segment bounded posting cache.
const MAX_CACHED_POSTINGS: usize = 256;

/// Maximum aggregate serialized bytes retained in the per-segment bounded posting cache.
const MAX_CACHED_POSTING_BYTES: usize = 8 * 1024 * 1024;

/// Maximum typo-matched vocabulary terms unioned per query token.
const MAX_TYPO_EXPANSIONS: usize = 16;

/// Upper bound on the dense `doc_lengths: Vec<u16>` array (`4M * 2 B = 8 MiB`). Documents with
/// `doc_id >= MAX_DENSE_DOC_LENGTHS` are stored in `sparse_doc_lengths` so sparse high row IDs
/// cannot force gigabyte allocations.
pub(super) const MAX_DENSE_DOC_LENGTHS: usize = 4 * 1024 * 1024;

mod automaton;
mod bulk;
mod disk;
mod tokenize;
mod wand;

pub use bulk::{FtsBulkBuilder, SortedFtsShard};
pub use tokenize::{stem, tokenize, within_edit_distance_one};

use automaton::{
    BLOCK_BLOOM_BYTES, BlockBloom, Lev1Automaton, collect_btree_typo_terms,
    for_each_edit_distance_one,
};
use disk::{
    BaseTermCursor, BoundedCache, DictEntry, DiskFtsSegment, SliceReadFile, SparseBlockRef,
    StreamWriter, flush_dict_block, write_posting_bm, write_posting_set,
    write_v4_header_and_doc_lengths, write_v4_sparse_and_footer,
};
use tokenize::{TokenizeScratch, tokenize_query};
use wand::{
    ResolvedToken, TokenBitmap, WAND_BLOCK_SHIFT, rebuild_block_min_dl, recompute_global_min,
    recompute_single_block_min, score_top_k, score_top_k_with_dl_fn,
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

    fn to_bitmap(&self) -> RoaringBitmap {
        match self {
            Self::One(id) => {
                let mut bm = RoaringBitmap::new();
                bm.insert(*id);
                bm
            }
            Self::Many(bm) => bm.clone(),
        }
    }

    fn union_into(&self, dst: &mut RoaringBitmap) {
        match self {
            Self::One(id) => {
                dst.insert(*id);
            }
            Self::Many(bm) => {
                *dst |= bm;
            }
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Many(bm) => bm.serialized_size(),
        }
    }
}

/// Compact hybrid inverted roaring-bitmap Full-Text Search index: an optional lazy disk-backed
/// base segment (`RZFTS\0\0\x04`) overlaid with a small in-memory delta and tombstone bitmap for
/// recent commits.
#[derive(Clone, Debug, Default)]
pub struct FtsIndex {
    /// Immutable lazy disk-backed segment (populated on `open_reader` / after `persist_one`).
    base: Option<Arc<DiskFtsSegment>>,
    /// In-memory delta: term -> posting set of documents added/updated since `base`.
    postings: BTreeMap<TermKey, PostingSet>,
    /// In-memory delta: term -> title-field posting set since `base`.
    title_postings: BTreeMap<TermKey, PostingSet>,
    /// Forward index for documents currently present in `postings` / `title_postings`: maps
    /// `doc_id -> (all_terms, title_term_count)` where `&all_terms[..title_term_count]` are in
    /// `title_postings` and all entries are in `postings`. Empty after lazy `open_reader`.
    delta_docs: HashMap<u32, (Box<[TermKey]>, u32)>,
    /// Document IDs deleted or replaced since `base` (subtracted from `base` postings on read).
    tombstones: RoaringBitmap,
    /// Dense document token lengths indexed by `doc_id < MAX_DENSE_DOC_LENGTHS` (`0` = absent).
    doc_lengths: Vec<u16>,
    /// Overflow document token lengths for sparse `doc_id >= MAX_DENSE_DOC_LENGTHS`.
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

/// Reusable scratch buffers for [`FtsIndex::insert_doc_with_scratch`], amortizing tokenization
/// and term-list allocations across batched commits.
#[derive(Default)]
pub struct FtsInsertScratch {
    tok: TokenizeScratch,
    doc_terms: Vec<TermKey>,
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
        } else if idx >= MAX_DENSE_DOC_LENGTHS {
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

    /// Inserts `doc_id` into `self.postings` for `tok`, returning a shared [`TermKey`] that
    /// reuses the existing key allocation whenever `tok` is already present in the delta.
    #[inline]
    fn insert_delta_posting(&mut self, tok: &str, doc_id: u32) -> TermKey {
        if let Some((existing_key, _)) = self.postings.get_key_value(tok) {
            let key = StdArc::clone(existing_key);
            if let Some(ps) = self.postings.get_mut(tok) {
                ps.insert(doc_id);
            }
            return key;
        }
        let key: TermKey = StdArc::from(tok);
        self.postings
            .insert(StdArc::clone(&key), PostingSet::One(doc_id));
        key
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
        if self.doc_len(doc_id) > 0 {
            self.remove_doc(doc_id);
        }
        scratch.tok.clear();
        scratch.tok.tokenize_field(title, true);
        scratch.tok.tokenize_field(body, false);

        let tok_buf = scratch.tok.tok_buf.as_str();
        scratch.tok.doc_tokens.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    tok_buf[a.1 as usize..a.2 as usize].cmp(&tok_buf[b.1 as usize..b.2 as usize])
                })
                .then_with(|| b.3.cmp(&a.3))
        });
        scratch.tok.doc_tokens.dedup_by(|a, b| {
            a.0 == b.0 && tok_buf[a.1 as usize..a.2 as usize] == tok_buf[b.1 as usize..b.2 as usize]
        });

        scratch.doc_terms.clear();
        scratch.doc_terms.reserve(scratch.tok.doc_tokens.len());

        for &(_, start, end, is_title) in &scratch.tok.doc_tokens {
            if !is_title {
                continue;
            }
            let tok = &scratch.tok.tok_buf[start as usize..end as usize];
            let key = self.insert_delta_posting(tok, doc_id);
            if let Some(ps) = self.title_postings.get_mut(tok) {
                ps.insert(doc_id);
            } else {
                self.title_postings
                    .insert(StdArc::clone(&key), PostingSet::One(doc_id));
            }
            scratch.doc_terms.push(key);
        }
        let title_count = u32::try_from(scratch.doc_terms.len()).unwrap_or(u32::MAX);

        for &(_, start, end, is_title) in &scratch.tok.doc_tokens {
            if is_title {
                continue;
            }
            let tok = &scratch.tok.tok_buf[start as usize..end as usize];
            let key = self.insert_delta_posting(tok, doc_id);
            scratch.doc_terms.push(key);
        }

        let unique_count = scratch.doc_terms.len();
        if !scratch.doc_terms.is_empty() {
            let boxed: Box<[TermKey]> = scratch.doc_terms.drain(..).collect();
            self.delta_docs.insert(doc_id, (boxed, title_count));
        }

        let dl = (unique_count.max(1)).min(u16::MAX as usize) as u16;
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
        let map_bytes = |m: &BTreeMap<TermKey, PostingSet>| -> usize {
            m.iter()
                .map(|(k, ps)| k.len() + 48 + ps.approx_bytes())
                .sum()
        };
        let forward_bytes: usize = self
            .delta_docs
            .values()
            .map(|(ts, _)| 32 + ts.len() * std::mem::size_of::<TermKey>())
            .sum();
        let base_bytes = self.base.as_ref().map_or(0, |s| s.memory_bytes());
        base_bytes
            + map_bytes(&self.postings)
            + map_bytes(&self.title_postings)
            + forward_bytes
            + self.tombstones.serialized_size()
            + self.doc_lengths.capacity() * std::mem::size_of::<u16>()
            + self.sparse_doc_lengths.capacity() * 16
            + self.block_min_dl.capacity() * std::mem::size_of::<u16>()
    }

    /// Streams this [`FtsIndex`] (merging any lazy disk base + live delta + tombstones in O(1)
    /// memory) and its `persisted_ts` into an append-only byte sink in format v4 (`RZFTS\0\0\x04`).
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
            write_v4_header_and_doc_lengths(&mut w, &self.doc_lengths, &self.sparse_doc_lengths)?;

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
                    let (term, ps) = delta_iter.next().expect("peeked");
                    if let Some(all_ref) = write_posting_set(&mut w, ps)? {
                        let title_ref = match self.title_postings.get(term.as_ref()) {
                            Some(tps) => write_posting_set(&mut w, tps)?,
                            None => None,
                        };
                        Some(DictEntry {
                            term: Box::from(term.as_ref()),
                            all: all_ref,
                            title: title_ref,
                        })
                    } else {
                        None
                    }
                }
                Pick::Base => {
                    let b = base_next.take().expect("base_next");
                    base_next = match base_cur.as_mut() {
                        Some(c) => c.next_entry()?,
                        None => None,
                    };
                    let seg = self.base.as_deref().expect("base seg");
                    let mut all_bm = seg.read_posting(b.all)?.as_ref().clone();
                    if !self.tombstones.is_empty() {
                        all_bm -= &self.tombstones;
                    }
                    if let Some(all_ref) = write_posting_bm(&mut w, &all_bm)? {
                        let title_ref = if let Some(tp) = b.title {
                            let mut t_bm = seg.read_posting(tp)?.as_ref().clone();
                            if !self.tombstones.is_empty() {
                                t_bm -= &self.tombstones;
                            }
                            write_posting_bm(&mut w, &t_bm)?
                        } else {
                            None
                        };
                        Some(DictEntry {
                            term: b.term,
                            all: all_ref,
                            title: title_ref,
                        })
                    } else {
                        None
                    }
                }
                Pick::Both => {
                    let b = base_next.take().expect("base_next");
                    base_next = match base_cur.as_mut() {
                        Some(c) => c.next_entry()?,
                        None => None,
                    };
                    let (term, ps) = delta_iter.next().expect("peeked");
                    let seg = self.base.as_deref().expect("base seg");
                    let mut all_bm = seg.read_posting(b.all)?.as_ref().clone();
                    if !self.tombstones.is_empty() {
                        all_bm -= &self.tombstones;
                    }
                    ps.union_into(&mut all_bm);
                    if let Some(all_ref) = write_posting_bm(&mut w, &all_bm)? {
                        let mut t_bm = if let Some(tp) = b.title {
                            let mut bm = seg.read_posting(tp)?.as_ref().clone();
                            if !self.tombstones.is_empty() {
                                bm -= &self.tombstones;
                            }
                            bm
                        } else {
                            RoaringBitmap::new()
                        };
                        if let Some(tps) = self.title_postings.get(term.as_ref()) {
                            tps.union_into(&mut t_bm);
                        }
                        let title_ref = write_posting_bm(&mut w, &t_bm)?;
                        Some(DictEntry {
                            term: Box::from(term.as_ref()),
                            all: all_ref,
                            title: title_ref,
                        })
                    } else {
                        None
                    }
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
        write_v4_sparse_and_footer(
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
    /// CRC32C-checked v4 (`RZFTS\0\0\x04`) binary buffer.
    pub fn encode_with_ts(&self, persisted_ts: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.memory_bytes().min(16 * 1024 * 1024));
        let _ = self.write_with_ts(persisted_ts, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        });
        out
    }

    /// Lazily opens a persisted v4 (`RZFTS\0\0\x04`) `.fts` file from a random-access
    /// [`VfsReadFile`]: reads only the 12-byte header, 76-byte footer, `doc_lengths`, and the
    /// tiny sparse block index (`O(vocab / 128)`), leaving dictionary blocks and posting bitmaps
    /// on disk until queried.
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

        // 1. Verify leading magic & format version.
        let hdr = reader.read_at(0, HEADER_LEN)?;
        if hdr.len() != HEADER_LEN || &hdr[0..8] != MAGIC_V4 {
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
        if &footer[56..64] != MAGIC_V4 {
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

        // 3b. Read & verify optional sparse doc_lengths section (when footer[68..72] > 0).
        let mut sparse_doc_lengths = HashMap::new();
        if sparse_dl_count > 0 {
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

        // Minimum sparse entry size is 2 (tlen) + 8 (off) + 4 (len) + BLOCK_BLOOM_BYTES.
        let min_sparse_entry = 2 + 12 + BLOCK_BLOOM_BYTES;
        if dict_block_count > idx_body / min_sparse_entry {
            return Err(corrupt(
                dict_index_offset,
                "dict_block_count exceeds dict_index bytes",
            ));
        }
        let mut blocks = Vec::with_capacity(dict_block_count);
        let mut pos = 0usize;
        for _ in 0..dict_block_count {
            let tlen_end = pos
                .checked_add(2)
                .filter(|&end| end <= idx_body)
                .ok_or_else(|| {
                    corrupt(dict_index_offset + pos as u64, "truncated sparse term len")
                })?;
            let tlen = u16::from_le_bytes(idx_raw[pos..tlen_end].try_into().expect("u16")) as usize;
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

    /// Decodes a CRC32C-checked v4 (`RZFTS\0\0\x04`) buffer written by [`FtsIndex::encode_with_ts`].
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
        delta_all: Option<&PostingSet>,
        delta_title: Option<&PostingSet>,
        need_title: bool,
    ) -> Result<Option<PostingPair>> {
        match (base_entry, delta_all) {
            (None, None) => Ok(None),
            (None, Some(ps)) => {
                let all = Arc::new(ps.to_bitmap());
                let title = if need_title {
                    delta_title.map(|tps| Arc::new(tps.to_bitmap()))
                } else {
                    None
                };
                Ok(Some((all, title)))
            }
            (Some(be), None) => {
                let Some(seg) = self.base.as_deref() else {
                    return Ok(None);
                };
                let all_arc = seg.read_posting(be.all)?;
                let all = if self.tombstones.is_empty() {
                    all_arc
                } else {
                    let mut bm = all_arc.as_ref().clone();
                    bm -= &self.tombstones;
                    if bm.is_empty() {
                        return Ok(None);
                    }
                    Arc::new(bm)
                };
                let title = if need_title {
                    match be.title {
                        Some(tp) => {
                            let t_arc = seg.read_posting(tp)?;
                            if self.tombstones.is_empty() {
                                Some(t_arc)
                            } else {
                                let mut bm = t_arc.as_ref().clone();
                                bm -= &self.tombstones;
                                (!bm.is_empty()).then(|| Arc::new(bm))
                            }
                        }
                        None => None,
                    }
                } else {
                    None
                };
                Ok(Some((all, title)))
            }
            (Some(be), Some(ps)) => {
                let Some(seg) = self.base.as_deref() else {
                    return Ok(None);
                };
                let mut bm = seg.read_posting(be.all)?.as_ref().clone();
                if !self.tombstones.is_empty() {
                    bm -= &self.tombstones;
                }
                ps.union_into(&mut bm);
                if bm.is_empty() {
                    return Ok(None);
                }
                let title = if need_title {
                    let mut t_bm = match be.title {
                        Some(tp) => {
                            let arc = seg.read_posting(tp)?;
                            let mut b = arc.as_ref().clone();
                            if !self.tombstones.is_empty() {
                                b -= &self.tombstones;
                            }
                            b
                        }
                        None => RoaringBitmap::new(),
                    };
                    if let Some(tps) = delta_title {
                        tps.union_into(&mut t_bm);
                    }
                    (!t_bm.is_empty()).then(|| Arc::new(t_bm))
                } else {
                    None
                };
                Ok(Some((Arc::new(bm), title)))
            }
        }
    }

    /// Resolves the live `(all_bitmap, optional_title_bitmap)` for one exact normalized `term`,
    /// merging the lazy disk segment (minus tombstones) with the in-memory delta.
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

    /// Resolves up to `max` prefix-matching `(term, all, title)` entries in a single sequential
    /// pass across the disk dictionary blocks and live delta, optionally excluding `exclude` docs.
    fn resolve_prefix_postings(
        &self,
        prefix: &str,
        max: usize,
        skip_exact: bool,
        need_title: bool,
        exclude: Option<&RoaringBitmap>,
    ) -> Result<Vec<(Box<str>, PostingPair)>> {
        let mut out: Vec<(Box<str>, PostingPair)> = Vec::new();
        let has_delta = !self.postings.is_empty();
        let mut seen_from_base: HashSet<Box<str>> = HashSet::new();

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
                                return Ok(out);
                            }
                        }
                    }
                }
                bi += 1;
            }
        }

        if has_delta {
            for (term, ps) in self.postings.range::<str, _>((
                std::ops::Bound::Included(prefix),
                std::ops::Bound::Unbounded,
            )) {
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
                if let Some(pair) = self.resolve_entry(None, Some(ps), delta_title, need_title)?
                    && let Some(filtered) = subtract_opt_docs(pair, exclude)
                {
                    out.push((Box::from(term.as_ref()), filtered));
                    if out.len() >= max {
                        break;
                    }
                }
            }
        }

        Ok(out)
    }

    /// Collects up to `max` distinct normalized terms starting with `prefix` (optionally skipping
    /// `prefix` itself) across both the lazy disk base and the live delta.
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

        for (term, ps) in self.postings.range::<str, _>((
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
                .and_modify(|df| *df += ps.len())
                .or_insert_with(|| ps.len());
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

    /// Finds up to [`MAX_TYPO_EXPANSIONS`] terms within Damerau-Levenshtein distance 1 of `tok`
    /// using per-block 1024-bit Bloom pruning + [`Lev1Automaton`] on disk segments (reading each
    /// surviving block at most once with zero candidate `String` allocations) and bounded lookups
    /// on the live in-memory delta.
    fn collect_typo_matches(
        &self,
        tok: &str,
        need_title: bool,
        exclude: Option<&RoaringBitmap>,
    ) -> Result<Vec<(Box<str>, PostingPair)>> {
        let mut matches: Vec<(Box<str>, PostingPair)> = Vec::new();
        let mut visited: HashSet<Box<str>> = HashSet::new();

        // 1. Disk segment: probe edit-distance-1 neighborhood against sparse blocks + Bloom
        //    filters using a stack buffer, then scan each surviving block at most once with the
        //    Damerau-Levenshtein-1 automaton.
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
                // Rare fallback for very long (>30 byte) tokens.
                for bi in 0..seg.blocks.len() {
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

        // 2. In-memory delta: bounded prefix / exact-probe lookup (never O(|V|) scan).
        let mut delta_err: Option<Error> = None;
        collect_btree_typo_terms(&self.postings, tok, |term| {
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
        });
        if let Some(e) = delta_err {
            return Err(e);
        }

        Ok(matches)
    }

    /// Resolves query tokens into sorted posting bitmaps (borrowing unexpanded exact bitmaps
    /// without cloning). Returns `Ok(None)` when any token has zero hits.
    fn resolve_query_tokens(
        &self,
        query: &str,
        need_title: bool,
    ) -> Result<Option<(Vec<ResolvedToken>, bool)>> {
        let tokens = tokenize_query(query);
        if tokens.is_empty() || self.doc_count == 0 {
            return Ok(None);
        }

        let mut resolved: Vec<ResolvedToken> = Vec::with_capacity(tokens.len());
        let mut used_typo_fallback = false;

        for (tok, explicit_prefix) in &tokens {
            let exact = self.resolve_exact_term(tok.as_str(), need_title)?;
            let mut expanded = Vec::new();

            // Exact match suffices unless the user explicitly requested a prefix (`tok*`) or no
            // exact term exists (so partial words like `"sam"` / `"wirel"` still auto-complete).
            let should_prefix = *explicit_prefix || exact.is_none();
            if should_prefix {
                let prefix_hits = self.resolve_prefix_postings(
                    tok.as_str(),
                    MAX_PREFIX_EXPANSIONS,
                    exact.is_some(),
                    need_title,
                    None,
                )?;
                for (_, (post, title_post)) in prefix_hits {
                    expanded.push((post, title_post, 0.75));
                }
            }

            // Typo fallback (Damerau-Levenshtein <= 1) if exact + prefix found nothing.
            if exact.is_none() && expanded.is_empty() && tok.len() >= 4 {
                let typos = self.collect_typo_matches(tok.as_str(), need_title, None)?;
                if !typos.is_empty() {
                    used_typo_fallback = true;
                    for (_, (post, title_post)) in typos {
                        expanded.push((post, title_post, 0.55));
                    }
                }
            }

            let Some(rt) = build_resolved_token(exact, expanded) else {
                return Ok(None);
            };
            resolved.push(rt);
        }

        // Sort smallest posting list first for fastest AND intersection.
        resolved.sort_by_key(ResolvedToken::bitmap_len);
        Ok(Some((resolved, used_typo_fallback)))
    }

    /// Resolves query tokens over the logical snapshot view `(self \ affected) ∪ overlay`.
    fn resolve_query_tokens_with_overlay(
        &self,
        query: &str,
        need_title: bool,
        affected: &RoaringBitmap,
        overlay: &FtsIndex,
        eff_doc_count: u64,
    ) -> Result<Option<(Vec<ResolvedToken>, bool)>> {
        let tokens = tokenize_query(query);
        if tokens.is_empty() || eff_doc_count == 0 {
            return Ok(None);
        }

        let mut resolved: Vec<ResolvedToken> = Vec::with_capacity(tokens.len());
        let mut used_typo_fallback = false;

        for (tok, explicit_prefix) in &tokens {
            let base_exact = self
                .resolve_exact_term(tok.as_str(), need_title)?
                .and_then(|p| subtract_opt_docs(p, Some(affected)));
            let ov_exact = overlay.resolve_exact_term(tok.as_str(), need_title)?;
            let exact = merge_posting_pairs(base_exact, ov_exact);

            let mut expanded = Vec::new();
            let should_prefix = *explicit_prefix || exact.is_none();
            if should_prefix {
                let base_pref = self.resolve_prefix_postings(
                    tok.as_str(),
                    MAX_PREFIX_EXPANSIONS,
                    exact.is_some(),
                    need_title,
                    Some(affected),
                )?;
                let ov_pref = overlay.resolve_prefix_postings(
                    tok.as_str(),
                    MAX_PREFIX_EXPANSIONS,
                    exact.is_some(),
                    need_title,
                    None,
                )?;
                for (post, title_post) in
                    merge_named_postings(base_pref, ov_pref, MAX_PREFIX_EXPANSIONS)
                {
                    expanded.push((post, title_post, 0.75));
                }
            }

            if exact.is_none() && expanded.is_empty() && tok.len() >= 4 {
                let base_typos =
                    self.collect_typo_matches(tok.as_str(), need_title, Some(affected))?;
                let ov_typos = overlay.collect_typo_matches(tok.as_str(), need_title, None)?;
                let merged_typos = merge_named_postings(base_typos, ov_typos, MAX_TYPO_EXPANSIONS);
                if !merged_typos.is_empty() {
                    used_typo_fallback = true;
                    for (post, title_post) in merged_typos {
                        expanded.push((post, title_post, 0.55));
                    }
                }
            }

            let Some(rt) = build_resolved_token(exact, expanded) else {
                return Ok(None);
            };
            resolved.push(rt);
        }

        resolved.sort_by_key(ResolvedToken::bitmap_len);
        Ok(Some((resolved, used_typo_fallback)))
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
    /// Block-Max WAND BM25-ranked document IDs.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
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
        let Some((mut resolved, used_typo_fallback)) =
            self.resolve_query_tokens(query, need_title)?
        else {
            return Ok(FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            });
        };

        let matched = if let Some(f) = filter {
            intersect_with_filter(&resolved, f)
        } else if resolved.len() == 1 {
            if limit == 0 {
                // Move the single token's owned bitmap directly without cloning.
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
            intersect_resolved(&resolved)
        };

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
            )
        } else {
            score_top_k_with_dl_fn(
                &matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                |d| self.doc_len(d),
                limit,
            )
        };

        Ok(FtsSearchResult {
            total_hits,
            matched,
            top_docs,
            used_typo_fallback,
        })
    }

    /// Searches the index for `query` and returns `(total_hits, top_docs, used_typo_fallback)`
    /// without cloning the full `matched` bitmap for single-token unfiltered queries.
    ///
    /// # Errors
    ///
    /// Propagates [`Error::StorageCorrupted`] or VFS I/O errors from lazy disk reads.
    pub fn search_top_k(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
    ) -> Result<FtsTopKResult> {
        if filter.is_some_and(RoaringBitmap::is_empty) {
            return Ok((0, Vec::new(), false));
        }
        let need_title = limit > 0;
        let Some((resolved, used_typo_fallback)) = self.resolve_query_tokens(query, need_title)?
        else {
            return Ok((0, Vec::new(), false));
        };

        let owned_matched;
        let matched: &RoaringBitmap = if let Some(f) = filter {
            owned_matched = intersect_with_filter(&resolved, f);
            &owned_matched
        } else if resolved.len() == 1 {
            // Borrow directly with zero roaring bitmap clone!
            resolved[0].bitmap.as_ref()
        } else {
            owned_matched = intersect_resolved(&resolved);
            &owned_matched
        };

        let total_hits = matched.len();
        if total_hits == 0 || limit == 0 {
            return Ok((total_hits, Vec::new(), used_typo_fallback));
        }

        let top_docs = if self.sparse_doc_lengths.is_empty() {
            score_top_k(
                matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                &self.doc_lengths,
                &self.block_min_dl,
                self.global_min_dl,
                limit,
            )
        } else {
            score_top_k_with_dl_fn(
                matched,
                &resolved,
                self.doc_count,
                self.total_doc_len,
                |d| self.doc_len(d),
                limit,
            )
        };

        Ok((total_hits, top_docs, used_typo_fallback))
    }

    /// Searches the exact MVCC snapshot view `(self \ affected) ∪ overlay`, adjusting membership,
    /// document frequencies, corpus statistics (`doc_count`, `total_doc_len`), and BM25 top-K
    /// ranking for rows mutated after the snapshot or in the transaction's own write set.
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
    ) -> Result<FtsSearchResult> {
        if affected.is_empty() && overlay.doc_count == 0 {
            return self.search(query, filter, limit);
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
        let Some((mut resolved, used_typo_fallback)) = self.resolve_query_tokens_with_overlay(
            query,
            need_title,
            affected,
            overlay,
            eff_doc_count,
        )?
        else {
            return Ok(FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            });
        };

        let matched = if let Some(f) = filter {
            intersect_with_filter(&resolved, f)
        } else if resolved.len() == 1 {
            if limit == 0 {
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
            intersect_resolved(&resolved)
        };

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
                if affected.contains(d) {
                    overlay.doc_len(d)
                } else {
                    self.doc_len(d)
                }
            },
            limit,
        );

        Ok(FtsSearchResult {
            total_hits,
            matched,
            top_docs,
            used_typo_fallback,
        })
    }

    /// Top-K variant of [`Self::search_with_overlay`] that avoids cloning the full match bitmap
    /// for single-token unfiltered queries.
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
    ) -> Result<FtsTopKResult> {
        if affected.is_empty() && overlay.doc_count == 0 {
            return self.search_top_k(query, filter, limit);
        }
        if filter.is_some_and(RoaringBitmap::is_empty) {
            return Ok((0, Vec::new(), false));
        }
        let (eff_doc_count, eff_total_doc_len) = self.overlay_corpus_stats(affected, overlay);
        let need_title = limit > 0;
        let Some((resolved, used_typo_fallback)) = self.resolve_query_tokens_with_overlay(
            query,
            need_title,
            affected,
            overlay,
            eff_doc_count,
        )?
        else {
            return Ok((0, Vec::new(), false));
        };

        let owned_matched;
        let matched: &RoaringBitmap = if let Some(f) = filter {
            owned_matched = intersect_with_filter(&resolved, f);
            &owned_matched
        } else if resolved.len() == 1 {
            resolved[0].bitmap.as_ref()
        } else {
            owned_matched = intersect_resolved(&resolved);
            &owned_matched
        };

        let total_hits = matched.len();
        if total_hits == 0 || limit == 0 {
            return Ok((total_hits, Vec::new(), used_typo_fallback));
        }

        let top_docs = score_top_k_with_dl_fn(
            matched,
            &resolved,
            eff_doc_count,
            eff_total_doc_len,
            |d| {
                if affected.contains(d) {
                    overlay.doc_len(d)
                } else {
                    self.doc_len(d)
                }
            },
            limit,
        );

        Ok((total_hits, top_docs, used_typo_fallback))
    }
}

type PostingPair = (Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>);

fn subtract_opt_docs(pair: PostingPair, exclude: Option<&RoaringBitmap>) -> Option<PostingPair> {
    let Some(ex) = exclude else {
        return Some(pair);
    };
    if ex.is_empty() {
        return Some(pair);
    }
    let (all_arc, title_opt) = pair;
    let mut all = all_arc.as_ref().clone();
    all -= ex;
    if all.is_empty() {
        return None;
    }
    let title = title_opt.and_then(|t_arc| {
        let mut t = t_arc.as_ref().clone();
        t -= ex;
        (!t.is_empty()).then(|| Arc::new(t))
    });
    Some((Arc::new(all), title))
}

fn merge_posting_pairs(a: Option<PostingPair>, b: Option<PostingPair>) -> Option<PostingPair> {
    match (a, b) {
        (None, None) => None,
        (Some(p), None) | (None, Some(p)) => Some(p),
        (Some((a_all, a_title)), Some((b_all, b_title))) => {
            let mut all = a_all.as_ref().clone();
            all |= b_all.as_ref();
            let title = match (a_title, b_title) {
                (None, None) => None,
                (Some(t), None) | (None, Some(t)) => Some(t),
                (Some(at), Some(bt)) => {
                    let mut t = at.as_ref().clone();
                    t |= bt.as_ref();
                    Some(Arc::new(t))
                }
            };
            Some((Arc::new(all), title))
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
    expanded: Vec<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>, f32)>,
) -> Option<ResolvedToken> {
    let bitmap = match (&exact, expanded.as_slice()) {
        (None, []) => return None,
        (Some((exact_bm, _)), []) => TokenBitmap::Shared(Arc::clone(exact_bm)),
        (None, [(only_bm, _, _)]) => TokenBitmap::Shared(Arc::clone(only_bm)),
        (Some((exact_bm, _)), _) => {
            let mut bm = exact_bm.as_ref().clone();
            for (post, _, _) in &expanded {
                bm |= post.as_ref();
            }
            TokenBitmap::Owned(bm)
        }
        (None, _) => {
            let mut bm = expanded[0].0.as_ref().clone();
            for (post, _, _) in &expanded[1..] {
                bm |= post.as_ref();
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

fn intersect_with_filter(resolved: &[ResolvedToken], filter: &RoaringBitmap) -> RoaringBitmap {
    let mut m = resolved[0].bitmap.as_ref() & filter;
    for rt in &resolved[1..] {
        if m.is_empty() {
            break;
        }
        m &= rt.bitmap.as_ref();
    }
    m
}

fn intersect_resolved(resolved: &[ResolvedToken]) -> RoaringBitmap {
    let mut m = resolved[0].bitmap.as_ref() & resolved[1].bitmap.as_ref();
    for rt in &resolved[2..] {
        if m.is_empty() {
            break;
        }
        m &= rt.bitmap.as_ref();
    }
    m
}

impl ResolvedToken {
    #[inline]
    fn bitmap_len(&self) -> u64 {
        self.bitmap.len()
    }
}

#[cfg(test)]
mod tests;
