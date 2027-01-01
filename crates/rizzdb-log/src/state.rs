//! The durable state: catalog, latest committed rows and high-water marks (docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md).

use std::collections::BTreeMap;

use rizzdb_core::{
    CatalogVersion, IndexDef, IndexId, Key, Row, RowId, TableDef, TableId, Timestamp, TxnId, Value,
};

use crate::codec::{
    Reader, Writer, get_index_def, get_row, get_row_id, get_table_def, put_index_def, put_row,
    put_row_id, put_table_def, row_len,
};
use crate::meta::{
    CatalogLifecycle, CatalogView, DurableMeta, TableMeta, validate_index, validate_meta,
};
use crate::record::{CatalogChange, CommitRecord, MutationOp, Record};
use crate::recovery::{OwnedPrev, ResolvedRows, RowLookup, validate_commit_rows};

/// One table's durable state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableState {
    /// Definition.
    pub def: TableDef,
    /// Commit timestamp of the `create_table`.
    pub created_at: Timestamp,
    /// Next `RowId` sequence.
    pub next_sequence: u64,
    /// Live rows: latest version and its commit timestamp.
    pub rows: BTreeMap<RowId, (Timestamp, Row)>,
    /// Primary key index (encoded keys, docs/internals/storage-and-wal.md), derived from `rows` and never persisted.
    pk: BTreeMap<Key, RowId>,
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
    pub fn row_by_key(&self, key: &Key) -> Option<RowId> {
        self.pk.get(key).copied()
    }

    /// Loads a row read from a component file (recovery). Returns `false`, changing nothing,
    /// if the `RowId` or the primary key is already present.
    pub(crate) fn load_row(&mut self, id: RowId, ts: Timestamp, row: Row) -> bool {
        let key = self.def.key_of(&row);
        if self.rows.contains_key(&id) || key.as_ref().is_some_and(|k| self.pk.contains_key(k)) {
            return false;
        }
        if let Some(key) = key {
            self.pk.insert(key, id);
        }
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
    /// Index definitions with their creation timestamps (bitmaps are never persisted).
    pub indexes: BTreeMap<IndexId, (IndexDef, Timestamp)>,
    /// Live SQL view definitions keyed by ASCII-lowercased view name.
    pub views: BTreeMap<String, rizzdb_core::ViewDef>,
    /// Live user-created SQL schema names (ASCII-lowercased).
    pub schemas: std::collections::BTreeSet<String>,
    /// Live SQL sequence definitions keyed by ASCII-lowercased canonical key.
    pub sequences: BTreeMap<String, rizzdb_core::SequenceDef>,
    /// User-defined `ENUM` definitions keyed by monotonic `EnumTypeId` (`docs/internals/sql-and-types.md`).
    pub enums: BTreeMap<rizzdb_core::EnumTypeId, rizzdb_core::EnumDef>,
    /// Live object comments (`COMMENT ON`; `docs/internals/mvcc-and-transactions.md`).
    pub comments: BTreeMap<rizzdb_core::CommentTarget, String>,
    /// Readiness and drops of the objects above.
    pub lifecycle: CatalogLifecycle,
}

/// The live rows of a [`DurableState`] as the row reads of [`validate_commit_rows`] (the state
/// is at `ts − 1` for every table the record applies to).
impl RowLookup for DurableState {
    type Error = std::convert::Infallible;

    fn def(&self, table: TableId) -> &TableDef {
        &self.tables[&table].def
    }

    fn live(&self, table: TableId, id: RowId) -> Result<Option<OwnedPrev>, Self::Error> {
        let t = &self.tables[&table];
        Ok(t.rows.get(&id).map(|(ts, old)| OwnedPrev {
            len: u32::try_from(row_len(old)).unwrap_or(u32::MAX),
            key: t.def.key_of(old),
            ts: *ts,
            row: Some(old.clone()),
        }))
    }

    fn key_taken(&self, table: TableId, key: &Key) -> Result<bool, Self::Error> {
        Ok(self.tables[&table].pk.contains_key(key))
    }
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
        self.tables
            .iter()
            .any(|(id, t)| t.def.name == name && !self.lifecycle.table_dropped.contains_key(id))
    }
    fn indexes(&self) -> &BTreeMap<IndexId, (IndexDef, Timestamp)> {
        &self.indexes
    }
    fn enums(&self) -> &BTreeMap<rizzdb_core::EnumTypeId, rizzdb_core::EnumDef> {
        &self.enums
    }
    fn lifecycle(&self) -> &CatalogLifecycle {
        &self.lifecycle
    }
    fn snapshot_meta(&self) -> DurableMeta {
        self.meta()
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
            indexes: self.indexes.clone(),
            views: self.views.clone(),
            schemas: self.schemas.clone(),
            sequences: self.sequences.clone(),
            enums: self.enums.clone(),
            comments: self.comments.clone(),
            lifecycle: self.lifecycle.clone(),
        }
    }

    /// The state a checkpoint of `header` and `source` holds: the header's catalog and
    /// counters with every table's rows read from `source` in chunks (a shadow validator
    /// attached to a running engine starts from it).
    ///
    /// # Errors
    ///
    /// Errors of the source, unchanged.
    pub fn from_source(
        header: &DurableMeta,
        source: &mut dyn crate::CheckpointSource,
    ) -> rizzdb_core::Result<Self> {
        let mut tables = BTreeMap::new();
        for (&id, meta) in &header.tables {
            let mut table = TableState::new(meta.def.clone(), meta.created_at);
            table.next_sequence = meta.next_sequence;
            let mut after = None;
            loop {
                let chunk = source.next_chunk(id, after)?;
                for (row_id, ts, row) in chunk.rows {
                    // Checked: the source is not validated (an invalid row has no key).
                    let values: Option<Vec<Value>> = table
                        .def
                        .primary_key
                        .iter()
                        .map(|c| row.values().get(c.index()).cloned())
                        .collect();
                    if let Some(key) = values.and_then(|v| Key::encode(&table.def, &v).ok()) {
                        table.pk.insert(key, row_id);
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
            indexes: header.indexes.clone(),
            views: header.views.clone(),
            schemas: header.schemas.clone(),
            sequences: header.sequences.clone(),
            enums: header.enums.clone(),
            comments: header.comments.clone(),
            lifecycle: header.lifecycle.clone(),
        })
    }

    /// Checks a record against this state: the meta rules of [`DurableMeta::validate`] plus
    /// the row-level rules (no delete of a missing row, no primary key change, no duplicate
    /// primary key). The error names the offending mutation (table, `RowId`, key) and the
    /// violated rule.
    pub fn validate(&self, record: &Record) -> Result<(), crate::ReplayValidationError> {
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
    ) -> Result<ResolvedRows, crate::ReplayValidationError> {
        let Ok(verdict) = validate_commit_rows(c, applies, self);
        verdict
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
                for op in c.change.ops() {
                    match op {
                        CatalogChange::CreateTable(def) => {
                            self.tables.insert(def.id, TableState::new(def.clone(), ts));
                        }
                        CatalogChange::CreateTableWithIndexes { table, indexes } => {
                            self.tables
                                .insert(table.id, TableState::new(table.clone(), ts));
                            for idx in indexes {
                                self.indexes.insert(idx.id, (idx.clone(), ts));
                                if idx.is_ordered() {
                                    self.lifecycle.index_ready.insert(idx.id, ts);
                                }
                            }
                        }
                        CatalogChange::CreateIndex(def) => {
                            self.indexes.insert(def.id, (def.clone(), ts));
                        }
                        CatalogChange::AlterTable { table, change } => {
                            let t = self.tables.get_mut(table).expect("validated table");
                            t.def = crate::meta::altered(&t.def, change, ts, c.catalog_version);
                        }
                        CatalogChange::CreateView(def) => {
                            self.views
                                .insert(def.name.to_ascii_lowercase(), def.clone());
                        }
                        CatalogChange::DropView { name } => {
                            self.views.remove(&name.to_ascii_lowercase());
                        }
                        CatalogChange::CreateSchema { name } => {
                            self.schemas.insert(name.to_ascii_lowercase());
                        }
                        CatalogChange::DropSchema { name } => {
                            self.schemas.remove(&name.to_ascii_lowercase());
                        }
                        CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                            self.sequences
                                .insert(def.name.to_ascii_lowercase(), def.clone());
                        }
                        CatalogChange::DropSequence { name } => {
                            self.sequences.remove(&name.to_ascii_lowercase());
                        }
                        CatalogChange::RenameIndex { index, name } => {
                            if let Some((def, _)) = self.indexes.get_mut(index) {
                                def.name.clone_from(name);
                            }
                        }
                        CatalogChange::CreateEnum(def) | CatalogChange::AlterEnum(def) => {
                            self.enums.insert(def.id, def.clone());
                        }
                        CatalogChange::SetComment { target, comment } => {
                            crate::meta::apply_comment(
                                &mut self.comments,
                                target,
                                comment.as_deref(),
                            );
                        }
                        CatalogChange::Batch(_) => {
                            unreachable!("nested CatalogChange::Batch rejected by validate_meta")
                        }
                        change => {
                            let applied = self.lifecycle.apply(change, ts);
                            debug_assert!(applied, "a lifecycle change");
                        }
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
            let key_of = |row: &Row| table.def.key_of(row);
            match &m.op {
                MutationOp::Put(row) => {
                    if let Some((_, old)) = table.rows.insert(m.row_id, (ts, row.clone()))
                        && let Some(old_key) = key_of(&old)
                    {
                        table.pk.remove(&old_key);
                    }
                    if let Some(key) = key_of(row) {
                        table.pk.insert(key, m.row_id);
                    }
                }
                MutationOp::Delete => {
                    let (_, old) = table.rows.remove(&m.row_id).expect("validated row");
                    if let Some(old_key) = key_of(&old) {
                        table.pk.remove(&old_key);
                    }
                }
                // Per docs/internals/storage-and-wal.md, the base is the live version (validated: its commit
                // timestamp is `base_ts`), the key unchanged (patches name no key column).
                MutationOp::Patch { slots, .. } => {
                    let (_, base) = table.rows.get(&m.row_id).expect("validated row");
                    let image = crate::recovery::patch_image(&table.def, base, slots);
                    table.rows.insert(m.row_id, (ts, image));
                }
            }
        }
    }

    /// Validates then applies.
    pub fn validate_and_apply(
        &mut self,
        record: &Record,
    ) -> Result<(), crate::ReplayValidationError> {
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
            // The P0 format has no schema evolution (P0 has no ALTER); P1 writes no P0
            // checkpoint outside tests.
            assert_eq!(
                t.def.evolution,
                rizzdb_core::Evolution::default(),
                "a P0 checkpoint cannot record table {}'s schema changes",
                t.def.id
            );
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
        w.len(self.indexes.len());
        for (def, created_at) in self.indexes.values() {
            put_index_def(w, def);
            w.u64(created_at.get());
        }
        // Readiness and drops, each `(id, ts)`; failures follow when non-empty.
        for map in [&self.lifecycle.index_ready, &self.lifecycle.index_dropped] {
            w.len(map.len());
            for (id, ts) in map {
                w.u32(id.get());
                w.u64(ts.get());
            }
        }
        if !self.lifecycle.index_failed.is_empty() {
            w.len(self.lifecycle.index_failed.len());
            for (id, (ts, reason)) in &self.lifecycle.index_failed {
                w.u32(id.get());
                w.u64(ts.get());
                w.str(reason);
            }
        }
    }

    /// Decodes and validates a checkpointed state, rebuilding the primary key index.
    pub fn decode(r: &mut Reader<'_>) -> Result<Self, crate::ReplayValidationError> {
        use crate::ReplayValidationError as E;
        let visible_ts = Timestamp::new(r.u64()?);
        let catalog_version = CatalogVersion::new(r.u64()?);
        let next_txn_id = TxnId::new(r.u64()?);
        let n = r.count(20)?;
        let mut tables = BTreeMap::new();
        for i in 0..n {
            let def = get_table_def(r)?;
            if def.id.get() as usize != i {
                return Err(E::Detail(format!("table id {} at position {i}", def.id)));
            }
            def.validate().map_err(|e| E::Detail(e.to_string()))?;
            let created_at = Timestamp::new(r.u64()?);
            if created_at > visible_ts {
                return Err(E::Detail(format!(
                    "table {} created after the checkpoint",
                    def.id
                )));
            }
            let mut table = TableState::new(def, created_at);
            table.next_sequence = r.u64()?;
            let rows = r.count(17)?;
            for _ in 0..rows {
                let id = get_row_id(r)?;
                let ts = Timestamp::new(r.u64()?);
                let row = get_row(r)?;
                if table
                    .rows
                    .last_key_value()
                    .is_some_and(|(last, _)| *last >= id)
                {
                    return Err(E::Detail(format!("{id:?}: rows not sorted")));
                }
                if ts <= created_at || ts > visible_ts {
                    return Err(E::Detail(format!(
                        "{id:?}: commit_ts {ts} outside the table's lifetime"
                    )));
                }
                table
                    .def
                    .check_row(&row)
                    .map_err(|e| E::Detail(format!("{id:?}: {e}")))?;
                if let Some(key) = table.def.key_of(&row)
                    && table.pk.insert(key, id).is_some()
                {
                    return Err(E::Detail(format!("{id:?}: duplicate primary key")));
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
            indexes: BTreeMap::new(),
            views: BTreeMap::new(),
            schemas: std::collections::BTreeSet::new(),
            sequences: BTreeMap::new(),
            enums: BTreeMap::new(),
            comments: BTreeMap::new(),
            lifecycle: CatalogLifecycle::default(),
        };
        let n = r.count(15)?;
        let mut co_created = std::collections::BTreeSet::new();
        for _ in 0..n {
            let def = get_index_def(r)?;
            let created_at = Timestamp::new(r.u64()?);
            if created_at > visible_ts {
                return Err(E::Detail(format!(
                    "index {} created after the checkpoint",
                    def.id
                )));
            }
            let same_ts_as_table = def.is_ordered()
                && state
                    .tables
                    .get(&def.table)
                    .is_some_and(|t| t.created_at == created_at);
            validate_index(
                &state,
                &def,
                if same_ts_as_table {
                    None
                } else {
                    Some(created_at)
                },
            )?;
            if same_ts_as_table {
                co_created.insert(def.id);
            }
            state.indexes.insert(def.id, (def, created_at));
        }
        // Readiness, failures, and drops, validated as the records would be (in timestamp order,
        // so a drop of a ready or failed index follows its lifecycle step).
        let mut changes: Vec<(Timestamp, CatalogChange)> = Vec::new();
        let n = r.count(12)?;
        for _ in 0..n {
            let index = IndexId::new(r.u32()?);
            changes.push((
                Timestamp::new(r.u64()?),
                CatalogChange::IndexReady { index },
            ));
        }
        let n = r.count(12)?;
        for _ in 0..n {
            let index = IndexId::new(r.u32()?);
            changes.push((Timestamp::new(r.u64()?), CatalogChange::DropIndex { index }));
        }
        if r.remaining() > 0 {
            let n = r.count(16)?;
            if n == 0 {
                return Err(E::Static("empty index_failed section"));
            }
            for _ in 0..n {
                let index = IndexId::new(r.u32()?);
                let ts = Timestamp::new(r.u64()?);
                let reason = r.str()?;
                changes.push((ts, CatalogChange::IndexFailed { index, reason }));
            }
        }
        changes.sort_by_key(|(ts, _)| *ts);
        let mut co_ready = 0usize;
        for (ts, change) in changes {
            if ts > visible_ts {
                return Err(E::Detail(format!("{change:?} after the checkpoint")));
            }
            let created = match &change {
                CatalogChange::DropIndex { index }
                | CatalogChange::IndexReady { index }
                | CatalogChange::IndexFailed { index, .. } => {
                    state.indexes.get(index).map(|(_, t)| *t)
                }
                _ => None,
            };
            let is_co_ready = matches!(&change, CatalogChange::IndexReady { index }
                if co_created.contains(index) && created == Some(ts));
            if is_co_ready {
                co_ready += 1;
            } else if created.is_some_and(|c| ts <= c) {
                return Err(E::Detail(format!(
                    "{change:?} at {ts}, not after its creation"
                )));
            }
            crate::meta::validate_lifecycle(&state, &change, None)?;
            state.lifecycle.apply(&change, ts);
        }
        let ddl = state.tables.len()
            + (state.indexes.len() - co_created.len())
            + (state.lifecycle.len() - co_ready);
        if state.catalog_version.get() != ddl as u64 {
            return Err(E::CatalogVersionCountMismatch {
                version: state.catalog_version,
                ddl_count: ddl,
            });
        }
        let mut created: Vec<Timestamp> = state.tables.values().map(|t| t.created_at).collect();
        created.extend(
            state
                .indexes
                .iter()
                .filter(|(id, _)| !co_created.contains(id))
                .map(|(_, (_, ts))| *ts),
        );
        created.extend(
            state
                .lifecycle
                .index_ready
                .iter()
                .filter(|(id, ts)| {
                    !(co_created.contains(id)
                        && state.indexes.get(id).is_some_and(|(_, c)| *c == **ts))
                })
                .map(|(_, ts)| *ts),
        );
        created.extend(state.lifecycle.index_failed.values().map(|(ts, _)| *ts));
        created.extend(state.lifecycle.index_dropped.values().copied());
        created.sort();
        if created.windows(2).any(|w| w[0] == w[1]) {
            return Err(E::Static("two DDL statements share a commit timestamp"));
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{CatalogRecord, CommitRecord, RowMutation};
    use rizzdb_core::{ColumnDef, ColumnId, DataType, IndexDef, IndexId};

    fn create(ts: u64, id: u32, name: &str) -> Record {
        create_at_version(ts, id, u64::from(id) + 1, name)
    }

    fn create_at_version(ts: u64, id: u32, version: u64, name: &str) -> Record {
        let pk_id = IndexId::new(id);
        let table = TableDef {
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
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(pk_id),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let pk_index = IndexDef {
            id: pk_id,
            name: format!("{name}_pkey"),
            table: TableId::new(id),
            kind: rizzdb_core::IndexKind::ordered_plain(vec![ColumnId::ZERO], vec![false], true),
        };
        Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(ts),
            catalog_version: CatalogVersion::new(version),
            change: CatalogChange::CreateTableWithIndexes {
                table,
                indexes: vec![pk_index],
            },
        })
    }

    fn row(k: i64, v: i64) -> Row {
        Row::new(vec![Value::Int64(k), Value::Int64(v)])
    }

    fn put(seq: u64, k: i64, v: i64) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(seq),
            op: MutationOp::Put(row(k, v)),
        }
    }

    fn delete(seq: u64) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(seq),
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
        let key = Key::encode(&t.def, &[Value::Int64(2)]).unwrap();
        assert_eq!(t.row_by_key(&key), Some(RowId::new(3)));
        assert_eq!(t.created_at, Timestamp::new(1));
    }

    #[test]
    fn validation_rules() {
        let s = base();
        let err = |r: Record| s.validate(&r).unwrap_err().to_string();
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
        assert!(err(create(3, 0, "u")).contains("catalog version"));
        assert!(err(create_at_version(3, 0, 2, "u")).contains("table id"));
        assert!(err(create(3, 1, "t")).contains("exists"));
        // A composite key is a valid `CreateTable` (`validate_meta`).
        let mut composite = create(3, 1, "u");
        if let Record::Catalog(CatalogRecord {
            change: CatalogChange::CreateTable(def),
            ..
        }) = &mut composite
        {
            def.columns[1].nullable = false;
            def.primary_key = vec![ColumnId::ZERO, ColumnId::new(1)];
            assert_eq!(def.validate(), Ok(()));
        }
        assert_eq!(s.validate(&composite), Ok(()));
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
        s.tables
            .get_mut(&TableId::ZERO)
            .unwrap()
            .rows
            .insert(RowId::new(9), (Timestamp::new(2), row(1, 1)));
        let mut w = Writer::new();
        s.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );

        let mut s = base();
        s.visible_ts = Timestamp::new(1);
        let mut w = Writer::new();
        s.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .to_string()
                .contains("lifetime")
        );

        let decode_err = |s: &DurableState| {
            let mut w = Writer::new();
            s.encode(&mut w);
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .to_string()
        };
        let mut s = base();
        let mut table = s.tables.remove(&TableId::ZERO).unwrap();
        table.def.id = TableId::new(3);
        s.tables.insert(TableId::new(3), table);
        assert!(decode_err(&s).contains("table id"));

        let mut s = base();
        s.tables.get_mut(&TableId::ZERO).unwrap().created_at = Timestamp::new(5);
        assert!(decode_err(&s).contains("created after"));

        // A checkpointed table with a composite key decodes, and its key index holds
        // the encoded composite keys.
        let mut s = base();
        let def = &mut s.tables.get_mut(&TableId::ZERO).unwrap().def;
        def.columns[1].nullable = false;
        def.primary_key = vec![ColumnId::new(1), ColumnId::ZERO];
        assert_eq!(def.validate(), Ok(()));
        s.indexes.get_mut(&IndexId::ZERO).unwrap().0.kind = rizzdb_core::IndexKind::ordered_plain(
            vec![ColumnId::new(1), ColumnId::ZERO],
            vec![false, false],
            true,
        );
        let mut w = Writer::new();
        s.encode(&mut w);
        let decoded = DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap();
        let t = &decoded.tables[&TableId::ZERO];
        let key = Key::encode(&t.def, &[Value::Int64(0), Value::Int64(2)]).unwrap();
        assert_eq!(t.row_by_key(&key), Some(RowId::new(3)));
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
                    kind: rizzdb_core::IndexKind::Bitmap {
                        columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(column))],
                    },
                }),
            })
        };
        let err = |r: Record| s.validate(&r).unwrap_err().to_string();
        assert!(err(index(2, "i", 0)).contains("index id"));
        assert!(err(index(1, "", 0)).contains("empty"));
        assert!(err(index(1, "i", 1)).contains("NOT NULL"));
        assert!(err(index(1, "i", 7)).contains("out of range"));
        // A logged bitmap `CreateIndex` whose bands its column's type does not admit
        // (decoded structurally from the log) is invalid at replay, indicating log
        // corruption, just like an invalid ordered index; valid bands pass. Unordered
        // bounds fail at decode (`codec`'s `invalid_band_bounds_fail_at_decode`), so
        // the cases here are well-formed bounds of a type the `Int64` column does not admit.
        let banded = |bounds: Vec<Value>| {
            let mut r = index(1, "b", 0);
            let Record::Catalog(CatalogRecord {
                change: CatalogChange::CreateIndex(def),
                ..
            }) = &mut r
            else {
                unreachable!()
            };
            def.kind = rizzdb_core::IndexKind::Bitmap {
                columns: vec![rizzdb_core::BitmapColumn {
                    column: ColumnId::ZERO,
                    bands: Some(rizzdb_core::Bands::from_decoded(bounds).unwrap()),
                }],
            };
            let bytes = crate::codec::encode_record(&r);
            crate::codec::decode_record(&bytes).unwrap()
        };
        for bad in [
            vec![Value::text("a")],
            vec![Value::date_days(1).unwrap(), Value::date_days(3).unwrap()],
        ] {
            assert!(err(banded(bad.clone())).contains("banded"), "{bad:?}");
        }
        assert_eq!(s.validate(&banded(vec![Value::Int64(1)])), Ok(()));
        s.validate_and_apply(&index(1, "i", 0)).unwrap();
        assert_eq!(s.catalog_version, CatalogVersion::new(2));
        let mut w = Writer::new();
        s.encode(&mut w);
        let decoded = DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap();
        assert_eq!(decoded, s);
        let mut bad = s.clone();
        bad.indexes.get_mut(&IndexId::new(1)).unwrap().1 = Timestamp::new(1);
        let mut w = Writer::new();
        bad.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .to_string()
                .contains("before its table")
        );
    }

    /// Ordered indexes, `IndexReady` and `DropIndex` (docs/internals/indexes-and-segments.md) are validated, applied, counted as DDL statements and checkpointed; a dropped column's
    /// representation no longer blocks `DROP COLUMN`.
    #[test]
    fn lifecycle_changes_are_validated_and_checkpointed() {
        let mut s = base();
        let cat = |ts: u64, version: u64, change: CatalogChange| {
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(ts),
                catalog_version: CatalogVersion::new(version),
                change,
            })
        };
        let ordered = |id: u32, columns: Vec<u16>, unique: bool| {
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(id),
                name: format!("o{id}"),
                table: TableId::ZERO,
                kind: rizzdb_core::IndexKind::ordered_plain(
                    columns.iter().copied().map(ColumnId::new).collect(),
                    vec![false; columns.len()],
                    unique,
                ),
            })
        };
        let err = |s: &DurableState, r: Record| s.validate(&r).unwrap_err().to_string();
        // The ordered rules: not exactly the primary key; superset unique indexes are allowed.
        assert!(err(&s, cat(3, 2, ordered(1, vec![0], false))).contains("exactly the primary key"));
        assert!(s.validate(&cat(3, 2, ordered(1, vec![1, 0], true))).is_ok());
        assert!(err(&s, cat(3, 2, ordered(1, vec![1, 1], false))).contains("repeated"));
        assert!(err(&s, cat(3, 2, ordered(1, vec![], false))).contains("1 to 16"));
        // A nullable column is allowed in an ordered index.
        s.validate_and_apply(&cat(3, 2, ordered(1, vec![1], true)))
            .unwrap();
        s.validate_and_apply(&cat(
            4,
            3,
            CatalogChange::CreateIndex(IndexDef::bitmap(
                IndexId::new(2),
                "b",
                TableId::ZERO,
                ColumnId::ZERO,
            )),
        ))
        .unwrap();
        let ready = |i: u32| CatalogChange::IndexReady {
            index: IndexId::new(i),
        };
        let drop_index = |i: u32| CatalogChange::DropIndex {
            index: IndexId::new(i),
        };
        assert!(err(&s, cat(5, 4, ready(2))).contains("not an ordered index"));
        assert!(err(&s, cat(5, 4, ready(3))).contains("unknown index"));
        assert!(err(&s, cat(5, 4, drop_index(3))).contains("unknown index"));
        // DROP COLUMN of the indexed column is refused while the index lives.
        let drop_v = |ts: u64, version: u64| {
            cat(
                ts,
                version,
                CatalogChange::AlterTable {
                    table: TableId::ZERO,
                    change: rizzdb_core::SchemaChange::DropColumn {
                        column: ColumnId::new(1),
                    },
                },
            )
        };
        assert!(err(&s, drop_v(5, 4)).contains("used by an index"));
        s.validate_and_apply(&cat(5, 4, ready(1))).unwrap();
        assert!(err(&s, cat(6, 5, ready(1))).contains("already ready"));
        s.validate_and_apply(&cat(6, 5, drop_index(1))).unwrap();
        assert!(err(&s, cat(7, 6, drop_index(1))).contains("is dropped"));
        assert!(err(&s, cat(7, 6, ready(1))).contains("is dropped"));
        assert_eq!(s.lifecycle.index_ready[&IndexId::new(1)], Timestamp::new(5));
        assert_eq!(
            s.lifecycle.index_dropped[&IndexId::new(1)],
            Timestamp::new(6)
        );
        assert_eq!(s.catalog_version, CatalogVersion::new(5));
        // The full-state checkpoint round-trips the lifecycle (before the `DROP COLUMN`, which
        // that encoding does not count as a DDL statement).
        let mut w = Writer::new();
        s.encode(&mut w);
        let decoded = DurableState::decode(&mut Reader::new(&w.into_bytes())).unwrap();
        assert_eq!(decoded, s);
        // A readiness at or before its index's creation is refused on decode.
        let mut bad = s.clone();
        bad.lifecycle
            .index_ready
            .insert(IndexId::new(1), Timestamp::new(3));
        let mut w = Writer::new();
        bad.encode(&mut w);
        assert!(
            DurableState::decode(&mut Reader::new(&w.into_bytes()))
                .unwrap_err()
                .to_string()
                .contains("not after its creation")
        );
        // After the drop, the column can be dropped.
        s.validate_and_apply(&drop_v(7, 6)).unwrap();
        // The meta state agrees.
        assert_eq!(s.meta().lifecycle, s.lifecycle);
        assert_eq!(
            s.meta()
                .bitmap_indexes()
                .map(|(i, _)| *i)
                .collect::<Vec<_>>(),
            vec![IndexId::new(2)]
        );

        // `IndexFailed` is valid only on a live unready ordered index, round-trips through
        // `DurableState`, blocks `IndexReady` and duplicate `IndexFailed`, and permits `DropIndex`.
        let mut sf = DurableState::default();
        sf.validate_and_apply(&create(1, 0, "t")).unwrap();
        let ord_def = IndexDef {
            id: IndexId::new(1),
            name: "ord_k".to_owned(),
            table: TableId::ZERO,
            kind: rizzdb_core::IndexKind::ordered_plain(vec![ColumnId::new(1)], vec![false], false),
        };
        let bm_def = IndexDef {
            id: IndexId::new(2),
            name: "bm_k".to_owned(),
            table: TableId::ZERO,
            kind: rizzdb_core::IndexKind::Bitmap {
                columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::ZERO)],
            },
        };
        sf.validate_and_apply(&cat(2, 2, CatalogChange::CreateIndex(ord_def)))
            .unwrap();
        sf.validate_and_apply(&cat(3, 3, CatalogChange::CreateIndex(bm_def)))
            .unwrap();
        let failed = |i: u32| CatalogChange::IndexFailed {
            index: IndexId::new(i),
            reason: "corrupt run".to_owned(),
        };
        assert!(err(&sf, cat(4, 4, failed(2))).contains("not an ordered index"));
        assert!(err(&sf, cat(4, 4, failed(9))).contains("unknown index"));
        sf.validate_and_apply(&cat(4, 4, failed(1))).unwrap();
        assert!(err(&sf, cat(5, 5, failed(1))).contains("already failed"));
        assert!(err(&sf, cat(5, 5, ready(1))).contains("already failed"));
        assert!(err(&sf, drop_v(5, 5)).contains("used by an index"));
        let mut w = Writer::new();
        sf.encode(&mut w);
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        let decoded = DurableState::decode(&mut r).unwrap();
        r.finish().unwrap();
        assert_eq!(decoded, sf);
        sf.validate_and_apply(&cat(5, 5, drop_index(1))).unwrap();
        assert!(err(&sf, cat(6, 6, failed(1))).contains("is dropped"));
        sf.validate_and_apply(&drop_v(6, 6)).unwrap();

        let mut clean_w = Writer::new();
        base().encode(&mut clean_w);
        clean_w.u32(0);
        assert!(
            DurableState::decode(&mut Reader::new(&clean_w.into_bytes()))
                .unwrap_err()
                .to_string()
                .contains("empty index_failed")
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

    fn patch(seq: u64, base_ts: u64, slots: Vec<(u16, Value)>) -> RowMutation {
        RowMutation {
            table: TableId::ZERO,
            row_id: RowId::new(seq),
            op: MutationOp::Patch {
                base_ts: Timestamp::new(base_ts),
                slots: slots
                    .into_iter()
                    .map(|(c, v)| (ColumnId::new(c), v))
                    .collect(),
            },
        }
    }

    /// Code review of items 8c and 8d, L6: a lookup that finds the patched row's version but
    /// does not return its row breaks the `RowLookup::live` contract; the patch is refused as
    /// a rule ("patch whose base row the lookup did not return"), not a panic in recovery.
    #[test]
    fn a_patch_whose_lookup_returns_no_base_row_is_a_violation() {
        struct Rowless(DurableState);
        impl RowLookup for Rowless {
            type Error = std::convert::Infallible;
            fn def(&self, table: TableId) -> &TableDef {
                self.0.def(table)
            }
            fn live(
                &self,
                table: TableId,
                id: RowId,
            ) -> std::result::Result<Option<OwnedPrev>, Self::Error> {
                Ok(self
                    .0
                    .live(table, id)?
                    .map(|prev| OwnedPrev { row: None, ..prev }))
            }
            fn key_taken(
                &self,
                table: TableId,
                key: &Key,
            ) -> std::result::Result<bool, Self::Error> {
                self.0.key_taken(table, key)
            }
        }
        let lookup = Rowless(base());
        let c = commit(3, 1, vec![patch(0, 2, vec![(1, Value::Int64(5))])]);
        let Record::Commit(c) = &c else {
            unreachable!()
        };
        let verdict = crate::recovery::validate_commit_rows(c, |_| true, &lookup).unwrap();
        assert_eq!(
            verdict.unwrap_err().to_string(),
            "table 0 \"t\", RowId(0), key unknown: patch whose base row the lookup did not return"
        );
        // The same lookup serves a put: only a patch needs the base row.
        let c = commit(3, 1, vec![put(5, 9, 0)]);
        let Record::Commit(c) = &c else {
            unreachable!()
        };
        assert!(
            crate::recovery::validate_commit_rows(c, |_| true, &lookup)
                .unwrap()
                .is_ok()
        );
    }

    /// A patch of the live version (docs/internals/storage-and-wal.md) resolves to its after-image
    /// (`ResolvedRows`) and applies; a patch of a missing row, of another version or breaking a
    /// slot rule is a violation naming the mutation; a patch of a row stored before an `ADD`
    /// carries the added slot's default.
    #[test]
    fn patches_resolve_against_the_live_version() {
        let s = base();
        let err = |m: RowMutation| s.validate(&commit(3, 1, vec![m])).unwrap_err().to_string();
        assert_eq!(
            err(patch(9, 2, vec![(1, Value::Int64(5))])),
            "table 0 \"t\", RowId(9), key unknown: patch of a missing row"
        );
        assert_eq!(
            err(patch(0, 1, vec![(1, Value::Int64(5))])),
            "table 0 \"t\", RowId(0), key 1: patch of another version (base_ts 1, live version at 2)"
        );
        assert!(
            err(patch(0, 2, vec![(0, Value::Int64(5))])).ends_with("patch of the key column 0")
        );
        assert!(
            err(patch(0, 2, vec![(2, Value::Int64(5))])).contains("beyond the table's columns")
        );
        assert!(err(patch(0, 2, vec![(1, Value::text("x"))])).contains("patch value"));
        // Slot 1 is nullable: NULL is a value of it.
        let c = commit(
            3,
            1,
            vec![patch(0, 2, vec![(1, Value::Null)]), put(5, 9, 0)],
        );
        let rows = s
            .validate_rows(
                match &c {
                    Record::Commit(c) => c,
                    Record::Catalog(_) => unreachable!(),
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(
            rows.images,
            vec![Some(Row::new(vec![Value::Int64(1), Value::Null])), None]
        );
        let prev = rows.prevs[0].as_ref().unwrap();
        assert_eq!((prev.ts, prev.row.is_some()), (Timestamp::new(2), true));
        assert_eq!(rows.prevs[1], None);
        let mut applied = s.clone();
        applied.validate_and_apply(&c).unwrap();
        let t = &applied.tables[&TableId::ZERO];
        assert_eq!(
            t.rows[&RowId::new(0)],
            (
                Timestamp::new(3),
                Row::new(vec![Value::Int64(1), Value::Null])
            )
        );
        // A later patch names the patched version.
        let next = commit(4, 2, vec![patch(0, 3, vec![(1, Value::Int64(7))])]);
        assert!(applied.validate(&next).is_ok());
        // A row stored before an `ADD`: the image is conformed (the default fills the slot).
        let mut evolved = base();
        evolved
            .validate_and_apply(&Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(3),
                catalog_version: CatalogVersion::new(2),
                change: CatalogChange::AlterTable {
                    table: TableId::ZERO,
                    change: rizzdb_core::SchemaChange::AddColumn {
                        column: ColumnDef {
                            name: "w".to_owned(),
                            data_type: DataType::Int64,
                            nullable: false,
                        },
                        default: Value::Int64(42),
                    },
                },
            }))
            .unwrap();
        let mut c = commit(4, 1, vec![patch(3, 2, vec![(1, Value::Int64(8))])]);
        if let Record::Commit(c) = &mut c {
            c.catalog_version = CatalogVersion::new(2);
        }
        let mut null = commit(4, 1, vec![patch(3, 2, vec![(2, Value::Null)])]);
        if let Record::Commit(c) = &mut null {
            c.catalog_version = CatalogVersion::new(2);
        }
        assert!(
            evolved
                .validate(&null)
                .unwrap_err()
                .to_string()
                .contains("patch value Null")
        );
        evolved.validate_and_apply(&c).unwrap();
        assert_eq!(
            evolved.tables[&TableId::ZERO].rows[&RowId::new(3)].1,
            Row::new(vec![Value::Int64(2), Value::Int64(8), Value::Int64(42)])
        );
    }

    #[test]
    fn row_level_errors_name_table_row_and_key() {
        let s = base();
        let err = |r: Record| s.validate(&r).unwrap_err().to_string();
        assert_eq!(
            err(commit(3, 1, vec![put(9, 1, 0)])),
            "table 0 \"t\", RowId(9), key Int64(1): duplicate primary key"
        );
        assert_eq!(
            err(commit(3, 1, vec![put(0, 5, 0)])),
            "table 0 \"t\", RowId(0), key Int64(5): primary key changed (was 1)"
        );
        assert_eq!(
            err(commit(3, 1, vec![delete(7)])),
            "table 0 \"t\", RowId(7), key unknown: delete of a missing row"
        );
        let mut bad_row = commit(3, 1, vec![put(9, 9, 0)]);
        if let Record::Commit(c) = &mut bad_row {
            c.mutations[0].op = MutationOp::Put(Row::new(vec![Value::Int64(9)]));
        }
        assert!(err(bad_row).starts_with("table 0 \"t\", RowId(9), key Int64(9): row has 1"));
    }

    /// The meta state keeps every rule that needs no rows and drops the row-level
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
                meta_err.to_string().contains(expected),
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
