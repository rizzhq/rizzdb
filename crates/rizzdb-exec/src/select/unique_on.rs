//! Streaming `SELECT DISTINCT ON (...)` deduplication over spillable sorted runs (`UniqueOnIter`).

use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{DataType, Result, ResultBatch, Value};

use crate::storage::Storage;

use super::SelectPlan;
use super::iter::{Rows, build_sorted_iter};

/// Stateful O(1)-memory `DISTINCT ON` group filter shared by [`UniqueOnIter`] and `WithTiesIter`.
pub(super) struct DistinctOnFilter<'a> {
    distinct_on: &'a [usize],
    prev_key: Option<Vec<Value>>,
    prev_held: Reservation<'a>,
}

impl<'a> DistinctOnFilter<'a> {
    pub(super) fn new(distinct_on: &'a [usize], rc: &'a dyn rizzdb_core::ctx::Resources) -> Self {
        Self {
            distinct_on,
            prev_key: None,
            prev_held: Reservation::new(rc),
        }
    }

    /// Returns `true` if `row` starts a new `DISTINCT ON` group (and records its key under `prev_held`).
    pub(super) fn accept(&mut self, row: &[Value]) -> Result<bool> {
        if let Some(prev) = &self.prev_key
            && prev.iter().zip(self.distinct_on).all(|(p, &pos)| {
                rizzdb_core::SqlSetKey::eq_slice(
                    std::slice::from_ref(p),
                    std::slice::from_ref(&row[pos]),
                )
            })
        {
            return Ok(false);
        }
        // Release the previous key's reservation before charging the next key so peak overhead
        // stays strictly 1 key tuple.
        self.prev_key = None;
        self.prev_held.clear();
        let mut key = Vec::with_capacity(self.distinct_on.len());
        let mut bytes = 24usize;
        for &pos in self.distinct_on {
            let v = row[pos].clone();
            bytes = bytes.saturating_add(value_bytes(&v));
            key.push(v);
        }
        self.prev_held.grow(bytes)?;
        self.prev_key = Some(key);
        Ok(true)
    }
}

/// Emits the first row of each `DISTINCT ON` group from a sorted stream (`IS NOT DISTINCT FROM`
/// equality across `distinct_on` output slots) with O(1) extra memory bounded by a single key
/// tuple `Reservation`.
pub(super) struct UniqueOnIter<'a> {
    rows: crate::spill::SortedRowIter<'a>,
    types: Vec<DataType>,
    visible: usize,
    rc: &'a dyn rizzdb_core::ctx::Resources,
    filter: DistinctOnFilter<'a>,
    pending_row: Option<Vec<Value>>,
}

impl<'a> UniqueOnIter<'a> {
    pub(super) fn new(
        input: Rows<'a>,
        plan: &'a SelectPlan,
        keep: Option<usize>,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let rc = input.env.rc;
        let (rows, types) = build_sorted_iter(input, plan, keep, storage)?;
        Ok(Self {
            rows,
            types,
            visible: plan.visible,
            rc,
            filter: DistinctOnFilter::new(&plan.distinct_on, rc),
            pending_row: None,
        })
    }
}

impl Iterator for UniqueOnIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut out = crate::spill::MeteredBatchBuilder::new(&self.types, self.rc);
        while !out.is_full() {
            let row = match self.pending_row.take() {
                Some(r) => r,
                None => match loop {
                    if let Err(e) = self.rc.check_cancel() {
                        return Some(Err(e));
                    }
                    let r = match self.rows.next() {
                        Some(Ok(r)) => r,
                        Some(Err(e)) => return Some(Err(e)),
                        None => break None,
                    };
                    match self.filter.accept(&r) {
                        Ok(true) => break Some(r),
                        Ok(false) => continue,
                        Err(e) => return Some(Err(e)),
                    }
                } {
                    Some(r) => r,
                    None => break,
                },
            };
            let visible_row = &row[..self.visible];
            let payload_bytes: usize = visible_row.iter().map(value_bytes).sum();
            match out.try_reserve(payload_bytes) {
                Ok(true) => {}
                Ok(false) => {
                    self.pending_row = Some(row);
                    break;
                }
                Err(e) => return Some(Err(e)),
            }
            if let Err(e) = out.push_row(visible_row) {
                return Some(Err(e));
            }
        }
        out.finish().map(Ok)
    }
}
