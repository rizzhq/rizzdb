//! The delta store and merge-on-read by `RowId` (ADR 0007; Phase 4 spec, "Delta store and
//! merge", "Delta retention").

use std::collections::{BTreeMap, VecDeque};

use nexdb_core::{Batch, Column, ColumnVec, DataType, Dict, RowId, Timestamp, Value, ValueRange};

use crate::segment::Segment;

/// A transaction's own writes, projected (`None` removes the row); they win over every
/// committed version.
pub type Overlay = BTreeMap<RowId, Option<Vec<Value>>>;

/// One projected version: commit timestamp and values (`None` is a delete).
pub type DeltaVersion = (Timestamp, Option<Vec<Value>>);

/// One delta version: commit timestamp and the slot of its values in the typed columns
/// (`None` is a delete).
type Version = (Timestamp, Option<u32>);

/// Projected versions committed after a segment's `T0`, per row, ascending timestamp, with
/// their values in typed columns (Phase 7c spec, "Columnar delta store"). Text columns are
/// dictionary codes over the segment's dictionary, so merges copy codes.
#[derive(Clone, Debug)]
pub struct DeltaStore {
    versions: BTreeMap<RowId, VecDeque<Version>>,
    /// One typed column per projection column; slot `k` of each holds one version's values.
    values: Vec<Column>,
    /// Slots no version refers to any more.
    dead: usize,
    /// `(ts, row)` of every version applied to a non-empty chain, in commit order: the only
    /// rows whose chains can lose a version (Phase 10 spec, "Incremental representation
    /// prunes"). Entries of rows dropped since are skipped.
    shadowed: VecDeque<(Timestamp, RowId)>,
}

/// What one [`DeltaStore::prune_step`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneProgress {
    /// Work items: change-list entries visited plus versions removed beyond one per entry.
    pub work: usize,
    /// Entries at or below the horizon remain.
    pub more: bool,
}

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

/// An empty column of the same type, sharing a `Dict`'s dictionary.
fn empty_like(col: &Column) -> Column {
    match &col.data {
        ColumnVec::Dict(d) => Column {
            data: ColumnVec::Dict(Dict::new(d.dict.clone())),
            validity: Vec::new(),
        },
        ColumnVec::Int64(_) => Column::empty(DataType::Int64),
        ColumnVec::Float64(_) => Column::empty(DataType::Float64),
        ColumnVec::Bool(_) => Column::empty(DataType::Bool),
        ColumnVec::Text(_) => Column::empty(DataType::Text),
        ColumnVec::Json(_) => Column::empty(DataType::Json),
    }
}

/// Where an extra row's values come from.
#[derive(Clone, Copy)]
enum Source<'a> {
    Slot(u32),
    Own(&'a [Value]),
}

impl DeltaStore {
    /// An empty delta store for columns of these types (text over an empty dictionary).
    pub fn new(types: &[DataType]) -> Self {
        let values = types
            .iter()
            .map(|t| match t {
                DataType::Text => Column {
                    data: ColumnVec::Dict(Dict::new(Vec::new().into())),
                    validity: Vec::new(),
                },
                t => Column::empty(*t),
            })
            .collect();
        Self {
            versions: BTreeMap::new(),
            values,
            dead: 0,
            shadowed: VecDeque::new(),
        }
    }

    /// An empty delta store whose text columns share `segment`'s dictionaries.
    pub fn for_segment(segment: &Segment) -> Self {
        Self {
            versions: BTreeMap::new(),
            values: (0..segment.types().len())
                .map(|c| segment.empty_column(c, 0))
                .collect(),
            dead: 0,
            shadowed: VecDeque::new(),
        }
    }

    /// Records a projected after-image (`None` for a delete) committed at `ts`.
    ///
    /// # Panics
    ///
    /// Panics if a value does not fit its column, or the slot space (`u32`) is exhausted.
    pub fn apply(&mut self, id: RowId, ts: Timestamp, values: Option<&[Value]>) {
        let slot = values.map(|values| {
            let slot = u32::try_from(self.slots()).expect("delta slots fit in u32");
            for (col, v) in self.values.iter_mut().zip(values) {
                col.push(v);
            }
            slot
        });
        let chain = self.versions.entry(id).or_default();
        debug_assert!(
            chain.back().is_none_or(|(last, _)| *last < ts),
            "delta versions ascend"
        );
        if !chain.is_empty() {
            self.shadowed.push_back((ts, id));
        }
        chain.push_back((ts, slot));
    }

    fn slots(&self) -> usize {
        self.values.first().map_or(0, Column::len)
    }

    /// Number of rows with delta versions.
    pub fn rows(&self) -> usize {
        self.versions.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.versions.is_empty()
    }

    /// The values of a version slot (tests, compaction).
    fn slot_values(&self, slot: u32) -> Vec<Value> {
        self.values.iter().map(|c| c.get(slot as usize)).collect()
    }

    /// Every version with its values, per row (tests and compaction).
    pub fn versions(&self) -> impl Iterator<Item = (RowId, Vec<DeltaVersion>)> + '_ {
        self.versions.iter().map(|(id, chain)| {
            let chain = chain
                .iter()
                .map(|(ts, slot)| (*ts, slot.map(|s| self.slot_values(s))))
                .collect();
            (*id, chain)
        })
    }

    /// Drops versions shadowed by a newer version at or below `horizon`. The newest version
    /// visible at the horizon, tombstones included, is kept: it hides the segment value.
    /// Compacts the typed columns when dead slots exceed `max(1024, live)`.
    pub fn prune(&mut self, horizon: Timestamp) {
        for chain in self.versions.values_mut() {
            if let Some(i) = chain.iter().rposition(|(ts, _)| *ts <= horizon) {
                self.dead += chain.drain(..i).filter(|(_, slot)| slot.is_some()).count();
            }
        }
        self.compact_slots();
    }

    /// One incremental prune step at `horizon` (Phase 10 spec): visits change-list entries at
    /// or below `horizon` and trims each row's chain to the newest version at or below it and
    /// later ones (the rule of [`DeltaStore::prune`]), removing at most `max` versions; an
    /// entry costs the versions it removed, at least 1. A row not finished keeps its entry.
    /// Entries above the horizon are carried over. Slot compaction is separate
    /// ([`DeltaStore::compact_slots`]). Steps until `more` is false equal `prune(horizon)`
    /// without its slot compaction.
    pub fn prune_step(&mut self, horizon: Timestamp, max: usize) -> PruneProgress {
        let max = max.max(1);
        let mut work = 0;
        while work < max {
            let Some(&(ts, id)) = self.shadowed.front() else {
                break;
            };
            if ts > horizon {
                break;
            }
            let (removed, left) = match self.versions.get_mut(&id) {
                Some(chain) => {
                    // Versions before the one visible at the horizon (binary search).
                    let reclaimable = chain
                        .partition_point(|(vts, _)| *vts <= horizon)
                        .saturating_sub(1);
                    let n = reclaimable.min(max - work);
                    self.dead += chain.drain(..n).filter(|(_, slot)| slot.is_some()).count();
                    (n, n < reclaimable)
                }
                None => (0, false),
            };
            work += removed.max(1);
            if left {
                break;
            }
            self.shadowed.pop_front();
        }
        let more = self.shadowed.front().is_some_and(|(ts, _)| *ts <= horizon);
        PruneProgress { work, more }
    }

    /// Rewrites the typed columns without dead slots when they exceed `max(1024, live)`;
    /// returns the slots copied (exempt work in Phase 10, replaced by a chunked log in
    /// Phase 11).
    pub fn compact_slots(&mut self) -> usize {
        let live = self.slots() - self.dead;
        if self.dead <= live.max(1024) {
            return 0;
        }
        let mut values: Vec<Column> = self.values.iter().map(empty_like).collect();
        for chain in self.versions.values_mut() {
            for (_, slot) in chain.iter_mut() {
                if let Some(s) = slot {
                    let next = u32::try_from(values[0].len()).expect("fits");
                    for (out, col) in values.iter_mut().zip(&self.values) {
                        out.push_from(col, *s as usize);
                    }
                    *s = next;
                }
            }
        }
        self.values = values;
        self.dead = 0;
        live
    }

    /// Number of versions held (tests, exempt-work units of compaction).
    pub fn version_count(&self) -> usize {
        self.versions.values().map(VecDeque::len).sum()
    }

    /// The versions committed after `t0`, re-encoded for `segment` (compaction keeps these for
    /// a segment built at `t0`).
    pub fn after(&self, t0: Timestamp, segment: &Segment) -> Self {
        let mut out = Self::for_segment(segment);
        for (id, chain) in &self.versions {
            for (ts, slot) in chain.iter().filter(|(ts, _)| *ts > t0) {
                let values = slot.map(|s| self.slot_values(s));
                out.apply(*id, *ts, values.as_deref());
            }
        }
        out
    }

    /// The newest version of `id` in `(t0, ts]`: `Some(slot)` (or `Some(None)` for a delete).
    fn visible(&self, id: RowId, t0: Timestamp, ts: Timestamp) -> Option<Option<u32>> {
        self.versions
            .get(&id)?
            .iter()
            .rev()
            .find(|(vts, _)| *vts > t0 && *vts <= ts)
            .map(|(_, slot)| *slot)
    }

    /// Fetches projection positions `columns` of rows `ids` (ascending, each visible at `ts`)
    /// from the delta or `segment` (Phase 7c spec, "Columnar delta store"); `None` if a row is
    /// in neither (the caller then reads the row store).
    pub fn fetch(
        &self,
        segment: &Segment,
        ts: Timestamp,
        ids: &[RowId],
        columns: &[usize],
    ) -> Option<Batch> {
        let t0 = segment.t0();
        let mut out: Vec<Column> = columns
            .iter()
            .map(|c| segment.empty_column(*c, ids.len()))
            .collect();
        let mut from = 0;
        for id in ids {
            match self.visible(*id, t0, ts) {
                Some(Some(slot)) => {
                    for (col, c) in out.iter_mut().zip(columns) {
                        col.push_from(&self.values[*c], slot as usize);
                    }
                }
                Some(None) => return None,
                None => {
                    from = segment.insertion_point(*id, from);
                    if from == segment.len() || segment.row_id(from) != *id {
                        return None;
                    }
                    for (col, c) in out.iter_mut().zip(columns) {
                        segment.copy_slot(*c, from, col);
                    }
                }
            }
        }
        Some(Batch {
            row_ids: ids.to_vec(),
            columns: out,
        })
    }

    /// Merges `segment` (built at `T0`) with this delta and a transaction's `overlay` at
    /// snapshot `ts` (Phase 7b spec, "Merge scan"). Outputs the projection positions `columns`,
    /// in that order, for the rows that pass `filter` (`(position in the projection, range)`):
    /// a row's newest version wins (overlay, then delta in `(T0, ts]`, then segment). Segment
    /// rows are decoded block by block into typed columns, delta rows copied from typed
    /// columns; zone maps prune segment blocks only. Result in `RowId` order.
    pub fn merge_scan(
        &self,
        segment: &Segment,
        ts: Timestamp,
        columns: &[usize],
        filter: Option<(usize, &ValueRange)>,
        overlay: &Overlay,
    ) -> (Batch, ScanStats) {
        let t0 = segment.t0();
        let mut stats = ScanStats::default();
        let keep = |source: &Source<'_>| {
            filter.is_none_or(|(c, range)| match source {
                Source::Slot(s) => range.matches(&self.values[c].get(*s as usize)),
                Source::Own(values) => range.matches(&values[c]),
            })
        };
        // Rows whose newest version in (T0, ts] lives in the delta, in RowId order, each with
        // the segment position it sorts in at and whether the segment holds it.
        let held = |id: RowId, p: usize| p < segment.len() && segment.row_id(p) == id;
        let mut changed: Vec<(RowId, Option<Source<'_>>, usize)> = Vec::new();
        let mut from = 0;
        for (id, chain) in &self.versions {
            if let Some((_, slot)) = chain.iter().rev().find(|(vts, _)| *vts > t0 && *vts <= ts) {
                from = segment.insertion_point(*id, from);
                // Statistics count committed versions only, before the overlay.
                stats.delta_rows += usize::from(slot.is_some());
                stats.hidden_by_tombstone += usize::from(slot.is_none() && held(*id, from));
                changed.push((*id, slot.map(Source::Slot), from));
            }
        }
        if !overlay.is_empty() {
            // The transaction's own writes win.
            let mut merged: BTreeMap<RowId, (Option<Source<'_>>, usize)> =
                changed.into_iter().map(|(id, v, p)| (id, (v, p))).collect();
            for (id, v) in overlay {
                let source = v.as_deref().map(Source::Own);
                merged.insert(*id, (source, segment.insertion_point(*id, 0)));
            }
            changed = merged.into_iter().map(|(id, (v, p))| (id, v, p)).collect();
        }
        // Segment positions they hide, ascending.
        let hidden: Vec<usize> = changed
            .iter()
            .filter(|(id, _, p)| held(*id, *p))
            .map(|(_, _, p)| *p)
            .collect();
        // Rows to add, each with the segment position it sorts in before, ascending.
        let extras: Vec<(usize, RowId, Source<'_>)> = changed
            .iter()
            .filter_map(|(id, v, p)| v.filter(|v| keep(v)).map(|v| (*p, *id, v)))
            .collect();
        let push_extra = |out: &mut [Column], source: Source<'_>| {
            for (col, c) in out.iter_mut().zip(columns) {
                match source {
                    Source::Slot(s) => col.push_from(&self.values[*c], s as usize),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexdb_core::{ColumnId, DataType, PartitionId};
    use std::ops::Bound;

    fn id(n: u64) -> RowId {
        RowId::new(PartitionId::ZERO, n)
    }

    fn ts(n: u64) -> Timestamp {
        Timestamp::new(n)
    }

    fn v(n: i64) -> Vec<Value> {
        vec![Value::Int64(n)]
    }

    fn scan(
        d: &DeltaStore,
        seg: &Segment,
        t: Timestamp,
        filter: Option<(usize, &ValueRange)>,
    ) -> Vec<(RowId, Vec<Value>)> {
        d.merge_scan(seg, t, &[0], filter, &Overlay::new()).0.rows()
    }

    fn segment() -> Segment {
        Segment::build(
            ts(5),
            &[DataType::Int64],
            2,
            (0..6).map(|n| (id(n), v(n as i64))).collect(),
        )
    }

    #[test]
    fn merge_replaces_hides_and_adds_by_row_id() {
        let mut d = DeltaStore::new(&[DataType::Int64]);
        d.apply(id(1), ts(6), Some(&v(100)[..]));
        d.apply(id(2), ts(7), None);
        d.apply(id(9), ts(8), Some(&v(9)[..]));
        d.apply(id(1), ts(9), Some(&v(101)[..]));
        let seg = segment();
        let rows = |t| scan(&d, &seg, ts(t), None);
        assert_eq!(
            rows(5),
            (0..6).map(|n| (id(n), v(n as i64))).collect::<Vec<_>>(),
            "at T0: the segment"
        );
        let at8 = rows(8);
        assert_eq!(at8.iter().find(|(r, _)| *r == id(1)).unwrap().1, v(100));
        assert!(
            at8.iter().all(|(r, _)| *r != id(2)),
            "tombstone hides the segment row"
        );
        assert!(at8.iter().any(|(r, _)| *r == id(9)), "inserted after T0");
        assert_eq!(rows(9).iter().find(|(r, _)| *r == id(1)).unwrap().1, v(101));
        assert!(at8.windows(2).all(|w| w[0].0 < w[1].0), "RowId order");
        let (_, stats) = d.merge_scan(&seg, ts(8), &[0], None, &Overlay::new());
        assert_eq!(stats.hidden_by_tombstone, 1);
    }

    #[test]
    fn zone_maps_prune_segment_rows_only() {
        let mut d = DeltaStore::new(&[DataType::Int64]);
        d.apply(id(0), ts(6), Some(&v(50)[..])); // row 0 moves into the filter range
        let seg = segment();
        let range = ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Included(Value::Int64(40)),
            upper: Bound::Unbounded,
        };
        let (batch, stats) = d.merge_scan(&seg, ts(6), &[0], Some((0, &range)), &Overlay::new());
        assert_eq!(
            batch.rows(),
            vec![(id(0), v(50))],
            "the delta version is found although its block is pruned"
        );
        assert_eq!(stats.pruned_blocks, 3);
    }

    #[test]
    fn prune_keeps_the_version_visible_at_the_horizon() {
        let mut d = DeltaStore::new(&[DataType::Int64]);
        d.apply(id(1), ts(6), Some(&v(1)[..]));
        d.apply(id(1), ts(7), None);
        d.apply(id(1), ts(9), Some(&v(3)[..]));
        d.prune(ts(8));
        let seg = segment();
        let rows = |t| scan(&d, &seg, ts(t), None);
        assert!(
            rows(8).iter().all(|(r, _)| *r != id(1)),
            "the tombstone visible at the horizon is kept"
        );
        assert_eq!(rows(9).iter().find(|(r, _)| *r == id(1)).unwrap().1, v(3));
        assert_eq!(d.after(ts(8), &seg).rows(), 1);
        assert!(d.after(ts(9), &seg).is_empty());
    }

    mod merge_property {
        use super::*;
        use nexdb_core::Json;
        use proptest::prelude::*;

        const TYPES: [DataType; 5] = [
            DataType::Int64,
            DataType::Text,
            DataType::Float64,
            DataType::Bool,
            DataType::Json,
        ];

        fn value_of(t: DataType) -> BoxedStrategy<Value> {
            let v = match t {
                DataType::Int64 => prop_oneof![-4i64..4, Just(i64::MIN), Just(i64::MAX)]
                    .prop_map(Value::Int64)
                    .boxed(),
                DataType::Text => "[a-d]{0,2}".prop_map(|s| Value::text(&s)).boxed(),
                DataType::Float64 => prop_oneof![-2.0f64..2.0, Just(f64::NAN), Just(-0.0)]
                    .prop_map(Value::float)
                    .boxed(),
                DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
                DataType::Json => prop_oneof![Just("1"), Just("[true]")]
                    .prop_map(|j| Value::Json(Json::parse(j).unwrap()))
                    .boxed(),
            };
            prop_oneof![1 => Just(Value::Null), 4 => v].boxed()
        }

        fn row() -> impl Strategy<Value = Vec<Value>> {
            TYPES.iter().map(|t| value_of(*t)).collect::<Vec<_>>()
        }

        fn version() -> impl Strategy<Value = Option<Vec<Value>>> {
            prop_oneof![1 => Just(None), 3 => row().prop_map(Some)]
        }

        fn filter() -> impl Strategy<Value = Option<(usize, ValueRange)>> {
            let bound = |v: BoxedStrategy<Value>| {
                prop_oneof![
                    Just(Bound::Unbounded),
                    v.clone().prop_map(Bound::Included),
                    v.prop_map(Bound::Excluded),
                ]
            };
            let non_null = |t: DataType| {
                value_of(t)
                    .prop_filter("bound", |v| *v != Value::Null)
                    .boxed()
            };
            let on = |c: usize, t: DataType| {
                (bound(non_null(t)), bound(non_null(t))).prop_map(move |(lower, upper)| {
                    Some((
                        c,
                        ValueRange {
                            column: ColumnId::new(c as u16),
                            lower,
                            upper,
                        },
                    ))
                })
            };
            prop_oneof![
                Just(None),
                on(0, DataType::Int64),
                on(1, DataType::Text),
                on(2, DataType::Float64),
                on(3, DataType::Bool),
            ]
        }

        /// Today's semantics row by row: newest visible version wins, then the filter.
        fn reference(
            seg: &Segment,
            d: &DeltaStore,
            t: Timestamp,
            columns: &[usize],
            filter: Option<(usize, &ValueRange)>,
            overlay: &Overlay,
        ) -> Vec<(RowId, Vec<Value>)> {
            let mut rows: BTreeMap<RowId, Vec<Value>> = (0..seg.len())
                .map(|i| (seg.row_id(i), seg.row(i)))
                .collect();
            let mut apply = |id: RowId, v: &Option<Vec<Value>>| match v {
                Some(v) => {
                    rows.insert(id, v.clone());
                }
                None => {
                    rows.remove(&id);
                }
            };
            for (id, chain) in d.versions() {
                let (id, chain) = (&id, &chain);
                if let Some((_, v)) = chain
                    .iter()
                    .rev()
                    .find(|(vts, _)| *vts > seg.t0() && *vts <= t)
                {
                    apply(*id, v);
                }
            }
            for (id, v) in overlay {
                apply(*id, v);
            }
            rows.into_iter()
                .filter(|(_, v)| filter.is_none_or(|(c, r)| r.matches(&v[c])))
                .map(|(id, v)| (id, columns.iter().map(|c| v[*c].clone()).collect()))
                .collect()
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

            #[test]
            fn merge_scan_equals_row_by_row_merge(
                base in prop::collection::vec(row(), 0..300),
                block in prop_oneof![Just(1usize), Just(4), Just(1024)],
                changes in prop::collection::vec((0u64..400, 6u64..12, version()), 0..80),
                own in prop::collection::vec((0u64..400, version()), 0..10),
                at in 5u64..13,
                columns in prop::collection::vec(0usize..5, 0..6),
                filter in filter(),
                shared in any::<bool>(),
                prune_at in 0u64..14,
            ) {
                // Segment rows have even sequence numbers; inserts after T0 may use odd ones.
                let seg = Segment::build(
                    ts(5),
                    &TYPES,
                    block,
                    base.into_iter().enumerate().map(|(i, v)| (id(2 * i as u64), v)).collect(),
                );
                // Shared segment dictionaries or own ones (all strings extras).
                let mut d = if shared { DeltaStore::for_segment(&seg) } else { DeltaStore::new(&TYPES) };
                let mut by_row: BTreeMap<u64, BTreeMap<u64, Option<Vec<Value>>>> = BTreeMap::new();
                for (r, t, v) in changes {
                    by_row.entry(r).or_default().insert(t, v);
                }
                for (r, chain) in by_row {
                    for (t, v) in chain {
                        d.apply(id(r), ts(t), v.as_deref());
                    }
                }
                let overlay: Overlay = own.into_iter().map(|(r, v)| (id(r), v)).collect();
                let f = filter.as_ref().map(|(c, r)| (*c, r));
                let (batch, stats) = d.merge_scan(&seg, ts(at), &columns, f, &overlay);
                prop_assert_eq!(batch.columns.len(), columns.len());
                // Statistics count committed versions only, whatever the overlay does.
                let newest: Vec<(RowId, bool)> = d
                    .versions()
                    .filter_map(|(id, chain)| {
                        chain
                            .iter()
                            .rev()
                            .find(|(vts, _)| *vts > seg.t0() && *vts <= ts(at))
                            .map(|(_, v)| (id, v.is_some()))
                    })
                    .collect();
                prop_assert_eq!(stats.delta_rows, newest.iter().filter(|(_, put)| *put).count());
                prop_assert_eq!(
                    stats.hidden_by_tombstone,
                    newest
                        .iter()
                        .filter(|(id, put)| !put && seg.position(*id).is_some())
                        .count()
                );
                let expected = reference(&seg, &d, ts(at), &columns, f, &overlay);
                prop_assert_eq!(batch.rows(), expected.clone());
                // Pruning at or below the snapshot changes nothing for it.
                if prune_at <= at {
                    let mut pruned = d.clone();
                    pruned.prune(ts(prune_at));
                    let (again, _) = pruned.merge_scan(&seg, ts(at), &columns, f, &overlay);
                    prop_assert_eq!(again.rows(), expected);
                }
                // Fetching the visible rows (no overlay, no filter) equals the merge.
                let visible = reference(&seg, &d, ts(at), &columns, None, &Overlay::new());
                let ids: Vec<RowId> = visible.iter().map(|(id, _)| *id).collect();
                let fetched = d.fetch(&seg, ts(at), &ids, &columns).expect("all visible");
                prop_assert_eq!(fetched.rows(), visible);
                // A row that is not visible is refused.
                if let Some(gone) = (0..400).map(id).find(|r| ids.binary_search(r).is_err()) {
                    prop_assert!(d.fetch(&seg, ts(at), &[gone], &columns).is_none());
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 64, ..nexdb_model::seed::proptest_config() })]

            /// Phase 10 exit criterion 7: incremental prune steps (any batch, interleaved with
            /// applies above the horizon) equal the P0 full prune after a complete pass, and
            /// never change a read at or above the horizon after any partial step.
            #[test]
            fn prune_steps_equal_the_full_prune(
                changes in prop::collection::vec((0u64..20, version()), 1..120),
                horizons in prop::collection::vec(0usize..120, 1..4),
                batch in 1usize..=5,
            ) {
                let seg = Segment::build(ts(1), &TYPES, 4, Vec::new());
                let mut incremental = DeltaStore::for_segment(&seg);
                let mut full = DeltaStore::for_segment(&seg);
                let mut horizons = horizons;
                horizons.sort_unstable();
                let mut horizon = 1;
                for (i, (row, v)) in changes.iter().enumerate() {
                    let t = ts(i as u64 + 2);
                    incremental.apply(id(*row), t, v.as_deref());
                    full.apply(id(*row), t, v.as_deref());
                    if horizons.contains(&i) {
                        horizon = (i as u64 + 2).max(horizon);
                        let h = ts(horizon);
                        let latest = ts(i as u64 + 2);
                        let before = incremental.merge_scan(&seg, latest, &[0, 1], None, &Overlay::new()).0;
                        let at_h = incremental.merge_scan(&seg, h, &[0, 1], None, &Overlay::new()).0;
                        loop {
                            let step = incremental.prune_step(h, batch);
                            prop_assert!(step.work <= batch);
                            let now = incremental.merge_scan(&seg, latest, &[0, 1], None, &Overlay::new()).0;
                            prop_assert_eq!(&now, &before);
                            let now_h = incremental.merge_scan(&seg, h, &[0, 1], None, &Overlay::new()).0;
                            prop_assert_eq!(&now_h, &at_h);
                            if !step.more {
                                break;
                            }
                        }
                        full.prune(h);
                        let a: Vec<_> = incremental.versions().collect();
                        let b: Vec<_> = full.versions().collect();
                        prop_assert_eq!(a, b);
                    }
                }
            }
        }

        #[test]
        fn prune_compacts_dead_slots() {
            let seg = Segment::build(ts(1), &TYPES, 4, Vec::new());
            let mut d = DeltaStore::for_segment(&seg);
            let row = |n: i64| {
                vec![
                    Value::Int64(n),
                    Value::text("t"),
                    Value::float(0.5),
                    Value::Bool(true),
                    Value::Null,
                ]
            };
            for t in 2..3_000u64 {
                d.apply(id(t % 3), ts(t), Some(&row(t as i64)));
            }
            let before = d
                .merge_scan(&seg, ts(3_000), &[0, 1, 2, 3, 4], None, &Overlay::new())
                .0;
            d.prune(ts(2_990));
            assert_eq!(d.slots(), 3 + 9, "compacted to the retained versions");
            assert_eq!(d.dead, 0);
            let after = d
                .merge_scan(&seg, ts(3_000), &[0, 1, 2, 3, 4], None, &Overlay::new())
                .0;
            assert_eq!(after, before);
        }

        #[test]
        fn all_null_text_and_empty_segments() {
            let nulls = Segment::build(
                ts(1),
                &[DataType::Text],
                4,
                (0..5).map(|n| (id(n), vec![Value::Null])).collect(),
            );
            let mut d = DeltaStore::for_segment(&nulls);
            d.apply(id(9), ts(2), Some(&[Value::text("x")]));
            let (batch, _) = d.merge_scan(&nulls, ts(2), &[0], None, &Overlay::new());
            let mut expected: Vec<_> = (0..5).map(|n| (id(n), vec![Value::Null])).collect();
            expected.push((id(9), vec![Value::text("x")]));
            assert_eq!(batch.rows(), expected);
            let empty = Segment::build(ts(1), &[DataType::Text], 4, Vec::new());
            let (batch, _) = d.merge_scan(&empty, ts(2), &[0], None, &Overlay::new());
            assert_eq!(batch.rows(), vec![(id(9), vec![Value::text("x")])]);
        }
    }
}
