//! The durable state: catalog, latest committed rows and high-water marks (ADR 0001, 0004).

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{
    CatalogVersion, IndexDef, IndexId, PartitionId, ProjectionDef, ProjectionId, Row, RowId,
    TableDef, TableId, Timestamp, TxnId, Value,
};

use crate::codec::{
    DecodeResult, Reader, Writer, get_index_def, get_projection_def, get_row, get_row_id,
    get_table_def, put_index_def, put_projection_def, put_row, put_row_id, put_table_def, row_len,
};
use crate::meta::{
    CatalogView, DurableMeta, TableMeta, mutation_at, validate_index, validate_meta,
    validate_projection,
};
use crate::record::{CatalogChange, CommitRecord, MutationOp, Record, RowMutation};
use crate::recovery::OwnedPrev;

/// One table's durable state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableState {
    /// Definition.
    pub def: TableDef,
    /// Commit timestamp of the `create_table`.
    pub created_at: Timestamp,
    /// Next `RowId` sequence of partition 0.
    pub next_sequence: u64,
    /// Live rows: latest version and its commit timestamp.
    pub rows: BTreeMap<RowId, (Timestamp, Row)>,
    /// Primary key index, derived from `rows` and never persisted.
    pk: BTreeMap<Value, RowId>,
}

impl TableState {
    pub(crate) fn new(def: TableDef, created_at: Timestamp) -> Self {
        Self {
            def,
            created_at,
            next_sequence: 0,
            rows: BTreeMap::new(),
            pk: BTreeMap::new(),
        }
    }

    /// The row holding `key`, if any.
    pub fn row_by_key(&self, key: &Value) -> Option<RowId> {
        self.pk.get(key).copied()
    }

    /// Loads a row read from a component file (recovery). Returns `false`, changing nothing,
    /// if the `RowId` or the primary key is already present.
    pub(crate) fn load_row(&mut self, id: RowId, ts: Timestamp, row: Row) -> bool {
        let key = self.def.key_of(&row).clone();
        if self.rows.contains_key(&id) || self.pk.contains_key(&key) {
            return false;
        }
        self.pk.insert(key, id);
        self.rows.insert(id, (ts, row));
        true
    }
}

/// Catalog, latest rows and counters at `visible_ts`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DurableState {
    /// Last applied commit timestamp.
    pub visible_ts: Timestamp,
    /// Current catalog version.
    pub catalog_version: CatalogVersion,
    /// Tables by id.
    pub tables: BTreeMap<TableId, TableState>,
    /// Next transaction id; 0 in the empty state.
    pub next_txn_id: TxnId,
    /// Projection definitions with their creation timestamps (contents are never persisted).
    pub projections: BTreeMap<ProjectionId, (ProjectionDef, Timestamp)>,
    /// Index definitions with their creation timestamps (bitmaps are never persisted).
    pub indexes: BTreeMap<IndexId, (IndexDef, Timestamp)>,
}

impl CatalogView for DurableState {
    fn visible_ts(&self) -> Timestamp {
        self.visible_ts
    }
    fn catalog_version(&self) -> CatalogVersion {
        self.catalog_version
    }
    fn table_count(&self) -> usize {
        self.tables.len()
    }
    fn table(&self, id: TableId) -> Option<(&TableDef, Timestamp)> {
        self.tables.get(&id).map(|t| (&t.def, t.created_at))
    }
    fn has_table_named(&self, name: &str) -> bool {
        self.tables.values().any(|t| t.def.name == name)
    }
    fn projections(&self) -> &BTreeMap<ProjectionId, (ProjectionDef, Timestamp)> {
        &self.projections
    }
    fn indexes(&self) -> &BTreeMap<IndexId, (IndexDef, Timestamp)> {
        &self.indexes
    }
}

impl DurableState {
    /// The meta state (catalog and counters, no rows) of this state.
    pub fn meta(&self) -> DurableMeta {
        DurableMeta {
            visible_ts: self.visible_ts,
            catalog_version: self.catalog_version,
            next_txn_id: self.next_txn_id,
            tables: self
                .tables
                .iter()
                .map(|(id, t)| {
                    let meta = TableMeta {
                        def: t.def.clone(),
                        created_at: t.created_at,
                        next_sequence: t.next_sequence,
                    };
                    (*id, meta)
                })
                .collect(),
            projections: self.projections.clone(),
            indexes: self.indexes.clone(),
        }
    }

    /// The state a checkpoint of `header` and `source` holds: the header's catalog and
    /// counters with every table's rows read from `source` in chunks (Phase 10 spec, "Shadow
    /// validator": a validator attached to a running engine starts from it).
    ///
    /// # Errors
    ///
    /// Errors of the source, unchanged.
    pub fn from_source(
        header: &DurableMeta,
        source: &mut dyn crate::CheckpointSource,
    ) -> nexdb_core::Result<Self> {
        let mut tables = BTreeMap::new();
        for (&id, meta) in &header.tables {
            let mut table = TableState::new(meta.def.clone(), meta.created_at);
            table.next_sequence = meta.next_sequence;
            let mut after = None;
            loop {
                let chunk = source.next_chunk(id, after)?;
                for (row_id, ts, row) in chunk.rows {
                    // `get`: the source is not validated (an invalid row has no key).
                    if let Some(key) = row.values().get(table.def.primary_key.index()) {
                        table.pk.insert(key.clone(), row_id);
                    }
                    table.rows.insert(row_id, (ts, row));
                }
                match chunk.resume_after {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            tables.insert(id, table);
        }
        Ok(Self {
            visible_ts: header.visible_ts,
            catalog_version: header.catalog_version,
            tables,
            next_txn_id: header.next_txn_id,
            projections: header.projections.clone(),
            indexes: header.indexes.clone(),
        })
    }

    /// Checks a record against this state: the meta rules of [`DurableMeta::validate`] plus
    /// the row-level rules (no delete of a missing row, no primary key change, no duplicate
    /// primary key). The error names the offending mutation (table, `RowId`, key) and the
    /// violated rule.
    pub fn validate(&self, record: &Record) -> Result<(), String> {
        validate_meta(self, record)?;
        let Record::Commit(c) = record else {
            return Ok(());
        };
        self.validate_rows(c, |_| true).map(|_| ())
    }

    /// The row-level rules of [`DurableState::validate`] for the mutations of `c` whose table
    /// `applies`, against this state with the record's own context (review 13a-3: a key freed
    /// by a delete in the record may be inserted by another of its mutations; two puts of one
    /// new key are a duplicate). The meta rules must have passed. Returns, per mutation, the
    /// superseded version (`None` for an insert or a skipped table).
    pub(crate) fn validate_rows(
        &self,
        c: &CommitRecord,
        applies: impl Fn(TableId) -> bool,
    ) -> Result<Vec<Option<OwnedPrev>>, String> {
        let mut prevs = Vec::with_capacity(c.mutations.len());
        let mut removed: BTreeMap<TableId, BTreeSet<&Value>> = BTreeMap::new();
        let mut added: Vec<(&TableState, &RowMutation, &Value)> = Vec::new();
        for m in &c.mutations {
            if !applies(m.table) {
                prevs.push(None);
                continue;
            }
            let table = &self.tables[&m.table];
            let existing = table.rows.get(&m.row_id);
            let prev = existing.map(|(_, old)| OwnedPrev {
                len: u32::try_from(row_len(old)).unwrap_or(u32::MAX),
                key: table.def.key_of(old).clone(),
            });
            prevs.push(prev);
            match (&m.op, existing) {
                (MutationOp::Put(row), existing) => {
                    let key = table.def.key_of(row);
                    match existing {
                        Some((_, old)) if table.def.key_of(old) != key => {
                            return Err(format!(
                                "{}: primary key changed (was {:?})",
                                mutation_at(&table.def, m, None),
                                table.def.key_of(old)
                            ));
                        }
                        Some(_) => {}
                        None => added.push((table, m, key)),
                    }
                }
                (MutationOp::Delete, Some((_, old))) => {
                    removed
                        .entry(m.table)
                        .or_default()
                        .insert(table.def.key_of(old));
                }
                (MutationOp::Delete, None) => {
                    return Err(format!(
                        "{}: delete of a missing row",
                        mutation_at(&table.def, m, None)
                    ));
                }
            }
        }
        let mut seen = BTreeSet::new();
        for (table, m, key) in added {
            let taken = table.pk.contains_key(key)
                && !removed.get(&m.table).is_some_and(|r| r.contains(key));
            if taken || !seen.insert((m.table, key)) {
                return Err(format!(
                    "{}: duplicate primary key",
                    mutation_at(&table.def, m, None)
                ));
            }
        }
        Ok(prevs)
    }

    /// Applies a record that passed [`DurableState::validate`].
    ///
    /// # Panics
    ///
    /// Panics if the record references a missing table or row (it was not validated).
    pub fn apply(&mut self, record: &Record) {
        let ts = record.commit_ts();
        match record {
            Record::Commit(c) => {
                self.next_txn_id = self.next_txn_id.max(TxnId::new(c.txn_id.get() + 1));
                self.apply_rows(c, |_| true);
            }
            Record::Catalog(c) => {
                self.catalog_version = c.catalog_version;
                match &c.change {
                    CatalogChange::CreateTable(def) => {
                        self.tables.insert(def.id, TableState::new(def.clone(), ts));
                    }
                    CatalogChange::CreateProjection(def) => {
                        self.projections.insert(def.id, (def.clone(), ts));
                    }
                    CatalogChange::CreateIndex(def) => {
                        self.indexes.insert(def.id, (def.clone(), ts));
                    }
                }
            }
        }
        self.visible_ts = ts;
    }

    /// Applies the mutations of `c` whose table `applies` (rows and `next_sequence`), after
    /// [`DurableState::validate_rows`] passed for them.
    ///
    /// # Panics
    ///
    /// Panics if a mutation references a missing table or row (it was not validated).
    pub(crate) fn apply_rows(&mut self, c: &CommitRecord, applies: impl Fn(TableId) -> bool) {
        let ts = c.commit_ts;
        for m in c.mutations.iter().filter(|m| applies(m.table)) {
            let table = self.tables.get_mut(&m.table).expect("validated table");
            table.next_sequence = table.next_sequence.max(m.row_id.sequence + 1);
            let key_of = |row: &Row| table.def.key_of(row).clone();
            match &m.op {
                MutationOp::Put(row) => {
                    if let Some((_, old)) = table.rows.insert(m.row_id, (ts, row.clone())) {
                        let old_key = key_of(&old);
                        table.pk.remove(&old_key);
                    }
                    let key = key_of(row);
                    table.pk.insert(key, m.row_id);
                }
                MutationOp::Delete => {
                    let (_, old) = table.rows.remove(&m.row_id).expect("validated row");
                    let old_key = key_of(&old);
                    table.pk.remove(&old_key);
                }
            }
        }
    }

    /// Validates then applies.
    pub fn validate_and_apply(&mut self, record: &Record) -> Result<(), String> {
        self.validate(record)?;
        self.apply(record);
        Ok(())
    }

    /// Encodes the state for a checkpoint (deterministic).
    pub fn encode(&self, w: &mut Writer) {
        w.u64(self.visible_ts.get());
        w.u64(self.catalog_version.get());
        w.u64(self.next_txn_id.get());
        w.len(self.tables.len());
        for t in self.tables.values() {
            put_table_def(w, &t.def);
            w.u64(t.created_at.get());
            w.u64(t.next_sequence);
            w.len(t.rows.len());
            for (id, (ts, row)) in &t.rows {
                put_row_id(w, *id);
                w.u64(ts.get());
                put_row(w, row);
            }
        }
        w.len(self.projections.len());
        for (def, created_at) in self.projections.values() {
            put_projection_def(w, def);
            w.u64(created_at.get());
        }
        w.len(self.indexes.len());
        for (def, created_at) in self.indexes.values() {
            put_index_def(w, def);
            w.u64(created_at.get());
        }
    }

    /// Decodes and validates a checkpointed state, rebuilding the primary key index.
    pub fn decode(r: &mut Reader<'_>) -> DecodeResult<Self> {
        let visible_ts = Timestamp::new(r.u64()?);
        let catalog_version = CatalogVersion::new(r.u64()?);
        let next_txn_id = TxnId::new(r.u64()?);
        let n = r.count(20)?;
        let mut tables = BTreeMap::new();
        for i in 0..n {
            let def = get_table_def(r)?;
            if def.id.get() as usize != i {
                return Err(format!("table id {} at position {i}", def.id));
            }
            def.validate().map_err(|e| e.to_string())?;
            let created_at = Timestamp::new(r.u64()?);
            if created_at > visible_ts {
                return Err(format!("table {} created after the checkpoint", def.id));
            }
            let mut table = TableState::new(def, created_at);
            table.next_sequence = r.u64()?;
            let rows = r.count(21)?;
            for _ in 0..rows {
                let id = get_row_id(r)?;
                let ts = Timestamp::new(r.u64()?);
                let row = get_row(r)?;
                if id.partition_id != PartitionId::ZERO {
                    return Err(format!("{id:?}: partition is not 0"));
                }
                if table
                    .rows
                    .last_key_value()
                    .is_some_and(|(last, _)| *last >= id)
                {
                    return Err(format!("{id:?}: rows not sorted"));
                }
                if ts <= created_at || ts > visible_ts {
                    return Err(format!(
                        "{id:?}: commit_ts {ts} outside the table's lifetime"
                    ));
                }
                table
                    .def
                    .check_row(&row)
                    .map_err(|e| format!("{id:?}: {e}"))?;
                if table
                    .pk
                    .insert(table.def.key_of(&row).clone(), id)
                    .is_some()
                {
                    return Err(format!("{id:?}: duplicate primary key"));
                }
                table.next_sequence = table.next_sequence.max(id.sequence + 1);
                table.rows.insert(id, (ts, row));
            }
            tables.insert(table.def.id, table);
        }
        let mut state = Self {
            visible_ts,
            catalog_version,
            tables,
            next_txn_id,
            projections: BTreeMap::new(),
            indexes: BTreeMap::new(),
        };
        let n = r.count(15)?;
        for _ in 0..n {
            let def = get_projection_def(r)?;
            let created_at = Timestamp::new(r.u64()?);
            if created_at > visible_ts {
                return Err(format!(
                    "projection {} created after the checkpoint",
                    def.id
                ));
            }
            validate_projection(&state, &def, Some(created_at))?;
            state.projections.insert(def.id, (def, created_at));
        }
        let n = r.count(15)?;
        for _ in 0..n {
            let def = get_index_def(r)?;
            let created_at = Timestamp::new(r.u64()?);
            if created_at > visible_ts {
                return Err(format!("index {} created after the checkpoint", def.id));
            }
            validate_index(&state, &def, Some(created_at))?;
            state.indexes.insert(def.id, (def, created_at));
        }
        let ddl = state.tables.len() + state.projections.len() + state.indexes.len();
        if state.catalog_version.get() != ddl as u64 {
            return Err(format!(
                "catalog version {} but {ddl} DDL statements",
                state.catalog_version
            ));
        }
        let mut created: Vec<Timestamp> = state.tables.values().map(|t| t.created_at).collect();
        created.extend(state.projections.values().map(|(_, ts)| *ts));
        created.extend(state.indexes.values().map(|(_, ts)| *ts));
        created.sort();
        if created.windows(2).any(|w| w[0] == w[1]) {
            return Err("two DDL statements share a commit timestamp".to_owned());
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{CatalogRecord, CommitRecord, RowMutation};
    use nexdb_core::{
        ColumnDef, ColumnId, DataType, IndexDef, IndexId, ProjectionDef, ProjectionId,
    };

    fn create(ts: u64, id: u32, name: &str) -> Record {
        create_at_version(ts, id, u64::from(id) + 1, name)
    }

    fn create_at_version(ts: u64, id: u32, version: u64, name: &str) -> Record {
        Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(ts),
            catalog_version: CatalogVersion::new(version),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::new(id),
                name: name.to_owned(),
                columns: vec![
                    ColumnDef {
                        name: "k".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "v".to_owned(),
                        data_type: DataType::Int64,
                        nullable: true,
                    },
                ],
                primary_key: ColumnId::ZERO,
            }),
        })
    }

    fn row(k: i64, v: i64) -> Row {
        Row::new(vec![Value::Int64(k), Value::Int64(v)])
    }

    fn put(seq: u64, k: i64, v: i64) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(PartitionId::ZERO, seq),
            op: MutationOp::Put(row(k, v)),
        }
    }

    fn delete(seq: u64) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(PartitionId::ZERO, seq),
            op: MutationOp::Delete,
        }
    }

    fn commit(ts: u64, txn: u64, mutations: Vec<RowMutation>) -> Record {
        Record::Commit(CommitRecord {
            commit_ts: Timestamp::new(ts),
            txn_id: TxnId::new(txn),
            catalog_version: CatalogVersion::new(1),
            mutations,
        })
    }

    fn base() -> DurableState {
        let mut s = DurableState::default();
        s.validate_and_apply(&create(1, 0, "t")).unwrap();
        s.validate_and_apply(&commit(2, 5, vec![put(0, 1, 0), put(3, 2, 0)]))
            .unwrap();
        s
    }

    #[test]
    fn apply_tracks_rows_and_high_water_marks() {
        let s = base();
        assert_eq!(s.visible_ts, Timestamp::new(2));
        assert_eq!(s.next_txn_id, TxnId::new(6));
        let t = &s.tables[&TableId::ZERO];
        assert_eq!(t.next_sequence, 4);
        assert_eq!(
            t.row_by_key(&Value::Int64(2)),
            Some(RowId::new(PartitionId::ZERO, 3))
        );
        assert_eq!(t.created_at, Timestamp::new(1));
    }

    #[test]
    fn validation_rules() {
        let s = base();
        let err = |r: Record| s.validate(&r).unwrap_err();
        assert!(err(commit(4, 1, vec![put(9, 9, 0)])).contains("commit_ts"));
        assert!(err(commit(3, 1, vec![])).contains("without mutations"));
        assert!(err(commit(3, 1, vec![put(9, 9, 0), put(8, 8, 0)])).contains("sorted"));
        assert!(err(commit(3, 1, vec![put(9, 1, 0)])).contains("duplicate primary key"));
        assert!(
            err(commit(3, 1, vec![put(8, 7, 0), put(9, 7, 0)])).contains("duplicate primary key")
        );
        assert!(err(commit(3, 1, vec![put(0, 5, 0)])).contains("primary key changed"));
        assert!(err(commit(3, 1, vec![delete(7)])).contains("missing row"));
        let mut wrong_cv = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut wrong_cv {
            c.catalog_version = CatalogVersion::new(2);
        }
        assert!(err(wrong_cv).contains("catalog version"));
        let mut other_partition = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut other_partition {
            c.mutations[0].row_id.partition_id = PartitionId::new(1);
        }
        assert!(err(other_partition).contains("partition"));
        assert!(err(create(3, 0, "u")).contains("catalog version"));
        assert!(err(create_at_version(3, 0, 2, "u")).contains("table id"));
        assert!(err(create(3, 1, "t")).contains("exists"));
        // Delete and re-insert of a key in one record is fine.
        assert!(
            s.validate(&commit(3, 1, vec![delete(0), put(9, 1, 0)]))
                .is_ok()
        );
    }

    #[test]
    fn checkpoint_encoding_round_trips_and_validates() {
        let s = base();
        let mut w = Writer::new();
        s.encode(&mut w);
        let bytes = w.into_bytes();
        let mut again = Writer::new();
        s.encode(&mut again);
        assert_eq!(bytes, again.into_bytes(), "deterministic");
        let mut r = Reader::new(&bytes);
        assert_eq!(DurableState::decode(&mut r).unwrap(), s);
        r.finish().unwrap();
    }

    #[test]
    fn checkpoint_decode_rejects_inconsistent_state() {
        let mut s = base();
        s.tables.get_mut(&TableId::ZERO).unwrap().rows.insert(
            RowId::new(PartitionId::ZERO, 9),
            (Timestamp::new(2), row(1, 1)),
        );
        let mut w = Writer::new();
        s.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .contains("duplicate")
        );

        let mut s = base();
        s.visible_ts = Timestamp::new(1);
        let mut w = Writer::new();
        s.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .contains("lifetime")
        );

        let decode_err = |s: &DurableState| {
            let mut w = Writer::new();
            s.encode(&mut w);
            DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap_err()
        };
        let mut s = base();
        let mut table = s.tables.remove(&TableId::ZERO).unwrap();
        table.def.id = TableId::new(3);
        s.tables.insert(TableId::new(3), table);
        assert!(decode_err(&s).contains("table id"));

        let mut s = base();
        s.tables.get_mut(&TableId::ZERO).unwrap().created_at = Timestamp::new(5);
        assert!(decode_err(&s).contains("created after"));
    }

    #[test]
    fn projections_are_validated_and_checkpointed() {
        let mut s = base();
        let proj = |id: u32, name: &str, cols: Vec<u16>| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(3),
                catalog_version: CatalogVersion::new(2),
                change: CatalogChange::CreateProjection(ProjectionDef {
                    id: ProjectionId::new(id),
                    name: name.to_owned(),
                    table: TableId::ZERO,
                    columns: cols.into_iter().map(ColumnId::new).collect(),
                }),
            })
        };
        assert!(
            s.validate(&proj(1, "p", vec![1]))
                .unwrap_err()
                .contains("projection id")
        );
        assert!(
            s.validate(&proj(0, "p", vec![]))
                .unwrap_err()
                .contains("no columns")
        );
        assert!(
            s.validate(&proj(0, "p", vec![1, 1]))
                .unwrap_err()
                .contains("duplicate")
        );
        assert!(
            s.validate(&proj(0, "p", vec![7]))
                .unwrap_err()
                .contains("out of range")
        );
        s.validate_and_apply(&proj(0, "p", vec![1, 0])).unwrap();
        assert_eq!(s.catalog_version, CatalogVersion::new(2));
        let mut w = Writer::new();
        s.encode(&mut w);
        let decoded = DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap();
        assert_eq!(decoded, s);
        let mut bad = s.clone();
        bad.catalog_version = CatalogVersion::new(5);
        let mut w = Writer::new();
        bad.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .contains("DDL statements")
        );
    }

    #[test]
    fn indexes_are_validated_and_checkpointed() {
        let mut s = base();
        let index = |id: u32, name: &str, column: u16| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(3),
                catalog_version: CatalogVersion::new(2),
                change: CatalogChange::CreateIndex(IndexDef {
                    id: IndexId::new(id),
                    name: name.to_owned(),
                    table: TableId::ZERO,
                    column: ColumnId::new(column),
                }),
            })
        };
        let err = |r: Record| s.validate(&r).unwrap_err();
        assert!(err(index(1, "i", 0)).contains("index id"));
        assert!(err(index(0, "", 0)).contains("empty"));
        assert!(err(index(0, "i", 1)).contains("NOT NULL"));
        assert!(err(index(0, "i", 7)).contains("out of range"));
        s.validate_and_apply(&index(0, "i", 0)).unwrap();
        assert_eq!(s.catalog_version, CatalogVersion::new(2));
        let mut w = Writer::new();
        s.encode(&mut w);
        let decoded = DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap();
        assert_eq!(decoded, s);
        let mut bad = s.clone();
        bad.indexes.get_mut(&IndexId::ZERO).unwrap().1 = Timestamp::new(1);
        let mut w = Writer::new();
        bad.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .contains("before its table")
        );
    }

    #[test]
    fn decode_raises_next_sequence_defensively() {
        let mut s = base();
        s.tables.get_mut(&TableId::ZERO).unwrap().next_sequence = 0;
        let mut w = Writer::new();
        s.encode(&mut w);
        let decoded = DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap();
        assert_eq!(decoded.tables[&TableId::ZERO].next_sequence, 4);
    }

    #[test]
    fn row_level_errors_name_table_row_and_key() {
        let s = base();
        let err = |r: Record| s.validate(&r).unwrap_err();
        assert_eq!(
            err(commit(3, 1, vec![put(9, 1, 0)])),
            "table 0 \"t\", RowId(0:9), key Int64(1): duplicate primary key"
        );
        assert_eq!(
            err(commit(3, 1, vec![put(0, 5, 0)])),
            "table 0 \"t\", RowId(0:0), key Int64(5): primary key changed (was Int64(1))"
        );
        assert_eq!(
            err(commit(3, 1, vec![delete(7)])),
            "table 0 \"t\", RowId(0:7), key unknown: delete of a missing row"
        );
        let mut bad_row = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut bad_row {
            c.mutations[0].op = MutationOp::Put(Row::new(vec![Value::Int64(9)]));
        }
        assert!(err(bad_row).starts_with("table 0 \"t\", RowId(0:9), key Int64(9): row has 1"));
    }

    /// Phase 10: the meta state keeps every rule that needs no rows and drops the row-level
    /// ones; its apply tracks the same catalog and counters as the full state.
    #[test]
    fn meta_validation_drops_only_row_level_rules() {
        let s = base();
        let meta = s.meta();
        let row_level = [
            commit(3, 1, vec![put(9, 1, 0)]),
            commit(3, 1, vec![put(8, 7, 0), put(9, 7, 0)]),
            commit(3, 1, vec![put(0, 5, 0)]),
            commit(3, 1, vec![delete(7)]),
        ];
        for r in &row_level {
            assert!(s.validate(r).is_err());
            assert_eq!(meta.validate(r), Ok(()), "{r:?}");
        }
        let mut other_partition = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut other_partition {
            c.mutations[0].row_id.partition_id = PartitionId::new(1);
        }
        let mut unknown_table = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut unknown_table {
            c.mutations[0].table = TableId::new(4);
        }
        let mut bad_row = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut bad_row {
            c.mutations[0].op = MutationOp::Put(Row::new(vec![Value::Null, Value::Null]));
        }
        let meta_level = [
            (commit(4, 1, vec![put(9, 9, 0)]), "commit_ts"),
            (commit(3, 1, vec![]), "without mutations"),
            (commit(3, 1, vec![put(9, 9, 0), put(8, 8, 0)]), "sorted"),
            (other_partition, "partition"),
            (unknown_table, "unknown table"),
            (bad_row, "NULL"),
            (create(3, 0, "u"), "catalog version"),
            (create_at_version(3, 0, 2, "u"), "table id"),
            (create_at_version(3, 1, 2, "t"), "exists"),
        ];
        for (r, expected) in &meta_level {
            let full = s.validate(r).unwrap_err();
            let meta_err = meta.validate(r).unwrap_err();
            assert!(
                meta_err.contains(expected),
                "{meta_err}, expected {expected}"
            );
            assert_eq!(full, meta_err, "both states apply the same meta rules");
        }

        let mut s = DurableState::default();
        let mut meta = DurableMeta::default();
        for r in [
            create(1, 0, "t"),
            commit(2, 5, vec![put(0, 1, 0), put(3, 2, 0)]),
            commit(3, 2, vec![delete(0), put(9, 1, 0)]),
            create_at_version(4, 1, 2, "u"),
        ] {
            s.validate_and_apply(&r).unwrap();
            meta.validate_and_apply(&r).unwrap();
            assert_eq!(meta, s.meta());
        }
        assert_eq!(meta.next_txn_id, TxnId::new(6));
        assert_eq!(meta.tables[&TableId::ZERO].next_sequence, 10);
    }
}
