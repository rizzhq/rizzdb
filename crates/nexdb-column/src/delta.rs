//! The P0 delta store (ADR 0007; Phase 4 spec, "Delta store and merge", "Delta retention").
//! Since Phase 11 the test oracle of the delta log ([`crate::DeltaRoot`]); since Phase 25b
//! without the segment merge (ADR 0035 decision 3).

use std::collections::{BTreeMap, VecDeque};

use nexdb_core::{Column, ColumnVec, DataType, Dict, RowId, Timestamp, Value};

/// One version: commit timestamp and values (`None` is a delete).
pub type DeltaVersion = (Timestamp, Option<Vec<Value>>);

/// One delta version: commit timestamp and the slot of its values in the typed columns
/// (`None` is a delete).
type Version = (Timestamp, Option<u32>);

/// Versions per row, ascending timestamp, with their values in typed columns (Phase 7c spec,
/// "Columnar delta store"). Text columns are dictionary codes.
#[derive(Clone, Debug)]
pub struct DeltaStore {
    versions: BTreeMap<RowId, VecDeque<Version>>,
    /// One typed column per column; slot `k` of each holds one version's values.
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

/// An empty column of the same type, sharing a `Dict`'s dictionary.
fn empty_like(col: &Column) -> Column {
    match col.data() {
        ColumnVec::Dict(d) => Column::typed(
            DataType::Text,
            ColumnVec::Dict(Dict::new(d.dict.clone())),
            Vec::new(),
        ),
        _ => Column::empty(col.data_type()),
    }
}

impl DeltaStore {
    /// An empty delta store for columns of these types (text over an empty dictionary).
    pub fn new(types: &[DataType]) -> Self {
        let values = types
            .iter()
            .map(|t| match t {
                DataType::Text => Column::typed(
                    DataType::Text,
                    ColumnVec::Dict(Dict::new(Vec::new().into())),
                    Vec::new(),
                ),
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

    /// Records an after-image (`None` for a delete) committed at `ts`.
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
    /// visible at the horizon, tombstones included, is kept: it hides older values.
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

    /// The rows visible at `ts` (each row's newest version at or below `ts`, unless a
    /// delete), in `RowId` order (tests).
    #[cfg(feature = "testing")]
    pub fn visible_at(&self, ts: Timestamp) -> Vec<(RowId, Vec<Value>)> {
        self.versions
            .iter()
            .filter_map(|(id, chain)| {
                let (_, slot) = chain.iter().rev().find(|(vts, _)| *vts <= ts)?;
                slot.map(|s| (*id, self.slot_values(s)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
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

    fn id(n: u64) -> RowId {
        RowId::new(n)
    }

    fn ts(n: u64) -> Timestamp {
        Timestamp::new(n)
    }

    fn v(n: i64) -> Vec<Value> {
        vec![Value::Int64(n)]
    }

    #[test]
    fn prune_keeps_the_version_visible_at_the_horizon() {
        let mut d = DeltaStore::new(&[DataType::Int64]);
        d.apply(id(1), ts(6), Some(&v(1)[..]));
        d.apply(id(1), ts(7), None);
        d.apply(id(1), ts(9), Some(&v(3)[..]));
        d.apply(id(2), ts(6), Some(&v(2)[..]));
        d.prune(ts(8));
        assert_eq!(
            d.visible_at(ts(8)),
            vec![(id(2), v(2))],
            "the tombstone visible at the horizon is kept"
        );
        assert_eq!(d.visible_at(ts(9)), vec![(id(1), v(3)), (id(2), v(2))]);
        assert_eq!(d.version_count(), 3);
    }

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
            t => unreachable!("{t:?} is not one of the test types"),
        };
        prop_oneof![1 => Just(Value::Null), 4 => v].boxed()
    }

    fn row() -> impl Strategy<Value = Vec<Value>> {
        TYPES.iter().map(|t| value_of(*t)).collect::<Vec<_>>()
    }

    fn version() -> impl Strategy<Value = Option<Vec<Value>>> {
        prop_oneof![1 => Just(None), 3 => row().prop_map(Some)]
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
            let mut incremental = DeltaStore::new(&TYPES);
            let mut full = DeltaStore::new(&TYPES);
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
                    let before = incremental.visible_at(latest);
                    let at_h = incremental.visible_at(h);
                    loop {
                        let step = incremental.prune_step(h, batch);
                        prop_assert!(step.work <= batch);
                        prop_assert_eq!(&incremental.visible_at(latest), &before);
                        prop_assert_eq!(&incremental.visible_at(h), &at_h);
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
        let mut d = DeltaStore::new(&TYPES);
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
        let before = d.visible_at(ts(3_000));
        d.prune(ts(2_990));
        assert_eq!(d.slots(), 3 + 9, "compacted to the retained versions");
        assert_eq!(d.dead, 0);
        assert_eq!(d.visible_at(ts(3_000)), before);
    }
}
