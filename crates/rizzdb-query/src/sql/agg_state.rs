//! Grouped and streaming aggregate expression execution (`ADR-0062`); the aggregate states
//! are `rizzdb_exec::agg`'s.

use crate::ResultSet;
use crate::reader::Reader;
use rizzdb_core::Result;

pub(crate) use rizzdb_exec::agg::AggState as ExprAggState;

/// The statement's memory budget, which the old engine's aggregates charge.
pub(crate) struct Budget;

impl rizzdb_exec::agg::Charge for Budget {
    fn metered(&self) -> bool {
        crate::budget::metered()
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        crate::budget::charge_checked(bytes)
    }
}

pub(crate) fn exec_agg_with_exprs(
    reader: &impl Reader,
    bound: &rizzdb_sql::BoundSelect,
) -> Result<ResultSet> {
    if let Some(rs) = super::vec_agg::exec_aggregate_native(reader, bound)? {
        return Ok(rs);
    }
    if let Some(rs) = super::vec_agg::exec_aggregate(reader, bound)? {
        return Ok(rs);
    }
    super::subquery::bound_exec::exec_bound_with(reader, bound)
}
