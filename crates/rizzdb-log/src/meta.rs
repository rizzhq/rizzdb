//! The row-free durable meta state (used for checkpoints from a pinned snapshot):
//! catalog, high-water marks and `visible_ts`. It is what [`crate::Durable`] validates records
//! against and the header of every checkpoint.

use std::collections::BTreeMap;

use rizzdb_core::{
    CatalogVersion, ColumnId, IndexDef, IndexId, TableDef, TableId, Timestamp, TxnId, Value,
};

use crate::record::{CatalogChange, MutationOp, Record, RowMutation};

/// One table's meta state: everything of a `crate::TableState` except its rows.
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
/// key) are checked only by `crate::DurableState`: at recovery, by the shadow validator and
/// by the test support's `MirroredDurable` (ADR-0017 amendment 8).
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
    /// Index definitions with their creation timestamps.
    pub indexes: BTreeMap<IndexId, (IndexDef, Timestamp)>,
    /// Live SQL view definitions keyed by structured [`rizzdb_core::ObjectName`].
    pub views: BTreeMap<rizzdb_core::ObjectName, rizzdb_core::ViewDef>,
    /// Live user-created SQL schema names (exact case; `public` is always implicitly present).
    pub schemas: std::collections::BTreeSet<String>,
    /// Live SQL sequence definitions keyed by structured [`rizzdb_core::ObjectName`].
    pub sequences: BTreeMap<rizzdb_core::ObjectName, rizzdb_core::SequenceDef>,
    /// User-defined `ENUM` definitions keyed by monotonic `EnumTypeId` (`docs/internals/sql-and-types.md`).
    /// Dropped enums remain in the map with their drop timestamp in [`CatalogLifecycle::enum_dropped`]
    /// so IDs are never reused.
    pub enums: BTreeMap<rizzdb_core::EnumTypeId, rizzdb_core::EnumDef>,
    /// Live object comments (`COMMENT ON`; `docs/internals/mvcc-and-transactions.md`).
    pub comments: BTreeMap<rizzdb_core::CommentTarget, String>,
    /// Readiness and drops of the objects above.
    pub lifecycle: CatalogLifecycle,
}

/// What happened to indexes, tables, and enums after their creation (docs/internals/indexes-and-segments.md, docs/internals/sql-and-types.md).
/// Dropped objects stay in their maps, so ids stay dense and are never reused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogLifecycle {
    /// Ordered indexes made readable, with the `IndexReady` commit timestamp.
    pub index_ready: BTreeMap<IndexId, Timestamp>,
    /// Ordered indexes whose build failed permanently, with the `IndexFailed` commit timestamp
    /// and failure reason.
    pub index_failed: BTreeMap<IndexId, (Timestamp, String)>,
    /// Indexes dropped, with the `DropIndex` commit timestamp.
    pub index_dropped: BTreeMap<IndexId, Timestamp>,
    /// Tables dropped, with the `DropTable` commit timestamp.
    pub table_dropped: BTreeMap<TableId, Timestamp>,
    /// User-defined `ENUM` types dropped, with the `DropEnum` commit timestamp (`docs/internals/sql-and-types.md`).
    pub enum_dropped: BTreeMap<rizzdb_core::EnumTypeId, Timestamp>,
}

impl CatalogLifecycle {
    /// Applies a validated lifecycle change at `ts`; false for any other change.
    pub(crate) fn apply(&mut self, change: &CatalogChange, ts: Timestamp) -> bool {
        match change {
            CatalogChange::DropIndex { index } => {
                self.index_dropped.insert(*index, ts);
            }
            CatalogChange::DropTable { table } => {
                self.table_dropped.insert(*table, ts);
            }
            CatalogChange::DropEnum { id, .. } => {
                self.enum_dropped.insert(*id, ts);
            }
            CatalogChange::IndexReady { index } => {
                self.index_ready.insert(*index, ts);
            }
            CatalogChange::IndexFailed { index, reason } => {
                self.index_failed.insert(*index, (ts, reason.clone()));
            }
            _ => return false,
        }
        true
    }

    /// The changes at or before `ts` only.
    pub(crate) fn at(&self, ts: Timestamp) -> Self {
        let keep_idx = |m: &BTreeMap<IndexId, Timestamp>| {
            m.iter()
                .filter(|(_, t)| **t <= ts)
                .map(|(k, t)| (*k, *t))
                .collect()
        };
        let index_failed = self
            .index_failed
            .iter()
            .filter(|(_, (t, _))| *t <= ts)
            .map(|(k, (t, r))| (*k, (*t, r.clone())))
            .collect();
        let table_dropped = self
            .table_dropped
            .iter()
            .filter(|(_, t)| **t <= ts)
            .map(|(k, t)| (*k, *t))
            .collect();
        let enum_dropped = self
            .enum_dropped
            .iter()
            .filter(|(_, t)| **t <= ts)
            .map(|(k, t)| (*k, *t))
            .collect();
        Self {
            index_ready: keep_idx(&self.index_ready),
            index_failed,
            index_dropped: keep_idx(&self.index_dropped),
            table_dropped,
            enum_dropped,
        }
    }

    /// Lifecycle changes recorded (each one a DDL statement; `DurableState`'s only).
    #[cfg(feature = "testing")]
    pub(crate) fn len(&self) -> usize {
        self.index_ready.len()
            + self.index_failed.len()
            + self.index_dropped.len()
            + self.table_dropped.len()
            + self.enum_dropped.len()
    }
}

impl DurableMeta {
    /// The indexes that are representations, in id order: bitmap indexes not
    /// dropped (ordered indexes are trees of their table, ADR-0029 decision 1).
    pub fn bitmap_indexes(&self) -> impl Iterator<Item = (&IndexId, &(IndexDef, Timestamp))> + '_ {
        self.indexes.iter().filter(|(id, (def, _))| {
            !def.bitmap_positions().is_empty() && !self.lifecycle.index_dropped.contains_key(id)
        })
    }

    /// Checks a record against the meta rules. The error names the offending mutation and the
    /// violated rule.
    pub fn validate(&self, record: &Record) -> Result<(), crate::ReplayValidationError> {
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
                for op in c.change.ops() {
                    self.apply_single_catalog_change(op, ts, c.catalog_version);
                }
            }
        }
        self.visible_ts = record.commit_ts();
    }

    /// Validates the header fields of a chunked transaction commit (`KIND_TXN_COMMIT`, ADR-0081).
    pub fn validate_chunked_header(
        &self,
        ts: Timestamp,
        txn_id: TxnId,
        catalog_version: CatalogVersion,
    ) -> Result<(), crate::ReplayValidationError> {
        use crate::ReplayValidationError as E;
        let Some(expected) = self.visible_ts.checked_next() else {
            return Err(E::CounterOverflow("visible_ts u64::MAX overflows"));
        };
        if ts != expected {
            return Err(E::CommitTsMismatch {
                found: ts,
                expected,
            });
        }
        if txn_id.get() == u64::MAX {
            return Err(E::CounterOverflow("txn_id u64::MAX overflows next_txn_id"));
        }
        if catalog_version != self.catalog_version {
            return Err(E::CatalogVersionMismatch {
                found: catalog_version,
                expected: self.catalog_version,
                label: "current",
            });
        }
        Ok(())
    }

    /// Validates one slice of mutations belonging to a chunked commit, enforcing strict global
    /// `(table, row_id)` ordering across chunks via `prev_last`.
    pub fn validate_chunk_mutations(
        &self,
        ts: Timestamp,
        mutations: &[crate::record::RowMutation],
        prev_last: &mut Option<(TableId, rizzdb_core::RowId)>,
    ) -> Result<(), crate::ReplayValidationError> {
        use crate::ReplayValidationError as E;
        for m in mutations {
            if let Some(prev) = *prev_last
                && prev >= (m.table, m.row_id)
            {
                return Err(E::UnsortedMutations {
                    prev_table: prev.0,
                    prev_row: prev.1,
                    next_table: m.table,
                    next_row: m.row_id,
                });
            }
            *prev_last = Some((m.table, m.row_id));
            if m.row_id.sequence == u64::MAX {
                return Err(E::RowSequenceOverflow {
                    table: m.table,
                    row_id: m.row_id,
                });
            }
            let (def, _) = self.table(m.table).ok_or(E::UnknownTable {
                table: m.table,
                row_id: Some(m.row_id),
            })?;
            match &m.op {
                MutationOp::Put(row) => def
                    .check_row(row)
                    .map_err(|e| E::Detail(format!("{}: {e}", mutation_at(def, m, None))))?,
                MutationOp::Patch { base_ts, slots } => {
                    if *base_ts == Timestamp::ZERO || *base_ts >= ts {
                        return Err(E::Detail(format!(
                            "{}: patch base_ts {base_ts} out of range for commit_ts {ts}",
                            mutation_at(def, m, None)
                        )));
                    }
                    check_patch(def, slots)
                        .map_err(|e| E::Detail(format!("{}: {e}", mutation_at(def, m, None))))?;
                }
                MutationOp::Delete => {}
            }
        }
        Ok(())
    }

    /// Updates per-table `next_sequence` from a validated slice of chunk mutations.
    pub fn apply_chunk_mutations(&mut self, mutations: &[crate::record::RowMutation]) {
        for m in mutations {
            let table = self.tables.get_mut(&m.table).expect("validated table");
            table.next_sequence = table.next_sequence.max(m.row_id.sequence + 1);
        }
    }

    /// Advances `visible_ts` and `next_txn_id` after a chunked commit finishes (ADR-0081).
    pub fn finish_chunked_commit(
        &mut self,
        ts: Timestamp,
        txn_id: TxnId,
        max_seqs: &[(TableId, u64)],
    ) {
        self.next_txn_id = self.next_txn_id.max(TxnId::new(txn_id.get() + 1));
        for &(t, seq) in max_seqs {
            if let Some(table) = self.tables.get_mut(&t) {
                table.next_sequence = table.next_sequence.max(seq);
            }
        }
        self.visible_ts = ts;
    }

    /// Applies one atomic (non-`Batch`) catalog change to this meta state.
    pub(crate) fn apply_single_catalog_change(
        &mut self,
        change: &CatalogChange,
        ts: Timestamp,
        catalog_version: CatalogVersion,
    ) {
        match change {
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
            CatalogChange::CreateTableWithIndexes { table, indexes } => {
                self.tables.insert(
                    table.id,
                    TableMeta {
                        def: table.clone(),
                        created_at: ts,
                        next_sequence: 0,
                    },
                );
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
                t.def = altered(&t.def, change, ts, catalog_version);
            }
            CatalogChange::CreateView(def) => {
                self.views.insert(def.name.clone(), def.clone());
            }
            CatalogChange::DropView { name } => {
                self.views.remove(name);
            }
            CatalogChange::CreateSchema { name } => {
                self.schemas.insert(name.clone());
            }
            CatalogChange::DropSchema { name } => {
                self.schemas.remove(name);
            }
            CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                self.sequences.insert(def.name.clone(), def.clone());
            }
            CatalogChange::DropSequence { name, .. } => {
                self.sequences.remove(name);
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
                apply_comment(&mut self.comments, target, comment.as_deref());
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

    /// Validates then applies.
    pub fn validate_and_apply(
        &mut self,
        record: &Record,
    ) -> Result<(), crate::ReplayValidationError> {
        self.validate(record)?;
        self.apply(record);
        Ok(())
    }
}

/// Applies a `SetComment` operation to a comment map (`None` removes the entry).
pub(crate) fn apply_comment(
    comments: &mut BTreeMap<rizzdb_core::CommentTarget, String>,
    target: &rizzdb_core::CommentTarget,
    comment: Option<&str>,
) {
    match comment {
        Some(text) => {
            comments.insert(target.clone(), text.to_owned());
        }
        None => {
            comments.remove(target);
        }
    }
}

/// What meta validation reads; implemented by the meta state and the full state, so both
/// apply the same rules.
pub(crate) trait CatalogView {
    fn visible_ts(&self) -> Timestamp;
    fn catalog_version(&self) -> CatalogVersion;
    fn table_count(&self) -> usize;
    fn table(&self, id: TableId) -> Option<(&TableDef, Timestamp)>;
    fn has_table_named(&self, name: &rizzdb_core::ObjectName) -> bool;
    fn indexes(&self) -> &BTreeMap<IndexId, (IndexDef, Timestamp)>;
    fn enums(&self) -> &BTreeMap<rizzdb_core::EnumTypeId, rizzdb_core::EnumDef>;
    fn lifecycle(&self) -> &CatalogLifecycle;
    /// Materializes a scratch [`DurableMeta`] snapshot used only for sequential multi-op
    /// `CatalogChange::Batch` validation.
    fn snapshot_meta(&self) -> DurableMeta;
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
    fn has_table_named(&self, name: &rizzdb_core::ObjectName) -> bool {
        self.tables
            .iter()
            .any(|(id, t)| t.def.name == *name && !self.lifecycle.table_dropped.contains_key(id))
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
        self.clone()
    }
}

/// Names a mutation for an error: table (id and name), `RowId` and key. `key` overrides the
/// key read from a put's after-image (a delete carries none; the caller passes the old key if
/// it knows it). The key is its column values' `Debug` forms, one bare and several in
/// parentheses; a put whose row lacks a key slot (an invalid row) names none.
pub(crate) fn mutation_at(def: &TableDef, m: &RowMutation, key: Option<&Value>) -> String {
    let table_name = def.name.display_sql();
    if def.primary_key.is_empty() && key.is_none() {
        return format!("table {} {:?}, {:?}", def.id, table_name, m.row_id);
    }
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
        Some(key) => format!(
            "table {} {:?}, {:?}, key {key}",
            def.id, table_name, m.row_id
        ),
        None => format!(
            "table {} {:?}, {:?}, key unknown",
            def.id, table_name, m.row_id
        ),
    }
}

/// Checks a patch's slots against the definition at the record's catalog version (docs/internals/storage-and-wal.md):
/// in range, live, not key columns, each value admitted by its column's type and NULL only in
/// a nullable column.
fn check_patch(
    def: &TableDef,
    slots: &[(ColumnId, Value)],
) -> Result<(), crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    for (c, v) in slots {
        let Some(column) = def.columns.get(c.index()) else {
            return Err(E::Detail(format!(
                "patch of slot {c}, beyond the table's columns"
            )));
        };
        if def.is_dropped(*c) {
            return Err(E::Detail(format!("patch of the dropped slot {c}")));
        }
        if def.is_key_column(*c) {
            return Err(E::Detail(format!("patch of the key column {c}")));
        }
        let fits = match v {
            Value::Null => column.nullable,
            v => column.data_type.admits(v),
        };
        if !fits {
            return Err(E::Detail(format!(
                "patch value {v:?} for column {c} of type {:?}",
                column.data_type
            )));
        }
    }
    Ok(())
}

/// Validates a single atomic (non-`Batch`) catalog change against `view`.
fn validate_single_catalog_change(
    view: &impl CatalogView,
    change: &CatalogChange,
    ts: Timestamp,
    catalog_version: CatalogVersion,
    batch_dropping_tables: Option<&std::collections::BTreeSet<TableId>>,
) -> Result<(), crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    match change {
        CatalogChange::CreateTable(def) => {
            let next_id =
                u32::try_from(view.table_count()).map_err(|_| E::Static("too many tables"))?;
            if def.id != TableId::new(next_id) {
                return Err(E::UnexpectedTableId {
                    found: def.id,
                    expected: next_id,
                });
            }
            if view.has_table_named(&def.name) {
                return Err(E::Detail(format!("table {:?} exists", def.name)));
            }
            if def.has_primary_key() || def.primary_key_index.is_some() {
                return Err(E::Static(
                    "table with a primary key must be created via CreateTableWithIndexes",
                ));
            }
            def.validate().map_err(|e| E::Detail(e.to_string()))
        }
        CatalogChange::CreateTableWithIndexes { table, indexes } => {
            let next_id =
                u32::try_from(view.table_count()).map_err(|_| E::Static("too many tables"))?;
            if table.id != TableId::new(next_id) {
                return Err(E::UnexpectedTableId {
                    found: table.id,
                    expected: next_id,
                });
            }
            if view.has_table_named(&table.name) {
                return Err(E::Detail(format!("table {:?} exists", table.name)));
            }
            table.validate().map_err(|e| E::Detail(e.to_string()))?;
            if indexes.is_empty() {
                return Err(E::Static(
                    "CreateTableWithIndexes must include at least one index",
                ));
            }
            if table.has_primary_key() && table.primary_key_index != Some(indexes[0].id) {
                return Err(E::Detail(format!(
                    "table {:?}: primary_key_index {:?} must match indexes[0] {}",
                    table.name, table.primary_key_index, indexes[0].id
                )));
            }
            let base_idx = view.indexes().len();
            let lifecycle = view.lifecycle();
            let mut seen_names = std::collections::BTreeSet::new();
            for (offset, idx) in indexes.iter().enumerate() {
                let expected_idx =
                    u32::try_from(base_idx + offset).map_err(|_| E::Static("too many indexes"))?;
                if idx.id != IndexId::new(expected_idx) {
                    return Err(E::UnexpectedIndexId {
                        found: idx.id,
                        expected: expected_idx,
                    });
                }
                if idx.table != table.id {
                    return Err(E::Detail(format!(
                        "index {} belongs to table {}, expected {}",
                        idx.id, idx.table, table.id
                    )));
                }
                if !idx.is_ordered() {
                    return Err(E::Detail(format!(
                        "CreateTableWithIndexes index {} must be an ordered index",
                        idx.id
                    )));
                }
                idx.validate(table).map_err(|e| E::Detail(e.to_string()))?;
                if !seen_names.insert(idx.name.as_str())
                    || view.indexes().iter().any(|(id, (existing, _))| {
                        existing.name == idx.name
                            && !lifecycle.index_dropped.contains_key(id)
                            && view
                                .table(existing.table)
                                .is_some_and(|(t, _)| t.name.schema() == table.name.schema())
                    })
                {
                    return Err(E::Detail(format!("index {:?} exists", idx.name)));
                }
            }
            Ok(())
        }
        CatalogChange::CreateIndex(def) => validate_index(view, def, None),
        CatalogChange::AlterTable { table, change } => {
            validate_alter(view, *table, change, ts, catalog_version).map(|_| ())
        }
        CatalogChange::Batch(_) => Err(E::Static("nested CatalogChange::Batch is not allowed")),
        // Drops and readiness of live objects (docs/internals/indexes-and-segments.md, ADR-0090).
        change => validate_lifecycle(view, change, batch_dropping_tables),
    }
}

/// The meta rules shared by [`DurableMeta::validate`] and `crate::DurableState::validate`.
pub(crate) fn validate_meta(
    view: &impl CatalogView,
    record: &Record,
) -> Result<(), crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    let ts = record.commit_ts();
    if view.visible_ts().get() == u64::MAX || ts.get() == u64::MAX {
        return Err(E::Detail(format!(
            "commit_ts {ts} overflows Timestamp::MAX"
        )));
    }
    let expected = view.visible_ts().next();
    if ts != expected {
        return Err(E::CommitTsMismatch {
            found: ts,
            expected,
        });
    }
    match record {
        Record::Commit(c) => {
            if c.txn_id.get() == u64::MAX {
                return Err(E::CounterOverflow("txn_id u64::MAX overflows next_txn_id"));
            }
            if c.catalog_version != view.catalog_version() {
                return Err(E::CatalogVersionMismatch {
                    found: c.catalog_version,
                    expected: view.catalog_version(),
                    label: "current",
                });
            }
            if c.mutations.is_empty() {
                return Err(E::EmptyCommit);
            }
            if let Some(w) = c
                .mutations
                .windows(2)
                .find(|w| (w[0].table, w[0].row_id) >= (w[1].table, w[1].row_id))
            {
                return Err(E::UnsortedMutations {
                    prev_table: w[0].table,
                    prev_row: w[0].row_id,
                    next_table: w[1].table,
                    next_row: w[1].row_id,
                });
            }
            for m in &c.mutations {
                if m.row_id.sequence == u64::MAX {
                    return Err(E::RowSequenceOverflow {
                        table: m.table,
                        row_id: m.row_id,
                    });
                }
                let (def, _) = view.table(m.table).ok_or(E::UnknownTable {
                    table: m.table,
                    row_id: Some(m.row_id),
                })?;
                if view.lifecycle().table_dropped.contains_key(&m.table) {
                    return Err(E::DroppedTable {
                        table: m.table,
                        row_id: Some(m.row_id),
                    });
                }
                match &m.op {
                    MutationOp::Put(row) => def
                        .check_row(row)
                        .map_err(|e| E::Detail(format!("{}: {e}", mutation_at(def, m, None))))?,
                    MutationOp::Patch { slots, .. } => check_patch(def, slots)
                        .map_err(|e| E::Detail(format!("{}: {e}", mutation_at(def, m, None))))?,
                    MutationOp::Delete => {}
                }
            }
            Ok(())
        }
        Record::Catalog(c) => {
            let expected = view.catalog_version().next();
            if c.catalog_version != expected {
                return Err(E::CatalogVersionMismatch {
                    found: c.catalog_version,
                    expected,
                    label: "expected",
                });
            }
            match &c.change {
                CatalogChange::Batch(ops) => {
                    if ops.is_empty() {
                        return Err(E::Static(
                            "CatalogChange::Batch must include at least one op",
                        ));
                    }
                    let dropping_tables: std::collections::BTreeSet<TableId> = ops
                        .iter()
                        .filter_map(|op| match op {
                            CatalogChange::DropTable { table } => Some(*table),
                            _ => None,
                        })
                        .collect();
                    let mut scratch = view.snapshot_meta();
                    for op in ops {
                        validate_single_catalog_change(
                            &scratch,
                            op,
                            ts,
                            c.catalog_version,
                            Some(&dropping_tables),
                        )?;
                        scratch.apply_single_catalog_change(op, ts, c.catalog_version);
                    }
                    Ok(())
                }
                single => validate_single_catalog_change(view, single, ts, c.catalog_version, None),
            }
        }
    }
}

/// Checks a `DropIndex`, `IndexReady`, or `IndexFailed` against the catalog (docs/internals/indexes-and-segments.md, ADR-0090):
/// the index exists and is not dropped; primary-key indexes may only be dropped inside a `Batch`
/// that also drops their owning table; `IndexReady` and `IndexFailed` name an ordered index that
/// is neither ready nor failed yet.
pub(crate) fn validate_lifecycle(
    view: &impl CatalogView,
    change: &CatalogChange,
    batch_dropping_tables: Option<&std::collections::BTreeSet<TableId>>,
) -> Result<(), crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    match change {
        CatalogChange::DropIndex { index } => {
            let def = live_index(view, *index)?;
            let is_pk = view
                .table(def.table)
                .is_some_and(|(tdef, _)| tdef.primary_key_index == Some(*index));
            if is_pk && !batch_dropping_tables.is_some_and(|s| s.contains(&def.table)) {
                return Err(E::Detail(format!(
                    "cannot drop primary key index {:?}",
                    def.name
                )));
            }
            Ok(())
        }
        CatalogChange::DropTable { table } => {
            if view.table(*table).is_none() {
                return Err(E::UnknownTable {
                    table: *table,
                    row_id: None,
                });
            }
            if view.lifecycle().table_dropped.contains_key(table) {
                return Err(E::DroppedTable {
                    table: *table,
                    row_id: None,
                });
            }
            Ok(())
        }
        CatalogChange::IndexReady { index } => {
            let def = live_index(view, *index)?;
            if !def.is_ordered() {
                return Err(E::IndexRule {
                    index: *index,
                    reason: "is not an ordered index",
                });
            }
            if view.lifecycle().index_ready.contains_key(index) {
                return Err(E::IndexRule {
                    index: *index,
                    reason: "is already ready",
                });
            }
            if view.lifecycle().index_failed.contains_key(index) {
                return Err(E::IndexRule {
                    index: *index,
                    reason: "build already failed",
                });
            }
            Ok(())
        }
        CatalogChange::IndexFailed { index, .. } => {
            let def = live_index(view, *index)?;
            if !def.is_ordered() {
                return Err(E::IndexRule {
                    index: *index,
                    reason: "is not an ordered index",
                });
            }
            if view.lifecycle().index_ready.contains_key(index) {
                return Err(E::IndexRule {
                    index: *index,
                    reason: "is already ready",
                });
            }
            if view.lifecycle().index_failed.contains_key(index) {
                return Err(E::IndexRule {
                    index: *index,
                    reason: "build already failed",
                });
            }
            Ok(())
        }
        CatalogChange::CreateView(def) => {
            if def.name.is_empty() || def.sql.trim().is_empty() {
                return Err(E::Static("view name and SQL must be non-empty"));
            }
            Ok(())
        }
        CatalogChange::DropView { name } => {
            if name.is_empty() {
                return Err(E::Static("view name must be non-empty"));
            }
            Ok(())
        }
        CatalogChange::CreateSchema { name } | CatalogChange::DropSchema { name } => {
            if name.is_empty() {
                return Err(E::Static("schema name must be non-empty"));
            }
            Ok(())
        }
        CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
            if def.name.is_empty() {
                return Err(E::Static("sequence name must be non-empty"));
            }
            def.validate().map_err(|e| E::Detail(e.to_string()))
        }
        CatalogChange::DropSequence { name, .. } => {
            if name.is_empty() {
                return Err(E::Static("sequence name must be non-empty"));
            }
            Ok(())
        }
        CatalogChange::RenameIndex { index, name } => {
            if name.is_empty() {
                return Err(E::Static("index name must be non-empty"));
            }
            let _ = live_index(view, *index)?;
            Ok(())
        }
        CatalogChange::CreateEnum(def) => {
            def.validate().map_err(|e| E::Detail(e.to_string()))?;
            if view.enums().contains_key(&def.id)
                || view.lifecycle().enum_dropped.contains_key(&def.id)
            {
                return Err(E::Detail(format!("duplicate enum id {}", def.id)));
            }
            if view.enums().iter().any(|(id, existing)| {
                !view.lifecycle().enum_dropped.contains_key(id) && existing.name == def.name
            }) {
                return Err(E::Detail(format!("enum {:?} already exists", def.name)));
            }
            Ok(())
        }
        CatalogChange::AlterEnum(def) => {
            def.validate().map_err(|e| E::Detail(e.to_string()))?;
            if !view.enums().contains_key(&def.id)
                || view.lifecycle().enum_dropped.contains_key(&def.id)
            {
                return Err(E::Detail(format!("unknown or dropped enum {}", def.id)));
            }
            if view.enums().iter().any(|(id, existing)| {
                *id != def.id
                    && !view.lifecycle().enum_dropped.contains_key(id)
                    && existing.name == def.name
            }) {
                return Err(E::Detail(format!("enum {:?} already exists", def.name)));
            }
            Ok(())
        }
        CatalogChange::DropEnum { id, name } => {
            if name.is_empty() {
                return Err(E::Static("enum name must be non-empty"));
            }
            if !view.enums().contains_key(id) || view.lifecycle().enum_dropped.contains_key(id) {
                return Err(E::Detail(format!("unknown or dropped enum {id}")));
            }
            Ok(())
        }
        CatalogChange::SetComment { target, comment } => {
            target.validate().map_err(|e| E::Detail(e.to_string()))?;
            rizzdb_core::validate_comment_text(comment.as_deref())
                .map_err(|e| E::Detail(e.to_string()))
        }
        other => Err(E::Detail(format!("{other:?} is not a lifecycle change"))),
    }
}

/// A live (not dropped) index of the catalog.
fn live_index(
    view: &impl CatalogView,
    index: IndexId,
) -> Result<&IndexDef, crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    let (def, _) = view.indexes().get(&index).ok_or(E::UnknownIndex(index))?;
    if view.lifecycle().index_dropped.contains_key(&index) {
        return Err(E::DroppedIndex(index));
    }
    Ok(def)
}

/// Checks an `AlterTable` against the current definition (`TableDef::evolve`) and the
/// representations (`DROP COLUMN` of a referenced column is refused). Returns the new definition.
pub(crate) fn validate_alter(
    view: &impl CatalogView,
    table: TableId,
    change: &rizzdb_core::SchemaChange,
    ts: Timestamp,
    version: CatalogVersion,
) -> Result<TableDef, crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    let (def, _) = view
        .table(table)
        .ok_or_else(|| E::Detail(format!("alter of unknown table {table}")))?;
    if view.lifecycle().table_dropped.contains_key(&table) {
        return Err(E::DroppedTable {
            table,
            row_id: None,
        });
    }
    if let rizzdb_core::SchemaChange::DropColumn { column } = change {
        if def.is_key_column(*column) {
            return def
                .evolve(change, ts, version.get())
                .map_err(|e| E::Detail(e.to_string()));
        }
        // Dropped representations no longer reference the column.
        let lifecycle = view.lifecycle();
        let indexed = view.indexes().iter().any(|(id, (i, _))| {
            i.table == table
                && !i.is_primary_key_of(def)
                && i.referenced_columns().contains(column)
                && !lifecycle.index_dropped.contains_key(id)
        });
        if indexed {
            return Err(E::ColumnUsedByIndex {
                table,
                column: *column,
            });
        }
    }
    def.evolve(change, ts, version.get())
        .map_err(|e| E::Detail(e.to_string()))
}

/// The definition after a validated `AlterTable`.
///
/// # Panics
///
/// If the change was not validated against `def`.
pub(crate) fn altered(
    def: &TableDef,
    change: &rizzdb_core::SchemaChange,
    ts: Timestamp,
    version: CatalogVersion,
) -> TableDef {
    def.evolve(change, ts, version.get())
        .expect("validated schema change")
}

/// Checks an index definition (ids dense, names unique among live indexes in the parent table's
/// schema, table exists and was created before `created_at` if given).
pub(crate) fn validate_index(
    view: &impl CatalogView,
    def: &IndexDef,
    created_at: Option<Timestamp>,
) -> Result<(), crate::ReplayValidationError> {
    use crate::ReplayValidationError as E;
    let next_id = u32::try_from(view.indexes().len()).map_err(|_| E::Static("too many indexes"))?;
    if def.id != IndexId::new(next_id) {
        return Err(E::UnexpectedIndexId {
            found: def.id,
            expected: next_id,
        });
    }
    let (table, table_created) = view.table(def.table).ok_or(E::UnknownTable {
        table: def.table,
        row_id: None,
    })?;
    if view.lifecycle().table_dropped.contains_key(&def.table) {
        return Err(E::DroppedTable {
            table: def.table,
            row_id: None,
        });
    }
    // A dropped index's name is free again; index names are scoped to their parent table's schema.
    if view.indexes().iter().any(|(id, (i, _))| {
        i.name == def.name
            && !view.lifecycle().index_dropped.contains_key(id)
            && view
                .table(i.table)
                .is_some_and(|(t, _)| t.name.schema() == table.name.schema())
    }) {
        return Err(E::Detail(format!("index {:?} exists", def.name)));
    }
    if created_at.is_some_and(|ts| ts <= table_created) {
        return Err(E::IndexRule {
            index: def.id,
            reason: "created before its table",
        });
    }
    def.validate(table).map_err(|e| E::Detail(e.to_string()))
}
