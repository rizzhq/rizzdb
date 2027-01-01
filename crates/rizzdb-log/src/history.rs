//! The catalog history (docs/internals/storage-and-wal.md): every catalog record with its commit timestamp,
//! answering "the catalog at `ts`".
//!
//! The system component stores the history up to its `replay_from`; recovery checks replayed
//! catalog records against it and validates every replayed record against the catalog at
//! `commit_ts − 1`. Objects are never removed, but a table's definition is versioned via
//! `AlterTable`, so the catalog at `ts` is the objects created at or before `ts`, each table
//! with its newest definition at or before `ts`. Dropped indexes stay (docs/internals/indexes-and-segments.md: their drops
//! and readiness are lifecycle records, at their timestamps).

use std::collections::BTreeMap;

use rizzdb_core::{CatalogVersion, IndexDef, IndexId, TableDef, TableId, Timestamp};

use crate::meta::{CatalogView, DurableMeta, validate_meta};
use crate::record::{CatalogChange, CatalogRecord, Record};

/// Every catalog record with its commit timestamp, in commit order with dense catalog versions
/// `1, 2, …`; each record was valid against the catalog before it (the `validate_meta` catalog
/// rules). Answers "the catalog at `ts`".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogHistory {
    records: Vec<CatalogRecord>,
    /// The catalog after the last record (derived from `records`; counters unused).
    current: DurableMeta,
    /// Every definition of every table with the commit timestamp it starts at (the first is
    /// the table's creation), in commit order.
    versions: BTreeMap<TableId, Vec<(Timestamp, TableDef)>>,
}

/// The catalog after the last record, seen at `visible_ts` (the rules check that a record's
/// `commit_ts` is `visible_ts + 1`; the history allows gaps, filled by commit records).
struct At<'a> {
    meta: &'a DurableMeta,
    visible_ts: Timestamp,
}

impl CatalogView for At<'_> {
    fn visible_ts(&self) -> Timestamp {
        self.visible_ts
    }
    fn catalog_version(&self) -> CatalogVersion {
        self.meta.catalog_version
    }
    fn table_count(&self) -> usize {
        self.meta.tables.len()
    }
    fn table(&self, id: TableId) -> Option<(&TableDef, Timestamp)> {
        self.meta.table(id)
    }
    fn has_table_named(&self, name: &rizzdb_core::ObjectName) -> bool {
        self.meta.has_table_named(name)
    }
    fn indexes(&self) -> &BTreeMap<IndexId, (IndexDef, Timestamp)> {
        &self.meta.indexes
    }
    fn enums(&self) -> &BTreeMap<rizzdb_core::EnumTypeId, rizzdb_core::EnumDef> {
        &self.meta.enums
    }
    fn lifecycle(&self) -> &crate::meta::CatalogLifecycle {
        &self.meta.lifecycle
    }
    fn snapshot_meta(&self) -> DurableMeta {
        let mut m = self.meta.clone();
        m.visible_ts = self.visible_ts;
        m
    }
}

impl CatalogHistory {
    /// The history of a format 1 (P0) meta state (P0 only: P0 has no `AlterTable`, so a table's
    /// definition there is its creation's), whose DDL only creates objects: one record
    /// per table and index, ordered by creation timestamp, with versions `1, 2, …`.
    ///
    /// # Errors
    ///
    /// The meta's catalog is not the result of a valid DDL sequence: two objects share a
    /// creation timestamp, a record fails the catalog rules in that order, an object was
    /// created after `visible_ts`, or `catalog_version` is not the number of DDL statements.
    pub fn from_meta(meta: &DurableMeta) -> Result<Self, crate::ReplayValidationError> {
        use crate::ReplayValidationError as E;
        // (created_at, kind order, id) makes the order total; equal timestamps fail `push`.
        let mut co_created = std::collections::BTreeSet::new();
        let mut changes: Vec<(Timestamp, u8, u32, CatalogChange)> = Vec::new();
        for (id, t) in &meta.tables {
            let co_indexes: Vec<rizzdb_core::IndexDef> = meta
                .indexes
                .iter()
                .filter(|(_, (def, ts))| def.table == *id && *ts == t.created_at)
                .map(|(idx_id, (def, _))| {
                    co_created.insert(*idx_id);
                    def.clone()
                })
                .collect();
            let change = if co_indexes.is_empty() {
                CatalogChange::CreateTable(t.def.clone())
            } else {
                CatalogChange::CreateTableWithIndexes {
                    table: t.def.clone(),
                    indexes: co_indexes,
                }
            };
            changes.push((t.created_at, 0, id.get(), change));
        }
        for (id, (def, ts)) in &meta.indexes {
            if co_created.contains(id) {
                continue;
            }
            changes.push((*ts, 2, id.get(), CatalogChange::CreateIndex(def.clone())));
        }
        changes.sort_by_key(|c| (c.0, c.1, c.2));
        let mut history = Self::default();
        for (version, (commit_ts, _, _, change)) in (1u64..).zip(changes) {
            if commit_ts > meta.visible_ts {
                return Err(E::ObjectCreatedAfterState {
                    created_at: commit_ts,
                    visible_ts: meta.visible_ts,
                });
            }
            history.push(&CatalogRecord {
                commit_ts,
                catalog_version: CatalogVersion::new(version),
                change,
            })?;
        }
        if history.current.catalog_version != meta.catalog_version {
            return Err(E::CatalogVersionCountMismatch {
                version: meta.catalog_version,
                ddl_count: history.records.len(),
            });
        }
        Ok(history)
    }

    /// Appends a record after checking it: `commit_ts` above the last record's (and above 0),
    /// `catalog_version` the next version, and the catalog rules of `validate_meta` against
    /// the catalog before it. On an error the history is unchanged.
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn push(&mut self, record: &CatalogRecord) -> Result<(), crate::ReplayValidationError> {
        use crate::ReplayValidationError as E;
        let ts = record.commit_ts;
        let after = self
            .records
            .last()
            .map_or(Timestamp::new(0), |r| r.commit_ts);
        if ts <= after {
            return Err(E::CatalogTsNotAdvancing { ts, after });
        }
        let wrapped = Record::Catalog(record.clone());
        let view = At {
            meta: &self.current,
            visible_ts: Timestamp::new(ts.get() - 1),
        };
        validate_meta(&view, &wrapped)?;
        self.current.apply(&wrapped);
        let mut touched: Vec<TableId> = Vec::new();
        for op in record.change.ops() {
            let changed = match op {
                CatalogChange::CreateTable(def)
                | CatalogChange::CreateTableWithIndexes { table: def, .. } => Some(def.id),
                CatalogChange::AlterTable { table, .. } => Some(*table),
                _ => None,
            };
            if let Some(t) = changed
                && !touched.contains(&t)
            {
                touched.push(t);
            }
        }
        for t in touched {
            let def = self.current.tables[&t].def.clone();
            self.versions.entry(t).or_default().push((ts, def));
        }
        let Record::Catalog(record) = wrapped else {
            unreachable!("wrapped a catalog record")
        };
        self.records.push(record);
        Ok(())
    }

    /// The catalog version at `ts`: the version of the last record with `commit_ts ≤ ts`
    /// (0 before the first).
    pub fn version_at(&self, ts: Timestamp) -> CatalogVersion {
        self.records_through(ts)
            .last()
            .map_or(CatalogVersion::new(0), |r| r.catalog_version)
    }

    /// Table `id`'s definition at `ts` (its newest at or before `ts`) and its creation
    /// timestamp, if it was created at or before `ts`.
    pub fn table_at(&self, id: TableId, ts: Timestamp) -> Option<(&TableDef, Timestamp)> {
        let versions = self.versions.get(&id)?;
        let created = versions.first()?.0;
        versions
            .iter()
            .rev()
            .find(|(from, _)| *from <= ts)
            .map(|(_, def)| (def, created))
    }

    /// The catalog at `ts` as a meta state: `visible_ts = ts`, the catalog version at `ts`, the
    /// objects created at or before `ts`. The counters (`next_txn_id`, every table's
    /// `next_sequence`) are 0; the caller fills them.
    pub fn meta_at(&self, ts: Timestamp) -> DurableMeta {
        let mut tables = self.current.tables.clone();
        tables.retain(|_, t| t.created_at <= ts);
        for (id, t) in &mut tables {
            t.next_sequence = 0;
            if let Some((def, _)) = self.table_at(*id, ts) {
                t.def = def.clone();
            }
        }
        let mut indexes = BTreeMap::new();
        let mut views = BTreeMap::new();
        let mut schemas = std::collections::BTreeSet::new();
        let mut sequences = BTreeMap::new();
        let mut enums = BTreeMap::new();
        let mut comments = BTreeMap::new();
        for rec in self.records_through(ts) {
            for op in rec.change.ops() {
                match op {
                    CatalogChange::CreateTableWithIndexes { indexes: idxs, .. } => {
                        for idx in idxs {
                            indexes.insert(idx.id, (idx.clone(), rec.commit_ts));
                        }
                    }
                    CatalogChange::CreateIndex(def) => {
                        indexes.insert(def.id, (def.clone(), rec.commit_ts));
                    }
                    CatalogChange::RenameIndex { index, name } => {
                        if let Some((def, _)) = indexes.get_mut(index) {
                            def.name.clone_from(name);
                        }
                    }
                    CatalogChange::CreateView(def) => {
                        views.insert(def.name.clone(), def.clone());
                    }
                    CatalogChange::DropView { name } => {
                        views.remove(name);
                    }
                    CatalogChange::CreateSchema { name } => {
                        schemas.insert(name.clone());
                    }
                    CatalogChange::DropSchema { name } => {
                        schemas.remove(name);
                    }
                    CatalogChange::CreateSequence(def) | CatalogChange::AlterSequence(def) => {
                        sequences.insert(def.name.clone(), def.clone());
                    }
                    CatalogChange::DropSequence { name, .. } => {
                        sequences.remove(name);
                    }
                    CatalogChange::CreateEnum(def) | CatalogChange::AlterEnum(def) => {
                        enums.insert(def.id, def.clone());
                    }
                    CatalogChange::SetComment { target, comment } => {
                        crate::meta::apply_comment(&mut comments, target, comment.as_deref());
                    }
                    _ => {}
                }
            }
        }
        DurableMeta {
            visible_ts: ts,
            catalog_version: self.version_at(ts),
            next_txn_id: Default::default(),
            tables,
            indexes,
            views,
            schemas,
            sequences,
            enums,
            comments,
            lifecycle: self.current.lifecycle.at(ts),
        }
    }

    /// Every record, in commit order.
    pub fn records(&self) -> &[CatalogRecord] {
        &self.records
    }

    /// The records with `commit_ts ≤ ts` (a prefix).
    pub fn records_through(&self, ts: Timestamp) -> &[CatalogRecord] {
        let n = self.records.partition_point(|r| r.commit_ts <= ts);
        &self.records[..n]
    }

    /// The record committed at `ts`, if any.
    pub fn record_at(&self, ts: Timestamp) -> Option<&CatalogRecord> {
        let i = self.records.partition_point(|r| r.commit_ts < ts);
        self.records.get(i).filter(|r| r.commit_ts == ts)
    }

    /// The commit timestamp of the last record (0 for an empty history).
    pub fn last_ts(&self) -> Timestamp {
        self.records
            .last()
            .map_or(Timestamp::new(0), |r| r.commit_ts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rizzdb_core::{ColumnDef, ColumnId, DataType};

    fn table_def(id: u32) -> TableDef {
        TableDef {
            id: TableId::new(id),
            name: rizzdb_core::ObjectName::in_public(format!("t{id}")),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "v".to_owned(),
                    data_type: DataType::Text,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
            primary_key_index: Some(rizzdb_core::IndexId::new(id)),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    fn create_table(id: u32, pk_id: u32) -> CatalogChange {
        let mut table = table_def(id);
        table.primary_key_index = Some(IndexId::new(pk_id));
        let pk_index = IndexDef {
            id: IndexId::new(pk_id),
            name: format!("{}_pkey", table.name),
            table: table.id,
            kind: rizzdb_core::IndexKind::ordered_plain(vec![ColumnId::new(0)], vec![false], true),
        };
        CatalogChange::CreateTableWithIndexes {
            table,
            indexes: vec![pk_index],
        }
    }

    /// Lifecycle records keep the dropped objects and answer "ready / dropped at `ts`" through
    /// `meta_at`.
    #[test]
    fn lifecycle_records_are_versioned() {
        let mut h = CatalogHistory::default();
        let rec = |ts: u64, v: u64, change| CatalogRecord {
            commit_ts: Timestamp::new(ts),
            catalog_version: CatalogVersion::new(v),
            change,
        };
        h.push(&rec(1, 1, create_table(0, 0))).unwrap();
        h.push(&rec(
            2,
            2,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(1),
                name: "o".to_owned(),
                table: TableId::ZERO,
                kind: rizzdb_core::IndexKind::ordered_plain(
                    vec![ColumnId::new(1)],
                    vec![false],
                    false,
                ),
            }),
        ))
        .unwrap();
        h.push(&rec(
            4,
            3,
            CatalogChange::IndexReady {
                index: IndexId::new(1),
            },
        ))
        .unwrap();
        h.push(&rec(
            6,
            4,
            CatalogChange::DropIndex {
                index: IndexId::new(1),
            },
        ))
        .unwrap();
        assert!(
            !h.meta_at(Timestamp::new(3))
                .lifecycle
                .index_ready
                .contains_key(&IndexId::new(1))
        );
        let at5 = h.meta_at(Timestamp::new(5));
        assert_eq!(
            at5.lifecycle.index_ready[&IndexId::new(1)],
            Timestamp::new(4)
        );
        assert!(at5.lifecycle.index_dropped.is_empty());
        let at6 = h.meta_at(Timestamp::new(6));
        assert_eq!(
            at6.lifecycle.index_dropped[&IndexId::new(1)],
            Timestamp::new(6)
        );
        assert!(
            at6.indexes.contains_key(&IndexId::new(1)),
            "kept after the drop"
        );
        assert_eq!(h.version_at(Timestamp::new(6)), CatalogVersion::new(4));
        // An ordered index is never a representation.
        assert_eq!(at5.bitmap_indexes().count(), 0);
    }

    /// `AlterTable` versions a table's definition: `table_at` and `meta_at` return the
    /// definition of each timestamp; a drop of a projected column, of the primary key, a
    /// duplicate name and a NOT NULL add with a NULL default are rejected and change nothing.
    #[test]
    fn alter_table_versions_the_definition() {
        use rizzdb_core::{SchemaChange, Value};
        let mut h = CatalogHistory::default();
        let rec = |ts: u64, v: u64, change| CatalogRecord {
            commit_ts: Timestamp::new(ts),
            catalog_version: CatalogVersion::new(v),
            change,
        };
        let alter = |change| CatalogChange::AlterTable {
            table: TableId::ZERO,
            change,
        };
        h.push(&rec(1, 1, create_table(0, 0))).unwrap();
        let added = ColumnDef {
            name: "w".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        };
        h.push(&rec(
            3,
            2,
            alter(SchemaChange::AddColumn {
                column: added.clone(),
                default: Value::Int64(7),
            }),
        ))
        .unwrap();
        h.push(&rec(
            5,
            3,
            alter(SchemaChange::RenameColumn {
                column: ColumnId::new(1),
                name: "v2".to_owned(),
            }),
        ))
        .unwrap();
        h.push(&rec(
            6,
            4,
            CatalogChange::CreateIndex(IndexDef {
                id: IndexId::new(1),
                name: "i".to_owned(),
                table: TableId::ZERO,
                kind: rizzdb_core::IndexKind::Bitmap {
                    columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(2))],
                },
            }),
        ))
        .unwrap();
        let before = h.clone();
        for bad in [
            SchemaChange::DropColumn {
                column: ColumnId::new(2),
            },
            SchemaChange::DropColumn {
                column: ColumnId::ZERO,
            },
            SchemaChange::RenameColumn {
                column: ColumnId::new(2),
                name: "id".to_owned(),
            },
            SchemaChange::AddColumn {
                column: added.clone(),
                default: Value::Null,
            },
        ] {
            assert!(h.push(&rec(8, 5, alter(bad.clone()))).is_err(), "{bad:?}");
            assert_eq!(h, before);
        }
        h.push(&rec(
            8,
            5,
            alter(SchemaChange::DropColumn {
                column: ColumnId::new(1),
            }),
        ))
        .unwrap();
        let def = |ts| {
            h.table_at(TableId::ZERO, Timestamp::new(ts))
                .unwrap()
                .0
                .clone()
        };
        assert_eq!(def(2), table_def(0));
        assert_eq!(def(3).columns.len(), 3);
        assert_eq!(def(3).default_of(ColumnId::new(2)), &Value::Int64(7));
        assert_eq!(def(3).evolution.shape_version, 2);
        assert_eq!(def(4).columns[1].name, "v");
        assert_eq!(def(5).columns[1].name, "v2");
        assert_eq!(
            def(5).evolution.shape_version,
            2,
            "a rename keeps the shape"
        );
        assert!(!def(7).is_dropped(ColumnId::new(1)));
        assert_eq!(
            def(8).evolution.dropped.get(&ColumnId::new(1)),
            Some(&Timestamp::new(8))
        );
        assert_eq!(def(8).evolution.shape_version, 5);
        assert_eq!(
            h.table_at(TableId::ZERO, Timestamp::new(8)).unwrap().1,
            Timestamp::new(1)
        );
        for ts in 1..10 {
            assert_eq!(
                h.meta_at(Timestamp::new(ts)).tables[&TableId::ZERO].def,
                def(ts)
            );
        }
    }

    /// A valid DDL sequence from `(gap, op, target)` steps: op 0 creates a table, 1 and 2 an
    /// index (on table `target % tables`, or a table if none exists yet).
    fn ddl(steps: &[(u64, u8, u32)]) -> Vec<CatalogRecord> {
        let (mut tables, mut indexes) = (0u32, 0u32);
        let mut ts = 0u64;
        let mut out = Vec::new();
        for (version, &(gap, op, target)) in (1u64..).zip(steps) {
            ts += gap;
            let change = if op == 0 || tables == 0 {
                let tid = tables;
                let pk_id = indexes;
                tables += 1;
                indexes += 1;
                create_table(tid, pk_id)
            } else {
                let idx_id = indexes;
                indexes += 1;
                CatalogChange::CreateIndex(IndexDef {
                    id: IndexId::new(idx_id),
                    name: format!("i{indexes}"),
                    table: TableId::new(target % tables),
                    kind: rizzdb_core::IndexKind::Bitmap {
                        columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(0))],
                    },
                })
            };
            out.push(CatalogRecord {
                commit_ts: Timestamp::new(ts),
                catalog_version: CatalogVersion::new(version),
                change,
            });
        }
        out
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        /// `version_at`, `table_at` and `meta_at` equal a model that applies the records to a
        /// `DurableMeta` one by one, at every timestamp; `from_meta` of the final meta rebuilds
        /// the history.
        #[test]
        fn history_matches_a_model(
            steps in prop::collection::vec((1u64..4, 0u8..3, any::<u32>()), 0..24),
        ) {
            let records = ddl(&steps);
            let mut history = CatalogHistory::default();
            let mut model = DurableMeta::default();
            // Model snapshots: the meta after each record.
            let mut snapshots = vec![model.clone()];
            for r in &records {
                history.push(r).unwrap();
                let mut at = model.clone();
                at.visible_ts = Timestamp::new(r.commit_ts.get() - 1);
                at.validate_and_apply(&Record::Catalog(r.clone())).unwrap();
                model = at;
                snapshots.push(model.clone());
            }
            prop_assert_eq!(history.records(), &records[..]);
            let end = records.last().map_or(0, |r| r.commit_ts.get()) + 2;
            for ts in 0..end {
                let ts = Timestamp::new(ts);
                let n = records.iter().filter(|r| r.commit_ts <= ts).count();
                let mut expected = snapshots[n].clone();
                expected.visible_ts = ts;
                prop_assert_eq!(history.version_at(ts), expected.catalog_version);
                prop_assert_eq!(&history.meta_at(ts), &expected);
                for id in 0..=expected.tables.len() as u32 + 1 {
                    let id = TableId::new(id);
                    prop_assert_eq!(
                        history.table_at(id, ts),
                        expected.tables.get(&id).map(|t| (&t.def, t.created_at))
                    );
                }
                prop_assert_eq!(history.records_through(ts), &records[..n]);
                prop_assert_eq!(
                    history.record_at(ts),
                    records.iter().find(|r| r.commit_ts == ts)
                );
            }
            let mut final_meta = model.clone();
            final_meta.visible_ts = Timestamp::new(end);
            prop_assert_eq!(&CatalogHistory::from_meta(&final_meta).unwrap(), &history);
        }
    }

    #[test]
    fn push_rejects_broken_records_and_stays_unchanged() {
        let records = ddl(&[(1, 0, 0), (2, 1, 0), (1, 2, 0)]);
        let mut history = CatalogHistory::default();
        history.push(&records[0]).unwrap();
        let before = history.clone();
        let cases: Vec<(CatalogRecord, &str)> = vec![
            // Not after the last record.
            (
                CatalogRecord {
                    commit_ts: Timestamp::new(1),
                    ..records[1].clone()
                },
                "does not follow",
            ),
            // A skipped version.
            (
                CatalogRecord {
                    catalog_version: CatalogVersion::new(3),
                    ..records[1].clone()
                },
                "catalog version 3, expected 2",
            ),
            // A table with a non-dense id.
            (
                CatalogRecord {
                    change: create_table(5, 1),
                    ..records[1].clone()
                },
                "table id 5, expected 1",
            ),
            // An index on a missing table.
            (
                CatalogRecord {
                    change: CatalogChange::CreateIndex(IndexDef {
                        id: IndexId::new(1),
                        name: "i".to_owned(),
                        table: TableId::new(4),
                        kind: rizzdb_core::IndexKind::Bitmap {
                            columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(0))],
                        },
                    }),
                    ..records[1].clone()
                },
                "unknown table 4",
            ),
        ];
        for (record, rule) in cases {
            let err = history.push(&record).unwrap_err().to_string();
            assert!(err.contains(rule), "{err} does not name {rule}");
            assert_eq!(history, before);
        }
        // The first record at timestamp 0 is rejected too.
        let mut empty = CatalogHistory::default();
        let at_zero = CatalogRecord {
            commit_ts: Timestamp::new(0),
            ..records[0].clone()
        };
        assert!(
            empty
                .push(&at_zero)
                .unwrap_err()
                .to_string()
                .contains("does not follow")
        );
    }

    #[test]
    fn from_meta_rejects_an_inconsistent_meta() {
        let mut history = CatalogHistory::default();
        for r in ddl(&[(1, 0, 0), (1, 0, 0), (1, 1, 1)]) {
            history.push(&r).unwrap();
        }
        let meta = history.meta_at(Timestamp::new(10));
        assert_eq!(CatalogHistory::from_meta(&meta).unwrap(), history);
        // Version count differs.
        let mut bad = meta.clone();
        bad.catalog_version = CatalogVersion::new(4);
        assert!(
            CatalogHistory::from_meta(&bad)
                .unwrap_err()
                .to_string()
                .contains("catalog version 4 but 3")
        );
        // Two objects at one timestamp.
        let mut bad = meta.clone();
        bad.tables.get_mut(&TableId::new(1)).unwrap().created_at = Timestamp::new(1);
        assert!(
            CatalogHistory::from_meta(&bad)
                .unwrap_err()
                .to_string()
                .contains("does not follow")
        );
        // Created after the state.
        let mut bad = meta;
        bad.visible_ts = Timestamp::new(2);
        assert!(
            CatalogHistory::from_meta(&bad)
                .unwrap_err()
                .to_string()
                .contains("after the state")
        );
    }

    #[allow(clippy::unwrap_used)]
    fn verify_catalog_view_contract<V: CatalogView>(
        label: &str,
        view: &V,
        live_table: TableId,
        dropped_table: TableId,
        expected_ts: Timestamp,
        expected_cv: CatalogVersion,
        expected_idx: IndexId,
    ) {
        assert_eq!(view.visible_ts(), expected_ts, "{label}: visible_ts");
        assert_eq!(
            view.catalog_version(),
            expected_cv,
            "{label}: catalog_version"
        );
        assert_eq!(view.table_count(), 2, "{label}: table_count");
        assert!(view.table(live_table).is_some(), "{label}: live_table");
        assert!(
            view.table(dropped_table).is_some(),
            "{label}: dropped_table retained in history"
        );
        assert!(
            view.has_table_named(&rizzdb_core::ObjectName::in_public("live_t")),
            "{label}: live name in use"
        );
        assert!(
            !view.has_table_named(&rizzdb_core::ObjectName::in_public("drop_t")),
            "{label}: dropped name must be reusable"
        );
        assert!(
            view.indexes().contains_key(&expected_idx),
            "{label}: index present"
        );
        assert!(
            view.lifecycle().table_dropped.contains_key(&dropped_table),
            "{label}: dropped table tracked in lifecycle"
        );
        let snap = view.snapshot_meta();
        assert_eq!(
            snap.visible_ts, expected_ts,
            "{label}: snapshot_meta visible_ts"
        );
        assert_eq!(
            snap.catalog_version, expected_cv,
            "{label}: snapshot_meta catalog_version"
        );

        // validate_meta must reject commits targeting a dropped table across every CatalogView.
        let bad_commit = Record::Commit(crate::record::CommitRecord {
            txn_id: rizzdb_core::TxnId::new(99),
            commit_ts: expected_ts.next(),
            catalog_version: expected_cv,
            mutations: vec![crate::record::RowMutation {
                table: dropped_table,
                row_id: rizzdb_core::RowId::new(1),
                op: crate::record::MutationOp::Delete,
            }],
        });
        let err = validate_meta(view, &bad_commit).unwrap_err().to_string();
        assert!(
            err.contains("dropped table"),
            "{label}: expected dropped-table commit rejection, got: {err}"
        );

        // Commits targeting the live table at expected_ts.next() must validate cleanly.
        let ok_commit = Record::Commit(crate::record::CommitRecord {
            txn_id: rizzdb_core::TxnId::new(100),
            commit_ts: expected_ts.next(),
            catalog_version: expected_cv,
            mutations: vec![crate::record::RowMutation {
                table: live_table,
                row_id: rizzdb_core::RowId::new(1),
                op: crate::record::MutationOp::Delete,
            }],
        });
        validate_meta(view, &ok_commit)
            .unwrap_or_else(|e| panic!("{label}: live-table commit failed validation: {e}"));
    }

    #[test]
    fn catalog_view_conformance_all_impls_and_dropped_table_commit_rejection() {
        let t_live = TableId::new(0);
        let t_drop = TableId::new(1);
        let idx_id = IndexId::new(0);
        let make_tdef = |id: TableId, name: &str| TableDef {
            id,
            name: rizzdb_core::ObjectName::in_public(name),
            columns: vec![rizzdb_core::ColumnDef {
                name: "k".to_owned(),
                data_type: rizzdb_core::DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![],
            primary_key_index: None,
            storage: rizzdb_core::TableStorage::Lsm,
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let recs = [
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(1),
                catalog_version: CatalogVersion::new(1),
                change: CatalogChange::CreateTable(make_tdef(t_live, "live_t")),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(2),
                catalog_version: CatalogVersion::new(2),
                change: CatalogChange::CreateTable(make_tdef(t_drop, "drop_t")),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(3),
                catalog_version: CatalogVersion::new(3),
                change: CatalogChange::CreateIndex(IndexDef {
                    id: idx_id,
                    name: "i_live".to_owned(),
                    table: t_live,
                    kind: rizzdb_core::IndexKind::Bitmap {
                        columns: vec![rizzdb_core::BitmapColumn::plain(ColumnId::new(0))],
                    },
                }),
            }),
            Record::Catalog(CatalogRecord {
                commit_ts: Timestamp::new(4),
                catalog_version: CatalogVersion::new(4),
                change: CatalogChange::DropTable { table: t_drop },
            }),
        ];

        let mut meta = DurableMeta::default();
        let mut state = crate::state::DurableState::default();
        for r in &recs {
            meta.validate(r).unwrap();
            meta.apply(r);
            state.validate(r).unwrap();
            state.apply(r);
        }
        // Exercise `At` with a commit-gap timestamp strictly above `meta.visible_ts` (4).
        let at = At {
            meta: &meta,
            visible_ts: Timestamp::new(10),
        };

        verify_catalog_view_contract(
            "DurableMeta",
            &meta,
            t_live,
            t_drop,
            Timestamp::new(4),
            CatalogVersion::new(4),
            idx_id,
        );
        verify_catalog_view_contract(
            "DurableState",
            &state,
            t_live,
            t_drop,
            Timestamp::new(4),
            CatalogVersion::new(4),
            idx_id,
        );
        verify_catalog_view_contract(
            "At",
            &at,
            t_live,
            t_drop,
            Timestamp::new(10),
            CatalogVersion::new(4),
            idx_id,
        );
    }
}
