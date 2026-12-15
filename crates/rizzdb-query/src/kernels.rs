//! The column kernels, shared with the new engine (`rizzdb_exec::kernels`), and the old
//! engine's entries to them, which poll its thread-local cancellation.

pub(crate) use rizzdb_exec::kernels::*;

use rizzdb_core::{Batch, Result};

/// [`rizzdb_exec::kernels::select`], then the statement's cancellation.
pub(crate) fn select(
    filter: Option<&rizzdb_core::ast::BoundExpr>,
    batch: &Batch,
    layout: &Layout<'_>,
) -> Result<Vec<usize>> {
    let out = rizzdb_exec::kernels::select(filter, batch, layout)?;
    crate::budget::check_cancel()?;
    Ok(out)
}
