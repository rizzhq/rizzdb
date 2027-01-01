//! Construction-time byte-bounded decode sinks enforcing `MAX_DECOMPRESSED_BYTES`
//! (or a caller-supplied ceiling) before allocation across every column, dictionary, FSST,
//! shredded-JSON, and row-block decoder in `rizzdb-lsm`.

use std::fmt;

use rizzdb_core::{Column, Json, Value};

use crate::fsst::{FsstDecodeError, FsstTable};
use crate::lz4::MAX_DECOMPRESSED_BYTES;

/// Zero-allocation `Copy` error returned by bounded decode sinks (`docs/internals/crates-and-errors.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeBudgetError {
    /// Cumulative decoded/expanded bytes would exceed the sink's ceiling.
    DecompressedLimitExceeded {
        /// Context label describing the bounded decode stream.
        context: &'static str,
        /// Projected cumulative byte count.
        projected: usize,
        /// Hard byte ceiling.
        limit: usize,
    },
    /// Bounded byte sink write would exceed its hard byte ceiling.
    ByteSinkExceeded {
        /// Context label describing the byte sink.
        context: &'static str,
        /// Hard byte ceiling.
        limit: usize,
    },
    /// Underlying FSST decompression error.
    Fsst(FsstDecodeError),
}

impl From<FsstDecodeError> for DecodeBudgetError {
    #[inline]
    fn from(err: FsstDecodeError) -> Self {
        Self::Fsst(err)
    }
}

impl fmt::Display for DecodeBudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::DecompressedLimitExceeded {
                context,
                projected,
                limit,
            } => write!(
                f,
                "{context} {projected} exceed MAX_DECOMPRESSED_BYTES {limit}"
            ),
            Self::ByteSinkExceeded { context, limit } => {
                write!(f, "{context} exceeds {limit} bytes")
            }
            Self::Fsst(err) => fmt::Display::fmt(&err, f),
        }
    }
}

impl std::error::Error for DecodeBudgetError {}

impl From<DecodeBudgetError> for rizzdb_core::DecodeError {
    #[inline]
    fn from(err: DecodeBudgetError) -> Self {
        Self::Corrupt(err.to_string())
    }
}

/// Tracks cumulative decoded/expanded bytes against a hard upper bound, rejecting before
/// allocation whenever a decode step would exceed the ceiling.
#[derive(Clone, Debug)]
pub struct BoundedDecodeSink {
    limit: usize,
    used: usize,
    context: &'static str,
}

impl BoundedDecodeSink {
    /// Creates a sink bounded by `MAX_DECOMPRESSED_BYTES`.
    #[inline]
    #[must_use]
    pub const fn new(context: &'static str) -> Self {
        Self::with_limit(MAX_DECOMPRESSED_BYTES, context)
    }

    /// Creates a sink bounded by `limit` bytes.
    #[inline]
    #[must_use]
    pub const fn with_limit(limit: usize, context: &'static str) -> Self {
        Self {
            limit,
            used: 0,
            context,
        }
    }

    /// Hard ceiling in bytes.
    #[inline]
    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    /// Bytes accounted so far.
    #[inline]
    #[must_use]
    pub const fn used(&self) -> usize {
        self.used
    }

    /// Remaining byte headroom before the limit is exceeded.
    #[inline]
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.used)
    }

    #[cold]
    #[inline(never)]
    const fn exceeded_err(&self, projected: usize) -> DecodeBudgetError {
        DecodeBudgetError::DecompressedLimitExceeded {
            context: self.context,
            projected,
            limit: self.limit,
        }
    }

    /// Fails fast without advancing `used` when `self.used + min_bytes > self.limit`.
    #[inline]
    pub fn check_lower_bound(&self, min_bytes: usize) -> Result<(), DecodeBudgetError> {
        let projected = self.used.saturating_add(min_bytes);
        if projected > self.limit {
            return Err(self.exceeded_err(projected));
        }
        Ok(())
    }

    /// Charges `bytes` to the sink before allocation/emission, failing if the total exceeds
    /// [`Self::limit`].
    #[inline]
    pub fn charge(&mut self, bytes: usize) -> Result<(), DecodeBudgetError> {
        let next = self.used.saturating_add(bytes);
        if next > self.limit {
            return Err(self.exceeded_err(next));
        }
        self.used = next;
        Ok(())
    }

    /// Charges `bytes.max(1)` so degenerate zero-length entries still consume budget.
    #[inline]
    pub fn charge_at_least_one(&mut self, bytes: usize) -> Result<(), DecodeBudgetError> {
        self.charge(bytes.max(1))
    }

    /// Decompresses one FSST-encoded value into `scratch` without allowing `scratch` or the
    /// cumulative decoded output to exceed [`Self::limit`].
    #[inline]
    pub fn decompress_fsst<'a>(
        &mut self,
        table: &FsstTable,
        src: &[u8],
        scratch: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], DecodeBudgetError> {
        let rem = self.remaining();
        let dec = table
            .decompress_bounded(src, scratch, rem)
            .map_err(|e| match e {
                FsstDecodeError::ExceedsBudget(needed) => {
                    self.exceeded_err(self.used.saturating_add(needed))
                }
                other => DecodeBudgetError::Fsst(other),
            })?;
        self.charge(dec.len().max(1))?;
        Ok(dec)
    }
}

/// Byte footprint counted for a decoded [`Value`] written to a column sink.
#[inline]
#[must_use]
pub fn value_decoded_bytes(val: &Value) -> usize {
    if matches!(val, Value::Null) {
        0
    } else if val.heap_bytes() > 0 {
        val.evolved_default_bytes().max(1)
    } else {
        8
    }
}

/// Byte buffer whose every write enforces a hard upper bound (`MAX_DECOMPRESSED_BYTES` by
/// default) **before** growing the underlying `Vec<u8>`.
#[derive(Debug)]
pub struct BoundedByteSink {
    buf: Vec<u8>,
    limit: usize,
    context: &'static str,
}

impl BoundedByteSink {
    /// Creates a byte sink bounded by `MAX_DECOMPRESSED_BYTES`, clamping `capacity_hint` to
    /// the limit so untrusted headers cannot trigger unbounded pre-allocation.
    #[must_use]
    pub fn with_capacity_hint(capacity_hint: usize, context: &'static str) -> Self {
        Self::with_capacity_and_limit(capacity_hint, MAX_DECOMPRESSED_BYTES, context)
    }

    /// Creates a byte sink with an explicit `limit` and clamped `capacity_hint`.
    #[must_use]
    pub fn with_capacity_and_limit(
        capacity_hint: usize,
        limit: usize,
        context: &'static str,
    ) -> Self {
        Self {
            buf: Vec::with_capacity(capacity_hint.min(limit)),
            limit,
            context,
        }
    }

    /// Bytes currently written.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether no bytes have been written.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[cold]
    #[inline(never)]
    const fn exceeded_err(&self) -> DecodeBudgetError {
        DecodeBudgetError::ByteSinkExceeded {
            context: self.context,
            limit: self.limit,
        }
    }

    /// Checks whether `additional` more bytes fit within the limit without mutating the buffer.
    #[inline]
    pub fn check_add(&self, additional: usize) -> Result<(), DecodeBudgetError> {
        if self.buf.len().saturating_add(additional) > self.limit {
            return Err(self.exceeded_err());
        }
        Ok(())
    }

    /// Appends one byte after checking the limit.
    #[inline]
    pub fn push(&mut self, byte: u8) -> Result<(), DecodeBudgetError> {
        self.check_add(1)?;
        self.buf.push(byte);
        Ok(())
    }

    /// Appends `slice` after checking the limit.
    #[inline]
    pub fn extend_from_slice(&mut self, slice: &[u8]) -> Result<(), DecodeBudgetError> {
        self.check_add(slice.len())?;
        self.buf.extend_from_slice(slice);
        Ok(())
    }

    /// Consumes the sink and returns the bounded bytes as a `Box<[u8]>`.
    #[must_use]
    pub fn into_boxed_slice(self) -> Box<[u8]> {
        self.buf.into_boxed_slice()
    }

    /// Consumes the sink and returns the underlying `Vec<u8>`.
    #[must_use]
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Byte buffer backed by [`rizzdb_core::AccountingBuf`] so every allocation, growth, and drop is
/// automatically accounted to a [`rizzdb_core::MemoryManager`] class while enforcing a hard upper
/// bound (`MAX_DECOMPRESSED_BYTES` by default) before growing (`ADR-0113`).
#[derive(Debug)]
pub struct BoundedAccountingByteSink {
    buf: rizzdb_core::AccountingBuf,
    limit: usize,
    context: &'static str,
}

impl BoundedAccountingByteSink {
    /// Creates an accounting byte sink bounded by `MAX_DECOMPRESSED_BYTES`.
    #[must_use]
    pub fn with_capacity_hint(
        memory: std::sync::Arc<rizzdb_core::MemoryManager>,
        class: rizzdb_core::MemoryClass,
        capacity_hint: usize,
        context: &'static str,
    ) -> Self {
        Self::with_capacity_and_limit(
            memory,
            class,
            capacity_hint,
            MAX_DECOMPRESSED_BYTES,
            context,
        )
    }

    /// Creates an accounting byte sink with an explicit `limit` and clamped `capacity_hint`.
    #[must_use]
    pub fn with_capacity_and_limit(
        memory: std::sync::Arc<rizzdb_core::MemoryManager>,
        class: rizzdb_core::MemoryClass,
        capacity_hint: usize,
        limit: usize,
        context: &'static str,
    ) -> Self {
        Self {
            buf: rizzdb_core::AccountingBuf::with_capacity(capacity_hint.min(limit), memory, class),
            limit,
            context,
        }
    }

    /// Bytes currently written.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether no bytes have been written.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Current live heap capacity accounted to the backing `MemoryManager`.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    #[cold]
    #[inline(never)]
    const fn exceeded_err(&self) -> DecodeBudgetError {
        DecodeBudgetError::ByteSinkExceeded {
            context: self.context,
            limit: self.limit,
        }
    }

    /// Checks whether `additional` more bytes fit within the limit without mutating the buffer.
    #[inline]
    pub fn check_add(&self, additional: usize) -> Result<(), DecodeBudgetError> {
        if self.buf.len().saturating_add(additional) > self.limit {
            return Err(self.exceeded_err());
        }
        Ok(())
    }

    /// Appends one byte after checking the limit.
    #[inline]
    pub fn push(&mut self, byte: u8) -> Result<(), DecodeBudgetError> {
        self.check_add(1)?;
        self.buf.push(byte);
        Ok(())
    }

    /// Appends `slice` after checking the limit.
    #[inline]
    pub fn extend_from_slice(&mut self, slice: &[u8]) -> Result<(), DecodeBudgetError> {
        self.check_add(slice.len())?;
        self.buf.extend_from_slice(slice);
        Ok(())
    }

    /// Borrows the written bytes.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.buf.as_slice()
    }

    /// Consumes the sink and returns the underlying [`rizzdb_core::AccountingBuf`].
    #[must_use]
    pub fn into_accounting_buf(self) -> rizzdb_core::AccountingBuf {
        self.buf
    }
}

/// Typed [`Column`] writer paired with a [`BoundedDecodeSink`] so every decoded value pushed into
/// the output column is checked against the byte ceiling before emission.
pub struct BoundedColumnSink<'a> {
    out: &'a mut Column,
    budget: BoundedDecodeSink,
}

impl<'a> BoundedColumnSink<'a> {
    /// Wraps `out` with a `MAX_DECOMPRESSED_BYTES` budget.
    #[inline]
    pub fn new(out: &'a mut Column, context: &'static str) -> Self {
        Self {
            out,
            budget: BoundedDecodeSink::new(context),
        }
    }

    /// Wraps `out` with an explicit byte `limit`.
    #[inline]
    pub fn with_limit(out: &'a mut Column, limit: usize, context: &'static str) -> Self {
        Self {
            out,
            budget: BoundedDecodeSink::with_limit(limit, context),
        }
    }

    /// Borrows the underlying byte budget directly.
    #[inline]
    pub fn budget(&self) -> &BoundedDecodeSink {
        &self.budget
    }

    /// Mutably borrows the underlying byte budget directly.
    #[inline]
    pub fn budget_mut(&mut self) -> &mut BoundedDecodeSink {
        &mut self.budget
    }

    /// Reserves `additional` validity slots (clamped against the byte limit).
    #[inline]
    pub fn reserve_validity(&mut self, additional: usize) {
        let (_, validity) = self.out.raw_parts_mut();
        validity.reserve(additional.min(self.budget.limit()));
    }

    /// Appends a SQL `NULL` value (zero payload bytes).
    #[inline]
    pub fn push_null(&mut self) {
        let (data, validity) = self.out.raw_parts_mut();
        validity.push(data.push_value(&Value::Null));
    }

    /// Appends a memoized shared value (e.g., a `DictText` `Arc<str>` whose decoded entry bytes
    /// were already charged to [`Self::budget`] when first decoded).
    #[inline]
    pub fn push_shared_value(&mut self, val: &Value) {
        let (data, validity) = self.out.raw_parts_mut();
        validity.push(data.push_value(val));
    }

    /// Charges `value_decoded_bytes(val)` against the budget before appending `val`.
    #[inline]
    pub fn push_owned_value(&mut self, val: &Value) -> Result<(), DecodeBudgetError> {
        self.budget.charge(value_decoded_bytes(val))?;
        let (data, validity) = self.out.raw_parts_mut();
        validity.push(data.push_value(val));
        Ok(())
    }

    /// Charges `json.as_str().len().max(1)` against the budget before appending `Value::Json(json)`.
    #[inline]
    pub fn push_json(&mut self, json: Json) -> Result<(), DecodeBudgetError> {
        self.budget.charge_at_least_one(json.as_str().len())?;
        let (data, validity) = self.out.raw_parts_mut();
        validity.push(data.push_value(&Value::Json(json)));
        Ok(())
    }

    /// Verifies column invariants in debug builds and drops the wrapper.
    #[inline]
    pub fn finish(self) {
        self.out.debug_assert_parts();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::DataType;

    #[test]
    fn decode_sink_rejects_before_exceeding_limit() {
        let mut sink = BoundedDecodeSink::with_limit(100, "test decode");
        assert_eq!(sink.limit(), 100);
        assert_eq!(sink.remaining(), 100);
        sink.check_lower_bound(100).unwrap();
        assert!(sink.check_lower_bound(101).is_err());

        sink.charge(60).unwrap();
        assert_eq!(sink.used(), 60);
        assert_eq!(sink.remaining(), 40);

        let err = sink.charge(41).unwrap_err();
        assert!(err.to_string().contains("MAX_DECOMPRESSED_BYTES"));
        assert_eq!(sink.used(), 60, "failed charge must not advance used");

        sink.charge(40).unwrap();
        assert_eq!(sink.used(), 100);
        assert_eq!(sink.remaining(), 0);
    }

    #[test]
    fn byte_sink_clamps_capacity_and_bounds_writes() {
        let mut sink = BoundedByteSink::with_capacity_and_limit(10_000_000, 16, "expanded block");
        assert!(sink.is_empty());
        sink.extend_from_slice(&[1u8; 12]).unwrap();
        assert_eq!(sink.len(), 12);
        assert!(sink.extend_from_slice(&[2u8; 5]).is_err());
        assert_eq!(sink.len(), 12, "rejected write must leave buffer intact");
        sink.push(9).unwrap();
        assert_eq!(sink.into_vec().len(), 13);
    }

    #[test]
    fn column_sink_charges_owned_values_and_allows_shared_arcs() {
        let mut col = Column::empty(DataType::Text);
        let mut sink = BoundedColumnSink::with_limit(&mut col, 10, "G12: test column");
        sink.push_owned_value(&Value::text("hello")).unwrap();
        sink.push_null();
        let err = sink.push_owned_value(&Value::text("world!")).unwrap_err();
        assert!(err.to_string().contains("MAX_DECOMPRESSED_BYTES"));
        // Shared dictionary Arc already accounted once can still be emitted without re-charging.
        let shared = Value::text("ok");
        sink.push_shared_value(&shared);
        sink.finish();
        assert_eq!(col.len(), 3);
    }

    #[test]
    fn accounting_byte_sink_tracks_capacity_and_releases_on_drop() {
        let mem = rizzdb_core::MemoryManager::new(1 << 20);
        assert_eq!(mem.used(rizzdb_core::MemoryClass::Query), 0);
        {
            let mut sink = BoundedAccountingByteSink::with_capacity_and_limit(
                std::sync::Arc::clone(&mem),
                rizzdb_core::MemoryClass::Query,
                10_000_000,
                64,
                "expanded block",
            );
            assert!(sink.capacity() <= 64);
            assert_eq!(
                mem.used(rizzdb_core::MemoryClass::Query),
                sink.capacity() as u64
            );
            sink.extend_from_slice(&[7u8; 40]).unwrap();
            assert!(sink.extend_from_slice(&[8u8; 25]).is_err());
            assert_eq!(sink.len(), 40);
            let buf = sink.into_accounting_buf();
            assert_eq!(
                mem.used(rizzdb_core::MemoryClass::Query),
                buf.capacity() as u64
            );
        }
        assert_eq!(
            mem.used(rizzdb_core::MemoryClass::Query),
            0,
            "dropping AccountingBuf must release all tracked bytes"
        );
    }
}
