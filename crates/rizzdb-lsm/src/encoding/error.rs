//! Zero-allocation `Copy` error enum for column-chunk and row-group decoding (`docs/internals/crates-and-errors.md`).

use std::fmt;

use rizzdb_core::{BlobKind, ColumnTypeMismatch, DataType, DecodeError};

use crate::colblock::ZoneDecodeError;
use crate::decode_sink::DecodeBudgetError;
use crate::encoding::Encoding;
use crate::encoding::for_pack::ForDecodeError;
use crate::encoding::ts_codecs::TsDecodeError;
use crate::fsst::FsstDecodeError;

/// Zero-allocation `Copy` error for column-chunk encodings, row-group metadata, and row-group
/// decoding/validation (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnDecodeError {
    /// FOR header, bitpacking, or chunk CRC error.
    For(ForDecodeError),
    /// Blocked time-series (`Delta2` / `FloatXor`) codec error.
    Ts(TsDecodeError),
    /// FSST table or decompression error.
    Fsst(FsstDecodeError),
    /// Zone map decode error (`C11` / `C12`).
    Zone(ZoneDecodeError),
    /// Decompression or column byte-budget exceeded.
    Budget(DecodeBudgetError),
    /// Value pushed into a column did not match the column's logical type.
    TypeMismatch(ColumnTypeMismatch),
    /// Static rule violation carrying its full rule-prefixed message (`G1:`–`G15:`).
    Rule(&'static str),
    /// Bitmap trailing padding bits non-zero.
    BitmapPadding(&'static str),
    /// Unknown chunk encoding byte (`G6`).
    UnknownEncoding(u8),
    /// Encoding is incompatible with the column's logical type (`G6`).
    EncodingForType {
        /// Decoded chunk encoding.
        encoding: Encoding,
        /// Column logical type.
        data_type: DataType,
    },
    /// Encoding is invalid for an empty/all-NULL value slot (`G6`).
    EncodingWithoutValues(Encoding),
    /// Invalid `nulls` discriminator byte (`G11`).
    InvalidNullsByte(u8),
    /// Validity bitmap set-bit count does not match `puts` (`G11`).
    ValidityCount {
        /// Number of set bits (`q`).
        set: u32,
        /// Total put entries (`puts`).
        puts: u32,
    },
    /// Dictionary entry count `k` invalid for `q` values (`G8`).
    DictCount {
        /// Declared dictionary entry count `k`.
        k: usize,
        /// Non-NULL value count `q`.
        q: usize,
    },
    /// Dictionary code width invalid (`G8`).
    DictCodeWidth {
        /// Declared code bit width.
        width: u8,
        /// Optional dictionary size `k` when checked against `k`.
        k: Option<usize>,
    },
    /// Dictionary code out of bounds (`G8`).
    DictCodeOutOfRange {
        /// Observed code.
        code: usize,
        /// Dictionary size `k`.
        k: usize,
    },
    /// RLE run count invalid for `q` values (`G7`).
    RleRunCount {
        /// Declared run count.
        runs: usize,
        /// Non-NULL value count `q`.
        q: usize,
    },
    /// RLE last end does not equal `q` (`G7`).
    RleLastEnd {
        /// Observed last run end.
        last_end: u64,
        /// Expected non-NULL count `q`.
        q: usize,
    },
    /// RLE ends not strictly ascending at `run` (`G7`).
    RleEndsNotAscending(usize),
    /// RLE boolean first-value byte outside `0..=1` (`G7`).
    RleInvalidBoolFirst(u8),
    /// RLE lookup index past all runs (`G7`).
    RleIndexPastRuns {
        /// Queried index.
        index: usize,
        /// Total run count.
        runs: usize,
    },
    /// `Delta2` or `FloatXor` minimum value count violation (`G7`).
    TsMinValues {
        /// Codec name (`"Delta2"` or `"FloatXor"`).
        codec: &'static str,
        /// Required minimum value count.
        min: usize,
        /// Observed non-NULL value count `q`.
        q: usize,
    },
    /// Signed 64-bit integer outside the column's legal domain (`G12`).
    IntOutOfRange {
        /// Observed integer value.
        value: i64,
        /// Column logical type.
        data_type: DataType,
    },
    /// Signed 128-bit integer outside the column's legal domain (`G12`).
    Int128OutOfRange {
        /// Observed 128-bit integer value.
        value: i128,
        /// Column logical type.
        data_type: DataType,
    },
    /// Column value outside type domain without formatting the value (`G12`).
    ValueOutsideType(DataType),
    /// `INT128` chunk paired with non-`I128` logical type (`G12`).
    Int128WrongType(DataType),
    /// Non-finite float value encountered (`G12`).
    NonFiniteFloat,
    /// Invalid binary array payload (`G12`).
    InvalidArray(&'static str),
    /// Binary array element tag mismatches column element type (`G12`).
    ArrayElemMismatch {
        /// Observed element tag byte (if present).
        found: Option<u8>,
        /// Expected column data type.
        expected: DataType,
    },
    /// Invalid UTF-8 bytes in a text/JSON column (`G12`).
    InvalidUtf8,
    /// Malformed JSON text in a JSON column (`G12`).
    InvalidJson,
    /// Valid JSON that is not in canonical normalized form (`G12`).
    JsonNotNormalized,
    /// Invalid `JsonShredded` subcolumn header field (`G6`).
    JsonShreddedField {
        /// Field name (`"subcol_count"`, `"path_len"`, `"type_tag"`).
        what: &'static str,
        /// Observed numeric value.
        value: u64,
    },
    /// `PLAIN` / `DICT` / `FSST` first offset is non-zero (`G9`).
    PlainFirstOffset {
        /// Context label.
        what: &'static str,
        /// Observed first offset.
        first: u64,
    },
    /// `PLAIN` / `DICT` / `FSST` last offset overflows `usize` or chunk length (`G9`).
    PlainLastOffsetOverflow {
        /// Context label.
        what: &'static str,
        /// Observed last offset.
        last: u64,
    },
    /// `PLAIN` / `DICT` / `FSST` last offset runs past end of chunk (`G9`).
    PlainLastOffsetBeyond {
        /// Context label.
        what: &'static str,
        /// Observed last offset.
        last: u64,
    },
    /// Offset pair `lo..hi` inverted or beyond byte section (`G9`).
    PlainOffsetRange {
        /// Context label.
        what: &'static str,
        /// Start offset.
        lo: u64,
        /// End offset.
        hi: u64,
        /// Available byte length.
        len: usize,
    },
    /// `BlobMixed` encoding invalid for logical type (`G6`).
    BlobMixedInvalidType(DataType),
    /// `BlobRef` out of bounds (`G12`).
    BlobRefOutOfBounds {
        /// Blob file ID.
        file_id: u64,
        /// Declared blob byte length.
        len: u32,
    },
    /// `JsonShredded` row reconstruction failed (`G12`).
    JsonShreddedRow(usize),
    /// Zone map disagrees with decoded column values or slot type (`G13`).
    ZoneMismatch {
        /// Static detail (`"zone mismatch"` or `"zone type mismatch"`).
        what: &'static str,
        /// Column data type.
        data_type: DataType,
    },
    /// Row-group directory flags invalid (`G2`).
    GroupFlags(u8),
    /// Row-group directory / key / sequence / timestamp rule with one numeric detail.
    GroupRuleOne {
        /// Rule prefix (`"G2"`, `"G3"`, `"G4"`, `"G5"`).
        rule: &'static str,
        /// Static message format tag.
        what: &'static str,
        /// First numeric value.
        a: u64,
    },
    /// Row-group directory / key / sequence / timestamp rule with two numeric details.
    GroupRuleTwo {
        /// Rule prefix (`"G2"`, `"G3"`, `"G4"`, `"G5"`).
        rule: &'static str,
        /// Static message format tag.
        what: &'static str,
        /// First numeric value.
        a: u64,
        /// Second numeric value.
        b: u64,
    },
    /// Row-group directory entry counts (`distinct`, `puts`, `entries`) inconsistent (`G2`).
    GroupEntryCounts {
        /// Distinct sequence count.
        distinct: u32,
        /// Put count.
        puts: u32,
        /// Total entry count.
        entries: u32,
    },
    /// Row-group write validation error (column count, NULLability, or type mismatch).
    GroupWriteRowLen {
        /// Observed row column count.
        found: usize,
        /// Expected schema column count.
        expected: usize,
    },
    /// NULL written into a `NOT NULL` column slot.
    GroupWriteNull(usize),
    /// Out-of-row blob kind does not match column type.
    GroupWriteBlobKind {
        /// Observed blob kind.
        kind: BlobKind,
        /// Expected column logical type.
        data_type: DataType,
        /// Column index.
        column: usize,
    },
    /// Value does not match column logical type in `GroupWriter`.
    GroupWriteTypeMismatch {
        /// Observed value kind name.
        actual: &'static str,
        /// Expected column logical type.
        expected: DataType,
        /// Column index.
        column: usize,
    },
    /// Column data type does not match slot logical type in `GroupBuilder::push_columns`.
    GroupWriteColumnType {
        /// Observed column logical type.
        found: DataType,
        /// Expected slot logical type.
        expected: DataType,
        /// Column index.
        column: usize,
    },
    /// Column length mismatch in `GroupWriter::push_columns`.
    GroupWriteColumnLen {
        /// Column index.
        column: usize,
        /// Observed column length.
        found: usize,
        /// Expected row count.
        expected: usize,
    },
    /// Continuation flag mismatch between adjacent row groups (G2).
    GroupContinuationMismatch {
        /// First sequence of the current group.
        first_seq: u64,
        /// Last sequence of the previous group.
        prev_last_seq: u64,
        /// Current group `continues` flag.
        continues: bool,
        /// Previous group `continued` flag.
        prev_continued: bool,
    },
}

impl ColumnDecodeError {
    #[inline]
    pub(crate) const fn group_rule1(rule: &'static str, what: &'static str, a: u64) -> Self {
        Self::GroupRuleOne { rule, what, a }
    }

    #[inline]
    pub(crate) const fn group_rule2(
        rule: &'static str,
        what: &'static str,
        a: u64,
        b: u64,
    ) -> Self {
        Self::GroupRuleTwo { rule, what, a, b }
    }
}

impl From<ForDecodeError> for ColumnDecodeError {
    #[inline]
    fn from(err: ForDecodeError) -> Self {
        Self::For(err)
    }
}

impl From<TsDecodeError> for ColumnDecodeError {
    #[inline]
    fn from(err: TsDecodeError) -> Self {
        Self::Ts(err)
    }
}

impl From<FsstDecodeError> for ColumnDecodeError {
    #[inline]
    fn from(err: FsstDecodeError) -> Self {
        Self::Fsst(err)
    }
}

impl From<ZoneDecodeError> for ColumnDecodeError {
    #[inline]
    fn from(err: ZoneDecodeError) -> Self {
        Self::Zone(err)
    }
}

impl From<DecodeBudgetError> for ColumnDecodeError {
    #[inline]
    fn from(err: DecodeBudgetError) -> Self {
        Self::Budget(err)
    }
}

impl From<ColumnTypeMismatch> for ColumnDecodeError {
    #[inline]
    fn from(err: ColumnTypeMismatch) -> Self {
        Self::TypeMismatch(err)
    }
}

impl From<ColumnDecodeError> for DecodeError {
    #[inline]
    fn from(err: ColumnDecodeError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl From<ForDecodeError> for DecodeError {
    #[inline]
    fn from(err: ForDecodeError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl From<TsDecodeError> for DecodeError {
    #[inline]
    fn from(err: TsDecodeError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl From<FsstDecodeError> for DecodeError {
    #[inline]
    fn from(err: FsstDecodeError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl From<ZoneDecodeError> for DecodeError {
    #[inline]
    fn from(err: ZoneDecodeError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl fmt::Display for ColumnDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::For(err) => fmt::Display::fmt(&err, f),
            Self::Ts(err) => fmt::Display::fmt(&err, f),
            Self::Fsst(err) => fmt::Display::fmt(&err, f),
            Self::Zone(err) => fmt::Display::fmt(&err, f),
            Self::Budget(err) => fmt::Display::fmt(&err, f),
            Self::TypeMismatch(err) => fmt::Display::fmt(&err, f),
            Self::Rule(msg) => f.write_str(msg),
            Self::BitmapPadding(what) => write!(f, "{what}: padding bits"),
            Self::UnknownEncoding(enc) => write!(f, "G6: encoding byte {enc}"),
            Self::EncodingForType {
                encoding,
                data_type,
            } => write!(f, "G6: {encoding:?} for a {data_type:?} slot"),
            Self::EncodingWithoutValues(encoding) => {
                write!(f, "G6: {encoding:?} for a slot without values")
            }
            Self::InvalidNullsByte(n) => write!(f, "G11: nulls byte {n}"),
            Self::ValidityCount { set, puts } => {
                write!(f, "G11: a validity bitmap with {set} of {puts} set")
            }
            Self::DictCount { k, q } => write!(f, "G8: k = {k} with {q} values"),
            Self::DictCodeWidth { width, k: None } => write!(f, "G8: code width {width}"),
            Self::DictCodeWidth { width, k: Some(k) } => {
                write!(f, "G8: code width {width} for {k} entries")
            }
            Self::DictCodeOutOfRange { code, k } => {
                write!(f, "G8: code {code} of a dictionary of {k}")
            }
            Self::RleRunCount { runs, q } => write!(f, "G7: RLE runs = {runs} with {q} values"),
            Self::RleLastEnd { last_end, q } => write!(f, "G7: RLE last end {last_end} != {q}"),
            Self::RleEndsNotAscending(r) => {
                write!(f, "G7: RLE ends not strictly ascending at run {r}")
            }
            Self::RleInvalidBoolFirst(b) => write!(f, "G7: RLE bool first value {b}"),
            Self::RleIndexPastRuns { index, runs } => {
                write!(f, "G7: RLE index {index} past all {runs} runs")
            }
            Self::TsMinValues { codec, min, q } => {
                write!(f, "G7: {codec} requires q >= {min}, got {q}")
            }
            Self::IntOutOfRange { value, data_type } => {
                write!(f, "G12: {value} is not a value of {data_type:?}")
            }
            Self::Int128OutOfRange { value, data_type } => {
                write!(f, "G12: {value} is not a value of {data_type:?}")
            }
            Self::ValueOutsideType(data_type) => write!(f, "G12: value outside {data_type:?}"),
            Self::Int128WrongType(data_type) => {
                write!(f, "G12: INT128 slot has non-I128 type {data_type:?}")
            }
            Self::NonFiniteFloat => f.write_str("G12: non-finite float"),
            Self::InvalidArray(msg) => write!(f, "G12: invalid array: {msg}"),
            Self::ArrayElemMismatch { found, expected } => {
                write!(
                    f,
                    "G12: array elem tag {found:?} does not match {expected:?}"
                )
            }
            Self::InvalidUtf8 => f.write_str("G12: invalid UTF-8"),
            Self::InvalidJson => f.write_str("G12: invalid JSON"),
            Self::JsonNotNormalized => f.write_str("G12: JSON not normalized"),
            Self::JsonShreddedField { what, value } => {
                write!(f, "G6: JsonShredded {what} {value}")
            }
            Self::PlainFirstOffset { what, first } => {
                write!(f, "G9: {what}: first offset {first}")
            }
            Self::PlainLastOffsetOverflow { what, last } => {
                write!(f, "G9: {what}: last offset {last} overflows chunk length")
            }
            Self::PlainLastOffsetBeyond { what, last } => {
                write!(f, "G9: {what}: last offset {last} beyond the chunk")
            }
            Self::PlainOffsetRange { what, lo, hi, len } => {
                write!(f, "G9: {what}: offsets {lo}..{hi} of {len}")
            }
            Self::BlobMixedInvalidType(t) => write!(f, "G6: BlobMixed invalid for {t:?}"),
            Self::BlobRefOutOfBounds { file_id, len } => {
                write!(f, "G12: BlobRef out of bounds (file {file_id}, len {len})")
            }
            Self::JsonShreddedRow(row) => {
                write!(f, "G12: JsonShredded row {row} reconstruction failed")
            }
            Self::ZoneMismatch { what, data_type } => {
                write!(f, "G13: {what} of a {data_type:?} slot")
            }
            Self::GroupFlags(flags) => write!(f, "G2: flags {flags:#x}"),
            Self::GroupRuleOne { rule, what, a } => write!(f, "{rule}: {what} ({a})"),
            Self::GroupRuleTwo { rule, what, a, b } => match what {
                "Σ entries" => write!(f, "{rule}: Σ entries {a}, properties {b}"),
                "Σ distinct" => write!(f, "{rule}: Σ distinct {a}, properties {b}"),
                "slots" => write!(f, "{rule}: {a} slots, the run has {b}"),
                "zone nulls above puts" => write!(f, "{rule}: zone nulls {a} above puts {b}"),
                "chunk_lens sum" => {
                    write!(f, "{rule}: group len {a} differs from chunk_lens sum {b}")
                }
                "bytes len" => write!(f, "{rule}: group bytes {a}, directory {b}"),
                "first_seq" => write!(f, "{rule}: first_seq {a} above last_seq {b}"),
                "group_count" => write!(f, "{rule}: {a} groups, footer {b}"),
                "group_offset" => write!(f, "{rule}: group {a} at offset {b}"),
                "group_end" => write!(f, "{rule}: groups end at {a}, expected {b}"),
                "distinct_seqs" => write!(f, "{rule}: {a} distinct sequences, directory {b}"),
                _ => write!(f, "{rule}: {what}: {a} vs {b}"),
            },
            Self::GroupEntryCounts {
                distinct,
                puts,
                entries,
            } => write!(
                f,
                "G2: distinct {distinct}, puts {puts} of {entries} entries"
            ),
            Self::GroupWriteRowLen { found, expected } => {
                write!(f, "row has {found} values, table has {expected}")
            }
            Self::GroupWriteNull(col) => write!(f, "NULL in NOT NULL column {col}"),
            Self::GroupWriteBlobKind {
                kind,
                data_type,
                column,
            } => write!(f, "blob {kind:?} in {data_type:?} column {column}"),
            Self::GroupWriteTypeMismatch {
                actual,
                expected,
                column,
            } => write!(f, "{actual} in {expected:?} column {column}"),
            Self::GroupWriteColumnType {
                found,
                expected,
                column,
            } => write!(f, "a {found:?} column in {expected:?} slot {column}"),
            Self::GroupWriteColumnLen {
                column,
                found,
                expected,
            } => write!(f, "column {column} has {found} values, expected {expected}"),
            Self::GroupContinuationMismatch {
                first_seq,
                prev_last_seq,
                continues,
                prev_continued,
            } => write!(
                f,
                "G2: first_seq {first_seq} after {prev_last_seq} with continues {continues} and continued {prev_continued}"
            ),
        }
    }
}

impl std::error::Error for ColumnDecodeError {}
