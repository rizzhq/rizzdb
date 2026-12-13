//! Lazy disk-backed blocked FTS segment (`RZFTS\0\0\x05`, format v5) reader, bounded caches
//! (dictionary blocks, postings+TF, lazy positions), and streaming writer (`ADR-0046`).

use std::collections::{HashMap, VecDeque};

use rizzdb_base::sync::{Arc, Mutex, lock};
use rizzdb_core::{Error, Result};
use rizzdb_log::VfsReadFile;
use roaring::RoaringBitmap;

use super::automaton::{BLOCK_BLOOM_BYTES, BlockBloom};
use super::tokenize::MAX_TOKEN_BYTES;
use super::{DICT_BLOCK_TERMS, FOOTER_LEN, FORMAT_VERSION, MAGIC_V5};

/// Encodes a `u32` as unsigned LEB128 varint.
#[inline]
pub(super) fn encode_uvarint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Encodes a `u64` as unsigned LEB128 varint.
#[inline]
pub(super) fn encode_uvarint64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Decodes an unsigned LEB128 `u32` varint, returning `None` on truncation or overflow.
#[inline]
pub(super) fn decode_uvarint(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let mut val = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let &b = buf.get(*pos)?;
        *pos += 1;
        let low = u32::from(b & 0x7f);
        if shift == 28 && low > 0x0f {
            return None;
        }
        val |= low << shift;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Decodes an unsigned LEB128 `u64` varint, returning `None` on truncation or overflow.
#[inline]
pub(super) fn decode_uvarint64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let &b = buf.get(*pos)?;
        *pos += 1;
        let low = u64::from(b & 0x7f);
        if shift == 63 && low > 1 {
            return None;
        }
        val |= low << shift;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

/// Loaded posting list for one term: roaring document bitmap plus compact sparse term frequencies
/// strictly for documents with `tf >= 2` (`extra_tf` is empty whenever `max_tf <= 1`).
#[derive(Clone, Debug)]
pub(super) struct PostingList {
    pub(super) bm: Arc<RoaringBitmap>,
    /// Sorted by `doc_id`; contains only documents with `tf >= 2`.
    pub(super) extra_tf: Arc<Vec<(u32, u16)>>,
    pub(super) max_tf: u16,
}

impl PostingList {
    pub(super) fn singleton(doc_id: u32) -> Self {
        let mut bm = RoaringBitmap::new();
        bm.insert(doc_id);
        Self {
            bm: Arc::new(bm),
            extra_tf: Arc::new(Vec::new()),
            max_tf: 1,
        }
    }

    pub(super) fn from_parts(bm: RoaringBitmap, extra_tf: Vec<(u32, u16)>) -> Self {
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
    pub(super) fn tf_present(&self, doc_id: u32) -> u16 {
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
    pub(super) fn tf_of(&self, doc_id: u32) -> u16 {
        if !self.bm.contains(doc_id) {
            return 0;
        }
        self.tf_present(doc_id)
    }

    pub(super) fn subtract_docs(&self, exclude: &RoaringBitmap) -> Option<Self> {
        if exclude.is_empty() {
            return Some(self.clone());
        }
        let mut bm = self.bm.as_ref().clone();
        bm -= exclude;
        if bm.is_empty() {
            return None;
        }
        let extra: Vec<(u32, u16)> = if self.extra_tf.is_empty() {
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

    pub(super) fn merge_disjoint(&self, other: &Self) -> Self {
        let mut bm = self.bm.as_ref().clone();
        bm |= other.bm.as_ref();
        let extra = if self.extra_tf.is_empty() {
            other.extra_tf.as_ref().clone()
        } else {
            let filtered: Vec<(u32, u16)> = self
                .extra_tf
                .iter()
                .copied()
                .filter(|&(d, _)| !other.bm.contains(d))
                .collect();
            merge_sorted_extra_tf(&filtered, &other.extra_tf)
        };
        Self::from_parts(bm, extra)
    }
}

/// Merges two sorted `(doc_id, tf)` slices (on identical `doc_id`, keeps the right-hand entry).
pub(super) fn merge_sorted_extra_tf(a: &[(u32, u16)], b: &[(u32, u16)]) -> Vec<(u32, u16)> {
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
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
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

/// Compact CSR-encoded per-document sorted position lists for one term (loaded lazily only on
/// phrase queries).
#[derive(Clone, Debug, Default)]
pub(super) struct PositionList {
    pub(super) doc_ids: Vec<u32>,
    /// Length `doc_ids.len() + 1`; positions for `doc_ids[i]` are `positions[offsets[i]..offsets[i+1]]`.
    pub(super) offsets: Vec<u32>,
    pub(super) positions: Vec<u32>,
}

impl PositionList {
    pub(super) fn singleton(doc_id: u32, pos: u32) -> Self {
        Self {
            doc_ids: vec![doc_id],
            offsets: vec![0, 1],
            positions: vec![pos],
        }
    }

    #[inline]
    pub(super) fn positions_of(&self, doc_id: u32) -> &[u32] {
        match self.doc_ids.binary_search(&doc_id) {
            Ok(i) => {
                let s = self.offsets[i] as usize;
                let e = self.offsets[i + 1] as usize;
                &self.positions[s..e]
            }
            Err(_) => &[],
        }
    }

    pub(super) fn approx_bytes(&self) -> usize {
        (self.doc_ids.len() + self.offsets.len() + self.positions.len()) * 4 + 64
    }

    pub(super) fn filter_out(&self, exclude: &RoaringBitmap) -> Self {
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

    pub(super) fn merge_disjoint(a: &Self, b: &Self) -> Self {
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
                std::cmp::Ordering::Less => {
                    let s = a.offsets[i] as usize;
                    let e = a.offsets[i + 1] as usize;
                    doc_ids.push(a.doc_ids[i]);
                    positions.extend_from_slice(&a.positions[s..e]);
                    offsets.push(positions.len() as u32);
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    let s = b.offsets[j] as usize;
                    let e = b.offsets[j + 1] as usize;
                    doc_ids.push(b.doc_ids[j]);
                    positions.extend_from_slice(&b.positions[s..e]);
                    offsets.push(positions.len() as u32);
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    // Right-hand side wins on replacement.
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

/// Sparse index entry pointing to one 128-term front-coded dictionary block on disk, paired with
/// a 1024-bit Bloom filter (`BLOCK_BLOOM_BYTES` = 128 B) for O(1) negative lookups and typo
/// pruning without touching disk or `block_cache`.
#[derive(Clone, Debug)]
pub(super) struct SparseBlockRef {
    pub(super) first_term: Box<str>,
    pub(super) block_off: u64,
    pub(super) block_len: u32,
    pub(super) bloom: BlockBloom,
}

/// On-disk `all` posting pointer inside a decoded v5 dictionary entry.
#[derive(Clone, Copy, Debug)]
pub(super) enum DiskAllRef {
    /// Singleton (`df == 1, tf == 1`): doc_id and single token position stored inline.
    Singleton { doc_id: u32, pos: u32 },
    /// Multi-doc (or `tf >= 2`): separate posting+TF blob and lazy positions blob.
    Range {
        df: u32,
        max_tf: u16,
        offset: u64,
        len: u32,
        pos_offset: u64,
        pos_len: u32,
    },
}

impl DiskAllRef {
    pub(super) fn df(self) -> u64 {
        match self {
            Self::Singleton { .. } => 1,
            Self::Range { df, .. } => u64::from(df),
        }
    }
}

/// On-disk `title` posting pointer inside a decoded v5 dictionary entry.
#[derive(Clone, Copy, Debug)]
pub(super) enum DiskTitleRef {
    /// Identical bitmap and `extra_tf` as `all` (0 extra bytes written on disk).
    SameAsAll,
    /// Singleton (`df == 1, tf == 1`) stored inline.
    Singleton(u32),
    /// Multi-doc (or `tf >= 2`) title posting+TF blob.
    Range {
        df: u32,
        max_tf: u16,
        offset: u64,
        len: u32,
    },
}

/// One decoded term entry from a v5 dictionary block.
#[derive(Clone, Debug)]
pub(super) struct DictEntry {
    pub(super) term: Box<str>,
    pub(super) all: DiskAllRef,
    pub(super) title: Option<DiskTitleRef>,
}

/// Simple bounded FIFO cache (deterministic, zero extra dependencies, loom-safe under `Mutex`).
pub(super) struct BoundedCache<K: Eq + std::hash::Hash + Clone, V> {
    map: HashMap<K, (V, usize)>,
    order: VecDeque<K>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> BoundedCache<K, V> {
    pub(super) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            max_entries,
            max_bytes,
            total_bytes: 0,
        }
    }

    pub(super) fn get(&self, k: &K) -> Option<V> {
        self.map.get(k).map(|(v, _)| v.clone())
    }

    pub(super) fn insert(&mut self, k: K, v: V, bytes: usize) {
        if bytes > self.max_bytes || self.map.contains_key(&k) {
            return;
        }
        while !self.order.is_empty()
            && (self.map.len() >= self.max_entries
                || (self.total_bytes.saturating_add(bytes) > self.max_bytes
                    && !self.map.is_empty()))
        {
            if let Some(old_k) = self.order.pop_front()
                && let Some((_, old_b)) = self.map.remove(&old_k)
            {
                self.total_bytes = self.total_bytes.saturating_sub(old_b);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.order.push_back(k.clone());
        self.map.insert(k, (v, bytes));
    }

    pub(super) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Immutable lazy disk-backed FTS segment (`RZFTS\0\0\x05`, format v5).
pub(super) struct DiskFtsSegment {
    pub(super) file_name: String,
    pub(super) reader: Box<dyn VfsReadFile>,
    pub(super) file_len: u64,
    pub(super) vocab_size: usize,
    pub(super) blocks: Vec<SparseBlockRef>,
    pub(super) block_cache: Mutex<BoundedCache<usize, Arc<Vec<DictEntry>>>>,
    pub(super) posting_cache: Mutex<BoundedCache<(u64, u32, u32, u16), PostingList>>,
    pub(super) position_cache: Mutex<BoundedCache<(u64, u32, u32), Arc<PositionList>>>,
}

impl std::fmt::Debug for DiskFtsSegment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskFtsSegment")
            .field("file_name", &self.file_name)
            .field("file_len", &self.file_len)
            .field("vocab_size", &self.vocab_size)
            .field("blocks", &self.blocks.len())
            .finish()
    }
}

impl DiskFtsSegment {
    fn corrupt(&self, offset: u64, reason: &str) -> Error {
        Error::StorageCorrupted {
            file: self.file_name.clone(),
            offset,
            reason: reason.to_owned(),
        }
    }

    fn sparse_index_bytes(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| b.first_term.len() + std::mem::size_of::<SparseBlockRef>())
            .sum()
    }

    pub(super) fn memory_bytes(&self) -> usize {
        let bc = lock(&self.block_cache).total_bytes();
        let pc = lock(&self.posting_cache).total_bytes();
        let posc = lock(&self.position_cache).total_bytes();
        self.sparse_index_bytes() + bc + pc + posc
    }

    pub(super) fn block_for_term(&self, term: &str) -> Option<usize> {
        if self.blocks.is_empty() {
            return None;
        }
        match self
            .blocks
            .binary_search_by(|b| b.first_term.as_ref().cmp(term))
        {
            Ok(i) => Some(i),
            Err(0) => None,
            Err(i) => Some(i - 1),
        }
    }

    pub(super) fn first_block_for_prefix(&self, prefix: &str) -> usize {
        match self
            .blocks
            .binary_search_by(|b| b.first_term.as_ref().cmp(prefix))
        {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        }
    }

    pub(super) fn read_dict_block(&self, block_idx: usize) -> Result<Arc<Vec<DictEntry>>> {
        if let Some(hit) = lock(&self.block_cache).get(&block_idx) {
            return Ok(hit);
        }
        let b = &self.blocks[block_idx];
        let block_len = usize::try_from(b.block_len)
            .map_err(|_| self.corrupt(b.block_off, "fts dict block length overflow"))?;
        if block_len > super::MAX_DICT_BLOCK_LEN {
            return Err(self.corrupt(b.block_off, "fts dict block exceeds cap"));
        }
        if block_len < 6
            || b.block_off
                .checked_add(u64::from(b.block_len))
                .is_none_or(|end| end > self.file_len)
        {
            return Err(self.corrupt(b.block_off, "fts dict block out of bounds"));
        }
        let raw = self.reader.read_at(b.block_off, block_len)?;
        if raw.len() != block_len {
            return Err(self.corrupt(b.block_off, "truncated fts dict block"));
        }
        let body_len = raw.len() - 4;
        let expected_crc = u32::from_le_bytes(raw[body_len..].try_into().expect("4-byte crc"));
        if rizzdb_log::crc32c(&raw[..body_len]) != expected_crc {
            return Err(self.corrupt(b.block_off + body_len as u64, "fts dict block crc mismatch"));
        }

        let mut pos = 0usize;
        let read_u8 = |p: &mut usize| -> Result<u8> {
            let next = p
                .checked_add(1)
                .filter(|&end| end <= body_len)
                .ok_or_else(|| {
                    self.corrupt(b.block_off + *p as u64, "truncated u8 in dict block")
                })?;
            let v = raw[*p];
            *p = next;
            Ok(v)
        };
        let read_u16 = |p: &mut usize| -> Result<u16> {
            let next = p
                .checked_add(2)
                .filter(|&end| end <= body_len)
                .ok_or_else(|| {
                    self.corrupt(b.block_off + *p as u64, "truncated u16 in dict block")
                })?;
            let v = u16::from_le_bytes(raw[*p..next].try_into().expect("u16"));
            *p = next;
            Ok(v)
        };
        let read_u32 = |p: &mut usize| -> Result<u32> {
            let next = p
                .checked_add(4)
                .filter(|&end| end <= body_len)
                .ok_or_else(|| {
                    self.corrupt(b.block_off + *p as u64, "truncated u32 in dict block")
                })?;
            let v = u32::from_le_bytes(raw[*p..next].try_into().expect("u32"));
            *p = next;
            Ok(v)
        };
        let read_u64 = |p: &mut usize| -> Result<u64> {
            let next = p
                .checked_add(8)
                .filter(|&end| end <= body_len)
                .ok_or_else(|| {
                    self.corrupt(b.block_off + *p as u64, "truncated u64 in dict block")
                })?;
            let v = u64::from_le_bytes(raw[*p..next].try_into().expect("u64"));
            *p = next;
            Ok(v)
        };

        let entry_count = read_u16(&mut pos)? as usize;
        // Minimum v5 entry: 2 (shared) + 2 (suff_len) + 1 (flags) + 8 (Singleton doc_id + pos) = 13 B.
        let max_entries = ((body_len - pos) / 13).min(DICT_BLOCK_TERMS);
        if entry_count == 0 || entry_count > max_entries {
            return Err(self.corrupt(
                b.block_off + pos as u64,
                "fts dict block entry_count out of bounds",
            ));
        }
        let mut entries: Vec<DictEntry> = Vec::with_capacity(entry_count);
        let mut prev_bytes: Vec<u8> = Vec::new();
        let mut approx_bytes = entry_count.saturating_mul(std::mem::size_of::<DictEntry>());

        let check_blob_range = |offset: u64, len: u32, err_off: u64| -> Result<()> {
            let end = offset
                .checked_add(u64::from(len))
                .and_then(|e| e.checked_add(4));
            if end.is_none_or(|e| e > self.file_len) {
                return Err(self.corrupt(err_off, "fts blob range out of bounds"));
            }
            Ok(())
        };

        for idx in 0..entry_count {
            let shared = read_u16(&mut pos)? as usize;
            let suff_len = read_u16(&mut pos)? as usize;
            let suff_end = pos
                .checked_add(suff_len)
                .filter(|&end| end <= body_len)
                .ok_or_else(|| {
                    self.corrupt(
                        b.block_off + pos as u64,
                        "invalid prefix coding in dict block",
                    )
                })?;
            if shared > prev_bytes.len()
                || shared
                    .checked_add(suff_len)
                    .is_none_or(|n| n > MAX_TOKEN_BYTES)
            {
                return Err(self.corrupt(
                    b.block_off + pos as u64,
                    "invalid prefix coding in dict block",
                ));
            }
            let prev_len = prev_bytes.len();
            let suffix_slice = &raw[pos..suff_end];
            if idx > 0 {
                // Strictly increasing check without copying `prev_bytes`: compare suffix against
                // the replaced tail of `prev_bytes` (`prev_bytes[shared..prev_len]`).
                if suffix_slice <= &prev_bytes[shared..prev_len] {
                    return Err(self.corrupt(
                        b.block_off + pos as u64,
                        "non-increasing term order in dict block",
                    ));
                }
            }
            prev_bytes.truncate(shared);
            prev_bytes.extend_from_slice(suffix_slice);
            pos = suff_end;
            let term_str = std::str::from_utf8(&prev_bytes).map_err(|_| {
                self.corrupt(b.block_off + pos as u64, "invalid utf8 in dict block")
            })?;
            approx_bytes = approx_bytes.saturating_add(term_str.len());

            let flags = read_u8(&mut pos)?;
            if (flags & 0xF0) != 0
                || ((flags & 0x02) == 0 && (flags & 0x0C) != 0)
                || (flags & 0x0C) == 0x0C
            {
                return Err(self.corrupt(b.block_off + pos as u64, "invalid flags in dict block"));
            }
            let (all, all_df, all_max_tf) = if flags & 0x01 != 0 {
                let doc_id = read_u32(&mut pos)?;
                let tok_pos = read_u32(&mut pos)?;
                (
                    DiskAllRef::Singleton {
                        doc_id,
                        pos: tok_pos,
                    },
                    1u32,
                    1u16,
                )
            } else {
                let df = read_u32(&mut pos)?;
                let max_tf = read_u16(&mut pos)?;
                if df == 0 || max_tf == 0 {
                    return Err(
                        self.corrupt(b.block_off + pos as u64, "invalid df/max_tf in dict block")
                    );
                }
                let offset = read_u64(&mut pos)?;
                let len = read_u32(&mut pos)?;
                check_blob_range(offset, len, b.block_off + pos as u64)?;
                let pos_offset = read_u64(&mut pos)?;
                let pos_len = read_u32(&mut pos)?;
                check_blob_range(pos_offset, pos_len, b.block_off + pos as u64)?;
                (
                    DiskAllRef::Range {
                        df,
                        max_tf,
                        offset,
                        len,
                        pos_offset,
                        pos_len,
                    },
                    df,
                    max_tf,
                )
            };
            let title = if flags & 0x02 != 0 {
                if flags & 0x08 != 0 {
                    Some(DiskTitleRef::SameAsAll)
                } else if flags & 0x04 != 0 {
                    Some(DiskTitleRef::Singleton(read_u32(&mut pos)?))
                } else {
                    let df = read_u32(&mut pos)?;
                    let max_tf = read_u16(&mut pos)?;
                    if df == 0 || max_tf == 0 || df > all_df || max_tf > all_max_tf {
                        return Err(self.corrupt(
                            b.block_off + pos as u64,
                            "invalid title df/max_tf in dict block",
                        ));
                    }
                    let offset = read_u64(&mut pos)?;
                    let len = read_u32(&mut pos)?;
                    check_blob_range(offset, len, b.block_off + pos as u64)?;
                    Some(DiskTitleRef::Range {
                        df,
                        max_tf,
                        offset,
                        len,
                    })
                }
            } else {
                None
            };
            entries.push(DictEntry {
                term: term_str.into(),
                all,
                title,
            });
        }
        if pos != body_len {
            return Err(self.corrupt(b.block_off + pos as u64, "trailing bytes in dict block"));
        }

        let arc = Arc::new(entries);
        lock(&self.block_cache).insert(block_idx, Arc::clone(&arc), approx_bytes);
        Ok(arc)
    }

    pub(super) fn lookup_entry(&self, term: &str) -> Result<Option<DictEntry>> {
        let Some(bi) = self.block_for_term(term) else {
            return Ok(None);
        };
        if !self.blocks[bi].bloom.may_contain(term) {
            return Ok(None);
        }
        let block = self.read_dict_block(bi)?;
        match block.binary_search_by(|e| e.term.as_ref().cmp(term)) {
            Ok(i) => Ok(Some(block[i].clone())),
            Err(_) => Ok(None),
        }
    }

    fn read_posting_blob(
        &self,
        df: u32,
        max_tf: u16,
        offset: u64,
        len: u32,
    ) -> Result<PostingList> {
        let key = (offset, len, df, max_tf);
        if let Some(hit) = lock(&self.posting_cache).get(&key) {
            return Ok(hit);
        }
        let payload_len = usize::try_from(len)
            .map_err(|_| self.corrupt(offset, "fts posting length overflow"))?;
        if payload_len > super::MAX_POSTING_BLOB_LEN {
            return Err(self.corrupt(offset, "fts posting blob exceeds cap"));
        }
        let raw_len = payload_len
            .checked_add(4)
            .ok_or_else(|| self.corrupt(offset, "fts posting length overflow"))?;
        if offset
            .checked_add(raw_len as u64)
            .is_none_or(|end| end > self.file_len)
        {
            return Err(self.corrupt(offset, "fts posting range out of bounds"));
        }
        let raw = self.reader.read_at(offset, raw_len)?;
        if raw.len() != raw_len {
            return Err(self.corrupt(offset, "truncated fts posting blob"));
        }
        let expected_crc = u32::from_le_bytes(raw[payload_len..].try_into().expect("4-byte crc"));
        if rizzdb_log::crc32c(&raw[..payload_len]) != expected_crc {
            return Err(self.corrupt(offset + u64::from(len), "fts posting crc mismatch"));
        }
        let body = &raw[..payload_len];

        let (bm, extra_tf) = if max_tf <= 1 {
            let bm = crate::validate_and_deserialize_roaring(body)
                .map_err(|reason| self.corrupt(offset, reason))?;
            if bm.len() != u64::from(df) || bm.serialized_size() != body.len() {
                return Err(self.corrupt(offset, "fts posting df or size mismatch"));
            }
            (bm, Vec::new())
        } else {
            if body.len() < 8 {
                return Err(self.corrupt(offset, "truncated fts posting+tf header"));
            }
            let bm_len = u32::from_le_bytes(body[0..4].try_into().expect("u32")) as usize;
            let tf_hdr = 4usize
                .checked_add(bm_len)
                .filter(|&e| e.checked_add(4).is_some_and(|end| end <= body.len()))
                .ok_or_else(|| self.corrupt(offset, "fts posting bm_len out of bounds"))?;
            let bm = crate::validate_and_deserialize_roaring(&body[4..tf_hdr])
                .map_err(|reason| self.corrupt(offset, reason))?;
            if bm.len() != u64::from(df) || bm.serialized_size() != bm_len {
                return Err(self.corrupt(offset, "fts posting df or size mismatch"));
            }
            let extra_count =
                u32::from_le_bytes(body[tf_hdr..tf_hdr + 4].try_into().expect("u32")) as usize;
            let mut pos = tf_hdr + 4;
            let rem = body.len() - pos;
            // Each `(delta_doc_id, tf_minus_2)` entry uses at least 2 bytes.
            if extra_count > df as usize || extra_count > rem / 2 {
                return Err(self.corrupt(offset + pos as u64, "fts extra_tf count out of bounds"));
            }
            let mut extra = Vec::with_capacity(extra_count);
            let mut prev_doc = 0u32;
            for i in 0..extra_count {
                let delta = decode_uvarint(body, &mut pos).ok_or_else(|| {
                    self.corrupt(offset + pos as u64, "truncated extra_tf doc_id")
                })?;
                let tf_m2 = decode_uvarint(body, &mut pos)
                    .ok_or_else(|| self.corrupt(offset + pos as u64, "truncated extra_tf value"))?;
                let doc_id = if i == 0 {
                    delta
                } else {
                    if delta == 0 {
                        return Err(
                            self.corrupt(offset + pos as u64, "non-increasing extra_tf doc_id")
                        );
                    }
                    prev_doc.checked_add(delta).ok_or_else(|| {
                        self.corrupt(offset + pos as u64, "extra_tf doc_id overflow")
                    })?
                };
                prev_doc = doc_id;
                let tf = tf_m2
                    .checked_add(2)
                    .and_then(|v| u16::try_from(v).ok())
                    .filter(|&v| v <= max_tf)
                    .ok_or_else(|| {
                        self.corrupt(offset + pos as u64, "extra_tf value out of range")
                    })?;
                if !bm.contains(doc_id) {
                    return Err(self.corrupt(offset + pos as u64, "extra_tf doc not in bitmap"));
                }
                extra.push((doc_id, tf));
            }
            if pos != body.len() {
                return Err(self.corrupt(offset + pos as u64, "trailing bytes in fts extra_tf"));
            }
            (bm, extra)
        };

        let plist = PostingList::from_parts(bm, extra_tf);
        let approx_bytes = payload_len
            .saturating_add(plist.extra_tf.len().saturating_mul(6))
            .saturating_add(64);
        lock(&self.posting_cache).insert(key, plist.clone(), approx_bytes);
        Ok(plist)
    }

    pub(super) fn read_all_posting(&self, all_ref: DiskAllRef) -> Result<PostingList> {
        match all_ref {
            DiskAllRef::Singleton { doc_id, .. } => Ok(PostingList::singleton(doc_id)),
            DiskAllRef::Range {
                df,
                max_tf,
                offset,
                len,
                ..
            } => self.read_posting_blob(df, max_tf, offset, len),
        }
    }

    pub(super) fn read_title_posting(
        &self,
        title_ref: DiskTitleRef,
        all_posting: &PostingList,
    ) -> Result<PostingList> {
        match title_ref {
            DiskTitleRef::SameAsAll => Ok(all_posting.clone()),
            DiskTitleRef::Singleton(doc_id) => Ok(PostingList::singleton(doc_id)),
            DiskTitleRef::Range {
                df,
                max_tf,
                offset,
                len,
            } => self.read_posting_blob(df, max_tf, offset, len),
        }
    }

    pub(super) fn read_positions(
        &self,
        all_ref: DiskAllRef,
        bm: &RoaringBitmap,
    ) -> Result<Arc<PositionList>> {
        match all_ref {
            DiskAllRef::Singleton { doc_id, pos } => {
                Ok(Arc::new(PositionList::singleton(doc_id, pos)))
            }
            DiskAllRef::Range {
                df,
                pos_offset,
                pos_len,
                ..
            } => {
                if bm.len() != u64::from(df) {
                    return Err(self.corrupt(pos_offset, "fts positions df mismatch"));
                }
                let key = (pos_offset, pos_len, df);
                if let Some(hit) = lock(&self.position_cache).get(&key)
                    && hit.doc_ids.len() == df as usize
                    && hit.doc_ids.first().copied() == bm.min()
                    && hit.doc_ids.last().copied() == bm.max()
                {
                    return Ok(hit);
                }
                let payload_len = usize::try_from(pos_len)
                    .map_err(|_| self.corrupt(pos_offset, "fts positions length overflow"))?;
                if payload_len > super::MAX_POSITIONS_BLOB_LEN {
                    return Err(self.corrupt(pos_offset, "fts positions blob exceeds cap"));
                }
                let raw_len = payload_len
                    .checked_add(4)
                    .ok_or_else(|| self.corrupt(pos_offset, "fts positions length overflow"))?;
                if pos_offset
                    .checked_add(raw_len as u64)
                    .is_none_or(|end| end > self.file_len)
                {
                    return Err(self.corrupt(pos_offset, "fts positions range out of bounds"));
                }
                let raw = self.reader.read_at(pos_offset, raw_len)?;
                if raw.len() != raw_len {
                    return Err(self.corrupt(pos_offset, "truncated fts positions blob"));
                }
                let expected_crc =
                    u32::from_le_bytes(raw[payload_len..].try_into().expect("4-byte crc"));
                if rizzdb_log::crc32c(&raw[..payload_len]) != expected_crc {
                    return Err(self.corrupt(
                        pos_offset + u64::from(pos_len),
                        "fts positions crc mismatch",
                    ));
                }
                let body = &raw[..payload_len];
                let df_usize = df as usize;
                // Each document needs at least 1 byte for its first position varint.
                if df_usize > body.len() {
                    return Err(self.corrupt(pos_offset, "fts positions df exceeds payload bytes"));
                }
                let offsets_cap = df_usize
                    .checked_add(1)
                    .ok_or_else(|| self.corrupt(pos_offset, "fts positions df overflow"))?;
                let mut doc_ids = Vec::with_capacity(df_usize);
                let mut offsets = Vec::with_capacity(offsets_cap);
                let mut positions = Vec::with_capacity(df_usize);
                offsets.push(0);

                let mut cursor = 0usize;
                for doc_id in bm.iter() {
                    let tag = decode_uvarint64(body, &mut cursor).ok_or_else(|| {
                        self.corrupt(pos_offset + cursor as u64, "truncated fts position tag")
                    })?;
                    let p0 = u32::try_from(tag >> 1).map_err(|_| {
                        self.corrupt(pos_offset + cursor as u64, "fts position overflow")
                    })?;
                    let has_more = (tag & 1) != 0;
                    doc_ids.push(doc_id);
                    positions.push(p0);
                    if has_more {
                        let extra_m2 = decode_uvarint(body, &mut cursor).ok_or_else(|| {
                            self.corrupt(pos_offset + cursor as u64, "truncated fts pos count")
                        })? as usize;
                        let more = extra_m2.checked_add(1).ok_or_else(|| {
                            self.corrupt(pos_offset + cursor as u64, "fts pos count overflow")
                        })?;
                        if more > body.len().saturating_sub(cursor) {
                            return Err(self.corrupt(
                                pos_offset + cursor as u64,
                                "fts pos count exceeds remaining bytes",
                            ));
                        }
                        let mut cur_p = p0;
                        for _ in 0..more {
                            let d = decode_uvarint(body, &mut cursor).ok_or_else(|| {
                                self.corrupt(
                                    pos_offset + cursor as u64,
                                    "truncated fts position delta",
                                )
                            })?;
                            cur_p = cur_p.checked_add(d).ok_or_else(|| {
                                self.corrupt(
                                    pos_offset + cursor as u64,
                                    "fts position delta overflow",
                                )
                            })?;
                            positions.push(cur_p);
                        }
                    }
                    let off_u32 = u32::try_from(positions.len()).map_err(|_| {
                        self.corrupt(pos_offset + cursor as u64, "fts positions list too large")
                    })?;
                    offsets.push(off_u32);
                }
                if cursor != body.len() {
                    return Err(self.corrupt(
                        pos_offset + cursor as u64,
                        "trailing bytes in fts positions blob",
                    ));
                }

                let arc = Arc::new(PositionList {
                    doc_ids,
                    offsets,
                    positions,
                });
                let approx = arc.approx_bytes();
                lock(&self.position_cache).insert(key, Arc::clone(&arc), approx);
                Ok(arc)
            }
        }
    }
}

/// In-memory `VfsReadFile` adapter so [`FtsIndex::decode_with_ts`] works over `&[u8]`.
pub(super) struct SliceReadFile(pub(super) Box<[u8]>);

impl VfsReadFile for SliceReadFile {
    fn len(&self) -> Result<u64> {
        Ok(self.0.len() as u64)
    }

    fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let start = usize::try_from(offset)
            .unwrap_or(self.0.len())
            .min(self.0.len());
        let end = start.saturating_add(len).min(self.0.len());
        Ok(self.0[start..end].to_vec())
    }
}

/// Buffered sequential writer used to stream v5 `.fts` files with O(1) memory.
pub(super) struct StreamWriter<'a, F: FnMut(&[u8]) -> Result<()>> {
    sink: &'a mut F,
    buf: Vec<u8>,
    written: u64,
}

impl<'a, F: FnMut(&[u8]) -> Result<()>> StreamWriter<'a, F> {
    pub(super) fn new(sink: &'a mut F) -> Self {
        Self {
            sink,
            buf: Vec::with_capacity(64 * 1024),
            written: 0,
        }
    }

    pub(super) fn offset(&self) -> u64 {
        self.written + self.buf.len() as u64
    }

    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        if self.buf.len() + data.len() > 64 * 1024 {
            self.flush()?;
        }
        if data.len() > 64 * 1024 {
            (self.sink)(data)?;
            self.written += data.len() as u64;
        } else {
            self.buf.extend_from_slice(data);
        }
        Ok(())
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            (self.sink)(&self.buf)?;
            self.written += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }
}

/// Streaming cursor over all sorted entries of an optional [`DiskFtsSegment`] (reads one
/// 128-term block at a time during checkpoint merge).
pub(super) struct BaseTermCursor<'a> {
    seg: &'a DiskFtsSegment,
    block_idx: usize,
    entry_idx: usize,
    cur_block: Option<Arc<Vec<DictEntry>>>,
}

impl<'a> BaseTermCursor<'a> {
    pub(super) fn new(seg: &'a DiskFtsSegment) -> Self {
        Self {
            seg,
            block_idx: 0,
            entry_idx: 0,
            cur_block: None,
        }
    }

    pub(super) fn next_entry(&mut self) -> Result<Option<DictEntry>> {
        loop {
            if let Some(ref blk) = self.cur_block {
                if self.entry_idx < blk.len() {
                    let e = blk[self.entry_idx].clone();
                    self.entry_idx += 1;
                    return Ok(Some(e));
                }
                self.cur_block = None;
                self.block_idx += 1;
                self.entry_idx = 0;
            }
            if self.block_idx >= self.seg.blocks.len() {
                return Ok(None);
            }
            self.cur_block = Some(self.seg.read_dict_block(self.block_idx)?);
        }
    }
}

pub(super) fn write_v5_header_and_doc_lengths<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    doc_lengths: &[u16],
    sparse_doc_lengths: &HashMap<u32, u16>,
) -> Result<(u64, u32)> {
    w.write_all(MAGIC_V5)?;
    w.write_all(&FORMAT_VERSION.to_le_bytes())?;

    let doc_lengths_offset = w.offset();
    let mut dl_crc = 0u32;
    for &dl in doc_lengths {
        let b = dl.to_le_bytes();
        dl_crc = rizzdb_log::crc32c_append(dl_crc, &b);
        w.write_all(&b)?;
    }
    w.write_all(&dl_crc.to_le_bytes())?;

    let sparse_count =
        u32::try_from(sparse_doc_lengths.len()).map_err(|_| Error::InvalidQuery {
            message: "sparse FTS doc_lengths count exceeds u32::MAX".to_owned(),
        })?;
    if sparse_count > 0 {
        let mut pairs: Vec<(u32, u16)> = sparse_doc_lengths
            .iter()
            .map(|(&doc_id, &dl)| (doc_id, dl))
            .collect();
        pairs.sort_unstable_by_key(|&(doc_id, _)| doc_id);
        let mut sp_crc = 0u32;
        for (doc_id, dl) in pairs {
            let mut entry = [0u8; 6];
            entry[0..4].copy_from_slice(&doc_id.to_le_bytes());
            entry[4..6].copy_from_slice(&dl.to_le_bytes());
            sp_crc = rizzdb_log::crc32c_append(sp_crc, &entry);
            w.write_all(&entry)?;
        }
        w.write_all(&sp_crc.to_le_bytes())?;
    }
    Ok((doc_lengths_offset, sparse_count))
}

pub(super) fn flush_dict_block_entries<'a, F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    entries: impl ExactSizeIterator<Item = (&'a str, DiskAllRef, Option<DiskTitleRef>)>,
    blk: &mut Vec<u8>,
    sparse: &mut Vec<SparseBlockRef>,
) -> Result<()> {
    let count = entries.len();
    if count == 0 {
        return Ok(());
    }
    let count_u16 = u16::try_from(count).map_err(|_| Error::InvalidQuery {
        message: "FTS dictionary block entry count exceeds u16::MAX".to_owned(),
    })?;
    let block_off = w.offset();
    blk.clear();
    blk.extend_from_slice(&count_u16.to_le_bytes());
    let mut first_term: Option<Box<str>> = None;
    let mut bloom = BlockBloom::default();
    let mut prev: &[u8] = &[];
    for (term, all, title) in entries {
        if first_term.is_none() {
            first_term = Some(Box::from(term));
        }
        bloom.insert(term);
        let tb = term.as_bytes();
        let shared = prev
            .iter()
            .zip(tb.iter())
            .take_while(|(a, b)| a == b)
            .count()
            .min(u16::MAX as usize);
        let suffix = &tb[shared..];
        let shared_u16 = u16::try_from(shared).map_err(|_| Error::InvalidQuery {
            message: "FTS dictionary prefix length exceeds u16::MAX".to_owned(),
        })?;
        let suffix_u16 = u16::try_from(suffix.len()).map_err(|_| Error::InvalidQuery {
            message: "FTS dictionary term suffix exceeds u16::MAX bytes".to_owned(),
        })?;
        blk.extend_from_slice(&shared_u16.to_le_bytes());
        blk.extend_from_slice(&suffix_u16.to_le_bytes());
        blk.extend_from_slice(suffix);

        let mut flags = 0u8;
        if matches!(all, DiskAllRef::Singleton { .. }) {
            flags |= 0x01;
        }
        if let Some(t) = title {
            flags |= 0x02;
            match t {
                DiskTitleRef::SameAsAll => flags |= 0x08,
                DiskTitleRef::Singleton(_) => flags |= 0x04,
                DiskTitleRef::Range { .. } => {}
            }
        }
        blk.push(flags);
        match all {
            DiskAllRef::Singleton { doc_id, pos } => {
                blk.extend_from_slice(&doc_id.to_le_bytes());
                blk.extend_from_slice(&pos.to_le_bytes());
            }
            DiskAllRef::Range {
                df,
                max_tf,
                offset,
                len,
                pos_offset,
                pos_len,
            } => {
                blk.extend_from_slice(&df.to_le_bytes());
                blk.extend_from_slice(&max_tf.to_le_bytes());
                blk.extend_from_slice(&offset.to_le_bytes());
                blk.extend_from_slice(&len.to_le_bytes());
                blk.extend_from_slice(&pos_offset.to_le_bytes());
                blk.extend_from_slice(&pos_len.to_le_bytes());
            }
        }
        if let Some(t) = title {
            match t {
                DiskTitleRef::SameAsAll => {}
                DiskTitleRef::Singleton(id) => blk.extend_from_slice(&id.to_le_bytes()),
                DiskTitleRef::Range {
                    df,
                    max_tf,
                    offset,
                    len,
                } => {
                    blk.extend_from_slice(&df.to_le_bytes());
                    blk.extend_from_slice(&max_tf.to_le_bytes());
                    blk.extend_from_slice(&offset.to_le_bytes());
                    blk.extend_from_slice(&len.to_le_bytes());
                }
            }
        }
        prev = tb;
    }
    let crc = rizzdb_log::crc32c(blk);
    blk.extend_from_slice(&crc.to_le_bytes());
    let block_len = u32::try_from(blk.len()).map_err(|_| Error::InvalidQuery {
        message: "FTS dictionary block size exceeds u32::MAX".to_owned(),
    })?;
    w.write_all(blk)?;
    sparse.push(SparseBlockRef {
        first_term: first_term.expect("count > 0"),
        block_off,
        block_len,
        bloom,
    });
    Ok(())
}

pub(super) fn flush_dict_block<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    pending: &mut Vec<DictEntry>,
    sparse: &mut Vec<SparseBlockRef>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut blk = Vec::with_capacity(pending.len() * 32 + 8);
    flush_dict_block_entries(
        w,
        pending.iter().map(|e| (&*e.term, e.all, e.title)),
        &mut blk,
        sparse,
    )?;
    pending.clear();
    Ok(())
}

/// Writes a CRC32C-checked posting+TF blob, returning `(offset, len)`.
pub(super) fn write_posting_blob_buf<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    bm: &RoaringBitmap,
    extra_tf: &[(u32, u16)],
    tmp: &mut Vec<u8>,
) -> Result<(u64, u32)> {
    tmp.clear();
    if extra_tf.is_empty() {
        let _ = bm.serialize_into(&mut *tmp);
    } else {
        let bm_size = bm.serialized_size();
        let bm_len = u32::try_from(bm_size).map_err(|_| Error::InvalidQuery {
            message: "FTS posting bitmap exceeds u32::MAX bytes".to_owned(),
        })?;
        tmp.extend_from_slice(&bm_len.to_le_bytes());
        let _ = bm.serialize_into(&mut *tmp);
        let extra_len = u32::try_from(extra_tf.len()).map_err(|_| Error::InvalidQuery {
            message: "FTS extra_tf exceeds u32::MAX".to_owned(),
        })?;
        tmp.extend_from_slice(&extra_len.to_le_bytes());
        let mut prev_doc = 0u32;
        for (i, &(doc_id, tf)) in extra_tf.iter().enumerate() {
            debug_assert!(tf >= 2);
            let delta = if i == 0 { doc_id } else { doc_id - prev_doc };
            prev_doc = doc_id;
            encode_uvarint(delta, tmp);
            encode_uvarint(u32::from(tf.saturating_sub(2)), tmp);
        }
    }
    let offset = w.offset();
    let len = u32::try_from(tmp.len()).map_err(|_| Error::InvalidQuery {
        message: "FTS posting blob exceeds u32::MAX bytes".to_owned(),
    })?;
    let crc = rizzdb_log::crc32c(tmp);
    w.write_all(tmp)?;
    w.write_all(&crc.to_le_bytes())?;
    Ok((offset, len))
}

/// Writes a CRC32C-checked delta-varint positions blob for one term, returning `(pos_offset, pos_len)`.
pub(super) fn write_positions_blob_buf<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    pos_list: &PositionList,
    tmp: &mut Vec<u8>,
) -> Result<(u64, u32)> {
    tmp.clear();
    for i in 0..pos_list.doc_ids.len() {
        let s = pos_list.offsets[i] as usize;
        let e = pos_list.offsets[i + 1] as usize;
        let ps = &pos_list.positions[s..e];
        debug_assert!(!ps.is_empty());
        let p0 = ps[0];
        if ps.len() == 1 {
            encode_uvarint64(u64::from(p0) << 1, tmp);
        } else {
            encode_uvarint64((u64::from(p0) << 1) | 1, tmp);
            let extra_m2 = u32::try_from(ps.len() - 2).map_err(|_| Error::InvalidQuery {
                message: "FTS document position count exceeds u32::MAX".to_owned(),
            })?;
            encode_uvarint(extra_m2, tmp);
            let mut prev = p0;
            for &p in &ps[1..] {
                encode_uvarint(p.saturating_sub(prev), tmp);
                prev = p;
            }
        }
    }
    let offset = w.offset();
    let len = u32::try_from(tmp.len()).map_err(|_| Error::InvalidQuery {
        message: "FTS positions blob exceeds u32::MAX bytes".to_owned(),
    })?;
    let crc = rizzdb_log::crc32c(tmp);
    w.write_all(tmp)?;
    w.write_all(&crc.to_le_bytes())?;
    Ok((offset, len))
}

/// Writes `all` postings + positions and optional `title` postings (deduplicating when `title == all`).
pub(super) fn write_term_blobs_buf<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    all: &PostingList,
    positions: &PositionList,
    title: Option<&PostingList>,
    tmp: &mut Vec<u8>,
) -> Result<Option<(DiskAllRef, Option<DiskTitleRef>)>> {
    let n = all.bm.len();
    if n == 0 {
        return Ok(None);
    }
    let title_same_as_all = title.is_some_and(|t| {
        t.max_tf == all.max_tf
            && t.bm.len() == n
            && t.extra_tf.as_ref() == all.extra_tf.as_ref()
            && t.bm.as_ref() == all.bm.as_ref()
    });

    let all_ref = if n == 1
        && all.max_tf == 1
        && positions.doc_ids.len() == 1
        && positions.positions.len() == 1
    {
        DiskAllRef::Singleton {
            doc_id: positions.doc_ids[0],
            pos: positions.positions[0],
        }
    } else {
        let (offset, len) = write_posting_blob_buf(w, &all.bm, &all.extra_tf, tmp)?;
        let (pos_offset, pos_len) = write_positions_blob_buf(w, positions, tmp)?;
        DiskAllRef::Range {
            df: n.min(u64::from(u32::MAX)) as u32,
            max_tf: all.max_tf.max(1),
            offset,
            len,
            pos_offset,
            pos_len,
        }
    };

    let title_ref = if title_same_as_all {
        Some(DiskTitleRef::SameAsAll)
    } else if let Some(t) = title {
        let tn = t.bm.len();
        if tn == 0 {
            None
        } else if tn == 1 && t.max_tf == 1 {
            t.bm.iter().next().map(DiskTitleRef::Singleton)
        } else {
            let (offset, len) = write_posting_blob_buf(w, &t.bm, &t.extra_tf, tmp)?;
            Some(DiskTitleRef::Range {
                df: tn.min(u64::from(u32::MAX)) as u32,
                max_tf: t.max_tf.max(1),
                offset,
                len,
            })
        }
    } else {
        None
    };

    Ok(Some((all_ref, title_ref)))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_v5_sparse_and_footer<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    persisted_ts: u64,
    doc_count: u64,
    total_doc_len: u64,
    doc_lengths_len: u32,
    doc_lengths_offset: u64,
    sparse_doc_lengths_count: u32,
    vocab_size: u32,
    sparse_index: &[SparseBlockRef],
) -> Result<()> {
    let dict_index_offset = w.offset();
    let dict_block_count = u32::try_from(sparse_index.len()).map_err(|_| Error::InvalidQuery {
        message: "FTS sparse block count exceeds u32::MAX".to_owned(),
    })?;
    let mut idx_crc = 0u32;
    for b in sparse_index {
        let tb = b.first_term.as_bytes();
        let tlen = u16::try_from(tb.len())
            .map_err(|_| Error::InvalidQuery {
                message: "FTS sparse term exceeds u16::MAX bytes".to_owned(),
            })?
            .to_le_bytes();
        let off = b.block_off.to_le_bytes();
        let len = b.block_len.to_le_bytes();
        debug_assert_eq!(b.bloom.0.len(), BLOCK_BLOOM_BYTES);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &tlen);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, tb);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &off);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &len);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &b.bloom.0);
        w.write_all(&tlen)?;
        w.write_all(tb)?;
        w.write_all(&off)?;
        w.write_all(&len)?;
        w.write_all(&b.bloom.0)?;
    }
    w.write_all(&idx_crc.to_le_bytes())?;
    let dict_index_len =
        u32::try_from(w.offset() - dict_index_offset).map_err(|_| Error::InvalidQuery {
            message: "FTS sparse index size exceeds u32::MAX".to_owned(),
        })?;

    let mut footer = [0u8; FOOTER_LEN];
    footer[0..8].copy_from_slice(&persisted_ts.to_le_bytes());
    footer[8..16].copy_from_slice(&doc_count.to_le_bytes());
    footer[16..24].copy_from_slice(&total_doc_len.to_le_bytes());
    footer[24..28].copy_from_slice(&doc_lengths_len.to_le_bytes());
    footer[28..36].copy_from_slice(&doc_lengths_offset.to_le_bytes());
    footer[36..40].copy_from_slice(&vocab_size.to_le_bytes());
    footer[40..44].copy_from_slice(&dict_block_count.to_le_bytes());
    footer[44..52].copy_from_slice(&dict_index_offset.to_le_bytes());
    footer[52..56].copy_from_slice(&dict_index_len.to_le_bytes());
    footer[56..64].copy_from_slice(MAGIC_V5);
    footer[64..68].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    footer[68..72].copy_from_slice(&sparse_doc_lengths_count.to_le_bytes());
    let f_crc = rizzdb_log::crc32c(&footer[..72]);
    footer[72..76].copy_from_slice(&f_crc.to_le_bytes());
    w.write_all(&footer)?;
    w.flush()
}
