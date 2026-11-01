//! The delta store and merge-on-read by `RowId` (ADR 0007; Phase 4 spec, "Delta store and
//! merge", "Delta retention").

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{RowId, Timestamp, Value, ValueRange};

use crate::segment::Segment;

/// One projected version: commit timestamp and values (`None` is a delete).
pub type DeltaVersion = (Timestamp, Option<Vec<Value>>);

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

    /// Merges `segment` (built at `T0`) with this delta at snapshot `ts`, keeping rows that pass
    /// `filter` (`(position in the projection, range)`). Zone maps prune segment rows only;
    /// delta versions are always evaluated. Result in `RowId` order.
    pub fn merge_scan(
        &self,
        segment: &Segment,
        ts: Timestamp,
        filter: Option<(usize, &ValueRange)>,
    ) -> (Vec<(RowId, Vec<Value>)>, ScanStats) {
        let t0 = segment.t0();
        let mut stats = ScanStats::default();
        let keep = |values: &[Value]| filter.is_none_or(|(c, range)| range.matches(&values[c]));
        // Rows whose newest version in (T0, ts] lives in the delta.
        let mut changed: BTreeMap<RowId, Option<&Vec<Value>>> = BTreeMap::new();
        for (id, chain) in &self.versions {
            if let Some((_, v)) = chain.iter().rev().find(|(vts, _)| *vts > t0 && *vts <= ts) {
                changed.insert(*id, v.as_ref());
            }
        }
        let mut out = Vec::new();
        let mut in_segment = BTreeSet::new();
        for b in 0..segment.block_count() {
            let block = segment.block(b);
            if let Some((c, range)) = filter {
                let z = segment.zone(b, c);
                let may = match (&z.min, &z.max) {
                    (Some(min), Some(max)) => range.may_match(min, max),
                    _ => false,
                };
                if !may {
                    stats.pruned_blocks += 1;
                    // Still note which rows exist, for tombstone statistics.
                    in_segment.extend(block.map(|i| segment.row_id(i)));
                    continue;
                }
            }
            for i in block {
                let id = segment.row_id(i);
                in_segment.insert(id);
                if changed.contains_key(&id) {
                    continue;
                }
                let values = segment.row(i);
                if keep(&values) {
                    out.push((id, values));
                }
            }
        }
        for (id, v) in changed {
            match v {
                Some(values) => {
                    stats.delta_rows += 1;
                    if keep(values) {
                        out.push((id, values.clone()));
                    }
                }
                None => stats.hidden_by_tombstone += usize::from(in_segment.contains(&id)),
            }
        }
        out.sort_by_key(|(id, _)| *id);
        (out, stats)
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
        let rows = |t| d.merge_scan(&seg, ts(t), None).0;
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
        let (_, stats) = d.merge_scan(&seg, ts(8), None);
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
        let (rows, stats) = d.merge_scan(&seg, ts(6), Some((0, &range)));
        assert_eq!(
            rows,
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
        let rows = |t| d.merge_scan(&seg, ts(t), None).0;
        assert!(
            rows(8).iter().all(|(r, _)| *r != id(1)),
            "the tombstone visible at the horizon is kept"
        );
        assert_eq!(rows(9).iter().find(|(r, _)| *r == id(1)).unwrap().1, v(3));
        assert_eq!(d.after(ts(8)).rows(), 1);
        assert!(d.after(ts(9)).is_empty());
    }
}
