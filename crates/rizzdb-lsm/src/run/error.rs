//! Zero-allocation `Copy` error enum for run file metadata, index, and entries-block decoding
//! (`docs/internals/crates-and-errors.md`).

use std::fmt;

use rizzdb_core::DecodeError;
use rizzdb_log::CodecError;

use crate::decode_sink::DecodeBudgetError;
use crate::encoding::ColumnDecodeError;
use crate::lz4::Lz4DecodeError;

/// Zero-allocation `Copy` error returned by run footer, properties, index, and entries-block
/// decoders (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockDecodeError {
    /// Underlying binary codec error from `rizzdb-log`.
    Codec(CodecError),
    /// Underlying LZ4 block decompression error.
    Lz4(Lz4DecodeError),
    /// Bounded decode sink byte limit exceeded.
    Budget(DecodeBudgetError),
    /// Underlying column/group decode error.
    Column(ColumnDecodeError),
    /// Static structural or invariant violation message.
    Static(&'static str),
    /// Row-tree key does not have the required 8-byte sequence length.
    RowKeyLen(usize),
    /// Ordered-index entry key is shorter than the 8-byte `RowId` suffix.
    IndexEntryKeyLen(usize),
    /// Index-tree put value is not an 8-byte owner sequence.
    OwnerValueLen(usize),
    /// Index-tree put owner value disagrees with the key's trailing `RowId`.
    OwnerDiffersFromKey(u64),
    /// Unknown run origin tag in properties block.
    UnknownOrigin(u8),
    /// `blob_ids` list in properties block is zero or not strictly ascending.
    BlobIdsNotAscending(u64),
    /// Block entry count is zero or exceeds the structural bound.
    BlockEntryCount(usize),
    /// Unknown entry kind byte (must be `0` tombstone or `1` put).
    EntryKind(u8),
    /// Prefix-compressed shared length exceeds previous key/prefix length.
    SharedPrefixExceedsPrev {
        /// Declared shared prefix byte count.
        shared: usize,
        /// Previous key or prefix byte length.
        prev: usize,
    },
    /// Index block count disagrees with footer `block_count` or is zero.
    IndexBlockCount {
        /// Block count in index header.
        found: u32,
        /// Block count in footer.
        footer: u32,
    },
    /// Index entry offset disagrees with tight sequential layout.
    IndexEntryOffset {
        /// Entry index.
        entry: usize,
        /// Observed offset.
        found: usize,
        /// Expected offset.
        expected: usize,
    },
    /// Data block file offset disagrees with tight contiguous layout.
    IndexBlockOffset {
        /// Block index.
        block: usize,
        /// Observed block offset.
        found: u64,
        /// Expected block offset.
        expected: u64,
    },
    /// Data block shorter than minimum valid length.
    IndexBlockTooShort {
        /// Block index.
        block: usize,
        /// Observed block byte length.
        len: u32,
    },
    /// Index entries are not strictly ascending in entry order.
    IndexEntryOutOfOrder(usize),
    /// Contiguous data blocks end offset disagrees with index block offset.
    BlocksEndMismatch {
        /// End of last data block.
        end: u64,
        /// Start of index block.
        index_at: u64,
    },
}

impl From<CodecError> for BlockDecodeError {
    #[inline]
    fn from(err: CodecError) -> Self {
        Self::Codec(err)
    }
}

impl From<Lz4DecodeError> for BlockDecodeError {
    #[inline]
    fn from(err: Lz4DecodeError) -> Self {
        Self::Lz4(err)
    }
}

impl From<DecodeBudgetError> for BlockDecodeError {
    #[inline]
    fn from(err: DecodeBudgetError) -> Self {
        Self::Budget(err)
    }
}

impl From<ColumnDecodeError> for BlockDecodeError {
    #[inline]
    fn from(err: ColumnDecodeError) -> Self {
        Self::Column(err)
    }
}

impl From<BlockDecodeError> for DecodeError {
    #[inline]
    fn from(err: BlockDecodeError) -> Self {
        DecodeError::Corrupt(err.to_string())
    }
}

impl fmt::Display for BlockDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Codec(err) => fmt::Display::fmt(&err, f),
            Self::Lz4(err) => fmt::Display::fmt(&err, f),
            Self::Budget(err) => fmt::Display::fmt(&err, f),
            Self::Column(err) => fmt::Display::fmt(&err, f),
            Self::Static(msg) => f.write_str(msg),
            Self::RowKeyLen(len) => write!(f, "row key of {len} bytes"),
            Self::IndexEntryKeyLen(len) => write!(f, "index entry of {len} bytes"),
            Self::OwnerValueLen(len) => write!(f, "owner value of {len} bytes"),
            Self::OwnerDiffersFromKey(owner) => {
                write!(f, "index entry owner {owner} differs from its key")
            }
            Self::UnknownOrigin(tag) => write!(f, "origin {tag}"),
            Self::BlobIdsNotAscending(id) => {
                write!(f, "blob_ids not strictly ascending positive at {id}")
            }
            Self::BlockEntryCount(count) => write!(f, "block entry count {count}"),
            Self::EntryKind(kind) => write!(f, "entry kind {kind}"),
            Self::SharedPrefixExceedsPrev { shared, prev } => {
                write!(f, "shared prefix {shared} exceeds previous length {prev}")
            }
            Self::IndexBlockCount { found, footer } => {
                write!(f, "index of {found} blocks, footer {footer}")
            }
            Self::IndexEntryOffset {
                entry,
                found,
                expected,
            } => write!(f, "index entry {entry} at {found}, expected {expected}"),
            Self::IndexBlockOffset {
                block,
                found,
                expected,
            } => write!(f, "block {block} at {found}, expected {expected}"),
            Self::IndexBlockTooShort { block, len } => write!(f, "block {block} of {len} bytes"),
            Self::IndexEntryOutOfOrder(entry) => write!(f, "index entry {entry} out of order"),
            Self::BlocksEndMismatch { end, index_at } => {
                write!(f, "blocks end at {end}, index at {index_at}")
            }
        }
    }
}

impl std::error::Error for BlockDecodeError {}
