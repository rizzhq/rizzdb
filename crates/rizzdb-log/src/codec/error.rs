//! Zero-allocation `Copy` error enum for `rizzdb-log` binary codecs (`docs/internals/crates-and-errors.md`).

use std::fmt;

use rizzdb_core::{ColumnId, ColumnTypeMismatch, DataType, DecodeError, Timestamp};

/// Zero-allocation typed decode error for `rizzdb-log` binary codecs (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// Input ended before the requested bytes could be read.
    UnexpectedEof,
    /// Trailing unconsumed bytes remained after decoding a fixed-boundary payload.
    TrailingBytes {
        /// Number of unread bytes left in the buffer.
        remaining: usize,
    },
    /// Declared element count exceeds remaining input bytes.
    CountExceedsInput {
        /// Declared element count.
        count: usize,
    },
    /// Invalid UTF-8 byte sequence.
    InvalidUtf8,
    /// Invalid boolean byte (expected `0` or `1`).
    InvalidBool(u8),
    /// Non-canonical IEEE-754 `f64` (`-0.0` or NaN).
    NonCanonicalFloat,
    /// Non-canonical IEEE-754 `f32` (`-0.0` or NaN).
    NonCanonicalFloat32,
    /// Non-canonical 128-bit decimal (fits in 64-bit encoding).
    NonCanonicalDecimal128,
    /// Malformed or non-normalized JSON payload.
    InvalidJson,
    /// Invalid decimal precision, scale, or range.
    InvalidDecimal,
    /// Out-of-range calendar date.
    InvalidDate,
    /// Out-of-range timestamp microseconds.
    InvalidTimestamp,
    /// Malformed binary array payload.
    InvalidArray,
    /// Unsupported or nested array element type.
    UnsupportedArrayElement(DataType),
    /// Unknown wire tag or discriminator byte.
    InvalidTag {
        /// Name of the wire tag field.
        what: &'static str,
        /// Observed tag byte.
        tag: u8,
    },
    /// Unknown or unsupported format or kind version.
    UnsupportedVersion {
        /// Name of the version field.
        what: &'static str,
        /// Observed version number.
        version: u32,
    },
    /// Unknown record kind version for a given record kind.
    UnsupportedKindVersion {
        /// Record kind byte.
        kind: u8,
        /// Observed kind version byte.
        kind_version: u8,
    },
    /// Catalog change requires a newer catalog record kind version.
    CatalogVersionRequired {
        /// Catalog operation name.
        op: &'static str,
        /// Minimum required catalog kind version.
        min_version: u8,
    },
    /// Invalid count, length, or bitmask field.
    InvalidField {
        /// Name of the offending field.
        what: &'static str,
        /// Observed numeric value.
        value: u64,
    },
    /// Invalid out-of-row blob reference field.
    InvalidBlobRef {
        /// Name of the offending field.
        what: &'static str,
        /// Observed numeric value.
        value: u64,
    },
    /// Patch `base_ts` outside `1..commit_ts`.
    InvalidPatchBaseTs {
        /// Decoded patch `base_ts`.
        base_ts: Timestamp,
        /// Enclosing commit timestamp.
        commit_ts: Timestamp,
    },
    /// Column or slot IDs not strictly ascending at `column`.
    UnsortedColumn {
        /// Name of the unsorted sequence.
        what: &'static str,
        /// Offending column ID.
        column: ColumnId,
    },
    /// Invalid band bounds on `column`.
    InvalidBandBounds {
        /// Column ID whose band bounds failed validation.
        column: ColumnId,
    },
    /// File header or footer magic mismatch.
    BadMagic {
        /// Label identifying the checked header/footer.
        what: &'static str,
    },
    /// File header or footer CRC-32C mismatch.
    CrcMismatch {
        /// Label identifying the checked checksum.
        what: &'static str,
    },
    /// File header ID did not match expected file ID.
    FileIdMismatch {
        /// File ID stored in the header.
        found: u64,
        /// Expected file ID from the filename/caller.
        expected: u64,
    },
    /// Row slot value did not match the target column's logical type.
    TypeMismatch(ColumnTypeMismatch),
    /// Static structural invariant violation (`Copy`, zero heap allocation).
    Corrupt(&'static str),
}

impl From<ColumnTypeMismatch> for CodecError {
    #[inline]
    fn from(err: ColumnTypeMismatch) -> Self {
        Self::TypeMismatch(err)
    }
}

impl From<CodecError> for DecodeError {
    #[inline]
    fn from(err: CodecError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::UnexpectedEof => f.write_str("unexpected end of input"),
            Self::TrailingBytes { remaining } => write!(f, "{remaining} trailing bytes"),
            Self::CountExceedsInput { count } => {
                write!(f, "count {count} exceeds remaining input")
            }
            Self::InvalidUtf8 => f.write_str("invalid UTF-8"),
            Self::InvalidBool(b) => write!(f, "invalid bool {b}"),
            Self::NonCanonicalFloat => f.write_str("non-canonical float"),
            Self::NonCanonicalFloat32 => f.write_str("non-canonical float32"),
            Self::NonCanonicalDecimal128 => f.write_str("non-canonical decimal128"),
            Self::InvalidJson => f.write_str("invalid or non-normalized JSON"),
            Self::InvalidDecimal => f.write_str("invalid decimal value or type"),
            Self::InvalidDate => f.write_str("date out of range"),
            Self::InvalidTimestamp => f.write_str("timestamp out of range"),
            Self::InvalidArray => f.write_str("invalid array bytes"),
            Self::UnsupportedArrayElement(elem) => {
                write!(f, "nested or unsupported array element type {elem:?}")
            }
            Self::InvalidTag {
                what: "catalog change tag (removed column projection, ADR-0035)",
                tag,
            } => write!(
                f,
                "invalid catalog change tag {tag} (removed column projection, ADR-0035)"
            ),
            Self::InvalidTag { what, tag } => write!(f, "invalid {what} {tag}"),
            Self::UnsupportedVersion { what, version } => {
                write!(f, "unknown {what} {version}")
            }
            Self::UnsupportedKindVersion { kind, kind_version } => {
                write!(f, "unknown version {kind_version} of record kind {kind}")
            }
            Self::CatalogVersionRequired { op, min_version } => {
                write!(f, "{op} requires catalog record version {min_version}")
            }
            Self::InvalidField {
                what: "primary key column count",
                value,
            } => write!(f, "primary key of {value} columns (0 to 16)"),
            Self::InvalidField {
                what: "bitmap index column count",
                value,
            } => write!(f, "a bitmap index of {value} columns (1 to 16)"),
            Self::InvalidField { what, value } => write!(f, "invalid {what} {value}"),
            Self::InvalidBlobRef { what, value } => write!(f, "blob ref {what} {value} invalid"),
            Self::InvalidPatchBaseTs { base_ts, commit_ts } => {
                write!(f, "patch base_ts {base_ts} not in 1..{commit_ts}")
            }
            Self::UnsortedColumn { what, column } => {
                write!(f, "{what} not strictly ascending at {column}")
            }
            Self::InvalidBandBounds { column } => {
                write!(f, "invalid band bounds of column {}", column.get())
            }
            Self::BadMagic { what } => f.write_str(what),
            Self::CrcMismatch { what } => f.write_str(what),
            Self::FileIdMismatch { found, expected } => {
                write!(f, "header id {found} does not match the file id {expected}")
            }
            Self::TypeMismatch(err) => fmt::Display::fmt(&err, f),
            Self::Corrupt(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for CodecError {}
