//! Query memory accounting for buffers built below the query layer.
//!
//! The storage and transaction layers fill whole-range buffers (key entries, rows, column
//! batches) for the query that is running on the current thread. They cannot name the query
//! layer's memory pool without a crate cycle, so the query layer installs a process-wide set of
//! [`QueryMemoryHooks`] that charge the pool of the query metered on the calling thread (a
//! no-op when no query is metered there). A lower layer holds a [`ReadBudget`] while it fills a
//! buffer: each [`ReadBudget::grow`] polls cooperative cancellation and charges the pool, and
//! the charges return when the budget drops, so the caller's own charge of the finished buffer
//! is not counted twice.

use std::sync::OnceLock;

use crate::{Batch, Column, ColumnVec, Result, Row, Value};

/// The query layer's pool operations (module docs). Each acts on the pool of the query metered
/// on the calling thread and does nothing without one.
#[derive(Clone, Copy, Debug)]
pub struct QueryMemoryHooks {
    /// Charges `bytes` and checks the pool: `MemoryBudgetExceeded` when the query's charges
    /// take the pool past its limit. Returns the bytes taken from the shared pool (to refund).
    pub reserve: fn(usize) -> Result<usize>,
    /// Charges `bytes` only if the pool has room for them, without failing the query when it
    /// has not (`None`). Returns the bytes taken from the shared pool (to refund).
    pub try_reserve: fn(usize) -> Option<usize>,
    /// Refunds `bytes` taken from the shared pool by `reserve` or `try_reserve`.
    pub release: fn(usize),
}

static HOOKS: OnceLock<QueryMemoryHooks> = OnceLock::new();

/// Installs the query layer's pool operations; later calls keep the first set.
#[doc(hidden)]
pub fn install_query_memory_hooks(hooks: QueryMemoryHooks) {
    let _ = HOOKS.set(hooks);
}

/// Bytes a lower layer holds for the running query while it fills a buffer, charged to the
/// query's pool and refunded on drop (module docs).
#[derive(Debug, Default)]
#[must_use]
pub struct ReadBudget {
    /// Bytes counted against this budget.
    held: usize,
    /// Of them, the bytes taken from the shared pool (refunded on drop).
    pooled: usize,
}

impl ReadBudget {
    /// An empty budget.
    pub fn new() -> Self {
        Self::default()
    }

    /// Polls cancellation, then charges `bytes` to the running query's pool.
    ///
    /// # Errors
    ///
    /// `QueryCancelled` (or the statement timeout's error) when the query was cancelled;
    /// `MemoryBudgetExceeded` when the charge takes the pool past its limit.
    pub fn grow(&mut self, bytes: usize) -> Result<()> {
        crate::check_query_cancel()?;
        if bytes == 0 {
            return Ok(());
        }
        if let Some(h) = HOOKS.get() {
            self.pooled = self.pooled.saturating_add((h.reserve)(bytes)?);
        }
        self.held = self.held.saturating_add(bytes);
        Ok(())
    }

    /// Polls cancellation, then charges `bytes` only if the pool has room and the budget stays
    /// within `cap` bytes in all: `Ok(false)` (nothing charged) otherwise, for a caller that
    /// can fall back to a plan that holds less.
    ///
    /// # Errors
    ///
    /// `QueryCancelled` (or the statement timeout's error) when the query was cancelled.
    pub fn try_grow(&mut self, bytes: usize, cap: usize) -> Result<bool> {
        crate::check_query_cancel()?;
        if bytes == 0 {
            return Ok(true);
        }
        if self.held.saturating_add(bytes) > cap {
            return Ok(false);
        }
        if let Some(h) = HOOKS.get() {
            let Some(pooled) = (h.try_reserve)(bytes) else {
                return Ok(false);
            };
            self.pooled = self.pooled.saturating_add(pooled);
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
        if self.pooled > 0
            && let Some(h) = HOOKS.get()
        {
            (h.release)(self.pooled);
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
    fn a_budget_without_hooks_only_polls_cancellation() {
        let mut b = ReadBudget::new();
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
