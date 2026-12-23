//! Out-of-row blob references and reader trait (`ADR-0089`).
//!
//! Variable-length values (`Text`, `Json`, `Bytes`) above the configured inline threshold are
//! stored in immutable `<id:020>.blb` files while rows, WAL frames, memtables, caches, and LSM
//! runs keep only a 24-byte [`BlobRef`]. Public [`Value`] stays pure; storage resolves references
//! lazily at read boundaries through [`BlobReader`].

use crate::{DataType, Result, Value};

/// Maximum byte length of a single `Text`, `Json`, or `Bytes` value (`1 GiB`, `ADR-0089`).
pub const MAX_VALUE_BYTES: usize = 1 << 30;

/// Default threshold above which non-key `Text`, `Json`, and `Bytes` values are stored out of row
/// (`4 KiB`, `ADR-0089`).
pub const DEFAULT_INLINE_VALUE_THRESHOLD: usize = 4 * 1024;

/// Encoded byte length of a [`BlobRef`] (`file_id u64 + offset u64 + len u32 + crc u32`).
pub const BLOB_REF_LEN: usize = 24;

/// The logical value kind carried by an out-of-row [`BlobRef`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum BlobKind {
    /// UTF-8 text (`Value::Text`).
    Text = 1,
    /// Normalized JSON (`Value::Json`).
    Json = 2,
    /// Raw bytes (`Value::Bytes`).
    Bytes = 3,
    /// Compact binary array (`Value::Array`; `ADR-0104`).
    Array = 4,
}

impl BlobKind {
    /// Tag byte stored in `.blb` record headers.
    #[must_use]
    pub const fn tag(self) -> u8 {
        self as u8
    }

    /// Decodes a `.blb` record header tag byte.
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::Text),
            2 => Some(Self::Json),
            3 => Some(Self::Bytes),
            4 => Some(Self::Array),
            _ => None,
        }
    }

    /// Value tag byte used in row/WAL encoding (`codec.rs`: `11` Text, `12` Json, `13` Bytes,
    /// `20` Array).
    #[must_use]
    pub const fn codec_tag(self) -> u8 {
        match self {
            Self::Text => 11,
            Self::Json => 12,
            Self::Bytes => 13,
            Self::Array => 20,
        }
    }

    /// Decodes a `codec.rs` value tag byte (`11..=13`, `20`).
    #[must_use]
    pub const fn from_codec_tag(tag: u8) -> Option<Self> {
        match tag {
            11 => Some(Self::Text),
            12 => Some(Self::Json),
            13 => Some(Self::Bytes),
            20 => Some(Self::Array),
            _ => None,
        }
    }

    /// Whether this blob kind is valid for column type `dt`.
    #[must_use]
    pub const fn matches_data_type(self, dt: DataType) -> bool {
        matches!(
            (self, dt),
            (Self::Text, DataType::Text)
                | (Self::Json, DataType::Json)
                | (Self::Bytes, DataType::Bytes)
                | (Self::Array, DataType::Array(_))
        )
    }

    /// The expected blob kind for `dt`, if `dt` can be stored out of row.
    #[must_use]
    pub const fn for_data_type(dt: DataType) -> Option<Self> {
        match dt {
            DataType::Text => Some(Self::Text),
            DataType::Json => Some(Self::Json),
            DataType::Bytes => Some(Self::Bytes),
            DataType::Array(_) => Some(Self::Array),
            _ => None,
        }
    }

    /// Borrows the raw payload bytes and kind of `v` if `v` is a variable-length value eligible for
    /// out-of-row storage.
    #[must_use]
    pub fn of_value(v: &Value) -> Option<(Self, &[u8])> {
        match v {
            Value::Text(s) => Some((Self::Text, s.as_bytes())),
            Value::Json(j) => Some((Self::Json, j.as_str().as_bytes())),
            Value::Bytes(b) => Some((Self::Bytes, b.as_ref())),
            Value::Array(a) => Some((Self::Array, a.as_bytes())),
            _ => None,
        }
    }
}

/// Compact, fixed-size reference (24 encoded bytes) to an out-of-row value inside
/// `<file_id:020>.blb` (`ADR-0089`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobRef {
    /// File id of the `.blb` file holding this payload (`FileId::get()`).
    pub file_id: u64,
    /// Byte offset of the 24-byte `BLB1` record header inside the `.blb` file.
    pub offset: u64,
    /// Exact logical payload length in bytes (`<= MAX_VALUE_BYTES`).
    pub len: u32,
    /// Whole-payload CRC-32C checksum.
    pub crc: u32,
}

impl BlobRef {
    /// Encodes this reference as 24 little-endian bytes.
    #[must_use]
    pub fn encode(self) -> [u8; BLOB_REF_LEN] {
        let mut out = [0u8; BLOB_REF_LEN];
        out[0..8].copy_from_slice(&self.file_id.to_le_bytes());
        out[8..16].copy_from_slice(&self.offset.to_le_bytes());
        out[16..20].copy_from_slice(&self.len.to_le_bytes());
        out[20..24].copy_from_slice(&self.crc.to_le_bytes());
        out
    }

    /// Decodes 24 little-endian bytes into a [`BlobRef`].
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < BLOB_REF_LEN {
            return None;
        }
        let file_id = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
        let offset = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
        let len = u32::from_le_bytes(bytes[16..20].try_into().ok()?);
        let crc = u32::from_le_bytes(bytes[20..24].try_into().ok()?);
        Some(Self {
            file_id,
            offset,
            len,
            crc,
        })
    }
}

/// Resolves out-of-row [`BlobRef`] pointers into materialized [`Value`]s at storage read
/// boundaries (`ADR-0089`).
pub trait BlobReader: Send + Sync {
    /// Reads, verifies CRC-32C, and decodes the referenced blob into a [`Value`].
    ///
    /// # Errors
    ///
    /// VFS I/O errors or `Error::Corrupted` if the `.blb` file, framing, length, checksum, or
    /// UTF-8/JSON encoding is invalid.
    fn read_blob(&self, kind: BlobKind, bref: BlobRef) -> Result<Value>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_ref_roundtrips_24_bytes() {
        let r = BlobRef {
            file_id: 0x0123_4567_89ab_cdef,
            offset: 4096,
            len: 1 << 24,
            crc: 0xdead_beef,
        };
        let enc = r.encode();
        assert_eq!(enc.len(), BLOB_REF_LEN);
        assert_eq!(BlobRef::decode(&enc), Some(r));
        assert_eq!(BlobRef::decode(&enc[..23]), None);
    }
}
