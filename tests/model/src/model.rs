//! The model state, transactions and their semantics.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use nexdb_core::{
    CatalogVersion, ColumnId, ConflictTarget, Error, Key, KeyRange, Result, Row, RowId, Snapshot,
    TableDef, TableDefInput, TableId, Timestamp, Value,
};

#[derive(Clone, Debug)]
struct CatalogEntry {
    commit_ts: Timestamp,
    version: CatalogVersion,
    def: TableDef,
}

#[derive(Clone, Debug)]
struct Version {
    commit_ts: Timestamp,
    /// `None` is a tombstone.
    row: Option<Row>,
}

#[derive(Clone, Debug, Default)]
struct TableState {
    next_sequence: u64,
    /// Version chains with strictly ascending `commit_ts`.
    rows: BTreeMap<RowId, Vec<Version>>,
}

/// The reference model.
#[derive(Clone, Debug, Default)]
pub struct Model {
    visible_ts: Timestamp,
    /// Append-only table DDL history, ascending catalog version.
    catalog: Vec<CatalogEntry>,
    /// Other DDL (projections): commit timestamp and the catalog version it produced.
    other_ddl: Vec<(Timestamp, CatalogVersion)>,
    tables: BTreeMap<TableId, TableState>,
}

/// Net effect of a transaction's writes to one row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum WriteOp {
    Insert(Row),
    Update(Row),
    Delete,
}

/// An open transaction. Owned by the caller; many can be open and interleaved.
#[derive(Clone, Debug)]
pub struct ModelTxn {
    snapshot: Snapshot,
    writes: BTreeMap<(TableId, RowId), WriteOp>,
}

impl Model {
    /// Creates an empty model.
    pub fn new() -> Self {
        Self::default()
    }

    /// Latest commit timestamp.
    pub fn visible_ts(&self) -> Timestamp {
        self.visible_ts
    }

    fn catalog_version_at(&self, ts: Timestamp) -> CatalogVersion {
        let tables = self
            .catalog
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .map(|e| e.version);
        let other = self
            .other_ddl
            .iter()
            .take_while(|(t, _)| *t <= ts)
            .map(|(_, v)| *v);
        tables.chain(other).max().unwrap_or(CatalogVersion::ZERO)
    }

    fn latest_catalog_version(&self) -> CatalogVersion {
        self.catalog_version_at(self.visible_ts)
    }

    /// Records a DDL statement that the model does not interpret (a projection): it consumes a
    /// commit timestamp and a catalog version, so snapshots stay aligned with the engine.
    pub fn record_other_ddl(&mut self) -> Timestamp {
        let commit_ts = self.visible_ts.next();
        let version = self.latest_catalog_version().next();
        self.other_ddl.push((commit_ts, version));
        self.visible_ts = commit_ts;
        commit_ts
    }

    fn catalog_entries(&self, version: CatalogVersion) -> impl Iterator<Item = &CatalogEntry> {
        self.catalog
            .iter()
            .take_while(move |e| e.version <= version)
    }

    /// Table `table`'s newest definition at or below `version` (Phase 16: one entry per
    /// definition).
    fn table_def(&self, version: CatalogVersion, table: TableId) -> Result<&TableDef> {
        // The catalog is in version order: the newest entry at or below `version`.
        self.catalog
            .iter()
            .rev()
            .find(|e| e.version <= version && e.def.id == table)
            .map(|e| &e.def)
            .ok_or(Error::UnknownTable { table })
    }

    /// The table's definition at `ts`, if it exists then.
    pub fn table_def_at(&self, table: TableId, ts: Timestamp) -> Option<TableDef> {
        self.table_def(self.catalog_version_at(ts), table)
            .ok()
            .cloned()
    }

    /// Committed rows of a table at `ts`, as the definition at `ts` reads them (Phase 16:
    /// rows stored before an `ADD COLUMN` read its default, a dropped slot `Null`).
    fn committed_at(&self, table: TableId, ts: Timestamp) -> BTreeMap<RowId, Row> {
        let Some(state) = self.tables.get(&table) else {
            return BTreeMap::new();
        };
        let def = self.table_def(self.catalog_version_at(ts), table).ok();
        state
            .rows
            .iter()
            .filter_map(|(id, chain)| {
                let visible = chain.iter().rev().find(|v| v.commit_ts <= ts)?;
                let row = visible.row.as_ref()?;
                Some((
                    *id,
                    def.map_or(row.clone(), |d| d.conform(row).into_owned()),
                ))
            })
            .collect()
    }

    /// Phase 16: `ADD`, `RENAME` or `DROP COLUMN` of `table` (auto-commit DDL). Consumes a
    /// commit timestamp and a catalog version. The model does not know representations:
    /// histories drop only columns no projection or index references.
    ///
    /// # Errors
    ///
    /// `UnknownTable`; `InvalidSchema` (as `TableDef::evolve`).
    pub fn alter_table(
        &mut self,
        table: TableId,
        change: &nexdb_core::SchemaChange,
    ) -> Result<Timestamp> {
        let latest = self.latest_catalog_version();
        let commit_ts = self.visible_ts.next();
        let version = latest.next();
        let def = self
            .table_def(latest, table)?
            .evolve(change, commit_ts, version.get())?;
        self.catalog.push(CatalogEntry {
            commit_ts,
            version,
            def,
        });
        self.visible_ts = commit_ts;
        Ok(commit_ts)
    }

    /// Creates a table (auto-commit DDL). Consumes a commit timestamp.
    pub fn create_table(&mut self, input: TableDefInput) -> Result<(TableId, Timestamp)> {
        let id = TableId::new(u32::try_from(self.tables.len()).unwrap());
        let def = TableDef {
            id,
            name: input.name,
            columns: input.columns,
            primary_key: input.primary_key,
            storage: Default::default(),
            evolution: Default::default(),
        };
        def.validate()?;
        if self.catalog.iter().any(|e| e.def.name == def.name) {
            return Err(Error::TableExists { name: def.name });
        }
        let commit_ts = self.visible_ts.next();
        let version = self.latest_catalog_version().next();
        self.catalog.push(CatalogEntry {
            commit_ts,
            version,
            def,
        });
        self.tables.insert(id, TableState::default());
        self.visible_ts = commit_ts;
        Ok((id, commit_ts))
    }

    /// Begins a transaction at the current `visible_ts`.
    pub fn begin(&self) -> ModelTxn {
        ModelTxn {
            snapshot: Snapshot {
                read_ts: self.visible_ts,
                catalog_version: self.catalog_version_at(self.visible_ts),
            },
            writes: BTreeMap::new(),
        }
    }

    /// Committed state of a table at `ts`, checked against the catalog at `ts`.
    pub fn scan_at(&self, table: TableId, ts: Timestamp) -> Result<Vec<(RowId, Row)>> {
        self.table_def(self.catalog_version_at(ts), table)?;
        Ok(self.committed_at(table, ts).into_iter().collect())
    }

    /// Versions committed exactly at `ts`, in `(TableId, RowId)` order; `None` is a tombstone.
    pub fn writes_at(&self, ts: Timestamp) -> Vec<(TableId, RowId, Option<Row>)> {
        let mut out = Vec::new();
        for (table, state) in &self.tables {
            for (id, chain) in &state.rows {
                if let Some(v) = chain.iter().find(|v| v.commit_ts == ts) {
                    out.push((*table, *id, v.row.clone()));
                }
            }
        }
        out
    }

    /// Each live row at `ts` with the commit timestamp of its visible version, checked against
    /// the catalog at `ts`.
    pub fn versions_at(
        &self,
        table: TableId,
        ts: Timestamp,
    ) -> Result<Vec<(RowId, Timestamp, Row)>> {
        let def = self.table_def(self.catalog_version_at(ts), table)?;
        let Some(state) = self.tables.get(&table) else {
            return Ok(Vec::new());
        };
        Ok(state
            .rows
            .iter()
            .filter_map(|(id, chain)| {
                let v = chain.iter().rev().find(|v| v.commit_ts <= ts)?;
                let row = v.row.as_ref()?;
                Some((*id, v.commit_ts, def.conform(row).into_owned()))
            })
            .collect())
    }

    /// Committed rows at `ts` with key in `range`, ordered by key (Phase 3 semantics).
    pub fn scan_range_at(
        &self,
        table: TableId,
        ts: Timestamp,
        range: &KeyRange,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = self.table_def(self.catalog_version_at(ts), table)?;
        Ok(in_key_order(def, self.scan_at(table, ts)?, range))
    }

    /// Discards a transaction.
    pub fn abort(&mut self, txn: ModelTxn) {
        drop(txn);
    }

    /// Commits a transaction. Returns `Ok(None)` for a transaction with an empty write set.
    pub fn commit(&mut self, txn: ModelTxn) -> Result<Option<Timestamp>> {
        if txn.writes.is_empty() {
            return Ok(None);
        }
        let read_ts = txn.snapshot.read_ts;
        let newer_than_read = |table: TableId, id: RowId| {
            self.tables[&table]
                .rows
                .get(&id)
                .is_some_and(|chain| chain.iter().any(|v| v.commit_ts > read_ts))
        };

        // Step 2: row conflicts, in (TableId, RowId) order.
        for ((table, id), op) in &txn.writes {
            if matches!(op, WriteOp::Update(_) | WriteOp::Delete) && newer_than_read(*table, *id) {
                return Err(Error::WriteConflict {
                    table: *table,
                    target: ConflictTarget::Row(*id),
                });
            }
        }

        // Step 3: key conflicts, in (TableId, key) order.
        let mut inserted_keys = BTreeSet::new();
        for ((table, _), op) in &txn.writes {
            if let WriteOp::Insert(row) = op {
                let def = self.table_def(txn.snapshot.catalog_version, *table)?;
                inserted_keys.insert((*table, key_values(def, row)));
            }
        }
        for (table, key) in inserted_keys {
            let def = self.table_def(txn.snapshot.catalog_version, table)?;
            let conflict = self.tables[&table].rows.iter().any(|(id, chain)| {
                self.key_of_row(def, table, *id) == key
                    && chain.iter().any(|v| v.commit_ts > read_ts)
            });
            if conflict {
                // The model orders keys by value; the error carries the encoded key.
                return Err(Error::WriteConflict {
                    table,
                    target: ConflictTarget::Key(Key::encode(def, &key)?),
                });
            }
        }

        // Phase 16 (ADR 0020): a writer whose snapshot predates an ADD or DROP of a table it
        // put rows into fails (after the conflict checks, as the engine).
        let latest = self.latest_catalog_version();
        for ((table, _), op) in &txn.writes {
            if matches!(op, WriteOp::Delete) {
                continue;
            }
            let def = self.table_def(latest, *table)?;
            if def.evolution.shape_version > txn.snapshot.catalog_version.get() {
                return Err(Error::SchemaChanged { table: *table });
            }
        }

        // Step 4: apply.
        let commit_ts = self.visible_ts.next();
        for ((table, id), op) in txn.writes {
            let row = match op {
                WriteOp::Insert(row) | WriteOp::Update(row) => Some(row),
                WriteOp::Delete => None,
            };
            let state = self.tables.get_mut(&table).unwrap();
            state
                .rows
                .entry(id)
                .or_default()
                .push(Version { commit_ts, row });
        }
        self.visible_ts = commit_ts;
        Ok(Some(commit_ts))
    }

    /// The fixed key of a committed row: the key of its first version, which is an insert.
    fn key_of_row(&self, def: &TableDef, table: TableId, id: RowId) -> Vec<Value> {
        let first = &self.tables[&table].rows[&id][0];
        key_values(def, first.row.as_ref().unwrap())
    }

    /// Checks the model's structural invariants. Panics on violation.
    pub fn check_invariants(&self) {
        let last = self
            .catalog
            .last()
            .map_or(CatalogVersion::ZERO, |e| e.version);
        for (table, state) in &self.tables {
            let entry = self.catalog.iter().find(|e| e.def.id == *table).unwrap();
            let def = self.table_def(last, *table).unwrap();
            for (id, chain) in &state.rows {
                assert!(!chain.is_empty(), "{id:?}: empty version chain");
                assert!(
                    chain[0].row.is_some(),
                    "{id:?}: first version is a tombstone"
                );
                assert!(
                    id.sequence < state.next_sequence,
                    "{id:?}: sequence not allocated"
                );
                assert!(
                    chain[0].commit_ts > entry.commit_ts,
                    "{id:?}: version predates its table"
                );
                assert!(
                    chain.windows(2).all(|w| w[0].commit_ts < w[1].commit_ts),
                    "{id:?}: versions not ascending"
                );
                assert!(
                    chain.last().unwrap().commit_ts <= self.visible_ts,
                    "{id:?}: version after visible_ts"
                );
                let key = self.key_of_row(def, *table, *id);
                for v in chain {
                    if let Some(row) = &v.row {
                        assert_eq!(key_values(def, row), key, "{id:?}: key changed");
                    }
                }
            }
            let mut ts = Timestamp::ZERO;
            while ts <= self.visible_ts {
                let live = self.committed_at(*table, ts);
                let keys: BTreeSet<Vec<Value>> =
                    live.values().map(|r| key_values(def, r)).collect();
                assert_eq!(
                    keys.len(),
                    live.len(),
                    "table {table}: duplicate key at {ts}"
                );
                ts = ts.next();
            }
        }
    }
}

impl ModelTxn {
    /// The transaction's snapshot.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
    }

    /// Resolves a table name in the snapshot's catalog.
    pub fn table(&self, m: &Model, name: &str) -> Result<TableId> {
        m.catalog_entries(self.snapshot.catalog_version)
            .find(|e| e.def.name == name)
            .map(|e| e.def.id)
            .ok_or_else(|| Error::UnknownTableName {
                name: name.to_owned(),
            })
    }

    /// The overlaid view of a table: committed state at `read_ts` plus this transaction's writes.
    pub fn scan(&self, m: &Model, table: TableId) -> Result<Vec<(RowId, Row)>> {
        m.table_def(self.snapshot.catalog_version, table)?;
        let mut rows = m.committed_at(table, self.snapshot.read_ts);
        for ((t, id), op) in &self.writes {
            if *t != table {
                continue;
            }
            match op {
                WriteOp::Insert(row) | WriteOp::Update(row) => {
                    rows.insert(*id, row.clone());
                }
                WriteOp::Delete => {
                    rows.remove(id);
                }
            }
        }
        Ok(rows.into_iter().collect())
    }

    /// The overlaid rows with key in `range`, ordered by key (Phase 3 semantics): catalog
    /// check, then bound types, then an empty range returns no rows.
    pub fn scan_range(
        &self,
        m: &Model,
        table: TableId,
        range: &KeyRange,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        Ok(in_key_order(def, self.scan(m, table)?, range))
    }

    /// The row with this id in the overlaid view.
    pub fn get(&self, m: &Model, table: TableId, id: RowId) -> Result<Option<Row>> {
        Ok(self
            .scan(m, table)?
            .into_iter()
            .find(|(r, _)| *r == id)
            .map(|(_, row)| row))
    }

    /// The row with this primary key (one value per key column) in the overlaid view.
    ///
    /// # Errors
    ///
    /// As `Key::encode` for a key of the wrong arity or types (the engine's checks).
    pub fn get_by_pk(
        &self,
        m: &Model,
        table: TableId,
        key: &[Value],
    ) -> Result<Option<(RowId, Row)>> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        Key::encode(def, key)?;
        Ok(self
            .scan(m, table)?
            .into_iter()
            .find(|(_, row)| key_values(def, row) == key))
    }

    /// Inserts a row, allocating a new `RowId`. A failed insert has no effect.
    pub fn insert(&mut self, m: &mut Model, table: TableId, row: Row) -> Result<RowId> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        def.check_row(&row)?;
        if self.get_by_pk(m, table, &key_values(def, &row))?.is_some() {
            return Err(Error::DuplicateKey { table });
        }
        let state = m.tables.get_mut(&table).unwrap();
        let id = RowId::new(state.next_sequence);
        state.next_sequence += 1;
        self.writes.insert((table, id), WriteOp::Insert(row));
        Ok(id)
    }

    /// Like [`ModelTxn::insert`], but with a caller-given `RowId` (to mirror engine-assigned ids
    /// when replaying a concurrent history). The id must be unused in the table; the table's
    /// sequence counter advances past it.
    ///
    /// # Panics
    ///
    /// Panics if the id was already used.
    pub fn insert_as(&mut self, m: &mut Model, table: TableId, id: RowId, row: Row) -> Result<()> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        def.check_row(&row)?;
        if self.get_by_pk(m, table, &key_values(def, &row))?.is_some() {
            return Err(Error::DuplicateKey { table });
        }
        let state = m.tables.get_mut(&table).unwrap();
        assert!(
            !state.rows.contains_key(&id) && !self.writes.contains_key(&(table, id)),
            "{id:?} reused"
        );
        state.next_sequence = state.next_sequence.max(id.sequence + 1);
        self.writes.insert((table, id), WriteOp::Insert(row));
        Ok(())
    }

    /// Replaces a visible row. The primary key must not change. A failed update has no effect.
    pub fn update(&mut self, m: &Model, table: TableId, id: RowId, row: Row) -> Result<()> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        let Some(current) = self.get(m, table, id)? else {
            return Err(Error::RowNotFound { table, row: id });
        };
        def.check_row(&row)?;
        if key_values(def, &row) != key_values(def, &current) {
            return Err(Error::PrimaryKeyChanged { table, row: id });
        }
        let op = match self.writes.get(&(table, id)) {
            Some(WriteOp::Insert(_)) => WriteOp::Insert(row),
            _ => WriteOp::Update(row),
        };
        self.writes.insert((table, id), op);
        Ok(())
    }

    /// Deletes a visible row. A failed delete has no effect.
    pub fn delete(&mut self, m: &Model, table: TableId, id: RowId) -> Result<()> {
        if self.get(m, table, id)?.is_none() {
            return Err(Error::RowNotFound { table, row: id });
        }
        if let Some(WriteOp::Insert(_)) = self.writes.get(&(table, id)) {
            self.writes.remove(&(table, id));
        } else {
            self.writes.insert((table, id), WriteOp::Delete);
        }
        Ok(())
    }

    /// Phase 22: replaces `columns` of a visible row (`Txn::update_columns` on the model: the
    /// row with those slots replaced). A failed patch has no effect.
    ///
    /// # Errors
    ///
    /// The engine's, in its order: `InvalidSchema` for no changes or an unknown, dropped or
    /// repeated slot; `RowNotFound` for a row that is not visible; then per change
    /// `PrimaryKeyChanged` for a key slot, `NullViolation` or `TypeMismatch` for its value.
    pub fn update_columns(
        &mut self,
        m: &Model,
        table: TableId,
        id: RowId,
        columns: &[(ColumnId, Value)],
    ) -> Result<()> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        if columns.is_empty() {
            return Err(Error::InvalidSchema {
                message: "update_columns without changes".to_owned(),
            });
        }
        let mut seen = BTreeSet::new();
        for (c, _) in columns {
            if c.index() >= def.columns.len() || def.is_dropped(*c) || !seen.insert(*c) {
                return Err(Error::InvalidSchema {
                    message: format!("update_columns of an unknown, dropped or repeated slot {c}"),
                });
            }
        }
        let Some(current) = self.get(m, table, id)? else {
            return Err(Error::RowNotFound { table, row: id });
        };
        for (c, v) in columns {
            if def.is_key_column(*c) {
                return Err(Error::PrimaryKeyChanged { table, row: id });
            }
            match v {
                Value::Null if !def.columns[c.index()].nullable => {
                    return Err(Error::NullViolation { column: *c });
                }
                Value::Null => {}
                v if !def.columns[c.index()].data_type.admits(v) => {
                    return Err(Error::TypeMismatch { column: *c });
                }
                _ => {}
            }
        }
        let mut values = current.values().to_vec();
        for (c, v) in columns {
            values[c.index()] = v.clone();
        }
        self.update(m, table, id, Row::new(values))
    }

    /// Phase 22: the overlaid rows whose key lies between bounds on key prefixes, ordered by
    /// key, decided on value tuples (`Vec<Value>` order of a key's first components),
    /// independently of the key encoding: an included lower prefix `p` admits keys whose
    /// first `|p|` values are at least `p`, an excluded one those above `p`; an included
    /// upper prefix those at most `p`, an excluded one those below `p`.
    ///
    /// # Errors
    ///
    /// `UnknownTable` for a table outside the snapshot's catalog.
    ///
    /// # Panics
    ///
    /// Panics for a prefix that is empty or longer than the key (the histories draw neither).
    pub fn scan_key_bounds(
        &self,
        m: &Model,
        table: TableId,
        lower: Bound<&[Value]>,
        upper: Bound<&[Value]>,
    ) -> Result<Vec<(RowId, Row)>> {
        let def = m.table_def(self.snapshot.catalog_version, table)?;
        let head = |k: &[Value], p: &[Value]| -> std::cmp::Ordering {
            assert!(!p.is_empty() && p.len() <= k.len(), "a key prefix");
            k[..p.len()].cmp(p)
        };
        let mut rows: Vec<(Vec<Value>, RowId, Row)> = self
            .scan(m, table)?
            .into_iter()
            .map(|(id, row)| (key_values(def, &row), id, row))
            .filter(|(k, _, _)| match lower {
                Bound::Unbounded => true,
                Bound::Included(p) => head(k, p).is_ge(),
                Bound::Excluded(p) => head(k, p).is_gt(),
            })
            .filter(|(k, _, _)| match upper {
                Bound::Unbounded => true,
                Bound::Included(p) => head(k, p).is_le(),
                Bound::Excluded(p) => head(k, p).is_lt(),
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(rows.into_iter().map(|(_, id, row)| (id, row)).collect())
    }

    #[cfg(test)]
    fn write_op(&self, table: TableId, id: RowId) -> Option<&WriteOp> {
        self.writes.get(&(table, id))
    }
}

/// The model's key of a row: its key columns' values in key order. The model orders keys as
/// these tuples (`Vec<Value>` order), not by their encoding.
pub fn key_values(def: &TableDef, row: &Row) -> Vec<Value> {
    def.primary_key
        .iter()
        .map(|c| row.values()[c.index()].clone())
        .collect()
}

/// The rows with key in `range`, ordered by key. Membership is decided on the encoded key (the
/// range is one of encoded keys); the order is the model's tuple order.
fn in_key_order(def: &TableDef, rows: Vec<(RowId, Row)>, range: &KeyRange) -> Vec<(RowId, Row)> {
    if range.is_empty() {
        return Vec::new();
    }
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter(|(_, row)| range.contains(&def.key_of(row)))
        .collect();
    rows.sort_by_key(|(_, row)| key_values(def, row));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexdb_core::{ColumnDef, ColumnId, DataType};

    fn kv() -> TableDefInput {
        TableDefInput {
            name: "kv".to_owned(),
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
            primary_key: vec![ColumnId::ZERO],
        }
    }

    fn row(k: i64, v: i64) -> Row {
        Row::new(vec![Value::Int64(k), Value::Int64(v)])
    }

    fn setup() -> (Model, TableId) {
        let mut m = Model::new();
        let (t, ts) = m.create_table(kv()).unwrap();
        assert_eq!(ts, Timestamp::new(1));
        (m, t)
    }

    /// Commits one row with key `k` and returns its id.
    fn seed_row(m: &mut Model, t: TableId, k: i64) -> RowId {
        let mut tx = m.begin();
        let id = tx.insert(m, t, row(k, 0)).unwrap();
        m.commit(tx).unwrap();
        id
    }

    #[test]
    fn create_table_rules() {
        let (mut m, t) = setup();
        assert_eq!(t, TableId::ZERO);
        assert_eq!(
            m.create_table(kv()),
            Err(Error::TableExists {
                name: "kv".to_owned()
            })
        );
        let mut bad = kv();
        bad.name = "bad".to_owned();
        bad.primary_key = vec![ColumnId::new(1)];
        assert!(matches!(
            m.create_table(bad),
            Err(Error::InvalidSchema { .. })
        ));
        assert_eq!(m.visible_ts(), Timestamp::new(1));
        m.check_invariants();
    }

    #[test]
    fn begin_snapshot() {
        let m = Model::new();
        assert_eq!(m.begin().snapshot().read_ts, Timestamp::ZERO);
        assert_eq!(m.begin().snapshot().catalog_version, CatalogVersion::ZERO);
        let (m, _) = setup();
        let s = m.begin().snapshot();
        assert_eq!(
            (s.read_ts, s.catalog_version),
            (Timestamp::new(1), CatalogVersion::new(1))
        );
    }

    #[test]
    fn transition_insert_then_update_stays_insert() {
        let (mut m, t) = setup();
        let mut tx = m.begin();
        let id = tx.insert(&mut m, t, row(1, 1)).unwrap();
        tx.update(&m, t, id, row(1, 2)).unwrap();
        assert_eq!(tx.write_op(t, id), Some(&WriteOp::Insert(row(1, 2))));
    }

    #[test]
    fn transition_insert_then_delete_cancels() {
        let (mut m, t) = setup();
        let mut tx = m.begin();
        let id = tx.insert(&mut m, t, row(1, 1)).unwrap();
        tx.delete(&m, t, id).unwrap();
        assert_eq!(tx.write_op(t, id), None);
        assert_eq!(m.commit(tx), Ok(None));
        let mut tx = m.begin();
        assert_eq!(
            tx.insert(&mut m, t, row(1, 1)).unwrap().sequence,
            1,
            "sequence stays consumed"
        );
    }

    #[test]
    fn transition_update_update_and_update_delete() {
        let (mut m, t) = setup();
        let id = seed_row(&mut m, t, 1);
        let mut tx = m.begin();
        tx.update(&m, t, id, row(1, 5)).unwrap();
        tx.update(&m, t, id, row(1, 6)).unwrap();
        assert_eq!(tx.write_op(t, id), Some(&WriteOp::Update(row(1, 6))));
        tx.delete(&m, t, id).unwrap();
        assert_eq!(tx.write_op(t, id), Some(&WriteOp::Delete));
        assert_eq!(
            tx.update(&m, t, id, row(1, 7)),
            Err(Error::RowNotFound { table: t, row: id })
        );
        assert_eq!(
            tx.delete(&m, t, id),
            Err(Error::RowNotFound { table: t, row: id })
        );
        assert_eq!(
            tx.write_op(t, id),
            Some(&WriteOp::Delete),
            "failed writes have no effect"
        );
    }

    #[test]
    fn write_validation() {
        let (mut m, t) = setup();
        let id = seed_row(&mut m, t, 1);
        let mut tx = m.begin();
        assert_eq!(
            tx.insert(&mut m, t, row(1, 9)),
            Err(Error::DuplicateKey { table: t })
        );
        assert_eq!(
            tx.update(&m, t, id, row(2, 0)),
            Err(Error::PrimaryKeyChanged { table: t, row: id })
        );
        assert!(matches!(
            tx.insert(&mut m, t, Row::new(vec![Value::Null, Value::Null])),
            Err(Error::NullViolation { .. })
        ));
        let missing = RowId::new(99);
        assert_eq!(
            tx.delete(&m, t, missing),
            Err(Error::RowNotFound {
                table: t,
                row: missing
            })
        );
        assert_eq!(m.commit(tx), Ok(None), "only failed writes: read-only");
    }

    #[test]
    fn delete_then_reinsert_gets_new_row_id() {
        let (mut m, t) = setup();
        let id = seed_row(&mut m, t, 1);
        let mut tx = m.begin();
        tx.delete(&m, t, id).unwrap();
        let id2 = tx.insert(&mut m, t, row(1, 2)).unwrap();
        assert_ne!(id, id2);
        assert_eq!(
            tx.get_by_pk(&m, t, &[Value::Int64(1)]).unwrap(),
            Some((id2, row(1, 2)))
        );
        assert!(m.commit(tx).unwrap().is_some());
        m.check_invariants();
    }

    #[test]
    fn commit_row_conflict() {
        let (mut m, t) = setup();
        let id = seed_row(&mut m, t, 1);
        let mut a = m.begin();
        let mut b = m.begin();
        a.update(&m, t, id, row(1, 1)).unwrap();
        b.delete(&m, t, id).unwrap();
        assert!(m.commit(a).unwrap().is_some());
        assert_eq!(
            m.commit(b),
            Err(Error::WriteConflict {
                table: t,
                target: ConflictTarget::Row(id)
            })
        );
    }

    #[test]
    fn commit_key_conflict() {
        let (mut m, t) = setup();
        let mut a = m.begin();
        let mut b = m.begin();
        a.insert(&mut m, t, row(7, 0)).unwrap();
        b.insert(&mut m, t, row(7, 1)).unwrap();
        assert!(m.commit(a).unwrap().is_some());
        assert_eq!(
            m.commit(b),
            Err(Error::WriteConflict {
                table: t,
                target: ConflictTarget::Key(
                    Key::encode(
                        &m.table_def_at(t, m.visible_ts()).unwrap(),
                        &[Value::Int64(7)]
                    )
                    .unwrap()
                )
            })
        );
    }

    #[test]
    fn row_conflict_reported_before_key_conflict_and_lowest_first() {
        let (mut m, t) = setup();
        let r1 = seed_row(&mut m, t, 1);
        let r2 = seed_row(&mut m, t, 2);
        let mut a = m.begin();
        a.update(&m, t, r2, row(2, 1)).unwrap();
        a.update(&m, t, r1, row(1, 1)).unwrap();
        a.insert(&mut m, t, row(9, 0)).unwrap();
        let mut b = m.begin();
        b.update(&m, t, r1, row(1, 2)).unwrap();
        b.update(&m, t, r2, row(2, 2)).unwrap();
        b.insert(&mut m, t, row(9, 1)).unwrap();
        m.commit(a).unwrap();
        assert_eq!(
            m.commit(b),
            Err(Error::WriteConflict {
                table: t,
                target: ConflictTarget::Row(r1)
            })
        );
    }

    #[test]
    fn failed_commit_leaves_state_unchanged() {
        let (mut m, t) = setup();
        let id = seed_row(&mut m, t, 1);
        let mut a = m.begin();
        let mut b = m.begin();
        a.update(&m, t, id, row(1, 1)).unwrap();
        b.update(&m, t, id, row(1, 2)).unwrap();
        b.insert(&mut m, t, row(5, 5)).unwrap();
        m.commit(a).unwrap();
        let before = m.scan_at(t, m.visible_ts()).unwrap();
        let ts = m.visible_ts();
        assert!(m.commit(b).is_err());
        assert_eq!(m.visible_ts(), ts);
        assert_eq!(m.scan_at(t, ts).unwrap(), before);
    }

    #[test]
    fn accessors_expose_versions() {
        let (mut m, t) = setup();
        let a = seed_row(&mut m, t, 1);
        let mut tx = m.begin();
        tx.delete(&m, t, a).unwrap();
        let b = tx.insert(&mut m, t, row(2, 0)).unwrap();
        m.commit(tx).unwrap();
        assert_eq!(
            m.writes_at(Timestamp::new(2)),
            vec![(t, a, Some(row(1, 0)))]
        );
        assert_eq!(
            m.writes_at(Timestamp::new(3)),
            vec![(t, a, None), (t, b, Some(row(2, 0)))]
        );
        assert_eq!(
            m.versions_at(t, Timestamp::new(2)).unwrap(),
            vec![(a, Timestamp::new(2), row(1, 0))]
        );
        assert_eq!(
            m.versions_at(t, Timestamp::new(3)).unwrap(),
            vec![(b, Timestamp::new(3), row(2, 0))]
        );
        assert!(m.versions_at(t, Timestamp::ZERO).is_err());
    }

    #[test]
    fn insert_as_mirrors_given_ids() {
        let (mut m, t) = setup();
        let mut tx = m.begin();
        let id = RowId::new(7);
        tx.insert_as(&mut m, t, id, row(1, 1)).unwrap();
        assert_eq!(
            tx.insert_as(&mut m, t, RowId::new(8), row(1, 2)),
            Err(Error::DuplicateKey { table: t })
        );
        assert_eq!(tx.insert(&mut m, t, row(2, 2)).unwrap().sequence, 8);
        m.commit(tx).unwrap();
        m.check_invariants();
    }

    #[test]
    fn scan_range_semantics() {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let (mut m, t) = setup();
        let ids: Vec<RowId> = [5, 1, 3].iter().map(|k| seed_row(&mut m, t, *k)).collect();
        let mut tx = m.begin();
        tx.update(&m, t, ids[2], row(3, 9)).unwrap();
        tx.delete(&m, t, ids[1]).unwrap();
        let four = tx.insert(&mut m, t, row(4, 0)).unwrap();
        let def = m.table_def(m.latest_catalog_version(), t).unwrap().clone();
        let range = |l: std::ops::Bound<Value>, u: std::ops::Bound<Value>| {
            KeyRange::from_values(
                &def,
                l.as_ref().map(std::slice::from_ref),
                u.as_ref().map(std::slice::from_ref),
            )
        };
        let all = tx
            .scan_range(&m, t, &range(Unbounded, Unbounded).unwrap())
            .unwrap();
        assert_eq!(
            all,
            vec![(ids[2], row(3, 9)), (four, row(4, 0)), (ids[0], row(5, 0))],
            "key order with overlay"
        );
        let mid = tx
            .scan_range(
                &m,
                t,
                &range(Excluded(Value::Int64(3)), Included(Value::Int64(5))).unwrap(),
            )
            .unwrap();
        assert_eq!(mid, vec![(four, row(4, 0)), (ids[0], row(5, 0))]);
        let empty = range(Excluded(Value::Int64(4)), Excluded(Value::Int64(4))).unwrap();
        assert_eq!(tx.scan_range(&m, t, &empty).unwrap(), vec![]);
        // Phase 22: bound types are checked when the range is encoded.
        assert_eq!(
            range(Included(Value::text("x")), Unbounded),
            Err(Error::TypeMismatch {
                column: ColumnId::ZERO
            })
        );
        assert_eq!(
            range(Unbounded, Included(Value::Null)),
            Err(Error::NullViolation {
                column: ColumnId::ZERO
            })
        );
        let missing = TableId::new(9);
        assert_eq!(
            tx.scan_range(&m, missing, &empty),
            Err(Error::UnknownTable { table: missing }),
            "catalog check first"
        );
        let committed = m
            .scan_range_at(t, m.visible_ts(), &range(Unbounded, Unbounded).unwrap())
            .unwrap();
        assert_eq!(
            committed.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![ids[1], ids[2], ids[0]]
        );
    }

    #[test]
    fn unknown_tables() {
        let (mut m, t) = setup();
        let old = m.begin();
        let mut def = kv();
        def.name = "later".to_owned();
        let (t2, _) = m.create_table(def).unwrap();
        let mut old = old;
        assert_eq!(
            old.table(&m, "later"),
            Err(Error::UnknownTableName {
                name: "later".to_owned()
            })
        );
        assert_eq!(old.table(&m, "kv"), Ok(t));
        assert_eq!(old.scan(&m, t2), Err(Error::UnknownTable { table: t2 }));
        assert_eq!(
            old.insert(&mut m, t2, row(1, 1)),
            Err(Error::UnknownTable { table: t2 })
        );
        assert_eq!(
            m.scan_at(t2, Timestamp::new(1)),
            Err(Error::UnknownTable { table: t2 })
        );
        assert_eq!(m.scan_at(t2, m.visible_ts()), Ok(vec![]));
    }

    #[test]
    fn commit_step_4_applies_and_publishes() {
        let (mut m, t) = setup();
        let mut tx = m.begin();
        let a = tx.insert(&mut m, t, row(1, 0)).unwrap();
        let b = tx.insert(&mut m, t, row(2, 0)).unwrap();
        assert_eq!(m.commit(tx), Ok(Some(Timestamp::new(2))));
        let mut tx = m.begin();
        tx.update(&m, t, a, row(1, 9)).unwrap();
        tx.delete(&m, t, b).unwrap();
        assert_eq!(m.commit(tx), Ok(Some(Timestamp::new(3))));
        assert_eq!(m.visible_ts(), Timestamp::new(3));
        assert_eq!(
            m.scan_at(t, Timestamp::new(2)).unwrap(),
            vec![(a, row(1, 0)), (b, row(2, 0))]
        );
        assert_eq!(
            m.scan_at(t, Timestamp::new(3)).unwrap(),
            vec![(a, row(1, 9))]
        );
        assert_eq!(m.begin().snapshot().read_ts, Timestamp::new(3));
        m.check_invariants();
    }

    #[test]
    fn transitions_from_empty_entry() {
        let (mut m, t) = setup();
        let a = seed_row(&mut m, t, 1);
        let b = seed_row(&mut m, t, 2);
        let mut tx = m.begin();
        tx.update(&m, t, a, row(1, 5)).unwrap();
        tx.delete(&m, t, b).unwrap();
        assert_eq!(tx.write_op(t, a), Some(&WriteOp::Update(row(1, 5))));
        assert_eq!(tx.write_op(t, b), Some(&WriteOp::Delete));
    }

    #[test]
    fn create_table_validates_before_name_check() {
        let (mut m, _) = setup();
        let mut bad = kv();
        bad.primary_key = vec![ColumnId::new(1)];
        assert!(matches!(
            m.create_table(bad),
            Err(Error::InvalidSchema { .. })
        ));
    }

    /// A model with one committed row (key 1, at ts 2) for the invariant tests to corrupt.
    fn corruptible() -> (Model, TableId, RowId) {
        let (mut m, t) = setup();
        let id = seed_row(&mut m, t, 1);
        (m, t, id)
    }

    fn chain(m: &mut Model, t: TableId, id: RowId) -> &mut Vec<Version> {
        m.tables.get_mut(&t).unwrap().rows.get_mut(&id).unwrap()
    }

    #[test]
    #[should_panic(expected = "duplicate key")]
    fn invariant_duplicate_live_key() {
        let (mut m, t, _) = corruptible();
        let state = m.tables.get_mut(&t).unwrap();
        state.next_sequence = 2;
        let version = Version {
            commit_ts: Timestamp::new(2),
            row: Some(row(1, 7)),
        };
        state.rows.insert(RowId::new(1), vec![version]);
        m.check_invariants();
    }

    #[test]
    #[should_panic(expected = "after visible_ts")]
    fn invariant_version_after_visible_ts() {
        let (mut m, t, id) = corruptible();
        chain(&mut m, t, id).push(Version {
            commit_ts: Timestamp::new(9),
            row: None,
        });
        m.check_invariants();
    }

    #[test]
    #[should_panic(expected = "key changed")]
    fn invariant_key_change_in_chain() {
        let (mut m, t, id) = corruptible();
        chain(&mut m, t, id).push(Version {
            commit_ts: Timestamp::new(3),
            row: Some(row(5, 0)),
        });
        m.visible_ts = Timestamp::new(3);
        m.check_invariants();
    }

    #[test]
    #[should_panic(expected = "predates its table")]
    fn invariant_version_predates_table() {
        let (mut m, t, id) = corruptible();
        chain(&mut m, t, id)[0].commit_ts = Timestamp::new(1);
        m.check_invariants();
    }
}
