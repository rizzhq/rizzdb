//! The row-free durable meta state (Phase 10 spec, "Checkpoints from a pinned snapshot"):
//! catalog, high-water marks and `visible_ts`. It is what [`crate::Durable`] validates records
//! against and the header of every checkpoint.

use std::collections::BTreeMap;

use nexdb_core::{
    CatalogVersion, ColumnId, IndexDef, IndexId, ProjectionDef, ProjectionId, TableDef, TableId,
    Timestamp, TxnId, Value,
};

use crate::record::{CatalogChange, MutationOp, Record, RowMutation};

/// One table's meta state: everything of a [`crate::TableState`] except its rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableMeta {
    /// Definition.
    pub def: TableDef,
    /// Commit timestamp of the `create_table`.
    pub created_at: Timestamp,
    /// Next `RowId` sequence.
    pub next_sequence: u64,
}

/// Catalog and counters at `visible_ts`, without rows; also the checkpoint header.
///
/// Validation keeps every record rule that needs no rows (dense `commit_ts`, catalog version,
/// the catalog-record rules, known tables, non-empty strictly sorted mutations,
/// `check_row`). The row-level rules (delete of a missing row, changed or duplicate primary
/// key) are checked only by [`crate::DurableState`]: at recovery, by the shadow validator and
/// by the test support's `MirroredDurable` (ADR 0017 amendment 8).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DurableMeta {
    /// Last applied commit timestamp.
    pub visible_ts: Timestamp,
    /// Current catalog version.
    pub catalog_version: CatalogVersion,
    /// Next transaction id; 0 in the empty state.
    pub next_txn_id: TxnId,
    /// Tables by id.
    pub tables: BTreeMap<TableId, TableMeta>,
    /// Projection definitions with their creation timestamps.
    pub projections: BTreeMap<ProjectionId, (ProjectionDef, Timestamp)>,
    /// Index definitions with their creation timestamps.
    pub indexes: BTreeMap<IndexId, (IndexDef, Timestamp)>,
    /// Phase 23: readiness and drops of the objects above.
    pub lifecycle: CatalogLifecycle,
}

/// Phase 23 (ADR 0030): what happened to indexes and projections after their creation. Dropped
/// objects stay in their maps, so ids stay dense and are never reused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogLifecycle {
    /// Ordered indexes made readable, with the `IndexReady` commit timestamp.
    pub index_ready: BTreeMap<IndexId, Timestamp>,
    /// Indexes dropped, with the `DropIndex` commit timestamp.
    pub index_dropped: BTreeMap<IndexId, Timestamp>,
    /// Projections dropped, with the `DropProjection` commit timestamp.
    pub projection_dropped: BTreeMap<ProjectionId, Timestamp>,
}

impl CatalogLifecycle {
    /// Applies a validated lifecycle change at `ts`; false for any other change.
    pub(crate) fn apply(&mut self, change: &CatalogChange, ts: Timestamp) -> bool {
        match change {
            CatalogChange::DropIndex { index } => {
                self.index_dropped.insert(*index, ts);
            }
            CatalogChange::DropProjection { projection } => {
                self.projection_dropped.insert(*projection, ts);
            }
            CatalogChange::IndexReady { index } => {
                self.index_ready.insert(*index, ts);
            }
            _ => return false,
        }
        true
    }

    /// The changes at or before `ts` only.
    pub(crate) fn at(&self, ts: Timestamp) -> Self {
        let keep = |m: &BTreeMap<IndexId, Timestamp>| {
            m.iter()
                .filter(|(_, t)| **t <= ts)
                .map(|(k, t)| (*k, *t))
                .collect()
        };
        Self {
            index_ready: keep(&self.index_ready),
            index_dropped: keep(&self.index_dropped),
            projection_dropped: self
                .projection_dropped
                .iter()
                .filter(|(_, t)| **t <= ts)
                .map(|(k, t)| (*k, *t))
                .collect(),
        }
    }

    /// Lifecycle changes recorded (each one a DDL statement).
    pub(crate) fn len(&self) -> usize {
        self.index_ready.len() + self.index_dropped.len() + self.projection_dropped.len()
    }
}

impl DurableMeta {
    /// Phase 23: the projections that are representations (not dropped), in id order.
    pub fn live_projections(
        &self,
    ) -> impl Iterator<Item = (&ProjectionId, &(ProjectionDef, Timestamp))> + '_ {
        self.projections
            .iter()
            .filter(|(id, _)| !self.lifecycle.projection_dropped.contains_key(id))
    }

    /// Phase 23: the indexes that are representations, in id order: bitmap indexes not
    /// dropped (ordered indexes are trees of their table, ADR 0029 decision 1).
    pub fn bitmap_indexes(&self) -> impl Iterator<Item = (&IndexId, &(IndexDef, Timestamp))> + '_ {
        self.indexes.iter().filter(|(id, (def, _))| {
            !def.is_ordered() && !self.lifecycle.index_dropped.contains_key(id)
        })
    }

    /// Checks a record against the meta rules. The error names the offending mutation and the
    /// violated rule.
    pub fn validate(&self, record: &Record) -> Result<(), String> {
        validate_meta(self, record)
    }

    /// Applies a record that passed [`DurableMeta::validate`]: `visible_ts`, the catalog,
    /// `next_txn_id` and every mutated table's `next_sequence`.
    ///
    /// # Panics
    ///
    /// Panics if a mutation references a missing table (the record was not validated).
    pub fn apply(&mut self, record: &Record) {
        match record {
            Record::Commit(c) => {
                self.next_txn_id = self.next_txn_id.max(TxnId::new(c.txn_id.get() + 1));
                for m in &c.mutations {
                    let table = self.tables.get_mut(&m.table).expect("validated table");
                    table.next_sequence = table.next_sequence.max(m.row_id.sequence + 1);
                }
            }
            Record::Catalog(c) => {
                self.catalog_version = c.catalog_version;
                let ts = c.commit_ts;
                match &c.change {
                    CatalogChange::CreateTable(def) => {
                        self.tables.insert(
                            def.id,
                            TableMeta {
                                def: def.clone(),
                                created_at: ts,
                                next_sequence: 0,
                            },
                        );
                    }
                    CatalogChange::CreateProjection(def) => {
                        self.projections.insert(def.id, (def.clone(), ts));
                    }
                    CatalogChange::CreateIndex(def) => {
                        self.indexes.insert(def.id, (def.clone(), ts));
                    }
                    CatalogChange::AlterTable { table, change } => {
                        let t = self.tables.get_mut(table).expect("validated table");
                        t.def = altered(&t.def, change, ts, c.catalog_version);
                    }
                    change => {
                        let applied = self.lifecycle.apply(change, ts);
                        debug_assert!(applied, "a lifecycle change");
                    }
                }
            }
        }
        self.visible_ts = record.commit_ts();
    }

    /// Validates then applies.
    pub fn validate_and_apply(&mut self, record: &Record) -> Result<(), String> {
        self.validate(record)?;
        self.apply(record);
        Ok(())
    }
}

/// What meta validation reads; implemented by the meta state and the full state, so both
/// apply the same rules.
pub(crate) trait CatalogView {
    fn visible_ts(&self) -> Timestamp;
    fn catalog_version(&self) -> CatalogVersion;
    fn table_count(&self) -> usize;
    fn table(&self, id: TableId) -> Option<(&TableDef, Timestamp)>;
    fn has_table_named(&self, name: &str) -> bool;
    fn projections(&self) -> &BTreeMap<ProjectionId, (ProjectionDef, Timestamp)>;
    fn indexes(&self) -> &BTreeMap<IndexId, (IndexDef, Timestamp)>;
    fn lifecycle(&self) -> &CatalogLifecycle;
}

impl CatalogView for DurableMeta {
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
    fn lifecycle(&self) -> &CatalogLifecycle {
        &self.lifecycle
    }
}

/// Names a mutation for an error: table (id and name), `RowId` and key. `key` overrides the
/// key read from a put's after-image (a delete carries none; the caller passes the old key if
/// it knows it). The key is its column values' `Debug` forms, one bare and several in
/// parentheses; a put whose row lacks a key slot (an invalid row) names none.
pub(crate) fn mutation_at(def: &TableDef, m: &RowMutation, key: Option<&Value>) -> String {
    let key = key.map(|v| format!("{v:?}")).or(match &m.op {
        MutationOp::Put(row) => {
            let values: Option<Vec<String>> = def
                .primary_key
                .iter()
                .map(|c| row.get(*c).map(|v| format!("{v:?}")))
                .collect();
            values.map(|v| match v.as_slice() {
                [one] => one.clone(),
                _ => format!("({})", v.join(", ")),
            })
        }
        MutationOp::Delete | MutationOp::Patch { .. } => None,
    });
    match key {
        Some(key) => format!("table {} {:?}, {:?}, key {key}", def.id, def.name, m.row_id),
        None => format!(
            "table {} {:?}, {:?}, key unknown",
            def.id, def.name, m.row_id
        ),
    }
}

/// Phase 22 (ADR 0027): a patch's slots against the definition at the record's catalog version:
/// in range, live, not key columns, each value admitted by its column's type and NULL only in
/// a nullable column.
fn check_patch(def: &TableDef, slots: &[(ColumnId, Value)]) -> Result<(), String> {
    for (c, v) in slots {
        let Some(column) = def.columns.get(c.index()) else {
            return Err(format!("patch of slot {c}, beyond the table's columns"));
        };
        if def.is_dropped(*c) {
            return Err(format!("patch of the dropped slot {c}"));
        }
        if def.is_key_column(*c) {
            return Err(format!("patch of the key column {c}"));
        }
        let fits = match v {
            Value::Null => column.nullable,
            v => column.data_type.admits(v),
        };
        if !fits {
            return Err(format!(
                "patch value {v:?} for column {c} of type {:?}",
                column.data_type
            ));
        }
    }
    Ok(())
}

/// The meta rules shared by [`DurableMeta::validate`] and [`crate::DurableState::validate`].
pub(crate) fn validate_meta(view: &impl CatalogView, record: &Record) -> Result<(), String> {
    let ts = record.commit_ts();
    let expected = view.visible_ts().next();
    if ts != expected {
        return Err(format!("commit_ts {ts}, expected {expected}"));
    }
    match record {
        Record::Commit(c) => {
            if c.catalog_version != view.catalog_version() {
                return Err(format!(
                    "catalog version {}, current {}",
                    c.catalog_version,
                    view.catalog_version()
                ));
            }
            if c.mutations.is_empty() {
                return Err("commit without mutations".to_owned());
            }
            if let Some(w) = c
                .mutations
                .windows(2)
                .find(|w| (w[0].table, w[0].row_id) >= (w[1].table, w[1].row_id))
            {
                return Err(format!(
                    "mutations not strictly sorted by (table, row_id): table {} {:?} before table {} {:?}",
                    w[0].table, w[0].row_id, w[1].table, w[1].row_id
                ));
            }
            for m in &c.mutations {
                let (def, _) = view
                    .table(m.table)
                    .ok_or_else(|| format!("table {}, {:?}: unknown table", m.table, m.row_id))?;
                match &m.op {
                    MutationOp::Put(row) => def
                        .check_row(row)
                        .map_err(|e| format!("{}: {e}", mutation_at(def, m, None)))?,
                    MutationOp::Patch { slots, .. } => check_patch(def, slots)
                        .map_err(|e| format!("{}: {e}", mutation_at(def, m, None)))?,
                    MutationOp::Delete => {}
                }
            }
            Ok(())
        }
        Record::Catalog(c) => {
            let expected = view.catalog_version().next();
            if c.catalog_version != expected {
                return Err(format!(
                    "catalog version {}, expected {expected}",
                    c.catalog_version
                ));
            }
            match &c.change {
                CatalogChange::CreateTable(def) => {
                    let next_id = u32::try_from(view.table_count())
                        .map_err(|_| "too many tables".to_owned())?;
                    if def.id != TableId::new(next_id) {
                        return Err(format!("table id {}, expected {next_id}", def.id));
                    }
                    if view.has_table_named(&def.name) {
                        return Err(format!("table {:?} exists", def.name));
                    }
                    def.validate().map_err(|e| e.to_string())
                }
                CatalogChange::CreateProjection(def) => validate_projection(view, def, None),
                CatalogChange::CreateIndex(def) => validate_index(view, def, None),
                CatalogChange::AlterTable { table, change } => {
                    validate_alter(view, *table, change, ts, c.catalog_version).map(|_| ())
                }
                // Phase 23 (ADR 0030): drops and readiness of live objects.
                change => validate_lifecycle(view, change),
            }
        }
    }
}

/// Phase 23 (ADR 0030): checks a `DropIndex`, `DropProjection` or `IndexReady` against the
/// catalog: the object exists and is not dropped; `IndexReady` names an ordered index not
/// ready yet.
pub(crate) fn validate_lifecycle(
    view: &impl CatalogView,
    change: &CatalogChange,
) -> Result<(), String> {
    match change {
        CatalogChange::DropIndex { index } => live_index(view, *index).map(|_| ()),
        CatalogChange::DropProjection { projection } => {
            if !view.projections().contains_key(projection) {
                return Err(format!("drop of unknown projection {projection}"));
            }
            if view.lifecycle().projection_dropped.contains_key(projection) {
                return Err(format!("projection {projection} is already dropped"));
            }
            Ok(())
        }
        CatalogChange::IndexReady { index } => {
            let def = live_index(view, *index)?;
            if !def.is_ordered() {
                return Err(format!("index {index} is not an ordered index"));
            }
            if view.lifecycle().index_ready.contains_key(index) {
                return Err(format!("index {index} is already ready"));
            }
            Ok(())
        }
        other => Err(format!("{other:?} is not a lifecycle change")),
    }
}

/// A live (not dropped) index of the catalog.
fn live_index(view: &impl CatalogView, index: IndexId) -> Result<&IndexDef, String> {
    let (def, _) = view
        .indexes()
        .get(&index)
        .ok_or_else(|| format!("unknown index {index}"))?;
    if view.lifecycle().index_dropped.contains_key(&index) {
        return Err(format!("index {index} is dropped"));
    }
    Ok(def)
}

/// Phase 16: checks an `AlterTable` against the current definition (`TableDef::evolve`) and the
/// representations (`DROP COLUMN` of a referenced column is refused). Returns the new definition.
pub(crate) fn validate_alter(
    view: &impl CatalogView,
    table: TableId,
    change: &nexdb_core::SchemaChange,
    ts: Timestamp,
    version: CatalogVersion,
) -> Result<TableDef, String> {
    let (def, _) = view
        .table(table)
        .ok_or_else(|| format!("alter of unknown table {table}"))?;
    if let nexdb_core::SchemaChange::DropColumn { column } = change {
        // Phase 23: dropped representations no longer reference the column.
        let lifecycle = view.lifecycle();
        let projected = view.projections().iter().any(|(id, (p, _))| {
            p.table == table
                && p.columns.contains(column)
                && !lifecycle.projection_dropped.contains_key(id)
        });
        let indexed = view.indexes().iter().any(|(id, (i, _))| {
            i.table == table
                && i.columns().contains(column)
                && !lifecycle.index_dropped.contains_key(id)
        });
        if projected || indexed {
            return Err(format!(
                "column {column} of table {table} is used by a projection or an index"
            ));
        }
    }
    def.evolve(change, ts, version.get())
        .map_err(|e| e.to_string())
}

/// The definition after a validated `AlterTable`.
///
/// # Panics
///
/// If the change was not validated against `def`.
pub(crate) fn altered(
    def: &TableDef,
    change: &nexdb_core::SchemaChange,
    ts: Timestamp,
    version: CatalogVersion,
) -> TableDef {
    def.evolve(change, ts, version.get())
        .expect("validated schema change")
}

/// Checks a projection definition (ids dense, names unique, table exists and was created
/// before `created_at` if given).
pub(crate) fn validate_projection(
    view: &impl CatalogView,
    def: &ProjectionDef,
    created_at: Option<Timestamp>,
) -> Result<(), String> {
    let next_id =
        u32::try_from(view.projections().len()).map_err(|_| "too many projections".to_owned())?;
    if def.id != ProjectionId::new(next_id) {
        return Err(format!("projection id {}, expected {next_id}", def.id));
    }
    // Phase 23: a dropped projection's name is free again.
    if view.projections().iter().any(|(id, (p, _))| {
        p.name == def.name && !view.lifecycle().projection_dropped.contains_key(id)
    }) {
        return Err(format!("projection {:?} exists", def.name));
    }
    let (table, table_created) = view
        .table(def.table)
        .ok_or_else(|| format!("unknown table {}", def.table))?;
    if created_at.is_some_and(|ts| ts <= table_created) {
        return Err(format!("projection {} created before its table", def.id));
    }
    def.validate(table).map_err(|e| e.to_string())
}

/// Checks an index definition (same rules as projections).
pub(crate) fn validate_index(
    view: &impl CatalogView,
    def: &IndexDef,
    created_at: Option<Timestamp>,
) -> Result<(), String> {
    let next_id = u32::try_from(view.indexes().len()).map_err(|_| "too many indexes".to_owned())?;
    if def.id != IndexId::new(next_id) {
        return Err(format!("index id {}, expected {next_id}", def.id));
    }
    // Phase 23: a dropped index's name is free again.
    if view
        .indexes()
        .iter()
        .any(|(id, (i, _))| i.name == def.name && !view.lifecycle().index_dropped.contains_key(id))
    {
        return Err(format!("index {:?} exists", def.name));
    }
    let (table, table_created) = view
        .table(def.table)
        .ok_or_else(|| format!("unknown table {}", def.table))?;
    if created_at.is_some_and(|ts| ts <= table_created) {
        return Err(format!("index {} created before its table", def.id));
    }
    def.validate(table).map_err(|e| e.to_string())
}
