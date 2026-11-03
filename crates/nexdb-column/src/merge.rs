//! Merge-on-read of a segment with changed rows by `RowId` (ADR 0007; Phase 7b spec, "Merge
//! scan"), shared by the delta log ([`crate::DeltaRoot`]) and the oracle
//! ([`crate::oracle::DeltaStore`]) (Phase 11 spec, "Delta log", reads).

use std::collections::BTreeMap;

use nexdb_core::{Batch, Column, RowId, Value, ValueRange};

use crate::segment::Segment;

/// A transaction's own writes, projected (`None` removes the row); they win over every
/// committed version.
pub type Overlay = BTreeMap<RowId, Option<Vec<Value>>>;

/// What a merge scan did (for run-wide test statistics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Segment blocks skipped by zone maps.
    pub pruned_blocks: usize,
    /// Rows answered from the delta store.
    pub delta_rows: usize,
    /// Segment rows hidden by a delta tombstone.
    pub hidden_by_tombstone: usize,
}

/// Where committed versions keep their values: a slot names one version's values.
pub(crate) trait Stored {
    /// One version's values.
    type Slot: Copy;
    /// Whether column `c` of `slot` passes `range`.
    fn matches(&self, slot: Self::Slot, c: usize, range: &ValueRange) -> bool;
    /// Appends column `c` of `slot` to `out` (from [`Segment::empty_column`]).
    fn push(&self, slot: Self::Slot, c: usize, out: &mut Column);
}

/// Where an extra row's values come from.
#[derive(Clone, Copy)]
enum Source<'a, S> {
    Stored(S),
    Own(&'a [Value]),
}

/// A changed row's newest version (`None`: deleted) and its segment insertion point.
type Change<'a, S> = (Option<Source<'a, S>>, usize);

/// Merges `segment` (built at `T0`) with the rows whose newest committed version in
/// `(T0, ts]` is not the segment's (`changed`: ascending `RowId`, `None` for a tombstone) and
/// a transaction's `overlay`. Outputs the projection positions `columns`, in that order, for
/// the rows that pass `filter` (`(position in the projection, range)`): a row's newest version
/// wins (overlay, then `changed`, then segment). Segment rows are decoded block by block into
/// typed columns; zone maps prune segment blocks only. Result in `RowId` order.
pub(crate) fn merge_segment<S: Stored>(
    segment: &Segment,
    store: &S,
    changed: Vec<(RowId, Option<S::Slot>)>,
    columns: &[usize],
    filter: Option<(usize, &ValueRange)>,
    overlay: &Overlay,
) -> (Batch, ScanStats) {
    let mut stats = ScanStats::default();
    let keep = |source: &Source<'_, S::Slot>| {
        filter.is_none_or(|(c, range)| match source {
            Source::Stored(s) => store.matches(*s, c, range),
            Source::Own(values) => range.matches(&values[c]),
        })
    };
    // Each changed row with the segment position it sorts in at and whether the segment
    // holds it.
    let held = |id: RowId, p: usize| p < segment.len() && segment.row_id(p) == id;
    let mut from = 0;
    let mut changed: Vec<(RowId, Change<'_, S::Slot>)> = changed
        .into_iter()
        .map(|(id, slot)| {
            from = segment.insertion_point(id, from);
            // Statistics count committed versions only, before the overlay.
            stats.delta_rows += usize::from(slot.is_some());
            stats.hidden_by_tombstone += usize::from(slot.is_none() && held(id, from));
            (id, (slot.map(Source::Stored), from))
        })
        .collect();
    if !overlay.is_empty() {
        // The transaction's own writes win.
        let mut merged: BTreeMap<RowId, Change<'_, S::Slot>> = changed.into_iter().collect();
        for (id, v) in overlay {
            let source = v.as_deref().map(Source::Own);
            merged.insert(*id, (source, segment.insertion_point(*id, 0)));
        }
        changed = merged.into_iter().collect();
    }
    // Segment positions they hide, ascending.
    let hidden: Vec<usize> = changed
        .iter()
        .filter(|(id, (_, p))| held(*id, *p))
        .map(|(_, (_, p))| *p)
        .collect();
    // Rows to add, each with the segment position it sorts in before, ascending.
    let extras: Vec<(usize, RowId, Source<'_, S::Slot>)> = changed
        .iter()
        .filter_map(|(id, (v, p))| v.filter(|v| keep(v)).map(|v| (*p, *id, v)))
        .collect();
    let push_extra = |out: &mut [Column], source: Source<'_, S::Slot>| {
        for (col, c) in out.iter_mut().zip(columns) {
            match source {
                Source::Stored(s) => store.push(s, *c, col),
                Source::Own(values) => col.push(&values[*c]),
            }
        }
    };
    let prepared = filter.map(|(c, range)| segment.prepare_filter(c, range));
    let capacity = segment.len() + extras.len();
    let mut out: Vec<Column> = columns
        .iter()
        .map(|c| segment.empty_column(*c, capacity))
        .collect();
    let mut row_ids = Vec::with_capacity(capacity);
    let mut hidden = hidden.into_iter().peekable();
    let mut extras = extras.into_iter().peekable();
    let mut keep_rows = Vec::new();
    for b in 0..segment.block_count() {
        let block = segment.block(b);
        keep_rows.clear();
        keep_rows.resize(block.len(), true);
        while let Some(p) = hidden.next_if(|p| *p < block.end) {
            keep_rows[p - block.start] = false;
        }
        if let (Some((c, range)), Some(prepared)) = (filter, &prepared) {
            let z = segment.zone(b, c);
            let may = match (&z.min, &z.max) {
                (Some(min), Some(max)) => range.may_match(min, max),
                _ => false,
            };
            if may {
                segment.filter_block(prepared, b, &mut keep_rows);
            } else {
                stats.pruned_blocks += 1;
                keep_rows.fill(false);
            }
        }
        // Decode the block in parts, adding each extra row where it sorts in.
        let mut from = 0;
        loop {
            let next = extras.next_if(|(p, _, _)| *p < block.end);
            let to = next.map_or(block.len(), |(p, _, _)| p - block.start);
            for (col, c) in out.iter_mut().zip(columns) {
                segment.decode_part(*c, b, &keep_rows, from..to, col);
            }
            row_ids.extend(
                (from..to)
                    .filter(|j| keep_rows[*j])
                    .map(|j| segment.row_id(block.start + j)),
            );
            from = to;
            let Some((_, id, source)) = next else { break };
            push_extra(&mut out, source);
            row_ids.push(id);
        }
    }
    // Rows after the last segment row.
    for (_, id, source) in extras {
        push_extra(&mut out, source);
        row_ids.push(id);
    }
    (
        Batch {
            row_ids,
            columns: out,
        },
        stats,
    )
}
