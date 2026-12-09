//! Arena-based parallel bulk FTS builder (`FtsBulkBuilder` and `SortedFtsShard`).

use std::collections::{BTreeMap, HashMap};

use rizzdb_core::Result;
use roaring::RoaringBitmap;

use super::disk::{
    DiskPostingRef, SparseBlockRef, StreamWriter, flush_dict_block_entries, write_posting_set_buf,
    write_v4_header_and_doc_lengths, write_v4_sparse_and_footer,
};
use super::tokenize::TokenizeScratch;
use super::{DICT_BLOCK_TERMS, FtsIndex, MAX_DENSE_DOC_LENGTHS, PostingSet};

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

/// Compact 16-byte per-term posting staging inside [`FtsBulkBuilder`]: singleton terms (such as
/// unique SKUs) stay inline without allocating a `RoaringBitmap` or a second map entry.
enum BulkPostings {
    Empty,
    BothOne(u32),
    BodyOne(u32),
    General(Box<(PostingSet, Option<PostingSet>)>),
}

impl BulkPostings {
    #[inline]
    fn add(&mut self, doc_id: u32, is_title: bool) {
        match self {
            Self::Empty => {
                *self = if is_title {
                    Self::BothOne(doc_id)
                } else {
                    Self::BodyOne(doc_id)
                };
            }
            Self::BothOne(prev) => {
                if *prev != doc_id {
                    let mut all = PostingSet::One(*prev);
                    all.insert_sorted(doc_id);
                    let mut title = PostingSet::One(*prev);
                    if is_title {
                        title.insert_sorted(doc_id);
                    }
                    *self = Self::General(Box::new((all, Some(title))));
                }
            }
            Self::BodyOne(prev) => {
                if *prev == doc_id {
                    if is_title {
                        *self = Self::BothOne(doc_id);
                    }
                } else {
                    let mut all = PostingSet::One(*prev);
                    all.insert_sorted(doc_id);
                    let title = is_title.then_some(PostingSet::One(doc_id));
                    *self = Self::General(Box::new((all, title)));
                }
            }
            Self::General(pair) => {
                pair.0.insert_sorted(doc_id);
                if is_title {
                    match &mut pair.1 {
                        Some(tps) => tps.insert_sorted(doc_id),
                        None => pair.1 = Some(PostingSet::One(doc_id)),
                    }
                }
            }
        }
    }

    fn into_sets(self) -> Option<(PostingSet, Option<PostingSet>)> {
        match self {
            Self::Empty => None,
            Self::BothOne(d) => Some((PostingSet::One(d), Some(PostingSet::One(d)))),
            Self::BodyOne(d) => Some((PostingSet::One(d), None)),
            Self::General(pair) => Some(*pair),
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
        let Some((mut a_all, mut a_title)) = std::mem::replace(self, Self::Empty).into_sets()
        else {
            *self = other;
            return;
        };
        let Some((b_all, b_title)) = other.into_sets() else {
            *self = Self::General(Box::new((a_all, a_title)));
            return;
        };
        merge_posting_sets(&mut a_all, b_all);
        match (&mut a_title, b_title) {
            (Some(at), Some(bt)) => merge_posting_sets(at, bt),
            (None, Some(bt)) => a_title = Some(bt),
            (_, None) => {}
        }
        *self = Self::General(Box::new((a_all, a_title)));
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

    #[inline]
    fn add(&mut self, h: u32, tok: &str, doc_id: u32, is_title: bool) {
        let id = self.intern(h, tok);
        self.entries[id as usize].postings.add(doc_id, is_title);
    }
}

/// A finalized, lexicographically sorted FTS bulk shard produced by
/// [`FtsBulkBuilder::into_sorted_shard`] for parallel sharded builds and K-way v3 streaming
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

fn write_bulk_postings<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    postings: &BulkPostings,
    bm_buf: &mut Vec<u8>,
) -> Result<(Option<DiskPostingRef>, Option<DiskPostingRef>)> {
    match postings {
        BulkPostings::Empty => Ok((None, None)),
        BulkPostings::BothOne(doc) => Ok((
            Some(DiskPostingRef::Singleton(*doc)),
            Some(DiskPostingRef::Singleton(*doc)),
        )),
        BulkPostings::BodyOne(doc) => Ok((Some(DiskPostingRef::Singleton(*doc)), None)),
        BulkPostings::General(pair) => {
            let a = write_posting_set_buf(w, &pair.0, bm_buf)?;
            let t = match pair.1 {
                Some(ref tps) => write_posting_set_buf(w, tps, bm_buf)?,
                None => None,
            };
            Ok((a, t))
        }
    }
}

/// Fast single-pass bulk builder for [`FtsIndex`] over unique snapshot documents.
///
/// Stages postings in a single arena-backed hash table with reusable tokenization buffers (zero
/// per-document `HashSet` / `Vec<String>` and zero per-term `Box<str>` allocations) and streams
/// directly to format v4 (`RZFTS\0\0\x04`) via one prefix-keyed sort at finish without constructing
/// two giant `BTreeMap`s.
#[derive(Default)]
pub struct FtsBulkBuilder {
    terms: BulkTermTable,
    doc_lengths: Vec<u16>,
    sparse_doc_lengths: HashMap<u32, u16>,
    doc_count: u64,
    total_doc_len: u64,
    scratch: TokenizeScratch,
    /// `(term_id, is_title)` accumulator for the streaming `begin_doc`..`finish_doc` API.
    doc_term_ids: Vec<(u32, bool)>,
}

impl FtsBulkBuilder {
    /// Creates an empty bulk builder.
    pub fn new() -> Self {
        Self::default()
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
    }

    /// Tokenizes `text`, interns every token into this builder's vocabulary, and appends the
    /// resulting `term_id`s to `out` (for caching dictionary-encoded column entries once per
    /// distinct code instead of re-tokenizing per row).
    pub fn intern_text_into(&mut self, text: &str, out: &mut Vec<u32>) {
        if text.is_empty() {
            return;
        }
        self.scratch.clear();
        self.scratch.tokenize_field(text, false);
        let tok_buf = &self.scratch.tok_buf;
        for &(h, s, e, _) in &self.scratch.doc_tokens {
            let tok = &tok_buf[s as usize..e as usize];
            out.push(self.terms.intern(h, tok));
        }
    }

    /// Appends pre-interned `term_ids` (produced by [`Self::intern_text_into`]) to the current
    /// document started with [`Self::begin_doc`].
    #[inline]
    pub fn add_interned_terms(&mut self, term_ids: &[u32], is_title: bool) {
        self.doc_term_ids
            .extend(term_ids.iter().map(|&id| (id, is_title)));
    }

    /// Tokenizes `text` and appends its interned tokens to the current document started with
    /// [`Self::begin_doc`].
    pub fn add_text_field(&mut self, text: &str, is_title: bool) {
        if text.is_empty() {
            return;
        }
        self.scratch.clear();
        self.scratch.tokenize_field(text, is_title);
        let tok_buf = &self.scratch.tok_buf;
        for &(h, s, e, _) in &self.scratch.doc_tokens {
            let tok = &tok_buf[s as usize..e as usize];
            let id = self.terms.intern(h, tok);
            self.doc_term_ids.push((id, is_title));
        }
    }

    /// Deduplicates accumulated tokens for the current document (title boost wins on overlap),
    /// updates postings via O(1) `term_id` indexing, and records the document length for `doc_id`.
    pub fn finish_doc(&mut self, doc_id: u32) {
        self.doc_term_ids
            .sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        self.doc_term_ids
            .dedup_by(|later, earlier| later.0 == earlier.0);
        for &(id, is_title) in &self.doc_term_ids {
            self.terms.entries[id as usize]
                .postings
                .add(doc_id, is_title);
        }
        let dl = (self.doc_term_ids.len().max(1)).min(u16::MAX as usize) as u16;
        self.record_doc_len(doc_id, dl);
    }

    /// Indexes one unique snapshot document `doc_id` with `title` (2× BM25 boost) and `body`.
    pub fn add_doc(&mut self, doc_id: u32, title: &str, body: &str) {
        self.scratch.clear();
        self.scratch.tokenize_field(title, true);
        self.scratch.tokenize_field(body, false);

        // Sort tokens by `(hash32, slice, !is_title)` so hash compares resolve almost every
        // comparison without touching `tok_buf`, identical tokens become adjacent with
        // `is_title = true` first, and each unique token is probed once with its precomputed hash.
        let tok_buf = &self.scratch.tok_buf;
        self.scratch.doc_tokens.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    tok_buf[a.1 as usize..a.2 as usize].cmp(&tok_buf[b.1 as usize..b.2 as usize])
                })
                .then_with(|| b.3.cmp(&a.3))
        });
        self.scratch.doc_tokens.dedup_by(|later, earlier| {
            later.0 == earlier.0
                && tok_buf[later.1 as usize..later.2 as usize]
                    == tok_buf[earlier.1 as usize..earlier.2 as usize]
        });

        for &(h, s, e, is_title) in &self.scratch.doc_tokens {
            let tok = &tok_buf[s as usize..e as usize];
            self.terms.add(h, tok, doc_id, is_title);
        }

        let dl = (self.scratch.doc_tokens.len().max(1)).min(u16::MAX as usize) as u16;
        self.record_doc_len(doc_id, dl);
    }

    /// Finalizes this shard by dropping hash tables and sorting its term vocabulary
    /// lexicographically (prefix-keyed), ready for single- or multi-shard v3 streaming via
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
    /// format v4 (`RZFTS\0\0\x04`) byte sink via K-way merge, producing byte-for-byte identical output
    /// to building a single [`FtsBulkBuilder`].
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
            write_v4_header_and_doc_lengths(&mut w, &doc_lengths, &sparse_doc_lengths)?;
        let doc_lengths_len = doc_lengths.len() as u32;
        drop(doc_lengths);
        drop(sparse_doc_lengths);

        let mut vocab_size: u32 = 0;
        let mut sparse_index: Vec<SparseBlockRef> = Vec::new();
        let mut blk_buf: Vec<u8> = Vec::with_capacity(DICT_BLOCK_TERMS * 24 + 8);
        let mut bm_buf: Vec<u8> = Vec::new();

        if shards.len() == 1 {
            let shard = &shards[0];
            let mut pending: Vec<(&str, DiskPostingRef, Option<DiskPostingRef>)> =
                Vec::with_capacity(DICT_BLOCK_TERMS);
            for &(_, id) in &shard.order {
                let entry = &shard.entries[id as usize];
                let term =
                    &shard.arena[entry.off as usize..entry.off as usize + entry.len as usize];
                let (all_ref, title_ref) =
                    write_bulk_postings(&mut w, &entry.postings, &mut bm_buf)?;
                if let Some(all) = all_ref {
                    vocab_size += 1;
                    pending.push((term, all, title_ref));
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
            let mut pending: Vec<(usize, u32, DiskPostingRef, Option<DiskPostingRef>)> =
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
                let (all_ref, title_ref) = if matched.len() == 1 {
                    pos[best_shard] += 1;
                    write_bulk_postings(
                        &mut w,
                        &shards[best_shard].entries[best_id as usize].postings,
                        &mut bm_buf,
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
                    write_bulk_postings(&mut w, &merged, &mut bm_buf)?
                };
                if let Some(all) = all_ref {
                    vocab_size += 1;
                    pending.push((best_shard, best_id, all, title_ref));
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

        write_v4_sparse_and_footer(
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

    /// Streams this bulk-built index and its `persisted_ts` directly into a format v3
    /// (`RZFTS\0\0\x04`) byte sink, consuming the builder so staging memory is freed on return.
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

    /// Encodes this bulk-built index into a format v4 (`RZFTS\0\0\x04`) byte buffer.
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
        let mut postings = BTreeMap::new();
        let mut title_postings = BTreeMap::new();
        let mut doc_title: std::collections::HashMap<u32, Vec<super::TermKey>> =
            std::collections::HashMap::new();
        let mut doc_body: std::collections::HashMap<u32, Vec<super::TermKey>> =
            std::collections::HashMap::new();
        let arena = &self.terms.arena;
        for entry in self.terms.entries {
            let term: super::TermKey = std::sync::Arc::from(
                &arena[entry.off as usize..entry.off as usize + entry.len as usize],
            );
            match entry.postings {
                BulkPostings::Empty => {}
                BulkPostings::BothOne(id) => {
                    doc_title
                        .entry(id)
                        .or_default()
                        .push(std::sync::Arc::clone(&term));
                    title_postings.insert(std::sync::Arc::clone(&term), PostingSet::One(id));
                    postings.insert(term, PostingSet::One(id));
                }
                BulkPostings::BodyOne(id) => {
                    doc_body
                        .entry(id)
                        .or_default()
                        .push(std::sync::Arc::clone(&term));
                    postings.insert(term, PostingSet::One(id));
                }
                BulkPostings::General(pair) => {
                    let (all_ps, title_ps) = *pair;
                    if let Some(ref tps) = title_ps {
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
                    }
                    let is_in_title = |id: u32| -> bool {
                        match &title_ps {
                            None => false,
                            Some(PostingSet::One(tid)) => *tid == id,
                            Some(PostingSet::Many(tbm)) => tbm.contains(id),
                        }
                    };
                    match &all_ps {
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
                    if let Some(tps) = title_ps {
                        title_postings.insert(std::sync::Arc::clone(&term), tps);
                    }
                    postings.insert(term, all_ps);
                }
            }
        }
        let mut delta_docs =
            std::collections::HashMap::with_capacity(doc_title.len().max(doc_body.len()));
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
