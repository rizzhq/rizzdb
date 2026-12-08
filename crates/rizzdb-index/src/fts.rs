//! Native inverted roaring-bitmap Full-Text Search index.
//!
//! Designed for embedded HTAP and faceted catalog search under tight memory budgets
//! (e.g. 1,000,000 products with unique SKU tokens inside 512 MiB RAM):
//!
//! - **Normalization:** ASCII lowercasing, Latin diacritics folding (`á→a`, `č→c`, `ř→r`,
//!   `ü→u`, `é→e`, …), light English plural stemming, and hyphen/slash compound folding so
//!   `"wifi"` matches `"Wi-Fi 7"` and `"usbc"` matches `"USB-C"`.
//! - **Lazy disk-backed blocked dictionary (`RZFTS003`, format v3):** Persisted `.fts` segments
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
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};

use rizzdb_base::sync::{Arc, Mutex, lock};
use rizzdb_core::{Error, Result};
use rizzdb_log::VfsReadFile;
use roaring::RoaringBitmap;

/// Maximum prefix terms expanded per query token (prevents 1-char prefixes from unioning the
/// entire vocabulary).
const MAX_PREFIX_EXPANSIONS: usize = 64;

/// Magic header & footer tag for lazy disk-backed blocked `.fts` files.
const MAGIC_V3: &[u8; 8] = b"RZFTS003";

/// The `.fts` file format version: 3 uses a lazy disk-backed front-coded term dictionary with
/// inline singleton postings and CRC32C-checked on-demand blocks; older versions (1, 2) are
/// automatically rebuilt on open.
const FORMAT_VERSION: u32 = 3;

/// Number of sorted terms packed into each front-coded dictionary block.
const DICT_BLOCK_TERMS: usize = 128;

/// Fixed footer length in bytes at the end of a v3 `.fts` file.
const FOOTER_LEN: usize = 76;

/// Header length in bytes at offset 0 of a v3 `.fts` file (`MAGIC_V3` + `FORMAT_VERSION`).
const HEADER_LEN: usize = 12;

/// Maximum decoded dictionary blocks retained in the per-segment bounded cache.
const MAX_CACHED_DICT_BLOCKS: usize = 64;

/// Maximum deserialized roaring bitmaps retained in the per-segment bounded posting cache.
const MAX_CACHED_POSTINGS: usize = 256;

/// Maximum aggregate serialized bytes retained in the per-segment bounded posting cache.
const MAX_CACHED_POSTING_BYTES: usize = 8 * 1024 * 1024;

/// Maximum typo-matched vocabulary terms unioned per query token.
const MAX_TYPO_EXPANSIONS: usize = 16;

/// Vocabulary threshold above which typo fallback probes exact distance-1 candidates instead
/// of scanning every dictionary block.
const TYPO_SCAN_VOCAB_LIMIT: usize = 4_096;

/// Maximum candidate documents scored with BM25 per query (keeps broad queries like `"pro"` on
/// 1M docs fast while still returning exact `total_hits` and `matched_bitmap`).
const MAX_BM25_CANDIDATES: usize = 40_000;

/// Folds common Latin characters with diacritics to their ASCII base (lowercased).
#[inline]
fn fold_char(c: char) -> Option<char> {
    if c.is_ascii_alphanumeric() {
        return Some(c.to_ascii_lowercase());
    }
    let folded = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å'
        | 'Ā' | 'Ă' | 'Ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => 'c',
        'ď' | 'đ' | 'Ď' | 'Đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ'
        | 'Ė' | 'Ę' | 'Ě' => 'e',
        'ğ' | 'ĝ' | 'ġ' | 'ģ' | 'Ğ' | 'Ĝ' | 'Ġ' | 'Ģ' => 'g',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī'
        | 'Ĭ' | 'Į' => 'i',
        'ĺ' | 'ļ' | 'ľ' | 'ł' | 'Ĺ' | 'Ļ' | 'Ľ' | 'Ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø'
        | 'Ō' | 'Ŏ' | 'Ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ß' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => 's',
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ'
        | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => 'u',
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => 'y',
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => 'z',
        _ => return None,
    };
    Some(folded)
}

/// Normalizes and tokenizes text for indexing or querying.
///
/// - Lowercases ASCII and folds common Latin diacritics (`á→a`, `č→c`, `ř→r`, `ü→u`, …).
/// - Splits on whitespace and punctuation.
/// - For hyphenated compounds (e.g. `"Wi-Fi"`, `"USB-C"`, `"2-in-1"`):
///   - When `emit_parts` is `true` (indexing), emits BOTH the individual parts (`"wi"`, `"fi"`)
///     AND the joined compound (`"wifi"`, `"usbc"`).
///   - When `emit_parts` is `false` (querying), emits the joined compound (`"wifi"`, `"usbc"`)
///     so `"Wi-Fi 7"` and `"wifi 7"` produce the exact same query tokens `["wifi", "7"]`.
pub fn tokenize(text: &str, emit_parts: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut compound = String::new();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();

    let flush = |out: &mut Vec<String>,
                 compound: &mut String,
                 parts: &mut Vec<String>,
                 cur: &mut String| {
        if !cur.is_empty() {
            parts.push(std::mem::take(cur));
        }
        if parts.is_empty() {
            compound.clear();
            return;
        }
        if parts.len() == 1 {
            out.push(parts.pop().unwrap_or_default());
        } else {
            if emit_parts {
                for p in parts.drain(..) {
                    out.push(p);
                }
            } else {
                parts.clear();
            }
            if !compound.is_empty() {
                out.push(std::mem::take(compound));
            }
        }
        compound.clear();
    };

    for ch in text.chars() {
        if let Some(fc) = fold_char(ch) {
            cur.push(fc);
            compound.push(fc);
        } else if ch == '-' || ch == '–' || ch == '—' {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        } else {
            flush(&mut out, &mut compound, &mut parts, &mut cur);
        }
    }
    flush(&mut out, &mut compound, &mut parts, &mut cur);
    for t in &mut out {
        stem(t);
    }
    out
}

/// A light English plural stemmer (after Harman's S-stemmer), applied to every token
/// at indexing and at query time, so `"laptops"` finds `"laptop"` and `"batteries"` finds
/// `"battery"`. Only alphabetic tokens of at least 4 letters change (`"ssds"` → `"ssd"`; model
/// numbers, units and `"gps"` stay):
///
/// - `-ies` → `-y`, except `-eies` and `-aies`;
/// - `-sses`, `-xes`, `-zes`, `-ches`, `-shes` → drop `-es` (`"classes"`, `"boxes"`,
///   `"switches"`);
/// - `-s` → drop, except `-ss`, `-us` and `-is` (`"glass"`, `"bus"`, `"axis"` stay).
///
/// The same word always stems the same way, so an index and its queries agree; a query token is
/// also expanded by prefix, so a partly typed word still finds the stemmed term.
pub fn stem(t: &mut String) {
    stem_tail(t, 0);
}

fn stem_tail(buf: &mut String, start: usize) {
    let slice = &buf[start..];
    if slice.len() < 4 || !slice.bytes().all(|b| b.is_ascii_lowercase()) {
        return;
    }
    if slice.ends_with("ies") && !slice.ends_with("eies") && !slice.ends_with("aies") {
        buf.truncate(buf.len() - 3);
        buf.push('y');
    } else if ["sses", "xes", "zes", "ches", "shes"]
        .iter()
        .any(|e| slice.ends_with(e))
    {
        buf.truncate(buf.len() - 2);
    } else if slice.ends_with('s')
        && !(slice.ends_with("ss") || slice.ends_with("us") || slice.ends_with("is"))
    {
        buf.truncate(buf.len() - 1);
    }
}

/// Returns `true` if `a` and `b` are within Damerau-Levenshtein distance ≤ 1
/// (1 insertion, 1 deletion, 1 substitution, or 1 adjacent transposition).
///
/// Operates directly on ASCII bytes (all normalized tokens are ASCII).
pub fn within_edit_distance_one(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let la = ab.len();
    let lb = bb.len();
    if la.abs_diff(lb) > 1 {
        return false;
    }
    if la == lb {
        let mut diff1 = None;
        let mut diff2 = None;
        for i in 0..la {
            if ab[i] != bb[i] {
                if diff1.is_none() {
                    diff1 = Some(i);
                } else if diff2.is_none() {
                    diff2 = Some(i);
                } else {
                    return false;
                }
            }
        }
        match (diff1, diff2) {
            (None, None) | (Some(_), None) => true,
            (Some(i), Some(j)) => j == i + 1 && ab[i] == bb[j] && ab[j] == bb[i],
            (None, Some(_)) => unreachable!(),
        }
    } else {
        // Ensure `short` is 1 byte shorter than `long`.
        let (short, long) = if la < lb { (ab, bb) } else { (bb, ab) };
        let (mut i, mut j) = (0, 0);
        let mut skipped = false;
        while i < short.len() && j < long.len() {
            if short[i] == long[j] {
                i += 1;
                j += 1;
            } else if !skipped {
                skipped = true;
                j += 1;
            } else {
                return false;
            }
        }
        true
    }
}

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

#[derive(Clone, Copy)]
struct ScoredDoc {
    score: f32,
    doc_id: u32,
}

impl PartialEq for ScoredDoc {
    fn eq(&self, other: &Self) -> bool {
        self.doc_id == other.doc_id && self.score.to_bits() == other.score.to_bits()
    }
}

impl Eq for ScoredDoc {}

// Min-heap ordering: smallest score (and largest doc_id on tie) at the top so we can pop it
// when the heap exceeds `limit`.
impl Ord for ScoredDoc {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.doc_id.cmp(&other.doc_id))
    }
}

impl PartialOrd for ScoredDoc {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Compact in-memory posting set that avoids heap-allocating a `RoaringBitmap` for singleton
/// terms (such as unique SKU codes).
#[derive(Clone, Debug)]
enum PostingSet {
    One(u32),
    Many(RoaringBitmap),
}

impl PostingSet {
    fn insert(&mut self, doc_id: u32) {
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

    fn remove(&mut self, doc_id: u32) -> bool {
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

/// Sparse index entry pointing to one 128-term front-coded dictionary block on disk.
#[derive(Clone, Debug)]
struct SparseBlockRef {
    first_term: Box<str>,
    block_off: u64,
    block_len: u32,
}

/// On-disk posting pointer inside a decoded dictionary entry.
#[derive(Clone, Copy, Debug)]
enum DiskPostingRef {
    Singleton(u32),
    Range { df: u32, offset: u64, len: u32 },
}

impl DiskPostingRef {
    fn df(self) -> u64 {
        match self {
            Self::Singleton(_) => 1,
            Self::Range { df, .. } => u64::from(df),
        }
    }
}

/// One decoded term entry from a dictionary block.
#[derive(Clone, Debug)]
struct DictEntry {
    term: Box<str>,
    all: DiskPostingRef,
    title: Option<DiskPostingRef>,
}

/// Simple bounded FIFO cache (deterministic, zero extra dependencies, loom-safe under `Mutex`).
struct BoundedCache<K: Eq + std::hash::Hash + Clone, V> {
    map: HashMap<K, (V, usize)>,
    order: VecDeque<K>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> BoundedCache<K, V> {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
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

/// Immutable lazy disk-backed FTS segment (`RZFTS003`).
struct DiskFtsSegment {
    file_name: String,
    reader: Box<dyn VfsReadFile>,
    file_len: u64,
    vocab_size: usize,
    blocks: Vec<SparseBlockRef>,
    block_cache: Mutex<BoundedCache<usize, Arc<Vec<DictEntry>>>>,
    posting_cache: Mutex<BoundedCache<(u64, u32), Arc<RoaringBitmap>>>,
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

    fn memory_bytes(&self) -> usize {
        let bc = lock(&self.block_cache).total_bytes();
        let pc = lock(&self.posting_cache).total_bytes();
        self.sparse_index_bytes() + bc + pc
    }

    /// Finds the index of the dictionary block that could contain `term` (or `None` if `term`
    /// sorts before the first term in the segment).
    fn block_for_term(&self, term: &str) -> Option<usize> {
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
    fn first_block_for_prefix(&self, prefix: &str) -> usize {
        match self
            .blocks
            .binary_search_by(|b| b.first_term.as_ref().cmp(prefix))
        {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        }
    }

    fn read_dict_block(&self, block_idx: usize) -> Result<Arc<Vec<DictEntry>>> {
        if let Some(hit) = lock(&self.block_cache).get(&block_idx) {
            return Ok(hit);
        }
        let b = &self.blocks[block_idx];
        let raw = self.reader.read_at(b.block_off, b.block_len as usize)?;
        if raw.len() != b.block_len as usize || raw.len() < 6 {
            return Err(self.corrupt(b.block_off, "truncated fts dict block"));
        }
        let body_len = raw.len() - 4;
        let expected_crc = u32::from_le_bytes(raw[body_len..].try_into().expect("4-byte crc"));
        if rizzdb_log::crc32c(&raw[..body_len]) != expected_crc {
            return Err(self.corrupt(b.block_off + body_len as u64, "fts dict block crc mismatch"));
        }

        let mut pos = 0usize;
        let read_u8 = |p: &mut usize| -> Result<u8> {
            if *p + 1 > body_len {
                return Err(self.corrupt(b.block_off + *p as u64, "truncated u8 in dict block"));
            }
            let v = raw[*p];
            *p += 1;
            Ok(v)
        };
        let read_u16 = |p: &mut usize| -> Result<u16> {
            if *p + 2 > body_len {
                return Err(self.corrupt(b.block_off + *p as u64, "truncated u16 in dict block"));
            }
            let v = u16::from_le_bytes(raw[*p..*p + 2].try_into().expect("u16"));
            *p += 2;
            Ok(v)
        };
        let read_u32 = |p: &mut usize| -> Result<u32> {
            if *p + 4 > body_len {
                return Err(self.corrupt(b.block_off + *p as u64, "truncated u32 in dict block"));
            }
            let v = u32::from_le_bytes(raw[*p..*p + 4].try_into().expect("u32"));
            *p += 4;
            Ok(v)
        };
        let read_u64 = |p: &mut usize| -> Result<u64> {
            if *p + 8 > body_len {
                return Err(self.corrupt(b.block_off + *p as u64, "truncated u64 in dict block"));
            }
            let v = u64::from_le_bytes(raw[*p..*p + 8].try_into().expect("u64"));
            *p += 8;
            Ok(v)
        };

        let entry_count = read_u16(&mut pos)? as usize;
        let mut entries = Vec::with_capacity(entry_count);
        let mut prev_bytes: Vec<u8> = Vec::new();
        let mut approx_bytes = entry_count * std::mem::size_of::<DictEntry>();

        for _ in 0..entry_count {
            let shared = read_u16(&mut pos)? as usize;
            let suff_len = read_u16(&mut pos)? as usize;
            if shared > prev_bytes.len() || pos + suff_len > body_len {
                return Err(self.corrupt(
                    b.block_off + pos as u64,
                    "invalid prefix coding in dict block",
                ));
            }
            prev_bytes.truncate(shared);
            prev_bytes.extend_from_slice(&raw[pos..pos + suff_len]);
            pos += suff_len;
            let term_str = std::str::from_utf8(&prev_bytes).map_err(|_| {
                self.corrupt(b.block_off + pos as u64, "invalid utf8 in dict block")
            })?;
            approx_bytes += term_str.len();

            let flags = read_u8(&mut pos)?;
            let all = if flags & 0x01 != 0 {
                DiskPostingRef::Singleton(read_u32(&mut pos)?)
            } else {
                let df = read_u32(&mut pos)?;
                let offset = read_u64(&mut pos)?;
                let len = read_u32(&mut pos)?;
                DiskPostingRef::Range { df, offset, len }
            };
            let title = if flags & 0x02 != 0 {
                if flags & 0x04 != 0 {
                    Some(DiskPostingRef::Singleton(read_u32(&mut pos)?))
                } else {
                    let df = read_u32(&mut pos)?;
                    let offset = read_u64(&mut pos)?;
                    let len = read_u32(&mut pos)?;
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

    fn lookup_entry(&self, term: &str) -> Result<Option<DictEntry>> {
        let Some(bi) = self.block_for_term(term) else {
            return Ok(None);
        };
        let block = self.read_dict_block(bi)?;
        match block.binary_search_by(|e| e.term.as_ref().cmp(term)) {
            Ok(i) => Ok(Some(block[i].clone())),
            Err(_) => Ok(None),
        }
    }

    fn read_posting(&self, pref: DiskPostingRef) -> Result<Arc<RoaringBitmap>> {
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
                let raw_len = (len as usize) + 4;
                let raw = self.reader.read_at(offset, raw_len)?;
                if raw.len() != raw_len {
                    return Err(self.corrupt(offset, "truncated fts posting bitmap"));
                }
                let expected_crc =
                    u32::from_le_bytes(raw[len as usize..].try_into().expect("4-byte crc"));
                if rizzdb_log::crc32c(&raw[..len as usize]) != expected_crc {
                    return Err(self.corrupt(offset + u64::from(len), "fts posting crc mismatch"));
                }
                let bm = RoaringBitmap::deserialize_from(&raw[..len as usize])
                    .map_err(|_| self.corrupt(offset, "corrupt roaring bitmap in fts file"))?;
                let arc = Arc::new(bm);
                lock(&self.posting_cache).insert(key, Arc::clone(&arc), len as usize + 64);
                Ok(arc)
            }
        }
    }
}

/// In-memory `VfsReadFile` adapter so [`FtsIndex::decode_with_ts`] works over `&[u8]`.
struct SliceReadFile(Box<[u8]>);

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
struct StreamWriter<'a, F: FnMut(&[u8]) -> Result<()>> {
    sink: &'a mut F,
    buf: Vec<u8>,
    written: u64,
}

impl<'a, F: FnMut(&[u8]) -> Result<()>> StreamWriter<'a, F> {
    fn new(sink: &'a mut F) -> Self {
        Self {
            sink,
            buf: Vec::with_capacity(64 * 1024),
            written: 0,
        }
    }

    fn offset(&self) -> u64 {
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

    fn flush(&mut self) -> Result<()> {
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
struct BaseTermCursor<'a> {
    seg: &'a DiskFtsSegment,
    block_idx: usize,
    entry_idx: usize,
    cur_block: Option<Arc<Vec<DictEntry>>>,
}

impl<'a> BaseTermCursor<'a> {
    fn new(seg: &'a DiskFtsSegment) -> Self {
        Self {
            seg,
            block_idx: 0,
            entry_idx: 0,
            cur_block: None,
        }
    }

    fn next_entry(&mut self) -> Result<Option<DictEntry>> {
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

fn write_v3_header_and_doc_lengths<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    doc_lengths: &[u16],
) -> Result<u64> {
    // 1. Fixed 12-byte file header.
    w.write_all(MAGIC_V3)?;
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
    Ok(doc_lengths_offset)
}

fn flush_dict_block_entries<'a, F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    entries: impl ExactSizeIterator<Item = (&'a str, DiskPostingRef, Option<DiskPostingRef>)>,
    blk: &mut Vec<u8>,
    sparse: &mut Vec<SparseBlockRef>,
) -> Result<()> {
    let count = entries.len();
    if count == 0 {
        return Ok(());
    }
    let block_off = w.offset();
    blk.clear();
    blk.extend_from_slice(&(count as u16).to_le_bytes());
    let mut first_term: Option<Box<str>> = None;
    let mut prev: &[u8] = &[];
    for (term, all, title) in entries {
        if first_term.is_none() {
            first_term = Some(Box::from(term));
        }
        let tb = term.as_bytes();
        let shared = prev
            .iter()
            .zip(tb.iter())
            .take_while(|(a, b)| a == b)
            .count()
            .min(u16::MAX as usize);
        let suffix = &tb[shared..];
        blk.extend_from_slice(&(shared as u16).to_le_bytes());
        blk.extend_from_slice(&(suffix.len() as u16).to_le_bytes());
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
    let block_len = blk.len() as u32;
    w.write_all(blk)?;
    sparse.push(SparseBlockRef {
        first_term: first_term.expect("count > 0"),
        block_off,
        block_len,
    });
    Ok(())
}

fn flush_dict_block<F: FnMut(&[u8]) -> Result<()>>(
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

fn write_posting_bm_buf<F: FnMut(&[u8]) -> Result<()>>(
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
    let len = tmp.len() as u32;
    let crc = rizzdb_log::crc32c(tmp);
    w.write_all(tmp)?;
    w.write_all(&crc.to_le_bytes())?;
    Ok(Some(DiskPostingRef::Range {
        df: n.min(u64::from(u32::MAX)) as u32,
        offset,
        len,
    }))
}

fn write_posting_bm<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    bm: &RoaringBitmap,
) -> Result<Option<DiskPostingRef>> {
    let mut tmp = Vec::with_capacity(bm.serialized_size());
    write_posting_bm_buf(w, bm, &mut tmp)
}

fn write_posting_set_buf<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    ps: &PostingSet,
    tmp: &mut Vec<u8>,
) -> Result<Option<DiskPostingRef>> {
    match ps {
        PostingSet::One(id) => Ok(Some(DiskPostingRef::Singleton(*id))),
        PostingSet::Many(bm) => write_posting_bm_buf(w, bm, tmp),
    }
}

fn write_posting_set<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    ps: &PostingSet,
) -> Result<Option<DiskPostingRef>> {
    let mut tmp = Vec::new();
    write_posting_set_buf(w, ps, &mut tmp)
}

#[allow(clippy::too_many_arguments)]
fn write_v3_sparse_and_footer<F: FnMut(&[u8]) -> Result<()>>(
    w: &mut StreamWriter<'_, F>,
    persisted_ts: u64,
    doc_count: u64,
    total_doc_len: u64,
    doc_lengths_len: u32,
    doc_lengths_offset: u64,
    vocab_size: u32,
    sparse_index: &[SparseBlockRef],
) -> Result<()> {
    // 4. Sparse dictionary index with CRC32C.
    let dict_index_offset = w.offset();
    let dict_block_count = sparse_index.len() as u32;
    let mut idx_crc = 0u32;
    for b in sparse_index {
        let tb = b.first_term.as_bytes();
        let tlen = (tb.len() as u16).to_le_bytes();
        let off = b.block_off.to_le_bytes();
        let len = b.block_len.to_le_bytes();
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &tlen);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, tb);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &off);
        idx_crc = rizzdb_log::crc32c_append(idx_crc, &len);
        w.write_all(&tlen)?;
        w.write_all(tb)?;
        w.write_all(&off)?;
        w.write_all(&len)?;
    }
    w.write_all(&idx_crc.to_le_bytes())?;
    let dict_index_len = (w.offset() - dict_index_offset) as u32;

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
    footer[56..64].copy_from_slice(MAGIC_V3);
    footer[64..68].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    // [68..72] reserved = 0
    let f_crc = rizzdb_log::crc32c(&footer[..72]);
    footer[72..76].copy_from_slice(&f_crc.to_le_bytes());
    w.write_all(&footer)?;
    w.flush()
}

/// Fast deterministic 32-bit hash with full avalanche (including on sequential ASCII suffixes
/// such as `sku-00000001`).
#[inline]
fn hash_term32(bytes: &[u8]) -> u32 {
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

/// Reusable tokenization scratch buffers so bulk indexing performs zero heap allocations per
/// document.
#[derive(Default)]
struct TokenizeScratch {
    tok_buf: String,
    compound: String,
    parts_buf: String,
    part_ranges: Vec<(usize, usize)>,
    /// `(hash32, start, end, is_title)` spans into `tok_buf`.
    doc_tokens: Vec<(u32, u32, u32, bool)>,
}

impl TokenizeScratch {
    fn clear(&mut self) {
        self.tok_buf.clear();
        self.doc_tokens.clear();
    }

    #[inline]
    fn push_stemmed(&mut self, start: usize, is_title: bool) {
        stem_tail(&mut self.tok_buf, start);
        let end = self.tok_buf.len();
        let h = hash_term32(&self.tok_buf.as_bytes()[start..end]);
        self.doc_tokens
            .push((h, start as u32, end as u32, is_title));
    }

    fn flush_word(&mut self, cur_start: &mut usize, is_title: bool) {
        if self.parts_buf.len() > *cur_start {
            self.part_ranges.push((*cur_start, self.parts_buf.len()));
        }
        if self.part_ranges.is_empty() {
            self.compound.clear();
            self.parts_buf.clear();
            *cur_start = 0;
            return;
        }
        if self.part_ranges.len() == 1 {
            let (a, b) = self.part_ranges[0];
            let start = self.tok_buf.len();
            self.tok_buf.push_str(&self.parts_buf[a..b]);
            self.push_stemmed(start, is_title);
        } else {
            for idx in 0..self.part_ranges.len() {
                let (a, b) = self.part_ranges[idx];
                let start = self.tok_buf.len();
                self.tok_buf.push_str(&self.parts_buf[a..b]);
                self.push_stemmed(start, is_title);
            }
            if !self.compound.is_empty() {
                let start = self.tok_buf.len();
                self.tok_buf.push_str(&self.compound);
                self.push_stemmed(start, is_title);
            }
        }
        self.compound.clear();
        self.parts_buf.clear();
        self.part_ranges.clear();
        *cur_start = 0;
    }

    /// Tokenizes `text` identically to [`tokenize`] with `emit_parts = true`, appending
    /// `(hash32, start, end, is_title)` spans into `self.doc_tokens` over `self.tok_buf`.
    fn tokenize_field(&mut self, text: &str, is_title: bool) {
        self.compound.clear();
        self.parts_buf.clear();
        self.part_ranges.clear();
        let mut cur_start = 0usize;

        if text.is_ascii() {
            for &b in text.as_bytes() {
                if b.is_ascii_alphanumeric() {
                    let fc = b.to_ascii_lowercase() as char;
                    self.parts_buf.push(fc);
                    self.compound.push(fc);
                } else if b == b'-' {
                    if self.parts_buf.len() > cur_start {
                        self.part_ranges.push((cur_start, self.parts_buf.len()));
                        cur_start = self.parts_buf.len();
                    }
                } else if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
                    self.flush_word(&mut cur_start, is_title);
                }
            }
        } else {
            for ch in text.chars() {
                if let Some(fc) = fold_char(ch) {
                    self.parts_buf.push(fc);
                    self.compound.push(fc);
                } else if ch == '-' || ch == '–' || ch == '—' {
                    if self.parts_buf.len() > cur_start {
                        self.part_ranges.push((cur_start, self.parts_buf.len()));
                        cur_start = self.parts_buf.len();
                    }
                } else if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
                    self.flush_word(&mut cur_start, is_title);
                }
            }
        }
        if !self.parts_buf.is_empty() || !self.part_ranges.is_empty() {
            self.flush_word(&mut cur_start, is_title);
        }
    }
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

fn merge_posting_sets(dst: &mut PostingSet, src: PostingSet) {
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
/// directly to format v3 (`RZFTS003`) via one prefix-keyed sort at finish without constructing
/// two giant `BTreeMap`s.
#[derive(Default)]
pub struct FtsBulkBuilder {
    terms: BulkTermTable,
    doc_lengths: Vec<u16>,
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
        let idx = doc_id as usize;
        if idx >= self.doc_lengths.len() {
            self.doc_lengths.resize(idx + 1, 0);
        }
        self.doc_lengths[idx] = dl;
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);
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
        let idx = doc_id as usize;
        if idx >= self.doc_lengths.len() {
            self.doc_lengths.resize(idx + 1, 0);
        }
        self.doc_lengths[idx] = dl;
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);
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
            doc_count: self.doc_count,
            total_doc_len: self.total_doc_len,
        }
    }

    /// Streams one or more pre-sorted disjoint-document [`SortedFtsShard`]s directly into a
    /// format v3 (`RZFTS003`) byte sink via K-way merge, producing byte-for-byte identical output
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
        }

        let mut w = StreamWriter::new(&mut sink);
        let doc_lengths_offset = write_v3_header_and_doc_lengths(&mut w, &doc_lengths)?;
        let doc_lengths_len = doc_lengths.len() as u32;
        drop(doc_lengths);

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

        write_v3_sparse_and_footer(
            &mut w,
            persisted_ts,
            doc_count,
            total_doc_len,
            doc_lengths_len,
            doc_lengths_offset,
            vocab_size,
            &sparse_index,
        )
    }

    /// Streams this bulk-built index and its `persisted_ts` directly into a format v3
    /// (`RZFTS003`) byte sink, consuming the builder so staging memory is freed on return.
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

    /// Encodes this bulk-built index into a format v3 (`RZFTS003`) byte buffer.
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
        let arena = &self.terms.arena;
        for entry in self.terms.entries {
            let term: Box<str> =
                Box::from(&arena[entry.off as usize..entry.off as usize + entry.len as usize]);
            match entry.postings {
                BulkPostings::Empty => {}
                BulkPostings::BothOne(id) => {
                    title_postings.insert(term.clone(), PostingSet::One(id));
                    postings.insert(term, PostingSet::One(id));
                }
                BulkPostings::BodyOne(id) => {
                    postings.insert(term, PostingSet::One(id));
                }
                BulkPostings::General(pair) => {
                    let (all_ps, title_ps) = *pair;
                    if let Some(tps) = title_ps {
                        title_postings.insert(term.clone(), tps);
                    }
                    postings.insert(term, all_ps);
                }
            }
        }
        FtsIndex {
            base: None,
            postings,
            title_postings,
            tombstones: RoaringBitmap::new(),
            doc_lengths: self.doc_lengths,
            doc_count: self.doc_count,
            total_doc_len: self.total_doc_len,
        }
    }
}

/// Compact hybrid inverted roaring-bitmap Full-Text Search index: an optional lazy disk-backed
/// base segment (`RZFTS003`) overlaid with a small in-memory delta and tombstone bitmap for
/// recent commits.
#[derive(Clone, Debug, Default)]
pub struct FtsIndex {
    /// Immutable lazy disk-backed segment (populated on `open_reader` / after `persist_one`).
    base: Option<Arc<DiskFtsSegment>>,
    /// In-memory delta: term -> posting set of documents added/updated since `base`.
    postings: BTreeMap<Box<str>, PostingSet>,
    /// In-memory delta: term -> title-field posting set since `base`.
    title_postings: BTreeMap<Box<str>, PostingSet>,
    /// Document IDs deleted or replaced since `base` (subtracted from `base` postings on read).
    tombstones: RoaringBitmap,
    /// Dense document token lengths indexed by `doc_id` (`0` = absent/removed).
    doc_lengths: Vec<u16>,
    /// Number of live indexed documents.
    doc_count: u64,
    /// Sum of token lengths across all live documents (for BM25 `avgdl`).
    total_doc_len: u64,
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

    /// Inserts or replaces document `doc_id` with `title` (2× BM25 boost) and `body` text.
    pub fn insert_doc(&mut self, doc_id: u32, title: &str, body: &str) {
        let idx = doc_id as usize;
        if idx < self.doc_lengths.len() && self.doc_lengths[idx] > 0 {
            self.remove_doc(doc_id);
        }
        let title_tokens = tokenize(title, true);
        let body_tokens = tokenize(body, true);
        let mut seen_all: HashSet<&str> =
            HashSet::with_capacity(title_tokens.len() + body_tokens.len());
        let mut seen_title: HashSet<&str> = HashSet::with_capacity(title_tokens.len());

        for tok in &title_tokens {
            if seen_title.insert(tok.as_str()) {
                if let Some(ps) = self.title_postings.get_mut(tok.as_str()) {
                    ps.insert(doc_id);
                } else {
                    self.title_postings
                        .insert(tok.clone().into_boxed_str(), PostingSet::One(doc_id));
                }
            }
            if seen_all.insert(tok.as_str()) {
                if let Some(ps) = self.postings.get_mut(tok.as_str()) {
                    ps.insert(doc_id);
                } else {
                    self.postings
                        .insert(tok.clone().into_boxed_str(), PostingSet::One(doc_id));
                }
            }
        }
        for tok in &body_tokens {
            if seen_all.insert(tok.as_str()) {
                if let Some(ps) = self.postings.get_mut(tok.as_str()) {
                    ps.insert(doc_id);
                } else {
                    self.postings
                        .insert(tok.clone().into_boxed_str(), PostingSet::One(doc_id));
                }
            }
        }

        let dl = (seen_all.len().max(1)).min(u16::MAX as usize) as u16;
        if idx >= self.doc_lengths.len() {
            self.doc_lengths.resize(idx + 1, 0);
        }
        self.doc_lengths[idx] = dl;
        self.doc_count += 1;
        self.total_doc_len += u64::from(dl);
    }

    /// Removes `doc_id` from the index (if present).
    pub fn remove_doc(&mut self, doc_id: u32) {
        let idx = doc_id as usize;
        if idx >= self.doc_lengths.len() || self.doc_lengths[idx] == 0 {
            return;
        }
        let dl = self.doc_lengths[idx];
        self.doc_lengths[idx] = 0;
        self.doc_count = self.doc_count.saturating_sub(1);
        self.total_doc_len = self.total_doc_len.saturating_sub(u64::from(dl));
        if self.base.is_some() {
            self.tombstones.insert(doc_id);
        }
        if !self.postings.is_empty() {
            self.postings.retain(|_, ps| ps.remove(doc_id));
        }
        if !self.title_postings.is_empty() {
            self.title_postings.retain(|_, ps| ps.remove(doc_id));
        }
    }

    /// Shrinks internal vector allocations after bulk loading.
    pub fn shrink_to_fit(&mut self) {
        self.doc_lengths.shrink_to_fit();
    }

    /// Approximate heap memory footprint in bytes (including sparse index and bounded caches).
    pub fn memory_bytes(&self) -> usize {
        let map_bytes = |m: &BTreeMap<Box<str>, PostingSet>| -> usize {
            m.iter()
                .map(|(k, ps)| k.len() + 32 + ps.approx_bytes())
                .sum()
        };
        let base_bytes = self.base.as_ref().map_or(0, |s| s.memory_bytes());
        base_bytes
            + map_bytes(&self.postings)
            + map_bytes(&self.title_postings)
            + self.tombstones.serialized_size()
            + self.doc_lengths.capacity() * std::mem::size_of::<u16>()
    }

    /// Streams this [`FtsIndex`] (merging any lazy disk base + live delta + tombstones in O(1)
    /// memory) and its `persisted_ts` into an append-only byte sink in format v3 (`RZFTS003`).
    ///
    /// # Errors
    ///
    /// Propagates sink I/O errors or disk-segment read errors.
    pub fn write_with_ts<F>(&self, persisted_ts: u64, mut sink: F) -> Result<()>
    where
        F: FnMut(&[u8]) -> Result<()>,
    {
        let mut w = StreamWriter::new(&mut sink);
        let doc_lengths_offset = write_v3_header_and_doc_lengths(&mut w, &self.doc_lengths)?;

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
                            term: term.clone(),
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
                            term: term.clone(),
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

        write_v3_sparse_and_footer(
            &mut w,
            persisted_ts,
            self.doc_count,
            self.total_doc_len,
            self.doc_lengths.len() as u32,
            doc_lengths_offset,
            vocab_size,
            &sparse_index,
        )
    }

    /// Encodes this [`FtsIndex`] and its covered `persisted_ts` into a self-describing,
    /// CRC32C-checked v3 (`RZFTS003`) binary buffer.
    pub fn encode_with_ts(&self, persisted_ts: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.memory_bytes().min(16 * 1024 * 1024));
        let _ = self.write_with_ts(persisted_ts, |chunk| {
            out.extend_from_slice(chunk);
            Ok(())
        });
        out
    }

    /// Lazily opens a persisted v3 (`RZFTS003`) `.fts` file from a random-access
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
        if hdr.len() != HEADER_LEN || &hdr[0..8] != MAGIC_V3 {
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
        if &footer[56..64] != MAGIC_V3 {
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

        // 3. Read & verify dense doc_lengths section.
        let dl_bytes = dl_len
            .checked_mul(2)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| corrupt(dl_offset, "doc_lengths overflow"))?;
        if dl_offset + dl_bytes as u64 > footer_off {
            return Err(corrupt(dl_offset, "doc_lengths out of bounds"));
        }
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

        // 4. Read & verify sparse dictionary block index.
        if dict_index_len < 4 || dict_index_offset + dict_index_len as u64 != footer_off {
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

        let mut blocks = Vec::with_capacity(dict_block_count);
        let mut pos = 0usize;
        for _ in 0..dict_block_count {
            if pos + 2 > idx_body {
                return Err(corrupt(
                    dict_index_offset + pos as u64,
                    "truncated sparse term len",
                ));
            }
            let tlen = u16::from_le_bytes(idx_raw[pos..pos + 2].try_into().expect("u16")) as usize;
            pos += 2;
            if pos + tlen + 12 > idx_body {
                return Err(corrupt(
                    dict_index_offset + pos as u64,
                    "truncated sparse index entry",
                ));
            }
            let term = std::str::from_utf8(&idx_raw[pos..pos + tlen]).map_err(|_| {
                corrupt(dict_index_offset + pos as u64, "invalid utf8 in dict_index")
            })?;
            pos += tlen;
            let block_off = u64::from_le_bytes(idx_raw[pos..pos + 8].try_into().expect("u64"));
            pos += 8;
            let block_len = u32::from_le_bytes(idx_raw[pos..pos + 4].try_into().expect("u32"));
            pos += 4;
            if block_off + u64::from(block_len) > dict_index_offset {
                return Err(corrupt(
                    dict_index_offset + pos as u64,
                    "dict block offset out of bounds",
                ));
            }
            blocks.push(SparseBlockRef {
                first_term: term.into(),
                block_off,
                block_len,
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

        Ok((
            persisted_ts,
            Self {
                base: Some(seg),
                postings: BTreeMap::new(),
                title_postings: BTreeMap::new(),
                tombstones: RoaringBitmap::new(),
                doc_lengths,
                doc_count,
                total_doc_len,
            },
        ))
    }

    /// Decodes a CRC32C-checked v3 (`RZFTS003`) buffer written by [`FtsIndex::encode_with_ts`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::StorageCorrupted`] on bad magic, unsupported version, checksum mismatch,
    /// or truncated payload.
    pub fn decode_with_ts(file: &str, bytes: &[u8]) -> Result<(u64, Self)> {
        let reader: Box<dyn VfsReadFile> = Box::new(SliceReadFile(bytes.into()));
        Self::open_reader(file, reader)
    }

    /// Resolves the live `(all_bitmap, optional_title_bitmap)` for one exact normalized `term`,
    /// merging the lazy disk segment (minus tombstones) with the in-memory delta.
    fn resolve_exact_term(
        &self,
        term: &str,
    ) -> Option<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>)> {
        let base_entry = self
            .base
            .as_deref()
            .and_then(|seg| seg.lookup_entry(term).ok().flatten());
        let delta_all = self.postings.get(term);
        let delta_title = self.title_postings.get(term);

        match (base_entry, delta_all) {
            (None, None) => None,
            (None, Some(ps)) => {
                let all = Arc::new(ps.to_bitmap());
                let title = delta_title.map(|tps| Arc::new(tps.to_bitmap()));
                Some((all, title))
            }
            (Some(be), None) => {
                let seg = self.base.as_deref()?;
                let all_arc = seg.read_posting(be.all).ok()?;
                let all = if self.tombstones.is_empty() {
                    all_arc
                } else {
                    let mut bm = all_arc.as_ref().clone();
                    bm -= &self.tombstones;
                    if bm.is_empty() {
                        return None;
                    }
                    Arc::new(bm)
                };
                let title = be.title.and_then(|tp| {
                    let t_arc = seg.read_posting(tp).ok()?;
                    if self.tombstones.is_empty() {
                        Some(t_arc)
                    } else {
                        let mut bm = t_arc.as_ref().clone();
                        bm -= &self.tombstones;
                        (!bm.is_empty()).then(|| Arc::new(bm))
                    }
                });
                Some((all, title))
            }
            (Some(be), Some(ps)) => {
                let seg = self.base.as_deref()?;
                let mut bm = seg.read_posting(be.all).ok()?.as_ref().clone();
                if !self.tombstones.is_empty() {
                    bm -= &self.tombstones;
                }
                ps.union_into(&mut bm);
                if bm.is_empty() {
                    return None;
                }
                let mut t_bm = be
                    .title
                    .and_then(|tp| seg.read_posting(tp).ok())
                    .map(|arc| {
                        let mut b = arc.as_ref().clone();
                        if !self.tombstones.is_empty() {
                            b -= &self.tombstones;
                        }
                        b
                    })
                    .unwrap_or_default();
                if let Some(tps) = delta_title {
                    tps.union_into(&mut t_bm);
                }
                let title = (!t_bm.is_empty()).then(|| Arc::new(t_bm));
                Some((Arc::new(bm), title))
            }
        }
    }

    /// Collects up to `max` distinct normalized terms starting with `prefix` (optionally skipping
    /// `prefix` itself) across both the lazy disk base and the live delta.
    fn collect_prefix_terms(
        &self,
        prefix: &str,
        max: usize,
        skip_exact: bool,
    ) -> Vec<(String, u64)> {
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
                let Ok(block) = seg.read_dict_block(bi) else {
                    break;
                };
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

        seen.into_iter().take(max).collect()
    }

    /// Returns up to `limit` vocabulary terms starting with the normalized `prefix`, ordered by
    /// descending document frequency.
    pub fn suggest_terms(&self, prefix: &str, limit: usize) -> Vec<(String, u64)> {
        if limit == 0 {
            return Vec::new();
        }
        let tokens = tokenize(prefix, false);
        let Some(last) = tokens.last() else {
            return Vec::new();
        };
        let mut hits = self.collect_prefix_terms(last.as_str(), MAX_PREFIX_EXPANSIONS * 2, false);
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(limit);
        hits
    }

    /// Finds up to [`MAX_TYPO_EXPANSIONS`] terms within Damerau-Levenshtein distance 1 of `tok`
    /// without scanning huge multi-million-term dictionaries.
    fn collect_typo_matches(
        &self,
        tok: &str,
    ) -> Vec<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>)> {
        let mut matches: Vec<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>)> = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();

        // Small dictionary path: direct scan of delta + blocks.
        let use_candidate_probe = self
            .base
            .as_deref()
            .is_some_and(|seg| seg.vocab_size > TYPO_SCAN_VOCAB_LIMIT);

        if !use_candidate_probe {
            if let Some(seg) = self.base.as_deref() {
                for bi in 0..seg.blocks.len() {
                    let Ok(block) = seg.read_dict_block(bi) else {
                        break;
                    };
                    for e in block.iter() {
                        if within_edit_distance_one(tok, e.term.as_ref())
                            && visited.insert(e.term.to_string())
                            && let Some(pair) = self.resolve_exact_term(e.term.as_ref())
                        {
                            matches.push(pair);
                            if matches.len() >= MAX_TYPO_EXPANSIONS {
                                return matches;
                            }
                        }
                    }
                }
            }
            for term in self.postings.keys() {
                if within_edit_distance_one(tok, term.as_ref())
                    && visited.insert(term.to_string())
                    && let Some(pair) = self.resolve_exact_term(term.as_ref())
                {
                    matches.push(pair);
                    if matches.len() >= MAX_TYPO_EXPANSIONS {
                        return matches;
                    }
                }
            }
            return matches;
        }

        // Large vocabulary path: probe exact ASCII edit-distance-1 candidates against the
        // sparse block index (same-first-char edits first for best block cache locality).
        if tok.len() <= 24 {
            const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
            let tb = tok.as_bytes();
            let mut same_first: Vec<String> = Vec::new();
            let mut diff_first: Vec<String> = Vec::new();
            let mut push_cand = |s: String| {
                if s.as_bytes().first() == tb.first() {
                    same_first.push(s);
                } else {
                    diff_first.push(s);
                }
            };

            // Deletions
            for i in 0..tb.len() {
                let mut s = String::with_capacity(tb.len() - 1);
                s.push_str(&tok[..i]);
                s.push_str(&tok[i + 1..]);
                push_cand(s);
            }
            // Adjacent transpositions
            for i in 0..tb.len().saturating_sub(1) {
                if tb[i] != tb[i + 1] {
                    let mut v = tb.to_vec();
                    v.swap(i, i + 1);
                    if let Ok(s) = String::from_utf8(v) {
                        push_cand(s);
                    }
                }
            }
            // Substitutions
            for i in 0..tb.len() {
                for &ch in ALPHABET {
                    if ch != tb[i] {
                        let mut v = tb.to_vec();
                        v[i] = ch;
                        if let Ok(s) = String::from_utf8(v) {
                            push_cand(s);
                        }
                    }
                }
            }
            // Insertions
            for i in 0..=tb.len() {
                for &ch in ALPHABET {
                    let mut v = Vec::with_capacity(tb.len() + 1);
                    v.extend_from_slice(&tb[..i]);
                    v.push(ch);
                    v.extend_from_slice(&tb[i..]);
                    if let Ok(s) = String::from_utf8(v) {
                        push_cand(s);
                    }
                }
            }

            same_first.sort_unstable();
            same_first.dedup();
            diff_first.sort_unstable();
            diff_first.dedup();

            for cand in same_first.into_iter().chain(diff_first) {
                if visited.insert(cand.clone())
                    && let Some(pair) = self.resolve_exact_term(&cand)
                {
                    matches.push(pair);
                    if matches.len() >= MAX_TYPO_EXPANSIONS {
                        return matches;
                    }
                }
            }
        }

        // Also check the small live delta in case a freshly inserted term matches.
        for term in self.postings.keys() {
            if within_edit_distance_one(tok, term.as_ref())
                && visited.insert(term.to_string())
                && let Some(pair) = self.resolve_exact_term(term.as_ref())
            {
                matches.push(pair);
                if matches.len() >= MAX_TYPO_EXPANSIONS {
                    return matches;
                }
            }
        }
        matches
    }

    /// Searches the index for `query`, optionally intersecting with a pre-computed `filter`
    /// roaring bitmap, and returns both the exact `matched` bitmap and up to `limit`
    /// BM25-ranked document IDs.
    pub fn search(
        &self,
        query: &str,
        filter: Option<&RoaringBitmap>,
        limit: usize,
    ) -> FtsSearchResult {
        let tokens = tokenize(query, false);
        if tokens.is_empty() || self.doc_count == 0 {
            return FtsSearchResult {
                total_hits: 0,
                matched: RoaringBitmap::new(),
                top_docs: Vec::new(),
                used_typo_fallback: false,
            };
        }

        struct ResolvedToken {
            bitmap: RoaringBitmap,
            exact: Option<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>)>,
            expanded: Vec<(Arc<RoaringBitmap>, Option<Arc<RoaringBitmap>>, f32)>,
        }

        let mut resolved: Vec<ResolvedToken> = Vec::with_capacity(tokens.len());
        let mut used_typo_fallback = false;

        for tok in &tokens {
            let mut bm = RoaringBitmap::new();
            let mut exact = None;
            let mut expanded = Vec::new();

            if let Some((exact_bm, title_bm)) = self.resolve_exact_term(tok.as_str()) {
                bm |= exact_bm.as_ref();
                exact = Some((exact_bm, title_bm));
            }

            // Prefix expansion across sorted disk blocks + live delta.
            for (term, _) in self.collect_prefix_terms(tok.as_str(), MAX_PREFIX_EXPANSIONS, true) {
                if let Some((post, title_post)) = self.resolve_exact_term(&term) {
                    bm |= post.as_ref();
                    expanded.push((post, title_post, 0.75));
                }
            }

            // Typo fallback (Damerau-Levenshtein <= 1) if exact + prefix found nothing.
            if bm.is_empty() && tok.len() >= 4 {
                let typos = self.collect_typo_matches(tok.as_str());
                if !typos.is_empty() {
                    used_typo_fallback = true;
                    for (post, title_post) in typos {
                        bm |= post.as_ref();
                        expanded.push((post, title_post, 0.55));
                    }
                }
            }

            if bm.is_empty() {
                return FtsSearchResult {
                    total_hits: 0,
                    matched: RoaringBitmap::new(),
                    top_docs: Vec::new(),
                    used_typo_fallback,
                };
            }
            resolved.push(ResolvedToken {
                bitmap: bm,
                exact,
                expanded,
            });
        }

        // Sort smallest posting list first for fastest AND intersection.
        resolved.sort_by_key(|t| t.bitmap.len());

        let mut matched = if let Some(f) = filter {
            if f.is_empty() {
                return FtsSearchResult {
                    total_hits: 0,
                    matched: RoaringBitmap::new(),
                    top_docs: Vec::new(),
                    used_typo_fallback,
                };
            }
            &resolved[0].bitmap & f
        } else {
            resolved[0].bitmap.clone()
        };
        for rt in &resolved[1..] {
            matched &= &rt.bitmap;
            if matched.is_empty() {
                return FtsSearchResult {
                    total_hits: 0,
                    matched,
                    top_docs: Vec::new(),
                    used_typo_fallback,
                };
            }
        }

        let total_hits = matched.len();
        if limit == 0 {
            return FtsSearchResult {
                total_hits,
                matched,
                top_docs: Vec::new(),
                used_typo_fallback,
            };
        }

        // BM25 scoring with 2x title boost & exact-match boost.
        let n_docs = self.doc_count as f32;
        let avgdl = (self.total_doc_len as f32 / n_docs).max(1.0);
        let k1 = 1.2_f32;
        let b = 0.75_f32;

        let idfs: Vec<f32> = resolved
            .iter()
            .map(|rt| {
                let df = rt.bitmap.len() as f32;
                ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1)
            })
            .collect();

        let mut heap: BinaryHeap<ScoredDoc> = BinaryHeap::with_capacity(limit + 1);
        for (seen, doc_id) in matched.iter().enumerate() {
            if seen >= MAX_BM25_CANDIDATES {
                break;
            }
            let dl = self
                .doc_lengths
                .get(doc_id as usize)
                .copied()
                .unwrap_or(1)
                .max(1) as f32;
            let norm = k1 * (1.0 - b + b * dl / avgdl);
            let mut score = 0.0_f32;
            for (rt, &idf) in resolved.iter().zip(&idfs) {
                let mut tf_weight = 0.0_f32;
                if let Some((exact_bm, title_bm)) = &rt.exact
                    && exact_bm.contains(doc_id)
                {
                    let in_title = title_bm.as_ref().is_some_and(|tb| tb.contains(doc_id));
                    tf_weight = if in_title { 2.4 } else { 1.2 };
                } else {
                    for (exp_bm, title_bm, mult) in &rt.expanded {
                        if exp_bm.contains(doc_id) {
                            let in_title = title_bm.as_ref().is_some_and(|tb| tb.contains(doc_id));
                            let w = if in_title { *mult * 1.8 } else { *mult };
                            if w > tf_weight {
                                tf_weight = w;
                            }
                        }
                    }
                }
                if tf_weight > 0.0 {
                    score += idf * (tf_weight * (k1 + 1.0)) / (tf_weight + norm);
                }
            }
            let item = ScoredDoc { score, doc_id };
            if heap.len() < limit {
                heap.push(item);
            } else if let Some(top) = heap.peek()
                && item < *top
            {
                // Min-heap: smaller `Ord` means HIGHER score.
                heap.pop();
                heap.push(item);
            }
        }

        let mut top_docs: Vec<(u32, f32)> = heap
            .into_sorted_vec()
            .into_iter()
            .map(|d| (d.doc_id, d.score))
            .collect();
        // `into_sorted_vec` sorts ascending by `Ord`, which is descending by `score`!
        top_docs.truncate(limit);

        FtsSearchResult {
            total_hits,
            matched,
            top_docs,
            used_typo_fallback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_base::sync::{AtomicU64, Ordering as AtomicOrdering};

    struct CountingInner {
        data: Vec<u8>,
        bytes_read: AtomicU64,
        reads: AtomicU64,
    }

    #[derive(Clone)]
    struct CountingReadFile(Arc<CountingInner>);

    impl CountingReadFile {
        fn new(bytes: Vec<u8>) -> Self {
            Self(Arc::new(CountingInner {
                data: bytes,
                bytes_read: AtomicU64::new(0),
                reads: AtomicU64::new(0),
            }))
        }

        fn bytes_read(&self) -> u64 {
            self.0.bytes_read.load(AtomicOrdering::Relaxed)
        }
    }

    impl VfsReadFile for CountingReadFile {
        fn len(&self) -> Result<u64> {
            Ok(self.0.data.len() as u64)
        }

        fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            let start = usize::try_from(offset)
                .unwrap_or(self.0.data.len())
                .min(self.0.data.len());
            let end = start.saturating_add(len).min(self.0.data.len());
            let slice = &self.0.data[start..end];
            self.0
                .bytes_read
                .fetch_add(slice.len() as u64, AtomicOrdering::Relaxed);
            self.0.reads.fetch_add(1, AtomicOrdering::Relaxed);
            Ok(slice.to_vec())
        }
    }

    #[test]
    fn plurals_stem_to_their_singular_on_both_sides() {
        let stemmed = |w: &str| tokenize(w, false);
        for (plural, singular) in [
            ("Laptops", "laptop"),
            ("batteries", "battery"),
            ("boxes", "box"),
            ("switches", "switch"),
            ("classes", "class"),
            ("headphones", "headphone"),
            ("SSDs", "ssd"),
        ] {
            assert_eq!(stemmed(plural), stemmed(singular), "{plural}");
            assert_eq!(stemmed(plural), vec![singular.to_owned()], "{plural}");
        }
        // Short, numeric and `-ss` / `-us` / `-is` words stay.
        for w in ["gps", "4ks", "glass", "bus", "axis"] {
            assert_eq!(stemmed(w), vec![w.to_owned()], "{w}");
        }
        let mut idx = FtsIndex::default();
        idx.insert_doc(7, "Kinetix Apex Book", "laptops notebook");
        assert_eq!(idx.search("laptop", None, 10).total_hits, 1);
        assert_eq!(idx.search("Notebooks", None, 10).total_hits, 1);
    }

    #[test]
    fn tokenize_folds_diacritics_and_hyphen_compounds() {
        let idx_toks = tokenize("Wi-Fi 7 USB-C Příliš žluťoučký kůň", true);
        assert!(idx_toks.contains(&"wifi".to_string()));
        assert!(idx_toks.contains(&"wi".to_string()));
        assert!(idx_toks.contains(&"fi".to_string()));
        assert!(idx_toks.contains(&"7".to_string()));
        assert!(idx_toks.contains(&"usbc".to_string()));
        assert!(idx_toks.contains(&"prilis".to_string()));
        assert!(idx_toks.contains(&"zlutoucky".to_string()));
        assert!(idx_toks.contains(&"kun".to_string()));

        assert_eq!(tokenize("Wi-Fi 7", false), vec!["wifi", "7"]);
        assert_eq!(tokenize("wifi 7", false), vec!["wifi", "7"]);
    }

    #[test]
    fn fts_matches_hyphenated_prefix_typo_and_ranks_title_first() {
        let mut idx = FtsIndex::new();
        idx.insert_doc(1, "Asus RT-BE96U Router", "Quad-band Wi-Fi 7 10GbE USB-C");
        idx.insert_doc(2, "Wi-Fi 7 Mesh Pro", "Tri-band wireless mesh system");
        idx.insert_doc(3, "Samsung Galaxy S25 Ultra", "AMOLED 120Hz 5G USB-C");
        idx.insert_doc(4, "Apple MacBook Pro 16", "M4 Max 64GB OLED laptop");

        // 1. "wifi" matches BOTH "Wi-Fi 7" docs, ranking title hit (#2) above body hit (#1).
        let r = idx.search("wifi", None, 10);
        assert_eq!(r.total_hits, 2);
        assert_eq!(r.top_docs[0].0, 2);
        assert_eq!(r.top_docs[1].0, 1);
        assert!(!r.used_typo_fallback);

        // 2. "usbc" matches both "USB-C" docs.
        let r_usb = idx.search("usbc", None, 10);
        assert_eq!(r_usb.total_hits, 2);
        assert!(r_usb.matched.contains(1));
        assert!(r_usb.matched.contains(3));

        // 3. Prefix matching ("sam" -> "samsung").
        let r_pre = idx.search("sam", None, 10);
        assert_eq!(r_pre.total_hits, 1);
        assert_eq!(r_pre.top_docs[0].0, 3);

        // 4. Typo tolerance ("samsng" -> "samsung", "macbok" -> "macbook").
        let r_typo = idx.search("samsng", None, 10);
        assert_eq!(r_typo.total_hits, 1);
        assert_eq!(r_typo.top_docs[0].0, 3);
        assert!(r_typo.used_typo_fallback);

        let r_trans = idx.search("samsugn", None, 10);
        assert_eq!(r_trans.total_hits, 1);
        assert_eq!(r_trans.top_docs[0].0, 3);

        // 5. Filter bitmap intersection.
        let mut filter = RoaringBitmap::new();
        filter.insert(1);
        let r_filt = idx.search("wifi", Some(&filter), 10);
        assert_eq!(r_filt.total_hits, 1);
        assert_eq!(r_filt.top_docs[0].0, 1);

        // 6. Remove doc.
        idx.remove_doc(2);
        assert_eq!(idx.doc_count(), 3);
        let r_after = idx.search("wifi", None, 10);
        assert_eq!(r_after.total_hits, 1);
        assert_eq!(r_after.top_docs[0].0, 1);
    }

    #[test]
    fn fts_binary_roundtrip_and_corruption_detection() {
        let mut idx = FtsIndex::new();
        idx.insert_doc(1, "Asus RT-BE96U Router", "Quad-band Wi-Fi 7 10GbE");
        idx.insert_doc(2, "NordTech Ultrabook", "OLED 64GB USB-C");
        let bytes = idx.encode_with_ts(42);
        let (ts, decoded) = FtsIndex::decode_with_ts("test.fts", &bytes).unwrap();
        assert_eq!(ts, 42);
        assert_eq!(decoded.doc_count(), 2);
        assert_eq!(decoded.search("wifi", None, 10).total_hits, 1);
        assert_eq!(decoded.search("usbc", None, 10).total_hits, 1);

        // Bit-flip detection via CRC32C.
        let mut bad = bytes.clone();
        bad[16] ^= 0x01;
        assert!(matches!(
            FtsIndex::decode_with_ts("test.fts", &bad),
            Err(Error::StorageCorrupted { .. })
        ));
        // Truncation detection.
        assert!(matches!(
            FtsIndex::decode_with_ts("test.fts", &bytes[..bytes.len() - 5]),
            Err(Error::StorageCorrupted { .. })
        ));
    }

    #[test]
    fn lazy_disk_fts_opens_without_reading_blocks_handles_high_cardinality_skus_and_delta_merges() {
        // 6,000 docs with unique SKUs -> >12,000 distinct terms (crosses both DICT_BLOCK_TERMS
        // and TYPO_SCAN_VOCAB_LIMIT).
        let mut idx = FtsIndex::new();
        for id in 1..=6_000u32 {
            let sku = format!("RZ-01-{id:06}");
            let title = if id % 10 == 0 {
                format!("{sku} NordTech OLED Ultrabook")
            } else {
                format!("{sku} Aether Studio Monitor")
            };
            idx.insert_doc(id, &title, "USB-C Wi-Fi 7 Thunderbolt");
        }
        let bytes = idx.encode_with_ts(100);
        let file_size = bytes.len() as u64;

        let counter = CountingReadFile::new(bytes);
        let reader: Box<dyn VfsReadFile> = Box::new(counter.clone());
        let (ts, mut lazy) = FtsIndex::open_reader("sku.fts", reader).unwrap();
        assert_eq!(ts, 100);
        assert_eq!(lazy.doc_count(), 6_000);
        assert!(lazy.vocab_size() >= 12_000);

        // Lazy open must read ONLY header + footer + doc_lengths + sparse index (a small fraction
        // of the total file size!).
        let open_bytes = counter.bytes_read();
        assert!(
            open_bytes < file_size / 3,
            "lazy open read too much: {open_bytes} of {file_size} bytes"
        );
        assert!(
            lazy.memory_bytes() < 64 * 1024,
            "lazy open heap too large: {} bytes",
            lazy.memory_bytes()
        );

        // Exact SKU lookup (inline singleton -> zero posting-section seek!).
        let r_sku = lazy.search("RZ-01-004242", None, 5);
        assert_eq!(r_sku.total_hits, 1);
        assert_eq!(r_sku.top_docs[0].0, 4242);

        // Prefix + BM25 + typo fallback on >4,096-term disk dictionary.
        let r_oled = lazy.search("oled", None, 10);
        assert_eq!(r_oled.total_hits, 600);
        let r_typo = lazy.search("ultrabok", None, 10);
        assert_eq!(r_typo.total_hits, 600);
        assert!(r_typo.used_typo_fallback);

        // Live mutations on top of disk base: update #4242, delete #10, insert #6001.
        lazy.insert_doc(4242, "RZ-01-004242 Quantum Keyboard", "Hall-Effect QMK");
        lazy.remove_doc(10);
        lazy.insert_doc(6001, "RZ-09-006001 Quantum Mouse", "Optical 8K");

        assert_eq!(lazy.search("quantum", None, 10).total_hits, 2);
        assert_eq!(lazy.search("oled", None, 10).total_hits, 599);
        assert!(!lazy.search("aether", None, 10).matched.contains(4242));

        // Stream-merge base + delta + tombstones into a fresh v3 file and reopen cleanly.
        let merged_bytes = lazy.encode_with_ts(200);
        let (ts2, reopened) = FtsIndex::decode_with_ts("merged.fts", &merged_bytes).unwrap();
        assert_eq!(ts2, 200);
        assert_eq!(reopened.doc_count(), 6_000);
        assert_eq!(reopened.search("quantum", None, 10).total_hits, 2);
        assert_eq!(reopened.search("oled", None, 10).total_hits, 599);
        assert!(!reopened.search("aether", None, 10).matched.contains(4242));
        assert_eq!(reopened.search("RZ-09-006001", None, 5).total_hits, 1);
    }

    #[test]
    fn bulk_builder_produces_byte_identical_v3_and_search_results() {
        // Empty index parity.
        assert_eq!(
            FtsBulkBuilder::new().encode_with_ts(0),
            FtsIndex::new().encode_with_ts(0),
            "empty FtsBulkBuilder must match empty FtsIndex"
        );

        let mut inc = FtsIndex::new();
        let mut bulk = FtsBulkBuilder::new();
        // Mix out-of-order doc IDs, diacritics, hyphen compounds, duplicate tokens, and empty docs.
        let docs: &[(u32, &str, &str)] = &[
            (
                12,
                "Wi-Fi–Ready Monitor",
                "QD-OLED 32\" ultrawide glasses bus axis",
            ),
            (
                1,
                "RZ-01-000001 NordTech Pro Book",
                "Wi-Fi 7 USB-C Laptops OLED batteries 2.5\" SATA",
            ),
            (
                2,
                "RZ-02-000002 Aether Studio",
                "Černý řidič -- Pro-Grade headphones USB-C",
            ),
            (3, "RZ-01-000003", "NordTech Pro Pro Book switches"),
            (7, "", ""),
            (5, "NordTech USB-C", "Pro Book ultrawide"),
        ];
        let mut stream = FtsBulkBuilder::new();
        for &(id, title, body) in docs {
            inc.insert_doc(id, title, body);
            bulk.add_doc(id, title, body);
            stream.begin_doc();
            stream.add_text_field(title, true);
            stream.add_text_field(body, false);
            stream.finish_doc(id);
        }
        // Add 1,500 sequential SKUs sharing an 8-byte prefix (`sku00000...`) to exercise
        // BulkTermTable::grow(), prefix_key8 tie-breaking, and multi-block v3 streaming, plus
        // dictionary term interning via `intern_text_into` + `add_interned_terms`.
        let mut dict_cache: Vec<Option<Vec<u32>>> = vec![None; 31];
        for i in 100u32..1_600 {
            let title = format!("SKU00000-{i:06} Brand{}", i % 17);
            let series = format!("Series-{} {} GB Wi-Fi", i % 31, (i % 4 + 1) * 16);
            inc.insert_doc(i, &title, &series);
            bulk.add_doc(i, &title, &series);
            stream.begin_doc();
            stream.add_text_field(&title, true);
            let slot = (i % 31) as usize;
            let series_prefix = format!("Series-{slot}");
            let ids = dict_cache[slot].get_or_insert_with(|| {
                let mut v = Vec::new();
                stream.intern_text_into(&series_prefix, &mut v);
                v
            });
            stream.add_interned_terms(ids, false);
            let tail = format!("{} GB Wi-Fi", (i % 4 + 1) * 16);
            stream.add_text_field(&tail, false);
            stream.finish_doc(i);
        }

        let inc_bytes = inc.encode_with_ts(42);
        let bulk_bytes = bulk.encode_with_ts(42);
        let stream_bytes = stream.encode_with_ts(42);
        assert_eq!(
            bulk_bytes, inc_bytes,
            "FtsBulkBuilder v3 bytes must be byte-for-byte identical to FtsIndex"
        );
        assert_eq!(
            stream_bytes, inc_bytes,
            "FtsBulkBuilder streaming/interning v3 bytes must be byte-for-byte identical to FtsIndex"
        );

        // Verify 2-shard and 4-shard K-way merges produce byte-for-byte identical v3 output.
        for num_shards in [2usize, 4] {
            let mut shards: Vec<FtsBulkBuilder> =
                (0..num_shards).map(|_| FtsBulkBuilder::new()).collect();
            for (idx, &(id, title, body)) in docs.iter().enumerate() {
                shards[idx % num_shards].add_doc(id, title, body);
            }
            for i in 100u32..1_600 {
                let title = format!("SKU00000-{i:06} Brand{}", i % 17);
                let series = format!("Series-{} {} GB Wi-Fi", i % 31, (i % 4 + 1) * 16);
                let bucket = ((i - 100) as usize * num_shards) / 1_500;
                shards[bucket].add_doc(i, &title, &series);
            }
            let sorted: Vec<SortedFtsShard> = shards
                .into_iter()
                .map(FtsBulkBuilder::into_sorted_shard)
                .collect();
            let mut merged_bytes = Vec::new();
            FtsBulkBuilder::write_merged_with_ts(sorted, 42, |chunk| {
                merged_bytes.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
            assert_eq!(
                merged_bytes, inc_bytes,
                "{num_shards}-shard merged FtsBulkBuilder must be byte-for-byte identical to FtsIndex"
            );
        }
    }
}
