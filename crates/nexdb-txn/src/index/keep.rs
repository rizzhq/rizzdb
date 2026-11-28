//! The keep-sets a prune captures from the authority.

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{BitmapColumn, RowId, Timestamp, Value};

#[cfg(doc)]
use crate::table::Gc;

/// The values one column takes among a row's retained versions at a horizon (an index
/// keep-set, [`crate::Gc::retained_values`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedValues {
    /// The distinct values of the column among the retained versions that are rows.
    pub values: BTreeSet<Value>,
    /// The column's value in the latest version (`None`: a tombstone).
    pub latest: Option<Value>,
    /// The only retained version is the one visible at the horizon.
    pub settled: bool,
}

/// What [`crate::Gc::retained_values`] found for a prefix of the requested rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedBatch {
    /// The `applied_through` the values reflect.
    pub applied_through: Timestamp,
    /// The authority's prune point at the capture (its coverage lower bound): chains may be
    /// shortened up to it, so the values are never interpreted below it (Phase 11 spec,
    /// "Per-row prune at `H`").
    pub pruned_at: Timestamp,
    /// The length of the examined prefix of the requested rows (at least 1 if any were
    /// requested); the caller continues after it.
    pub examined: usize,
    /// Per examined row the authority still holds: its values, or `None` if its retained chain
    /// was too long to walk in the hold.
    pub rows: Vec<(RowId, Option<RetainedValues>)>,
}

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

/// The keep-sets of the prefix of a batch that [`Gc::retained_values`] examined, `retained`,
/// mapped to `position`'s codes. Phase 29c (B5): the caller reads `retained` itself
/// (formerly `row_keeps_bounded`, which took the authority).
pub(crate) fn keeps_of(retained: RetainedBatch, position: &BitmapColumn) -> Keeps {
    // Phase 24b (M5): a banded position keeps the bands of the retained values, its codes.
    let to_codes = |keep: RetainedValues| match &position.bands {
        None => keep,
        Some(b) => RetainedValues {
            values: keep.values.iter().map(|v| b.band_value(v)).collect(),
            latest: keep.latest.as_ref().map(|v| b.band_value(v)),
            settled: keep.settled,
        },
    };
    Keeps {
        captured: retained.applied_through,
        pruned_at: retained.pruned_at,
        examined: retained.examined,
        rows: retained
            .rows
            .into_iter()
            .map(|(id, keep)| (id.sequence, keep.map(to_codes)))
            .collect(),
    }
}
