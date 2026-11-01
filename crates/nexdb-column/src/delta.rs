//! The delta store and merge-on-read by `RowId` (ADR 0007; Phase 4 spec, "Delta store and
//! merge", "Delta retention").

use std::collections::BTreeMap;

use nexdb_core::{Batch, Column, RowId, Timestamp, Value, ValueRange};

use crate::segment::Segment;

/// One projected version: commit timestamp and values (`None` is a delete).
pub type DeltaVersion = (Timestamp, Option<Vec<Value>>);

/// A transaction's own writes, projected (`None` removes the row); they win over every
/// committed version.
pub type Overlay = BTreeMap<RowId, Option<Vec<Value>>>;

/// Projected versions committed after a segment's `T0`, per row, ascending timestamp.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeltaStore {
    versions: BTreeMap<RowId, Vec<DeltaVersion>>,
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

impl DeltaStore {
    /// An empty delta store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a projected after-image (`None` for a delete) committed at `ts`.
    pub fn apply(&mut self, id: RowId, ts: Timestamp, values: Option<Vec<Value>>) {
        let chain = self.versions.entry(id).or_default();
        debug_assert!(
            chain.last().is_none_or(|(last, _)| *last < ts),
            "delta versions ascend"
        );
        chain.push((ts, values));
    }

    /// Number of rows with delta versions.
    pub fn rows(&self) -> usize {
        self.versions.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.versions.is_empty()
    }

    /// Drops versions shadowed by a newer version at or below `horizon`. The newest version
    /// visible at the horizon, tombstones included, is kept: it hides the segment value.
    pub fn prune(&mut self, horizon: Timestamp) {
        for chain in self.versions.values_mut() {
            if let Some(i) = chain.iter().rposition(|(ts, _)| *ts <= horizon) {
                chain.drain(..i);
            }
        }
    }

    /// The versions committed after `t0` (compaction keeps these for a segment built at `t0`).
    pub fn after(&self, t0: Timestamp) -> Self {
        let versions = self
            .versions
            .iter()
            .filter_map(|(id, chain)| {
                let kept: Vec<_> = chain.iter().filter(|(ts, _)| *ts > t0).cloned().collect();
                (!kept.is_empty()).then_some((*id, kept))
            })
            .collect();
        Self { versions }
    }

    /// Merges `segment` (built at `T0`) with this delta and a transaction's `overlay` at
    /// snapshot `ts` (Phase 7b spec, "Merge scan"). Outputs the projection positions `columns`,
    /// in that order, for the rows that pass `filter` (`(position in the projection, range)`):
    /// a row's newest version wins (overlay, then delta in `(T0, ts]`, then segment). Segment
    /// rows are decoded block by block into typed columns; zone maps prune segment blocks only.
    /// Result in `RowId` order.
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
        let keep_values =
            |values: &[Value]| filter.is_none_or(|(c, range)| range.matches(&values[c]));
        // Rows whose newest version in (T0, ts] lives in the delta, in RowId order, each with
        // the segment position it sorts in at and whether the segment holds it.
        let held = |id: RowId, p: usize| p < segment.len() && segment.row_id(p) == id;
        let mut changed: Vec<(RowId, Option<&Vec<Value>>, usize)> = Vec::new();
        let mut from = 0;
        for (id, chain) in &self.versions {
            if let Some((_, v)) = chain.iter().rev().find(|(vts, _)| *vts > t0 && *vts <= ts) {
                from = segment.insertion_point(*id, from);
                // Statistics count committed versions only, before the overlay.
                stats.delta_rows += usize::from(v.is_some());
                stats.hidden_by_tombstone += usize::from(v.is_none() && held(*id, from));
                changed.push((*id, v.as_ref(), from));
            }
        }
        if !overlay.is_empty() {
            // The transaction's own writes win.
            let mut merged: BTreeMap<RowId, (Option<&Vec<Value>>, usize)> =
                changed.into_iter().map(|(id, v, p)| (id, (v, p))).collect();
            for (id, v) in overlay {
                merged.insert(*id, (v.as_ref(), segment.insertion_point(*id, 0)));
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
        let extras: Vec<(usize, RowId, &Vec<Value>)> = changed
            .iter()
            .filter_map(|(id, v, p)| v.filter(|v| keep_values(v)).map(|v| (*p, *id, v)))
            .collect();
        let prepared = filter.map(|(c, range)| segment.prepare_filter(c, range));
        let capacity = segment.len() + extras.len();
        let mut out: Vec<Column> = columns
            .iter()
            .map(|c| segment.empty_column(*c, capacity))
            .collect();
        let mut row_ids = Vec::with_capacity(capacity);
        let mut hidden = hidden.into_iter().peekable();
        let mut extras = extras.into_iter().peekable();
        let mut keep = Vec::new();
        for b in 0..segment.block_count() {
            let block = segment.block(b);
            keep.clear();
            keep.resize(block.len(), true);
            while let Some(p) = hidden.next_if(|p| *p < block.end) {
                keep[p - block.start] = false;
            }
            if let (Some((c, range)), Some(prepared)) = (filter, &prepared) {
                let z = segment.zone(b, c);
                let may = match (&z.min, &z.max) {
                    (Some(min), Some(max)) => range.may_match(min, max),
                    _ => false,
                };
                if may {
                    segment.filter_block(prepared, b, &mut keep);
                } else {
                    stats.pruned_blocks += 1;
                    keep.fill(false);
                }
            }
            // Decode the block in parts, adding each extra row where it sorts in.
            let mut from = 0;
            loop {
                let next = extras.next_if(|(p, _, _)| *p < block.end);
                let to = next.map_or(block.len(), |(p, _, _)| p - block.start);
                for (col, c) in out.iter_mut().zip(columns) {
                    segment.decode_part(*c, b, &keep, from..to, col);
                }
                row_ids.extend(
                    (from..to)
                        .filter(|j| keep[*j])
                        .map(|j| segment.row_id(block.start + j)),
                );
                from = to;
                let Some((_, id, values)) = next else { break };
                for (col, c) in out.iter_mut().zip(columns) {
                    col.push(&values[*c]);
                }
                row_ids.push(id);
            }
        }
        // Rows after the last segment row.
        for (_, id, values) in extras {
            for (col, c) in out.iter_mut().zip(columns) {
                col.push(&values[*c]);
            }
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
        let mut d = DeltaStore::new();
        d.apply(id(1), ts(6), Some(v(100)));
        d.apply(id(2), ts(7), None);
        d.apply(id(9), ts(8), Some(v(9)));
        d.apply(id(1), ts(9), Some(v(101)));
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
        let mut d = DeltaStore::new();
        d.apply(id(0), ts(6), Some(v(50))); // row 0 moves into the filter range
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
        let mut d = DeltaStore::new();
        d.apply(id(1), ts(6), Some(v(1)));
        d.apply(id(1), ts(7), None);
        d.apply(id(1), ts(9), Some(v(3)));
        d.prune(ts(8));
        let seg = segment();
        let rows = |t| scan(&d, &seg, ts(t), None);
        assert!(
            rows(8).iter().all(|(r, _)| *r != id(1)),
            "the tombstone visible at the horizon is kept"
        );
        assert_eq!(rows(9).iter().find(|(r, _)| *r == id(1)).unwrap().1, v(3));
        assert_eq!(d.after(ts(8)).rows(), 1);
        assert!(d.after(ts(9)).is_empty());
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
            for (id, chain) in &d.versions {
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
            ) {
                // Segment rows have even sequence numbers; inserts after T0 may use odd ones.
                let seg = Segment::build(
                    ts(5),
                    &TYPES,
                    block,
                    base.into_iter().enumerate().map(|(i, v)| (id(2 * i as u64), v)).collect(),
                );
                let mut d = DeltaStore::new();
                let mut by_row: BTreeMap<u64, BTreeMap<u64, Option<Vec<Value>>>> = BTreeMap::new();
                for (r, t, v) in changes {
                    by_row.entry(r).or_default().insert(t, v);
                }
                for (r, chain) in by_row {
                    for (t, v) in chain {
                        d.apply(id(r), ts(t), v);
                    }
                }
                let overlay: Overlay = own.into_iter().map(|(r, v)| (id(r), v)).collect();
                let f = filter.as_ref().map(|(c, r)| (*c, r));
                let (batch, stats) = d.merge_scan(&seg, ts(at), &columns, f, &overlay);
                prop_assert_eq!(batch.columns.len(), columns.len());
                // Statistics count committed versions only, whatever the overlay does.
                let newest: Vec<(RowId, bool)> = d
                    .versions
                    .iter()
                    .filter_map(|(id, chain)| {
                        chain
                            .iter()
                            .rev()
                            .find(|(vts, _)| *vts > seg.t0() && *vts <= ts(at))
                            .map(|(_, v)| (*id, v.is_some()))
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
                prop_assert_eq!(batch.rows(), reference(&seg, &d, ts(at), &columns, f, &overlay));
            }
        }

        #[test]
        fn all_null_text_and_empty_segments() {
            let nulls = Segment::build(
                ts(1),
                &[DataType::Text],
                4,
                (0..5).map(|n| (id(n), vec![Value::Null])).collect(),
            );
            let mut d = DeltaStore::new();
            d.apply(id(9), ts(2), Some(vec![Value::text("x")]));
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
