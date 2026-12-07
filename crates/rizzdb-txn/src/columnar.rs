//! The append-only columnar **test** authority (Phase 8 spec, "Columnar test authority"): a
//! second table-storage implementation that validates the traits. Selected per table by
//! `TestHooks::columnar_tables`; test-only and not persisted (recovery must use the same
//! configuration).
//!
//! Rows are stored as typed column chunks (`Dict` for text over an append-only dictionary), a
//! `RowId` vector and a `commit_ts` vector under one lock. It applies inserts only:
//! `supports_updates` is false, so updates and deletes fail at operation time and never reach
//! a commit. Every row has exactly one version, so `prune` reclaims nothing.

use std::collections::{BTreeMap, BTreeSet};

use std::ops::Bound;

use rizzdb_core::{
    Column, ColumnId, ColumnVec, Dict, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp,
    Value, ValueRange,
};

use crate::authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, FullStateDurability, RetainedBatch,
    RetainedValues, TableComponent, assert_outside_commit_section, retained_cost, write_full_state,
};
#[cfg(all(test, not(loom)))]
use rizzdb_log::MutationOp;

use crate::catalog::{GcStats, PruneStep};
use crate::chunked::{self, ChunkSource, KeysChunk, RowsChunk};
use crate::table::{
    ApplySink, ChunkedRead, DurableComponent, Fetched, Gc, Projection, RowIdRange, TableProbe,
    TableReader, latest_rows,
};
use rizzdb_base::locks::{LockClass, LockStats, WORK_BOUND};
use rizzdb_base::sync::{AtomicU64, Ordering, RwLock};

#[derive(Debug)]
struct Chunks {
    lower: Timestamp,
    applied_through: Timestamp,
    /// One column per table column, one slot per row in append order.
    columns: Vec<Column>,
    row_ids: Vec<RowId>,
    commit_ts: Vec<Timestamp>,
    /// Slot of each row: sequences are allocated at insert but committed in any order, so this
    /// gives `scan` its `RowId` order.
    slots: BTreeMap<RowId, usize>,
    /// Key → row (rows are never deleted, so a key has one row forever).
    keys: BTreeMap<Key, RowId>,
    /// Encoded bytes of every row (all live).
    live_bytes: u64,
}

impl Chunks {
    fn row(&self, slot: usize) -> Row {
        Row::new(self.columns.iter().map(|c| c.get(slot)).collect())
    }

    /// The row in `slot` if committed at or before `ts`.
    fn visible(&self, slot: usize, ts: Timestamp) -> Option<Row> {
        (self.commit_ts[slot] <= ts).then(|| self.row(slot))
    }

    fn push(&mut self, def: &TableDef, id: RowId, commit_ts: Timestamp, row: &Row) {
        debug_assert!(!self.slots.contains_key(&id), "{id:?} appended twice");
        let key = def.key_of(row);
        debug_assert!(!self.keys.contains_key(&key), "key appended twice");
        for (column, value) in self.columns.iter_mut().zip(row.values()) {
            column.push(value);
        }
        self.slots.insert(id, self.row_ids.len());
        self.row_ids.push(id);
        self.commit_ts.push(commit_ts);
        self.keys.insert(key, id);
        self.live_bytes += rizzdb_log::codec::row_len(row) as u64;
    }
}

/// An insert-only columnar table storage for tests.
#[derive(Debug)]
pub(crate) struct AppendOnlyColumnar {
    def: TableDef,
    /// The engine's lock statistics (ADR-0019).
    locks: std::sync::Arc<LockStats>,
    next_sequence: AtomicU64,
    /// Items per lock hold of the chunked reads (keys of a key range, ids of a `multi_get`;
    /// `TestHooks::work_batch`).
    batch: usize,
    /// `created_at` (the table file's header).
    created_at: Timestamp,
    /// The installed component and dirty tracking (Phase 13a).
    durable: FullStateDurability,
    chunks: RwLock<Chunks>,
}

impl AppendOnlyColumnar {
    /// An empty authority for `def`, created at `created_at`.
    ///
    /// Holds of its lock are recorded in `locks` as [`LockClass::Authority`].
    pub fn new(
        def: TableDef,
        created_at: Timestamp,
        next_sequence: u64,
        locks: std::sync::Arc<LockStats>,
    ) -> Self {
        let columns = def
            .columns
            .iter()
            .map(|c| match c.data_type {
                rizzdb_core::DataType::Text => Column::typed(
                    rizzdb_core::DataType::Text,
                    ColumnVec::Dict(Dict::new(std::sync::Arc::from(Vec::new()))),
                    Vec::new(),
                ),
                t => Column::empty(t),
            })
            .collect();
        Self {
            def,
            locks,
            next_sequence: AtomicU64::new(next_sequence),
            batch: WORK_BOUND,
            created_at,
            durable: FullStateDurability::default(),
            chunks: RwLock::new(Chunks {
                lower: created_at,
                applied_through: created_at,
                columns,
                row_ids: Vec::new(),
                commit_ts: Vec::new(),
                slots: BTreeMap::new(),
                keys: BTreeMap::new(),
                live_bytes: 0,
            }),
        }
    }
}

impl AppendOnlyColumnar {
    /// Walks at most `batch` keys per lock hold in `scan_key_range`.
    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// The authority's last installed component (`None`: no manifest entry yet).
    pub(crate) fn with_component(mut self, component: Option<TableComponent>) -> Self {
        self.durable = FullStateDurability::new(component);
        self
    }

    /// Recovery: the authority of a component at `replay_from`, before its rows are loaded;
    /// coverage `[replay_from, replay_from]`.
    pub(crate) fn opened_at(self, replay_from: Timestamp) -> Self {
        {
            let mut c = rizzdb_base::sync::write(&self.chunks);
            c.lower = replay_from;
            c.applied_through = replay_from;
        }
        self
    }

    /// Recovery: appends one row of the component's file. Returns `false`, changing nothing, if
    /// the `RowId` or its primary key is present (the file is corrupt).
    pub(crate) fn load_row(&self, id: RowId, commit_ts: Timestamp, row: Row) -> bool {
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        if c.slots.contains_key(&id) || c.keys.contains_key(&self.def.key_of(&row)) {
            return false;
        }
        c.push(&self.def, id, commit_ts, &row);
        true
    }
}

impl TableReader for AppendOnlyColumnar {
    fn lower(&self) -> Timestamp {
        self.locks.read(&self.chunks, LockClass::Authority).lower
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        assert_outside_commit_section();
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        c.work(1);
        Ok(c.slots.get(&id).and_then(|&slot| c.visible(slot, ts)))
    }

    fn get_by_key(&self, ts: Timestamp, key: &Key) -> Result<Option<(RowId, Row)>> {
        assert_outside_commit_section();
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        c.work(1);
        let Some(&id) = c.keys.get(key) else {
            return Ok(None);
        };
        Ok(c.visible(c.slots[&id], ts).map(|row| (id, row)))
    }

    fn key_owner(&self, ts: Timestamp, key: &Key) -> Result<Option<RowId>> {
        assert_outside_commit_section();
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        c.work(1);
        let Some(&id) = c.keys.get(key) else {
            return Ok(None);
        };
        Ok((c.commit_ts[c.slots[&id]] <= ts).then_some(id))
    }

    fn key_entries(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
    ) -> Result<crate::table::IndexChunk> {
        assert_outside_commit_section();
        let mut chunk = crate::table::IndexChunk::default();
        let sub = KeyRange {
            lower: after
                .cloned()
                .map_or_else(|| range.lower.clone(), Bound::Excluded),
            upper: range.upper.clone(),
        };
        if sub.is_empty() {
            return Ok(chunk);
        }
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let limit = max.max(1);
        let mut walked = 0;
        for (key, &id) in c.keys.range::<Key, _>(sub.bounds()) {
            if walked == limit {
                chunk.more = true;
                break;
            }
            walked += 1;
            chunk.last = Some(key.clone());
            if c.commit_ts[c.slots[&id]] <= ts {
                chunk.entries.push((key.clone(), id));
            }
        }
        c.work(walked);
        Ok(chunk)
    }

    fn key_entries_rev(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        before: Option<&Key>,
        max: usize,
    ) -> Result<crate::table::IndexChunk> {
        assert_outside_commit_section();
        let mut chunk = crate::table::IndexChunk::default();
        let sub = KeyRange {
            lower: range.lower.clone(),
            upper: before
                .cloned()
                .map_or_else(|| range.upper.clone(), Bound::Excluded),
        };
        if sub.is_empty() {
            return Ok(chunk);
        }
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let limit = max.max(1);
        let mut walked = 0;
        for (key, &id) in c.keys.range::<Key, _>(sub.bounds()).rev() {
            if walked == limit {
                chunk.more = true;
                break;
            }
            walked += 1;
            chunk.last = Some(key.clone());
            if c.commit_ts[c.slots[&id]] <= ts {
                chunk.entries.push((key.clone(), id));
            }
        }
        c.work(walked);
        Ok(chunk)
    }

    fn multi_get(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
    ) -> Result<Fetched> {
        chunked::multi_get(self, ts, ids, projection)
    }

    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        chunked::scan(self, ts, range, projection, filter)
    }

    fn scan_filtered<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
        text_filters: &'a [rizzdb_core::TextFilter],
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        chunked::scan_filtered(self, ts, range, projection, filter, text_filters)
    }

    fn scan_with_json<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
        text_filters: &'a [rizzdb_core::TextFilter],
        json_filters: &'a [rizzdb_core::JsonPathFilter],
        json_projs: &'a [rizzdb_core::JsonPathProj],
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        chunked::scan_with_json(
            self,
            ts,
            range,
            projection,
            filter,
            text_filters,
            json_filters,
            json_projs,
        )
    }

    fn key_range<'a>(
        &'a self,
        ts: Timestamp,
        range: &'a KeyRange,
        projection: Projection<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        chunked::key_range(self, ts, range, projection)
    }
}

/// The hold primitives of the columnar test table (Phase 21 item 5): one read hold each.
impl ChunkSource for AppendOnlyColumnar {
    fn row_chunk(&self, ts: Timestamp, range: RowIdRange, max: usize) -> Result<RowsChunk> {
        assert_outside_commit_section();
        chunked::check_chunk_max(max)?;
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let lower = range.after.map_or(Bound::Unbounded, Bound::Excluded);
        let upper = range.until.map_or(Bound::Unbounded, Bound::Included);
        let mut chunk = RowsChunk::default();
        let mut walked = 0;
        let mut slots = c.slots.range((lower, upper));
        for (id, slot) in slots.by_ref() {
            walked += 1;
            chunk.last = Some(*id);
            if c.commit_ts[*slot] <= ts {
                chunk.rows.push((*id, c.commit_ts[*slot], c.row(*slot)));
            }
            if walked == max {
                break;
            }
        }
        chunk.more = walked == max && slots.next().is_some();
        c.work(walked);
        Ok(chunk)
    }

    fn key_chunk(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        _slots: Option<&[usize]>,
    ) -> Result<KeysChunk> {
        assert_outside_commit_section();
        chunked::check_chunk_max(max)?;
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let lower = match after {
            Some(key) => Bound::Excluded(key),
            None => range.lower.as_ref(),
        };
        let mut chunk = KeysChunk::default();
        let (mut walked, mut last) = (0, None);
        for (key, id) in c.keys.range::<Key, _>((lower, range.upper.as_ref())) {
            if walked == max {
                break;
            }
            walked += 1;
            last = Some(key);
            let slot = c.slots[id];
            if c.commit_ts[slot] <= ts {
                chunk.rows.push((*id, c.commit_ts[slot], c.row(slot)));
            }
        }
        chunk.resume = (walked == max).then(|| last.cloned()).flatten();
        c.work(walked);
        Ok(chunk)
    }

    fn ids_chunk(&self, ts: Timestamp, ids: &[RowId]) -> Result<Vec<(RowId, Timestamp, Row)>> {
        assert_outside_commit_section();
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let rows = ids
            .iter()
            .filter_map(|id| {
                let slot = *c.slots.get(id)?;
                (c.commit_ts[slot] <= ts).then(|| (*id, c.commit_ts[slot], c.row(slot)))
            })
            .collect();
        c.work(ids.len());
        Ok(rows)
    }

    fn batch(&self) -> usize {
        self.batch
    }
}

impl ApplySink for AppendOnlyColumnar {
    fn sequence_allocated(&self) -> bool {
        self.next_sequence.load(Ordering::Relaxed) != 0
    }

    fn allocate_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::Relaxed)
    }

    fn supports_updates(&self) -> bool {
        false
    }

    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
        debug_assert!(
            !mutations.is_empty(),
            "an apply carries the table's mutations"
        );
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        debug_assert!(commit_ts > c.applied_through, "commits apply in order");
        c.applied_through = commit_ts;
        self.durable.note_mutation(commit_ts);
        for applied in mutations {
            let m = applied.mutation;
            debug_assert!(applied.prev.is_none(), "an insert supersedes nothing");
            // Replay raises the counter above every replayed `RowId` (ADR-0018).
            self.next_sequence
                .fetch_max(m.row_id.sequence + 1, Ordering::Relaxed);
            // Inserts only: an update, patch or delete is refused before it is logged
            // (`ApplySink::supports_updates`) and by replay's row rules.
            match applied.row {
                Some(row) if applied.prev.is_none() => c.push(&self.def, m.row_id, commit_ts, row),
                _ => unreachable!("engine bug: a rewrite reached the append-only authority"),
            }
        }
    }

    fn applied_through(&self) -> Timestamp {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .applied_through
    }
}

impl DurableComponent for AppendOnlyColumnar {
    fn component(&self) -> Option<TableComponent> {
        self.durable.component()
    }

    fn needs_write(&self) -> bool {
        self.durable.needs_write()
    }

    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        self.durable.begin_checkpoint(ts, next_sequence)
    }

    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit> {
        write_full_state(
            self,
            &self.def,
            self.created_at,
            ticket,
            pin_ts,
            self.batch,
            files,
        )
    }

    fn installed(&self, entry: &TableComponent) {
        self.durable.installed(entry);
    }

    fn end_replay(&self, visible_ts: Timestamp) {
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        debug_assert!(
            c.applied_through <= visible_ts,
            "replay ends at the last record"
        );
        c.lower = visible_ts;
        c.applied_through = visible_ts;
    }
}

impl Gc for AppendOnlyColumnar {
    fn prune(&self, horizon: Timestamp, _max: usize) -> PruneStep {
        // No old versions; only the coverage lower bound follows the horizon, as in the
        // reference authority.
        let mut c = self.locks.write(&self.chunks, LockClass::Authority);
        c.lower = c.lower.max(horizon);
        PruneStep {
            stats: GcStats {
                horizon,
                ..GcStats::default()
            },
            more: false,
        }
    }

    fn retained_bytes(&self, _version: Timestamp, _conflict: Timestamp) -> u64 {
        0 // no updates: nothing is superseded
    }

    fn live_bytes(&self) -> u64 {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .live_bytes
    }

    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        _default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch> {
        assert_outside_commit_section();
        let mut c = self.locks.read(&self.chunks, LockClass::Authority);
        let mut batch = RetainedBatch {
            applied_through: c.applied_through,
            pruned_at: c.lower,
            ..RetainedBatch::default()
        };
        let mut work = 0;
        // One version per row (no updates).
        for id in rows {
            let Some(cost) = retained_cost(batch.examined, work, 1, max) else {
                break;
            };
            work += cost;
            batch.examined += 1;
            if let Some(&slot) = c.slots.get(id) {
                let value = c.columns[column.index()].get(slot);
                let retained = RetainedValues {
                    values: BTreeSet::from([value.clone()]),
                    latest: Some(value),
                    settled: c.commit_ts[slot] <= horizon,
                };
                batch.rows.push((*id, Some(retained)));
            }
        }
        c.work(work); // rows (ADR-0019)
        Ok(batch)
    }
}

impl TableProbe for AppendOnlyColumnar {
    fn version_count(&self) -> usize {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .row_ids
            .len()
    }

    fn key_count(&self) -> usize {
        self.locks
            .read(&self.chunks, LockClass::Authority)
            .keys
            .len()
    }

    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        latest_rows(self, self.applied_through())
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use rizzdb_log::RowMutation;

    use rizzdb_core::{ColumnDef, ColumnId, DataType, TableId};

    fn def() -> TableDef {
        let col = |name: &str, data_type, nullable| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        };
        TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![
                col("k", DataType::Int64, false),
                col("s", DataType::Text, true),
                col("f", DataType::Float64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            storage: Default::default(),
            evolution: Default::default(),
        }
    }

    fn put(k: i64, seq: u64, s: Option<&str>) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(seq),
            op: MutationOp::Put(Row::new(vec![
                Value::Int64(k),
                s.map_or(Value::Null, Value::text),
                Value::float(0.5),
            ])),
        }
    }

    /// Rows come back in `RowId` order although committed out of sequence order, visible only
    /// from their commit, with text and NULLs rebuilt from the columns.
    #[test]
    fn reads_follow_commit_ts_and_row_id_order() {
        let a = AppendOnlyColumnar::new(def(), Timestamp::new(1), 0, std::sync::Arc::default());
        let (late, early) = (put(1, 1, Some("x")), put(2, 0, None));
        a.apply(Timestamp::new(2), &[Applied::insert(&late)]);
        let third = put(3, 2, Some("x"));
        a.apply(
            Timestamp::new(4),
            &[Applied::insert(&early), Applied::insert(&third)],
        );
        let ids = |rows: Vec<(RowId, Row)>| {
            rows.into_iter()
                .map(|(id, _)| id.sequence)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(crate::table::read_all(&a, Timestamp::new(3), WORK_BOUND).unwrap()),
            vec![1]
        );
        assert_eq!(
            ids(crate::table::read_all(&a, Timestamp::new(4), WORK_BOUND).unwrap()),
            vec![0, 1, 2]
        );
        let range = KeyRange::from_values(
            &def(),
            std::ops::Bound::Included(&[Value::Int64(2)]),
            std::ops::Bound::Unbounded,
        )
        .unwrap();
        let k2 = Key::encode(&def(), &[Value::Int64(2)]).unwrap();
        assert_eq!(
            ids(crate::chunked::collect_key_range(&a, Timestamp::new(4), &range).unwrap()),
            vec![0, 2]
        );
        assert_eq!(a.get_by_key(Timestamp::new(3), &k2).unwrap(), None);
        assert_eq!(a.key_owner(Timestamp::new(3), &k2).unwrap(), None);
        assert_eq!(
            a.key_owner(Timestamp::new(4), &k2).unwrap(),
            Some(RowId::new(0))
        );
        // One key per hold: the same rows (Phase 10, chunked key ranges).
        let b = AppendOnlyColumnar::new(def(), Timestamp::new(1), 0, std::sync::Arc::default())
            .with_batch(1);
        b.apply(Timestamp::new(2), &[Applied::insert(&late)]);
        let third = put(3, 2, Some("x"));
        b.apply(
            Timestamp::new(4),
            &[Applied::insert(&early), Applied::insert(&third)],
        );
        assert_eq!(
            ids(crate::chunked::collect_key_range(&b, Timestamp::new(4), &range).unwrap()),
            vec![0, 2]
        );
        assert_eq!(
            crate::table::scan_chunk(&b, Timestamp::new(4), None, 2)
                .unwrap()
                .resume_after,
            Some(RowId::new(1))
        );
        let (_, row) = a.get_by_key(Timestamp::new(4), &k2).unwrap().unwrap();
        assert_eq!(row.values()[1], Value::Null);
        assert_eq!(
            a.get(Timestamp::new(2), RowId::new(1)).unwrap(),
            match &late.op {
                MutationOp::Put(r) => Some(r.clone()),
                MutationOp::Patch { .. } => unreachable!("test records hold no patches"),
                MutationOp::Delete => None,
            }
        );
        assert_eq!(
            a.key_entries(Timestamp::new(4), &range, None, 1)
                .unwrap()
                .entries,
            vec![(k2.clone(), RowId::new(0))]
        );
        let k3 = Key::encode(&def(), &[Value::Int64(3)]).unwrap();
        assert_eq!(
            a.key_entries_rev(Timestamp::new(4), &range, None, 1)
                .unwrap()
                .entries,
            vec![(k3, RowId::new(2))]
        );
        assert_eq!(
            a.key_entries(Timestamp::new(2), &KeyRange::all(), None, 1)
                .unwrap()
                .entries,
            vec![(
                Key::encode(&def(), &[Value::Int64(1)]).unwrap(),
                RowId::new(1)
            )]
        );
        assert_eq!(crate::table::coverage_of(&a).upper, Timestamp::new(4));
        assert_eq!(a.prune(Timestamp::new(3), 1).stats.versions_removed, 0);
        assert_eq!(crate::table::coverage_of(&a).lower, Timestamp::new(3));
        assert_eq!((a.version_count(), a.key_count()), (3, 3));
        assert!(!a.supports_updates());
    }
}
