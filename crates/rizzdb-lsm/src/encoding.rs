//! Column chunk encodings of run format 2 (Phase 25 spec, "Encodings" and "Data formats"; ADR
//! 0034 decisions 4–5; item A3): one slot's values in one row group, written by
//! [`encode_slot`] and read in place by [`ValueChunk`], and the FOR-packed key arrays
//! ([`PackedU64`]).
//!
//! A value chunk is `encoding u8 | nulls u8 | [validity bitmap(puts)] | data | crc32c u32`, its
//! data over the `q` non-NULL puts:
//!
//! | Byte | Encoding | Physical types | Data |
//! | --- | --- | --- | --- |
//! | 1 | FOR | `I64` | `FOR_i64(q)` |
//! | 2 | FLOAT | `F64` | `q × u64`, canonical bits |
//! | 3 | BOOL | `Bool` | `bitmap(q)` |
//! | 4 | DICT | `I64`, `Text`, `Json` | `k u32` \| entries \| `width u8` \| `packed(q codes)` |
//! | 5 | PLAIN | `Text`, `Json` | `FOR_u64(q + 1)` offsets \| bytes |
//! | 6 | RLE | `I64`, `Bool` | item A8; refused (G6) until then |
//!
//! `FOR_u64(n) = base u64 | width u8 | packed(n values of v − base)`, LSB first, padding bits 0;
//! `FOR_i64` is `FOR_u64` of `v XOR 2^63` (order-preserving). DICT entries are `FOR_i64(k)`
//! (`I64`) or `FOR_u64(k + 1)` offsets then the bytes (`Text`, `Json`), sorted, unique, every
//! one used; codes are `width_of(k − 1)` bits. With `q = 0` a slot uses its type's base encoding
//! (FOR, FLOAT, BOOL, PLAIN) with empty data.
//!
//! **Checks** (decision 5; findings H4, R2-H1, R2-L4). A chunk is built [`Checked::Structural`]
//! (G1, G6, G7 and G8 widths and lengths, G9 ends, G11, G14: every access is in bounds) or
//! [`Checked::Full`] (every rule G6–G12). Every value handed out is checked (G8 code, G9
//! offsets, G12, and G16: `base + delta` with checked addition). A [`FusedCheck`] folds a
//! scan's contiguous slices of one chunk inside [`ValueChunk::decode_range`],
//! [`ValueChunk::select`] and [`ValueChunk::select_i64`] and completes the per-chunk rules (G7,
//! G8, G9, G13) at the last slice. What a structural chunk does not check is trusted under its CRC until then: the
//! minimum as the base, every dictionary entry used, sorted entries, the zone's tightness.

use std::ops::Range;
use std::sync::Arc;

use rizzdb_core::{
    Column, ColumnVec, DataType, F64, Json, MAX_SHREDDED_PATH_LEN, MAX_SHREDDED_PATHS, Physical,
    PhysicalType, TextFilter, Value, ValueRange, coerce_shredded_scalar, json_extract_typed,
    reconstruct_json_row, shred_json_batch,
};

use crate::colblock::{ColumnSpec, Zone, pack, packed_len, unpack_one, width_of};
use crate::fsst::{FsstEncoder, FsstTable};

/// The bias that maps `i64` order onto `u64` order (`v XOR 2^63`).
const BIAS: u64 = 1 << 63;
/// Slots per validity rank entry.
const RANK_SLOTS: usize = 512;
/// Minimum raw byte payload before training an FSST symbol table on a chunk.
const FSST_MIN_BYTES: usize = 512;

/// The encoding byte of a value chunk (ADR-0034 decision 4; rule G6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Encoding {
    /// Frame of reference over biased `i64`.
    For = 1,
    /// Canonical `f64` bits.
    Float = 2,
    /// A bitmap.
    Bool = 3,
    /// A sorted dictionary and packed codes.
    Dict = 4,
    /// Offsets and bytes.
    Plain = 5,
    /// Run-length encoding (bit-packed run ends plus run values).
    Rle = 6,
    /// FSST symbol-table compressed strings/bytes with random-access offsets.
    Fsst = 7,
    /// Sorted dictionary whose entries are FSST-compressed, plus packed codes.
    DictFsst = 8,
    /// Dynamically shredded JSON subcolumns (ADR-0049) plus optional lossless residual.
    JsonShredded = 9,
}

impl Encoding {
    fn of_byte(b: u8) -> Option<Self> {
        Some(match b {
            1 => Encoding::For,
            2 => Encoding::Float,
            3 => Encoding::Bool,
            4 => Encoding::Dict,
            5 => Encoding::Plain,
            6 => Encoding::Rle,
            7 => Encoding::Fsst,
            8 => Encoding::DictFsst,
            9 => Encoding::JsonShredded,
            _ => return None,
        })
    }

    /// The encoding a slot of `t` uses when it holds no value (`q = 0`; rule G6).
    pub fn base_of(t: PhysicalType) -> Self {
        match t {
            PhysicalType::I64 => Encoding::For,
            PhysicalType::F64 => Encoding::Float,
            PhysicalType::Bool => Encoding::Bool,
            PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes => Encoding::Plain,
        }
    }

    /// Whether a slot of `t` may use this encoding (G6).
    pub fn admits(self, t: PhysicalType) -> bool {
        matches!(
            (self, t),
            (Encoding::For, PhysicalType::I64)
                | (Encoding::Float, PhysicalType::F64)
                | (Encoding::Bool, PhysicalType::Bool)
                | (Encoding::Rle, PhysicalType::I64 | PhysicalType::Bool)
                | (Encoding::JsonShredded, PhysicalType::Json)
                | (
                    Encoding::Dict,
                    PhysicalType::I64
                        | PhysicalType::Text
                        | PhysicalType::Json
                        | PhysicalType::Bytes
                )
                | (
                    Encoding::Plain | Encoding::Fsst | Encoding::DictFsst,
                    PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes
                )
        )
    }
}

/// How much of a chunk has been checked (ADR-0034 decision 5; finding H4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    /// G1 and the header rules: CRC, encoding byte, widths ≤ 64, every length and offset
    /// within bounds, validity popcount, the last offset. Every access is in bounds.
    Structural,
    /// Every rule G6–G12 (UTF-8 and canonical JSON included).
    Full,
}

// ---------------------------------------------------------------------------------------------
// FOR arrays

/// A FOR array's header and the range of its packed bytes in a chunk.
#[derive(Clone, Copy, Debug)]
struct ForHdr {
    base: u64,
    width: u8,
    /// Byte offset of the packed values.
    at: usize,
    n: usize,
}

impl ForHdr {
    /// Parses `FOR_u64(n)` at `*at` of `b` (G7, structural: width ≤ 64, the packed length).
    fn parse(b: &[u8], at: &mut usize, n: usize, what: &str) -> Result<Self, String> {
        let head = b
            .get(*at..*at + 9)
            .ok_or_else(|| format!("G7: {what}: FOR header truncated"))?;
        let base = u64::from_le_bytes(head[..8].try_into().expect("8"));
        let width = head[8];
        if width > 64 {
            return Err(format!("G7: {what}: width {width}"));
        }
        let start = *at + 9;
        let len = packed_len(n, width);
        if b.len() < start + len {
            return Err(format!("G7: {what}: packed values truncated"));
        }
        *at = start + len;
        Ok(ForHdr {
            base,
            width,
            at: start,
            n,
        })
    }

    fn packed<'a>(&self, b: &'a [u8]) -> &'a [u8] {
        &b[self.at..self.at + packed_len(self.n, self.width)]
    }

    fn delta(&self, b: &[u8], i: usize) -> u64 {
        unpack_one(self.packed(b), self.width, i)
    }

    /// Value `i` with checked addition (G16).
    fn get(&self, b: &[u8], i: usize, what: &str) -> Result<u64, String> {
        self.base
            .checked_add(self.delta(b, i))
            .ok_or_else(|| format!("G7: {what}: base + delta overflows"))
    }

    /// G7's full part over the whole array: base the minimum, width minimal, padding 0, no
    /// overflow.
    fn check_full(&self, b: &[u8], what: &str) -> Result<(), String> {
        let packed = self.packed(b);
        let rem = (self.n * usize::from(self.width)) % 8;
        if rem != 0 && packed.last().is_some_and(|x| x >> rem != 0) {
            return Err(format!("G7: {what}: padding bits"));
        }
        if self.n == 0 {
            if self.base != 0 || self.width != 0 {
                return Err(format!("G7: {what}: empty FOR not canonical"));
            }
            return Ok(());
        }
        let (mut min, mut max) = (u64::MAX, 0);
        let w = usize::from(self.width);
        if w == 0 {
            min = 0;
            max = 0;
        } else {
            let mut i = 0;
            if (1..=56).contains(&w) && packed.len() >= 8 {
                let wide = (packed.len() - 8) * 8 / w + 1;
                let mut block = [0u64; FOR_BLOCK];
                while i + FOR_BLOCK <= self.n && i + FOR_BLOCK <= wide {
                    unpack_block(&packed[i * w / 8..], w, &mut block);
                    for d in &block {
                        min = min.min(*d);
                        max = max.max(*d);
                    }
                    i += FOR_BLOCK;
                }
            }
            while i < self.n {
                let d = unpack_one(packed, self.width, i);
                min = min.min(d);
                max = max.max(d);
                i += 1;
            }
        }
        check_for_extremes(self, min, max, what)
    }
}

/// G7 from the minimum and maximum deltas of a non-empty FOR array.
fn check_for_extremes(h: &ForHdr, min: u64, max: u64, what: &str) -> Result<(), String> {
    if min != 0 {
        return Err(format!("G7: {what}: base is not the minimum"));
    }
    if width_of(max) != h.width {
        return Err(format!("G7: {what}: width {} not minimal", h.width));
    }
    if h.base.checked_add(max).is_none() {
        return Err(format!("G7: {what}: base + delta overflows"));
    }
    Ok(())
}

/// Appends `FOR_u64` of `values`: the minimum as the base, the minimal width.
pub fn put_for_u64(values: &[u64], out: &mut Vec<u8>) {
    let base = values.iter().copied().min().unwrap_or(0);
    let max = values.iter().copied().max().unwrap_or(0);
    let width = width_of(max - base);
    out.extend_from_slice(&base.to_le_bytes());
    out.push(width);
    pack(values.iter().map(|v| v - base), width, out);
}

fn for_u64_len(values: &[u64]) -> usize {
    let base = values.iter().copied().min().unwrap_or(0);
    let max = values.iter().copied().max().unwrap_or(0);
    9 + packed_len(values.len(), width_of(max - base))
}

/// Unpacks the 64 deltas of `W` bits (1 to 56) that start at the first bit of `p`, each from
/// the 8-byte window at its byte: offsets and shifts known to the compiler.
fn unpack_width<const W: usize>(p: &[u8], out: &mut [u64; FOR_BLOCK]) {
    let p = &p[..(FOR_BLOCK - 1) * W / 8 + 8];
    let mask = (1u64 << W) - 1;
    for (k, d) in out.iter_mut().enumerate() {
        let o = k * W / 8;
        let word = u64::from_le_bytes(p[o..o + 8].try_into().expect("8 bytes"));
        *d = (word >> (k * W % 8)) & mask;
    }
}

/// [`unpack_width`] of the width `w` (1 to 56).
fn unpack_block(p: &[u8], w: usize, out: &mut [u64; FOR_BLOCK]) {
    macro_rules! widths {
        ($($w:literal)*) => {
            match w {
                $($w => unpack_width::<$w>(p, out),)*
                _ => unreachable!("a width of 1 to 56 bits: {w}"),
            }
        };
    }
    widths!(1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28
        29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56);
}

fn bias(v: i64) -> u64 {
    (v as u64) ^ BIAS
}

fn unbias(v: u64) -> i64 {
    (v ^ BIAS) as i64
}

fn bit(b: &[u8], i: usize) -> bool {
    b[i / 8] >> (i % 8) & 1 == 1
}

fn put_bitmap(bits: impl IntoIterator<Item = bool>, out: &mut Vec<u8>) {
    pack(bits.into_iter().map(u64::from), 1, out);
}

/// Splits the CRC off a chunk and checks it (G1).
fn body_of(bytes: &[u8]) -> Result<&[u8], String> {
    if bytes.len() < 5 {
        return Err("G1: chunk truncated".to_owned());
    }
    let (body, crc) = bytes.split_at(bytes.len() - 4);
    if crate::sum::crc32c(body) != u32::from_le_bytes(crc.try_into().expect("4")) {
        return Err("G1: chunk CRC mismatch".to_owned());
    }
    Ok(body)
}

/// Appends the CRC of `out[from..]`.
fn seal(out: &mut Vec<u8>, from: usize) {
    let crc = crate::sum::crc32c(&out[from..]);
    out.extend_from_slice(&crc.to_le_bytes());
}

// ---------------------------------------------------------------------------------------------
// Key chunks

/// A FOR-packed `u64` array read in place (the sequences and timestamps chunks of a group):
/// `1u8 (FOR) | FOR_u64(n) | crc32c u32`.
#[derive(Clone, Debug)]
pub struct PackedU64 {
    bytes: Arc<[u8]>,
    hdr: ForHdr,
}

impl PackedU64 {
    /// Appends the key chunk of `values` (the writer).
    pub fn encode(values: &[u64], out: &mut Vec<u8>) {
        let from = out.len();
        out.push(Encoding::For as u8);
        put_for_u64(values, out);
        seal(out, from);
    }

    /// The encoded length of [`PackedU64::encode`] of `values`, CRC included.
    pub fn encoded_len_of(values: &[u64]) -> usize {
        1 + for_u64_len(values) + 4
    }

    /// The structural check of a key chunk of `n` values (G1, G6, G7 widths, G14). Total on
    /// any input.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn structural(bytes: Arc<[u8]>, n: usize) -> Result<Self, String> {
        let body = body_of(&bytes)?;
        if body.first() != Some(&(Encoding::For as u8)) {
            return Err("G6: a key chunk is not FOR".to_owned());
        }
        let mut at = 1;
        let hdr = ForHdr::parse(body, &mut at, n, "keys")?;
        if at != body.len() {
            return Err("G14: trailing bytes in a key chunk".to_owned());
        }
        Ok(Self { bytes, hdr })
    }

    /// [`PackedU64::structural`] plus G7's full part.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn full(bytes: Arc<[u8]>, n: usize) -> Result<Self, String> {
        let k = Self::structural(bytes, n)?;
        k.hdr.check_full(&k.bytes, "keys")?;
        Ok(k)
    }

    /// Values in the array.
    pub fn len(&self) -> usize {
        self.hdr.n
    }

    /// Whether it holds no value.
    pub fn is_empty(&self) -> bool {
        self.hdr.n == 0
    }

    /// The chunk's bytes, CRC included.
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// Value `i` (checked addition, G16).
    ///
    /// # Errors
    ///
    /// G7 on an overflowing `base + delta`.
    ///
    /// # Panics
    ///
    /// If `i ≥ len()`.
    pub fn get(&self, i: usize) -> Result<u64, String> {
        assert!(i < self.hdr.n, "key index {i} of {}", self.hdr.n);
        self.hdr.get(&self.bytes, i, "keys")
    }

    /// Every value, in order (one sequential unpack; a cursor's keys). The addition is
    /// checked once for the largest delta the width admits, else per value (G16).
    ///
    /// # Errors
    ///
    /// G7 on an overflowing `base + delta`.
    pub fn to_vec(&self) -> Result<Vec<u64>, String> {
        let h = &self.hdr;
        let packed = h.packed(&self.bytes);
        let mask = if h.width == 64 {
            u64::MAX
        } else {
            (1u64 << h.width) - 1
        };
        let safe = h.base.checked_add(mask).is_some();
        let mut out = Vec::with_capacity(h.n);
        if h.width == 0 {
            out.resize(h.n, h.base);
            return Ok(out);
        }
        for i in 0..h.n {
            let d = unpack_one(packed, h.width, i);
            out.push(if safe {
                h.base + d
            } else {
                h.base
                    .checked_add(d)
                    .ok_or_else(|| "G7: keys: base + delta overflows".to_owned())?
            });
        }
        Ok(out)
    }

    /// The first index in `from..len()` whose value is `≥ v`, for a non-decreasing array:
    /// galloping from `from`, then a binary search (`len()` if none).
    ///
    /// # Errors
    ///
    /// As [`PackedU64::get`].
    pub fn gallop(&self, from: usize, v: u64) -> Result<usize, String> {
        let n = self.hdr.n;
        let (mut lo, mut step) = (from, 1);
        let mut hi = from;
        while hi < n && self.get(hi)? < v {
            lo = hi + 1;
            hi = from + step;
            step *= 2;
        }
        let mut hi = hi.min(n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get(mid)? < v {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

// ---------------------------------------------------------------------------------------------
// Value chunks

/// One typed shredded subcolumn inside an [`Encoding::JsonShredded`] chunk (ADR-0049).
#[derive(Clone, Debug)]
struct ShreddedSubcol {
    path: Arc<str>,
    data_type: DataType,
    zone: Zone,
    chunk: ValueChunk,
}

/// Borrowed view of one typed shredded subcolumn inside an [`Encoding::JsonShredded`] chunk
/// (`ADR-0049`).
#[derive(Clone, Copy, Debug)]
pub struct ShreddedSubcolRef<'a> {
    /// Canonical dot-separated JSON path.
    pub path: &'a str,
    /// Scalar data type of this subcolumn (`Bool`, `Int64`, `Float64`, or `Text`).
    pub data_type: DataType,
    /// Underlying encoded subcolumn chunk aligned to non-NULL parent JSON rows.
    pub chunk: &'a ValueChunk,
}

/// The parsed data part of a value chunk.
#[derive(Clone, Debug)]
enum Data {
    For(ForHdr),
    /// Byte offset of `q` canonical `u64`s.
    Float(usize),
    /// Byte offset of `bitmap(q)`.
    Bool(usize),
    DictI64 {
        k: usize,
        entries: ForHdr,
        width: u8,
        codes: usize,
    },
    DictText {
        k: usize,
        fsst: Option<Arc<FsstTable>>,
        dict_region_start: usize,
        offsets: ForHdr,
        bytes: Range<usize>,
        width: u8,
        codes: usize,
    },
    Plain {
        offsets: ForHdr,
        bytes: Range<usize>,
    },
    RleI64 {
        runs: usize,
        ends: ForHdr,
        values: ForHdr,
    },
    RleBool {
        runs: usize,
        ends: ForHdr,
        first: bool,
    },
    Fsst {
        table: Arc<FsstTable>,
        offsets: ForHdr,
        bytes: Range<usize>,
    },
    JsonShredded {
        subcols: Arc<[ShreddedSubcol]>,
        residual: Option<Arc<ValueChunk>>,
    },
}

/// One slot's values in one group, ready for random access. Immutable, and shared (`Arc`): its
/// [`Checked`] level is fixed at construction and never changes (finding R2-L3).
#[derive(Clone, Debug)]
pub struct ValueChunk {
    bytes: Arc<[u8]>,
    spec: ColumnSpec,
    puts: usize,
    encoding: Encoding,
    /// Byte offset of the validity bitmap (`None`: no NULL).
    validity: Option<usize>,
    /// Non-NULL slots before each block of [`RANK_SLOTS`] slots.
    rank: Box<[u32]>,
    q: usize,
    data: Data,
    checked: Checked,
}

/// The entries of one DICT Text chunk as a batch dictionary ([`ValueChunk::text_dict`]):
/// sorted and distinct, each checked as the per-value decode checks it (G9, G12). It
/// remembers its chunk, so the code paths ([`ValueChunk::decode_codes`],
/// [`ValueChunk::gather_codes`]) copy codes only into a column that holds this dictionary.
#[derive(Clone, Debug)]
pub struct ChunkDict {
    chunk: Arc<[u8]>,
    entries: Arc<[Arc<str>]>,
    /// The chunk's dictionary bytes (the offsets and the entries) the entries were read from.
    region: Arc<[u8]>,
}

/// A dictionary's entries with the bytes they were read from, without its chunk: what a scan
/// keeps of a group's dictionary so the next group's chunk with the same dictionary bytes
/// takes the entries as they are ([`ValueChunk::text_dict_after`]).
#[derive(Clone, Debug)]
pub struct DictEntries {
    entries: Arc<[Arc<str>]>,
    region: Arc<[u8]>,
}

impl ChunkDict {
    /// The entries and their bytes, for the next chunk.
    pub fn kept(&self) -> DictEntries {
        DictEntries {
            entries: self.entries.clone(),
            region: self.region.clone(),
        }
    }

    /// The entries, in code order.
    pub fn entries(&self) -> &Arc<[Arc<str>]> {
        &self.entries
    }

    /// An empty `Text` column of dictionary codes over the entries.
    pub fn column(&self, capacity: usize) -> Column {
        let mut dict = rizzdb_core::Dict::new(self.entries.clone());
        dict.codes.reserve(capacity);
        Column::typed(
            DataType::Text,
            ColumnVec::Dict(dict),
            Vec::with_capacity(capacity),
        )
    }
}

/// The values [`ValueChunk::unpack_for`] unpacks between two checks.
const FOR_BLOCK: usize = 64;

/// The fused check of one chunk across a scan's contiguous slices (findings R2-H1, R3-M1),
/// held by the scan per (source, group, slot), never by the chunk. It is folded inside
/// [`ValueChunk::decode_range`], [`ValueChunk::select`] and [`ValueChunk::select_i64`], in
/// their decode loops, from the raw
/// encoded values (R4-M4): FOR deltas, FLOAT values, BOOL values, DICT codes (with the minimum
/// and maximum from the used entries), PLAIN offsets, and the NULL count. PLAIN Text and Json
/// are exempt from the fused G13 (their zone is left to the full check).
#[derive(Clone, Debug)]
pub struct FusedCheck {
    /// The next slot the check expects; a slice starting elsewhere abandons it.
    next: usize,
    alive: bool,
    /// FOR: the extreme deltas; DICT: the extreme codes used.
    min: u64,
    max: u64,
    fmin: Option<F64>,
    fmax: Option<F64>,
    any_false: bool,
    any_true: bool,
    /// DICT: the codes used.
    used: Vec<u64>,
    nulls: u32,
    /// The first F-rule violation the fold met.
    violation: Option<String>,
}

impl FusedCheck {
    /// A check of `chunk` from its first slot.
    pub fn new(chunk: &ValueChunk) -> Self {
        let k = match &chunk.data {
            Data::DictI64 { k, .. } | Data::DictText { k, .. } => *k,
            _ => 0,
        };
        Self {
            next: 0,
            alive: true,
            min: u64::MAX,
            max: 0,
            fmin: None,
            fmax: None,
            any_false: false,
            any_true: false,
            used: vec![0; k.div_ceil(64)],
            nulls: 0,
            violation: None,
        }
    }

    /// Whether the check is still alive (no slice has skipped slots).
    pub fn alive(&self) -> bool {
        self.alive
    }

    /// Whether every slot of `chunk` has been folded.
    pub fn complete(&self, chunk: &ValueChunk) -> bool {
        self.alive && self.next == chunk.puts
    }

    /// Whether slots `r` can be folded: false (and the check abandoned) unless `r` starts at
    /// the next expected slot. `next` moves only when the slice has been folded whole
    /// ([`FusedCheck::folded`]; review of A3–A4, L6).
    fn begin(&mut self, r: &Range<usize>) -> bool {
        if !self.alive || r.start != self.next {
            self.alive = false;
            return false;
        }
        true
    }

    /// Ends a slice begun by [`FusedCheck::begin`]: on success the next expected slot is
    /// `end`; on an error the check is abandoned (a slice folded in part never completes it).
    fn folded(&mut self, end: usize, ok: bool) {
        if ok {
            self.next = end;
        } else {
            self.alive = false;
        }
    }

    fn fold_raw(&mut self, raw: u64) {
        self.min = self.min.min(raw);
        self.max = self.max.max(raw);
    }

    /// After the slice that ends the chunk, verifies (finding R3-M2): G7 (base = minimum,
    /// width minimal, padding 0); G8 (every dictionary entry used, the entries sorted, the code
    /// width); G9 (offsets non-decreasing to the byte count, folded per value); G13 (`zone`,
    /// if given, equals the folded minimum, maximum and NULL count), for every encoding but
    /// PLAIN Text and Json.
    ///
    /// # Errors
    ///
    /// The violated rule; `fused check incomplete` if a slice was skipped or the chunk's last
    /// slot was not folded.
    pub fn finish(self, chunk: &ValueChunk, zone: Option<&Zone>) -> Result<(), String> {
        if !self.complete(chunk) {
            return Err("fused check incomplete".to_owned());
        }
        if let Some(v) = self.violation {
            return Err(v);
        }
        let b = chunk.body();
        let t = chunk.spec.data_type;
        let (min, max): (Option<Value>, Option<Value>) = match &chunk.data {
            Data::For(h) => {
                if chunk.q == 0 {
                    h.check_full(b, "slot")?;
                    (None, None)
                } else {
                    check_for_extremes(h, self.min, self.max, "slot")?;
                    h.check_full_padding(b, "slot")?;
                    let lo = unbias(h.base);
                    let hi = unbias(h.base.wrapping_add(self.max));
                    (Some(i64_value(t, lo)?), Some(i64_value(t, hi)?))
                }
            }
            Data::Float(_) => (
                self.fmin.map(|f| Value::from_physical(t, Physical::F64(f))),
                self.fmax.map(|f| Value::from_physical(t, Physical::F64(f))),
            ),
            Data::Bool(at) => {
                check_bitmap_padding(b, *at, chunk.q, "G7: BOOL")?;
                let lo = (chunk.q > 0).then_some(Value::Bool(!self.any_false));
                let hi = (chunk.q > 0).then_some(Value::Bool(self.any_true));
                (lo, hi)
            }
            Data::DictI64 { .. } | Data::DictText { .. } => {
                chunk.check_dict_full(b, Some(&self.used))?;
                let lo = chunk.dict_entry(b, self.min as usize)?;
                let hi = chunk.dict_entry(b, self.max as usize)?;
                (Some(lo), Some(hi))
            }
            Data::Plain { offsets, bytes } | Data::Fsst { offsets, bytes, .. } => {
                chunk.check_plain_offsets_canonical(offsets, bytes)?;
                return Ok(()); // G13 exempt (R4-M4)
            }
            Data::RleI64 { runs, ends, values } => {
                let (lo, hi) = chunk.check_rle_i64_full(b, *runs, ends, values)?;
                (Some(lo), Some(hi))
            }
            Data::RleBool { runs, ends, first } => {
                chunk.check_rle_ends_full(b, *runs, ends)?;
                let any_false = !*first || *runs >= 2;
                let any_true = *first || *runs >= 2;
                (Some(Value::Bool(!any_false)), Some(Value::Bool(any_true)))
            }
            Data::JsonShredded { .. } => {
                chunk.check_all(None, false)?;
                return Ok(()); // JSON slots are not zoned at the outer chunk level
            }
        };
        if let Some(z) = zone {
            let values: Vec<&Value> = min.iter().chain(max.iter()).collect();
            let want = Zone::of(&values, self.nulls);
            if &want != z {
                return Err(format!("G13: the zone {z:?} is not the slot's {want:?}"));
            }
        }
        Ok(())
    }
}

impl ForHdr {
    fn check_full_padding(&self, b: &[u8], what: &str) -> Result<(), String> {
        let packed = self.packed(b);
        let rem = (self.n * usize::from(self.width)) % 8;
        if rem != 0 && packed.last().is_some_and(|x| x >> rem != 0) {
            return Err(format!("G7: {what}: padding bits"));
        }
        Ok(())
    }
}

fn check_bitmap_padding(b: &[u8], at: usize, n: usize, what: &str) -> Result<(), String> {
    let rem = n % 8;
    if rem != 0 && b[at + n.div_ceil(8) - 1] >> rem != 0 {
        return Err(format!("{what}: padding bits"));
    }
    Ok(())
}

/// The value of `I64` type `t` with integer `v`, checked (G12).
fn i64_value(t: DataType, v: i64) -> Result<Value, String> {
    Value::try_from_physical(t, Physical::I64(v))
        .ok_or_else(|| format!("G12: {v} is not a value of {t:?}"))
}

/// Whether `v` is an integer of `I64` type `t` (G12), without building a `Value` (item A10b:
/// `DataType::i64_range`, equal to `Value::try_from_physical`; building a `Value` cost about
/// 8 ns a decimal).
fn i64_ok(t: DataType, v: i64) -> bool {
    t.i64_range().is_some_and(|(lo, hi)| lo <= v && v <= hi)
}

/// A Text, Json, or Bytes value from its bytes, checked (G12).
fn text_value(t: DataType, raw: &[u8]) -> Result<Value, String> {
    if t.physical() == PhysicalType::Bytes {
        return Ok(Value::bytes(raw));
    }
    let s = std::str::from_utf8(raw).map_err(|_| "G12: invalid UTF-8".to_owned())?;
    match t.physical() {
        PhysicalType::Text => Ok(Value::Text(Arc::from(s))),
        _ => {
            let j = Json::parse(s).map_err(|e| format!("G12: invalid JSON: {e}"))?;
            if j.as_str() != s {
                return Err("G12: JSON not normalized".to_owned());
            }
            Ok(Value::Json(j))
        }
    }
}

/// Checks a Text, Json, or Bytes slice (G12) without allocating a `Value` for Text or Bytes.
fn check_text_bytes(t: DataType, raw: &[u8]) -> Result<(), String> {
    if t.physical() == PhysicalType::Bytes {
        return Ok(());
    }
    let s = std::str::from_utf8(raw).map_err(|_| "G12: invalid UTF-8".to_owned())?;
    if t.physical() == PhysicalType::Json {
        let j = Json::parse(s).map_err(|e| format!("G12: invalid JSON: {e}"))?;
        if j.as_str() != s {
            return Err("G12: JSON not normalized".to_owned());
        }
    }
    Ok(())
}

impl ValueChunk {
    /// The structural check of `bytes` (the chunk with its CRC) as slot `spec` of a group with
    /// `puts` puts; builds the validity rank (one `u32` per 512 slots). Total on any input; the
    /// error names the rule.
    ///
    /// # Errors
    ///
    /// The violated rule (G1, G6, G7, G8, G9, G11, G14).
    pub fn structural(bytes: Arc<[u8]>, spec: ColumnSpec, puts: u32) -> Result<Self, String> {
        let puts = puts as usize;
        let body = body_of(&bytes)?;
        let t = spec.data_type.physical();
        let (&enc, rest) = body
            .split_first()
            .ok_or_else(|| "G6: empty chunk".to_owned())?;
        let encoding = Encoding::of_byte(enc).ok_or_else(|| format!("G6: encoding byte {enc}"))?;
        if !encoding.admits(t) {
            return Err(format!("G6: {encoding:?} for a {t:?} slot"));
        }
        let nulls = *rest
            .first()
            .ok_or_else(|| "G11: nulls byte missing".to_owned())?;
        let mut at = 2;
        let (validity, q) = match nulls {
            0 => (None, puts),
            1 => {
                if !spec.nullable {
                    return Err("G11: NULLs in a NOT NULL column".to_owned());
                }
                let len = puts.div_ceil(8);
                let map = body
                    .get(at..at + len)
                    .ok_or_else(|| "G11: validity truncated".to_owned())?;
                check_bitmap_padding(body, at, puts, "G11: validity")?;
                let q: usize = map.iter().map(|b| b.count_ones() as usize).sum();
                if q >= puts {
                    return Err(format!("G11: a validity bitmap with {q} of {puts} set"));
                }
                let v = at;
                at += len;
                (Some(v), q)
            }
            n => return Err(format!("G11: nulls byte {n}")),
        };
        if q == 0 && encoding != Encoding::base_of(t) {
            return Err(format!("G6: {encoding:?} for a slot without values"));
        }
        let data = match encoding {
            Encoding::For => Data::For(ForHdr::parse(body, &mut at, q, "FOR")?),
            Encoding::Float => {
                let start = at;
                at += 8 * q;
                Data::Float(start)
            }
            Encoding::Bool => {
                let start = at;
                at += q.div_ceil(8);
                Data::Bool(start)
            }
            Encoding::Dict => {
                let k = body
                    .get(at..at + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                    .ok_or_else(|| "G8: k truncated".to_owned())?;
                at += 4;
                if k == 0 || k > q {
                    return Err(format!("G8: k = {k} with {q} values"));
                }
                let entries = if t == PhysicalType::I64 {
                    (ForHdr::parse(body, &mut at, k, "DICT entries")?, None)
                } else {
                    let offsets = ForHdr::parse(body, &mut at, k + 1, "DICT offsets")?;
                    let len = plain_ends(body, &offsets, "DICT offsets")?;
                    let bytes = at..at + len;
                    at += len;
                    (offsets, Some(bytes))
                };
                let width = *body
                    .get(at)
                    .ok_or_else(|| "G8: code width truncated".to_owned())?;
                if width > 32 {
                    return Err(format!("G8: code width {width}"));
                }
                at += 1;
                let codes = at;
                at += packed_len(q, width);
                match entries {
                    (entries, None) => Data::DictI64 {
                        k,
                        entries,
                        width,
                        codes,
                    },
                    (offsets, Some(bytes)) => Data::DictText {
                        k,
                        fsst: None,
                        dict_region_start: offsets.at - 9,
                        offsets,
                        bytes,
                        width,
                        codes,
                    },
                }
            }
            Encoding::Plain => {
                let offsets = ForHdr::parse(body, &mut at, q + 1, "PLAIN offsets")?;
                let len = plain_ends(body, &offsets, "PLAIN offsets")?;
                let bytes = at..at + len;
                at += len;
                Data::Plain { offsets, bytes }
            }
            Encoding::Rle => {
                let runs = body
                    .get(at..at + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                    .ok_or_else(|| "G7: RLE runs truncated".to_owned())?;
                at += 4;
                if runs == 0 || runs > q {
                    return Err(format!("G7: RLE runs = {runs} with {q} values"));
                }
                let ends = ForHdr::parse(body, &mut at, runs, "RLE ends")?;
                let last_end = ends.get(body, runs - 1, "RLE ends")?;
                if last_end != q as u64 {
                    return Err(format!("G7: RLE last end {last_end} != {q}"));
                }
                if t == PhysicalType::I64 {
                    let values = ForHdr::parse(body, &mut at, runs, "RLE values")?;
                    Data::RleI64 { runs, ends, values }
                } else {
                    let first_byte = *body
                        .get(at)
                        .ok_or_else(|| "G7: RLE bool first value truncated".to_owned())?;
                    at += 1;
                    let first = match first_byte {
                        0 => false,
                        1 => true,
                        other => {
                            return Err(format!("G7: RLE bool first value {other}"));
                        }
                    };
                    Data::RleBool { runs, ends, first }
                }
            }
            Encoding::Fsst => {
                let table = Arc::new(FsstTable::parse(body, &mut at, "FSST")?);
                let offsets = ForHdr::parse(body, &mut at, q + 1, "FSST offsets")?;
                let len = plain_ends(body, &offsets, "FSST offsets")?;
                let bytes = at..at + len;
                at += len;
                Data::Fsst {
                    table,
                    offsets,
                    bytes,
                }
            }
            Encoding::DictFsst => {
                let k = body
                    .get(at..at + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                    .ok_or_else(|| "G8: k truncated".to_owned())?;
                at += 4;
                if k == 0 || k > q {
                    return Err(format!("G8: k = {k} with {q} values"));
                }
                let dict_region_start = at;
                let table = Arc::new(FsstTable::parse(body, &mut at, "DICT_FSST")?);
                let offsets = ForHdr::parse(body, &mut at, k + 1, "DICT offsets")?;
                let len = plain_ends(body, &offsets, "DICT offsets")?;
                let bytes = at..at + len;
                at += len;
                let width = *body
                    .get(at)
                    .ok_or_else(|| "G8: code width truncated".to_owned())?;
                if width > 32 {
                    return Err(format!("G8: code width {width}"));
                }
                at += 1;
                let codes = at;
                at += packed_len(q, width);
                Data::DictText {
                    k,
                    fsst: Some(table),
                    dict_region_start,
                    offsets,
                    bytes,
                    width,
                    codes,
                }
            }
            Encoding::JsonShredded => {
                let subcol_count = body
                    .get(at..at + 2)
                    .map(|b| u16::from_le_bytes(b.try_into().expect("2")) as usize)
                    .ok_or_else(|| "G6: JsonShredded subcol_count truncated".to_owned())?;
                at += 2;
                if subcol_count == 0 || subcol_count > MAX_SHREDDED_PATHS {
                    return Err(format!("G6: JsonShredded subcol_count {subcol_count}"));
                }
                let q_u32 = u32::try_from(q).map_err(|_| "G14: q exceeds u32".to_owned())?;
                let mut subcols: Vec<ShreddedSubcol> = Vec::with_capacity(subcol_count);
                for _ in 0..subcol_count {
                    let path_len = body
                        .get(at..at + 2)
                        .map(|b| u16::from_le_bytes(b.try_into().expect("2")) as usize)
                        .ok_or_else(|| "G14: JsonShredded path_len truncated".to_owned())?;
                    at += 2;
                    if path_len == 0 || path_len > MAX_SHREDDED_PATH_LEN {
                        return Err(format!("G6: JsonShredded path_len {path_len}"));
                    }
                    let path_bytes = body
                        .get(at..at + path_len)
                        .ok_or_else(|| "G14: JsonShredded path truncated".to_owned())?;
                    at += path_len;
                    let path_str = std::str::from_utf8(path_bytes)
                        .map_err(|_| "G12: JsonShredded path invalid UTF-8".to_owned())?;
                    if path_str.contains('\0') || path_str.split('.').any(str::is_empty) {
                        return Err(format!("G6: JsonShredded invalid path {path_str:?}"));
                    }
                    if let Some(prev) = subcols.last()
                        && prev.path.as_bytes() >= path_str.as_bytes()
                    {
                        return Err("G6: JsonShredded paths not strictly ascending".to_owned());
                    }
                    if subcols.iter().any(|prev| {
                        path_str
                            .strip_prefix(prev.path.as_ref())
                            .is_some_and(|rest| rest.starts_with('.'))
                    }) {
                        return Err(format!(
                            "G6: JsonShredded path {path_str:?} conflicts with parent path"
                        ));
                    }
                    let type_tag = *body
                        .get(at)
                        .ok_or_else(|| "G14: JsonShredded type_tag truncated".to_owned())?;
                    at += 1;
                    let data_type = match type_tag {
                        1 => DataType::Int64,
                        2 => DataType::Float64,
                        3 => DataType::Bool,
                        4 => DataType::Text,
                        other => return Err(format!("G6: JsonShredded type_tag {other}")),
                    };
                    let zone = Zone::decode(body, &mut at, data_type)?;
                    let chunk_len = body
                        .get(at..at + 4)
                        .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                        .ok_or_else(|| "G14: JsonShredded chunk_len truncated".to_owned())?;
                    at += 4;
                    let chunk_bytes = body
                        .get(at..at + chunk_len)
                        .ok_or_else(|| "G14: JsonShredded subcolumn truncated".to_owned())?;
                    at += chunk_len;
                    let chunk = ValueChunk::structural(
                        Arc::from(chunk_bytes),
                        ColumnSpec {
                            data_type,
                            nullable: true,
                        },
                        q_u32,
                    )?;
                    subcols.push(ShreddedSubcol {
                        path: Arc::from(path_str),
                        data_type,
                        zone,
                        chunk,
                    });
                }
                let residual_len = body
                    .get(at..at + 4)
                    .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                    .ok_or_else(|| "G14: JsonShredded residual_len truncated".to_owned())?;
                at += 4;
                let residual = if residual_len == 0 {
                    None
                } else {
                    let res_bytes = body
                        .get(at..at + residual_len)
                        .ok_or_else(|| "G14: JsonShredded residual truncated".to_owned())?;
                    at += residual_len;
                    let res_chunk = ValueChunk::structural(
                        Arc::from(res_bytes),
                        ColumnSpec {
                            data_type: DataType::Json,
                            nullable: true,
                        },
                        q_u32,
                    )?;
                    if res_chunk.encoding == Encoding::JsonShredded {
                        return Err("G6: JsonShredded residual cannot be JsonShredded".to_owned());
                    }
                    Some(Arc::new(res_chunk))
                };
                Data::JsonShredded {
                    subcols: subcols.into(),
                    residual,
                }
            }
        };
        if at > body.len() {
            return Err("G14: data truncated".to_owned());
        }
        if at != body.len() {
            return Err("G14: trailing bytes in a value chunk".to_owned());
        }
        let blocks = puts.div_ceil(RANK_SLOTS);
        let mut rank = Vec::with_capacity(blocks);
        let mut seen = 0u32;
        for blk in 0..blocks {
            rank.push(seen);
            let end = ((blk + 1) * RANK_SLOTS).min(puts);
            seen += match validity {
                // Blocks are byte-aligned (512 bits); padding bits are 0 (G11 above).
                Some(v) => body[v + blk * RANK_SLOTS / 8..v + end.div_ceil(8)]
                    .iter()
                    .map(|b| b.count_ones())
                    .sum::<u32>(),
                None => u32::try_from(end - blk * RANK_SLOTS).expect("fits"),
            };
        }
        Ok(Self {
            bytes,
            spec,
            puts,
            encoding,
            validity,
            rank: rank.into(),
            q,
            data,
            checked: Checked::Structural,
        })
    }

    /// [`ValueChunk::structural`] plus every per-value rule (G7–G12; cache insert). G13 needs
    /// the directory's zone: [`ValueChunk::check_zone`].
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn full(bytes: Arc<[u8]>, spec: ColumnSpec, puts: u32) -> Result<Self, String> {
        let mut c = Self::structural(bytes, spec, puts)?;
        c.check_all(None, false)?;
        c.checked = Checked::Full;
        Ok(c)
    }

    /// [`ValueChunk::full`] with G13 against the directory's `zone`, in one pass without
    /// materializing decoded columns or values (ADR-0034 decision 5): every encoding is
    /// checked in place from its packed bytes, and `PLAIN` Text zones are computed directly
    /// from the slice extremes.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn full_zoned(
        bytes: Arc<[u8]>,
        spec: ColumnSpec,
        puts: u32,
        zone: Option<&Zone>,
    ) -> Result<Self, String> {
        let mut c = Self::structural(bytes, spec, puts)?;
        c.check_all(zone, true)?;
        c.checked = Checked::Full;
        Ok(c)
    }

    /// Checks every value and canonical rule (G7–G12) in place without building a decoded
    /// column, and with `check_zone` also checks G13 against `zone`.
    #[allow(clippy::too_many_lines)]
    fn check_all(&self, zone: Option<&Zone>, check_zone: bool) -> Result<(), String> {
        let b = self.body();
        let t = self.spec.data_type;
        let zoned = crate::colblock::zoned(t);
        let fold_zone = if check_zone {
            zone.filter(|_| zoned)
        } else {
            None
        };
        let mut fused = FusedCheck::new(self);
        fused.nulls = u32::try_from(self.puts - self.q).expect("fits");
        fused.next = self.puts;
        match &self.data {
            Data::For(h) => {
                if self.q > 0 {
                    let (lo, hi) = t.i64_range().expect("a FOR slot is of an I64 type");
                    let packed = h.packed(b);
                    let w = usize::from(h.width);
                    let (mut min, mut max) = (u64::MAX, 0u64);
                    if w == 0 {
                        min = 0;
                        max = 0;
                    } else {
                        let mut i = 0;
                        if (1..=56).contains(&w) && packed.len() >= 8 {
                            let wide = (packed.len() - 8) * 8 / w + 1;
                            let mut block = [0u64; FOR_BLOCK];
                            while i + FOR_BLOCK <= self.q && i + FOR_BLOCK <= wide {
                                unpack_block(&packed[i * w / 8..], w, &mut block);
                                for d in &block {
                                    min = min.min(*d);
                                    max = max.max(*d);
                                }
                                i += FOR_BLOCK;
                            }
                        }
                        while i < self.q {
                            let d = unpack_one(packed, h.width, i);
                            min = min.min(d);
                            max = max.max(d);
                            i += 1;
                        }
                    }
                    let Some(top) = h.base.checked_add(max) else {
                        return Err("G7: FOR: base + delta overflows".to_owned());
                    };
                    let min_v = unbias(h.base + min);
                    let max_v = unbias(top);
                    if min_v < lo || max_v > hi {
                        return Err(format!("G12: value outside {t:?}"));
                    }
                    fused.fold_raw(min);
                    fused.fold_raw(max);
                }
                fused.finish(self, fold_zone)?;
            }
            Data::Float(at) => {
                if self.q > 0 {
                    let nan_bits = F64::new(f64::NAN).get().to_bits();
                    let neg_zero_bits = (-0.0f64).to_bits();
                    let mut fmin = f64::INFINITY;
                    let mut fmax = f64::NEG_INFINITY;
                    let mut any_non_nan = false;
                    let mut any_nan = false;
                    for word in b[*at..*at + 8 * self.q].as_chunks::<8>().0 {
                        let bits = u64::from_le_bytes(*word);
                        let v = f64::from_bits(bits);
                        if v.is_nan() {
                            if bits != nan_bits {
                                return Err("G12: float not canonical".to_owned());
                            }
                            any_nan = true;
                        } else {
                            if bits == neg_zero_bits {
                                return Err("G12: float not canonical".to_owned());
                            }
                            any_non_nan = true;
                            if v < fmin {
                                fmin = v;
                            }
                            if v > fmax {
                                fmax = v;
                            }
                        }
                    }
                    fused.fmin = Some(if any_non_nan {
                        F64::new(fmin)
                    } else {
                        F64::new(f64::NAN)
                    });
                    fused.fmax = Some(if any_nan {
                        F64::new(f64::NAN)
                    } else {
                        F64::new(fmax)
                    });
                }
                fused.finish(self, fold_zone)?;
            }
            Data::Bool(at) => {
                let full_bytes = self.q / 8;
                let rem = self.q % 8;
                for &byte in &b[*at..*at + full_bytes] {
                    fused.any_true |= byte != 0;
                    fused.any_false |= byte != 0xFF;
                }
                if rem > 0 {
                    let last = b[*at + full_bytes];
                    let mask = (1u8 << rem) - 1;
                    fused.any_true |= (last & mask) != 0;
                    fused.any_false |= (last & mask) != mask;
                }
                fused.finish(self, fold_zone)?;
            }
            Data::DictI64 {
                k,
                entries,
                width,
                codes,
            } => {
                self.fold_codes(b, *codes, *width, *k, &mut fused)?;
                for c in 0..*k {
                    if fused.used[c / 64] >> (c % 64) & 1 == 1 {
                        let x = unbias(entries.get(b, c, "DICT entries")?);
                        if !i64_ok(t, x) {
                            return Err(format!("G12: {x} is not a value of {t:?}"));
                        }
                    }
                }
                fused.finish(self, fold_zone)?;
            }
            Data::DictText {
                k,
                fsst,
                offsets,
                bytes,
                width,
                codes,
                ..
            } => {
                self.fold_codes(b, *codes, *width, *k, &mut fused)?;
                self.check_dict_codes_canonical(b, *k, *width, *codes, &fused.used)?;
                offsets.check_full_padding(b, "DICT offsets")?;
                if offsets.width != width_of(bytes.len() as u64) {
                    return Err(format!(
                        "G7: DICT offsets: width {} not minimal",
                        offsets.width
                    ));
                }
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let is_text = t.physical() == PhysicalType::Text;
                let is_json = t.physical() == PhysicalType::Json;
                let mut lo = 0usize;
                if let Some(table) = fsst {
                    let mut first_buf: Vec<u8> = Vec::new();
                    let mut prev_buf: Vec<u8> = Vec::new();
                    let mut scratch: Vec<u8> = Vec::new();
                    let mut have_prev = false;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(format!(
                                "G9: DICT offsets: offsets {lo}..{hi_u64} of {total}"
                            ));
                        }
                        let hi = hi_u64 as usize;
                        let cur = table.decompress_slice(&data_bytes[lo..hi], &mut scratch)?;
                        check_text_bytes(t, cur)?;
                        if have_prev {
                            if !slice_lt(&prev_buf, cur) {
                                return Err(
                                    "G8: dictionary entries not strictly ascending".to_owned()
                                );
                            }
                        } else {
                            first_buf.extend_from_slice(cur);
                            have_prev = true;
                        }
                        prev_buf.clear();
                        prev_buf.extend_from_slice(cur);
                        lo = hi;
                        Ok(())
                    })?;
                    if let Some(z) = fold_zone {
                        let want = Zone::of_text_bytes(
                            have_prev.then_some(first_buf.as_slice()),
                            have_prev.then_some(prev_buf.as_slice()),
                            fused.nulls,
                        );
                        if &want != z {
                            return Err(format!("G13: the zone {z:?} is not the slot's {want:?}"));
                        }
                    }
                } else {
                    let mut first: Option<&[u8]> = None;
                    let mut prev: Option<&[u8]> = None;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(format!(
                                "G9: DICT offsets: offsets {lo}..{hi_u64} of {total}"
                            ));
                        }
                        let hi = hi_u64 as usize;
                        if is_text && hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                            return Err("G12: invalid UTF-8".to_owned());
                        }
                        let cur = &data_bytes[lo..hi];
                        if is_json {
                            check_text_bytes(t, cur)?;
                        }
                        if let Some(p) = prev {
                            if !slice_lt(p, cur) {
                                return Err(
                                    "G8: dictionary entries not strictly ascending".to_owned()
                                );
                            }
                        } else {
                            first = Some(cur);
                        }
                        prev = Some(cur);
                        lo = hi;
                        Ok(())
                    })?;
                    if is_text {
                        std::str::from_utf8(data_bytes)
                            .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                    }
                    if let Some(z) = fold_zone {
                        let want = Zone::of_text_bytes(first, prev, fused.nulls);
                        if &want != z {
                            return Err(format!("G13: the zone {z:?} is not the slot's {want:?}"));
                        }
                    }
                }
            }
            Data::Plain { offsets, bytes } => {
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let is_text = t.physical() == PhysicalType::Text;
                let is_json = t.physical() == PhysicalType::Json;
                let need_zone = fold_zone.is_some() && is_text;
                let mut min_slice: Option<&[u8]> = None;
                let mut max_slice: Option<&[u8]> = None;
                if self.q > 0 {
                    let mut lo = 0usize;
                    if need_zone {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(format!(
                                    "G9: PLAIN offsets: offsets {lo}..{hi_u64} of {total}"
                                ));
                            }
                            let hi = hi_u64 as usize;
                            if hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                                return Err("G12: invalid UTF-8".to_owned());
                            }
                            let s = &data_bytes[lo..hi];
                            match (min_slice, max_slice) {
                                (Some(m), Some(mx)) => {
                                    if slice_lt(s, m) {
                                        min_slice = Some(s);
                                    } else if slice_lt(mx, s) {
                                        max_slice = Some(s);
                                    }
                                }
                                _ => {
                                    min_slice = Some(s);
                                    max_slice = Some(s);
                                }
                            }
                            lo = hi;
                            Ok(())
                        })?;
                        std::str::from_utf8(data_bytes)
                            .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                    } else if is_text {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(format!(
                                    "G9: PLAIN offsets: offsets {lo}..{hi_u64} of {total}"
                                ));
                            }
                            let hi = hi_u64 as usize;
                            if hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                                return Err("G12: invalid UTF-8".to_owned());
                            }
                            lo = hi;
                            Ok(())
                        })?;
                        std::str::from_utf8(data_bytes)
                            .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                    } else if is_json {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(format!(
                                    "G9: PLAIN offsets: offsets {lo}..{hi_u64} of {total}"
                                ));
                            }
                            let hi = hi_u64 as usize;
                            check_text_bytes(t, &data_bytes[lo..hi])?;
                            lo = hi;
                            Ok(())
                        })?;
                    } else {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(format!(
                                    "G9: PLAIN offsets: offsets {lo}..{hi_u64} of {total}"
                                ));
                            }
                            lo = hi_u64 as usize;
                            Ok(())
                        })?;
                    }
                }
                self.check_plain_offsets_canonical(offsets, bytes)?;
                if let Some(z) = fold_zone {
                    let want = Zone::of_text_bytes(min_slice, max_slice, fused.nulls);
                    if &want != z {
                        return Err(format!("G13: the zone {z:?} is not the slot's {want:?}"));
                    }
                }
            }
            Data::Fsst {
                table,
                offsets,
                bytes,
            } => {
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let need_zone = fold_zone.is_some() && t.physical() == PhysicalType::Text;
                let mut min_buf: Vec<u8> = Vec::new();
                let mut max_buf: Vec<u8> = Vec::new();
                let mut have_minmax = false;
                let mut scratch: Vec<u8> = Vec::new();
                if self.q > 0 {
                    let mut lo = 0usize;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(format!(
                                "G9: FSST offsets: offsets {lo}..{hi_u64} of {total}"
                            ));
                        }
                        let hi = hi_u64 as usize;
                        let cur = table.decompress_slice(&data_bytes[lo..hi], &mut scratch)?;
                        check_text_bytes(t, cur)?;
                        if need_zone {
                            if have_minmax {
                                if slice_lt(cur, &min_buf) {
                                    min_buf.clear();
                                    min_buf.extend_from_slice(cur);
                                } else if slice_lt(&max_buf, cur) {
                                    max_buf.clear();
                                    max_buf.extend_from_slice(cur);
                                }
                            } else {
                                min_buf.extend_from_slice(cur);
                                max_buf.extend_from_slice(cur);
                                have_minmax = true;
                            }
                        }
                        lo = hi;
                        Ok(())
                    })?;
                }
                self.check_plain_offsets_canonical(offsets, bytes)?;
                if let Some(z) = fold_zone {
                    let want = Zone::of_text_bytes(
                        have_minmax.then_some(min_buf.as_slice()),
                        have_minmax.then_some(max_buf.as_slice()),
                        fused.nulls,
                    );
                    if &want != z {
                        return Err(format!("G13: the zone {z:?} is not the slot's {want:?}"));
                    }
                }
            }
            Data::RleI64 { .. } | Data::RleBool { .. } => {
                fused.finish(self, fold_zone)?;
            }
            Data::JsonShredded { subcols, residual } => {
                for sc in subcols.iter() {
                    sc.chunk.check_all(Some(&sc.zone), true)?;
                }
                if let Some(res) = residual {
                    res.check_all(None, false)?;
                    // Verify no row has a non-object residual alongside shredded values or
                    // overlapping keys between residual and shredded subcolumns (G12).
                    let mut sub_vals: Vec<(&str, Value)> = Vec::with_capacity(subcols.len());
                    for j in 0..self.q {
                        let res_v = res.get(j)?;
                        if let Value::Json(rj) = res_v {
                            sub_vals.clear();
                            for sc in subcols.iter() {
                                sub_vals.push((sc.path.as_ref(), sc.chunk.get(j)?));
                            }
                            reconstruct_json_row(&sub_vals, Some(&rj))
                                .map_err(|e| format!("G12: JsonShredded row {j}: {e}"))?;
                        }
                    }
                }
            }
        }
        // The zone's presence, after the chunk's own rules (as `check_zone` after `full`).
        if check_zone && zoned != zone.is_some() {
            return Err(format!("G13: the zone {zone:?} of a {t:?} slot"));
        }
        Ok(())
    }

    /// Folds all `q` dictionary codes into `fused` (G8 range, `used` bitmap, extremes),
    /// unpacking 64 codes at a time where possible.
    fn fold_codes(
        &self,
        b: &[u8],
        codes: usize,
        width: u8,
        k: usize,
        fused: &mut FusedCheck,
    ) -> Result<(), String> {
        let w = usize::from(width);
        let packed = &b[codes..codes + packed_len(self.q, width)];
        let mut j = 0usize;
        if (1..=32).contains(&w) && packed.len() >= 8 {
            let wide = (packed.len() - 8) * 8 / w + 1;
            let mut block = [0u64; FOR_BLOCK];
            while j + FOR_BLOCK <= self.q && j + FOR_BLOCK <= wide {
                unpack_block(&packed[j * w / 8..], w, &mut block);
                let (mut min, mut max) = (u64::MAX, 0u64);
                for &c in &block {
                    min = min.min(c);
                    max = max.max(c);
                }
                if max >= k as u64 {
                    return Err(format!("G8: code {max} of a dictionary of {k}"));
                }
                for &c in &block {
                    let c = c as usize;
                    fused.used[c / 64] |= 1 << (c % 64);
                }
                fused.fold_raw(min);
                fused.fold_raw(max);
                j += FOR_BLOCK;
            }
        }
        while j < self.q {
            fused.fold_code(self.code(b, codes, width, j, k)?);
            j += 1;
        }
        Ok(())
    }

    /// G13 for the decoded slot `col` (every put, in order).
    fn check_zone_of(&self, col: &Column, zone: Option<&Zone>) -> Result<(), String> {
        let values: Vec<Value> = (0..col.len())
            .map(|i| col.get(i))
            .filter(|v| *v != Value::Null)
            .collect();
        let refs: Vec<&Value> = values.iter().collect();
        let nulls = u32::try_from(self.puts - values.len()).expect("fits");
        let want = crate::colblock::zoned(self.spec.data_type).then(|| Zone::of(&refs, nulls));
        if want.as_ref() != zone {
            return Err(format!("G13: the zone {zone:?} is not the slot's {want:?}"));
        }
        Ok(())
    }

    /// G13: `zone` equals the zone of the slot's put values (tight bounds, NULL count, Text
    /// rounded up as C11). Decodes the chunk.
    ///
    /// # Errors
    ///
    /// G13, or a value rule of the decode.
    pub fn check_zone(&self, zone: Option<&Zone>) -> Result<(), String> {
        let mut col = Column::with_capacity(self.spec.data_type, self.puts);
        self.decode_range(0..self.puts, &mut col, None)?;
        self.check_zone_of(&col, zone)
    }

    fn body(&self) -> &[u8] {
        &self.bytes[..self.bytes.len() - 4]
    }

    /// How much was checked at construction.
    pub fn checked(&self) -> Checked {
        self.checked
    }

    /// The slot's column spec.
    pub fn spec(&self) -> ColumnSpec {
        self.spec
    }

    /// The encoding byte.
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Slots (the group's puts).
    pub fn len(&self) -> usize {
        self.puts
    }

    /// Whether the chunk has no slot.
    pub fn is_empty(&self) -> bool {
        self.puts == 0
    }

    /// Non-NULL slots.
    pub fn values(&self) -> usize {
        self.q
    }

    /// Whether this chunk contains any SQL NULL slots (`self.q < self.puts`).
    pub fn has_nulls(&self) -> bool {
        self.validity.is_some()
    }

    /// If this chunk uses [`Encoding::JsonShredded`], returns its typed subcolumns (aligned to
    /// the `self.values()` non-NULL parent JSON positions) and optional residual JSON chunk
    /// without reconstructing JSON strings (`ADR-0049`).
    pub fn shredded_parts(&self) -> Option<(Vec<ShreddedSubcolRef<'_>>, Option<&ValueChunk>)> {
        let Data::JsonShredded { subcols, residual } = &self.data else {
            return None;
        };
        let parts = subcols
            .iter()
            .map(|sc| ShreddedSubcolRef {
                path: sc.path.as_ref(),
                data_type: sc.data_type,
                chunk: &sc.chunk,
            })
            .collect();
        Some((parts, residual.as_deref()))
    }

    /// Decodes all `self.len()` slots of this chunk into a [`Column`], preserving dictionary
    /// encoding (`ColumnVec::Dict`) when this is a dictionary-encoded text chunk so callers can
    /// operate directly on integer codes without copying strings.
    ///
    /// # Errors
    ///
    /// Returns a corruption reason string if decoding fails any structural or value check.
    pub fn decode_all_column(&self) -> Result<Column, String> {
        let dict = self.text_dict()?;
        let mut col = match &dict {
            Some(d) => d.column(self.puts),
            None => Column::with_capacity(self.spec.data_type, self.puts),
        };
        match &dict {
            Some(d) => self.decode_codes(0..self.puts, d, &mut col, None)?,
            None => self.decode_range(0..self.puts, &mut col, None)?,
        }
        Ok(col)
    }

    /// The chunk's bytes, CRC included.
    pub fn encoded_len(&self) -> usize {
        self.bytes.len()
    }

    /// Extra heap bytes held by parsed chunk metadata beyond `bytes` and `rank`
    /// (FSST tables, shredded JSON subcolumn chunks and zones).
    #[must_use]
    pub fn extra_heap_bytes(&self) -> usize {
        match &self.data {
            Data::Fsst { .. } | Data::DictText { fsst: Some(_), .. } => {
                std::mem::size_of::<FsstTable>() + 2 * std::mem::size_of::<usize>()
            }
            Data::JsonShredded { subcols, residual } => {
                let mut total = subcols.len() * std::mem::size_of::<ShreddedSubcol>()
                    + 2 * std::mem::size_of::<usize>();
                for sc in subcols.iter() {
                    total += sc.path.len()
                        + 2 * std::mem::size_of::<usize>()
                        + sc.chunk.encoded_len()
                        + 4 * sc.chunk.len().div_ceil(RANK_SLOTS)
                        + sc.chunk.extra_heap_bytes();
                }
                if let Some(res) = residual {
                    total += std::mem::size_of::<ValueChunk>()
                        + 2 * std::mem::size_of::<usize>()
                        + res.encoded_len()
                        + 4 * res.len().div_ceil(RANK_SLOTS)
                        + res.extra_heap_bytes();
                }
                total
            }
            _ => 0,
        }
    }

    /// Whether slot `i` holds a value.
    ///
    /// # Panics
    ///
    /// If `i ≥ len()`.
    pub fn is_valid(&self, i: usize) -> bool {
        assert!(i < self.puts, "slot {i} of {}", self.puts);
        self.validity.is_none_or(|v| bit(self.body(), v * 8 + i))
    }

    /// The data index of slot `i` (non-NULL slots before it).
    fn data_index(&self, i: usize) -> usize {
        let Some(v) = self.validity else {
            return i;
        };
        let b = self.body();
        let blk = i / RANK_SLOTS;
        let mut n = self.rank[blk] as usize;
        let from = v + blk * RANK_SLOTS / 8;
        let to = v + i / 8;
        n += b[from..to]
            .iter()
            .map(|x| x.count_ones() as usize)
            .sum::<usize>();
        let rem = i % 8;
        if rem > 0 {
            n += (b[to] & ((1u8 << rem) - 1)).count_ones() as usize;
        }
        n
    }

    /// Slot `i`'s value: O(1) for every encoding (RLE, item A8: O(log runs)). The value itself
    /// is checked (type range, UTF-8, canonical JSON, code < k).
    ///
    /// # Errors
    ///
    /// A V rule (G8, G9, G12, G16).
    ///
    /// # Panics
    ///
    /// If `i ≥ len()`.
    pub fn get(&self, i: usize) -> Result<Value, String> {
        if !self.is_valid(i) {
            return Ok(Value::Null);
        }
        let b = self.body();
        let t = self.spec.data_type;
        let j = self.data_index(i);
        match &self.data {
            Data::For(h) => {
                let x = unbias(
                    h.base
                        .checked_add(h.delta(b, j))
                        .ok_or_else(|| "G7: FOR: base + delta overflows".to_owned())?,
                );
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                Ok(Value::from_physical(t, Physical::I64(x)))
            }
            Data::Float(at) => {
                let bits = u64::from_le_bytes(b[at + 8 * j..at + 8 * j + 8].try_into().expect("8"));
                let x = F64::new(f64::from_bits(bits));
                if x.get().to_bits() != bits {
                    return Err("G12: float not canonical".to_owned());
                }
                Ok(Value::Float64(x))
            }
            Data::Bool(at) => Ok(Value::Bool(bit(b, at * 8 + j))),
            Data::DictI64 {
                k,
                entries,
                width,
                codes,
            } => {
                let code = self.code(b, *codes, *width, j, *k)?;
                let x = unbias(entries.get(b, code, "DICT entries")?);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                Ok(Value::from_physical(t, Physical::I64(x)))
            }
            Data::DictText {
                k,
                fsst,
                offsets,
                bytes,
                width,
                codes,
                ..
            } => {
                let code = self.code(b, *codes, *width, j, *k)?;
                let raw = slice_at(b, offsets, bytes, code, "DICT offsets")?;
                if let Some(table) = fsst {
                    let mut buf = Vec::new();
                    table.decompress_into(raw, &mut buf)?;
                    text_value(t, &buf)
                } else {
                    text_value(t, raw)
                }
            }
            Data::Plain { offsets, bytes } => {
                text_value(t, slice_at(b, offsets, bytes, j, "PLAIN offsets")?)
            }
            Data::RleI64 { runs, ends, values } => {
                let run = rle_run_of(b, ends, *runs, j)?;
                let x = unbias(values.get(b, run, "RLE values")?);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                Ok(Value::from_physical(t, Physical::I64(x)))
            }
            Data::RleBool { runs, ends, first } => {
                let run = rle_run_of(b, ends, *runs, j)?;
                Ok(Value::Bool(*first ^ (run & 1 == 1)))
            }
            Data::Fsst {
                table,
                offsets,
                bytes,
            } => {
                let raw = slice_at(b, offsets, bytes, j, "FSST offsets")?;
                let mut buf = Vec::new();
                table.decompress_into(raw, &mut buf)?;
                text_value(t, &buf)
            }
            Data::JsonShredded { subcols, residual } => {
                Self::reconstruct_shredded_at(subcols, residual.as_deref(), j).map(Value::Json)
            }
        }
    }

    fn reconstruct_shredded_at(
        subcols: &[ShreddedSubcol],
        residual: Option<&ValueChunk>,
        j: usize,
    ) -> Result<Json, String> {
        let mut sub_vals = Vec::with_capacity(subcols.len().min(16));
        for sc in subcols {
            if sc.chunk.is_valid(j) {
                sub_vals.push((sc.path.as_ref(), sc.chunk.get(j)?));
            }
        }
        let res_val = match residual {
            Some(r) if r.is_valid(j) => Some(r.get(j)?),
            _ => None,
        };
        let res_ref = match &res_val {
            Some(Value::Json(rj)) => Some(rj),
            _ => None,
        };
        reconstruct_json_row(&sub_vals, res_ref).map_err(|e| format!("G12: JsonShredded: {e}"))
    }

    /// Appends data value `j` (a non-NULL slot) to a column's parts (`Column::raw_parts_mut`;
    /// the caller checks the column), checked, folding it into `fused`. On an error nothing is
    /// appended.
    #[allow(clippy::too_many_lines)]
    fn push_value(
        &self,
        j: usize,
        data: &mut ColumnVec,
        validity: &mut Vec<bool>,
        fused: Option<&mut FusedCheck>,
    ) -> Result<(), String> {
        let b = self.body();
        let t = self.spec.data_type;
        match (&self.data, &mut *data) {
            (Data::For(h), ColumnVec::Int64(v)) => {
                let d = h.delta(b, j);
                let raw = h
                    .base
                    .checked_add(d)
                    .ok_or_else(|| "G7: FOR: base + delta overflows".to_owned())?;
                let x = unbias(raw);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                if let Some(f) = fused {
                    f.fold_raw(d);
                }
                v.push(x);
            }
            (Data::Float(at), ColumnVec::Float64(v)) => {
                let bits = u64::from_le_bytes(b[at + 8 * j..at + 8 * j + 8].try_into().expect("8"));
                let x = F64::new(f64::from_bits(bits));
                if x.get().to_bits() != bits {
                    return Err("G12: float not canonical".to_owned());
                }
                if let Some(f) = fused {
                    f.fmin = Some(f.fmin.map_or(x, |m| m.min(x)));
                    f.fmax = Some(f.fmax.map_or(x, |m| m.max(x)));
                }
                v.push(x);
            }
            (Data::Bool(at), ColumnVec::Bool(v)) => {
                let x = bit(b, at * 8 + j);
                if let Some(f) = fused {
                    f.any_true |= x;
                    f.any_false |= !x;
                }
                v.push(x);
            }
            (
                Data::DictI64 {
                    k,
                    entries,
                    width,
                    codes,
                },
                ColumnVec::Int64(v),
            ) => {
                let code = self.code(b, *codes, *width, j, *k)?;
                let x = unbias(entries.get(b, code, "DICT entries")?);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                if let Some(f) = fused {
                    f.fold_code(code);
                }
                v.push(x);
            }
            (
                Data::DictText {
                    k,
                    fsst,
                    offsets,
                    bytes,
                    width,
                    codes,
                    ..
                },
                _,
            ) => {
                let code = self.code(b, *codes, *width, j, *k)?;
                let raw = slice_at(b, offsets, bytes, code, "DICT offsets")?;
                let value = if let Some(table) = fsst {
                    let mut buf = Vec::new();
                    table.decompress_into(raw, &mut buf)?;
                    text_value(t, &buf)?
                } else {
                    text_value(t, raw)?
                };
                if let Some(f) = fused {
                    f.fold_code(code);
                }
                validity.push(data.push_value(&value));
                return Ok(());
            }
            (Data::Plain { offsets, bytes }, _) => {
                // G9 per value: each pair of offsets is checked, so a whole decode (or a
                // completed fused check) covers every pair.
                let raw = slice_at(b, offsets, bytes, j, "PLAIN offsets")?;
                let value = text_value(t, raw)?;
                validity.push(data.push_value(&value));
                return Ok(());
            }
            (Data::RleI64 { runs, ends, values }, ColumnVec::Int64(v)) => {
                let run = rle_run_of(b, ends, *runs, j)?;
                let x = unbias(values.get(b, run, "RLE values")?);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                v.push(x);
            }
            (Data::RleBool { runs, ends, first }, ColumnVec::Bool(v)) => {
                let run = rle_run_of(b, ends, *runs, j)?;
                v.push(*first ^ (run & 1 == 1));
            }
            (
                Data::Fsst {
                    table,
                    offsets,
                    bytes,
                },
                _,
            ) => {
                let raw = slice_at(b, offsets, bytes, j, "FSST offsets")?;
                let mut buf = Vec::new();
                table.decompress_into(raw, &mut buf)?;
                let value = text_value(t, &buf)?;
                validity.push(data.push_value(&value));
                return Ok(());
            }
            (Data::JsonShredded { subcols, residual }, _) => {
                let json = Self::reconstruct_shredded_at(subcols, residual.as_deref(), j)?;
                validity.push(data.push_value(&Value::Json(json)));
                return Ok(());
            }
            (d, c) => unreachable!("chunk data {d:?} into column {c:?}"),
        }
        validity.push(true);
        Ok(())
    }

    fn code(&self, b: &[u8], codes: usize, width: u8, j: usize, k: usize) -> Result<usize, String> {
        let code = unpack_one(&b[codes..codes + packed_len(self.q, width)], width, j) as usize;
        if code >= k {
            return Err(format!("G8: code {code} of a dictionary of {k}"));
        }
        Ok(code)
    }

    /// Dictionary entry `code` as a value (`code < k`).
    fn dict_entry(&self, b: &[u8], code: usize) -> Result<Value, String> {
        let t = self.spec.data_type;
        match &self.data {
            Data::DictI64 { entries, .. } => {
                i64_value(t, unbias(entries.get(b, code, "DICT entries")?))
            }
            Data::DictText {
                fsst,
                offsets,
                bytes,
                ..
            } => {
                let raw = slice_at(b, offsets, bytes, code, "DICT offsets")?;
                if let Some(table) = fsst {
                    let mut buf = Vec::new();
                    table.decompress_into(raw, &mut buf)?;
                    text_value(t, &buf)
                } else {
                    text_value(t, raw)
                }
            }
            _ => unreachable!("a dictionary entry of a {:?} chunk", self.encoding),
        }
    }

    /// Full canonical check of RLE run ends: FOR canonical, strictly ascending, `0 < ends[0]`,
    /// `ends[runs - 1] == q`.
    fn check_rle_ends_full(&self, b: &[u8], runs: usize, ends: &ForHdr) -> Result<(), String> {
        ends.check_full(b, "RLE ends")?;
        let mut prev = 0u64;
        for r in 0..runs {
            let e = ends.get(b, r, "RLE ends")?;
            if e <= prev || e > self.q as u64 {
                return Err(format!("G7: RLE ends not strictly ascending at run {r}"));
            }
            prev = e;
        }
        if prev != self.q as u64 {
            return Err(format!("G7: RLE last end {prev} != {}", self.q));
        }
        Ok(())
    }

    /// Full canonical check of an `I64` RLE chunk: canonical ends + values, merged adjacent runs,
    /// G12 type range. Returns `(min_value, max_value)` for G13 zone verification.
    fn check_rle_i64_full(
        &self,
        b: &[u8],
        runs: usize,
        ends: &ForHdr,
        values: &ForHdr,
    ) -> Result<(Value, Value), String> {
        self.check_rle_ends_full(b, runs, ends)?;
        values.check_full(b, "RLE values")?;
        let t = self.spec.data_type;
        let mut prev_raw: Option<u64> = None;
        let mut max_raw = 0u64;
        for r in 0..runs {
            let raw = values.get(b, r, "RLE values")?;
            if prev_raw == Some(raw) {
                return Err("G7: RLE adjacent runs have equal values".to_owned());
            }
            let x = unbias(raw);
            if !i64_ok(t, x) {
                return Err(format!("G12: {x} is not a value of {t:?}"));
            }
            prev_raw = Some(raw);
            max_raw = max_raw.max(raw);
        }
        let lo = i64_value(t, unbias(values.base))?;
        let hi = i64_value(t, unbias(max_raw))?;
        Ok((lo, hi))
    }

    /// Checks G8 code width, G7 code padding bits, and that every dictionary entry `0..k` is used.
    fn check_dict_codes_canonical(
        &self,
        b: &[u8],
        k: usize,
        width: u8,
        codes: usize,
        used: &[u64],
    ) -> Result<(), String> {
        if width != width_of((k - 1) as u64) {
            return Err(format!("G8: code width {width} for {k} entries"));
        }
        let packed = &b[codes..codes + packed_len(self.q, width)];
        let rem = (self.q * usize::from(width)) % 8;
        if rem != 0 && packed.last().is_some_and(|x| x >> rem != 0) {
            return Err("G7: DICT codes: padding bits".to_owned());
        }
        let full = k / 64;
        let rem_bits = k % 64;
        let all_used = used[..full].iter().all(|&w| w == u64::MAX)
            && (rem_bits == 0 || {
                let mask = (1u64 << rem_bits) - 1;
                (used[full] & mask) == mask
            });
        if !all_used {
            return Err("G8: a dictionary entry is unused".to_owned());
        }
        Ok(())
    }

    /// G8's full part: every entry used (`used`, or a scan of the codes), entries strictly
    /// ascending, the code width `width_of(k − 1)`, the entries' FOR canonical (G7), and for
    /// Text and Json the offsets non-decreasing (G9).
    fn check_dict_full(&self, b: &[u8], used: Option<&[u64]>) -> Result<(), String> {
        let (k, width, codes) = match &self.data {
            Data::DictI64 {
                k, width, codes, ..
            }
            | Data::DictText {
                k, width, codes, ..
            } => (*k, *width, *codes),
            _ => unreachable!("not a dictionary"),
        };
        let scanned;
        let used = if let Some(u) = used {
            u
        } else {
            let mut u = vec![0u64; k.div_ceil(64)];
            for j in 0..self.q {
                let c = self.code(b, codes, width, j, k)?;
                u[c / 64] |= 1 << (c % 64);
            }
            scanned = u;
            &scanned
        };
        self.check_dict_codes_canonical(b, k, width, codes, used)?;
        match &self.data {
            Data::DictI64 { entries, .. } => {
                entries.check_full(b, "DICT entries")?;
                for c in 1..k {
                    if entries.get(b, c - 1, "DICT entries")?
                        >= entries.get(b, c, "DICT entries")?
                    {
                        return Err("G8: dictionary entries not strictly ascending".to_owned());
                    }
                }
            }
            Data::DictText {
                fsst,
                offsets,
                bytes,
                ..
            } => {
                offsets.check_full_padding(b, "DICT offsets")?;
                if offsets.width != width_of(bytes.len() as u64) {
                    return Err(format!(
                        "G7: DICT offsets: width {} not minimal",
                        offsets.width
                    ));
                }
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let mut lo = 0usize;
                if let Some(table) = fsst {
                    let mut prev_buf = Vec::new();
                    let mut cur_buf = Vec::new();
                    let mut have_prev = false;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(format!(
                                "G9: DICT offsets: offsets {lo}..{hi_u64} of {total}"
                            ));
                        }
                        let hi = hi_u64 as usize;
                        table.decompress_into(&data_bytes[lo..hi], &mut cur_buf)?;
                        if have_prev && !slice_lt(&prev_buf, &cur_buf) {
                            return Err("G8: dictionary entries not strictly ascending".to_owned());
                        }
                        have_prev = true;
                        std::mem::swap(&mut prev_buf, &mut cur_buf);
                        lo = hi;
                        Ok(())
                    })?;
                } else {
                    let mut prev: Option<&[u8]> = None;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(format!(
                                "G9: DICT offsets: offsets {lo}..{hi_u64} of {total}"
                            ));
                        }
                        let hi = hi_u64 as usize;
                        let cur = &data_bytes[lo..hi];
                        if let Some(p) = prev
                            && !slice_lt(p, cur)
                        {
                            return Err("G8: dictionary entries not strictly ascending".to_owned());
                        }
                        prev = Some(cur);
                        lo = hi;
                        Ok(())
                    })?;
                }
            }
            _ => unreachable!("not a dictionary"),
        }
        Ok(())
    }

    /// G7 and G9 of a PLAIN chunk's offsets (canonical FOR; non-decreasing per value is folded).
    fn check_plain_offsets_canonical(
        &self,
        offsets: &ForHdr,
        bytes: &Range<usize>,
    ) -> Result<(), String> {
        let b = self.body();
        offsets.check_full_padding(b, "PLAIN offsets")?;
        // First 0 (structural) and last the byte count: base 0 is the minimum, and the width is
        // minimal iff it is the byte count's width.
        if offsets.width != width_of(bytes.len() as u64) {
            return Err(format!(
                "G7: PLAIN offsets: width {} not minimal",
                offsets.width
            ));
        }
        Ok(())
    }

    /// Appends slots `r` to `out`, typed, with validity. Every value is checked as it is
    /// decoded (V rules, a checked `base + delta`). With `fused`, the slice is folded into it in
    /// the same loop. A slice that does not start at the check's next expected slot abandons it.
    ///
    /// # Errors
    ///
    /// A V rule; a fold's F violation is reported by [`FusedCheck::finish`].
    ///
    /// # Panics
    ///
    /// If `r` is not within `0..len()`.
    pub fn decode_range(
        &self,
        r: Range<usize>,
        out: &mut Column,
        mut fused: Option<&mut FusedCheck>,
    ) -> Result<(), String> {
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        let folding = match fused.as_deref_mut() {
            Some(f) => f.begin(&r),
            None => false,
        };
        let end = r.end;
        // Phase 29a: the parts in place; the column is checked (debug builds) before each return.
        let (data, validity) = out.raw_parts_mut();
        // Phase 25a item A10 (decision 18, the one lever): a FOR slot without NULLs unpacks
        // word-wise, one unaligned 8-byte load per value instead of a loop over its bytes.
        if self.validity.is_none()
            && let (Data::For(h), ColumnVec::Int64(v)) = (&self.data, &mut *data)
        {
            let before = v.len();
            v.reserve(r.len());
            let base = h.base;
            let f = if folding { fused.as_deref_mut() } else { None };
            let result = self.unpack_for(h, r, f, |_, deltas| {
                v.extend(deltas.iter().map(|d| unbias(base.wrapping_add(*d))));
            });
            validity.extend(std::iter::repeat_n(true, v.len() - before));
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        // A BOOL or FLOAT slot without NULLs: its bits or bytes read in one loop, as the
        // values one by one (G12 a float, the fold of the extremes or of the two values).
        if self.validity.is_none() {
            let b = self.body();
            match (&self.data, &mut *data) {
                (Data::Bool(at), ColumnVec::Bool(v)) => {
                    let bits = &b[*at..];
                    let (mut any_true, mut any_false) = (false, false);
                    v.extend(r.clone().map(|i| {
                        let x = bits[i / 8] >> (i % 8) & 1 == 1;
                        any_true |= x;
                        any_false |= !x;
                        x
                    }));
                    validity.extend(std::iter::repeat_n(true, r.len()));
                    if folding && let Some(f) = fused {
                        f.any_true |= any_true;
                        f.any_false |= any_false;
                        f.folded(end, true);
                    }
                    out.debug_assert_parts();
                    return Ok(());
                }
                (Data::Float(at), ColumnVec::Float64(v)) => {
                    let before = v.len();
                    let bytes = &b[at + 8 * r.start..at + 8 * r.end];
                    let mut extremes: Option<(F64, F64)> = None;
                    let mut result = Ok(());
                    v.reserve(r.len());
                    for word in bytes.as_chunks::<8>().0 {
                        let bits = u64::from_le_bytes(*word);
                        let x = F64::new(f64::from_bits(bits));
                        if x.get().to_bits() != bits {
                            result = Err("G12: float not canonical".to_owned());
                            break;
                        }
                        extremes = Some(extremes.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))));
                        v.push(x);
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        if let Some((lo, hi)) = extremes {
                            f.fmin = Some(f.fmin.map_or(lo, |m| m.min(lo)));
                            f.fmax = Some(f.fmax.map_or(hi, |m| m.max(hi)));
                        }
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::RleI64 { runs, ends, values }, ColumnVec::Int64(v)) => {
                    let before = v.len();
                    v.reserve(r.len());
                    let t = self.spec.data_type;
                    let mut result = Ok(());
                    let mut pos = r.start;
                    if pos < r.end {
                        match rle_run_of(b, ends, *runs, pos) {
                            Ok(mut run) => {
                                while pos < r.end {
                                    if run >= *runs {
                                        result = Err("G7: RLE run out of bounds".to_owned());
                                        break;
                                    }
                                    let run_end = match ends.get(b, run, "RLE ends") {
                                        Ok(e) => e as usize,
                                        Err(e) => {
                                            result = Err(e);
                                            break;
                                        }
                                    };
                                    if run_end <= pos || run_end > self.q {
                                        result =
                                            Err("G7: RLE ends not strictly ascending".to_owned());
                                        break;
                                    }
                                    let raw = match values.get(b, run, "RLE values") {
                                        Ok(w) => w,
                                        Err(e) => {
                                            result = Err(e);
                                            break;
                                        }
                                    };
                                    let x = unbias(raw);
                                    if !i64_ok(t, x) {
                                        result = Err(format!("G12: {x} is not a value of {t:?}"));
                                        break;
                                    }
                                    let take = run_end.min(r.end) - pos;
                                    v.extend(std::iter::repeat_n(x, take));
                                    pos += take;
                                    run += 1;
                                }
                            }
                            Err(e) => result = Err(e),
                        }
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                (Data::RleBool { runs, ends, first }, ColumnVec::Bool(v)) => {
                    let before = v.len();
                    v.reserve(r.len());
                    let mut result = Ok(());
                    let mut pos = r.start;
                    if pos < r.end {
                        match rle_run_of(b, ends, *runs, pos) {
                            Ok(mut run) => {
                                while pos < r.end {
                                    if run >= *runs {
                                        result = Err("G7: RLE run out of bounds".to_owned());
                                        break;
                                    }
                                    let run_end = match ends.get(b, run, "RLE ends") {
                                        Ok(e) => e as usize,
                                        Err(e) => {
                                            result = Err(e);
                                            break;
                                        }
                                    };
                                    if run_end <= pos || run_end > self.q {
                                        result =
                                            Err("G7: RLE ends not strictly ascending".to_owned());
                                        break;
                                    }
                                    let val = *first ^ (run & 1 == 1);
                                    let take = run_end.min(r.end) - pos;
                                    v.extend(std::iter::repeat_n(val, take));
                                    pos += take;
                                    run += 1;
                                }
                            }
                            Err(e) => result = Err(e),
                        }
                    }
                    validity.extend(std::iter::repeat_n(true, v.len() - before));
                    if folding && let Some(f) = fused {
                        f.folded(end, result.is_ok());
                    }
                    out.debug_assert_parts();
                    return result;
                }
                _ => {}
            }
        }
        if let Data::Fsst {
            table,
            offsets,
            bytes,
        } = &self.data
        {
            let b = self.body();
            let t = self.spec.data_type;
            let mut j = if r.start < self.puts {
                self.data_index(r.start)
            } else {
                self.q
            };
            let mut scratch = Vec::new();
            let mut result = Ok(());
            for i in r {
                if !self.is_valid(i) {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.nulls += 1;
                    }
                    validity.push(data.push_value(&Value::Null));
                    continue;
                }
                let step = slice_at(b, offsets, bytes, j, "FSST offsets").and_then(|raw| {
                    let dec = table.decompress_slice(raw, &mut scratch)?;
                    text_value(t, dec)
                });
                match step {
                    Ok(val) => {
                        validity.push(data.push_value(&val));
                        j += 1;
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        if let Data::JsonShredded { subcols, residual } = &self.data {
            let j_start = if r.start < self.puts {
                self.data_index(r.start)
            } else {
                self.q
            };
            let j_end = if r.end < self.puts {
                self.data_index(r.end)
            } else {
                self.q
            };
            let dense_len = j_end - j_start;
            let mut decoded_subs: Vec<Column> = Vec::with_capacity(subcols.len());
            let mut result = Ok(());
            if dense_len > 0 {
                for sc in subcols.iter() {
                    let mut c = Column::with_capacity(sc.data_type, dense_len);
                    if let Err(e) = sc.chunk.decode_range(j_start..j_end, &mut c, None) {
                        result = Err(e);
                        break;
                    }
                    decoded_subs.push(c);
                }
            }
            let decoded_res = if result.is_ok() && dense_len > 0 {
                match residual {
                    Some(res_chunk) => {
                        let mut c = Column::with_capacity(DataType::Json, dense_len);
                        match res_chunk.decode_range(j_start..j_end, &mut c, None) {
                            Ok(()) => Some(c),
                            Err(e) => {
                                result = Err(e);
                                None
                            }
                        }
                    }
                    None => None,
                }
            } else {
                None
            };
            if result.is_ok() {
                let mut sub_vals: Vec<(&str, Value)> = Vec::with_capacity(subcols.len());
                let mut local_j = 0usize;
                for i in r {
                    if !self.is_valid(i) {
                        if folding && let Some(f) = fused.as_deref_mut() {
                            f.nulls += 1;
                        }
                        validity.push(data.push_value(&Value::Null));
                        continue;
                    }
                    sub_vals.clear();
                    for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                        if col.validity()[local_j] {
                            sub_vals.push((sc.path.as_ref(), col.get(local_j)));
                        }
                    }
                    let res_v = decoded_res
                        .as_ref()
                        .filter(|c| c.validity()[local_j])
                        .map(|c| c.get(local_j));
                    let res_ref = match &res_v {
                        Some(Value::Json(rj)) => Some(rj),
                        _ => None,
                    };
                    match reconstruct_json_row(&sub_vals, res_ref)
                        .map_err(|e| format!("G12: JsonShredded: {e}"))
                    {
                        Ok(json) => {
                            validity.push(data.push_value(&Value::Json(json)));
                            local_j += 1;
                        }
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        let mut j = if r.start < self.puts {
            self.data_index(r.start)
        } else {
            self.q
        };
        // A DICT Text/Json/Bytes slot (plain or FSST): reuse one scratch buffer and memoize
        // entries when `k <= r.len()` so each dictionary entry is decompressed and checked once.
        if let Data::DictText {
            k,
            fsst,
            offsets,
            bytes,
            width,
            codes,
            ..
        } = &self.data
            && (fsst.is_some() || *k <= r.len())
        {
            let b = self.body();
            let t = self.spec.data_type;
            let use_memo = *k <= r.len();
            let mut memo: Vec<Option<Value>> = if use_memo { vec![None; *k] } else { Vec::new() };
            let mut scratch = Vec::new();
            validity.reserve(r.len());
            let mut result = Ok(());
            for i in r {
                if !self.is_valid(i) {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.nulls += 1;
                    }
                    validity.push(data.push_value(&Value::Null));
                    continue;
                }
                let code = match self.code(b, *codes, *width, j, *k) {
                    Ok(c) => c,
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                };
                if folding && let Some(f) = fused.as_deref_mut() {
                    f.fold_code(code);
                }
                if use_memo {
                    if memo[code].is_none() {
                        let decoded =
                            slice_at(b, offsets, bytes, code, "DICT offsets").and_then(|raw| {
                                if let Some(table) = fsst {
                                    let dec = table.decompress_slice(raw, &mut scratch)?;
                                    text_value(t, dec)
                                } else {
                                    text_value(t, raw)
                                }
                            });
                        match decoded {
                            Ok(val) => memo[code] = Some(val),
                            Err(e) => {
                                result = Err(e);
                                break;
                            }
                        }
                    }
                    let val = memo[code].as_ref().expect("populated");
                    validity.push(data.push_value(val));
                } else {
                    let decoded =
                        slice_at(b, offsets, bytes, code, "DICT offsets").and_then(|raw| {
                            if let Some(table) = fsst {
                                let dec = table.decompress_slice(raw, &mut scratch)?;
                                text_value(t, dec)
                            } else {
                                text_value(t, raw)
                            }
                        });
                    match decoded {
                        Ok(val) => validity.push(data.push_value(&val)),
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                j += 1;
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        // A DICT Int64 slot over at least as many slots as entries: each entry used is decoded
        // and checked (G12) once, its value shared by the slots holding it.
        if let (
            Data::DictI64 {
                k,
                entries,
                width,
                codes,
            },
            ColumnVec::Int64(v),
        ) = (&self.data, &mut *data)
            && *k <= r.len()
        {
            let b = self.body();
            let t = self.spec.data_type;
            let mut memo: Vec<Option<i64>> = vec![None; *k];
            v.reserve(r.len());
            validity.reserve(r.len());
            let mut result = Ok(());
            for i in r {
                if !self.is_valid(i) {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.nulls += 1;
                    }
                    v.push(0); // a NULL slot's placeholder, as `ColumnVec::push_value`
                    validity.push(false);
                    continue;
                }
                let x = self.code(b, *codes, *width, j, *k).and_then(|code| {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.fold_code(code);
                    }
                    match memo[code] {
                        Some(x) => Ok(x),
                        None => {
                            let x = unbias(entries.get(b, code, "DICT entries")?);
                            if !i64_ok(t, x) {
                                return Err(format!("G12: {x} is not a value of {t:?}"));
                            }
                            memo[code] = Some(x);
                            Ok(x)
                        }
                    }
                });
                match x {
                    Ok(x) => {
                        v.push(x);
                        validity.push(true);
                        j += 1;
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if folding && let Some(f) = fused {
                f.folded(end, result.is_ok());
            }
            out.debug_assert_parts();
            return result;
        }
        let mut result = Ok(());
        for i in r {
            let valid = self.is_valid(i);
            let f = if folding { fused.as_deref_mut() } else { None };
            if valid {
                if let Err(e) = self.push_value(j, data, validity, f) {
                    result = Err(e);
                    break;
                }
                j += 1;
            } else {
                if let Some(f) = f {
                    f.nulls += 1;
                }
                validity.push(data.push_value(&Value::Null));
            }
        }
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        out.debug_assert_parts();
        result
    }

    /// Unpacks the deltas of slots `r` of a FOR slot without NULLs, checks them (G7: no
    /// overflow; G12: the type's range), folds them into `fused` and hands them to `each` in
    /// runs: the first slot of the run and its deltas, every `base + delta` a value of the type.
    ///
    /// The deltas are unpacked 64 at a time by a routine of their width where their 8-byte
    /// windows lie inside the packed bytes, and a run is checked by its extreme deltas: the
    /// bias keeps the order of `i64`, so the extremes decide G7 and G12 for all of it, and they
    /// are what the fused check folds. A run that fails is read again value by value, so the
    /// violation is reported at its value, after the values before it.
    fn unpack_for(
        &self,
        h: &ForHdr,
        r: Range<usize>,
        mut fused: Option<&mut FusedCheck>,
        mut each: impl FnMut(usize, &[u64]),
    ) -> Result<(), String> {
        let b = self.body();
        let t = self.spec.data_type;
        let (lo, hi) = t.i64_range().expect("a FOR slot is of an I64 type");
        let packed = h.packed(b);
        let w = usize::from(h.width);
        let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        // Values whose 8-byte window lies inside the packed bytes (the rest byte-wise).
        let wide = if w == 0 {
            self.puts
        } else if w > 56 || packed.len() < 8 {
            0
        } else {
            (packed.len().saturating_sub(8) * 8 / w + 1).min(self.puts)
        };
        let trusted = self.checked == Checked::Full && fused.is_none();
        let mut deltas = [0u64; FOR_BLOCK];
        let mut i = r.start;
        while i < r.end {
            // To a multiple of 8 slots (a whole byte of any width), then whole blocks.
            let n = if !i.is_multiple_of(8) {
                (8 - i % 8).min(r.end - i)
            } else {
                (r.end - i).min(FOR_BLOCK)
            };
            if i + n <= wide {
                if w == 0 {
                    deltas[..n].fill(0);
                } else if n == FOR_BLOCK {
                    unpack_block(&packed[i * w / 8..], w, &mut deltas);
                } else {
                    for (k, d) in deltas[..n].iter_mut().enumerate() {
                        let bit = (i + k) * w;
                        let o = bit / 8;
                        let word =
                            u64::from_le_bytes(packed[o..o + 8].try_into().expect("8 bytes"));
                        *d = (word >> (bit % 8)) & mask;
                    }
                }
                // A fully checked chunk's values are of the type and its sums do not
                // overflow (G7, G12 at its check): nothing to test or fold again.
                if trusted {
                    each(i, &deltas[..n]);
                    i += n;
                    continue;
                }
                let (mut min, mut max) = (u64::MAX, 0u64);
                for d in &deltas[..n] {
                    min = min.min(*d);
                    max = max.max(*d);
                }
                if let Some(top) = h.base.checked_add(max)
                    && unbias(h.base + min) >= lo
                    && unbias(top) <= hi
                {
                    if let Some(f) = fused.as_deref_mut() {
                        f.fold_raw(min);
                        f.fold_raw(max);
                    }
                    each(i, &deltas[..n]);
                    i += n;
                    continue;
                }
            }
            for i in i..i + n {
                let d = h.delta(b, i);
                let Some(raw) = h.base.checked_add(d) else {
                    return Err("G7: FOR: base + delta overflows".to_owned());
                };
                let x = unbias(raw);
                if x < lo || x > hi {
                    return Err(format!("G12: {x} is not a value of {t:?}"));
                }
                if let Some(f) = fused.as_deref_mut() {
                    f.fold_raw(d);
                }
                each(i, &[d]);
            }
            i += n;
        }
        Ok(())
    }

    /// Whether [`ValueChunk::select_i64`] reads this chunk: a FOR slot without NULLs.
    pub fn selects_i64(&self) -> bool {
        self.validity.is_none() && matches!(self.data, Data::For(_))
    }

    /// Phase 27 item 27a/2 (lever L1, the code-domain filter): over slots `r` of a FOR slot
    /// without NULLs ([`ValueChunk::selects_i64`]), appends to `kept` the offset `i − r.start`
    /// of every slot whose value lies in `lo..=hi`, and the value to `out`, in one pass of the
    /// word-wise unpack: no decoded column of the range. Every value is checked and folded
    /// into `fused` exactly as by [`ValueChunk::decode_range`]. The bounds are compared in the
    /// code domain: rebased once against the base, a delta `d` passes iff
    /// `d − dlo ≤ dhi − dlo` (unsigned), since the bias keeps the order of `i64`.
    ///
    /// # Errors
    ///
    /// A V rule; a fold's F violation is reported by [`FusedCheck::finish`].
    ///
    /// # Panics
    ///
    /// If the chunk is not a FOR slot without NULLs, `out` is not an `Int64` column, or `r`
    /// is not within `0..len()`.
    pub fn select_i64(
        &self,
        r: Range<usize>,
        (lo, hi): (i64, i64),
        mut fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: &mut Column,
    ) -> Result<(), String> {
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        // Phase 29a: the parts in place; the column is checked (debug builds) before the return.
        let (data, validity) = out.raw_parts_mut();
        let (Some(Data::For(h)), ColumnVec::Int64(v)) =
            (self.selects_i64().then_some(&self.data), data)
        else {
            panic!("select_i64 of a FOR slot without NULLs into an Int64 column")
        };
        let folding = match fused.as_deref_mut() {
            Some(f) => f.begin(&r),
            None => false,
        };
        let (start, end) = (r.start, r.end);
        let before = v.len();
        let f = if folding { fused.as_deref_mut() } else { None };
        // The bounds in the code domain: `blo ≤ base + d ≤ bhi` on the biased values.
        let (blo, bhi) = (bias(lo), bias(hi));
        let dlo = blo.saturating_sub(h.base);
        let result = match bhi.checked_sub(h.base) {
            // `dlo ≤ dhi` iff `lo ≤ hi` (the bias keeps the order; Phase 30a item 1: the one
            // guard of the two equivalent ones).
            Some(dhi) if dlo <= dhi => {
                let span = dhi - dlo;
                // Without a branch per value: each value is written past the kept ones, and
                // the count grows by whether it passed.
                let (base, len) = (h.base, r.len());
                let (k0, v0) = (kept.len(), v.len());
                kept.resize(k0 + len, 0);
                v.resize(v0 + len, 0);
                let mut m = 0;
                let result = self.unpack_for(h, r, f, |i, deltas| {
                    for (k, d) in deltas.iter().enumerate() {
                        kept[k0 + m] = i + k - start;
                        v[v0 + m] = unbias(base.wrapping_add(*d));
                        m += usize::from(d.wrapping_sub(dlo) <= span);
                    }
                });
                kept.truncate(k0 + m);
                v.truncate(v0 + m);
                result
            }
            // No value of the chunk passes: still checked and folded.
            _ => self.unpack_for(h, r, f, |_, _| {}),
        };
        validity.extend(std::iter::repeat_n(true, v.len() - before));
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        out.debug_assert_parts();
        result
    }

    /// For a `DictText` chunk, evaluates `filter` once per dictionary entry and returns the
    /// per-entry pass mask (cached across slices of the same group). Returns `Ok(None)` for
    /// non-dictionary text chunks.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G9, G12).
    pub fn dict_text_matches(&self, filter: &TextFilter) -> Result<Option<Arc<[bool]>>, String> {
        let Data::DictText {
            k,
            fsst,
            offsets,
            bytes,
            ..
        } = &self.data
        else {
            return Ok(None);
        };
        let b = self.body();
        let data_bytes = &b[bytes.clone()];
        let total = data_bytes.len() as u64;
        let mut entry_pass = Vec::with_capacity(*k);
        let mut lo = 0usize;
        if let Some(table) = fsst {
            let mut scratch = Vec::new();
            for_each_offset(b, offsets, |hi_u64| {
                if hi_u64 < lo as u64 || hi_u64 > total {
                    return Err(format!(
                        "G9: DICT offsets: offsets {lo}..{hi_u64} of {total}"
                    ));
                }
                let hi = hi_u64 as usize;
                let dec = table.decompress_slice(&data_bytes[lo..hi], &mut scratch)?;
                let s = std::str::from_utf8(dec).map_err(|_| "G12: invalid UTF-8".to_owned())?;
                entry_pass.push(filter.matches_str(s));
                lo = hi;
                Ok(())
            })?;
        } else {
            let dict_str =
                std::str::from_utf8(data_bytes).map_err(|_| "G12: invalid UTF-8".to_owned())?;
            for_each_offset(b, offsets, |hi_u64| {
                if hi_u64 < lo as u64 || hi_u64 > total {
                    return Err(format!(
                        "G9: DICT offsets: offsets {lo}..{hi_u64} of {total}"
                    ));
                }
                let hi = hi_u64 as usize;
                if !dict_str.is_char_boundary(hi) {
                    return Err("G12: invalid UTF-8".to_owned());
                }
                entry_pass.push(filter.matches_str(&dict_str[lo..hi]));
                lo = hi;
                Ok(())
            })?;
        }
        Ok(Some(entry_pass.into()))
    }

    /// Evaluates a `TextFilter` (`LIKE` / `NOT LIKE`) directly over the stored bytes of slots `r`
    /// without building strings for non-matching rows. Appends relative indices `0..r.len()` of
    /// matching rows to `kept`; when `out` is `Some`, appends only the matching rows' values.
    /// When `dict_pass` is `Some` (from [`ValueChunk::dict_text_matches`]), reuses the precomputed
    /// per-entry mask without rescanning the dictionary.
    /// Returns the number of non-NULL values evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G8, G9, G12).
    ///
    /// # Panics
    ///
    /// If the chunk is not a `Text` slot or `r` is not within `0..len()`.
    #[allow(clippy::too_many_lines)]
    pub fn select_text(
        &self,
        r: Range<usize>,
        filter: &TextFilter,
        dict_pass: Option<&[bool]>,
        mut fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        mut out: Option<&mut Column>,
    ) -> Result<u64, String> {
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        assert_eq!(self.spec.data_type, DataType::Text);
        let folding = fused.as_deref_mut().is_some_and(|f| f.begin(&r));
        if r.is_empty() {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }
        let b = self.body();
        let (p_start, p_end) = match self.validity {
            None => (r.start, r.end),
            Some(_) => (self.data_index(r.start), self.data_index(r.end)),
        };
        let nulls_in_r = u32::try_from(r.len() - (p_end - p_start)).expect("fits u32");
        if folding && let Some(f) = fused.as_deref_mut() {
            f.nulls += nulls_in_r;
        }
        let evaluated = (p_end - p_start) as u64;
        if p_start == p_end {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }

        let res: Result<(), String> = match &self.data {
            Data::DictText {
                k,
                fsst,
                offsets,
                bytes,
                width,
                codes,
                ..
            } => (|| {
                let owned_pass;
                let entry_pass: &[bool] = match dict_pass {
                    Some(p) => p,
                    None => {
                        owned_pass = self
                            .dict_text_matches(filter)?
                            .expect("DictText produces a mask");
                        &owned_pass
                    }
                };

                let any_pass = entry_pass.iter().any(|&p| p);
                if !any_pass && self.checked == Checked::Full && !folding {
                    return Ok(());
                }

                let need_out = out.is_some();
                let mut entry_arcs: Vec<Option<Arc<str>>> = if need_out && any_pass {
                    vec![None; *k]
                } else {
                    Vec::new()
                };
                let mut scratch = Vec::new();
                let f = if folding { fused.as_deref_mut() } else { None };
                if self.validity.is_none() {
                    let w = usize::from(*width);
                    let packed = &b[*codes..*codes + packed_len(self.q, *width)];
                    let mut j = p_start;
                    let mut handle_code = |slot: usize,
                                           c: usize,
                                           f: &mut Option<&mut FusedCheck>|
                     -> Result<(), String> {
                        if c >= *k {
                            return Err(format!("G8: code {c} >= {}", *k));
                        }
                        if let Some(f) = f.as_deref_mut() {
                            f.fold_code(c);
                        }
                        if entry_pass[c] {
                            kept.push(slot - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                let s = match &entry_arcs[c] {
                                    Some(s) => Arc::clone(s),
                                    None => {
                                        let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
                                        let arc: Arc<str> = if let Some(table) = fsst {
                                            let dec = table.decompress_slice(raw, &mut scratch)?;
                                            let st = std::str::from_utf8(dec)
                                                .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                                            Arc::from(st)
                                        } else {
                                            let st = std::str::from_utf8(raw)
                                                .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                                            Arc::from(st)
                                        };
                                        entry_arcs[c] = Some(Arc::clone(&arc));
                                        arc
                                    }
                                };
                                col.push(&Value::Text(s));
                            }
                        }
                        Ok(())
                    };
                    let mut f = f;
                    if (1..=32).contains(&w) && packed.len() >= 8 {
                        let wide = (packed.len() - 8) * 8 / w + 1;
                        let first_aligned = ((j + 7) & !7).min(p_end);
                        while j < first_aligned {
                            let c = unpack_one(packed, *width, j) as usize;
                            handle_code(j, c, &mut f)?;
                            j += 1;
                        }
                        let mut block = [0u64; FOR_BLOCK];
                        while j + FOR_BLOCK <= p_end && j + FOR_BLOCK <= wide {
                            unpack_block(&packed[j * w / 8..], w, &mut block);
                            for (o, &raw) in block.iter().enumerate() {
                                handle_code(j + o, raw as usize, &mut f)?;
                            }
                            j += FOR_BLOCK;
                        }
                    }
                    while j < p_end {
                        let c = self.code(b, *codes, *width, j, *k)?;
                        handle_code(j, c, &mut f)?;
                        j += 1;
                    }
                } else {
                    let mut p = p_start;
                    let mut f = f;
                    for i in r.clone() {
                        if !self.is_valid(i) {
                            continue;
                        }
                        let c = self.code(b, *codes, *width, p, *k)?;
                        p += 1;
                        if let Some(f) = f.as_deref_mut() {
                            f.fold_code(c);
                        }
                        if entry_pass[c] {
                            kept.push(i - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                let s = match &entry_arcs[c] {
                                    Some(s) => Arc::clone(s),
                                    None => {
                                        let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
                                        let arc: Arc<str> = if let Some(table) = fsst {
                                            let dec = table.decompress_slice(raw, &mut scratch)?;
                                            let st = std::str::from_utf8(dec)
                                                .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                                            Arc::from(st)
                                        } else {
                                            let st = std::str::from_utf8(raw)
                                                .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                                            Arc::from(st)
                                        };
                                        entry_arcs[c] = Some(Arc::clone(&arc));
                                        arc
                                    }
                                };
                                col.push(&Value::Text(s));
                            }
                        }
                    }
                }
                Ok(())
            })(),
            Data::Plain { offsets, bytes } => (|| {
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let start_byte = offsets.get(b, p_start, "PLAIN offsets")?;
                let end_byte = offsets.get(b, p_end, "PLAIN offsets")?;
                if start_byte > end_byte || end_byte > total {
                    return Err(format!(
                        "G9: PLAIN offsets: offsets {start_byte}..{end_byte} of {total}"
                    ));
                }
                let base_byte = start_byte as usize;
                let sub_bytes = &data_bytes[base_byte..end_byte as usize];
                let sub_str =
                    std::str::from_utf8(sub_bytes).map_err(|_| "G12: invalid UTF-8".to_owned())?;

                if let Some((needle, negated)) = filter.single_substring() {
                    // Structural chunks still verify offset monotonicity and UTF-8 boundaries.
                    if self.checked == Checked::Structural {
                        let mut prev_off = start_byte;
                        for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                            if hi_u64 < prev_off || hi_u64 > end_byte {
                                return Err(format!(
                                    "G9: PLAIN offsets: offsets {prev_off}..{hi_u64} of {total}"
                                ));
                            }
                            if !sub_str.is_char_boundary(hi_u64 as usize - base_byte) {
                                return Err("G12: invalid UTF-8".to_owned());
                            }
                            prev_off = hi_u64;
                            Ok(())
                        })?;
                    }
                    let packed = offsets.packed(b);
                    let w = offsets.width;
                    let off_at = |idx: usize| -> u64 {
                        if w == 0 {
                            0
                        } else {
                            unpack_one(packed, w, idx)
                        }
                    };
                    let mut matched_present: Vec<usize> = Vec::new();
                    let mut pos = 0usize;
                    let mut cur_p = p_start;
                    while pos + needle.len() <= sub_bytes.len() {
                        let Some(rel) = rizzdb_core::like::find_bytes(&sub_bytes[pos..], needle)
                        else {
                            break;
                        };
                        let hit = pos + rel;
                        let abs_hit = (base_byte + hit) as u64;
                        // Exponential gallop + binary search for `j` with `off[j] <= abs_hit < off[j+1]`.
                        let mut lo_idx = cur_p;
                        let mut step = 1usize;
                        while lo_idx + step < p_end && off_at(lo_idx + step) <= abs_hit {
                            lo_idx += step;
                            step <<= 1;
                        }
                        let mut hi_idx = (lo_idx + step).min(p_end);
                        while lo_idx + 1 < hi_idx {
                            let mid = lo_idx + (hi_idx - lo_idx) / 2;
                            if off_at(mid) <= abs_hit {
                                lo_idx = mid;
                            } else {
                                hi_idx = mid;
                            }
                        }
                        let row_end = off_at(lo_idx + 1) as usize - base_byte;
                        if hit + needle.len() <= row_end {
                            matched_present.push(lo_idx);
                        }
                        // Even when a match straddled `row_end`, no start in `hit..row_end` can fit
                        // before `row_end`, so jumping directly to `row_end` is exact.
                        cur_p = lo_idx + 1;
                        pos = row_end;
                    }
                    if self.validity.is_none() {
                        if !negated {
                            for &p in &matched_present {
                                kept.push(p - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    let rlo = off_at(p) as usize - base_byte;
                                    let rhi = off_at(p + 1) as usize - base_byte;
                                    col.push(&Value::text(&sub_str[rlo..rhi]));
                                }
                            }
                        } else {
                            let mut mi = 0usize;
                            for p in p_start..p_end {
                                if mi < matched_present.len() && matched_present[mi] == p {
                                    mi += 1;
                                    continue;
                                }
                                kept.push(p - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    let rlo = off_at(p) as usize - base_byte;
                                    let rhi = off_at(p + 1) as usize - base_byte;
                                    col.push(&Value::text(&sub_str[rlo..rhi]));
                                }
                            }
                        }
                    } else {
                        let mut p = p_start;
                        let mut mi = 0usize;
                        for i in r.clone() {
                            if !self.is_valid(i) {
                                continue;
                            }
                            let is_hit = mi < matched_present.len() && matched_present[mi] == p;
                            if is_hit {
                                mi += 1;
                            }
                            if is_hit ^ negated {
                                kept.push(i - r.start);
                                if let Some(col) = out.as_deref_mut() {
                                    let rlo = off_at(p) as usize - base_byte;
                                    let rhi = off_at(p + 1) as usize - base_byte;
                                    col.push(&Value::text(&sub_str[rlo..rhi]));
                                }
                            }
                            p += 1;
                        }
                    }
                    return Ok(());
                }

                // General LIKE / NOT LIKE on PLAIN: evaluate directly on `&sub_str[lo..hi]` without
                // allocating strings for non-matching rows.
                let mut prev_off = start_byte;
                if self.validity.is_none() {
                    let mut p = p_start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(format!(
                                "G9: PLAIN offsets: offsets {prev_off}..{hi_u64} of {total}"
                            ));
                        }
                        let rlo = prev_off as usize - base_byte;
                        let rhi = hi_u64 as usize - base_byte;
                        if !sub_str.is_char_boundary(rhi) {
                            return Err("G12: invalid UTF-8".to_owned());
                        }
                        let s = &sub_str[rlo..rhi];
                        if filter.matches_str(s) {
                            kept.push(p - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(s));
                            }
                        }
                        prev_off = hi_u64;
                        p += 1;
                        Ok(())
                    })?;
                } else {
                    let mut slot = r.start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        while !self.is_valid(slot) {
                            slot += 1;
                        }
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(format!(
                                "G9: PLAIN offsets: offsets {prev_off}..{hi_u64} of {total}"
                            ));
                        }
                        let rlo = prev_off as usize - base_byte;
                        let rhi = hi_u64 as usize - base_byte;
                        if !sub_str.is_char_boundary(rhi) {
                            return Err("G12: invalid UTF-8".to_owned());
                        }
                        let s = &sub_str[rlo..rhi];
                        if filter.matches_str(s) {
                            kept.push(slot - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(s));
                            }
                        }
                        prev_off = hi_u64;
                        slot += 1;
                        Ok(())
                    })?;
                }
                Ok(())
            })(),
            Data::Fsst {
                table,
                offsets,
                bytes,
            } => (|| {
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let mut prev_off = offsets.get(b, p_start, "FSST offsets")?;
                let end_byte = offsets.get(b, p_end, "FSST offsets")?;
                if prev_off > end_byte || end_byte > total {
                    return Err(format!(
                        "G9: FSST offsets: offsets {prev_off}..{end_byte} of {total}"
                    ));
                }
                let mut scratch = Vec::new();
                if self.validity.is_none() {
                    let mut p = p_start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(format!(
                                "G9: FSST offsets: offsets {prev_off}..{hi_u64} of {total}"
                            ));
                        }
                        let dec = table.decompress_slice(
                            &data_bytes[prev_off as usize..hi_u64 as usize],
                            &mut scratch,
                        )?;
                        let s = std::str::from_utf8(dec)
                            .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                        if filter.matches_str(s) {
                            kept.push(p - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(s));
                            }
                        }
                        prev_off = hi_u64;
                        p += 1;
                        Ok(())
                    })?;
                } else {
                    let mut slot = r.start;
                    for_each_offset_range(b, offsets, p_start + 1..p_end + 1, |hi_u64| {
                        while !self.is_valid(slot) {
                            slot += 1;
                        }
                        if hi_u64 < prev_off || hi_u64 > end_byte {
                            return Err(format!(
                                "G9: FSST offsets: offsets {prev_off}..{hi_u64} of {total}"
                            ));
                        }
                        let dec = table.decompress_slice(
                            &data_bytes[prev_off as usize..hi_u64 as usize],
                            &mut scratch,
                        )?;
                        let s = std::str::from_utf8(dec)
                            .map_err(|_| "G12: invalid UTF-8".to_owned())?;
                        if filter.matches_str(s) {
                            kept.push(slot - r.start);
                            if let Some(col) = out.as_deref_mut() {
                                col.push(&Value::text(s));
                            }
                        }
                        prev_off = hi_u64;
                        slot += 1;
                        Ok(())
                    })?;
                }
                Ok(())
            })(),
            _ => unreachable!("Text slot has DictText, Plain, or Fsst encoding"),
        };

        if folding && let Some(f) = fused {
            f.folded(r.end, res.is_ok());
        }
        res?;
        Ok(evaluated)
    }

    /// Evaluates a `TextFilter` directly on the candidate slot positions `sel` without building
    /// strings for non-matching rows. Appends indices into `sel` (`0..sel.len()`) of passing
    /// candidates to `kept`, and when `out` is `Some` appends only the matching rows' values.
    /// Returns the number of non-NULL values evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G8, G9, G12).
    pub fn select_text_candidates(
        &self,
        sel: &[u32],
        filter: &TextFilter,
        kept: &mut Vec<usize>,
        mut out: Option<&mut Column>,
    ) -> Result<u64, String> {
        assert_eq!(self.spec.data_type, DataType::Text);
        if sel.is_empty() {
            return Ok(0);
        }
        let b = self.body();
        let mut evaluated = 0u64;
        match &self.data {
            Data::DictText {
                k,
                fsst,
                offsets,
                bytes,
                width,
                codes,
                ..
            } => {
                // Lazy per-entry cache: `None` = untested, `Some((pass, opt_arc))`.
                let mut cache: Vec<Option<(bool, Option<Arc<str>>)>> = vec![None; *k];
                let mut scratch = Vec::new();
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let p = self.data_index(i);
                    let c = self.code(b, *codes, *width, p, *k)?;
                    let entry = match &mut cache[c] {
                        Some(e) => e,
                        slot_ref @ None => {
                            let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
                            let s = if let Some(table) = fsst {
                                let dec = table.decompress_slice(raw, &mut scratch)?;
                                std::str::from_utf8(dec)
                                    .map_err(|_| "G12: invalid UTF-8".to_owned())?
                            } else {
                                std::str::from_utf8(raw)
                                    .map_err(|_| "G12: invalid UTF-8".to_owned())?
                            };
                            let pass = filter.matches_str(s);
                            let arc = (pass && out.is_some()).then(|| Arc::from(s));
                            slot_ref.insert((pass, arc))
                        }
                    };
                    if entry.0 {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut()
                            && let Some(s) = &entry.1
                        {
                            col.push(&Value::Text(Arc::clone(s)));
                        }
                    }
                }
            }
            Data::Plain { offsets, bytes } => {
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let p = self.data_index(i);
                    let raw = slice_at(b, offsets, bytes, p, "PLAIN offsets")?;
                    let s =
                        std::str::from_utf8(raw).map_err(|_| "G12: invalid UTF-8".to_owned())?;
                    if filter.matches_str(s) {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut() {
                            col.push(&Value::text(s));
                        }
                    }
                }
            }
            Data::Fsst {
                table,
                offsets,
                bytes,
            } => {
                let mut scratch = Vec::new();
                for (x, &slot) in sel.iter().enumerate() {
                    let i = slot as usize;
                    if !self.is_valid(i) {
                        continue;
                    }
                    evaluated += 1;
                    let p = self.data_index(i);
                    let raw = slice_at(b, offsets, bytes, p, "FSST offsets")?;
                    let dec = table.decompress_slice(raw, &mut scratch)?;
                    let s =
                        std::str::from_utf8(dec).map_err(|_| "G12: invalid UTF-8".to_owned())?;
                    if filter.matches_str(s) {
                        kept.push(x);
                        if let Some(col) = out.as_deref_mut() {
                            col.push(&Value::text(s));
                        }
                    }
                }
            }
            _ => unreachable!("Text slot has DictText, Plain, or Fsst encoding"),
        }
        Ok(evaluated)
    }

    /// [`ValueChunk::select_text`] into a dictionary-coded column holding `dict`: passing rows
    /// emit their dictionary codes directly without cloning or allocating `Arc<str>` values.
    /// Falls back to [`ValueChunk::select_text`] if `out` does not hold `dict`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::select_text`].
    ///
    /// # Panics
    ///
    /// As [`ValueChunk::select_text`].
    #[allow(clippy::too_many_arguments)]
    pub fn select_text_codes(
        &self,
        r: Range<usize>,
        filter: &TextFilter,
        dict: &ChunkDict,
        dict_pass: Option<&[bool]>,
        mut fused: Option<&mut FusedCheck>,
        kept: &mut Vec<usize>,
        out: &mut Column,
    ) -> Result<u64, String> {
        if !self.codes_into(dict, out) {
            return self.select_text(r, filter, dict_pass, fused, kept, Some(out));
        }
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let folding = fused.as_deref_mut().is_some_and(|f| f.begin(&r));
        if r.is_empty() {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }
        let b = self.body();
        let (p_start, p_end) = match self.validity {
            None => (r.start, r.end),
            Some(_) => (self.data_index(r.start), self.data_index(r.end)),
        };
        let nulls_in_r = u32::try_from(r.len() - (p_end - p_start)).expect("fits u32");
        if folding && let Some(f) = fused.as_deref_mut() {
            f.nulls += nulls_in_r;
        }
        let evaluated = (p_end - p_start) as u64;
        if p_start == p_end {
            if folding && let Some(f) = fused {
                f.folded(r.end, true);
            }
            return Ok(0);
        }
        let owned_pass: Vec<bool>;
        let entry_pass: &[bool] = match dict_pass {
            Some(p) => p,
            None => {
                owned_pass = dict
                    .entries()
                    .iter()
                    .map(|s| filter.matches_str(s))
                    .collect();
                &owned_pass
            }
        };
        let any_pass = entry_pass.iter().any(|&p| p);
        if !any_pass && self.checked == Checked::Full && !folding {
            return Ok(evaluated);
        }
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        let mut f = if folding { fused.as_deref_mut() } else { None };
        let res: Result<(), String> = (|| {
            if self.validity.is_none() {
                let w = usize::from(*width);
                let packed = &b[*codes..*codes + packed_len(self.q, *width)];
                let mut j = p_start;
                let mut handle_code = |slot: usize,
                                       c: usize,
                                       f: &mut Option<&mut FusedCheck>|
                 -> Result<(), String> {
                    if c >= *k {
                        return Err(format!("G8: code {c} >= {}", *k));
                    }
                    if let Some(f) = f.as_deref_mut() {
                        f.fold_code(c);
                    }
                    if entry_pass[c] {
                        kept.push(slot - r.start);
                        d.codes
                            .push(u32::try_from(c).expect("dictionary codes fit in u32"));
                        validity.push(true);
                    }
                    Ok(())
                };
                if (1..=32).contains(&w) && packed.len() >= 8 {
                    let wide = (packed.len() - 8) * 8 / w + 1;
                    let first_aligned = ((j + 7) & !7).min(p_end);
                    while j < first_aligned {
                        let c = unpack_one(packed, *width, j) as usize;
                        handle_code(j, c, &mut f)?;
                        j += 1;
                    }
                    let mut block = [0u64; FOR_BLOCK];
                    while j + FOR_BLOCK <= p_end && j + FOR_BLOCK <= wide {
                        unpack_block(&packed[j * w / 8..], w, &mut block);
                        for (o, &raw) in block.iter().enumerate() {
                            handle_code(j + o, raw as usize, &mut f)?;
                        }
                        j += FOR_BLOCK;
                    }
                }
                while j < p_end {
                    let c = self.code(b, *codes, *width, j, *k)?;
                    handle_code(j, c, &mut f)?;
                    j += 1;
                }
            } else {
                let mut p = p_start;
                for i in r.clone() {
                    if !self.is_valid(i) {
                        continue;
                    }
                    let c = self.code(b, *codes, *width, p, *k)?;
                    p += 1;
                    if let Some(f) = f.as_deref_mut() {
                        f.fold_code(c);
                    }
                    if entry_pass[c] {
                        kept.push(i - r.start);
                        d.codes
                            .push(u32::try_from(c).expect("dictionary codes fit in u32"));
                        validity.push(true);
                    }
                }
            }
            Ok(())
        })();
        out.debug_assert_parts();
        if folding && let Some(f) = fused {
            f.folded(r.end, res.is_ok());
        }
        res?;
        Ok(evaluated)
    }

    /// [`ValueChunk::select_text_candidates`] into a dictionary-coded column holding `dict`:
    /// passing candidates emit their dictionary codes directly without cloning `Arc<str>` values.
    /// Falls back to [`ValueChunk::select_text_candidates`] if `out` does not hold `dict`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::select_text_candidates`].
    pub fn select_text_candidates_codes(
        &self,
        sel: &[u32],
        filter: &TextFilter,
        dict: &ChunkDict,
        dict_pass: Option<&[bool]>,
        kept: &mut Vec<usize>,
        out: &mut Column,
    ) -> Result<u64, String> {
        if !self.codes_into(dict, out) {
            return self.select_text_candidates(sel, filter, kept, Some(out));
        }
        if sel.is_empty() {
            return Ok(0);
        }
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let owned_pass: Vec<bool>;
        let entry_pass: &[bool] = match dict_pass {
            Some(p) => p,
            None => {
                owned_pass = dict
                    .entries()
                    .iter()
                    .map(|s| filter.matches_str(s))
                    .collect();
                &owned_pass
            }
        };
        let b = self.body();
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        let mut evaluated = 0u64;
        let mut result = Ok(());
        for (x, &slot) in sel.iter().enumerate() {
            let i = slot as usize;
            if !self.is_valid(i) {
                continue;
            }
            evaluated += 1;
            let p = self.data_index(i);
            match self.code(b, *codes, *width, p, *k) {
                Ok(c) => {
                    if entry_pass[c] {
                        kept.push(x);
                        d.codes
                            .push(u32::try_from(c).expect("dictionary codes fit in u32"));
                        validity.push(true);
                    }
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        out.debug_assert_parts();
        result?;
        Ok(evaluated)
    }

    /// Whether a JSON path predicate (`path`, `target`, `range`) may match at least one put in
    /// this JSON chunk using shredded subcolumn zone maps (ADR-0049).
    ///
    /// Returns `false` when `self` is [`Encoding::JsonShredded`] and either:
    /// - `path` is a shredded subcolumn whose [`Zone`] excludes `range` (or whose scalar type
    ///   cannot produce a non-NULL value of `target`), or
    /// - `path` is absent from `subcols` and `residual` is empty (guaranteed `NULL` in all rows).
    #[must_use]
    pub fn json_subcolumn_may_match(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
    ) -> bool {
        let Data::JsonShredded { subcols, residual } = &self.data else {
            return true;
        };
        let norm = path.strip_prefix("$.").unwrap_or(path);
        match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
            Ok(idx) => {
                let sc = &subcols[idx];
                if sc.data_type == target {
                    sc.zone.may_match(range)
                } else if (sc.data_type == DataType::Int64 && target == DataType::Float64)
                    || target == DataType::Text
                {
                    sc.zone.min.is_some() || range.matches(&Value::Null)
                } else {
                    range.matches(&Value::Null)
                }
            }
            Err(_) => {
                if residual.is_none() {
                    range.matches(&Value::Null)
                } else {
                    true
                }
            }
        }
    }

    /// Appends the typed scalar extracted from `path` for slots `r` into `out` (`out.data_type()
    /// == target`), reading only the matching shredded subcolumn when `self` is
    /// [`Encoding::JsonShredded`] (ADR-0049).
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn decode_json_subcolumn(
        &self,
        path: &str,
        target: DataType,
        r: Range<usize>,
        out: &mut Column,
    ) -> Result<(), String> {
        assert_eq!(self.spec.data_type, DataType::Json);
        assert_eq!(out.data_type(), target);
        if r.is_empty() {
            return Ok(());
        }
        let norm = path.strip_prefix("$.").unwrap_or(path);
        if let Data::JsonShredded { subcols, residual } = &self.data {
            let j_start = if r.start < self.puts {
                self.data_index(r.start)
            } else {
                self.q
            };
            let j_end = if r.end < self.puts {
                self.data_index(r.end)
            } else {
                self.q
            };
            match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
                Ok(idx) => {
                    let sc = &subcols[idx];
                    if self.validity.is_none() && sc.data_type == target {
                        return sc.chunk.decode_range(r, out, None);
                    }
                    let mut tmp = Column::with_capacity(sc.data_type, j_end - j_start);
                    sc.chunk.decode_range(j_start..j_end, &mut tmp, None)?;
                    let mut lj = 0usize;
                    for i in r {
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            if sc.data_type == target {
                                out.push(&v);
                            } else {
                                out.push(&coerce_shredded_scalar(&v, target));
                            }
                        }
                    }
                    return Ok(());
                }
                Err(_) => {
                    let Some(res_chunk) = residual else {
                        for _ in r {
                            out.push(&Value::Null);
                        }
                        return Ok(());
                    };
                    let mut tmp = Column::with_capacity(DataType::Json, j_end - j_start);
                    res_chunk.decode_range(j_start..j_end, &mut tmp, None)?;
                    let mut lj = 0usize;
                    for i in r {
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = tmp.get(lj);
                            lj += 1;
                            match v {
                                Value::Json(j) => {
                                    let ext = json_extract_typed(&j, norm, target)
                                        .map_err(|e| format!("G12: {e}"))?;
                                    out.push(&ext);
                                }
                                _ => out.push(&Value::Null),
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
        let mut raw = Column::with_capacity(DataType::Json, r.len());
        self.decode_range(r, &mut raw, None)?;
        for idx in 0..raw.len() {
            match raw.get(idx) {
                Value::Json(j) => {
                    let ext =
                        json_extract_typed(&j, norm, target).map_err(|e| format!("G12: {e}"))?;
                    out.push(&ext);
                }
                _ => out.push(&Value::Null),
            }
        }
        Ok(())
    }

    /// Appends the typed scalar extracted from `path` for candidate slots `sel` into `out`
    /// (`out.data_type() == target`), reading only the matching shredded subcolumn when `self` is
    /// [`Encoding::JsonShredded`] (ADR-0049).
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn gather_json_subcolumn(
        &self,
        path: &str,
        target: DataType,
        sel: &[u32],
        out: &mut Column,
    ) -> Result<(), String> {
        assert_eq!(self.spec.data_type, DataType::Json);
        assert_eq!(out.data_type(), target);
        if sel.is_empty() {
            return Ok(());
        }
        let norm = path.strip_prefix("$.").unwrap_or(path);
        if let Data::JsonShredded { subcols, residual } = &self.data {
            match subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes())) {
                Ok(idx) => {
                    let sc = &subcols[idx];
                    if self.validity.is_none() && sc.data_type == target {
                        return sc.chunk.gather(sel, out);
                    }
                    for &slot in sel {
                        let i = slot as usize;
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            let v = sc.chunk.get(self.data_index(i))?;
                            if sc.data_type == target {
                                out.push(&v);
                            } else {
                                out.push(&coerce_shredded_scalar(&v, target));
                            }
                        }
                    }
                    return Ok(());
                }
                Err(_) => {
                    let Some(res_chunk) = residual else {
                        for _ in sel {
                            out.push(&Value::Null);
                        }
                        return Ok(());
                    };
                    for &slot in sel {
                        let i = slot as usize;
                        if !self.is_valid(i) {
                            out.push(&Value::Null);
                        } else {
                            match res_chunk.get(self.data_index(i))? {
                                Value::Json(j) => {
                                    let ext = json_extract_typed(&j, norm, target)
                                        .map_err(|e| format!("G12: {e}"))?;
                                    out.push(&ext);
                                }
                                _ => out.push(&Value::Null),
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
        for &slot in sel {
            match self.get(slot as usize)? {
                Value::Json(j) => {
                    let ext =
                        json_extract_typed(&j, norm, target).map_err(|e| format!("G12: {e}"))?;
                    out.push(&ext);
                }
                _ => out.push(&Value::Null),
            }
        }
        Ok(())
    }

    /// Evaluates a typed JSON path range predicate over slots `r`, appending passing relative
    /// offsets (`i - r.start`) to `kept` and (when `out` is `Some`) appending the passing typed
    /// values to `out`. Returns the number of rows evaluated.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn select_json_subcolumn(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
        r: Range<usize>,
        kept: &mut Vec<usize>,
        out: Option<&mut Column>,
    ) -> Result<u64, String> {
        if r.is_empty() {
            return Ok(0);
        }
        if !self.json_subcolumn_may_match(path, target, range) {
            return Ok(0);
        }
        let norm = path.strip_prefix("$.").unwrap_or(path);
        if let Data::JsonShredded { subcols, .. } = &self.data
            && self.validity.is_none()
            && let Ok(idx) =
                subcols.binary_search_by(|sc| sc.path.as_ref().as_bytes().cmp(norm.as_bytes()))
        {
            let sc = &subcols[idx];
            if sc.data_type == target
                && let Some(lo_hi) = range.i64_bounds(target)
                && sc.chunk.selects_i64()
            {
                let mut sink = Column::empty(target);
                let out_col = out.unwrap_or(&mut sink);
                sc.chunk.select_i64(r.clone(), lo_hi, None, kept, out_col)?;
                return Ok(r.len() as u64);
            }
        }
        let mut col = Column::with_capacity(target, r.len());
        self.decode_json_subcolumn(norm, target, r.clone(), &mut col)?;
        let mut evaluated = 0u64;
        let mut out_opt = out;
        for idx in 0..col.len() {
            let v = col.get(idx);
            if v != Value::Null {
                evaluated += 1;
            }
            if range.matches(&v) {
                kept.push(idx);
                if let Some(o) = out_opt.as_deref_mut() {
                    o.push(&v);
                }
            }
        }
        Ok(evaluated)
    }

    /// Evaluates a typed JSON path range predicate on candidate slot positions `sel`, appending
    /// indices into `sel` (`0..sel.len()`) of passing candidates to `kept`.
    ///
    /// # Errors
    ///
    /// A chunk value rule (G7–G12).
    pub fn select_json_subcolumn_candidates(
        &self,
        path: &str,
        target: DataType,
        range: &ValueRange,
        sel: &[u32],
        kept: &mut Vec<usize>,
        mut out: Option<&mut Column>,
    ) -> Result<u64, String> {
        if sel.is_empty() || !self.json_subcolumn_may_match(path, target, range) {
            return Ok(0);
        }
        let mut col = Column::with_capacity(target, sel.len());
        self.gather_json_subcolumn(path, target, sel, &mut col)?;
        let mut evaluated = 0u64;
        for idx in 0..col.len() {
            let v = col.get(idx);
            if v != Value::Null {
                evaluated += 1;
            }
            if range.matches(&v) {
                kept.push(idx);
                if let Some(o) = out.as_deref_mut() {
                    o.push(&v);
                }
            }
        }
        Ok(evaluated)
    }

    /// Appends the slots `sel` (strictly ascending) to `out`; each gathered value is checked.
    ///
    /// # Errors
    ///
    /// A V rule.
    ///
    /// # Panics
    ///
    /// If a slot is out of range.
    pub fn gather(&self, sel: &[u32], out: &mut Column) -> Result<(), String> {
        if let Data::DictText { k, .. } = &self.data
            && *k <= sel.len().saturating_mul(4)
        {
            return self.gather_dict_text(sel, *k, out);
        }
        if self.validity.is_none()
            && let (Data::For(h), ColumnVec::Int64(_)) = (&self.data, out.data())
        {
            return self.gather_for(h, sel, out);
        }
        // Phase 29a: the parts in place; the column is checked (debug builds) before the return.
        let (data, validity) = out.raw_parts_mut();
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            if self.is_valid(i) {
                if let Err(e) = self.push_value(self.data_index(i), data, validity, None) {
                    result = Err(e);
                    break;
                }
            } else {
                validity.push(data.push_value(&Value::Null));
            }
        }
        out.debug_assert_parts();
        result
    }

    /// [`ValueChunk::gather`] of a FOR chunk without NULLs: each slot's delta read word-wise
    /// (item A10's unpack) and checked as [`ValueChunk::decode_range`] checks it (G7, G12).
    fn gather_for(&self, h: &ForHdr, sel: &[u32], out: &mut Column) -> Result<(), String> {
        let b = self.body();
        let t = self.spec.data_type;
        let (lo, hi) = t.i64_range().expect("a FOR slot is of an I64 type");
        let packed = h.packed(b);
        let w = usize::from(h.width);
        let mask = if w == 64 { u64::MAX } else { (1u64 << w) - 1 };
        let wide = if w == 0 || w > 56 || packed.len() < 8 {
            0
        } else {
            (packed.len().saturating_sub(8) * 8 / w + 1).min(self.puts)
        };
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Int64(v) = data else {
            unreachable!("an Int64 column")
        };
        v.reserve(sel.len());
        let before = v.len();
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            assert!(i < self.puts, "slot {i} of {}", self.puts);
            let d = if i < wide {
                let bit = i * w;
                let o = bit / 8;
                let word = u64::from_le_bytes(packed[o..o + 8].try_into().expect("8 bytes"));
                (word >> (bit % 8)) & mask
            } else {
                h.delta(b, i)
            };
            let Some(raw) = h.base.checked_add(d) else {
                result = Err("G7: FOR: base + delta overflows".to_owned());
                break;
            };
            let x = unbias(raw);
            if x < lo || x > hi {
                result = Err(format!("G12: {x} is not a value of {t:?}"));
                break;
            }
            v.push(x);
        }
        validity.extend(std::iter::repeat_n(true, v.len() - before));
        out.debug_assert_parts();
        result
    }

    /// The entries of the dictionary [`ValueChunk::text_dict`] would read: `None` for a chunk
    /// that is not a DICT chunk of a `Text` slot.
    #[must_use]
    pub fn text_dict_entries(&self) -> Option<usize> {
        match &self.data {
            Data::DictText { k, .. } if self.spec.data_type == DataType::Text => Some(*k),
            _ => None,
        }
    }

    /// The chunk's dictionary for batches of codes: `Some` for a DICT chunk of a `Text` slot
    /// whose entries are valid text (G9, G12) in strictly ascending order (G8). Any other
    /// chunk, and one whose entries break the order (the per-value paths and the full check
    /// report it), gives `None`.
    ///
    /// # Errors
    ///
    /// G9 or G12 of an entry.
    pub fn text_dict(&self) -> Result<Option<ChunkDict>, String> {
        self.text_dict_after(None)
    }

    /// [`ValueChunk::text_dict`], taking the entries of `last` when this chunk's dictionary
    /// bytes equal the bytes those were read from (the same offsets and the same text, so
    /// the same entries under the same rules): batches of both chunks then hold one
    /// dictionary, and nothing is built.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::text_dict`].
    pub fn text_dict_after(&self, last: Option<&DictEntries>) -> Result<Option<ChunkDict>, String> {
        let Data::DictText {
            k,
            fsst,
            dict_region_start,
            offsets,
            bytes,
            ..
        } = &self.data
        else {
            return Ok(None);
        };
        if self.spec.data_type != DataType::Text {
            return Ok(None);
        }
        let b = self.body();
        // The dictionary bytes (optional FSST table, offsets FOR header + packed values, and payload).
        let region = &b[*dict_region_start..bytes.end];
        if let Some(last) = last
            && last.entries.len() == *k
            && *last.region == *region
        {
            return Ok(Some(ChunkDict {
                chunk: self.bytes.clone(),
                entries: last.entries.clone(),
                region: last.region.clone(),
            }));
        }
        let mut entries: Vec<Arc<str>> = Vec::with_capacity(*k);
        let mut scratch = Vec::new();
        for c in 0..*k {
            let raw = slice_at(b, offsets, bytes, c, "DICT offsets")?;
            let s = if let Some(table) = fsst {
                let dec = table.decompress_slice(raw, &mut scratch)?;
                std::str::from_utf8(dec).map_err(|_| "G12: invalid UTF-8".to_owned())?
            } else {
                std::str::from_utf8(raw).map_err(|_| "G12: invalid UTF-8".to_owned())?
            };
            if entries.last().is_some_and(|last| last.as_ref() >= s) {
                return Ok(None);
            }
            entries.push(Arc::from(s));
        }
        Ok(Some(ChunkDict {
            chunk: self.bytes.clone(),
            entries: entries.into(),
            region: region.into(),
        }))
    }

    /// Whether `out` holds exactly `dict` and `dict` is this chunk's: the condition of the
    /// code paths.
    fn codes_into(&self, dict: &ChunkDict, out: &Column) -> bool {
        Arc::ptr_eq(&dict.chunk, &self.bytes)
            && matches!(out.data(), ColumnVec::Dict(d)
                if Arc::ptr_eq(&d.dict, &dict.entries) && d.extra().is_empty())
    }

    /// [`ValueChunk::decode_range`] into a column of `dict`'s codes: when `out` holds `dict`
    /// (this chunk's, [`ValueChunk::text_dict`]), the slots' codes are copied and no value is
    /// built; the fused check folds the codes as the per-value decode does. Otherwise it is
    /// `decode_range`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::decode_range`].
    ///
    /// # Panics
    ///
    /// As [`ValueChunk::decode_range`].
    pub fn decode_codes(
        &self,
        r: Range<usize>,
        dict: &ChunkDict,
        out: &mut Column,
        mut fused: Option<&mut FusedCheck>,
    ) -> Result<(), String> {
        if !self.codes_into(dict, out) {
            return self.decode_range(r, out, fused);
        }
        assert!(
            r.start <= r.end && r.end <= self.puts,
            "slots {r:?} of {}",
            self.puts
        );
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let folding = match fused.as_deref_mut() {
            Some(f) => f.begin(&r),
            None => false,
        };
        let end = r.end;
        let b = self.body();
        let mut j = if r.start < self.puts {
            self.data_index(r.start)
        } else {
            self.q
        };
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        d.codes.reserve(r.len());
        validity.reserve(r.len());
        let mut result = Ok(());
        // A chunk without NULLs (slot = code index): whole blocks of codes at once, each
        // checked by its greatest code; a block that fails goes slot by slot for the error.
        let w = usize::from(*width);
        let packed = &b[*codes..*codes + packed_len(self.q, *width)];
        let blocks = self.q == self.puts && (1..=32).contains(&w);
        let mut block = [0u64; FOR_BLOCK];
        let mut i = r.start;
        while i < end {
            if blocks
                && i.is_multiple_of(8)
                && end - i >= FOR_BLOCK
                && (i * w + (FOR_BLOCK - 1) * w) / 8 + 8 <= packed.len()
            {
                unpack_block(&packed[i * w / 8..], w, &mut block);
                let (mut min, mut max) = (u64::MAX, 0u64);
                for c in &block {
                    min = min.min(*c);
                    max = max.max(*c);
                }
                if max < *k as u64 {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        for c in &block {
                            f.used[(*c / 64) as usize] |= 1 << (*c % 64);
                        }
                        f.fold_raw(min);
                        f.fold_raw(max);
                    }
                    d.codes.extend(block.iter().map(|c| *c as u32));
                    validity.resize(validity.len() + FOR_BLOCK, true);
                    i += FOR_BLOCK;
                    j += FOR_BLOCK;
                    continue;
                }
            }
            let slot = i;
            i += 1;
            if !self.is_valid(slot) {
                if folding && let Some(f) = fused.as_deref_mut() {
                    f.nulls += 1;
                }
                d.codes.push(0); // a NULL slot's placeholder, as `ColumnVec::push_value`
                validity.push(false);
                continue;
            }
            match self.code(b, *codes, *width, j, *k) {
                Ok(code) => {
                    if folding && let Some(f) = fused.as_deref_mut() {
                        f.fold_code(code);
                    }
                    d.codes
                        .push(u32::try_from(code).expect("dictionary codes fit in u32"));
                    validity.push(true);
                    j += 1;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if folding && let Some(f) = fused {
            f.folded(end, result.is_ok());
        }
        out.debug_assert_parts();
        result
    }

    /// [`ValueChunk::gather`] into a column of `dict`'s codes, under the condition of
    /// [`ValueChunk::decode_codes`]; otherwise it is `gather`.
    ///
    /// # Errors
    ///
    /// As [`ValueChunk::gather`].
    ///
    /// # Panics
    ///
    /// As [`ValueChunk::gather`].
    pub fn gather_codes(
        &self,
        sel: &[u32],
        dict: &ChunkDict,
        out: &mut Column,
    ) -> Result<(), String> {
        if !self.codes_into(dict, out) {
            return self.gather(sel, out);
        }
        let Data::DictText {
            k, width, codes, ..
        } = &self.data
        else {
            unreachable!("a dictionary of a DICT Text chunk");
        };
        let b = self.body();
        let (data, validity) = out.raw_parts_mut();
        let ColumnVec::Dict(d) = data else {
            unreachable!("checked by `codes_into`");
        };
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            if !self.is_valid(i) {
                d.codes.push(0);
                validity.push(false);
                continue;
            }
            match self.code(b, *codes, *width, self.data_index(i), *k) {
                Ok(code) => {
                    d.codes
                        .push(u32::try_from(code).expect("dictionary codes fit in u32"));
                    validity.push(true);
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        out.debug_assert_parts();
        result
    }

    /// [`ValueChunk::gather`] of a DICT Text chunk whose `k` entries are few against the
    /// slots asked: each entry used is decoded (and checked, G9 and G12) once and its value
    /// shared by the slots that hold it, instead of a string made per slot.
    fn gather_dict_text(&self, sel: &[u32], k: usize, out: &mut Column) -> Result<(), String> {
        let Data::DictText { width, codes, .. } = &self.data else {
            unreachable!("a DICT Text chunk");
        };
        let b = self.body();
        let mut entries: Vec<Option<Value>> = vec![None; k];
        let (data, validity) = out.raw_parts_mut();
        let mut result = Ok(());
        for &i in sel {
            let i = i as usize;
            if !self.is_valid(i) {
                validity.push(data.push_value(&Value::Null));
                continue;
            }
            let entry = self
                .code(b, *codes, *width, self.data_index(i), k)
                .and_then(|code| match &mut entries[code] {
                    Some(v) => Ok(&*v),
                    slot => Ok(&*slot.insert(self.dict_entry(b, code)?)),
                });
            match entry {
                Ok(v) => validity.push(data.push_value(v)),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        out.debug_assert_parts();
        result
    }

    /// Appends to `sel` the slots of `within` whose value `range` matches (NULL never matches).
    /// Item A3 evaluates per decoded value (per-entry DICT and per-run RLE: items A7 and A8);
    /// returns the number of `ValueRange::matches` evaluations. Values are checked as in
    /// `decode_range`; with `fused`, the slice is folded into it (R3-M1).
    ///
    /// # Errors
    ///
    /// A V rule.
    ///
    /// # Panics
    ///
    /// If `within` is not within `0..len()`.
    pub fn select(
        &self,
        range: &ValueRange,
        within: Range<usize>,
        sel: &mut Vec<u32>,
        fused: Option<&mut FusedCheck>,
    ) -> Result<u64, String> {
        let mut col = Column::with_capacity(self.spec.data_type, within.len());
        let start = within.start;
        self.decode_range(within, &mut col, fused)?;
        let mut evaluations = 0;
        for i in 0..col.len() {
            if !col.validity()[i] {
                continue;
            }
            evaluations += 1;
            if range.matches(&col.get(i)) {
                sel.push(u32::try_from(start + i).expect("slot fits u32"));
            }
        }
        Ok(evaluations)
    }
}

impl FusedCheck {
    fn fold_code(&mut self, code: usize) {
        self.used[code / 64] |= 1 << (code % 64);
        self.fold_raw(code as u64);
    }
}

/// The ends rule (G9, structural) of a PLAIN or DICT Text offsets array: the first offset 0 and
/// the bytes it spans present; returns the byte count (the last offset).
fn plain_ends(b: &[u8], offsets: &ForHdr, what: &str) -> Result<usize, String> {
    let first = offsets.get(b, 0, what)?;
    let last = offsets.get(b, offsets.n - 1, what)?;
    if first != 0 {
        return Err(format!("G9: {what}: first offset {first}"));
    }
    let len = usize::try_from(last).map_err(|_| format!("G9: {what}: last offset {last}"))?;
    if b.len() < offsets.at + packed_len(offsets.n, offsets.width) + len {
        return Err(format!("G9: {what}: last offset {last} beyond the chunk"));
    }
    Ok(len)
}

/// Value `i`'s bytes of an offsets array (G9 per accessed value: non-decreasing, in bounds).
fn slice_at<'a>(
    b: &'a [u8],
    offsets: &ForHdr,
    bytes: &Range<usize>,
    i: usize,
    what: &str,
) -> Result<&'a [u8], String> {
    let lo = offsets.get(b, i, what)?;
    let hi = offsets.get(b, i + 1, what)?;
    if lo > hi || hi > bytes.len() as u64 {
        return Err(format!("G9: {what}: offsets {lo}..{hi} of {}", bytes.len()));
    }
    Ok(&b[bytes.start + lo as usize..bytes.start + hi as usize])
}

/// Unpacks offsets `1..offsets.n` (given `offsets.base == 0` from `plain_ends`) in blocks of 64
/// and passes each to `f`.
#[inline]
fn for_each_offset(
    b: &[u8],
    offsets: &ForHdr,
    f: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), String> {
    if offsets.n <= 1 {
        return Ok(());
    }
    for_each_offset_range(b, offsets, 1..offsets.n, f)
}

/// Unpacks offsets in `range` (given `offsets.base == 0` from `plain_ends`) in blocks of 64
/// and passes each to `f`.
#[inline]
fn for_each_offset_range(
    b: &[u8],
    offsets: &ForHdr,
    range: Range<usize>,
    mut f: impl FnMut(u64) -> Result<(), String>,
) -> Result<(), String> {
    if range.is_empty() {
        return Ok(());
    }
    let w = usize::from(offsets.width);
    if w == 0 {
        for _ in range {
            f(0)?;
        }
        return Ok(());
    }
    let packed = offsets.packed(b);
    let mut i = range.start;
    let end = range.end;
    if (1..=56).contains(&w) && packed.len() >= 8 {
        let wide = (packed.len() - 8) * 8 / w + 1;
        // Advance to a multiple of 8 so `i * w` is byte-aligned for every width `w`.
        let first_aligned = ((i + 7) & !7).min(end);
        while i < first_aligned {
            f(unpack_one(packed, offsets.width, i))?;
            i += 1;
        }
        let mut block = [0u64; FOR_BLOCK];
        while i + FOR_BLOCK <= end && i + FOR_BLOCK <= wide {
            unpack_block(&packed[i * w / 8..], w, &mut block);
            for &hi_u64 in &block {
                f(hi_u64)?;
            }
            i += FOR_BLOCK;
        }
    }
    while i < end {
        f(unpack_one(packed, offsets.width, i))?;
        i += 1;
    }
    Ok(())
}

/// Inline lexicographical byte-slice `<`, avoiding per-row `memcmp` call overhead on short slices.
#[inline]
fn slice_lt(a: &[u8], b: &[u8]) -> bool {
    let n = a.len().min(b.len());
    let mut i = 0;
    while i + 8 <= n {
        let aw = u64::from_be_bytes(a[i..i + 8].try_into().expect("8 bytes"));
        let bw = u64::from_be_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        if aw != bw {
            return aw < bw;
        }
        i += 8;
    }
    while i < n {
        if a[i] != b[i] {
            return a[i] < b[i];
        }
        i += 1;
    }
    a.len() < b.len()
}

/// Binary-searches sorted RLE run ends (`0 < ends[0] < ... < ends[runs - 1] == q`) for the
/// run containing non-NULL index `j`. Total even on unverified structural chunks.
fn rle_run_of(b: &[u8], ends: &ForHdr, runs: usize, j: usize) -> Result<usize, String> {
    let target = j as u64;
    let mut lo = 0usize;
    let mut hi = runs;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let e = ends.get(b, mid, "RLE ends")?;
        if e <= target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= runs {
        return Err(format!("G7: RLE index {j} past all {runs} runs"));
    }
    Ok(lo)
}

/// Encodes FSST-compressed values: `FsstTable | FOR_u64(n + 1) offsets | compressed bytes`.
fn fsst_encode_slice(values: &[&[u8]]) -> Option<Vec<u8>> {
    let total: usize = values.iter().map(|v| v.len()).sum();
    if total < FSST_MIN_BYTES {
        return None;
    }
    let encoder = FsstEncoder::train(values)?;
    let mut offsets = Vec::with_capacity(values.len() + 1);
    let mut payload = Vec::with_capacity(total / 2);
    offsets.push(0u64);
    for v in values {
        encoder.compress_one(v, &mut payload);
        offsets.push(payload.len() as u64);
    }
    let mut data = Vec::with_capacity(1024 + payload.len() + values.len() * 2);
    encoder.table().encode(&mut data);
    put_for_u64(&offsets, &mut data);
    data.extend_from_slice(&payload);
    Some(data)
}

// ---------------------------------------------------------------------------------------------
// The writer

/// The candidates of one slot: `(encoding, data bytes)`.
fn candidates(
    t: PhysicalType,
    values: &Column,
    allow_json_shred: bool,
) -> Vec<(Encoding, Vec<u8>)> {
    let present: Vec<usize> = (0..values.len())
        .filter(|i| values.validity()[*i])
        .collect();
    let q = present.len();
    let mut out = Vec::new();
    match (values.data(), t) {
        (ColumnVec::Int64(v), PhysicalType::I64) => {
            let biased: Vec<u64> = present.iter().map(|i| bias(v[*i])).collect();
            let mut data = Vec::new();
            put_for_u64(&biased, &mut data);
            out.push((Encoding::For, data));
            if q > 0 {
                // RLE candidate when at least one adjacent pair repeats (otherwise RLE is strictly
                // larger than FOR by the run-count + run-ends header).
                let mut ends = Vec::new();
                let mut run_vals = Vec::new();
                let mut cur = biased[0];
                for (idx, &x) in biased.iter().enumerate().skip(1) {
                    if x != cur {
                        ends.push(idx as u64);
                        run_vals.push(cur);
                        cur = x;
                    }
                }
                ends.push(q as u64);
                run_vals.push(cur);
                if ends.len() < q {
                    let mut data = Vec::new();
                    data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                    put_for_u64(&ends, &mut data);
                    put_for_u64(&run_vals, &mut data);
                    out.push((Encoding::Rle, data));
                }

                let mut entries = biased.clone();
                entries.sort_unstable();
                entries.dedup();
                let width = width_of((entries.len() - 1) as u64);
                let mut data = Vec::new();
                data.extend_from_slice(&u32::try_from(entries.len()).expect("fits").to_le_bytes());
                put_for_u64(&entries, &mut data);
                data.push(width);
                let codes = biased
                    .iter()
                    .map(|x| entries.binary_search(x).expect("an entry") as u64);
                pack(codes, width, &mut data);
                out.push((Encoding::Dict, data));
            }
        }
        (ColumnVec::Float64(v), PhysicalType::F64) => {
            let mut data = Vec::with_capacity(8 * q);
            for i in &present {
                data.extend_from_slice(&v[*i].get().to_bits().to_le_bytes());
            }
            out.push((Encoding::Float, data));
        }
        (ColumnVec::Bool(v), PhysicalType::Bool) => {
            let mut data = Vec::new();
            put_bitmap(present.iter().map(|i| v[*i]), &mut data);
            out.push((Encoding::Bool, data));
            if q > 0 {
                let first = v[present[0]];
                let mut ends = Vec::new();
                let mut cur = first;
                for (idx, &p) in present.iter().enumerate().skip(1) {
                    let val = v[p];
                    if val != cur {
                        ends.push(idx as u64);
                        cur = val;
                    }
                }
                ends.push(q as u64);
                if ends.len() < q {
                    let mut data = Vec::new();
                    data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                    put_for_u64(&ends, &mut data);
                    data.push(u8::from(first));
                    out.push((Encoding::Rle, data));
                }
            }
        }
        (_, PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes) => {
            let strings: Vec<Value> = present.iter().map(|i| values.get(*i)).collect();
            let raw: Vec<&[u8]> = strings.iter().map(text_bytes).collect();
            let plain = offsets_and_bytes(&raw);
            let plain_len = plain.len();
            out.push((Encoding::Plain, plain));
            if q > 0 {
                let mut best_len = plain_len;
                // For structured JSON (ADR-0049), try JsonShredded first: when shredding already
                // compresses by >= 2x over Plain, skip raw FSST/Dict training over the unshredded
                // JSON blobs (shredded subcolumns also enable subcolumn pushdown).
                let mut shredded_won = false;
                if t == PhysicalType::Json
                    && allow_json_shred
                    && let Some(shredded_data) = json_shredded_candidate(&strings)
                {
                    best_len = best_len.min(shredded_data.len());
                    shredded_won = shredded_data.len() * 2 <= plain_len;
                    out.push((Encoding::JsonShredded, shredded_data));
                }

                if !shredded_won {
                    let mut entries = raw.clone();
                    entries.sort_unstable();
                    entries.dedup();
                    let width = width_of((entries.len() - 1) as u64);
                    let mut packed_codes = Vec::with_capacity(packed_len(q, width));
                    let codes = raw
                        .iter()
                        .map(|x| entries.binary_search(x).expect("an entry") as u64);
                    pack(codes, width, &mut packed_codes);

                    let mut data = Vec::new();
                    data.extend_from_slice(
                        &u32::try_from(entries.len()).expect("fits").to_le_bytes(),
                    );
                    data.extend_from_slice(&offsets_and_bytes(&entries));
                    data.push(width);
                    data.extend_from_slice(&packed_codes);
                    best_len = best_len.min(data.len());
                    out.push((Encoding::Dict, data));

                    if entries.len() < q {
                        // Exact FSST payload lower bound on `entries`: each symbol represents at
                        // most 8 bytes (ADR-0034), so `fsst_entries` is strictly larger than
                        // `sum(ceil(len / 8))`.
                        let dict_fsst_lb = 5
                            + packed_codes.len()
                            + entries.iter().map(|v| v.len().div_ceil(8)).sum::<usize>();
                        if best_len > dict_fsst_lb
                            && let Some(fsst_entries) = fsst_encode_slice(&entries)
                        {
                            let mut df =
                                Vec::with_capacity(5 + fsst_entries.len() + packed_codes.len());
                            df.extend_from_slice(
                                &u32::try_from(entries.len()).expect("fits").to_le_bytes(),
                            );
                            df.extend_from_slice(&fsst_entries);
                            df.push(width);
                            df.extend_from_slice(&packed_codes);
                            best_len = best_len.min(df.len());
                            out.push((Encoding::DictFsst, df));
                        }
                    }

                    // Exact lower bound for raw FSST: each string emits >= ceil(len / 8) payload
                    // bytes (MAX_SYM_LEN = 8) plus table and FOR offset headers. Both `Dict` and
                    // `DictFsst` win ties over `Fsst`, so when `best_len <= fsst_lb` raw FSST
                    // cannot win and training its symbol table can be skipped cleanly.
                    let fsst_payload_lb: usize = raw.iter().map(|v| v.len().div_ceil(8)).sum();
                    let fsst_lb = 11 + fsst_payload_lb;
                    if best_len > fsst_lb
                        && let Some(fsst_data) = fsst_encode_slice(&raw)
                    {
                        out.push((Encoding::Fsst, fsst_data));
                    }
                }
            }
        }
        (data, t) => panic!("a {t:?} slot from column data {data:?}"),
    }
    out
}

/// Tie-breaking rank of each encoding (`ADR-0034`): smaller wins when encoded lengths are equal.
#[inline]
const fn encoding_rank(e: Encoding) -> u8 {
    match e {
        Encoding::For | Encoding::Float | Encoding::Bool => 0,
        Encoding::Rle | Encoding::JsonShredded => 1,
        Encoding::Dict => 2,
        Encoding::DictFsst => 3,
        Encoding::Fsst => 4,
        Encoding::Plain => 5,
    }
}

/// Exact encoded byte length of [`offsets_and_bytes`] without allocating or copying payload bytes.
#[inline]
fn offsets_and_bytes_len(values: &[&[u8]]) -> usize {
    let total: usize = values.iter().map(|v| v.len()).sum();
    let width = width_of(total as u64);
    9 + packed_len(values.len() + 1, width) + total
}

/// DuckDB-style Analyze-then-Encode selector for [`encode_slot_inner`]: computes exact encoded
/// sizes (and strict FSST lower bounds) before allocating or encoding buffers so losing codecs
/// are never materialized, while guaranteeing the exact same `(length, rank)` winner as
/// [`candidates`].
#[allow(clippy::too_many_lines)]
fn choose_best_encoding(
    t: PhysicalType,
    values: &Column,
    allow_json_shred: bool,
) -> (Encoding, Vec<u8>) {
    let validity = values.validity();
    match (values.data(), t) {
        (ColumnVec::Int64(v), PhysicalType::I64) => {
            let mut biased = Vec::with_capacity(v.len());
            for (&x, &ok) in v.iter().zip(validity.iter()) {
                if ok {
                    biased.push(bias(x));
                }
            }
            let q = biased.len();
            if q == 0 {
                let mut data = Vec::with_capacity(9);
                put_for_u64(&biased, &mut data);
                return (Encoding::For, data);
            }
            let mut min = biased[0];
            let mut max = biased[0];
            let mut runs = 1usize;
            let mut prev = biased[0];
            for &x in &biased[1..] {
                min = min.min(x);
                max = max.max(x);
                if x != prev {
                    runs += 1;
                    prev = x;
                }
            }
            let for_width = width_of(max - min);
            let for_len = 9 + packed_len(q, for_width);
            let mut best_len = for_len;

            // Analyze RLE (rank 1: must be strictly smaller than FOR's rank 0).
            let mut rle_choice: Option<(Vec<u64>, Vec<u64>)> = None;
            if runs < q && 4 + 18 + runs <= best_len {
                let mut ends = Vec::with_capacity(runs);
                let mut run_vals = Vec::with_capacity(runs);
                let mut cur = biased[0];
                for (idx, &x) in biased.iter().enumerate().skip(1) {
                    if x != cur {
                        ends.push(idx as u64);
                        run_vals.push(cur);
                        cur = x;
                    }
                }
                ends.push(q as u64);
                run_vals.push(cur);
                let rle_len = 4 + for_u64_len(&ends) + for_u64_len(&run_vals);
                if rle_len < best_len {
                    best_len = rle_len;
                    rle_choice = Some((ends, run_vals));
                }
            }

            // Analyze Dict (rank 2: must be strictly smaller than best_len; impossible when
            // FOR width <= 1 bit/value).
            if for_width > 1 && 14 < best_len {
                let mut entries = biased.clone();
                entries.sort_unstable();
                entries.dedup();
                let width = width_of((entries.len() - 1) as u64);
                let dict_len = 4 + for_u64_len(&entries) + 1 + packed_len(q, width);
                if dict_len < best_len {
                    let mut data = Vec::with_capacity(dict_len);
                    data.extend_from_slice(
                        &u32::try_from(entries.len()).expect("fits").to_le_bytes(),
                    );
                    put_for_u64(&entries, &mut data);
                    data.push(width);
                    let codes = biased
                        .iter()
                        .map(|x| entries.binary_search(x).expect("an entry") as u64);
                    pack(codes, width, &mut data);
                    return (Encoding::Dict, data);
                }
            }

            if let Some((ends, run_vals)) = rle_choice {
                let mut data = Vec::with_capacity(best_len);
                data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                put_for_u64(&ends, &mut data);
                put_for_u64(&run_vals, &mut data);
                return (Encoding::Rle, data);
            }

            let mut data = Vec::with_capacity(for_len);
            put_for_u64(&biased, &mut data);
            (Encoding::For, data)
        }
        (ColumnVec::Float64(v), PhysicalType::F64) => {
            let mut data = Vec::with_capacity(8 * v.len());
            for (&x, &ok) in v.iter().zip(validity.iter()) {
                if ok {
                    data.extend_from_slice(&x.get().to_bits().to_le_bytes());
                }
            }
            (Encoding::Float, data)
        }
        (ColumnVec::Bool(v), PhysicalType::Bool) => {
            let mut q = 0usize;
            let mut runs = 0usize;
            let mut first = false;
            let mut prev = false;
            for (&b, &ok) in v.iter().zip(validity.iter()) {
                if !ok {
                    continue;
                }
                if q == 0 {
                    first = b;
                    prev = b;
                    runs = 1;
                } else if b != prev {
                    runs += 1;
                    prev = b;
                }
                q += 1;
            }
            let bool_len = q.div_ceil(8);
            if q > 0 && runs < q && 4 + 9 + 1 < bool_len {
                let mut ends = Vec::with_capacity(runs);
                let mut idx = 0usize;
                let mut cur = first;
                for (&b, &ok) in v.iter().zip(validity.iter()) {
                    if !ok {
                        continue;
                    }
                    if idx > 0 && b != cur {
                        ends.push(idx as u64);
                        cur = b;
                    }
                    idx += 1;
                }
                ends.push(q as u64);
                let rle_len = 4 + for_u64_len(&ends) + 1;
                if rle_len < bool_len {
                    let mut data = Vec::with_capacity(rle_len);
                    data.extend_from_slice(&u32::try_from(ends.len()).expect("fits").to_le_bytes());
                    put_for_u64(&ends, &mut data);
                    data.push(u8::from(first));
                    return (Encoding::Rle, data);
                }
            }
            let mut data = Vec::with_capacity(bool_len);
            put_bitmap(
                v.iter()
                    .zip(validity.iter())
                    .filter_map(|(&b, &ok)| ok.then_some(b)),
                &mut data,
            );
            (Encoding::Bool, data)
        }
        (col_data, PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes) => {
            let mut raw: Vec<&[u8]> = Vec::with_capacity(validity.len());
            match col_data {
                ColumnVec::Text(v) => {
                    for (s, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(s.as_bytes());
                        }
                    }
                }
                ColumnVec::Dict(d) => {
                    for (&code, &ok) in d.codes.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(d.string(code).as_bytes());
                        }
                    }
                }
                ColumnVec::Json(v) => {
                    for (j, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(j.as_str().as_bytes());
                        }
                    }
                }
                ColumnVec::Bytes(v) => {
                    for (b, &ok) in v.iter().zip(validity.iter()) {
                        if ok {
                            raw.push(b.as_ref());
                        }
                    }
                }
                other => panic!("a {t:?} slot from column data {other:?}"),
            }
            let q = raw.len();
            let plain_len = offsets_and_bytes_len(&raw);
            if q == 0 {
                return (Encoding::Plain, offsets_and_bytes(&raw));
            }
            let mut best: Option<(Encoding, Vec<u8>)> = None;
            let mut best_key = (plain_len, encoding_rank(Encoding::Plain));

            // Structured JSON: try JsonShredded first without ever materializing `Plain`.
            let mut shredded_won = false;
            if t == PhysicalType::Json
                && allow_json_shred
                && let ColumnVec::Json(v) = col_data
            {
                let docs: Vec<&Json> = v
                    .iter()
                    .zip(validity.iter())
                    .filter_map(|(j, &ok)| ok.then_some(j))
                    .collect();
                if let Some(shredded_data) = json_shredded_candidate_docs(&docs) {
                    let key = (shredded_data.len(), encoding_rank(Encoding::JsonShredded));
                    shredded_won = shredded_data.len() * 2 <= plain_len;
                    if key < best_key {
                        best_key = key;
                        best = Some((Encoding::JsonShredded, shredded_data));
                    }
                }
            }

            if !shredded_won {
                let mut entries = raw.clone();
                entries.sort_unstable();
                entries.dedup();
                let k = entries.len();
                let width = width_of((k - 1) as u64);
                let codes_len = packed_len(q, width);
                let dict_len = 4 + offsets_and_bytes_len(&entries) + 1 + codes_len;
                let dict_key = (dict_len, encoding_rank(Encoding::Dict));
                let dict_fsst_lb = if k < q {
                    5 + codes_len + entries.iter().map(|v| v.len().div_ceil(8)).sum::<usize>()
                } else {
                    usize::MAX
                };
                let dict_fsst_lb_key = (dict_fsst_lb, encoding_rank(Encoding::DictFsst));

                // Only run the `q` binary searches and bit-pack codes if Dict or DictFsst can
                // actually beat the current best (skips all code packing on unique columns like
                // SKUs or names where `k == q`).
                if dict_key < best_key || dict_fsst_lb_key < best_key {
                    let mut packed_codes = Vec::with_capacity(codes_len);
                    let codes = raw
                        .iter()
                        .map(|x| entries.binary_search(x).expect("an entry") as u64);
                    pack(codes, width, &mut packed_codes);

                    if dict_key < best_key {
                        let mut data = Vec::with_capacity(dict_len);
                        data.extend_from_slice(&u32::try_from(k).expect("fits").to_le_bytes());
                        data.extend_from_slice(&offsets_and_bytes(&entries));
                        data.push(width);
                        data.extend_from_slice(&packed_codes);
                        best_key = dict_key;
                        best = Some((Encoding::Dict, data));
                    }

                    if k < q
                        && dict_fsst_lb_key < best_key
                        && let Some(fsst_entries) = fsst_encode_slice(&entries)
                    {
                        let df_len = 5 + fsst_entries.len() + packed_codes.len();
                        let df_key = (df_len, encoding_rank(Encoding::DictFsst));
                        if df_key < best_key {
                            let mut df = Vec::with_capacity(df_len);
                            df.extend_from_slice(&u32::try_from(k).expect("fits").to_le_bytes());
                            df.extend_from_slice(&fsst_entries);
                            df.push(width);
                            df.extend_from_slice(&packed_codes);
                            best_key = df_key;
                            best = Some((Encoding::DictFsst, df));
                        }
                    }
                }

                let fsst_lb = 11 + raw.iter().map(|v| v.len().div_ceil(8)).sum::<usize>();
                let fsst_lb_key = (fsst_lb, encoding_rank(Encoding::Fsst));
                if fsst_lb_key < best_key
                    && let Some(fsst_data) = fsst_encode_slice(&raw)
                {
                    let key = (fsst_data.len(), encoding_rank(Encoding::Fsst));
                    if key < best_key {
                        best = Some((Encoding::Fsst, fsst_data));
                    }
                }
            }

            best.unwrap_or_else(|| (Encoding::Plain, offsets_and_bytes(&raw)))
        }
        (data, t) => panic!("a {t:?} slot from column data {data:?}"),
    }
}

fn json_shredded_candidate(strings: &[Value]) -> Option<Vec<u8>> {
    let docs: Vec<&Json> = strings
        .iter()
        .map(|v| match v {
            Value::Json(j) => j,
            other => unreachable!("Json slot value {other:?}"),
        })
        .collect();
    json_shredded_candidate_docs(&docs)
}

fn json_shredded_candidate_docs(docs: &[&Json]) -> Option<Vec<u8>> {
    let shredded = shred_json_batch(docs, MAX_SHREDDED_PATHS).ok().flatten()?;
    let mut data = Vec::new();
    data.extend_from_slice(
        &u16::try_from(shredded.subcolumns.len())
            .expect("capped by MAX_SHREDDED_PATHS")
            .to_le_bytes(),
    );
    let mut chunk_buf = Vec::new();
    for sc in &shredded.subcolumns {
        let path_bytes = sc.path.as_bytes();
        data.extend_from_slice(
            &u16::try_from(path_bytes.len())
                .expect("capped by MAX_SHREDDED_PATH_LEN")
                .to_le_bytes(),
        );
        data.extend_from_slice(path_bytes);
        let type_tag: u8 = match sc.data_type {
            DataType::Int64 => 1,
            DataType::Float64 => 2,
            DataType::Bool => 3,
            DataType::Text => 4,
            other => unreachable!("shredded subcolumn type {other:?}"),
        };
        data.push(type_tag);
        let zone = Zone::of_column(&sc.column);
        zone.encode(&mut data);
        chunk_buf.clear();
        encode_slot_inner(
            ColumnSpec {
                data_type: sc.data_type,
                nullable: true,
            },
            &sc.column,
            false,
            &mut chunk_buf,
        );
        data.extend_from_slice(&u32::try_from(chunk_buf.len()).expect("fits").to_le_bytes());
        data.extend_from_slice(&chunk_buf);
    }
    if let Some(res) = &shredded.residual {
        chunk_buf.clear();
        encode_slot_inner(
            ColumnSpec {
                data_type: DataType::Json,
                nullable: true,
            },
            res,
            false,
            &mut chunk_buf,
        );
        data.extend_from_slice(&u32::try_from(chunk_buf.len()).expect("fits").to_le_bytes());
        data.extend_from_slice(&chunk_buf);
    } else {
        data.extend_from_slice(&0u32.to_le_bytes());
    }
    Some(data)
}

fn text_bytes(v: &Value) -> &[u8] {
    match v {
        Value::Text(s) => s.as_bytes(),
        Value::Json(j) => j.as_str().as_bytes(),
        Value::Bytes(b) => b,
        other => unreachable!("text bytes of {other:?}"),
    }
}

/// `FOR_u64(n + 1)` offsets then the bytes of `values`.
fn offsets_and_bytes(values: &[&[u8]]) -> Vec<u8> {
    let mut offsets = Vec::with_capacity(values.len() + 1);
    let mut end = 0u64;
    offsets.push(0);
    for v in values {
        end += v.len() as u64;
        offsets.push(end);
    }
    let mut data = Vec::new();
    put_for_u64(&offsets, &mut data);
    for v in values {
        data.extend_from_slice(v);
    }
    data
}

fn encode_slot_inner(
    spec: ColumnSpec,
    values: &Column,
    allow_json_shred: bool,
    out: &mut Vec<u8>,
) -> Encoding {
    let t = spec.data_type.physical();
    assert_eq!(
        values.data_type().physical(),
        t,
        "a slot of {:?}",
        spec.data_type
    );
    let nulls = values.validity().iter().any(|v| !v);
    assert!(!nulls || spec.nullable, "NULL in a NOT NULL slot");
    let (encoding, data) = choose_best_encoding(t, values, allow_json_shred);
    let from = out.len();
    out.push(encoding as u8);
    out.push(u8::from(nulls));
    if nulls {
        put_bitmap(values.validity().iter().copied(), out);
    }
    out.extend_from_slice(&data);
    seal(out, from);
    encoding
}

/// Encodes one slot of a group (`values` holds its puts in entry order, NULLs by validity),
/// choosing the smallest admissible encoding with ties FOR, FLOAT, BOOL < RLE, JSON_SHREDDED <
/// DICT < DICT_FSST < FSST < PLAIN. Writes `encoding u8 | nulls u8 | [validity] | data | crc u32`.
/// Dispatch by `PhysicalType`.
///
/// # Panics
///
/// If `values` is not of `spec`'s type, or holds a NULL for a NOT NULL column.
pub fn encode_slot(spec: ColumnSpec, values: &Column, out: &mut Vec<u8>) -> Encoding {
    encode_slot_inner(spec, values, true, out)
}

/// The encoded length of every admissible encoding of `values` (the writer's choice; test
/// support for `writer_chooses_the_smallest_encoding`), data bytes only.
pub fn candidate_lengths(spec: ColumnSpec, values: &Column) -> Vec<(Encoding, usize)> {
    candidates(spec.data_type.physical(), values, true)
        .into_iter()
        .map(|(e, d)| (e, d.len()))
        .collect()
}

#[cfg(test)]
mod tests;
