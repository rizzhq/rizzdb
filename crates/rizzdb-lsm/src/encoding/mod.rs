//! Column chunk encodings of run format 2 (docs/internals/storage-and-wal.md decisions 4–5): one slot's values in one
//! row group, written by [`encode_slot`] and read in place by [`ValueChunk`], and the FOR-packed
//! key arrays ([`PackedU64`]).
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
//! | 6 | RLE | `I64`, `Bool` | unimplemented; refused (G6) |
//!
//! `FOR_u64(n) = base u64 | width u8 | packed(n values of v − base)`, LSB first, padding bits 0;
//! `FOR_i64` is `FOR_u64` of `v XOR 2^63` (order-preserving). DICT entries are `FOR_i64(k)`
//! (`I64`) or `FOR_u64(k + 1)` offsets then the bytes (`Text`, `Json`), sorted, unique, every
//! one used; codes are `width_of(k − 1)` bits. With `q = 0` a slot uses its type's base encoding
//! (FOR, FLOAT, BOOL, PLAIN) with empty data.
//!
//! **Checks** (docs/internals/storage-and-wal.md). A chunk is built [`Checked::Structural`]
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
    BLOB_REF_LEN, BlobKind, BlobReader, BlobRef, Column, ColumnVec, DataType, F32, F64, Json,
    MAX_SHREDDED_PATH_LEN, MAX_SHREDDED_PATHS, MAX_VALUE_BYTES, Physical, PhysicalType, Value,
    reconstruct_json_row,
};

use crate::colblock::{ColumnSpec, Zone, packed_len, unpack_one, width_of};
use crate::fsst::FsstTable;

/// The bias that maps `i64` order onto `u64` order (`v XOR 2^63`).
const BIAS: u64 = 1 << 63;
/// Slots per validity rank entry.
const RANK_SLOTS: usize = 512;
/// Minimum raw byte payload before training an FSST symbol table on a chunk.
const FSST_MIN_BYTES: usize = 512;

/// The encoding byte of a value chunk (docs/internals/storage-and-wal.md; rule G6).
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
    /// Dynamically shredded JSON subcolumns (docs/internals/indexes-and-segments.md) plus optional lossless residual.
    JsonShredded = 9,
    /// Blocked 128-value second-difference (delta-of-delta) encoding for `I64` / `Timestamp` columns.
    Delta2 = 10,
    /// Blocked 128-value Gorilla/Chimp XOR bitstream encoding for `F64` columns.
    FloatXor = 11,
    /// Fixed-width 16-byte little-endian signed 128-bit integers (wide `Decimal` units; docs/internals/sql-and-types.md).
    Int128 = 12,
    /// Mixed inline payloads and 24-byte out-of-row [`BlobRef`]s (`ADR-0089`).
    BlobMixed = 13,
    /// Canonical `f32` bits (`q × u32`).
    Float32 = 14,
    /// Fixed-width 16-byte calendar + time `Interval` (`micros LE | days LE | months LE`; `docs/internals/sql-and-types.md`).
    Interval = 15,
}

/// Out-of-row `(put_index, BlobKind, BlobRef)` positions extracted from a `BlobMixed` chunk.
pub type ColumnBlobs = Vec<(u32, BlobKind, BlobRef)>;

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
            10 => Encoding::Delta2,
            11 => Encoding::FloatXor,
            12 => Encoding::Int128,
            13 => Encoding::BlobMixed,
            14 => Encoding::Float32,
            15 => Encoding::Interval,
            _ => return None,
        })
    }

    /// The encoding a slot of `t` uses when it holds no value (`q = 0`; rule G6).
    pub fn base_of(t: PhysicalType) -> Self {
        match t {
            PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64 => Encoding::For,
            PhysicalType::I128 => Encoding::Int128,
            PhysicalType::Interval => Encoding::Interval,
            PhysicalType::F32 => Encoding::Float32,
            PhysicalType::F64 => Encoding::Float,
            PhysicalType::Bool => Encoding::Bool,
            PhysicalType::Text | PhysicalType::Json | PhysicalType::Bytes | PhysicalType::Array => {
                Encoding::Plain
            }
        }
    }

    /// Whether a slot of `t` may use this encoding (G6).
    pub fn admits(self, t: PhysicalType) -> bool {
        matches!(
            (self, t),
            (
                Encoding::For | Encoding::Delta2,
                PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64
            ) | (Encoding::Int128, PhysicalType::I128)
                | (Encoding::Interval, PhysicalType::Interval)
                | (Encoding::Float32, PhysicalType::F32)
                | (Encoding::Float | Encoding::FloatXor, PhysicalType::F64)
                | (Encoding::Bool, PhysicalType::Bool)
                | (
                    Encoding::Rle,
                    PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64 | PhysicalType::Bool
                )
                | (Encoding::JsonShredded, PhysicalType::Json)
                | (
                    Encoding::Dict,
                    PhysicalType::I16
                        | PhysicalType::I32
                        | PhysicalType::I64
                        | PhysicalType::Text
                        | PhysicalType::Json
                        | PhysicalType::Bytes
                        | PhysicalType::Array
                )
                | (
                    Encoding::Plain | Encoding::Fsst | Encoding::DictFsst | Encoding::BlobMixed,
                    PhysicalType::Text
                        | PhysicalType::Json
                        | PhysicalType::Bytes
                        | PhysicalType::Array
                )
        )
    }
}

/// How much of a chunk has been checked (docs/internals/storage-and-wal.md; finding H4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    /// G1 and the header rules: CRC, encoding byte, widths ≤ 64, every length and offset
    /// within bounds, validity popcount, the last offset. Every access is in bounds.
    Structural,
    /// Every rule G6–G12 (UTF-8 and canonical JSON included).
    Full,
}

mod analyze;
mod decode;
mod decode_int;
mod error;
mod for_pack;
mod fused;
mod json_shred;
mod select;
mod ts_codecs;

#[cfg(test)]
pub use analyze::candidate_lengths;
pub use analyze::{encode_slot, encode_slot_blob_mixed};
pub use error::ColumnDecodeError;
#[cfg(not(kani))]
use for_pack::ForHdr;
pub use for_pack::{ForDecodeError, PackedU64, put_for_u64};
#[cfg(kani)]
pub(crate) use for_pack::{ForHdr, put_for_u64_with};
pub use fused::FusedCheck;
pub use ts_codecs::TsDecodeError;
use ts_codecs::block_slice;
use ts_codecs::{DELTA2_BLOCK, FLOAT_XOR_BLOCK};
#[cfg(not(kani))]
use ts_codecs::{decode_delta2_block, decode_float_xor_block};
#[cfg(kani)]
pub(crate) use ts_codecs::{
    decode_delta2_block, decode_float_xor_block, zigzag_decode, zigzag_encode,
};

use for_pack::{bias, bit, body_of, unbias, unpack_block};
use fused::{
    FOR_BLOCK, check_bitmap_padding, check_text_bytes, for_each_offset, i64_ok, i64_value,
    plain_ends, rle_run_of, slice_at, slice_lt, text_value,
};

/// Wrapper around `Arc<dyn BlobReader>` implementing `Debug` so `ValueChunk` keeps `#[derive(Debug)]`.
#[derive(Clone)]
struct SharedBlobReader(Arc<dyn BlobReader>);

impl std::fmt::Debug for SharedBlobReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobReader")
    }
}

// ---------------------------------------------------------------------------------------------
// Value chunks

/// One typed shredded subcolumn inside an [`Encoding::JsonShredded`] chunk (docs/internals/indexes-and-segments.md).
#[derive(Clone, Debug)]
struct ShreddedSubcol {
    path: Arc<str>,
    data_type: DataType,
    zone: Zone,
    chunk: ValueChunk,
}

/// Strict minimum serialized JSON bytes contributed per non-null row by one shredded leaf key
/// (`"<leaf>":<val>`). Using only the leaf segment remains sound even when siblings share a
/// long nested prefix.
#[inline]
fn shredded_leaf_key_min_bytes(path: &str) -> usize {
    path.rsplit('.').next().map_or(0, str::len) + 4
}

/// Borrowed view of one typed shredded subcolumn inside an [`Encoding::JsonShredded`] chunk
/// (`docs/internals/indexes-and-segments.md`).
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
    /// Byte offset of `q` little-endian `i128`s.
    Int128(usize),
    /// Byte offset of `q` 16-byte little-endian `Interval`s (`docs/internals/sql-and-types.md`).
    Interval(usize),
    /// Byte offset of `q` canonical `u32`s (`f32`).
    Float32(usize),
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
    Delta2 {
        offsets: ForHdr,
        bytes: Range<usize>,
    },
    FloatXor {
        offsets: ForHdr,
        bytes: Range<usize>,
    },
    /// Mixed inline payloads and 24-byte out-of-row [`BlobRef`]s (`ADR-0089`).
    BlobMixed {
        blob_bitmap: usize,
        blob_rank: Box<[u32]>,
        blob_count: usize,
        blob_refs: usize,
        inline_offsets: Option<ForHdr>,
        inline_bytes: Range<usize>,
        reader: Option<SharedBlobReader>,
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
        dict.codes.reserve(capacity.min(65_536));
        Column::typed(
            DataType::Text,
            ColumnVec::Dict(dict),
            Vec::with_capacity(capacity.min(1 << 16)),
        )
    }
}

impl ValueChunk {
    /// The structural check of `bytes` (the chunk with its CRC) as slot `spec` of a group with
    /// `puts` puts; builds the validity rank (one `u32` per 512 slots). Total on any input; the
    /// error names the rule.
    ///
    /// # Errors
    ///
    /// The violated rule (G1, G6, G7, G8, G9, G11, G14).
    pub fn structural(
        bytes: Arc<[u8]>,
        spec: ColumnSpec,
        puts: u32,
    ) -> Result<Self, ColumnDecodeError> {
        let puts_u32 = puts;
        let puts = puts as usize;
        let body = body_of(&bytes)?;
        let t = spec.data_type.physical();
        let (&enc, rest) = body
            .split_first()
            .ok_or(ColumnDecodeError::Rule("G6: empty chunk"))?;
        let encoding = Encoding::of_byte(enc).ok_or(ColumnDecodeError::UnknownEncoding(enc))?;
        if !encoding.admits(t) {
            return Err(ColumnDecodeError::EncodingForType {
                encoding,
                data_type: spec.data_type,
            });
        }
        let nulls = *rest
            .first()
            .ok_or(ColumnDecodeError::Rule("G11: nulls byte missing"))?;
        let mut at = 2;
        let (validity, q) = match nulls {
            0 => (None, puts),
            1 => {
                if !spec.nullable {
                    return Err(ColumnDecodeError::Rule("G11: NULLs in a NOT NULL column"));
                }
                let len = puts.div_ceil(8);
                let map = body
                    .get(at..at + len)
                    .ok_or(ColumnDecodeError::Rule("G11: validity truncated"))?;
                check_bitmap_padding(body, at, puts, "G11: validity")?;
                let q: usize = map.iter().map(|b| b.count_ones() as usize).sum();
                if q >= puts {
                    return Err(ColumnDecodeError::ValidityCount {
                        set: u32::try_from(q).unwrap_or(u32::MAX),
                        puts: puts_u32,
                    });
                }
                let v = at;
                at += len;
                (Some(v), q)
            }
            n => return Err(ColumnDecodeError::InvalidNullsByte(n)),
        };
        if q == 0 && encoding != Encoding::base_of(t) {
            return Err(ColumnDecodeError::EncodingWithoutValues(encoding));
        }
        let data = match encoding {
            Encoding::For => Data::For(ForHdr::parse(body, &mut at, q, "FOR")?),
            Encoding::Int128 => {
                let start = at;
                let len = q
                    .checked_mul(16)
                    .ok_or(ColumnDecodeError::Rule("G7: INT128 length overflow"))?;
                at = at
                    .checked_add(len)
                    .ok_or(ColumnDecodeError::Rule("G7: INT128 length overflow"))?;
                Data::Int128(start)
            }
            Encoding::Interval => {
                let start = at;
                let len = q
                    .checked_mul(16)
                    .ok_or(ColumnDecodeError::Rule("G7: INTERVAL length overflow"))?;
                at = at
                    .checked_add(len)
                    .ok_or(ColumnDecodeError::Rule("G7: INTERVAL length overflow"))?;
                Data::Interval(start)
            }
            Encoding::Float32 => {
                let start = at;
                at += 4 * q;
                Data::Float32(start)
            }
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
                    .ok_or(ColumnDecodeError::Rule("G8: k truncated"))?;
                at += 4;
                if k == 0 || k > q {
                    return Err(ColumnDecodeError::DictCount { k, q });
                }
                let entries =
                    if matches!(t, PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64) {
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
                    .ok_or(ColumnDecodeError::Rule("G8: code width truncated"))?;
                if width > 32 {
                    return Err(ColumnDecodeError::DictCodeWidth { width, k: None });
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
                    .ok_or(ColumnDecodeError::Rule("G7: RLE runs truncated"))?;
                at += 4;
                if runs == 0 || runs > q {
                    return Err(ColumnDecodeError::RleRunCount { runs, q });
                }
                let ends = ForHdr::parse(body, &mut at, runs, "RLE ends")?;
                let last_end = ends.get(body, runs - 1, "RLE ends")?;
                if last_end != q as u64 {
                    return Err(ColumnDecodeError::RleLastEnd { last_end, q });
                }
                if matches!(t, PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64) {
                    let values = ForHdr::parse(body, &mut at, runs, "RLE values")?;
                    Data::RleI64 { runs, ends, values }
                } else {
                    let first_byte = *body.get(at).ok_or(ColumnDecodeError::Rule(
                        "G7: RLE bool first value truncated",
                    ))?;
                    at += 1;
                    let first = match first_byte {
                        0 => false,
                        1 => true,
                        other => return Err(ColumnDecodeError::RleInvalidBoolFirst(other)),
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
                    .ok_or(ColumnDecodeError::Rule("G8: k truncated"))?;
                at += 4;
                if k == 0 || k > q {
                    return Err(ColumnDecodeError::DictCount { k, q });
                }
                let dict_region_start = at;
                let table = Arc::new(FsstTable::parse(body, &mut at, "DICT_FSST")?);
                let offsets = ForHdr::parse(body, &mut at, k + 1, "DICT offsets")?;
                let len = plain_ends(body, &offsets, "DICT offsets")?;
                let bytes = at..at + len;
                at += len;
                let width = *body
                    .get(at)
                    .ok_or(ColumnDecodeError::Rule("G8: code width truncated"))?;
                if width > 32 {
                    return Err(ColumnDecodeError::DictCodeWidth { width, k: None });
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
                    .ok_or(ColumnDecodeError::Rule(
                        "G6: JsonShredded subcol_count truncated",
                    ))?;
                at += 2;
                if subcol_count == 0 || subcol_count > MAX_SHREDDED_PATHS {
                    return Err(ColumnDecodeError::JsonShreddedField {
                        what: "subcol_count",
                        value: subcol_count as u64,
                    });
                }
                let q_u32 =
                    u32::try_from(q).map_err(|_| ColumnDecodeError::Rule("G14: q exceeds u32"))?;
                let mut subcols: Vec<ShreddedSubcol> = Vec::with_capacity(subcol_count.min(4096));
                for _ in 0..subcol_count {
                    let path_len = body
                        .get(at..at + 2)
                        .map(|b| u16::from_le_bytes(b.try_into().expect("2")) as usize)
                        .ok_or(ColumnDecodeError::Rule(
                            "G14: JsonShredded path_len truncated",
                        ))?;
                    at += 2;
                    if path_len == 0 || path_len > MAX_SHREDDED_PATH_LEN {
                        return Err(ColumnDecodeError::JsonShreddedField {
                            what: "path_len",
                            value: path_len as u64,
                        });
                    }
                    let path_bytes = body
                        .get(at..at + path_len)
                        .ok_or(ColumnDecodeError::Rule("G14: JsonShredded path truncated"))?;
                    at += path_len;
                    let path_str = std::str::from_utf8(path_bytes).map_err(|_| {
                        ColumnDecodeError::Rule("G12: JsonShredded path invalid UTF-8")
                    })?;
                    if path_str.contains('\0') || path_str.split('.').any(str::is_empty) {
                        return Err(ColumnDecodeError::Rule("G6: JsonShredded invalid path"));
                    }
                    if let Some(prev) = subcols.last()
                        && prev.path.as_bytes() >= path_str.as_bytes()
                    {
                        return Err(ColumnDecodeError::Rule(
                            "G6: JsonShredded paths not strictly ascending",
                        ));
                    }
                    if subcols.iter().any(|prev| {
                        path_str
                            .strip_prefix(prev.path.as_ref())
                            .is_some_and(|rest| rest.starts_with('.'))
                    }) {
                        return Err(ColumnDecodeError::Rule(
                            "G6: JsonShredded path conflicts with parent path",
                        ));
                    }
                    let type_tag = *body.get(at).ok_or(ColumnDecodeError::Rule(
                        "G14: JsonShredded type_tag truncated",
                    ))?;
                    at += 1;
                    let data_type = match type_tag {
                        1 => DataType::Int64,
                        2 => DataType::Float64,
                        3 => DataType::Bool,
                        4 => DataType::Text,
                        other => {
                            return Err(ColumnDecodeError::JsonShreddedField {
                                what: "type_tag",
                                value: u64::from(other),
                            });
                        }
                    };
                    let zone = Zone::decode(body, &mut at, data_type)?;
                    let chunk_len = body
                        .get(at..at + 4)
                        .map(|b| u32::from_le_bytes(b.try_into().expect("4")) as usize)
                        .ok_or(ColumnDecodeError::Rule(
                            "G14: JsonShredded chunk_len truncated",
                        ))?;
                    at += 4;
                    let chunk_end = at.checked_add(chunk_len).ok_or(ColumnDecodeError::Rule(
                        "G14: JsonShredded subcolumn truncated",
                    ))?;
                    let chunk_bytes = body.get(at..chunk_end).ok_or(ColumnDecodeError::Rule(
                        "G14: JsonShredded subcolumn truncated",
                    ))?;
                    at = chunk_end;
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
                    .ok_or(ColumnDecodeError::Rule(
                        "G14: JsonShredded residual_len truncated",
                    ))?;
                at += 4;
                let residual = if residual_len == 0 {
                    None
                } else {
                    let res_end = at.checked_add(residual_len).ok_or(ColumnDecodeError::Rule(
                        "G14: JsonShredded residual truncated",
                    ))?;
                    let res_bytes = body.get(at..res_end).ok_or(ColumnDecodeError::Rule(
                        "G14: JsonShredded residual truncated",
                    ))?;
                    at = res_end;
                    if res_bytes.first() == Some(&(Encoding::JsonShredded as u8)) {
                        return Err(ColumnDecodeError::Rule(
                            "G6: JsonShredded residual cannot be JsonShredded",
                        ));
                    }
                    let res_chunk = ValueChunk::structural(
                        Arc::from(res_bytes),
                        ColumnSpec {
                            data_type: DataType::Json,
                            nullable: true,
                        },
                        q_u32,
                    )?;
                    if res_chunk.encoding == Encoding::JsonShredded {
                        return Err(ColumnDecodeError::Rule(
                            "G6: JsonShredded residual cannot be JsonShredded",
                        ));
                    }
                    Some(Arc::new(res_chunk))
                };
                Data::JsonShredded {
                    subcols: subcols.into(),
                    residual,
                }
            }
            Encoding::Delta2 => {
                if q < 3 {
                    return Err(ColumnDecodeError::TsMinValues {
                        codec: "Delta2",
                        min: 3,
                        q,
                    });
                }
                let n_blocks = q.div_ceil(DELTA2_BLOCK);
                let offsets = ForHdr::parse(body, &mut at, n_blocks + 1, "Delta2 offsets")?;
                let len = plain_ends(body, &offsets, "Delta2 offsets")?;
                let bytes = at..at + len;
                at += len;
                Data::Delta2 { offsets, bytes }
            }
            Encoding::FloatXor => {
                if q < 2 {
                    return Err(ColumnDecodeError::TsMinValues {
                        codec: "FloatXor",
                        min: 2,
                        q,
                    });
                }
                let n_blocks = q.div_ceil(FLOAT_XOR_BLOCK);
                let offsets = ForHdr::parse(body, &mut at, n_blocks + 1, "FloatXor offsets")?;
                let len = plain_ends(body, &offsets, "FloatXor offsets")?;
                let bytes = at..at + len;
                at += len;
                Data::FloatXor { offsets, bytes }
            }
            Encoding::BlobMixed => {
                if q == 0 {
                    return Err(ColumnDecodeError::Rule("G7: BlobMixed requires q >= 1"));
                }
                let bm_len = q.div_ceil(8);
                let bm = body
                    .get(at..at + bm_len)
                    .ok_or(ColumnDecodeError::Rule("G7: BlobMixed bitmap truncated"))?;
                check_bitmap_padding(body, at, q, "G7: BlobMixed bitmap")?;
                let blob_bitmap = at;
                at += bm_len;
                let blocks = q.div_ceil(RANK_SLOTS);
                let mut blob_rank = Vec::with_capacity(blocks.min(1 << 16));
                let mut blob_count = 0usize;
                for blk in 0..blocks {
                    blob_rank.push(u32::try_from(blob_count).expect("fits"));
                    let end = ((blk + 1) * RANK_SLOTS).min(q);
                    let ones: u32 = bm[blk * RANK_SLOTS / 8..end.div_ceil(8)]
                        .iter()
                        .map(|byte| byte.count_ones())
                        .sum();
                    blob_count += ones as usize;
                }
                if blob_count == 0 {
                    return Err(ColumnDecodeError::Rule(
                        "G7: BlobMixed requires at least one blob ref",
                    ));
                }
                let refs_len =
                    blob_count
                        .checked_mul(BLOB_REF_LEN)
                        .ok_or(ColumnDecodeError::Rule(
                            "G7: BlobMixed refs length overflow",
                        ))?;
                if at + refs_len > body.len() {
                    return Err(ColumnDecodeError::Rule("G7: BlobMixed refs truncated"));
                }
                let blob_refs = at;
                at += refs_len;
                let inline_count = q - blob_count;
                let (inline_offsets, inline_bytes) = if inline_count > 0 {
                    let offsets =
                        ForHdr::parse(body, &mut at, inline_count + 1, "BlobMixed inline offsets")?;
                    let len = plain_ends(body, &offsets, "BlobMixed inline offsets")?;
                    let bytes = at..at + len;
                    at += len;
                    (Some(offsets), bytes)
                } else {
                    (None, at..at)
                };
                Data::BlobMixed {
                    blob_bitmap,
                    blob_rank: blob_rank.into(),
                    blob_count,
                    blob_refs,
                    inline_offsets,
                    inline_bytes,
                    reader: None,
                }
            }
        };
        if at > body.len() {
            return Err(ColumnDecodeError::Rule("G14: data truncated"));
        }
        if at != body.len() {
            return Err(ColumnDecodeError::Rule(
                "G14: trailing bytes in a value chunk",
            ));
        }
        let blocks = puts.div_ceil(RANK_SLOTS);
        let mut rank = Vec::with_capacity(blocks.min(1 << 16));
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
    pub fn full(bytes: Arc<[u8]>, spec: ColumnSpec, puts: u32) -> Result<Self, ColumnDecodeError> {
        let mut c = Self::structural(bytes, spec, puts)?;
        c.check_all(None, false)?;
        c.checked = Checked::Full;
        Ok(c)
    }

    /// [`ValueChunk::full`] with G13 against the directory's `zone`, in one pass without
    /// materializing decoded columns or values (docs/internals/storage-and-wal.md): every encoding is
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
    ) -> Result<Self, ColumnDecodeError> {
        let mut c = Self::structural(bytes, spec, puts)?;
        c.check_all(zone, true)?;
        c.checked = Checked::Full;
        Ok(c)
    }

    /// Checks every value and canonical rule (G7–G12) in place without building a decoded
    /// column, and with `check_zone` also checks G13 against `zone`.
    #[allow(clippy::too_many_lines)]
    fn check_all(&self, zone: Option<&Zone>, check_zone: bool) -> Result<(), ColumnDecodeError> {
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
                        return Err(ForDecodeError::BaseDeltaOverflow("FOR").into());
                    };
                    let min_v = unbias(h.base + min);
                    let max_v = unbias(top);
                    if min_v < lo || max_v > hi {
                        return Err(ColumnDecodeError::ValueOutsideType(t));
                    }
                    fused.fold_raw(min);
                    fused.fold_raw(max);
                }
                fused.finish(self, fold_zone)?;
            }
            Data::Int128(at) => {
                if self.q > 0 {
                    let (t_lo, t_hi) = t
                        .i128_range()
                        .ok_or(ColumnDecodeError::Int128WrongType(t))?;
                    let mut imin = i128::MAX;
                    let mut imax = i128::MIN;
                    for word in b[*at..*at + 16 * self.q].as_chunks::<16>().0 {
                        let x = i128::from_le_bytes(*word);
                        if x < t_lo || x > t_hi {
                            return Err(ColumnDecodeError::Int128OutOfRange {
                                value: x,
                                data_type: t,
                            });
                        }
                        if x < imin {
                            imin = x;
                        }
                        if x > imax {
                            imax = x;
                        }
                    }
                    fused.i128_min = Some(imin);
                    fused.i128_max = Some(imax);
                }
                fused.finish(self, fold_zone)?;
            }
            Data::Interval(at) => {
                if self.q > 0 {
                    let mut imin = i128::MAX;
                    let mut imax = i128::MIN;
                    for word in b[*at..*at + 16 * self.q].as_chunks::<16>().0 {
                        let span = rizzdb_core::Interval::from_le_bytes(*word).span_micros();
                        if span < imin {
                            imin = span;
                        }
                        if span > imax {
                            imax = span;
                        }
                    }
                    fused.i128_min = Some(imin);
                    fused.i128_max = Some(imax);
                }
                fused.finish(self, fold_zone)?;
            }
            Data::Float32(at) => {
                if self.q > 0 {
                    let nan_bits = F32::new(f32::NAN).get().to_bits();
                    let neg_zero_bits = (-0.0f32).to_bits();
                    let mut fmin = f64::INFINITY;
                    let mut fmax = f64::NEG_INFINITY;
                    let mut any_non_nan = false;
                    let mut any_nan = false;
                    for word in b[*at..*at + 4 * self.q].as_chunks::<4>().0 {
                        let bits = u32::from_le_bytes(*word);
                        let v = f32::from_bits(bits);
                        if v.is_nan() {
                            if bits != nan_bits {
                                return Err(ColumnDecodeError::Rule("G12: float32 not canonical"));
                            }
                            any_nan = true;
                        } else {
                            if bits == neg_zero_bits {
                                return Err(ColumnDecodeError::Rule("G12: float32 not canonical"));
                            }
                            any_non_nan = true;
                            let vf = f64::from(v);
                            if vf < fmin {
                                fmin = vf;
                            }
                            if vf > fmax {
                                fmax = vf;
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
                                return Err(ColumnDecodeError::Rule("G12: float not canonical"));
                            }
                            any_nan = true;
                        } else {
                            if bits == neg_zero_bits {
                                return Err(ColumnDecodeError::Rule("G12: float not canonical"));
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
                            return Err(ColumnDecodeError::IntOutOfRange {
                                value: x,
                                data_type: t,
                            });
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
                    return Err(ForDecodeError::WidthNotMinimal {
                        what: "DICT offsets",
                        width: offsets.width,
                    }
                    .into());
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
                    let mut sink =
                        crate::decode_sink::BoundedDecodeSink::new("G9: DICT decompressed bytes");
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "DICT offsets",
                                lo: lo as u64,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let hi = hi_u64 as usize;
                        let cur = sink.decompress_fsst(table, &data_bytes[lo..hi], &mut scratch)?;
                        check_text_bytes(t, cur)?;
                        if have_prev {
                            if !slice_lt(&prev_buf, cur) {
                                return Err(ColumnDecodeError::Rule(
                                    "G8: dictionary entries not strictly ascending",
                                ));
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
                            return Err(ColumnDecodeError::ZoneMismatch {
                                what: "zone mismatch",
                                data_type: t,
                            });
                        }
                    }
                } else {
                    let mut first: Option<&[u8]> = None;
                    let mut prev: Option<&[u8]> = None;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "DICT offsets",
                                lo: lo as u64,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let hi = hi_u64 as usize;
                        if is_text && hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                            return Err(ColumnDecodeError::InvalidUtf8);
                        }
                        let cur = &data_bytes[lo..hi];
                        if is_json {
                            check_text_bytes(t, cur)?;
                        }
                        if let Some(p) = prev {
                            if !slice_lt(p, cur) {
                                return Err(ColumnDecodeError::Rule(
                                    "G8: dictionary entries not strictly ascending",
                                ));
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
                            .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                    }
                    if let Some(z) = fold_zone {
                        let want = Zone::of_text_bytes(first, prev, fused.nulls);
                        if &want != z {
                            return Err(ColumnDecodeError::ZoneMismatch {
                                what: "zone mismatch",
                                data_type: t,
                            });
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
                                return Err(ColumnDecodeError::PlainOffsetRange {
                                    what: "PLAIN offsets",
                                    lo: lo as u64,
                                    hi: hi_u64,
                                    len: data_bytes.len(),
                                });
                            }
                            let hi = hi_u64 as usize;
                            if hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                                return Err(ColumnDecodeError::InvalidUtf8);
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
                            .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                    } else if is_text {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(ColumnDecodeError::PlainOffsetRange {
                                    what: "PLAIN offsets",
                                    lo: lo as u64,
                                    hi: hi_u64,
                                    len: data_bytes.len(),
                                });
                            }
                            let hi = hi_u64 as usize;
                            if hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                                return Err(ColumnDecodeError::InvalidUtf8);
                            }
                            lo = hi;
                            Ok(())
                        })?;
                        std::str::from_utf8(data_bytes)
                            .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                    } else if is_json {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(ColumnDecodeError::PlainOffsetRange {
                                    what: "PLAIN offsets",
                                    lo: lo as u64,
                                    hi: hi_u64,
                                    len: data_bytes.len(),
                                });
                            }
                            let hi = hi_u64 as usize;
                            check_text_bytes(t, &data_bytes[lo..hi])?;
                            lo = hi;
                            Ok(())
                        })?;
                    } else {
                        for_each_offset(b, offsets, |hi_u64| {
                            if hi_u64 < lo as u64 || hi_u64 > total {
                                return Err(ColumnDecodeError::PlainOffsetRange {
                                    what: "PLAIN offsets",
                                    lo: lo as u64,
                                    hi: hi_u64,
                                    len: data_bytes.len(),
                                });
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
                        return Err(ColumnDecodeError::ZoneMismatch {
                            what: "zone mismatch",
                            data_type: t,
                        });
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
                let mut sink =
                    crate::decode_sink::BoundedDecodeSink::new("G9: FSST decompressed bytes");
                if self.q > 0 {
                    let mut lo = 0usize;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "FSST offsets",
                                lo: lo as u64,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let hi = hi_u64 as usize;
                        let cur = sink.decompress_fsst(table, &data_bytes[lo..hi], &mut scratch)?;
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
                        return Err(ColumnDecodeError::ZoneMismatch {
                            what: "zone mismatch",
                            data_type: t,
                        });
                    }
                }
            }
            Data::RleI64 { .. } | Data::RleBool { .. } => {
                fused.finish(self, fold_zone)?;
            }
            Data::JsonShredded { subcols, residual } => {
                for sc in subcols.iter() {
                    sc.chunk.check_all(Some(&sc.zone), true)?;
                    if sc.chunk.spec().data_type == DataType::Float64 {
                        // `sc.chunk.check_all(Some(&sc.zone), true)` verified that `sc.zone` is
                        // exact and `F64` orders `-inf < finite < +inf < NaN`, so all non-NULL
                        // values are finite iff both zone endpoints are finite (O(1)).
                        let min_finite = !matches!(
                            sc.zone.min,
                            Some(crate::colblock::ZoneValue::Float(f)) if !f.get().is_finite()
                        );
                        let max_finite = !matches!(
                            sc.zone.max,
                            Some(crate::colblock::ZoneValue::Float(f)) if !f.get().is_finite()
                        );
                        if !min_finite || !max_finite {
                            return Err(ColumnDecodeError::NonFiniteFloat);
                        }
                    }
                }
                let mut subcol_sink = crate::decode_sink::BoundedDecodeSink::new(
                    "G12: JsonShredded subcolumn decoded bytes",
                );
                let mut lower_all = 0usize;
                for sc in subcols.iter() {
                    let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                    lower_all = lower_all.saturating_add(sc.chunk.q.saturating_mul(key_min));
                }
                subcol_sink.check_lower_bound(lower_all)?;
                const TILE: usize = 1_024;
                if let Some(res) = residual {
                    res.check_all(None, false)?;
                    let mut sink = crate::decode_sink::BoundedDecodeSink::new(
                        "G12: JsonShredded reconstructed bytes",
                    );
                    // O(subcols) pigeonhole lower-bound pre-check before decoding any tiles:
                    // rows where both `res` and a subcolumn are non-null number at least
                    // `(res.q + sc.chunk.q).saturating_sub(self.q)`.
                    let mut lower = res.q.saturating_mul(2);
                    for sc in subcols.iter() {
                        let overlap = res.q.saturating_add(sc.chunk.q).saturating_sub(self.q);
                        let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                        lower = lower.saturating_add(overlap.saturating_mul(key_min));
                    }
                    sink.check_lower_bound(lower)?;
                    // Verify no row has a non-object residual alongside shredded values or
                    // overlapping keys between residual and shredded subcolumns (G12). Decode in
                    // bounded row tiles so peak intermediate subcolumn memory stays O(tile * subs)
                    // rather than O(q * subs), while enforcing `MAX_DECOMPRESSED_BYTES`.
                    let mut sub_vals: Vec<(&str, Value)> = Vec::with_capacity(subcols.len());
                    let mut min_sink = crate::decode_sink::BoundedDecodeSink::new(
                        "G12: JsonShredded reconstructed bytes",
                    );
                    let mut tile_start = 0usize;
                    while tile_start < self.q {
                        let tile_end = (tile_start + TILE).min(self.q);
                        let tile_len = tile_end - tile_start;
                        let mut decoded_res = Column::with_capacity(DataType::Json, tile_len);
                        res.decode_range(tile_start..tile_end, &mut decoded_res, None)
                            .map_err(map_subcol_decode_error)?;
                        let mut decoded_subs: Vec<Column> = Vec::with_capacity(subcols.len());
                        for sc in subcols.iter() {
                            let mut c = Column::with_capacity(sc.data_type, tile_len);
                            sc.chunk
                                .decode_range(tile_start..tile_end, &mut c, None)
                                .map_err(map_subcol_decode_error)?;
                            let col_bytes: usize = match c.data() {
                                ColumnVec::Text(v) => v
                                    .iter()
                                    .zip(c.validity().iter())
                                    .filter(|&(_, valid)| *valid)
                                    .map(|(s, _)| s.len())
                                    .sum(),
                                ColumnVec::Json(v) => v
                                    .iter()
                                    .zip(c.validity().iter())
                                    .filter(|&(_, valid)| *valid)
                                    .map(|(j, _)| j.as_str().len())
                                    .sum(),
                                ColumnVec::Bytes(v) => v
                                    .iter()
                                    .zip(c.validity().iter())
                                    .filter(|&(_, valid)| *valid)
                                    .map(|(b, _)| b.len())
                                    .sum(),
                                ColumnVec::Array(v) => v
                                    .iter()
                                    .zip(c.validity().iter())
                                    .filter(|&(_, valid)| *valid)
                                    .map(|(a, _)| a.byte_len())
                                    .sum(),
                                _ => c
                                    .validity()
                                    .iter()
                                    .filter(|&&valid| valid)
                                    .count()
                                    .saturating_mul(8),
                            };
                            subcol_sink.charge(col_bytes)?;
                            decoded_subs.push(c);
                        }
                        for j in 0..tile_len {
                            if !decoded_res.validity()[j] {
                                continue;
                            }
                            let mut row_min = 0usize;
                            if let Value::Json(rj) = decoded_res.get(j) {
                                row_min = row_min.saturating_add(rj.as_str().len().max(2));
                            }
                            for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                                if col.validity()[j] {
                                    let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                                    let extra = match col.data() {
                                        ColumnVec::Text(v) => v[j].len(),
                                        _ => 0,
                                    };
                                    row_min = row_min.saturating_add(key_min + extra);
                                }
                            }
                            min_sink.charge(row_min)?;
                        }
                        for j in 0..tile_len {
                            if !decoded_res.validity()[j] {
                                continue;
                            }
                            if let Value::Json(rj) = decoded_res.get(j) {
                                sub_vals.clear();
                                for (sc, col) in subcols.iter().zip(decoded_subs.iter()) {
                                    if col.validity()[j] {
                                        sub_vals.push((sc.path.as_ref(), col.get(j)));
                                    }
                                }
                                let json =
                                    reconstruct_json_row(&sub_vals, Some(&rj)).map_err(|_| {
                                        ColumnDecodeError::JsonShreddedRow(tile_start + j)
                                    })?;
                                sink.charge_at_least_one(json.as_str().len())?;
                            }
                        }
                        tile_start = tile_end;
                    }
                } else if !subcols.is_empty() {
                    // Even with no residual, verify total reconstructed payload across all
                    // shredded subcolumns stays within `MAX_DECOMPRESSED_BYTES` (G12).
                    let mut tile_start = 0usize;
                    while tile_start < self.q {
                        let tile_end = (tile_start + TILE).min(self.q);
                        let tile_len = tile_end - tile_start;
                        for sc in subcols.iter() {
                            let mut c = Column::with_capacity(sc.data_type, tile_len);
                            sc.chunk
                                .decode_range(tile_start..tile_end, &mut c, None)
                                .map_err(map_subcol_decode_error)?;
                            let key_min = shredded_leaf_key_min_bytes(sc.path.as_ref());
                            let col_bytes: usize = match c.data() {
                                ColumnVec::Text(v) => v
                                    .iter()
                                    .zip(c.validity())
                                    .filter(|&(_, valid)| *valid)
                                    .map(|(s, _)| key_min.saturating_add(s.len()))
                                    .sum(),
                                ColumnVec::Json(v) => v
                                    .iter()
                                    .zip(c.validity())
                                    .filter(|&(_, valid)| *valid)
                                    .map(|(j, _)| key_min.saturating_add(j.as_str().len()))
                                    .sum(),
                                _ => c
                                    .validity()
                                    .iter()
                                    .filter(|&&valid| valid)
                                    .count()
                                    .saturating_mul(key_min.saturating_add(8)),
                            };
                            subcol_sink.charge(col_bytes)?;
                        }
                        tile_start = tile_end;
                    }
                }
            }
            Data::Delta2 { offsets, bytes } => {
                self.check_plain_offsets_canonical(offsets, bytes)?;
                let (t_lo, t_hi) = t.i64_range().expect("Delta2 slot is I64");
                let n_blocks = self.q.div_ceil(DELTA2_BLOCK);
                let mut blk_buf = [0i64; DELTA2_BLOCK];
                let (mut bmin, mut bmax) = (u64::MAX, 0u64);
                for blk in 0..n_blocks {
                    let blk_start = blk * DELTA2_BLOCK;
                    let blk_len = DELTA2_BLOCK.min(self.q - blk_start);
                    let slice = block_slice(b, offsets, bytes, blk, "Delta2")?;
                    decode_delta2_block(slice, blk_len, &mut blk_buf)?;
                    for &x in &blk_buf[..blk_len] {
                        if x < t_lo || x > t_hi {
                            return Err(ColumnDecodeError::IntOutOfRange {
                                value: x,
                                data_type: t,
                            });
                        }
                        let bx = bias(x);
                        bmin = bmin.min(bx);
                        bmax = bmax.max(bx);
                    }
                }
                fused.fold_raw(bmin);
                fused.fold_raw(bmax);
                fused.finish(self, fold_zone)?;
            }
            Data::FloatXor { offsets, bytes } => {
                self.check_plain_offsets_canonical(offsets, bytes)?;
                let n_blocks = self.q.div_ceil(FLOAT_XOR_BLOCK);
                let mut blk_buf = [F64::new(0.0); FLOAT_XOR_BLOCK];
                let mut extremes: Option<(F64, F64)> = None;
                for blk in 0..n_blocks {
                    let blk_start = blk * FLOAT_XOR_BLOCK;
                    let blk_len = FLOAT_XOR_BLOCK.min(self.q - blk_start);
                    let slice = block_slice(b, offsets, bytes, blk, "FloatXor")?;
                    decode_float_xor_block(slice, blk_len, &mut blk_buf)?;
                    for &x in &blk_buf[..blk_len] {
                        extremes = Some(extremes.map_or((x, x), |(lo, hi)| (lo.min(x), hi.max(x))));
                    }
                }
                if let Some((lo, hi)) = extremes {
                    fused.fmin = Some(lo);
                    fused.fmax = Some(hi);
                }
                fused.finish(self, fold_zone)?;
            }
            Data::BlobMixed {
                blob_count,
                blob_refs,
                inline_offsets,
                inline_bytes,
                ..
            } => {
                for bi in 0..*blob_count {
                    let off = *blob_refs + bi * BLOB_REF_LEN;
                    let bref = BlobRef::decode(&b[off..off + BLOB_REF_LEN])
                        .ok_or(ColumnDecodeError::Rule("G12: invalid BlobRef"))?;
                    if bref.file_id == 0 || bref.len == 0 || (bref.len as usize) > MAX_VALUE_BYTES {
                        return Err(ColumnDecodeError::BlobRefOutOfBounds {
                            file_id: bref.file_id,
                            len: bref.len,
                        });
                    }
                }
                if let Some(offsets) = inline_offsets {
                    let data_bytes = &b[inline_bytes.clone()];
                    let total = data_bytes.len() as u64;
                    let is_text = t.physical() == PhysicalType::Text;
                    let is_json = t.physical() == PhysicalType::Json;
                    let mut lo = 0usize;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "BlobMixed inline offsets",
                                lo: lo as u64,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let hi = hi_u64 as usize;
                        if is_text && hi < data_bytes.len() && (data_bytes[hi] & 0xC0) == 0x80 {
                            return Err(ColumnDecodeError::InvalidUtf8);
                        }
                        if is_json {
                            check_text_bytes(t, &data_bytes[lo..hi])?;
                        }
                        lo = hi;
                        Ok(())
                    })?;
                    if is_text {
                        std::str::from_utf8(data_bytes)
                            .map_err(|_| ColumnDecodeError::InvalidUtf8)?;
                    }
                }
                fused.finish(self, fold_zone)?;
            }
        }
        // The zone's presence, after the chunk's own rules (as `check_zone` after `full`).
        if check_zone && zoned != zone.is_some() {
            return Err(ColumnDecodeError::ZoneMismatch {
                what: "zone type mismatch",
                data_type: t,
            });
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
    ) -> Result<(), ColumnDecodeError> {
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
                    return Err(ColumnDecodeError::DictCodeOutOfRange {
                        code: max as usize,
                        k,
                    });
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
    fn check_zone_of(&self, col: &Column, zone: Option<&Zone>) -> Result<(), ColumnDecodeError> {
        let values: Vec<Value> = (0..col.len())
            .map(|i| col.get(i))
            .filter(|v| *v != Value::Null)
            .collect();
        let refs: Vec<&Value> = values.iter().collect();
        let nulls = u32::try_from(self.puts - values.len()).expect("fits");
        let want = crate::colblock::zoned(self.spec.data_type)
            .then(|| Zone::of_typed(self.spec.data_type, &refs, nulls));
        if want.as_ref() != zone {
            return Err(ColumnDecodeError::ZoneMismatch {
                what: "zone mismatch",
                data_type: self.spec.data_type,
            });
        }
        Ok(())
    }

    /// G13: `zone` equals the zone of the slot's put values (tight bounds, NULL count, Text
    /// rounded up as C11). Decodes the chunk.
    ///
    /// # Errors
    ///
    /// G13, or a value rule of the decode.
    pub fn check_zone(&self, zone: Option<&Zone>) -> Result<(), rizzdb_core::DecodeError> {
        let mut col = Column::with_capacity(self.spec.data_type, self.puts);
        self.decode_range(0..self.puts, &mut col, None)?;
        self.check_zone_of(&col, zone)?;
        Ok(())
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
    /// without reconstructing JSON strings (`docs/internals/indexes-and-segments.md`).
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
    pub fn decode_all_column(&self) -> Result<Column, rizzdb_core::DecodeError> {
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
            Data::BlobMixed { blob_rank, .. } => blob_rank.len() * 4,
            Data::For(_)
            | Data::Int128(_)
            | Data::Interval(_)
            | Data::Float32(_)
            | Data::Float(_)
            | Data::Bool(_)
            | Data::DictI64 { .. }
            | Data::DictText { fsst: None, .. }
            | Data::Plain { .. }
            | Data::RleI64 { .. }
            | Data::RleBool { .. }
            | Data::Delta2 { .. }
            | Data::FloatXor { .. } => 0,
        }
    }

    /// Attaches a [`BlobReader`] to an [`Encoding::BlobMixed`] chunk so reads resolve out-of-row
    /// values on demand (`ADR-0089`). No-op for all other encodings.
    pub fn attach_blob_reader(&mut self, reader: Arc<dyn BlobReader>) {
        if let Data::BlobMixed { reader: slot, .. } = &mut self.data {
            *slot = Some(SharedBlobReader(reader));
        }
    }

    /// Returns the out-of-row `(BlobKind, BlobRef)` stored at put slot `i`, if this chunk is
    /// [`Encoding::BlobMixed`] and slot `i` is a blob ref (no disk I/O).
    #[must_use]
    pub fn blob_ref_at(&self, i: usize) -> Option<(BlobKind, BlobRef)> {
        let Data::BlobMixed {
            blob_bitmap,
            blob_rank,
            blob_refs,
            ..
        } = &self.data
        else {
            return None;
        };
        if !self.is_valid(i) {
            return None;
        }
        let j = self.data_index(i);
        let b = self.body();
        if !bit(b, *blob_bitmap * 8 + j) {
            return None;
        }
        let bi = Self::blob_rank_before(b, *blob_bitmap, blob_rank, j);
        let off = *blob_refs + bi * BLOB_REF_LEN;
        let bref = BlobRef::decode(&b[off..off + BLOB_REF_LEN])?;
        let kind = BlobKind::for_data_type(self.spec.data_type)?;
        Some((kind, bref))
    }

    /// Returns the logical byte length of the out-of-row blob at put slot `i`, or `0` if inline,
    /// NULL, or not [`Encoding::BlobMixed`] (O(1), no disk I/O; used for scan batch budgeting).
    #[must_use]
    pub fn blob_bytes_at(&self, i: usize) -> usize {
        self.blob_ref_at(i).map_or(0, |(_, bref)| bref.len as usize)
    }

    /// Decodes all slots of this chunk WITHOUT reading `.blb` files (`ADR-0089`): inline values
    /// are placed in the returned [`Column`], blob slots get an empty non-NULL placeholder in the
    /// Extracts inline values and out-of-row `(put_index, BlobKind, BlobRef)` positions without
    /// reading `.blb` files (`ADR-0089`). Used by [`crate::group::CheckedGroup`] and compaction.
    pub fn extract_inline_and_blobs(
        &self,
    ) -> Result<(Column, crate::encoding::ColumnBlobs), rizzdb_core::DecodeError> {
        let Data::BlobMixed {
            blob_bitmap,
            blob_refs,
            inline_offsets,
            inline_bytes,
            ..
        } = &self.data
        else {
            return Ok((self.decode_all_column()?, Vec::new()));
        };
        let b = self.body();
        let t = self.spec.data_type;
        let kind = BlobKind::for_data_type(t).ok_or(ColumnDecodeError::BlobMixedInvalidType(t))?;
        let mut col = Column::with_capacity(t, self.puts);
        let mut blobs = Vec::new();
        let placeholder = match t {
            DataType::Array(elem) => Value::Array(rizzdb_core::ArrayVal::empty(elem)),
            other => match other.physical() {
                PhysicalType::Text => Value::text(""),
                PhysicalType::Json => Value::Json(Json::parse("null").expect("valid json")),
                PhysicalType::Bytes => Value::bytes(Vec::new()),
                _ => unreachable!("BlobMixed is Text/Json/Bytes/Array"),
            },
        };
        let mut j = 0usize;
        let mut bi = 0usize;
        let mut ii = 0usize;
        for put_idx in 0..self.puts {
            if !self.is_valid(put_idx) {
                col.push(&Value::Null);
                continue;
            }
            if bit(b, *blob_bitmap * 8 + j) {
                let off = *blob_refs + bi * BLOB_REF_LEN;
                let bref = BlobRef::decode(&b[off..off + BLOB_REF_LEN])
                    .ok_or(ColumnDecodeError::Rule("G12: invalid BlobRef"))?;
                if bref.file_id == 0 || bref.len == 0 || (bref.len as usize) > MAX_VALUE_BYTES {
                    return Err(ColumnDecodeError::BlobRefOutOfBounds {
                        file_id: bref.file_id,
                        len: bref.len,
                    }
                    .into());
                }
                col.push(&placeholder);
                blobs.push((u32::try_from(put_idx).expect("put fits u32"), kind, bref));
                bi += 1;
            } else {
                let offsets = inline_offsets.as_ref().ok_or(ColumnDecodeError::Rule(
                    "G9: BlobMixed missing inline offsets",
                ))?;
                let raw = slice_at(b, offsets, inline_bytes, ii, "BlobMixed inline offsets")?;
                let v = text_value(t, raw)?;
                col.push(&v);
                ii += 1;
            }
            j += 1;
        }
        Ok((col, blobs))
    }

    /// Number of set bits before `j` in the `blob_bitmap` at byte offset `blob_bitmap`.
    fn blob_rank_before(b: &[u8], blob_bitmap: usize, blob_rank: &[u32], j: usize) -> usize {
        let blk = j / RANK_SLOTS;
        let mut count = blob_rank[blk] as usize;
        let start = blk * RANK_SLOTS;
        let full_bytes = (j - start) / 8;
        let byte_base = blob_bitmap + start / 8;
        for byte in &b[byte_base..byte_base + full_bytes] {
            count += byte.count_ones() as usize;
        }
        let rem = (j - start) % 8;
        if rem != 0 {
            let tail = b[byte_base + full_bytes] & ((1u8 << rem) - 1);
            count += tail.count_ones() as usize;
        }
        count
    }

    /// Resolves non-NULL put `j` of a `Data::BlobMixed` chunk (either inline slice or `.blb` read).
    #[allow(clippy::too_many_arguments)]
    fn resolve_blob_mixed_at(
        &self,
        b: &[u8],
        j: usize,
        blob_bitmap: usize,
        blob_rank: &[u32],
        blob_refs: usize,
        inline_offsets: Option<&ForHdr>,
        inline_bytes: &Range<usize>,
        reader: Option<&SharedBlobReader>,
        blobs_override: Option<&dyn BlobReader>,
    ) -> Result<Value, rizzdb_core::DecodeError> {
        let t = self.spec.data_type;
        let bi = Self::blob_rank_before(b, blob_bitmap, blob_rank, j);
        if bit(b, blob_bitmap * 8 + j) {
            let off = blob_refs + bi * BLOB_REF_LEN;
            let bref = BlobRef::decode(&b[off..off + BLOB_REF_LEN]).ok_or_else(|| {
                rizzdb_core::DecodeError::Corrupt("G12: invalid BlobRef".to_owned())
            })?;
            if bref.file_id == 0 || bref.len == 0 || (bref.len as usize) > MAX_VALUE_BYTES {
                return Err(rizzdb_core::DecodeError::Corrupt(format!(
                    "G12: BlobRef out of bounds (file {}, len {})",
                    bref.file_id, bref.len
                )));
            }
            let kind = BlobKind::for_data_type(t).ok_or_else(|| {
                rizzdb_core::DecodeError::Corrupt(format!("G6: BlobMixed invalid for {t:?}"))
            })?;
            let r: &dyn BlobReader = blobs_override
                .or_else(|| reader.map(|s| s.0.as_ref()))
                .ok_or_else(|| {
                    rizzdb_core::DecodeError::Corrupt(format!(
                        "G12: out-of-row BlobMixed value (file {}, offset {}) read without BlobReader",
                        bref.file_id, bref.offset
                    ))
                })?;
            // blob-budget: storage leaf delegates to caller-supplied BudgetedBlobReader
            r.read_blob(kind, bref)
                .map_err(rizzdb_core::DecodeError::from)
        } else {
            let ii = j - bi;
            let offsets = inline_offsets.ok_or_else(|| {
                rizzdb_core::DecodeError::Corrupt("G9: BlobMixed missing inline offsets".to_owned())
            })?;
            let raw = slice_at(b, offsets, inline_bytes, ii, "BlobMixed inline offsets")?;
            text_value(t, raw).map_err(rizzdb_core::DecodeError::from)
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

    /// The data index of slot `i` (non-NULL slots before it). Valid for `i <= self.puts`;
    /// `data_index(self.puts)` returns `self.q`.
    fn data_index(&self, i: usize) -> usize {
        debug_assert!(i <= self.puts, "slot {i} of {}", self.puts);
        if i == self.puts {
            return self.q;
        }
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
    pub fn get(&self, i: usize) -> Result<Value, rizzdb_core::DecodeError> {
        self.get_with_blobs(i, None)
    }

    /// Like [`Self::get`], resolving out-of-row [`Encoding::BlobMixed`] values through `blobs`
    /// when provided (`ADR-0089`).
    pub fn get_with_blobs(
        &self,
        i: usize,
        blobs: Option<&dyn BlobReader>,
    ) -> Result<Value, rizzdb_core::DecodeError> {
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
                Ok(i64_value(t, x)?)
            }
            Data::Int128(at) => {
                let x =
                    i128::from_le_bytes(b[at + 16 * j..at + 16 * j + 16].try_into().expect("16"));
                Value::try_from_physical(t, Physical::I128(x))
                    .ok_or_else(|| format!("G12: {x} is not a value of {t:?}").into())
            }
            Data::Interval(at) => {
                let iv = rizzdb_core::Interval::from_le_bytes(
                    b[at + 16 * j..at + 16 * j + 16].try_into().expect("16"),
                );
                Ok(Value::Interval(iv))
            }
            Data::Float32(at) => {
                let bits = u32::from_le_bytes(b[at + 4 * j..at + 4 * j + 4].try_into().expect("4"));
                let x = F32::new(f32::from_bits(bits));
                if x.get().to_bits() != bits {
                    return Err("G12: float32 not canonical".to_owned().into());
                }
                Ok(Value::Float32(x))
            }
            Data::Float(at) => {
                let bits = u64::from_le_bytes(b[at + 8 * j..at + 8 * j + 8].try_into().expect("8"));
                let x = F64::new(f64::from_bits(bits));
                if x.get().to_bits() != bits {
                    return Err("G12: float not canonical".to_owned().into());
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
                Ok(i64_value(t, x)?)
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
                    Ok(text_value(t, &buf)?)
                } else {
                    Ok(text_value(t, raw)?)
                }
            }
            Data::Plain { offsets, bytes } => Ok(text_value(
                t,
                slice_at(b, offsets, bytes, j, "PLAIN offsets")?,
            )?),
            Data::RleI64 { runs, ends, values } => {
                let run = rle_run_of(b, ends, *runs, j)?;
                let x = unbias(values.get(b, run, "RLE values")?);
                Ok(i64_value(t, x)?)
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
                Ok(text_value(t, &buf)?)
            }
            Data::JsonShredded { subcols, residual } => {
                Self::reconstruct_shredded_at(subcols, residual.as_deref(), j).map(Value::Json)
            }
            Data::Delta2 { offsets, bytes } => {
                let blk = j / DELTA2_BLOCK;
                let blk_start = blk * DELTA2_BLOCK;
                let blk_len = DELTA2_BLOCK.min(self.q - blk_start);
                let slice = block_slice(b, offsets, bytes, blk, "Delta2")?;
                let mut blk_buf = [0i64; DELTA2_BLOCK];
                decode_delta2_block(slice, blk_len, &mut blk_buf)?;
                let x = blk_buf[j - blk_start];
                Ok(i64_value(t, x)?)
            }
            Data::FloatXor { offsets, bytes } => {
                let blk = j / FLOAT_XOR_BLOCK;
                let blk_start = blk * FLOAT_XOR_BLOCK;
                let blk_len = FLOAT_XOR_BLOCK.min(self.q - blk_start);
                let slice = block_slice(b, offsets, bytes, blk, "FloatXor")?;
                let mut blk_buf = [F64::new(0.0); FLOAT_XOR_BLOCK];
                decode_float_xor_block(slice, blk_len, &mut blk_buf)?;
                Ok(Value::Float64(blk_buf[j - blk_start]))
            }
            Data::BlobMixed {
                blob_bitmap,
                blob_rank,
                blob_refs,
                inline_offsets,
                inline_bytes,
                reader,
                ..
            } => self.resolve_blob_mixed_at(
                b,
                j,
                *blob_bitmap,
                blob_rank,
                *blob_refs,
                inline_offsets.as_ref(),
                inline_bytes,
                reader.as_ref(),
                blobs,
            ),
        }
    }

    fn reconstruct_shredded_at(
        subcols: &[ShreddedSubcol],
        residual: Option<&ValueChunk>,
        j: usize,
    ) -> Result<Json, rizzdb_core::DecodeError> {
        let mut sink = crate::decode_sink::BoundedDecodeSink::new("G12: JsonShredded row bytes");
        let mut sub_vals = Vec::with_capacity(subcols.len().min(16));
        for sc in subcols {
            if sc.chunk.is_valid(j) {
                let val = sc.chunk.get(j)?;
                let val_bytes = match &val {
                    Value::Text(s) => s.len(),
                    Value::Json(rj) => rj.as_str().len(),
                    Value::Bytes(b) => b.len(),
                    Value::Array(a) => a.byte_len(),
                    _ => 8,
                };
                sink.charge(
                    shredded_leaf_key_min_bytes(sc.path.as_ref()).saturating_add(val_bytes),
                )?;
                sub_vals.push((sc.path.as_ref(), val));
            }
        }
        let res_val = match residual {
            Some(r) if r.is_valid(j) => {
                let v = r.get(j)?;
                if let Value::Json(rj) = &v {
                    sink.charge(rj.as_str().len())?;
                }
                Some(v)
            }
            _ => None,
        };
        let res_ref = match &res_val {
            Some(Value::Json(rj)) => Some(rj),
            _ => None,
        };
        let json = reconstruct_json_row(&sub_vals, res_ref)
            .map_err(|e| format!("G12: JsonShredded: {e}"))?;
        sink.charge(json.as_str().len().saturating_sub(sink.used()))?;
        Ok(json)
    }

    /// Appends data value `j` (a non-NULL slot) to a column's parts (`Column::raw_parts_mut`;
    /// the caller checks the column), checked, folding it into `fused`. On an error nothing is
    /// appended.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn push_value(
        &self,
        j: usize,
        data: &mut ColumnVec,
        validity: &mut Vec<bool>,
        fused: Option<&mut FusedCheck>,
        sink: &mut crate::decode_sink::BoundedDecodeSink,
        blobs: Option<&dyn BlobReader>,
    ) -> Result<(), rizzdb_core::DecodeError> {
        let b = self.body();
        let t = self.spec.data_type;
        match (&self.data, &mut *data) {
            (Data::For(h), ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_)) => {
                let d = h.delta(b, j);
                let raw = h
                    .base
                    .checked_add(d)
                    .ok_or_else(|| "G7: FOR: base + delta overflows".to_owned())?;
                let x = unbias(raw);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}").into());
                }
                if let Some(f) = fused {
                    f.fold_raw(d);
                }
                push_checked_int(data, x);
            }
            (Data::Int128(at), ColumnVec::Int128(v)) => {
                let x =
                    i128::from_le_bytes(b[at + 16 * j..at + 16 * j + 16].try_into().expect("16"));
                let (t_lo, t_hi) = t
                    .i128_range()
                    .ok_or_else(|| format!("G12: INT128 slot has non-I128 type {t:?}"))?;
                if x < t_lo || x > t_hi {
                    return Err(format!("G12: {x} is not a value of {t:?}").into());
                }
                if let Some(f) = fused {
                    f.i128_min = Some(f.i128_min.map_or(x, |m| m.min(x)));
                    f.i128_max = Some(f.i128_max.map_or(x, |m| m.max(x)));
                }
                v.push(x);
            }
            (Data::Interval(at), ColumnVec::Interval(v)) => {
                let iv = rizzdb_core::Interval::from_le_bytes(
                    b[at + 16 * j..at + 16 * j + 16].try_into().expect("16"),
                );
                if let Some(f) = fused {
                    let span = iv.span_micros();
                    f.i128_min = Some(f.i128_min.map_or(span, |m| m.min(span)));
                    f.i128_max = Some(f.i128_max.map_or(span, |m| m.max(span)));
                }
                v.push(iv);
            }
            (Data::Float32(at), ColumnVec::Float32(v)) => {
                let bits = u32::from_le_bytes(b[at + 4 * j..at + 4 * j + 4].try_into().expect("4"));
                let x = F32::new(f32::from_bits(bits));
                if x.get().to_bits() != bits {
                    return Err("G12: float32 not canonical".to_owned().into());
                }
                if let Some(f) = fused {
                    let xf = F64::new(f64::from(x.get()));
                    f.fmin = Some(f.fmin.map_or(xf, |m| m.min(xf)));
                    f.fmax = Some(f.fmax.map_or(xf, |m| m.max(xf)));
                }
                v.push(x);
            }
            (Data::Float(at), ColumnVec::Float64(v)) => {
                let bits = u64::from_le_bytes(b[at + 8 * j..at + 8 * j + 8].try_into().expect("8"));
                let x = F64::new(f64::from_bits(bits));
                if x.get().to_bits() != bits {
                    return Err("G12: float not canonical".to_owned().into());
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
                ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
            ) => {
                let code = self.code(b, *codes, *width, j, *k)?;
                let x = unbias(entries.get(b, code, "DICT entries")?);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}").into());
                }
                if let Some(f) = fused {
                    f.fold_code(code);
                }
                push_checked_int(data, x);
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
                    let dec = sink.decompress_fsst(table, raw, &mut buf)?;
                    text_value(t, dec)?
                } else {
                    sink.charge_at_least_one(raw.len())?;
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
                sink.charge_at_least_one(raw.len())?;
                let value = text_value(t, raw)?;
                validity.push(data.push_value(&value));
                return Ok(());
            }
            (
                Data::RleI64 { runs, ends, values },
                ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
            ) => {
                let run = rle_run_of(b, ends, *runs, j)?;
                let x = unbias(values.get(b, run, "RLE values")?);
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}").into());
                }
                push_checked_int(data, x);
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
                let dec = sink.decompress_fsst(table, raw, &mut buf)?;
                let value = text_value(t, dec)?;
                validity.push(data.push_value(&value));
                return Ok(());
            }
            (Data::JsonShredded { subcols, residual }, _) => {
                let json = Self::reconstruct_shredded_at(subcols, residual.as_deref(), j)?;
                sink.charge_at_least_one(json.as_str().len())?;
                validity.push(data.push_value(&Value::Json(json)));
                return Ok(());
            }
            (
                Data::Delta2 { offsets, bytes },
                ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
            ) => {
                let blk = j / DELTA2_BLOCK;
                let blk_start = blk * DELTA2_BLOCK;
                let blk_len = DELTA2_BLOCK.min(self.q - blk_start);
                let slice = block_slice(b, offsets, bytes, blk, "Delta2")?;
                let mut blk_buf = [0i64; DELTA2_BLOCK];
                decode_delta2_block(slice, blk_len, &mut blk_buf)?;
                let x = blk_buf[j - blk_start];
                if !i64_ok(t, x) {
                    return Err(format!("G12: {x} is not a value of {t:?}").into());
                }
                if let Some(f) = fused {
                    f.fold_raw(bias(x));
                }
                push_checked_int(data, x);
            }
            (Data::FloatXor { offsets, bytes }, ColumnVec::Float64(v)) => {
                let blk = j / FLOAT_XOR_BLOCK;
                let blk_start = blk * FLOAT_XOR_BLOCK;
                let blk_len = FLOAT_XOR_BLOCK.min(self.q - blk_start);
                let slice = block_slice(b, offsets, bytes, blk, "FloatXor")?;
                let mut blk_buf = [F64::new(0.0); FLOAT_XOR_BLOCK];
                decode_float_xor_block(slice, blk_len, &mut blk_buf)?;
                let x = blk_buf[j - blk_start];
                if let Some(f) = fused {
                    f.fmin = Some(f.fmin.map_or(x, |m| m.min(x)));
                    f.fmax = Some(f.fmax.map_or(x, |m| m.max(x)));
                }
                v.push(x);
            }
            (
                Data::BlobMixed {
                    blob_bitmap,
                    blob_rank,
                    blob_refs,
                    inline_offsets,
                    inline_bytes,
                    reader,
                    ..
                },
                _,
            ) => {
                let value = self.resolve_blob_mixed_at(
                    b,
                    j,
                    *blob_bitmap,
                    blob_rank,
                    *blob_refs,
                    inline_offsets.as_ref(),
                    inline_bytes,
                    reader.as_ref(),
                    blobs,
                )?;
                if bit(b, *blob_bitmap * 8 + j) {
                    sink.charge_at_least_one(BLOB_REF_LEN)?;
                } else {
                    let sz = match &value {
                        Value::Text(s) => s.len(),
                        Value::Json(jv) => jv.as_str().len(),
                        Value::Bytes(bs) => bs.len(),
                        Value::Array(a) => a.byte_len(),
                        _ => 0,
                    };
                    sink.charge_at_least_one(sz)?;
                }
                validity.push(data.push_value(&value));
                return Ok(());
            }
            (d, c) => unreachable!("chunk data {d:?} into column {c:?}"),
        }
        validity.push(true);
        Ok(())
    }
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_checked_int(data: &mut ColumnVec, x: i64) {
    match data {
        ColumnVec::Int16(v) => v.push(x as i16),
        ColumnVec::Int32(v) => v.push(x as i32),
        ColumnVec::Int64(v) => v.push(x),
        _ => unreachable!("checked integer column"),
    }
}

fn map_subcol_decode_error(e: rizzdb_core::DecodeError) -> ColumnDecodeError {
    if let rizzdb_core::DecodeError::Corrupt(msg) = &e
        && msg.contains("MAX_DECOMPRESSED_BYTES")
    {
        return ColumnDecodeError::Budget(
            crate::decode_sink::DecodeBudgetError::DecompressedLimitExceeded {
                context: "G12: JsonShredded subcolumn decoded bytes",
                projected: crate::lz4::MAX_DECOMPRESSED_BYTES.saturating_add(1),
                limit: crate::lz4::MAX_DECOMPRESSED_BYTES,
            },
        );
    }
    ColumnDecodeError::Rule("G12: JsonShredded subcolumn decode failed")
}

impl ValueChunk {
    fn code(
        &self,
        b: &[u8],
        codes: usize,
        width: u8,
        j: usize,
        k: usize,
    ) -> Result<usize, ColumnDecodeError> {
        let code = unpack_one(&b[codes..codes + packed_len(self.q, width)], width, j) as usize;
        if code >= k {
            return Err(ColumnDecodeError::DictCodeOutOfRange { code, k });
        }
        Ok(code)
    }

    /// Dictionary entry `code` as a value (`code < k`).
    fn dict_entry(&self, b: &[u8], code: usize) -> Result<Value, ColumnDecodeError> {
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
    fn check_rle_ends_full(
        &self,
        b: &[u8],
        runs: usize,
        ends: &ForHdr,
    ) -> Result<(), ColumnDecodeError> {
        ends.check_full(b, "RLE ends")?;
        let mut prev = 0u64;
        for r in 0..runs {
            let e = ends.get(b, r, "RLE ends")?;
            if e <= prev || e > self.q as u64 {
                return Err(ColumnDecodeError::RleEndsNotAscending(r));
            }
            prev = e;
        }
        if prev != self.q as u64 {
            return Err(ColumnDecodeError::RleLastEnd {
                last_end: prev,
                q: self.q,
            });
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
    ) -> Result<(Value, Value), ColumnDecodeError> {
        self.check_rle_ends_full(b, runs, ends)?;
        values.check_full(b, "RLE values")?;
        let t = self.spec.data_type;
        let mut prev_raw: Option<u64> = None;
        let mut max_raw = 0u64;
        for r in 0..runs {
            let raw = values.get(b, r, "RLE values")?;
            if prev_raw == Some(raw) {
                return Err(ColumnDecodeError::Rule(
                    "G7: RLE adjacent runs have equal values",
                ));
            }
            let x = unbias(raw);
            if !i64_ok(t, x) {
                return Err(ColumnDecodeError::IntOutOfRange {
                    value: x,
                    data_type: t,
                });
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
    ) -> Result<(), ColumnDecodeError> {
        if width != width_of((k - 1) as u64) {
            return Err(ColumnDecodeError::DictCodeWidth { width, k: Some(k) });
        }
        let packed = &b[codes..codes + packed_len(self.q, width)];
        let rem = (self.q * usize::from(width)) % 8;
        if rem != 0 && packed.last().is_some_and(|x| x >> rem != 0) {
            return Err(ForDecodeError::PaddingBits("DICT codes").into());
        }
        let full = k / 64;
        let rem_bits = k % 64;
        let all_used = used[..full].iter().all(|&w| w == u64::MAX)
            && (rem_bits == 0 || {
                let mask = (1u64 << rem_bits) - 1;
                (used[full] & mask) == mask
            });
        if !all_used {
            return Err(ColumnDecodeError::Rule("G8: a dictionary entry is unused"));
        }
        Ok(())
    }

    /// G8's full part: every entry used (`used`, or a scan of the codes), entries strictly
    /// ascending, the code width `width_of(k − 1)`, the entries' FOR canonical (G7), and for
    /// Text and Json the offsets non-decreasing (G9).
    fn check_dict_full(&self, b: &[u8], used: Option<&[u64]>) -> Result<(), ColumnDecodeError> {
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
            // alloc-bounded: resident dictionary entry bitset (k / 64 words)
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
                        return Err(ColumnDecodeError::Rule(
                            "G8: dictionary entries not strictly ascending",
                        ));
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
                    return Err(ForDecodeError::WidthNotMinimal {
                        what: "DICT offsets",
                        width: offsets.width,
                    }
                    .into());
                }
                let data_bytes = &b[bytes.clone()];
                let total = data_bytes.len() as u64;
                let mut lo = 0usize;
                if let Some(table) = fsst {
                    let mut prev_buf = Vec::new();
                    let mut cur_buf = Vec::new();
                    let mut have_prev = false;
                    let mut sink =
                        crate::decode_sink::BoundedDecodeSink::new("G9: DICT decompressed bytes");
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "DICT offsets",
                                lo: lo as u64,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let hi = hi_u64 as usize;
                        let cur = sink.decompress_fsst(table, &data_bytes[lo..hi], &mut cur_buf)?;
                        if have_prev && !slice_lt(&prev_buf, cur) {
                            return Err(ColumnDecodeError::Rule(
                                "G8: dictionary entries not strictly ascending",
                            ));
                        }
                        have_prev = true;
                        prev_buf.clear();
                        prev_buf.extend_from_slice(cur);
                        lo = hi;
                        Ok(())
                    })?;
                } else {
                    let mut prev: Option<&[u8]> = None;
                    for_each_offset(b, offsets, |hi_u64| {
                        if hi_u64 < lo as u64 || hi_u64 > total {
                            return Err(ColumnDecodeError::PlainOffsetRange {
                                what: "DICT offsets",
                                lo: lo as u64,
                                hi: hi_u64,
                                len: data_bytes.len(),
                            });
                        }
                        let hi = hi_u64 as usize;
                        let cur = &data_bytes[lo..hi];
                        if let Some(p) = prev
                            && !slice_lt(p, cur)
                        {
                            return Err(ColumnDecodeError::Rule(
                                "G8: dictionary entries not strictly ascending",
                            ));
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
    ) -> Result<(), ColumnDecodeError> {
        let b = self.body();
        offsets.check_full_padding(b, "PLAIN offsets")?;
        // First 0 (structural) and last the byte count: base 0 is the minimum, and the width is
        // minimal iff it is the byte count's width.
        if offsets.width != width_of(bytes.len() as u64) {
            return Err(ForDecodeError::WidthNotMinimal {
                what: "PLAIN offsets",
                width: offsets.width,
            }
            .into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
