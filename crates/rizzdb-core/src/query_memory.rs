//! Query memory accounting for buffers built below the query layer.
//!
//! The storage and transaction layers fill whole-range buffers (key entries, rows, column
//! batches) for the statement they read for. A lower layer holds a [`ReadBudget`] on the
//! statement's resources while it fills a buffer: each [`ReadBudget::grow`] polls cancellation
//! and counts against the statement's account, and the counts return when the budget drops,
//! so the caller's own count of the finished buffer is not counted twice.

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

    /// The bytes counted against this budget.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held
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
    let heap = match v {
        Value::Text(s) => s.len() + VALUE_OVERHEAD,
        Value::Json(j) => j.as_str().len() + VALUE_OVERHEAD,
        Value::Bytes(b) => b.len() + VALUE_OVERHEAD,
        Value::Array(a) => a.byte_len() + VALUE_OVERHEAD,
        _ => 0,
    };
    std::mem::size_of::<Value>() + heap
}

/// About the heap and inline bytes of a materialized row of `values`.
#[must_use]
pub fn values_bytes(values: &[Value]) -> usize {
    std::mem::size_of::<Vec<Value>>().saturating_add(values.iter().map(value_bytes).sum::<usize>())
}

/// About the bytes of one `(RowId, Row)` entry of a row buffer.
#[must_use]
pub fn row_entry_bytes(row: &Row) -> usize {
    16usize.saturating_add(values_bytes(row.values()))
}

/// About the heap and inline bytes of `rows` rows of `cols`.
#[must_use]
pub fn columns_bytes(cols: &[Column], rows: usize) -> usize {
    let mut bytes = rows.saturating_mul(cols.len() * std::mem::size_of::<i64>() + 1);
    for col in cols {
        let heap: usize = match col.data() {
            ColumnVec::Text(v) => v.iter().map(|s| s.len() + VALUE_OVERHEAD).sum(),
            ColumnVec::Dict(d) => d.dict.iter().chain(d.extra().iter()).map(|s| s.len()).sum(),
            ColumnVec::Json(v) => v.iter().map(|j| j.as_str().len() + VALUE_OVERHEAD).sum(),
            ColumnVec::Bytes(v) => v.iter().map(|b| b.len() + VALUE_OVERHEAD).sum(),
            _ => 0,
        };
        bytes = bytes.saturating_add(heap);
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
            std::mem::size_of::<Value>() + 4 + VALUE_OVERHEAD
        );
        assert_eq!(value_bytes(&Value::Int64(1)), std::mem::size_of::<Value>());
    }
}
