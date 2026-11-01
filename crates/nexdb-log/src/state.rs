//! The durable state: catalog, latest committed rows and high-water marks (ADR 0001, 0004).

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{
    CatalogVersion, IndexDef, IndexId, PartitionId, ProjectionDef, ProjectionId, Row, RowId,
    TableDef, TableId, Timestamp, TxnId, Value,
};

use crate::codec::{
    DecodeResult, Reader, Writer, get_index_def, get_projection_def, get_row, get_row_id,
    get_table_def, put_index_def, put_projection_def, put_row, put_row_id, put_table_def,
};
use crate::record::{CatalogChange, MutationOp, Record};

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
    fn new(def: TableDef, created_at: Timestamp) -> Self {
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

impl DurableState {
    /// Checks a record against this state. The error names the violated rule.
    pub fn validate(&self, record: &Record) -> Result<(), String> {
        let ts = record.commit_ts();
        if ts != self.visible_ts.next() {
            return Err(format!(
                "commit_ts {ts}, expected {}",
                self.visible_ts.next()
            ));
        }
        match record {
            Record::Commit(c) => {
                if c.catalog_version != self.catalog_version {
                    return Err(format!(
                        "catalog version {}, current {}",
                        c.catalog_version, self.catalog_version
                    ));
                }
                if c.mutations.is_empty() {
                    return Err("commit without mutations".to_owned());
                }
                if !c
                    .mutations
                    .windows(2)
                    .all(|w| (w[0].table, w[0].row_id) < (w[1].table, w[1].row_id))
                {
                    return Err("mutations not strictly sorted by (table, row_id)".to_owned());
                }
                let mut removed: BTreeMap<TableId, BTreeSet<&Value>> = BTreeMap::new();
                let mut added: Vec<(TableId, &Value)> = Vec::new();
                for m in &c.mutations {
                    let table = self
                        .tables
                        .get(&m.table)
                        .ok_or_else(|| format!("unknown table {}", m.table))?;
                    if m.row_id.partition_id != PartitionId::ZERO {
                        return Err(format!("{:?}: partition is not 0", m.row_id));
                    }
                    let existing = table.rows.get(&m.row_id);
                    match (&m.op, existing) {
                        (MutationOp::Put(row), existing) => {
                            table
                                .def
                                .check_row(row)
                                .map_err(|e| format!("{:?}: {e}", m.row_id))?;
                            let key = table.def.key_of(row);
                            match existing {
                                Some((_, old)) if table.def.key_of(old) != key => {
                                    return Err(format!("{:?}: primary key changed", m.row_id));
                                }
                                Some(_) => {}
                                None => added.push((m.table, key)),
                            }
                        }
                        (MutationOp::Delete, Some((_, old))) => {
                            removed
                                .entry(m.table)
                                .or_default()
                                .insert(table.def.key_of(old));
                        }
                        (MutationOp::Delete, None) => {
                            return Err(format!("{:?}: delete of a missing row", m.row_id));
                        }
                    }
                }
                let mut seen = BTreeSet::new();
                for (table, key) in added {
                    let taken = self.tables[&table].pk.contains_key(key)
                        && !removed.get(&table).is_some_and(|r| r.contains(key));
                    if taken || !seen.insert((table, key)) {
                        return Err(format!("duplicate primary key {key:?} in table {table}"));
                    }
                }
                Ok(())
            }
            Record::Catalog(c) => {
                if c.catalog_version != self.catalog_version.next() {
                    return Err(format!(
                        "catalog version {}, expected {}",
                        c.catalog_version,
                        self.catalog_version.next()
                    ));
                }
                match &c.change {
                    CatalogChange::CreateTable(def) => {
                        let next_id = u32::try_from(self.tables.len())
                            .map_err(|_| "too many tables".to_owned())?;
                        if def.id != TableId::new(next_id) {
                            return Err(format!("table id {}, expected {next_id}", def.id));
                        }
                        if self.tables.values().any(|t| t.def.name == def.name) {
                            return Err(format!("table {:?} exists", def.name));
                        }
                        def.validate().map_err(|e| e.to_string())
                    }
                    CatalogChange::CreateProjection(def) => self.validate_projection(def, None),
                    CatalogChange::CreateIndex(def) => self.validate_index(def, None),
                }
            }
        }
    }

    /// Checks a projection definition against the state (ids dense, names unique, table exists
    /// and was created before `created_at` if given).
    fn validate_projection(
        &self,
        def: &ProjectionDef,
        created_at: Option<Timestamp>,
    ) -> Result<(), String> {
        let next_id =
            u32::try_from(self.projections.len()).map_err(|_| "too many projections".to_owned())?;
        if def.id != ProjectionId::new(next_id) {
            return Err(format!("projection id {}, expected {next_id}", def.id));
        }
        if self.projections.values().any(|(p, _)| p.name == def.name) {
            return Err(format!("projection {:?} exists", def.name));
        }
        let table = self
            .tables
            .get(&def.table)
            .ok_or_else(|| format!("unknown table {}", def.table))?;
        if created_at.is_some_and(|ts| ts <= table.created_at) {
            return Err(format!("projection {} created before its table", def.id));
        }
        def.validate(&table.def).map_err(|e| e.to_string())
    }

    /// Checks an index definition against the state (same rules as projections).
    fn validate_index(&self, def: &IndexDef, created_at: Option<Timestamp>) -> Result<(), String> {
        let next_id =
            u32::try_from(self.indexes.len()).map_err(|_| "too many indexes".to_owned())?;
        if def.id != IndexId::new(next_id) {
            return Err(format!("index id {}, expected {next_id}", def.id));
        }
        if self.indexes.values().any(|(i, _)| i.name == def.name) {
            return Err(format!("index {:?} exists", def.name));
        }
        let table = self
            .tables
            .get(&def.table)
            .ok_or_else(|| format!("unknown table {}", def.table))?;
        if created_at.is_some_and(|ts| ts <= table.created_at) {
            return Err(format!("index {} created before its table", def.id));
        }
        def.validate(&table.def).map_err(|e| e.to_string())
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
                for m in &c.mutations {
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
            state.validate_projection(&def, Some(created_at))?;
            state.projections.insert(def.id, (def, created_at));
        }
        let n = r.count(15)?;
        for _ in 0..n {
            let def = get_index_def(r)?;
            let created_at = Timestamp::new(r.u64()?);
            if created_at > visible_ts {
                return Err(format!("index {} created after the checkpoint", def.id));
            }
            state.validate_index(&def, Some(created_at))?;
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
}
