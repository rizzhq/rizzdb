//! Streaming `FETCH FIRST n [ROW|ROWS] WITH TIES` over spillable sorted runs (`WithTiesIter`).

use std::cmp::Ordering;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{DataType, Result, ResultBatch, TimeZone, Value};

use crate::storage::Storage;

use super::SelectPlan;
use super::iter::{Rows, build_sorted_iter};
use super::unique_on::DistinctOnFilter;

/// Compares two sort-key values under `order` and session `tz`, treating `NULL == NULL`.
pub(super) fn cmp_order_in_tz(a: &Value, b: &Value, order: Order, tz: &TimeZone) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            let ord = a
                .sql_cmp_mixed_in_tz(b, tz)
                .ok()
                .flatten()
                .unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
    }
}

/// Whether `row`'s full `ORDER BY` key equals the retained `boundary` sort key.
pub(super) fn sort_keys_equal(
    row: &[Value],
    boundary: &[Value],
    sort: &[(usize, Order)],
    tz: &TimeZone,
) -> bool {
    boundary
        .iter()
        .zip(sort)
        .all(|(b, &(pos, order))| cmp_order_in_tz(&row[pos], b, order, tz) == Ordering::Equal)
}

/// Clones `row`'s `sort` key slots under `held`, releasing any prior boundary reservation first.
pub(super) fn capture_sort_key(
    row: &[Value],
    sort: &[(usize, Order)],
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    held.clear();
    let mut key = Vec::with_capacity(sort.len());
    let mut bytes = 24usize;
    for &(pos, _) in sort {
        let v = row[pos].clone();
        bytes = bytes.saturating_add(value_bytes(&v));
        key.push(v);
    }
    held.grow(bytes)?;
    Ok(key)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TiesState {
    InWindow,
    InTies,
    Done,
}

/// Streaming `OFFSET ... FETCH FIRST n ROWS WITH TIES` over full-width sorted rows (optionally
/// applying `DISTINCT ON` first) with O(1) memory for the boundary sort key.
pub(super) struct WithTiesIter<'a> {
    rows: crate::spill::SortedRowIter<'a>,
    distinct_on: Option<DistinctOnFilter<'a>>,
    sort: &'a [(usize, Order)],
    types: Vec<DataType>,
    visible: usize,
    skip: usize,
    left: Option<usize>,
    rc: &'a dyn rizzdb_core::ctx::Resources,
    state: TiesState,
    boundary_key: Option<Vec<Value>>,
    boundary_held: Reservation<'a>,
    pending_row: Option<Vec<Value>>,
}

impl<'a> WithTiesIter<'a> {
    pub(super) fn new(
        input: Rows<'a>,
        plan: &'a SelectPlan,
        sort_keep: Option<usize>,
        offset: usize,
        limit: Option<usize>,
        storage: &'a dyn Storage,
    ) -> Result<Self> {
        let rc = input.env.rc;
        let (rows, types) = build_sorted_iter(input, plan, sort_keep, storage)?;
        let distinct_on =
            (!plan.distinct_on.is_empty()).then(|| DistinctOnFilter::new(&plan.distinct_on, rc));
        let state = if limit == Some(0) {
            TiesState::Done
        } else {
            TiesState::InWindow
        };
        Ok(Self {
            rows,
            distinct_on,
            sort: &plan.sort,
            types,
            visible: plan.visible,
            skip: offset,
            left: limit,
            rc,
            state,
            boundary_key: None,
            boundary_held: Reservation::new(rc),
            pending_row: None,
        })
    }

    fn pull_next_row(&mut self) -> Result<Option<Vec<Value>>> {
        loop {
            if self.state == TiesState::Done {
                return Ok(None);
            }
            self.rc.check_cancel()?;
            let Some(row) = self.rows.next().transpose()? else {
                self.finish_ties();
                return Ok(None);
            };
            if let Some(filter) = &mut self.distinct_on
                && !filter.accept(&row)?
            {
                continue;
            }
            match self.state {
                TiesState::InWindow => {
                    if self.skip > 0 {
                        self.skip -= 1;
                        continue;
                    }
                    if let Some(left) = &mut self.left {
                        *left -= 1;
                        if *left == 0 {
                            self.boundary_key =
                                Some(capture_sort_key(&row, self.sort, &mut self.boundary_held)?);
                            self.state = TiesState::InTies;
                        }
                    }
                    return Ok(Some(row));
                }
                TiesState::InTies => {
                    let is_tie = self.boundary_key.as_deref().is_some_and(|bkey| {
                        sort_keys_equal(&row, bkey, self.sort, self.rc.time_zone())
                    });
                    if is_tie {
                        return Ok(Some(row));
                    }
                    self.finish_ties();
                    return Ok(None);
                }
                TiesState::Done => return Ok(None),
            }
        }
    }

    fn finish_ties(&mut self) {
        self.boundary_key = None;
        self.boundary_held.clear();
        self.state = TiesState::Done;
    }
}

impl Iterator for WithTiesIter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut out = crate::spill::MeteredBatchBuilder::new(&self.types, self.rc);
        while !out.is_full() {
            let row = match self.pending_row.take() {
                Some(r) => r,
                None => match self.pull_next_row() {
                    Ok(Some(r)) => r,
                    Ok(None) => break,
                    Err(e) => return Some(Err(e)),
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
