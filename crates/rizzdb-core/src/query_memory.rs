//! Query memory accounting for buffers built below the query layer.
//!
//! The storage and transaction layers fill whole-range buffers (key entries, rows, column
//! batches) for the statement they read for. A lower layer holds a [`ReadBudget`] on the
//! statement's resources while it fills a buffer: each [`ReadBudget::grow`] polls cancellation
//! and counts against the statement's account, and the counts return when the budget drops,
//! so the caller's own count of the finished buffer is not counted twice.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::ctx::SharedResources;
use crate::{Batch, Column, ColumnVec, Result, Row, Value};

/// Bytes a lower layer holds for a statement while it fills a buffer, counted against the
/// statement's resources and returned on drop (module docs).
#[derive(Debug, Default)]
#[must_use]
pub struct ReadBudget {
    res: SharedResources,
    /// Bytes counted against this budget.
    held: usize,
    /// Of them, the bytes the resources counted (returned on drop).
    reserved: usize,
}

impl ReadBudget {
    /// An empty budget on `res`.
    pub fn new(res: SharedResources) -> Self {
        Self {
            res,
            held: 0,
            reserved: 0,
        }
    }

    /// Polls cancellation, then counts `bytes` against the statement's resources.
    ///
    /// # Errors
    ///
    /// `QueryCancelled` (or the statement timeout's error) when the statement was cancelled;
    /// `MemoryBudgetExceeded` when the count takes the account past its limit.
    pub fn grow(&mut self, bytes: usize) -> Result<()> {
        self.res.check_cancel()?;
        if bytes == 0 {
            return Ok(());
        }
        if self.res.is_some() {
            self.res.get().reserve(bytes)?;
            self.reserved = self.reserved.saturating_add(bytes);
        }
        self.held = self.held.saturating_add(bytes);
        Ok(())
    }

    /// Polls cancellation, then counts `bytes` only if the account has room and the budget
    /// stays within `cap` bytes in all: `Ok(false)` (nothing counted) otherwise, for a caller
    /// that can fall back to a plan that holds less.
    ///
    /// # Errors
    ///
    /// `QueryCancelled` (or the statement timeout's error) when the statement was cancelled.
    pub fn try_grow(&mut self, bytes: usize, cap: usize) -> Result<bool> {
        self.res.check_cancel()?;
        if bytes == 0 {
            return Ok(true);
        }
        if self.held.saturating_add(bytes) > cap {
            return Ok(false);
        }
        if self.res.is_some() {
            if !self.res.get().try_reserve(bytes)? {
                return Ok(false);
            }
            self.reserved = self.reserved.saturating_add(bytes);
        }
        self.held = self.held.saturating_add(bytes);
        Ok(true)
    }

    /// Releases `bytes` previously counted against this budget (clamped to [`Self::held`]),
    /// returning unused pre-reserved capacity when a chunk yields fewer surviving entries than
    /// requested.
    pub fn shrink(&mut self, bytes: usize) {
        let drop_held = bytes.min(self.held);
        self.held -= drop_held;
        if self.res.is_some() {
            let refund = drop_held.min(self.reserved);
            if refund > 0 {
                self.reserved -= refund;
                self.res.get().release(refund);
            }
        }
    }

    /// The bytes counted against this budget.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held
    }

    /// Creates a transient child budget sharing the same statement resources so callers can
    /// pre-reserve short-lived allocations (such as out-of-row `.blb` payloads read for
    /// projection or predicate evaluation) and release them automatically on drop.
    pub fn child(&self) -> Self {
        Self::new(self.res.clone())
    }
}

impl Drop for ReadBudget {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.res.get().release(self.reserved);
        }
    }
}

/// The heap bytes of one `Arc<str>` / `Arc<[u8]>` value beyond its length: the slice pointer
/// in the column (16), the `Arc` header (16) and the allocator's rounding and header (~16).
pub const VALUE_OVERHEAD: usize = 48;

/// About the heap and inline bytes of one [`Value`].
#[must_use]
pub fn value_bytes(v: &Value) -> usize {
    core::mem::size_of::<Value>().saturating_add(v.heap_bytes())
}

/// About the heap and inline bytes of a materialized row of `values`.
#[must_use]
pub fn values_bytes(values: &[Value]) -> usize {
    core::mem::size_of::<Vec<Value>>().saturating_add(values.iter().map(value_bytes).sum::<usize>())
}

/// About the bytes of one `(RowId, Row)` entry of a row buffer.
#[must_use]
pub fn row_entry_bytes(row: &Row) -> usize {
    16usize.saturating_add(values_bytes(row.values()))
}

/// About the heap and inline bytes of `rows` rows of `cols` (`ADR-0113`).
///
/// Exhaustive over every [`ColumnVec`] variant so future types cannot silently account as `0 B`.
#[must_use]
pub fn columns_bytes(cols: &[Column], rows: usize) -> usize {
    let mut bytes = 0usize;
    for col in cols {
        // For `Arc`-backed variants (`Text`, `Json`, `Bytes`, `Array`), `VALUE_OVERHEAD` already
        // includes the 16-byte column slot pointer plus `Arc` header and allocator rounding, so
        // `slot_bytes` is `0` to avoid double-counting the inline slice pointer.
        let (slot_bytes, heap): (usize, usize) = match col.data() {
            ColumnVec::Bool(_) => (core::mem::size_of::<bool>(), 0),
            ColumnVec::Int16(_) => (core::mem::size_of::<i16>(), 0),
            ColumnVec::Int32(_) => (core::mem::size_of::<i32>(), 0),
            ColumnVec::Float32(_) => (core::mem::size_of::<crate::F32>(), 0),
            ColumnVec::Int64(_) => (core::mem::size_of::<i64>(), 0),
            ColumnVec::Float64(_) => (core::mem::size_of::<crate::F64>(), 0),
            ColumnVec::Int128(_) => (core::mem::size_of::<i128>(), 0),
            ColumnVec::Interval(_) => (core::mem::size_of::<crate::Interval>(), 0),
            ColumnVec::Text(v) => (
                0,
                v.iter()
                    .map(|s| s.len().saturating_add(VALUE_OVERHEAD))
                    .sum(),
            ),
            ColumnVec::Dict(d) => (
                core::mem::size_of::<u32>(),
                d.dict.iter().chain(d.extra().iter()).map(|s| s.len()).sum(),
            ),
            ColumnVec::Json(v) => (
                0,
                v.iter()
                    .map(|j| j.as_str().len().saturating_add(VALUE_OVERHEAD))
                    .sum(),
            ),
            ColumnVec::Bytes(v) => (
                0,
                v.iter()
                    .map(|b| b.len().saturating_add(VALUE_OVERHEAD))
                    .sum(),
            ),
            ColumnVec::Array(v) => (
                0,
                v.iter()
                    .map(|a| a.byte_len().saturating_add(VALUE_OVERHEAD))
                    .sum(),
            ),
        };
        // Per-row slot + 1-byte validity flag, plus variable-length heap payloads.
        let fixed = rows.saturating_mul(slot_bytes.saturating_add(1));
        bytes = bytes.saturating_add(fixed).saturating_add(heap);
    }
    bytes
}

/// About the bytes of a fetched [`Batch`] (columns and row-id vector).
#[must_use]
pub fn batch_bytes(batch: &Batch) -> usize {
    columns_bytes(&batch.columns, batch.len()).saturating_add(batch.len().saturating_mul(8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_without_resources_only_polls_cancellation() {
        let mut b = ReadBudget::default();
        b.grow(100).unwrap();
        assert_eq!(b.held(), 100);
        assert!(!b.try_grow(50, 120).unwrap());
        assert!(b.try_grow(20, 120).unwrap());
        assert_eq!(b.held(), 120);
    }

    #[test]
    fn value_estimates_count_heap_payloads() {
        let text = Value::Text("abcd".into());
        assert_eq!(
            value_bytes(&text),
            core::mem::size_of::<Value>() + 4 + VALUE_OVERHEAD
        );
        assert_eq!(value_bytes(&Value::Int64(1)), core::mem::size_of::<Value>());
        let arr = crate::ArrayVal::from_1d(
            crate::types::ArrayElemType::Int64,
            &[Value::Int64(1), Value::Int64(2)],
        )
        .unwrap();
        assert_eq!(
            value_bytes(&Value::Array(arr.clone())),
            core::mem::size_of::<Value>() + arr.byte_len() + VALUE_OVERHEAD
        );
    }

    #[test]
    fn columns_bytes_meters_array_and_int128_and_all_variants() {
        let mut array_col =
            Column::empty(crate::DataType::Array(crate::types::ArrayElemType::Text));
        let big_elem = Value::text(&"a".repeat(2048));
        let arr = crate::ArrayVal::from_1d(
            crate::types::ArrayElemType::Text,
            &[big_elem.clone(), big_elem],
        )
        .unwrap();
        let arr_len = arr.byte_len();
        array_col.push(&Value::Array(arr.clone()));
        array_col.push(&Value::Array(arr));

        let arr_bytes = columns_bytes(&[array_col], 2);
        let expected_arr = 2 + 2 * (arr_len + VALUE_OVERHEAD);
        assert_eq!(arr_bytes, expected_arr);
        assert!(
            arr_bytes > 8192,
            "Array payload must be metered: {arr_bytes}"
        );

        let mut i128_col = Column::empty(crate::DataType::Decimal {
            precision: 30,
            scale: 2,
        });
        let dec = Value::Decimal(crate::Decimal::new(123_456, 2).unwrap());
        i128_col.push(&dec);
        i128_col.push(&dec);
        assert_eq!(
            columns_bytes(&[i128_col], 2),
            2 * (core::mem::size_of::<i128>() + 1)
        );
    }
}
