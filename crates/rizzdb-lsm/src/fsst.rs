//! Random-access Fast Static Symbol Table (FSST) string compression for column-primary chunks
//! (docs/internals/storage-and-wal.md).
//!
//! Implements Boncz, Leis & Neumann's FSST string compression: a chunk trains a compact table
//! of up to 255 byte symbols of length
//! 1–8 bytes. Each compressed value is a sequence of 1-byte symbol codes (`0..n_syms`), with
//! `0xFF` escaping one literal byte. Individual values decompress independently in O(output len)
//! without touching surrounding values.

use rizzdb_core::FxMap;

/// Escape code: the immediately following byte is emitted verbatim.
pub(crate) const FSST_ESC: u8 = 255;

/// Maximum number of symbols in a table (`0..=254`; `255` is reserved for [`FSST_ESC`]).
const MAX_SYMS: usize = 255;

/// Maximum byte length of a single symbol.
const MAX_SYM_LEN: usize = 8;

/// Pseudo-symbol code offset: codes `0..256` represent escaped single bytes during training;
/// codes `256..256 + n_syms` represent real table entries.
const CODE_BASE: u16 = 256;

/// Total symbol slots during training (`256` pseudo + `255` real, rounded to `512`).
const CODE_MAX: usize = 512;

/// Number of buckets in the 3-byte prefix hash table for symbols of length `3..=8`.
const HASH_SIZE: usize = 1024;
const HASH_MASK: usize = HASH_SIZE - 1;

/// Deterministic sample byte budget for training a chunk's symbol table.
const SAMPLE_TARGET_BYTES: usize = 32 * 1024;

/// A single FSST symbol of `1..=8` bytes, stored little-endian in `bytes[..len]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sym {
    bytes: [u8; MAX_SYM_LEN],
    len: u8,
}

impl Sym {
    fn from_byte(b: u8) -> Self {
        let mut bytes = [0u8; MAX_SYM_LEN];
        bytes[0] = b;
        Self { bytes, len: 1 }
    }

    fn from_word(word: u64, len: u8) -> Self {
        let mut bytes = word.to_le_bytes();
        for b in bytes.iter_mut().skip(usize::from(len)) {
            *b = 0;
        }
        Self { bytes, len }
    }

    #[inline]
    fn word(self) -> u64 {
        u64::from_le_bytes(self.bytes)
    }

    #[inline]
    fn first(self) -> u8 {
        self.bytes[0]
    }

    #[inline]
    fn first2(self) -> u16 {
        u16::from_le_bytes([self.bytes[0], self.bytes[1]])
    }

    #[inline]
    fn prefix3(self) -> u32 {
        u32::from(self.bytes[0])
            | (u32::from(self.bytes[1]) << 8)
            | (u32::from(self.bytes[2]) << 16)
    }

    fn concat(a: Self, b: Self) -> Self {
        let len = (usize::from(a.len) + usize::from(b.len)).min(MAX_SYM_LEN);
        let mut bytes = a.bytes;
        let a_len = usize::from(a.len);
        let copy = len - a_len;
        bytes[a_len..a_len + copy].copy_from_slice(&b.bytes[..copy]);
        Self {
            bytes,
            len: len as u8,
        }
    }
}

#[inline]
fn fsst_hash(prefix3: u32) -> usize {
    let x = u64::from(prefix3).wrapping_mul(2_971_215_073);
    ((x ^ (x >> 15)) as usize) & HASH_MASK
}

#[inline]
fn sample_hash(v: usize) -> usize {
    let x = (v as u64).wrapping_mul(2_971_215_073);
    ((x ^ (x >> 15)) as usize) & 127
}

#[inline]
fn mask_for_len(len: u8) -> u64 {
    if len >= 8 {
        u64::MAX
    } else {
        (1u64 << (usize::from(len) * 8)) - 1
    }
}

#[inline]
fn load_prefix_u64(s: &[u8]) -> u64 {
    if s.len() >= 8 {
        u64::from_le_bytes(s[..8].try_into().expect("8 bytes"))
    } else {
        let mut buf = [0u8; 8];
        buf[..s.len()].copy_from_slice(s);
        u64::from_le_bytes(buf)
    }
}

/// Read-only FSST decompression table, parsed from a column chunk header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsstTable {
    n_syms: usize,
    lens: [u8; MAX_SYMS],
    syms: [[u8; MAX_SYM_LEN]; MAX_SYMS],
}

impl FsstTable {
    /// Number of symbols in this table (`1..=255`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.n_syms
    }

    /// Always false for a valid parsed table (`n_syms >= 1`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.n_syms == 0
    }

    /// Serializes the table in compact wire form: `n_syms u8 | lens[n_syms] | sym_bytes`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        debug_assert!((1..=MAX_SYMS).contains(&self.n_syms));
        out.push(self.n_syms as u8);
        out.extend_from_slice(&self.lens[..self.n_syms]);
        for i in 0..self.n_syms {
            let l = usize::from(self.lens[i]);
            out.extend_from_slice(&self.syms[i][..l]);
        }
    }

    /// Parses a serialized table from `b` starting at `*at` (structural bounds checked; G9).
    ///
    /// # Errors
    ///
    /// Returns a G9 rule error if the table is truncated, empty, or contains an invalid symbol
    /// length outside `1..=8`.
    pub fn parse(b: &[u8], at: &mut usize, what: &'static str) -> Result<Self, FsstDecodeError> {
        let n_syms = usize::from(*b.get(*at).ok_or(FsstDecodeError::TableTruncated(what))?);
        if n_syms == 0 {
            return Err(FsstDecodeError::EmptyTable(what));
        }
        let lens_start = *at + 1;
        let lens_end = lens_start + n_syms;
        let lens_slice = b
            .get(lens_start..lens_end)
            .ok_or(FsstDecodeError::LengthsTruncated(what))?;
        let mut total_bytes = 0usize;
        let mut lens = [0u8; MAX_SYMS];
        for (i, &l) in lens_slice.iter().enumerate() {
            if l == 0 || usize::from(l) > MAX_SYM_LEN {
                return Err(FsstDecodeError::InvalidSymbolLength { what, len: l });
            }
            lens[i] = l;
            total_bytes += usize::from(l);
        }
        let bytes_start = lens_end;
        let bytes_end = bytes_start
            .checked_add(total_bytes)
            .ok_or(FsstDecodeError::SymbolBytesOverflow(what))?;
        let raw = b
            .get(bytes_start..bytes_end)
            .ok_or(FsstDecodeError::SymbolBytesTruncated(what))?;
        let mut syms = [[0u8; MAX_SYM_LEN]; MAX_SYMS];
        let mut off = 0usize;
        for i in 0..n_syms {
            let l = usize::from(lens[i]);
            syms[i][..l].copy_from_slice(&raw[off..off + l]);
            off += l;
        }
        *at = bytes_end;
        Ok(Self { n_syms, lens, syms })
    }

    /// Decompresses a single FSST-encoded value into `scratch` without exceeding `max_bytes`,
    /// capping `scratch` allocation before decompression begins.
    ///
    /// When `src.len() * 8 + 8 <= max_bytes + 8`, runs the branch-free 8-byte store fast path;
    /// otherwise bounds every symbol write against `max_bytes` so crafted payloads cannot
    /// pre-allocate `src.len() * 8` bytes past the budget.
    ///
    /// # Errors
    ///
    /// Returns [`FsstDecodeError::ExceedsBudget`] if the output would exceed `max_bytes`, or
    /// [`FsstDecodeError::DanglingEscape`] / [`FsstDecodeError::CodeOutOfRange`] on corrupt input.
    #[inline]
    pub fn decompress_bounded<'a>(
        &self,
        src: &[u8],
        scratch: &'a mut Vec<u8>,
        max_bytes: usize,
    ) -> Result<&'a [u8], FsstDecodeError> {
        // Every escape pair emits 1 byte and every non-escape byte emits 1..=8 bytes, so
        // `src.len() / 2` is a strict lower bound on output length.
        let min_out = src.len() / 2;
        if min_out > max_bytes {
            return Err(FsstDecodeError::ExceedsBudget(min_out));
        }
        let max_possible = src.len().saturating_mul(MAX_SYM_LEN);
        if max_possible <= max_bytes {
            let need = max_possible.saturating_add(MAX_SYM_LEN);
            if scratch.len() < need {
                // alloc-bounded: max_possible <= max_bytes (caller budget) + MAX_SYM_LEN
                scratch.resize(need, 0);
            }
            let dst = scratch.as_mut_slice();
            let n = src.len();
            let n_syms = self.n_syms;
            let mut pos = 0usize;
            let mut i = 0usize;
            while i < n {
                let c = src[i];
                i += 1;
                if c == FSST_ESC {
                    let Some(&lit) = src.get(i) else {
                        return Err(FsstDecodeError::DanglingEscape);
                    };
                    i += 1;
                    dst[pos] = lit;
                    pos += 1;
                } else {
                    let idx = usize::from(c);
                    if idx >= n_syms {
                        return Err(FsstDecodeError::CodeOutOfRange { code: c, n_syms });
                    }
                    dst[pos..pos + MAX_SYM_LEN].copy_from_slice(&self.syms[idx]);
                    pos += usize::from(self.lens[idx]);
                }
            }
            return Ok(&scratch[..pos]);
        }

        // Slow bounded path: `src.len() * 8 > max_bytes`, so cap `scratch` to `max_bytes + 8`
        // and check every symbol against `max_bytes` before writing.
        let cap = max_bytes.saturating_add(MAX_SYM_LEN);
        if scratch.len() < cap {
            // alloc-bounded: capped to caller max_bytes + MAX_SYM_LEN
            scratch.resize(cap, 0);
        }
        let dst = scratch.as_mut_slice();
        let n = src.len();
        let n_syms = self.n_syms;
        let mut pos = 0usize;
        let mut i = 0usize;
        while i < n {
            let c = src[i];
            i += 1;
            if c == FSST_ESC {
                let Some(&lit) = src.get(i) else {
                    return Err(FsstDecodeError::DanglingEscape);
                };
                i += 1;
                let next = pos.saturating_add(1);
                if next > max_bytes {
                    return Err(FsstDecodeError::ExceedsBudget(next));
                }
                dst[pos] = lit;
                pos = next;
            } else {
                let idx = usize::from(c);
                if idx >= n_syms {
                    return Err(FsstDecodeError::CodeOutOfRange { code: c, n_syms });
                }
                let sym_len = usize::from(self.lens[idx]);
                let next = pos.saturating_add(sym_len);
                if next > max_bytes {
                    return Err(FsstDecodeError::ExceedsBudget(next));
                }
                dst[pos..pos + MAX_SYM_LEN].copy_from_slice(&self.syms[idx]);
                pos = next;
            }
        }
        Ok(&scratch[..pos])
    }

    /// Decompresses a single FSST-encoded value into `scratch` bounded by
    /// `MAX_DECOMPRESSED_BYTES` and returns the decompressed byte slice.
    ///
    /// # Errors
    ///
    /// Returns a G9 rule error on a dangling escape byte, an out-of-range symbol code, or if the
    /// output exceeds `MAX_DECOMPRESSED_BYTES`.
    #[inline]
    pub fn decompress_slice<'a>(
        &self,
        src: &[u8],
        scratch: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], FsstDecodeError> {
        self.decompress_bounded(src, scratch, crate::lz4::MAX_DECOMPRESSED_BYTES)
    }

    /// Decompresses a single FSST-encoded value into `out` (replacing its contents), bounded by
    /// `MAX_DECOMPRESSED_BYTES`.
    ///
    /// # Errors
    ///
    /// Returns a G9 rule error on a dangling escape byte, an out-of-range symbol code, or if the
    /// output exceeds `MAX_DECOMPRESSED_BYTES`.
    #[inline]
    pub fn decompress_into(&self, src: &[u8], out: &mut Vec<u8>) -> Result<(), FsstDecodeError> {
        let len = self.decompress_slice(src, out)?.len();
        out.truncate(len);
        Ok(())
    }
}

/// Zero-allocation `Copy` error returned by [`FsstTable`] parsing and decompression (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsstDecodeError {
    /// Table header truncated before `n_syms`.
    TableTruncated(&'static str),
    /// Table has zero symbols.
    EmptyTable(&'static str),
    /// Symbol lengths array truncated.
    LengthsTruncated(&'static str),
    /// Symbol length outside `1..=8`.
    InvalidSymbolLength {
        /// Context label for the FSST table.
        what: &'static str,
        /// Observed invalid symbol length.
        len: u8,
    },
    /// Total symbol byte length overflowed `usize`.
    SymbolBytesOverflow(&'static str),
    /// Raw symbol bytes truncated.
    SymbolBytesTruncated(&'static str),
    /// Trailing `0xFF` escape with no literal byte following it.
    DanglingEscape,
    /// Symbol code `>= n_syms`.
    CodeOutOfRange {
        /// Observed code byte.
        code: u8,
        /// Number of symbols in the table.
        n_syms: usize,
    },
    /// Output would require at least the reported byte count, exceeding the caller's budget.
    ExceedsBudget(usize),
}

impl std::fmt::Display for FsstDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::TableTruncated(what) => write!(f, "G9: {what}: FSST table truncated"),
            Self::EmptyTable(what) => write!(f, "G9: {what}: empty FSST table"),
            Self::LengthsTruncated(what) => write!(f, "G9: {what}: FSST lengths truncated"),
            Self::InvalidSymbolLength { what, len } => {
                write!(f, "G9: {what}: FSST symbol length {len}")
            }
            Self::SymbolBytesOverflow(what) => {
                write!(f, "G9: {what}: FSST symbol bytes overflow")
            }
            Self::SymbolBytesTruncated(what) => {
                write!(f, "G9: {what}: FSST symbol bytes truncated")
            }
            Self::DanglingEscape => f.write_str("G9: FSST dangling escape"),
            Self::CodeOutOfRange { code, n_syms } => {
                write!(f, "G9: FSST code {code} >= {n_syms}")
            }
            Self::ExceedsBudget(n) => write!(
                f,
                "G9: FSST decompressed bytes {n} exceed MAX_DECOMPRESSED_BYTES {}",
                crate::lz4::MAX_DECOMPRESSED_BYTES
            ),
        }
    }
}

impl std::error::Error for FsstDecodeError {}

/// One bucket in the 3..8-byte prefix lookup table.
#[derive(Clone, Copy, Debug)]
struct HashSlot {
    word: u64,
    mask: u64,
    code: u16,
    len: u8,
}

impl HashSlot {
    const EMPTY: Self = Self {
        word: 0,
        mask: 0,
        code: 0,
        len: 0,
    };
}

/// Working lookup table used both during iterative training and final compression.
#[derive(Clone)]
struct WorkingTable {
    symbols: Vec<Sym>,
    n_syms: usize,
    byte_codes: [u16; 256],
    short_codes: Vec<u16>,
    hash_tab: Vec<HashSlot>,
}

impl WorkingTable {
    fn new() -> Self {
        let mut symbols = Vec::with_capacity(CODE_MAX);
        for b in 0..=255u8 {
            symbols.push(Sym::from_byte(b));
        }
        symbols.resize(CODE_MAX, Sym::default());
        let mut byte_codes = [0u16; 256];
        for (i, slot) in byte_codes.iter_mut().enumerate() {
            *slot = i as u16;
        }
        Self {
            symbols,
            n_syms: 0,
            byte_codes,
            short_codes: vec![u16::MAX; 65_536],
            hash_tab: vec![HashSlot::EMPTY; HASH_SIZE],
        }
    }

    fn clear(&mut self) {
        for idx in 0..self.n_syms {
            let s = self.symbols[usize::from(CODE_BASE) + idx];
            match s.len {
                1 => {
                    let b = s.first();
                    self.byte_codes[usize::from(b)] = u16::from(b);
                }
                2 => {
                    self.short_codes[usize::from(s.first2())] = u16::MAX;
                }
                3..=8 => {
                    let h = fsst_hash(s.prefix3());
                    self.hash_tab[h] = HashSlot::EMPTY;
                }
                _ => {}
            }
        }
        self.n_syms = 0;
    }

    fn add(&mut self, s: Sym) -> bool {
        if self.n_syms >= MAX_SYMS || s.len == 0 || usize::from(s.len) > MAX_SYM_LEN {
            return false;
        }
        let code = CODE_BASE + self.n_syms as u16;
        match s.len {
            1 => {
                let b = usize::from(s.first());
                if self.byte_codes[b] >= CODE_BASE {
                    return false;
                }
                self.byte_codes[b] = code;
            }
            2 => {
                let k = usize::from(s.first2());
                if self.short_codes[k] != u16::MAX {
                    return false;
                }
                self.short_codes[k] = code;
            }
            3..=8 => {
                let h = fsst_hash(s.prefix3());
                if self.hash_tab[h].len != 0 {
                    return false;
                }
                let mask = mask_for_len(s.len);
                self.hash_tab[h] = HashSlot {
                    word: s.word() & mask,
                    mask,
                    code,
                    len: s.len,
                };
            }
            _ => return false,
        }
        self.symbols[usize::from(code)] = s;
        self.n_syms += 1;
        true
    }

    #[inline]
    fn find_longest(&self, slice: &[u8]) -> (u16, usize) {
        let rem = slice.len();
        if rem >= 3 {
            let prefix3 =
                u32::from(slice[0]) | (u32::from(slice[1]) << 8) | (u32::from(slice[2]) << 16);
            let slot = self.hash_tab[fsst_hash(prefix3)];
            if slot.len != 0 && usize::from(slot.len) <= rem {
                let w = load_prefix_u64(slice) & slot.mask;
                if w == slot.word {
                    return (slot.code, usize::from(slot.len));
                }
            }
        }
        if rem >= 2 {
            let k = u16::from_le_bytes([slice[0], slice[1]]);
            let c = self.short_codes[usize::from(k)];
            if c != u16::MAX {
                return (c, 2);
            }
        }
        (self.byte_codes[usize::from(slice[0])], 1)
    }

    fn to_decoder(&self) -> FsstTable {
        let mut lens = [0u8; MAX_SYMS];
        let mut syms = [[0u8; MAX_SYM_LEN]; MAX_SYMS];
        for i in 0..self.n_syms {
            let s = self.symbols[usize::from(CODE_BASE) + i];
            lens[i] = s.len;
            syms[i] = s.bytes;
        }
        FsstTable {
            n_syms: self.n_syms,
            lens,
            syms,
        }
    }
}

/// Trained FSST encoder holding both the lookup tables and the corresponding [`FsstTable`].
pub struct FsstEncoder {
    working: WorkingTable,
    decoder: FsstTable,
}

impl FsstEncoder {
    /// Deterministically trains a symbol table on `strings` (sampling up to 32 KiB).
    /// Returns `None` if all inputs are empty or no useful symbol was found.
    #[must_use]
    pub fn train(strings: &[&[u8]]) -> Option<Self> {
        let sample = select_sample(strings);
        if sample.is_empty() {
            return None;
        }

        let mut st = WorkingTable::new();
        let mut best_table = WorkingTable::new();
        let mut best_gain = i64::MIN;
        let mut best_count1 = [0u32; CODE_MAX];

        let mut count1 = [0u32; CODE_MAX];
        let mut count2 = vec![0u32; CODE_MAX * CODE_MAX];
        let mut touched_rows: Vec<usize> = Vec::with_capacity(CODE_MAX);

        for &sample_frac in &[8usize, 38, 68, 98, 128] {
            // Reset only rows touched in the previous round.
            for &r in &touched_rows {
                let row = &mut count2[r * CODE_MAX..(r + 1) * CODE_MAX];
                row.fill(0);
            }
            touched_rows.clear();
            count1.fill(0);

            let mut gain: i64 = 0;
            for (idx, &s) in sample.iter().enumerate() {
                if sample_frac < 128
                    && sample_hash(idx.wrapping_add(1).wrapping_mul(sample_frac)) >= sample_frac
                {
                    continue;
                }
                if s.is_empty() {
                    continue;
                }
                let mut pos = 0usize;
                let (mut code1, mut len1) = st.find_longest(&s[pos..]);
                let mut start1 = pos;
                pos += len1;
                gain += (len1 as i64) - (1 + i64::from(code1 < CODE_BASE));

                loop {
                    let c1 = usize::from(code1);
                    if count1[c1] == 0 {
                        touched_rows.push(c1);
                    }
                    count1[c1] += 1;
                    if len1 != 1 {
                        let b = usize::from(s[start1]);
                        if count1[b] == 0 {
                            touched_rows.push(b);
                        }
                        count1[b] += 1;
                    }
                    if pos == s.len() {
                        break;
                    }
                    let start2 = pos;
                    let (code2, len2) = st.find_longest(&s[pos..]);
                    pos += len2;
                    gain += (len2 as i64) - (1 + i64::from(code2 < CODE_BASE));

                    if sample_frac < 128 {
                        let row = c1 * CODE_MAX;
                        count2[row + usize::from(code2)] += 1;
                        if len2 > 1 {
                            count2[row + usize::from(s[start2])] += 1;
                        }
                    }
                    code1 = code2;
                    len1 = len2;
                    start1 = start2;
                }
            }

            if gain >= best_gain {
                best_gain = gain;
                best_table = st.clone();
                best_count1 = count1;
            }
            if sample_frac >= 128 {
                break;
            }
            make_table(&mut st, &count1, &count2, &touched_rows, sample_frac, true);
        }

        // Final pruning pass on the best table using its single-symbol counts.
        let best_touched: Vec<usize> = (0..usize::from(CODE_BASE) + best_table.n_syms)
            .filter(|&i| best_count1[i] > 0)
            .collect();
        make_table(
            &mut best_table,
            &best_count1,
            &count2,
            &best_touched,
            128,
            false,
        );

        if best_table.n_syms == 0 {
            return None;
        }
        let decoder = best_table.to_decoder();
        Some(Self {
            working: best_table,
            decoder,
        })
    }

    /// The read-only decoding table matching this encoder.
    #[must_use]
    pub fn table(&self) -> &FsstTable {
        &self.decoder
    }

    /// Compresses a single byte slice, appending the compressed bytes to `out`.
    #[inline]
    pub fn compress_one(&self, input: &[u8], out: &mut Vec<u8>) {
        let mut pos = 0usize;
        let n = input.len();
        while pos < n {
            let (code, len) = self.working.find_longest(&input[pos..]);
            if code >= CODE_BASE {
                out.push((code - CODE_BASE) as u8);
            } else {
                out.push(FSST_ESC);
                out.push(code as u8);
            }
            pos += len;
        }
    }
}

/// Deterministically selects up to [`SAMPLE_TARGET_BYTES`] of non-empty slices from `strings`.
fn select_sample<'a>(strings: &[&'a [u8]]) -> Vec<&'a [u8]> {
    let total: usize = strings.iter().map(|s| s.len()).sum();
    if total == 0 {
        return Vec::new();
    }
    if total <= SAMPLE_TARGET_BYTES {
        return strings.iter().copied().filter(|s| !s.is_empty()).collect();
    }
    let avg = (total / strings.len().max(1)).max(1);
    let want = (SAMPLE_TARGET_BYTES / avg).max(1);
    let step = (strings.len() / want).max(1);
    let mut sample = Vec::with_capacity(want.min(strings.len()));
    let mut acc = 0usize;
    let mut i = 0usize;
    while i < strings.len() && acc < SAMPLE_TARGET_BYTES {
        let s = strings[i];
        if !s.is_empty() {
            let take = s.len().min(512);
            sample.push(&s[..take]);
            acc += take;
        }
        i += step;
    }
    sample
}

/// Rebuilds `st` from counted single-symbol and pair frequencies (FSST gain heuristic).
fn make_table(
    st: &mut WorkingTable,
    count1: &[u32; CODE_MAX],
    count2: &[u32],
    touched_rows: &[usize],
    sample_frac: usize,
    combine_pairs: bool,
) {
    let min_cnt = ((5 * sample_frac) / 128) as u32;
    let limit = usize::from(CODE_BASE) + st.n_syms;
    let mut cands: FxMap<(u64, u8), u64> = FxMap::with_capacity(1024);

    let mut add_cand = |s: Sym, weighted_count: u64| {
        let gain = weighted_count.saturating_mul(u64::from(s.len));
        *cands.entry((s.word(), s.len)).or_insert(0) += gain;
    };

    for &pos1 in touched_rows {
        if pos1 >= limit {
            continue;
        }
        let cnt1 = count1[pos1];
        if cnt1 == 0 {
            continue;
        }
        let s1 = st.symbols[pos1];
        // Promoting single-byte symbols (×8) reduces escapes, matching the FSST heuristic.
        if cnt1 >= min_cnt {
            let weight = if s1.len == 1 { 8 } else { 1 };
            add_cand(s1, u64::from(cnt1) * weight);
        }
        if !combine_pairs || usize::from(s1.len) >= MAX_SYM_LEN {
            continue;
        }
        let row = &count2[pos1 * CODE_MAX..pos1 * CODE_MAX + limit];
        for (pos2, &cnt2) in row.iter().enumerate() {
            if cnt2 < min_cnt || cnt2 == 0 {
                continue;
            }
            let s2 = st.symbols[pos2];
            let s3 = Sym::concat(s1, s2);
            add_cand(s3, u64::from(cnt2));
        }
    }

    let mut ranked: Vec<(u64, u64, u8)> = cands
        .into_iter()
        .map(|((word, len), gain)| (gain, word, len))
        .collect();
    // Deterministic descending order by gain, then shorter/smaller word tie-break.
    ranked.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.1.cmp(&b.1))
    });

    st.clear();
    for (_, word, len) in ranked {
        if st.n_syms >= MAX_SYMS {
            break;
        }
        let _ = st.add(Sym::from_word(word, len));
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn json_payloads_compress_strongly_and_round_trip() {
        let owned: Vec<String> = (0..2_000)
            .map(|i| {
                format!(
                    r#"{{"event":"checkout","region":"eu-central","sku":"SKU-{:05}","detail":"item_{:04}","note":"standard fulfillment payload"}}"#,
                    i % 500,
                    i % 300
                )
            })
            .collect();
        let slices: Vec<&[u8]> = owned.iter().map(String::as_bytes).collect();
        let enc = FsstEncoder::train(&slices).expect("non-empty table");
        let mut table_bytes = Vec::new();
        enc.table().encode(&mut table_bytes);
        let mut at = 0;
        let parsed = FsstTable::parse(&table_bytes, &mut at, "test").unwrap();
        assert_eq!(at, table_bytes.len());
        assert_eq!(&parsed, enc.table());

        let mut raw_total = 0usize;
        let mut comp_total = table_bytes.len();
        let mut comp = Vec::new();
        let mut dec = Vec::new();
        for s in &slices {
            comp.clear();
            enc.compress_one(s, &mut comp);
            raw_total += s.len();
            comp_total += comp.len();
            parsed.decompress_into(&comp, &mut dec).unwrap();
            assert_eq!(dec.as_slice(), *s);
        }
        let ratio = raw_total as f64 / comp_total as f64;
        assert!(
            ratio > 3.5,
            "expected > 3.5x compression on structured JSON, got {ratio:.2}x ({raw_total} -> {comp_total})"
        );
    }

    #[test]
    fn corrupt_tables_and_codes_are_rejected_without_panic() {
        let mut at = 0;
        assert!(FsstTable::parse(&[], &mut at, "empty").is_err());
        assert!(FsstTable::parse(&[0], &mut at, "zero").is_err());
        assert!(FsstTable::parse(&[1, 0, b'a'], &mut at, "len0").is_err());
        assert!(FsstTable::parse(&[1, 9, 1, 2, 3, 4, 5, 6, 7, 8, 9], &mut at, "len9").is_err());
        assert!(FsstTable::parse(&[1, 3, b'a', b'b'], &mut at, "trunc").is_err());

        let mut at = 0;
        let t = FsstTable::parse(&[1, 2, b'h', b'i'], &mut at, "ok").unwrap();
        let mut out = Vec::new();
        assert!(t.decompress_into(&[FSST_ESC], &mut out).is_err());
        assert!(t.decompress_into(&[1], &mut out).is_err());
        t.decompress_into(&[0, FSST_ESC, b'!'], &mut out).unwrap();
        assert_eq!(out, b"hi!");
    }

    #[test]
    fn decompress_bounded_enforces_limit_before_over_allocating() {
        // 8-byte symbol 0: 100 input bytes expand to 800 bytes.
        let mut at = 0;
        let t = FsstTable::parse(
            &[1, 8, b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h'],
            &mut at,
            "ok",
        )
        .unwrap();
        let src = vec![0u8; 100];
        let mut scratch = Vec::new();
        // Limit 64: fails without resizing scratch to 808 bytes.
        let err = t.decompress_bounded(&src, &mut scratch, 64).unwrap_err();
        assert!(matches!(err, FsstDecodeError::ExceedsBudget(_)));
        assert!(
            scratch.capacity() <= 128,
            "scratch must be capped near max_bytes, got cap={}",
            scratch.capacity()
        );
        // Limit 49 with 100 bytes: `src.len() / 2 = 50 > 49` rejects before touching scratch.
        let mut untouched = Vec::new();
        let err_fast = t.decompress_bounded(&src, &mut untouched, 49).unwrap_err();
        assert!(matches!(err_fast, FsstDecodeError::ExceedsBudget(50)));
        assert_eq!(untouched.capacity(), 0);
        // Exact limit 800 succeeds cleanly.
        let dec = t.decompress_bounded(&src, &mut scratch, 800).unwrap();
        assert_eq!(dec.len(), 800);
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 64, ..rizzdb_seed::proptest_config() })]

        #[test]
        fn arbitrary_byte_batches_round_trip(
            batch in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..96), 1..64)
        ) {
            let slices: Vec<&[u8]> = batch.iter().map(Vec::as_slice).collect();
            let Some(enc) = FsstEncoder::train(&slices) else {
                return Ok(());
            };
            let mut hdr = Vec::new();
            enc.table().encode(&mut hdr);
            let mut at = 0;
            let dec_tab = FsstTable::parse(&hdr, &mut at, "prop").unwrap();
            prop_assert_eq!(at, hdr.len());
            let mut comp = Vec::new();
            let mut out = Vec::new();
            for s in &slices {
                comp.clear();
                enc.compress_one(s, &mut comp);
                dec_tab.decompress_into(&comp, &mut out).unwrap();
                prop_assert_eq!(out.as_slice(), *s);
            }
        }
    }
}
