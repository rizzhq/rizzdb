//! Lazy disk-backed blocked FTS segment (`RZFTS\0\0\x04`, format v4) reader, bounded cache, and
//! streaming writer.

use std::collections::{HashMap, VecDeque};

use rizzdb_base::sync::{Arc, Mutex, lock};
use rizzdb_core::{Error, Result};
use rizzdb_log::VfsReadFile;
use roaring::RoaringBitmap;

use super::automaton::{BLOCK_BLOOM_BYTES, BlockBloom};
use super::{FOOTER_LEN, FORMAT_VERSION, MAGIC_V4, PostingSet};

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

/// On-disk posting pointer inside a decoded dictionary entry.
#[derive(Clone, Copy, Debug)]
pub(super) enum DiskPostingRef {
    Singleton(u32),
    Range { df: u32, offset: u64, len: u32 },
}

impl DiskPostingRef {
    pub(super) fn df(self) -> u64 {
        match self {
            Self::Singleton(_) => 1,
            Self::Range { df, .. } => u64::from(df),
        }
    }
}

/// One decoded term entry from a dictionary block.
#[derive(Clone, Debug)]
pub(super) struct DictEntry {
    pub(super) term: Box<str>,
    pub(super) all: DiskPostingRef,
    pub(super) title: Option<DiskPostingRef>,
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

    fn get(&self, k: &K) -> Option<V> {
        self.map.get(k).map(|(v, _)| v.clone())
    }

    fn insert(&mut self, k: K, v: V, bytes: usize) {
        if self.map.contains_key(&k) {
            return;
        }
        while !self.order.is_empty()
            && (self.map.len() >= self.max_entries
                || (self.total_bytes + bytes > self.max_bytes && !self.map.is_empty()))
        {
            if let Some(old_k) = self.order.pop_front()
                && let Some((_, old_b)) = self.map.remove(&old_k)
            {
                self.total_bytes = self.total_bytes.saturating_sub(old_b);
            }
        }
        self.total_bytes += bytes;
        self.order.push_back(k.clone());
        self.map.insert(k, (v, bytes));
    }

    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Immutable lazy disk-backed FTS segment (`RZFTS\0\0\x04`, format v4).
pub(super) struct DiskFtsSegment {
    pub(super) file_name: String,
    pub(super) reader: Box<dyn VfsReadFile>,
    pub(super) file_len: u64,
    pub(super) vocab_size: usize,
    pub(super) blocks: Vec<SparseBlockRef>,
    pub(super) block_cache: Mutex<BoundedCache<usize, Arc<Vec<DictEntry>>>>,
    pub(super) posting_cache: Mutex<BoundedCache<(u64, u32), Arc<RoaringBitmap>>>,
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
        self.sparse_index_bytes() + bc + pc
    }

    /// Finds the index of the dictionary block that could contain `term` (or `None` if `term`
    /// sorts before the first term in the segment).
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

    /// Finds the first dictionary block that could contain any term starting with `prefix`.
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
        // Minimum encoded entry is 2 (shared) + 2 (suff_len) + 1 (flags) + 4 (singleton doc_id) = 9 bytes.
        let max_entries = (body_len - pos) / 9;
        if entry_count > max_entries {
            return Err(self.corrupt(
                b.block_off + pos as u64,
                "fts dict block entry_count exceeds block bytes",
            ));
        }
        let mut entries = Vec::with_capacity(entry_count);
        let mut prev_bytes: Vec<u8> = Vec::new();
        let mut approx_bytes = entry_count.saturating_mul(std::mem::size_of::<DictEntry>());

        let check_posting_range = |offset: u64, len: u32, err_off: u64| -> Result<()> {
            let end = offset
                .checked_add(u64::from(len))
                .and_then(|e| e.checked_add(4));
            if end.is_none_or(|e| e > self.file_len) {
                return Err(self.corrupt(err_off, "fts posting range out of bounds"));
            }
            Ok(())
        };

        for _ in 0..entry_count {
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
            if shared > prev_bytes.len() {
                return Err(self.corrupt(
                    b.block_off + pos as u64,
                    "invalid prefix coding in dict block",
                ));
            }
            prev_bytes.truncate(shared);
            prev_bytes.extend_from_slice(&raw[pos..suff_end]);
            pos = suff_end;
            let term_str = std::str::from_utf8(&prev_bytes).map_err(|_| {
                self.corrupt(b.block_off + pos as u64, "invalid utf8 in dict block")
            })?;
            approx_bytes = approx_bytes.saturating_add(term_str.len());

            let flags = read_u8(&mut pos)?;
            let all = if flags & 0x01 != 0 {
                DiskPostingRef::Singleton(read_u32(&mut pos)?)
            } else {
                let df = read_u32(&mut pos)?;
                let offset = read_u64(&mut pos)?;
                let len = read_u32(&mut pos)?;
                check_posting_range(offset, len, b.block_off + pos as u64)?;
                DiskPostingRef::Range { df, offset, len }
            };
            let title = if flags & 0x02 != 0 {
                if flags & 0x04 != 0 {
                    Some(DiskPostingRef::Singleton(read_u32(&mut pos)?))
                } else {
                    let df = read_u32(&mut pos)?;
                    let offset = read_u64(&mut pos)?;
                    let len = read_u32(&mut pos)?;
                    check_posting_range(offset, len, b.block_off + pos as u64)?;
                    Some(DiskPostingRef::Range { df, offset, len })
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

    pub(super) fn read_posting(&self, pref: DiskPostingRef) -> Result<Arc<RoaringBitmap>> {
        match pref {
            DiskPostingRef::Singleton(doc_id) => {
                let mut bm = RoaringBitmap::new();
                bm.insert(doc_id);
                Ok(Arc::new(bm))
            }
            DiskPostingRef::Range { offset, len, .. } => {
                let key = (offset, len);
                if let Some(hit) = lock(&self.posting_cache).get(&key) {
                    return Ok(hit);
                }
                let payload_len = usize::try_from(len)
                    .map_err(|_| self.corrupt(offset, "fts posting length overflow"))?;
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
                    return Err(self.corrupt(offset, "truncated fts posting bitmap"));
                }
                let expected_crc =
                    u32::from_le_bytes(raw[payload_len..].try_into().expect("4-byte crc"));
                if rizzdb_log::crc32c(&raw[..payload_len]) != expected_crc {
                    return Err(self.corrupt(offset + u64::from(len), "fts posting crc mismatch"));
                }
                let bm = RoaringBitmap::deserialize_from(&raw[..payload_len])
                    .map_err(|_| self.corrupt(offset, "corrupt roaring bitmap in fts file"))?;
                let arc = Arc::new(bm);
                lock(&self.posting_cache).insert(
                    key,
                    Arc::clone(&arc),
                    payload_len.saturating_add(64),
                );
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

/// Buffered sequential writer used to stream v3 `.fts` files with O(1) memory.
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

pub(super) fn write_v4_header_and_doc_lengths<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    doc_lengths: &[u16],
    sparse_doc_lengths: &HashMap<u32, u16>,
) -> Result<(u64, u32)> {
    // 1. Fixed 12-byte file header.
    w.write_all(MAGIC_V4)?;
    w.write_all(&FORMAT_VERSION.to_le_bytes())?;

    // 2. Dense doc_lengths section with CRC32C.
    let doc_lengths_offset = w.offset();
    let mut dl_crc = 0u32;
    for &dl in doc_lengths {
        let b = dl.to_le_bytes();
        dl_crc = rizzdb_log::crc32c_append(dl_crc, &b);
        w.write_all(&b)?;
    }
    w.write_all(&dl_crc.to_le_bytes())?;

    // 2b. Optional sparse doc_lengths section for `doc_id >= MAX_DENSE_DOC_LENGTHS` (sorted
    //     `(doc_id: u32, dl: u16)` pairs + CRC32C; count stored in footer[68..72]).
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
    entries: impl ExactSizeIterator<Item = (&'a str, DiskPostingRef, Option<DiskPostingRef>)>,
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
        if matches!(all, DiskPostingRef::Singleton(_)) {
            flags |= 0x01;
        }
        if let Some(t) = title {
            flags |= 0x02;
            if matches!(t, DiskPostingRef::Singleton(_)) {
                flags |= 0x04;
            }
        }
        blk.push(flags);
        match all {
            DiskPostingRef::Singleton(id) => blk.extend_from_slice(&id.to_le_bytes()),
            DiskPostingRef::Range { df, offset, len } => {
                blk.extend_from_slice(&df.to_le_bytes());
                blk.extend_from_slice(&offset.to_le_bytes());
                blk.extend_from_slice(&len.to_le_bytes());
            }
        }
        if let Some(t) = title {
            match t {
                DiskPostingRef::Singleton(id) => blk.extend_from_slice(&id.to_le_bytes()),
                DiskPostingRef::Range { df, offset, len } => {
                    blk.extend_from_slice(&df.to_le_bytes());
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
    let mut blk = Vec::with_capacity(pending.len() * 24 + 8);
    flush_dict_block_entries(
        w,
        pending.iter().map(|e| (&*e.term, e.all, e.title)),
        &mut blk,
        sparse,
    )?;
    pending.clear();
    Ok(())
}

pub(super) fn write_posting_bm_buf<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    bm: &RoaringBitmap,
    tmp: &mut Vec<u8>,
) -> Result<Option<DiskPostingRef>> {
    let n = bm.len();
    if n == 0 {
        return Ok(None);
    }
    if n == 1
        && let Some(only) = bm.iter().next()
    {
        return Ok(Some(DiskPostingRef::Singleton(only)));
    }
    tmp.clear();
    let _ = bm.serialize_into(&mut *tmp);
    let offset = w.offset();
    let len = u32::try_from(tmp.len()).map_err(|_| Error::InvalidQuery {
        message: "FTS posting bitmap exceeds u32::MAX bytes".to_owned(),
    })?;
    let crc = rizzdb_log::crc32c(tmp);
    w.write_all(tmp)?;
    w.write_all(&crc.to_le_bytes())?;
    Ok(Some(DiskPostingRef::Range {
        df: n.min(u64::from(u32::MAX)) as u32,
        offset,
        len,
    }))
}

pub(super) fn write_posting_bm<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    bm: &RoaringBitmap,
) -> Result<Option<DiskPostingRef>> {
    let mut tmp = Vec::with_capacity(bm.serialized_size());
    write_posting_bm_buf(w, bm, &mut tmp)
}

pub(super) fn write_posting_set_buf<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    ps: &PostingSet,
    tmp: &mut Vec<u8>,
) -> Result<Option<DiskPostingRef>> {
    match ps {
        PostingSet::One(id) => Ok(Some(DiskPostingRef::Singleton(*id))),
        PostingSet::Many(bm) => write_posting_bm_buf(w, bm, tmp),
    }
}

pub(super) fn write_posting_set<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    ps: &PostingSet,
) -> Result<Option<DiskPostingRef>> {
    let mut tmp = Vec::new();
    write_posting_set_buf(w, ps, &mut tmp)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_v4_sparse_and_footer<F: FnMut(&[u8]) -> Result<()>>(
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
    // 4. Sparse dictionary index with CRC32C.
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

    // 5. Fixed 76-byte CRC32C-checked footer.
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
    footer[56..64].copy_from_slice(MAGIC_V4);
    footer[64..68].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    footer[68..72].copy_from_slice(&sparse_doc_lengths_count.to_le_bytes());
    let f_crc = rizzdb_log::crc32c(&footer[..72]);
    footer[72..76].copy_from_slice(&f_crc.to_le_bytes());
    w.write_all(&footer)?;
    w.flush()
}
