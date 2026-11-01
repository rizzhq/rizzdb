//! The multi-version row store with its key index and catalog history (Phase 2 spec,
//! "Version store", "Catalog history").

use std::collections::{BTreeMap, BTreeSet};

use nexdb_core::{CatalogVersion, Error, Result, Row, RowId, TableDef, TableId, Timestamp, Value};
use nexdb_log::{CommitRecord, MutationOp};

use crate::sync::{AtomicU64, Ordering, RwLock, write};

/// One DDL step.
#[derive(Clone, Debug)]
pub(crate) struct CatalogEntry {
    pub commit_ts: Timestamp,
    pub version: CatalogVersion,
    pub def: TableDef,
}

#[derive(Clone, Debug)]
pub(crate) struct Version {
    pub commit_ts: Timestamp,
    /// `None` is a tombstone.
    pub row: Option<Row>,
}

#[derive(Debug)]
pub(crate) struct TableVersions {
    /// Next `RowId` sequence; `fetch_add` under a read lock.
    pub next_sequence: AtomicU64,
    /// Version chains, strictly ascending `commit_ts`.
    pub rows: BTreeMap<RowId, Vec<Version>>,
    /// Every row that ever held a key and is not reclaimed yet.
    pub keys: BTreeMap<Value, BTreeSet<RowId>>,
}

/// Results of one GC pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    /// The horizon used.
    pub horizon: Timestamp,
    /// Versions removed.
    pub versions_removed: usize,
    /// Rows removed entirely.
    pub rows_removed: usize,
}

/// Version chains, key index and catalog history.
#[derive(Debug, Default)]
pub(crate) struct VersionStore {
    pub catalog: Vec<CatalogEntry>,
    pub tables: BTreeMap<TableId, TableVersions>,
}

/// The visible version of a chain at `ts`, `None` if absent or a tombstone.
fn visible_in(chain: &[Version], ts: Timestamp) -> Option<&Row> {
    chain.iter().rev().find(|v| v.commit_ts <= ts)?.row.as_ref()
}

impl VersionStore {
    pub fn catalog_version_at(&self, ts: Timestamp) -> CatalogVersion {
        self.catalog
            .iter()
            .take_while(|e| e.commit_ts <= ts)
            .last()
            .map_or(CatalogVersion::ZERO, |e| e.version)
    }

    pub fn latest_catalog_version(&self) -> CatalogVersion {
        self.catalog
            .last()
            .map_or(CatalogVersion::ZERO, |e| e.version)
    }

    pub fn table_def(&self, version: CatalogVersion, table: TableId) -> Result<&TableDef> {
        self.catalog
            .iter()
            .take_while(|e| e.version <= version)
            .map(|e| &e.def)
            .find(|d| d.id == table)
            .ok_or(Error::UnknownTable { table })
    }

    pub fn table_by_name(&self, version: CatalogVersion, name: &str) -> Result<TableId> {
        self.catalog
            .iter()
            .take_while(|e| e.version <= version)
            .find(|e| e.def.name == name)
            .map(|e| e.def.id)
            .ok_or_else(|| Error::UnknownTableName {
                name: name.to_owned(),
            })
    }

    pub fn table(&self, table: TableId) -> &TableVersions {
        &self.tables[&table]
    }

    /// Committed live rows at `ts`.
    pub fn committed_at(&self, table: TableId, ts: Timestamp) -> BTreeMap<RowId, Row> {
        self.table(table)
            .rows
            .iter()
            .filter_map(|(id, chain)| visible_in(chain, ts).map(|r| (*id, r.clone())))
            .collect()
    }

    /// The committed row visible at `ts`.
    pub fn visible(&self, table: TableId, id: RowId, ts: Timestamp) -> Option<&Row> {
        visible_in(self.table(table).rows.get(&id)?, ts)
    }

    /// Rows that ever held `key` (not reclaimed).
    pub fn key_rows(&self, table: TableId, key: &Value) -> impl Iterator<Item = RowId> + '_ {
        self.table(table)
            .keys
            .get(key)
            .into_iter()
            .flatten()
            .copied()
    }

    /// Whether the row has a version committed after `ts`.
    pub fn changed_after(&self, table: TableId, id: RowId, ts: Timestamp) -> bool {
        self.table(table)
            .rows
            .get(&id)
            .is_some_and(|c| c.last().is_some_and(|v| v.commit_ts > ts))
    }

    /// Whether any row holding `key` has a version committed after `ts`.
    pub fn key_changed_after(&self, table: TableId, key: &Value, ts: Timestamp) -> bool {
        self.key_rows(table, key)
            .any(|id| self.changed_after(table, id, ts))
    }

    /// Adds a table created at `commit_ts`.
    pub fn add_table(&mut self, entry: CatalogEntry, next_sequence: u64) {
        self.tables.insert(
            entry.def.id,
            TableVersions {
                next_sequence: AtomicU64::new(next_sequence),
                rows: BTreeMap::new(),
                keys: BTreeMap::new(),
            },
        );
        self.catalog.push(entry);
    }

    /// Adds a row version during recovery (one version per live row).
    pub fn restore_row(&mut self, table: TableId, id: RowId, commit_ts: Timestamp, row: Row) {
        let key = self.table_key(table, &row);
        let t = self.tables.get_mut(&table).expect("restored table exists");
        t.keys.entry(key).or_default().insert(id);
        t.rows.insert(
            id,
            vec![Version {
                commit_ts,
                row: Some(row),
            }],
        );
    }

    fn table_key(&self, table: TableId, row: &Row) -> Value {
        let def = &self
            .catalog
            .iter()
            .find(|e| e.def.id == table)
            .expect("table in catalog")
            .def;
        def.key_of(row).clone()
    }

    /// Appends one version per mutation (commit step 5).
    pub fn apply_commit(&mut self, record: &CommitRecord) {
        for m in &record.mutations {
            let key = match &m.op {
                MutationOp::Put(row) => Some(self.table_key(m.table, row)),
                MutationOp::Delete => None,
            };
            let t = self.tables.get_mut(&m.table).expect("validated table");
            if let Some(key) = key {
                t.keys.entry(key).or_default().insert(m.row_id);
            }
            let row = match &m.op {
                MutationOp::Put(row) => Some(row.clone()),
                MutationOp::Delete => None,
            };
            t.rows.entry(m.row_id).or_default().push(Version {
                commit_ts: record.commit_ts,
                row,
            });
        }
    }

    /// Reclaims versions no snapshot at or above `horizon` can see (ADR 0006).
    pub fn gc(&mut self, horizon: Timestamp) -> GcStats {
        let mut stats = GcStats {
            horizon,
            ..GcStats::default()
        };
        let defs: BTreeMap<TableId, TableDef> = self
            .catalog
            .iter()
            .map(|e| (e.def.id, e.def.clone()))
            .collect();
        for (id, table) in &mut self.tables {
            let def = &defs[id];
            let mut emptied = Vec::new();
            for (row_id, chain) in &mut table.rows {
                // The version visible at the horizon, and everything newer, is retained.
                let visible = chain.iter().rposition(|v| v.commit_ts <= horizon);
                let mut first_kept = visible.unwrap_or(0);
                if let Some(i) = visible
                    && chain[i].row.is_none()
                {
                    first_kept = i + 1; // a tombstone visible at the horizon hides nothing
                }
                if first_kept > 0 {
                    let key = chain
                        .iter()
                        .find_map(|v| v.row.as_ref())
                        .map(|r| def.key_of(r).clone());
                    stats.versions_removed += first_kept;
                    chain.drain(..first_kept);
                    if chain.is_empty() {
                        emptied.push((*row_id, key));
                    }
                }
            }
            for (row_id, key) in emptied {
                table.rows.remove(&row_id);
                stats.rows_removed += 1;
                if let Some(key) = key
                    && let Some(set) = table.keys.get_mut(&key)
                {
                    set.remove(&row_id);
                    if set.is_empty() {
                        table.keys.remove(&key);
                    }
                }
            }
        }
        stats
    }
}

/// Commit steps 5–6: apply under the store's write lock, then publish `visible_ts`. Readers only
/// see versions with `commit_ts <= visible_ts`, so they never observe part of a transaction.
pub(crate) fn apply_and_publish(
    store: &RwLock<VersionStore>,
    visible: &AtomicU64,
    commit_ts: Timestamp,
    apply: impl FnOnce(&mut VersionStore),
) {
    apply(&mut write(store));
    visible.store(commit_ts.get(), Ordering::Release);
}
