//! Out-of-row blob references and reader trait (`ADR-0089`).
//!
//! Variable-length values (`Text`, `Json`, `Bytes`) above the configured inline threshold are
//! stored in immutable `<id:020>.blb` files while rows, WAL frames, memtables, caches, and LSM
//! runs keep only a 24-byte [`BlobRef`]. Public [`Value`] stays pure; storage resolves references
//! lazily at read boundaries through [`BlobReader`].

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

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
    /// Compact binary array (`Value::Array`; `docs/internals/sql-and-types.md`).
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

/// [`BlobReader`] wrapper that polls statement cancellation and reserves `size_of::<Value>() +
/// bref.len` against a statement's [`crate::ctx::SharedResources`] *before* delegating to `inner`
/// (`ADR-0089`).
///
/// Cumulative bytes reserved by this wrapper are released explicitly via [`Self::release_all`]
/// (e.g., at each chunk boundary of a streaming scan) or automatically on [`Drop`].
pub struct BudgetedBlobReader {
    inner: alloc::sync::Arc<dyn BlobReader>,
    res: crate::ctx::SharedResources,
    reserved: core::sync::atomic::AtomicUsize,
    soft_cap: Option<usize>,
    reads_ok: core::sync::atomic::AtomicUsize,
}

impl BudgetedBlobReader {
    /// Wraps `inner` so every `.blb` read checks cancellation and reserves bytes against `res`
    /// prior to VFS I/O.
    #[must_use]
    pub fn new(inner: alloc::sync::Arc<dyn BlobReader>, res: crate::ctx::SharedResources) -> Self {
        Self {
            inner,
            res,
            reserved: core::sync::atomic::AtomicUsize::new(0),
            soft_cap: None,
            reads_ok: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Like [`Self::new`], also refusing reads that would take cumulative reserved bytes past
    /// `soft_cap` (before charging `res` or performing VFS I/O). Callers pairing this with a
    /// [`crate::ctx::SpeculativeGuard`] can shrink multi-row chunk sizes without latching
    /// statement failure.
    #[must_use]
    pub fn with_soft_cap(
        inner: alloc::sync::Arc<dyn BlobReader>,
        res: crate::ctx::SharedResources,
        soft_cap: usize,
    ) -> Self {
        Self {
            inner,
            res,
            reserved: core::sync::atomic::AtomicUsize::new(0),
            soft_cap: Some(soft_cap),
            reads_ok: core::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Returns the statement resources backing this reader.
    #[must_use]
    pub fn resources(&self) -> &crate::ctx::SharedResources {
        &self.res
    }

    /// Returns the cumulative bytes currently reserved by this wrapper.
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.reserved.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Returns the number of blob reads that succeeded through this wrapper so far.
    #[must_use]
    pub fn reads_ok(&self) -> usize {
        self.reads_ok.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Releases all bytes currently reserved by this wrapper back to `res`.
    pub fn release_all(&self) {
        let n = self.reserved.swap(0, core::sync::atomic::Ordering::AcqRel);
        if n > 0 && self.res.is_some() {
            self.res.get().release(n);
        }
    }
}

impl Drop for BudgetedBlobReader {
    fn drop(&mut self) {
        self.release_all();
    }
}

impl BlobReader for BudgetedBlobReader {
    fn read_blob(&self, kind: BlobKind, bref: BlobRef) -> Result<Value> {
        self.res.check_cancel()?;
        let bytes = core::mem::size_of::<Value>()
            .saturating_add(usize::try_from(bref.len).unwrap_or(usize::MAX));
        if let Some(cap) = self.soft_cap {
            let cur = self.reserved.load(core::sync::atomic::Ordering::Acquire);
            let next = cur.saturating_add(bytes);
            if next > cap {
                return Err(crate::Error::MemoryBudgetExceeded {
                    used: next,
                    budget: cap,
                });
            }
        }
        let charged = self.res.is_some() && bytes > 0;
        if charged {
            self.res.get().reserve(bytes)?;
        }
        if bytes > 0 {
            let prev = self
                .reserved
                .fetch_add(bytes, core::sync::atomic::Ordering::AcqRel);
            let next = prev.saturating_add(bytes);
            if let Some(cap) = self.soft_cap
                && next > cap
            {
                self.reserved
                    .fetch_sub(bytes, core::sync::atomic::Ordering::AcqRel);
                if charged {
                    self.res.get().release(bytes);
                }
                return Err(crate::Error::MemoryBudgetExceeded {
                    used: next,
                    budget: cap,
                });
            }
        }
        match self.inner.read_blob(kind, bref) {
            Ok(v) => {
                self.reads_ok
                    .fetch_add(1, core::sync::atomic::Ordering::Release);
                Ok(v)
            }
            Err(e) => {
                if bytes > 0 {
                    self.reserved
                        .fetch_sub(bytes, core::sync::atomic::Ordering::AcqRel);
                    if charged {
                        self.res.get().release(bytes);
                    }
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct CountingReader {
        calls: AtomicUsize,
    }

    impl BlobReader for CountingReader {
        fn read_blob(&self, _kind: BlobKind, bref: BlobRef) -> Result<Value> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(Value::text(&"x".repeat(bref.len as usize)))
        }
    }

    struct TestRes {
        limit: usize,
        used: AtomicUsize,
        cancelled: AtomicBool,
    }

    impl crate::ctx::Resources for TestRes {
        fn check_cancel(&self) -> Result<()> {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(crate::Error::cancelled(crate::CancelKind::UserRequest));
            }
            Ok(())
        }

        fn reserve(&self, bytes: usize) -> Result<()> {
            self.check_cancel()?;
            let prev = self.used.fetch_add(bytes, Ordering::AcqRel);
            if prev.saturating_add(bytes) > self.limit {
                self.used.fetch_sub(bytes, Ordering::AcqRel);
                return Err(crate::Error::MemoryBudgetExceeded {
                    used: prev.saturating_add(bytes),
                    budget: self.limit,
                });
            }
            Ok(())
        }

        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::AcqRel);
        }

        fn statement_micros(&self) -> i64 {
            0
        }

        fn time_zone(&self) -> &crate::TimeZone {
            &crate::TimeZone::UTC
        }

        fn is_read_only(&self) -> bool {
            false
        }

        fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
            None
        }

        fn random_u64(&self) -> u64 {
            crate::ctx::default_random_u64()
        }

        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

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

    #[test]
    fn budgeted_blob_reader_rejects_over_budget_and_cancel_before_io() {
        let inner = Arc::new(CountingReader {
            calls: AtomicUsize::new(0),
        });
        let res = Arc::new(TestRes {
            limit: 1024,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        });
        let shared = crate::ctx::SharedResources::new(res.clone());
        let reader = BudgetedBlobReader::new(inner.clone(), shared);

        let big = BlobRef {
            file_id: 1,
            offset: 0,
            len: 4096,
            crc: 0,
        };
        assert!(matches!(
            reader.read_blob(BlobKind::Text, big),
            Err(crate::Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(inner.calls.load(Ordering::Relaxed), 0);
        assert_eq!(res.used.load(Ordering::Relaxed), 0);

        let small = BlobRef {
            file_id: 1,
            offset: 0,
            len: 300,
            crc: 0,
        };
        assert!(reader.read_blob(BlobKind::Text, small).is_ok());
        assert_eq!(inner.calls.load(Ordering::Relaxed), 1);
        assert!(res.used.load(Ordering::Relaxed) >= 300);

        // Cumulative charging rejects once budget is exhausted.
        assert!(reader.read_blob(BlobKind::Text, small).is_ok());
        assert!(matches!(
            reader.read_blob(BlobKind::Text, BlobRef { len: 500, ..small }),
            Err(crate::Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(inner.calls.load(Ordering::Relaxed), 2);

        reader.release_all();
        assert_eq!(res.used.load(Ordering::Relaxed), 0);

        // Cancelled statement is rejected before VFS I/O.
        res.cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            reader.read_blob(BlobKind::Text, small),
            Err(crate::Error::QueryCancelled { .. })
        ));
        assert_eq!(inner.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn budgeted_blob_reader_soft_cap_stops_before_io_and_tracks_reads_ok() {
        let inner = Arc::new(CountingReader {
            calls: AtomicUsize::new(0),
        });
        let res = Arc::new(TestRes {
            limit: 10_000,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        });
        let shared = crate::ctx::SharedResources::new(res.clone());
        let each = core::mem::size_of::<Value>() + 200;
        let reader = BudgetedBlobReader::with_soft_cap(inner.clone(), shared, each * 2);
        let bref = BlobRef {
            file_id: 1,
            offset: 0,
            len: 200,
            crc: 0,
        };
        assert!(reader.read_blob(BlobKind::Text, bref).is_ok());
        assert!(reader.read_blob(BlobKind::Text, bref).is_ok());
        assert_eq!(reader.reads_ok(), 2);
        assert_eq!(reader.reserved_bytes(), each * 2);
        assert!(matches!(
            reader.read_blob(BlobKind::Text, bref),
            Err(crate::Error::MemoryBudgetExceeded { budget, .. }) if budget == each * 2
        ));
        assert_eq!(inner.calls.load(Ordering::Relaxed), 2);
        assert_eq!(reader.reads_ok(), 2);
        drop(reader);
        assert_eq!(res.used.load(Ordering::Relaxed), 0);
    }
}
