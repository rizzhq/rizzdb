//! The keep-sets a prune captures from the authority.

use std::collections::BTreeMap;

use nexdb_core::{Result, RowId, Timestamp};

use crate::authority::RetainedValues;
use crate::table::Gc;

use super::IndexShared;

/// What a prune knows about the dirty rows of a batch, by `RowId.sequence`: the values among
/// a row's retained versions at the horizon, its latest value, and whether its only retained
/// version is the one visible at the horizon (`settled`, Phase 7c spec "Dirty set"). A row
/// the authority no longer holds (reclaimed) has no entry; a row whose retained chain was too
/// long to walk in one hold is `None` and is left as it is (bits and dirty entry kept).
pub(crate) type RowKeeps = BTreeMap<u64, Option<RetainedValues>>;

/// The keep-sets of a prefix of a batch of dirty rows, captured under one authority hold.
pub(crate) struct Keeps {
    /// `C`: the authority's `applied_through` the keep-sets reflect.
    pub captured: Timestamp,
    /// The authority's prune point at the capture.
    pub pruned_at: Timestamp,
    /// The length of the examined prefix of the batch (at least 1).
    pub examined: usize,
    /// Per examined row.
    pub rows: RowKeeps,
}

/// The keep-sets of a prefix of `batch` at `horizon` (`Gc::retained_values`, at most `max`
/// retained versions walked in one hold).
pub(crate) fn row_keeps_bounded(
    authority: &dyn Gc,
    shared: &IndexShared,
    p: usize,
    horizon: Timestamp,
    batch: &[u64],
    max: usize,
) -> Result<Keeps> {
    let ids: Vec<RowId> = batch.iter().map(|seq| RowId::new(*seq)).collect();
    let position = &shared.positions[p];
    let retained =
        authority.retained_values(horizon, position.column, &shared.defaults[p], &ids, max)?;
    // Phase 24b (M5): a banded position keeps the bands of the retained values, its codes.
    let to_codes = |keep: RetainedValues| match &position.bands {
        None => keep,
        Some(b) => RetainedValues {
            values: keep.values.iter().map(|v| b.band_value(v)).collect(),
            latest: keep.latest.as_ref().map(|v| b.band_value(v)),
            settled: keep.settled,
        },
    };
    Ok(Keeps {
        captured: retained.applied_through,
        pruned_at: retained.pruned_at,
        examined: retained.examined,
        rows: retained
            .rows
            .into_iter()
            .map(|(id, keep)| (id.sequence, keep.map(to_codes)))
            .collect(),
    })
}
