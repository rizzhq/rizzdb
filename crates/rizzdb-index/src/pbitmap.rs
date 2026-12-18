//! Persistent `u64` bitmap: values chunked by
//! 2^16, one roaring container per chunk, chunks shared through `Arc` in a [`PMap`]. Cloning is
//! O(1); an insert or removal copies the shared map nodes on one path and at most one
//! container (≤ 8 KiB). `RoaringTreemap` cannot share containers between bitmaps, hence this
//! type (roaring-rs keeps them in a private `Vec`).

use std::fmt;
use std::sync::Arc;

use roaring::RoaringBitmap;

use crate::pmap::{PMap, make_mut_counted};

/// Splits `v` into its chunk key and its value within the chunk (`< 2^16`).
fn split(v: u64) -> (u64, u32) {
    (v >> 16, (v & 0xFFFF) as u32)
}

/// Nodes and containers copied on write, cumulative (see [`PBitmap::copies`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyCounts {
    /// `PMap` nodes copied.
    pub nodes: u64,
    /// Roaring containers (one-chunk `RoaringBitmap`s) copied.
    pub containers: u64,
}

/// A persistent set of `u64`. Invariant: no chunk is empty.
#[derive(Clone, Default)]
pub struct PBitmap {
    chunks: PMap<u64, Arc<RoaringBitmap>>,
    len: u64,
    containers_copied: u64,
}

impl PartialEq for PBitmap {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len
            && self.chunks.len() == other.chunks.len()
            && self
                .chunks
                .iter()
                .zip(other.chunks.iter())
                .all(|((ha, a), (hb, b))| ha == hb && (Arc::ptr_eq(a, b) || a == b))
    }
}

impl Eq for PBitmap {}

impl PBitmap {
    /// An empty bitmap.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a bitmap from a strictly ascending sequence of 64-bit values in one linear pass,
    /// touching `self.chunks` once per 16-bit high chunk instead of twice per element.
    pub fn from_sorted(seqs: impl IntoIterator<Item = u64>) -> Self {
        let mut out = Self::default();
        let mut cur_hi: Option<u64> = None;
        let mut cur_rb = RoaringBitmap::new();
        for v in seqs {
            let (hi, lo) = split(v);
            match cur_hi {
                Some(h) if h == hi => {
                    cur_rb.push(lo);
                }
                Some(h) => {
                    out.len += cur_rb.len();
                    out.chunks.insert(h, Arc::new(std::mem::take(&mut cur_rb)));
                    cur_hi = Some(hi);
                    cur_rb.push(lo);
                }
                None => {
                    cur_hi = Some(hi);
                    cur_rb.push(lo);
                }
            }
        }
        if let Some(h) = cur_hi
            && !cur_rb.is_empty()
        {
            out.len += cur_rb.len();
            out.chunks.insert(h, Arc::new(cur_rb));
        }
        out
    }

    /// Inserts `v`; returns whether it was absent. Copies nothing if it was present, else the
    /// shared nodes on one path and the chunk's container if it is shared.
    #[inline]
    pub fn insert(&mut self, v: u64) -> bool {
        let (hi, lo) = split(v);
        let Self {
            chunks,
            len,
            containers_copied,
        } = self;
        match chunks.get(&hi) {
            Some(c) if c.contains(lo) => return false,
            Some(_) => chunks.update(hi, |c| {
                if let Some(c) = c {
                    make_mut_counted(c, containers_copied).insert(lo);
                }
                (None, ())
            }),
            None => {
                let mut c = RoaringBitmap::new();
                c.insert(lo);
                chunks.insert(hi, Arc::new(c));
            }
        }
        *len += 1;
        true
    }

    /// Removes `v`; returns whether it was present. A chunk left empty leaves the map.
    #[inline]
    pub fn remove(&mut self, v: u64) -> bool {
        let (hi, lo) = split(v);
        let Self {
            chunks,
            len,
            containers_copied,
        } = self;
        match chunks.get(&hi) {
            Some(c) if c.contains(lo) => {
                if c.len() == 1 {
                    chunks.remove(&hi);
                } else {
                    chunks.update(hi, |c| {
                        if let Some(c) = c {
                            make_mut_counted(c, containers_copied).remove(lo);
                        }
                        (None, ())
                    });
                }
                *len -= 1;
                true
            }
            _ => false,
        }
    }

    /// Whether `v` is present.
    #[inline]
    pub fn contains(&self, v: u64) -> bool {
        let (hi, lo) = split(v);
        self.chunks.get(&hi).is_some_and(|c| c.contains(lo))
    }

    /// The number of values.
    #[inline]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the bitmap is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The values in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.chunks
            .iter()
            .flat_map(|(&hi, c)| c.iter().map(move |lo| (hi << 16) | u64::from(lo)))
    }

    /// `|self ∩ other|` (facet counts), without materializing the intersection.
    pub fn and_len(&self, other: &PBitmap) -> u64 {
        self.chunk_pairs(other)
            .map(|(_, a, b)| {
                if Arc::ptr_eq(a, b) {
                    a.len()
                } else {
                    a.intersection_len(b)
                }
            })
            .sum()
    }

    /// The values of `self ∩ other` in ascending order.
    pub fn iter_and<'a>(&'a self, other: &'a PBitmap) -> impl Iterator<Item = u64> + 'a {
        self.chunk_pairs(other).flat_map(|(hi, a, b)| {
            let both = if Arc::ptr_eq(a, b) {
                (**a).clone()
            } else {
                &**a & &**b
            };
            both.into_iter().map(move |lo| (hi << 16) | u64::from(lo))
        })
    }

    /// `|self ∪ other|` without materializing the union.
    #[inline]
    pub fn or_len(&self, other: &PBitmap) -> u64 {
        self.len + other.len - self.and_len(other)
    }

    /// `|self △ other|` without materializing the symmetric difference.
    #[inline]
    pub fn xor_len(&self, other: &PBitmap) -> u64 {
        self.len + other.len - 2 * self.and_len(other)
    }

    /// `|self \ other|` without materializing the difference.
    #[inline]
    pub fn andnot_len(&self, other: &PBitmap) -> u64 {
        self.len - self.and_len(other)
    }

    /// Materializes `self ∩ other`.
    pub fn and(&self, other: &PBitmap) -> PBitmap {
        let mut out = PBitmap::new();
        for (hi, a, b) in self.chunk_pairs(other) {
            if Arc::ptr_eq(a, b) {
                out.len += a.len();
                out.chunks.insert(hi, Arc::clone(a));
            } else {
                let c = &**a & &**b;
                if !c.is_empty() {
                    out.len += c.len();
                    out.chunks.insert(hi, Arc::new(c));
                }
            }
        }
        out
    }

    /// Materializes `self ∪ other`.
    pub fn or(&self, other: &PBitmap) -> PBitmap {
        let mut out = PBitmap::new();
        let mut ia = self.chunks.iter().peekable();
        let mut ib = other.chunks.iter().peekable();
        loop {
            match (ia.peek(), ib.peek()) {
                (Some(&(ha, a)), Some(&(hb, b))) => match ha.cmp(hb) {
                    std::cmp::Ordering::Less => {
                        out.len += a.len();
                        out.chunks.insert(*ha, Arc::clone(a));
                        ia.next();
                    }
                    std::cmp::Ordering::Greater => {
                        out.len += b.len();
                        out.chunks.insert(*hb, Arc::clone(b));
                        ib.next();
                    }
                    std::cmp::Ordering::Equal => {
                        if Arc::ptr_eq(a, b) {
                            out.len += a.len();
                            out.chunks.insert(*ha, Arc::clone(a));
                        } else {
                            let c = &**a | &**b;
                            out.len += c.len();
                            out.chunks.insert(*ha, Arc::new(c));
                        }
                        ia.next();
                        ib.next();
                    }
                },
                (Some(&(ha, a)), None) => {
                    out.len += a.len();
                    out.chunks.insert(*ha, Arc::clone(a));
                    ia.next();
                }
                (None, Some(&(hb, b))) => {
                    out.len += b.len();
                    out.chunks.insert(*hb, Arc::clone(b));
                    ib.next();
                }
                (None, None) => break,
            }
        }
        out
    }

    /// Materializes `self △ other` (symmetric difference).
    pub fn xor(&self, other: &PBitmap) -> PBitmap {
        let mut out = PBitmap::new();
        let mut ia = self.chunks.iter().peekable();
        let mut ib = other.chunks.iter().peekable();
        loop {
            match (ia.peek(), ib.peek()) {
                (Some(&(ha, a)), Some(&(hb, b))) => match ha.cmp(hb) {
                    std::cmp::Ordering::Less => {
                        out.len += a.len();
                        out.chunks.insert(*ha, Arc::clone(a));
                        ia.next();
                    }
                    std::cmp::Ordering::Greater => {
                        out.len += b.len();
                        out.chunks.insert(*hb, Arc::clone(b));
                        ib.next();
                    }
                    std::cmp::Ordering::Equal => {
                        if !Arc::ptr_eq(a, b) {
                            let c = &**a ^ &**b;
                            if !c.is_empty() {
                                out.len += c.len();
                                out.chunks.insert(*ha, Arc::new(c));
                            }
                        }
                        ia.next();
                        ib.next();
                    }
                },
                (Some(&(ha, a)), None) => {
                    out.len += a.len();
                    out.chunks.insert(*ha, Arc::clone(a));
                    ia.next();
                }
                (None, Some(&(hb, b))) => {
                    out.len += b.len();
                    out.chunks.insert(*hb, Arc::clone(b));
                    ib.next();
                }
                (None, None) => break,
            }
        }
        out
    }

    /// Materializes `self \ other` (`self AND NOT other`).
    pub fn andnot(&self, other: &PBitmap) -> PBitmap {
        let mut out = PBitmap::new();
        for (&hi, a) in self.chunks.iter() {
            match other.chunks.get(&hi) {
                None => {
                    out.len += a.len();
                    out.chunks.insert(hi, Arc::clone(a));
                }
                Some(b) if Arc::ptr_eq(a, b) => {}
                Some(b) => {
                    let c = &**a - &**b;
                    if !c.is_empty() {
                        out.len += c.len();
                        out.chunks.insert(hi, Arc::new(c));
                    }
                }
            }
        }
        out
    }

    /// The chunks in ascending key order: `(seq >> 16, the values seq & 0xFFFF)` (the index
    /// file's layout).
    pub fn chunks(&self) -> impl Iterator<Item = (u64, &RoaringBitmap)> + '_ {
        self.chunks.iter().map(|(hi, c)| (*hi, &**c))
    }

    /// Serializes chunk `hi` into roaring portable bytes, returning `(chunk_len, bytes)` if the
    /// chunk is present.
    pub fn chunk_bytes(&self, hi: u64) -> Option<(u64, Vec<u8>)> {
        let c = self.chunks.get(&hi)?;
        let mut buf = Vec::with_capacity(c.serialized_size());
        c.serialize_into(&mut buf)
            .expect("Vec<u8> write cannot fail");
        Some((c.len(), buf))
    }

    /// Inserts or replaces chunk `hi` from roaring portable bytes.
    ///
    /// # Errors
    ///
    /// Returns an error string if `bytes` is not a valid roaring container with values `< 2^16`.
    pub fn set_chunk_bytes(&mut self, hi: u64, bytes: &[u8]) -> std::result::Result<(), String> {
        let chunk = crate::validate_and_deserialize_roaring(bytes)
            .map_err(|reason| format!("invalid roaring chunk {hi}: {reason}"))?;
        if chunk.is_empty() {
            if let Some(old) = self.chunks.remove(&hi) {
                self.len -= old.len();
            }
            return Ok(());
        }
        if chunk.max().is_some_and(|m| m >= 1 << 16) {
            return Err(format!("roaring chunk {hi} has value >= 2^16"));
        }
        let new_len = chunk.len();
        if let Some(old) = self.chunks.insert(hi, Arc::new(chunk)) {
            self.len -= old.len();
        }
        self.len += new_len;
        Ok(())
    }

    /// The number of chunks.
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Appends a decoded chunk (used by the index file loader).
    ///
    /// # Panics
    ///
    /// If `key` is not above every chunk key, `chunk` is empty or holds a value `≥ 2^16`: the
    /// loader checks these (rule X7) before calling. The `≥ 2^16` check reads `max()`, which is
    /// only the chunk's maximum when it is one container of key 0: the loader checks that on
    /// the serialized bytes (X7, `file::one_container_of_key_zero`).
    pub fn push_chunk(&mut self, key: u64, chunk: RoaringBitmap) {
        assert!(
            self.chunks.range(key..).next().is_none(),
            "chunk keys ascending"
        );
        assert!(
            chunk.max().is_some_and(|m| m < 1 << 16),
            "a non-empty chunk below 2^16"
        );
        self.len += chunk.len();
        self.chunks.insert(key, Arc::new(chunk));
    }

    /// O(1) heap estimate for commit-section root accounting: each chunk holds one 16-bit
    /// container (array up to 4 096 entries × 2 B, bitset 8 KiB above).
    #[inline]
    pub(crate) fn approx_heap_bytes(&self) -> usize {
        let k = self.chunks.len();
        let headers = k * (16 + std::mem::size_of::<RoaringBitmap>() + 128);
        let stores = usize::try_from(self.len.saturating_mul(2))
            .unwrap_or(usize::MAX)
            .min(k.saturating_mul(8_192));
        self.chunks.approx_node_bytes() + headers + stores
    }

    /// Heap bytes (estimate, for `representation_bytes`): the chunk map's nodes, and per
    /// chunk its `Arc<RoaringBitmap>` allocation, its container vector (about 32 bytes per
    /// container slot, at least four slots as a vector grows) and its containers' stores
    /// (array stores by capacity, 2 bytes per slot; bitmap stores 8 KiB). O(chunks).
    pub fn heap_bytes(&self) -> usize {
        let chunk = |c: &RoaringBitmap| {
            let s = c.statistics();
            // roaring 0.10 reports array-store capacity × 4 bytes and bitmap stores in bits.
            let stores = s.n_bytes_array_containers / 2 + s.n_bytes_bitset_containers / 8;
            16 + std::mem::size_of::<RoaringBitmap>()
                + 32 * (s.n_containers as usize).max(4)
                + usize::try_from(stores).unwrap_or(usize::MAX)
        };
        self.chunks.node_bytes() + self.chunks.iter().map(|(_, c)| chunk(c)).sum::<usize>()
    }

    /// Nodes and containers copied on write so far by mutations of this bitmap and of the
    /// bitmaps it was cloned from (a mutation of an unshared bitmap copies nothing).
    pub fn copies(&self) -> CopyCounts {
        CopyCounts {
            nodes: self.chunks.copies(),
            containers: self.containers_copied,
        }
    }

    /// The chunks both bitmaps have, in key order: walks the one with fewer chunks and looks
    /// each up in the other.
    fn chunk_pairs<'a>(
        &'a self,
        other: &'a PBitmap,
    ) -> impl Iterator<Item = (u64, &'a Arc<RoaringBitmap>, &'a Arc<RoaringBitmap>)> + 'a {
        let (small, large) = if self.chunks.len() <= other.chunks.len() {
            (self, other)
        } else {
            (other, self)
        };
        small
            .chunks
            .iter()
            .filter_map(move |(hi, a)| large.chunks.get(hi).map(|b| (*hi, a, b)))
    }
}

impl fmt::Debug for PBitmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// [`Candidates`] prepared for many [`DenseCandidates::and_len`] calls (a facet
/// request's clean counts: one `E` against every value bitmap of a position). A sparse chunk
/// of `E` (an array container, at most [`DENSE_PROBE`] values) is also kept as its complement
/// in the chunk, `ē` (at least 61,440 values, so a bitmap container), and a value chunk `c` of
/// at most [`DENSE_PROBE`] values is counted as `|c| − |c ∩ ē|`: roaring's array-against-bitmap
/// count, one bit test per value of `c` in a loop over its array, instead of merging two arrays
/// (`|E| + |V|` steps per value: a small `E` against 200 values cost the demo's facets ~80 ms)
/// or a bit test per value through the bitmap's iterator (about four times the instructions).
/// At most [`DENSE_MAX_CHUNKS`] chunks are prepared (8 KiB each); the others count as
/// [`Candidates::and_len`] does.
pub struct DenseCandidates {
    chunks: std::collections::BTreeMap<u64, DenseChunk>,
}

/// A chunk of [`DenseCandidates`]: its values, and their complement in the chunk when the
/// chunk is sparse.
type DenseChunk = (RoaringBitmap, Option<RoaringBitmap>);

/// [`DenseCandidates`]: the largest chunk counted against a complement (roaring's array
/// container limit).
pub const DENSE_PROBE: u64 = 4096;

/// [`DenseCandidates`]: the most chunks of one set prepared (8 MiB).
pub const DENSE_MAX_CHUNKS: usize = 1024;

impl DenseCandidates {
    /// `set`, its sparse chunks also as their complements.
    pub fn new(set: &Candidates) -> Self {
        let mut dense_left = DENSE_MAX_CHUNKS;
        let chunks = set
            .chunks
            .iter()
            .map(|(hi, c)| {
                let complement = (c.len() <= DENSE_PROBE && dense_left > 0).then(|| {
                    dense_left -= 1;
                    let mut all = RoaringBitmap::new();
                    all.insert_range(0..=u32::from(u16::MAX));
                    all - c
                });
                (*hi, (c.clone(), complement))
            })
            .collect();
        Self { chunks }
    }

    /// `|b ∩ self|`, as [`Candidates::and_len`].
    pub fn and_len(&self, b: &PBitmap) -> u64 {
        let pair = |c: &RoaringBitmap, (e, complement): &DenseChunk| match complement {
            Some(not_e) if c.len() <= DENSE_PROBE => c.len() - c.intersection_len(not_e),
            _ => c.intersection_len(e),
        };
        if self.chunks.len() <= b.chunk_count() {
            self.chunks
                .iter()
                .filter_map(|(hi, e)| Some(pair(b.chunks.get(hi)?, e)))
                .sum()
        } else {
            b.chunks
                .iter()
                .filter_map(|(hi, c)| Some(pair(c, self.chunks.get(hi)?)))
                .sum()
        }
    }

    /// `|b ∩ self|` for a [`Candidates`] bitmap (decoded segment blocks, ADR-0083).
    pub fn and_len_candidates(&self, b: &Candidates) -> u64 {
        let pair = |c: &RoaringBitmap, (e, complement): &DenseChunk| match complement {
            Some(not_e) if c.len() <= DENSE_PROBE => c.len() - c.intersection_len(not_e),
            _ => c.intersection_len(e),
        };
        if self.chunks.len() <= b.chunks.len() {
            self.chunks
                .iter()
                .filter_map(|(hi, e)| Some(pair(b.chunks.get(hi)?, e)))
                .sum()
        } else {
            b.chunks
                .iter()
                .filter_map(|(hi, c)| Some(pair(c, self.chunks.get(hi)?)))
                .sum()
        }
    }
}

/// A transient set of row sequences (ADR-0032, "Filtered counts"), chunked like [`PBitmap`]
/// (chunk key `seq >> 16` → one `RoaringBitmap` of `seq & 0xFFFF`), owned by one read and never
/// published, so it needs no sharing: the unions and intersections of a facet request's
/// conditions, the set `X` of rows to recheck, and their differences. Invariant: no chunk is
/// empty.
#[derive(Clone, Default, PartialEq)]
pub struct Candidates {
    chunks: std::collections::BTreeMap<u64, RoaringBitmap>,
}

impl Candidates {
    /// The empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// The union of `bitmaps` (one condition's values, OR).
    pub fn or_of<'a>(bitmaps: impl IntoIterator<Item = &'a PBitmap>) -> Self {
        let mut out = Self::new();
        for b in bitmaps {
            for (hi, c) in b.chunks.iter() {
                *out.chunks.entry(*hi).or_default() |= &**c;
            }
        }
        out
    }

    /// The set of `ids` (a full-text match's document ids, row sequences below 2^32).
    ///
    /// Splits `ids` directly at Roaring 64k-container granularity (bulk copying raw Array,
    /// Bitmap, and Run containers with `key = 0`) instead of iterating individual document IDs.
    pub fn from_u32(ids: &RoaringBitmap) -> Self {
        use std::io::Read as _;

        const SERIAL_COOKIE_NO_RUN: u32 = 12346;
        const SERIAL_COOKIE_RUN: u16 = 12347;
        const NO_OFFSET_THRESHOLD: usize = 4;
        const ARRAY_LIMIT: usize = 4096;
        const BITMAP_BYTES: usize = 8192;

        let mut chunks: std::collections::BTreeMap<u64, RoaringBitmap> =
            std::collections::BTreeMap::new();
        let Some(max_id) = ids.max() else {
            return Self { chunks };
        };
        if max_id < 65_536 {
            chunks.insert(0, ids.clone());
            return Self { chunks };
        }

        // Fast path: serialize `ids` once (bulk memcpy per container on little-endian) and
        // re-wrap each container as a single-container RoaringBitmap with key 0 (`id & 0xFFFF`).
        let mut buf = Vec::with_capacity(ids.serialized_size());
        if ids.serialize_into(&mut buf).is_ok()
            && buf.len() >= 8
            && let Some(parsed) = (|| -> Option<std::collections::BTreeMap<u64, RoaringBitmap>> {
                let cookie = u32::from_le_bytes(buf[0..4].try_into().ok()?);
                let (size, has_offsets, has_runs, mut pos) = if cookie == SERIAL_COOKIE_NO_RUN {
                    let sz = u32::from_le_bytes(buf[4..8].try_into().ok()?) as usize;
                    (sz, true, false, 8usize)
                } else if (cookie as u16) == SERIAL_COOKIE_RUN {
                    let sz = ((cookie >> 16) + 1) as usize;
                    (sz, sz >= NO_OFFSET_THRESHOLD, true, 4usize)
                } else {
                    return None;
                };
                let run_bits = if has_runs {
                    let n = size.div_ceil(8);
                    let end = pos.checked_add(n)?;
                    let slice = buf.get(pos..end)?;
                    pos = end;
                    Some(slice)
                } else {
                    None
                };
                let desc_end = pos.checked_add(size.checked_mul(4)?)?;
                let desc = buf.get(pos..desc_end)?;
                pos = desc_end;
                if has_offsets {
                    pos = pos.checked_add(size.checked_mul(4)?)?;
                }
                let mut out = std::collections::BTreeMap::new();
                for i in 0..size {
                    let key_hi = u16::from_le_bytes(desc[i * 4..i * 4 + 2].try_into().ok()?);
                    let card_m1 = u16::from_le_bytes(desc[i * 4 + 2..i * 4 + 4].try_into().ok()?);
                    let is_run = run_bits.is_some_and(|rb| (rb[i / 8] & (1 << (i % 8))) != 0);
                    let payload_len = if is_run {
                        let n_runs =
                            u16::from_le_bytes(buf.get(pos..pos + 2)?.try_into().ok()?) as usize;
                        2 + n_runs * 4
                    } else if usize::from(card_m1) < ARRAY_LIMIT {
                        (usize::from(card_m1) + 1) * 2
                    } else {
                        BITMAP_BYTES
                    };
                    let payload = buf.get(pos..pos + payload_len)?;
                    pos += payload_len;
                    let chunk = if is_run {
                        // Single run container: cookie=12347 | (0 << 16), run_bitmap=[1], key=0,
                        // card_m1 (size < 4 => no offset table).
                        let mut hdr = [0u8; 9];
                        hdr[0..4].copy_from_slice(&u32::from(SERIAL_COOKIE_RUN).to_le_bytes());
                        hdr[4] = 1;
                        hdr[5..7].copy_from_slice(&0u16.to_le_bytes());
                        hdr[7..9].copy_from_slice(&card_m1.to_le_bytes());
                        RoaringBitmap::deserialize_unchecked_from(hdr.as_slice().chain(payload))
                            .ok()?
                    } else {
                        // Single non-run container: cookie=12346, size=1, key=0, card_m1, off=16.
                        let mut hdr = [0u8; 16];
                        hdr[0..4].copy_from_slice(&SERIAL_COOKIE_NO_RUN.to_le_bytes());
                        hdr[4..8].copy_from_slice(&1u32.to_le_bytes());
                        hdr[8..10].copy_from_slice(&0u16.to_le_bytes());
                        hdr[10..12].copy_from_slice(&card_m1.to_le_bytes());
                        hdr[12..16].copy_from_slice(&16u32.to_le_bytes());
                        RoaringBitmap::deserialize_unchecked_from(hdr.as_slice().chain(payload))
                            .ok()?
                    };
                    out.insert(u64::from(key_hi), chunk);
                }
                Some(out)
            })()
        {
            return Self { chunks: parsed };
        }

        // Fallback (never reached for valid RoaringBitmap).
        let min = ids.min().unwrap_or(0);
        for hi in (min >> 16)..=(max_id >> 16) {
            let base = hi << 16;
            let chunk: RoaringBitmap = ids
                .range(base..=base | 0xFFFF)
                .map(|id| id & 0xFFFF)
                .collect();
            if !chunk.is_empty() {
                chunks.insert(u64::from(hi), chunk);
            }
        }
        Self { chunks }
    }

    /// The set of `seqs`, ascending (an ordered index range's rows in `RowId` order): each chunk
    /// is built at once from its sorted values. A value out of order is inserted, not appended.
    pub fn from_sorted(seqs: impl IntoIterator<Item = u64>) -> Self {
        let mut out = Self::new();
        let mut hi_now = None;
        let mut los: Vec<u32> = Vec::new();
        let flush = |out: &mut Self, hi: Option<u64>, los: &mut Vec<u32>| {
            if let Some(hi) = hi
                && !los.is_empty()
            {
                let chunk = out.chunks.entry(hi).or_default();
                match sorted_to_roaring(los) {
                    Some(b) if chunk.is_empty() => *chunk = b,
                    _ => chunk.extend(los.iter().copied()),
                }
                los.clear();
            }
        };
        for seq in seqs {
            let (hi, lo) = split(seq);
            if hi_now != Some(hi) {
                flush(&mut out, hi_now, &mut los);
                hi_now = Some(hi);
            }
            los.push(lo);
        }
        flush(&mut out, hi_now, &mut los);
        out
    }

    /// The sequences below 2^32 as one `RoaringBitmap` (a full-text filter).
    pub fn to_u32(&self) -> RoaringBitmap {
        if self.chunks.len() == 1
            && let Some(c) = self.chunks.get(&0)
        {
            return c.clone();
        }
        let mut out = RoaringBitmap::new();
        for (hi, c) in self.chunks.range(..1 << 16) {
            let base = u32::try_from(*hi).expect("below 2^16") << 16;
            out.extend(c.iter().map(|lo| base | lo));
        }
        out
    }

    /// Adds `seq`; returns whether it was absent.
    pub fn insert(&mut self, seq: u64) -> bool {
        let (hi, lo) = split(seq);
        self.chunks.entry(hi).or_default().insert(lo)
    }

    /// Whether `seq` is present in this candidate set.
    pub fn contains(&self, seq: u64) -> bool {
        let (hi, lo) = split(seq);
        self.chunks.get(&hi).is_some_and(|c| c.contains(lo))
    }

    /// `self ∩ other`.
    pub fn and(&self, other: &Candidates) -> Self {
        let (small, large) = if self.chunks.len() <= other.chunks.len() {
            (self, other)
        } else {
            (other, self)
        };
        let chunks = small
            .chunks
            .iter()
            .filter_map(|(hi, a)| {
                let both = a & large.chunks.get(hi)?;
                (!both.is_empty()).then_some((*hi, both))
            })
            .collect();
        Self { chunks }
    }

    /// `self − other`.
    pub fn and_not(&self, other: &Candidates) -> Self {
        let chunks = self
            .chunks
            .iter()
            .filter_map(|(hi, a)| {
                let rest = match other.chunks.get(hi) {
                    Some(b) => a - b,
                    None => a.clone(),
                };
                (!rest.is_empty()).then_some((*hi, rest))
            })
            .collect();
        Self { chunks }
    }

    /// `self ∪ other`.
    pub fn or(&self, other: &Candidates) -> Self {
        let mut out = self.clone();
        for (hi, c) in &other.chunks {
            *out.chunks.entry(*hi).or_default() |= c;
        }
        out
    }

    /// The number of values.
    pub fn len(&self) -> u64 {
        self.chunks.values().map(RoaringBitmap::len).sum()
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// `|b ∩ self|` for a persistent bitmap (a value's clean count), without materializing
    /// the intersection; walks the side with fewer chunks.
    pub fn and_len(&self, b: &PBitmap) -> u64 {
        if self.chunks.len() <= b.chunk_count() {
            self.chunks
                .iter()
                .filter_map(|(hi, a)| Some(a.intersection_len(b.chunks.get(hi)?)))
                .sum()
        } else {
            b.chunks
                .iter()
                .filter_map(|(hi, c)| Some(c.intersection_len(self.chunks.get(hi)?)))
                .sum()
        }
    }

    /// `|other ∩ self|` for another [`Candidates`] bitmap without materializing the intersection.
    pub fn and_len_candidates(&self, other: &Candidates) -> u64 {
        if self.chunks.len() <= other.chunks.len() {
            self.chunks
                .iter()
                .filter_map(|(hi, a)| Some(a.intersection_len(other.chunks.get(hi)?)))
                .sum()
        } else {
            other
                .chunks
                .iter()
                .filter_map(|(hi, b)| Some(b.intersection_len(self.chunks.get(hi)?)))
                .sum()
        }
    }

    /// Copies a [`PBitmap`] into an owned [`Candidates`] set.
    pub fn from_pbitmap(b: &PBitmap) -> Self {
        let chunks = b
            .chunks
            .iter()
            .map(|(&hi, c)| (hi, (**c).clone()))
            .collect();
        Self { chunks }
    }

    /// In-place union: `self |= other`.
    pub fn or_assign(&mut self, other: &Candidates) {
        for (&hi, c) in &other.chunks {
            *self.chunks.entry(hi).or_default() |= c;
        }
    }

    /// In-place union from a [`PBitmap`]: `self |= other`.
    pub fn or_assign_pbitmap(&mut self, other: &PBitmap) {
        for (&hi, c) in other.chunks.iter() {
            *self.chunks.entry(hi).or_default() |= &**c;
        }
    }

    /// In-place difference: `self -= other`.
    pub fn and_not_assign(&mut self, other: &Candidates) {
        for (&hi, b) in &other.chunks {
            if let Some(a) = self.chunks.get_mut(&hi) {
                *a -= b;
                if a.is_empty() {
                    self.chunks.remove(&hi);
                }
            }
        }
    }

    /// In-place difference from a [`PBitmap`]: `self -= other`.
    pub fn and_not_assign_pbitmap(&mut self, other: &PBitmap) {
        for (&hi, b) in other.chunks.iter() {
            if let Some(a) = self.chunks.get_mut(&hi) {
                *a -= &**b;
                if a.is_empty() {
                    self.chunks.remove(&hi);
                }
            }
        }
    }

    /// Chunks in ascending key order: `(seq >> 16, values seq & 0xFFFF)` (never empty).
    pub fn chunks(&self) -> impl Iterator<Item = (u64, &RoaringBitmap)> + '_ {
        self.chunks.iter().map(|(&hi, c)| (hi, c))
    }

    /// Number of non-empty 16-bit chunks.
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Inserts a validated non-empty 16-bit chunk (`max < 2^16`).
    pub fn push_chunk(&mut self, hi: u64, chunk: RoaringBitmap) {
        debug_assert!(!chunk.is_empty());
        debug_assert!(chunk.max().is_some_and(|m| m < 1 << 16));
        self.chunks.insert(hi, chunk);
    }

    /// Estimated decoded heap bytes (for `BlockCache` charge accounting, ADR-0083).
    pub fn heap_bytes(&self) -> u64 {
        let mut total = (self.chunks.len() as u64) * 64;
        for c in self.chunks.values() {
            let s = c.statistics();
            let stores = s.n_bytes_array_containers / 2
                + s.n_bytes_bitset_containers / 8
                + s.n_bytes_run_containers;
            total += std::mem::size_of::<RoaringBitmap>() as u64
                + 32 * u64::from(s.n_containers).max(4)
                + stores;
        }
        total
    }

    /// The values in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.chunks
            .iter()
            .flat_map(|(&hi, c)| c.iter().map(move |lo| (hi << 16) | u64::from(lo)))
    }
}

impl fmt::Debug for Candidates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

#[cfg(all(test, not(loom)))]
impl PBitmap {
    /// Asserts the invariants: the chunk map's own, no empty chunk, values within a chunk
    /// `< 2^16`, and the cached `len` equal to the number of values.
    pub(crate) fn check_invariants(&self) {
        self.chunks.check_invariants();
        let mut count = 0;
        for (hi, c) in self.chunks.iter() {
            assert!(!c.is_empty(), "empty chunk {hi}");
            assert!(
                c.max().is_some_and(|m| m < 1 << 16),
                "chunk {hi} beyond 2^16"
            );
            count += c.len();
        }
        assert_eq!(count, self.len, "cached len");
    }

    /// Levels of the chunk map.
    pub(crate) fn height(&self) -> usize {
        self.chunks.height()
    }
}

/// Strictly ascending `los` as a bitmap (`None` if not strictly ascending). A dense set (more
/// values than a container's array, and at least one per 16 of its span) is built through its
/// bits, `span / 8` bytes, instead of one push per value.
fn sorted_to_roaring(los: &[u32]) -> Option<RoaringBitmap> {
    let (&first, &last) = (los.first()?, los.last()?);
    let base = first & !0xFFFF;
    let span = (last - base) as usize + 1;
    if los.len() > 4096 && los.len().saturating_mul(16) >= span {
        if !los.windows(2).all(|w| w[0] < w[1]) {
            return None;
        }
        let mut bytes = vec![0u8; span.div_ceil(8)];
        for &lo in los {
            let at = (lo - base) as usize;
            bytes[at / 8] |= 1 << (at % 8);
        }
        return Some(RoaringBitmap::from_lsb0_bytes(base, &bytes));
    }
    RoaringBitmap::from_sorted_iter(los.iter().copied()).ok()
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use roaring::RoaringTreemap;

    /// Values close to chunk boundaries (a few chunks, plus the top of the `u64` range), so
    /// chunks fill, empty and leave the map often.
    fn value() -> impl Strategy<Value = u64> {
        let bases = prop_oneof![
            Just(0u64),
            Just(1 << 16),
            Just(2 << 16),
            Just(5 << 16),
            Just(1 << 40),
            Just(u64::MAX - (1 << 16) + 1),
        ];
        (bases, -4i64..4).prop_map(|(base, off)| base.wrapping_add_signed(off))
    }

    #[derive(Clone, Debug)]
    enum Op {
        Insert(u64),
        Remove(u64),
    }

    fn ops() -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![value().prop_map(Op::Insert), value().prop_map(Op::Remove),],
            0..300,
        )
    }

    fn build(ops: &[Op]) -> (PBitmap, RoaringTreemap) {
        let mut b = PBitmap::new();
        let mut model = RoaringTreemap::new();
        for op in ops {
            match *op {
                Op::Insert(v) => assert_eq!(b.insert(v), model.insert(v)),
                Op::Remove(v) => assert_eq!(b.remove(v), model.remove(v)),
            }
            b.check_invariants();
            assert_eq!(b.len(), model.len());
        }
        (b, model)
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..rizzdb_seed::proptest_config() })]

        /// `PBitmap` equals `RoaringTreemap` on random operations around chunk boundaries;
        /// emptied chunks leave the map (`check_invariants`) and `len` stays exact.
        #[test]
        fn matches_roaring_treemap(ops in ops(), probes in prop::collection::vec(value(), 8)) {
            let (b, model) = build(&ops);
            prop_assert!(b.iter().eq(model.iter()));
            prop_assert_eq!(b.is_empty(), model.is_empty());
            for v in probes {
                prop_assert_eq!(b.contains(v), model.contains(v));
            }
        }

        /// `and_len` and `iter_and` equal the treemap intersection, also for bitmaps that
        /// share chunks.
        #[test]
        fn slow_intersections_match(a in ops(), b in ops(), share in any::<bool>()) {
            let (x, mx) = build(&a);
            let (mut y, mut my) = build(&b);
            if share {
                // A clone shares every chunk of `x`; mutate it on top.
                let base = x.clone();
                let mut mbase = mx.clone();
                for v in y.iter() {
                    mbase.insert(v);
                }
                y = base;
                for v in my.iter() {
                    y.insert(v);
                }
                my = mbase;
            }
            let want = &mx & &my;
            prop_assert_eq!(x.and_len(&y), want.len());
            prop_assert_eq!(y.and_len(&x), want.len());
            prop_assert!(x.iter_and(&y).eq(want.iter()));
            prop_assert!(y.iter_and(&x).eq(want.iter()));
        }
    }

    /// One insert into a shared bitmap clones exactly one container and the shared nodes of
    /// one path; the original is unchanged; a present value copies nothing.
    #[test]
    fn insert_into_shared_bitmap_clones_one_container() {
        let mut original = PBitmap::new();
        for chunk in 0..300u64 {
            for i in 0..10 {
                original.insert((chunk << 16) + i * 7);
            }
        }
        let height = u64::try_from(original.height()).expect("small");
        let mut copy = original.clone();
        let before = copy.copies();

        assert!(!copy.insert(150 << 16)); // present
        assert_eq!(copy.copies(), before);

        assert!(copy.insert((150 << 16) + 1));
        let after = copy.copies();
        assert_eq!(after.containers - before.containers, 1);
        assert!(after.nodes - before.nodes <= height);
        assert!(!original.contains((150 << 16) + 1));
        assert_eq!(original.len(), 3_000);
        assert_eq!(copy.len(), 3_001);

        // The same container again: now unshared.
        assert!(copy.insert((150 << 16) + 2));
        assert_eq!(copy.copies(), after);
        copy.check_invariants();
        original.check_invariants();
    }

    fn candidates(ops: &[Op]) -> (Candidates, std::collections::BTreeSet<u64>) {
        let mut c = Candidates::new();
        let mut model = std::collections::BTreeSet::new();
        for op in ops {
            if let Op::Insert(v) = *op {
                assert_eq!(c.insert(v), model.insert(v));
            }
        }
        (c, model)
    }

    /// No chunk of a `Candidates` is empty, and its values are its model's.
    /// `from_sorted` builds the same set for dense runs (through their bits: several
    /// containers, a partial first and last one, a whole 2^32 chunk's top), for sparse ones,
    /// and for values out of order or repeated (inserted).
    #[test]
    fn from_sorted_builds_dense_and_sparse_sets() {
        use std::collections::BTreeSet;
        let hi = 3u64 << 32;
        let cases: Vec<Vec<u64>> = vec![
            (0..300_000u64).filter(|v| v % 3 != 1).collect(),
            (70_000..200_000u64).step_by(7).map(|v| hi + v).collect(),
            ((1u64 << 32) - 9_000..(1u64 << 32) + 9_000).collect(),
            (0..50_000u64).step_by(40).collect(),
            vec![5, 9, 9, 3, 70_000, 70_001],
        ];
        for mut seqs in cases {
            if seqs.len() > 20_000 {
                // An out-of-order value inside a dense run.
                let mid = seqs.len() / 2;
                seqs.swap(mid, mid + 1);
            }
            let model: BTreeSet<u64> = seqs.iter().copied().collect();
            check_candidates(&Candidates::from_sorted(seqs.iter().copied()), &model);
            seqs.sort_unstable();
            seqs.dedup();
            check_candidates(&Candidates::from_sorted(seqs), &model);
        }
    }

    fn check_candidates(c: &Candidates, model: &std::collections::BTreeSet<u64>) {
        assert!(c.chunks.values().all(|b| !b.is_empty()), "an empty chunk");
        assert!(c.iter().eq(model.iter().copied()));
        assert_eq!(c.len(), model.len() as u64);
        assert_eq!(c.is_empty(), model.is_empty());
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, ..rizzdb_seed::proptest_config() })]

        /// `Candidates` equals `BTreeSet` for `or_of` (over persistent bitmaps, some sharing
        /// chunks), `and`, `and_not`, `or`, `len`, `contains`, `iter`, and `and_len` against a
        /// `PBitmap`, with values around chunk boundaries; no result holds an empty chunk.
        #[test]
        fn slow_candidates_match_btreeset(
            a in ops(),
            b in ops(),
            c in ops(),
            probes in prop::collection::vec(value(), 8),
        ) {
            use std::collections::BTreeSet;
            let (pa, ma) = build(&a);
            let (pb, mb) = build(&b);
            // A clone of `pa` with more values: shares chunks with it.
            let mut pab = pa.clone();
            for v in pb.iter() {
                pab.insert(v);
            }
            let set = |m: &RoaringTreemap| m.iter().collect::<BTreeSet<u64>>();
            let (sa, sb) = (set(&ma), set(&mb));
            let union: BTreeSet<u64> = sa.union(&sb).copied().collect();
            let or_of = Candidates::or_of([&pa, &pb, &pab]);
            check_candidates(&or_of, &union);
            check_candidates(&Candidates::or_of(std::iter::empty()), &BTreeSet::new());
            let (x, sx) = candidates(&c);
            check_candidates(&x, &sx);
            let y = Candidates::or_of([&pb]);
            check_candidates(&x.and(&y), &sx.intersection(&sb).copied().collect());
            check_candidates(&y.and(&x), &sx.intersection(&sb).copied().collect());
            check_candidates(&x.and_not(&y), &sx.difference(&sb).copied().collect());
            check_candidates(&y.and_not(&x), &sb.difference(&sx).copied().collect());
            check_candidates(&x.or(&y), &sx.union(&sb).copied().collect());
            // The dense form counts the same, and `from_sorted` builds the same set.
            let (dx, dor) = (DenseCandidates::new(&x), DenseCandidates::new(&or_of));
            check_candidates(&Candidates::from_sorted(sx.iter().copied()), &sx);
            for p in [&pa, &pb, &pab] {
                let want = p.iter().filter(|v| sx.contains(v)).count() as u64;
                prop_assert_eq!(x.and_len(p), want);
                prop_assert_eq!(dx.and_len(p), want);
                prop_assert_eq!(dor.and_len(p), or_of.and_len(p));
                let want = p.iter().filter(|v| union.contains(v)).count() as u64;
                prop_assert_eq!(or_of.and_len(p), want);
            }
            for v in probes {
                prop_assert_eq!(x.contains(v), sx.contains(&v));
                prop_assert_eq!(or_of.contains(v), union.contains(&v));
            }
        }
    }

    /// An intersection or difference that empties a chunk drops it, and a set over many chunks
    /// counts against a bitmap of few (both walk orders of `and_len`).
    #[test]
    fn candidates_drop_emptied_chunks() {
        let mut p = PBitmap::new();
        for v in [1, (1 << 16) + 5, (3 << 16) + 9] {
            p.insert(v);
        }
        let mut x = Candidates::new();
        for v in [2, (1 << 16) + 5, (2 << 16) + 1, (4 << 16) + 2] {
            x.insert(v);
        }
        let px = Candidates::or_of([&p]);
        assert_eq!(
            x.and(&px).chunks.len(),
            1,
            "only chunk 1 holds a common value"
        );
        assert!(x.and(&px).iter().eq([(1 << 16) + 5]));
        assert_eq!(x.and_not(&x).chunks.len(), 0);
        assert!(x.and_not(&x).is_empty());
        assert_eq!(x.and_len(&p), 1);
        assert_eq!(px.and_len(&p), 3);
        let mut many = Candidates::new();
        for chunk in 0..20u64 {
            many.insert(chunk << 16);
        }
        assert_eq!(many.and_len(&p), 0);
        many.insert(1);
        assert_eq!(many.and_len(&p), 1);
    }

    /// Removing the last value of a chunk removes the chunk; `len` stays exact.
    #[test]
    fn emptied_chunk_leaves_the_map() {
        let mut b = PBitmap::new();
        for v in [1, (1 << 16) + 5, (2 << 16) + 9] {
            b.insert(v);
        }
        assert_eq!(b.chunks.len(), 3);
        let shared = b.clone();
        assert!(b.remove((1 << 16) + 5));
        assert!(!b.remove((1 << 16) + 5));
        assert_eq!(b.chunks.len(), 2);
        assert_eq!(b.len(), 2);
        assert_eq!(b.copies().containers, 0);
        b.check_invariants();
        assert!(b.iter().eq([1, (2 << 16) + 9]));
        assert_eq!(shared.len(), 3);
        assert!(shared.contains((1 << 16) + 5));
    }

    #[test]
    fn set_algebra_matches_btreeset() {
        use std::collections::BTreeSet;
        let a_vals: Vec<u64> = vec![1, 2, 10, (1 << 16) + 3, (1 << 16) + 7, (3 << 16) + 1];
        let b_vals: Vec<u64> = vec![2, 3, 10, (1 << 16) + 7, (2 << 16) + 5, (3 << 16) + 1];
        let mut a = PBitmap::new();
        let mut b = PBitmap::new();
        for &v in &a_vals {
            a.insert(v);
        }
        for &v in &b_vals {
            b.insert(v);
        }
        let sa: BTreeSet<u64> = a_vals.into_iter().collect();
        let sb: BTreeSet<u64> = b_vals.into_iter().collect();

        let and = a.and(&b);
        let or = a.or(&b);
        let xor = a.xor(&b);
        let andnot = a.andnot(&b);
        and.check_invariants();
        or.check_invariants();
        xor.check_invariants();
        andnot.check_invariants();

        assert!(and.iter().eq(sa.intersection(&sb).copied()));
        assert!(or.iter().eq(sa.union(&sb).copied()));
        assert!(xor.iter().eq(sa.symmetric_difference(&sb).copied()));
        assert!(andnot.iter().eq(sa.difference(&sb).copied()));

        assert_eq!(a.and_len(&b), and.len());
        assert_eq!(a.or_len(&b), or.len());
        assert_eq!(a.xor_len(&b), xor.len());
        assert_eq!(a.andnot_len(&b), andnot.len());

        // Self-identities (shared Arc pointers).
        assert_eq!(a.and(&a), a);
        assert_eq!(a.or(&a), a);
        assert!(a.xor(&a).is_empty());
        assert!(a.andnot(&a).is_empty());
        assert_eq!(a.xor_len(&a), 0);
        assert_eq!(a.andnot_len(&a), 0);
    }

    /// Sparse and dense chunks on both sides (array and bitmap containers): the dense form
    /// counts like `Candidates::and_len`.
    #[test]
    fn dense_candidates_count_sparse_and_dense_chunks() {
        let e = Candidates::from_sorted(
            (0..3_000u64)
                .map(|i| i * 7)
                .chain((1 << 16..(1 << 16) + 20_000).step_by(2))
                .chain((3 << 16..(3 << 16) + 100).map(|i| i * 3)),
        );
        let dense = DenseCandidates::new(&e);
        for step in [1u64, 2, 5, 13, 40] {
            let mut b = PBitmap::new();
            for v in (0..(4 << 16)).step_by(usize::try_from(step).unwrap()) {
                b.insert(v);
            }
            let want = b.iter().filter(|v| e.contains(*v)).count() as u64;
            assert_eq!(e.and_len(&b), want);
            assert_eq!(dense.and_len(&b), want, "step {step}");
        }
    }

    #[test]
    fn candidates_from_u32_handles_array_bitmap_and_run_containers() {
        // Empty
        assert!(Candidates::from_u32(&RoaringBitmap::new()).is_empty());

        // Single container (hi == 0)
        let single: RoaringBitmap = [1u32, 42, 65_535].into_iter().collect();
        let c_single = Candidates::from_u32(&single);
        assert!(c_single.iter().eq(single.iter().map(u64::from)));

        // Multi-container mixing Array (hi=0), Bitmap (hi=1), Run (hi=2), and sparse Array (hi=5).
        let mut mixed = RoaringBitmap::new();
        for x in (0..500u32).step_by(3) {
            mixed.insert(x);
        }
        for x in ((1 << 16)..((1 << 16) + 25_000)).step_by(2) {
            mixed.insert(x);
        }
        mixed.insert_range((2 << 16) + 100..=(2 << 16) + 20_000);
        mixed.insert((5 << 16) + 777);
        mixed.insert((5 << 16) + 65_535);

        let c_unopt = Candidates::from_u32(&mixed);
        assert_eq!(c_unopt.len(), mixed.len());
        assert!(c_unopt.iter().eq(mixed.iter().map(u64::from)));

        let mut small_range = RoaringBitmap::new();
        small_range.insert_range(10..=5_000);
        small_range.insert_range((2 << 16) + 50..=(2 << 16) + 9_000);
        let c_small = Candidates::from_u32(&small_range);
        assert_eq!(c_small.len(), small_range.len());
        assert!(c_small.iter().eq(small_range.iter().map(u64::from)));
    }
}
