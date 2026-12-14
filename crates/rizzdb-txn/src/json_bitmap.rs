//! Engine-managed persistent dynamic JSON path roaring-bitmap indexes (`ADR-0049`).
//!
//! Each `IndexKind::JsonBitmap` index is maintained automatically on `INSERT`/`UPDATE`/`PATCH`/
//! `DELETE` commits, persisted as a CRC32C-checked `jbm-{id:08}.jbm` file via the engine's
//! [`rizzdb_log::Vfs`] on `CREATE INDEX`, `checkpoint()`, and `close()` (only after WAL durability reaches
//! `persisted_ts`), and loaded directly from disk on `Engine::open()` when
//! `persisted_ts == visible_ts` (falling back to a full rebuild from the recovered table if
//! missing, stale, ahead of `visible_ts`, or corrupted).
//!
//! MVCC snapshot isolation and uncommitted write overlays are exact: `LiveJsonBitmap` records the
//! row IDs mutated by each recent commit, so a query at `snapshot.read_ts` excludes rows mutated
//! after `read_ts`, uncommitted own writes, and cardinality-overflow rows from bitmap math and
//! rechecks only those rows against the snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;

use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, IndexId, Json, Result, Row, RowId, TableId, Timestamp,
    Value, ValueRange, coerce_shredded_scalar, json_extract_scalar, json_extract_typed,
};
use rizzdb_index::RoaringBitmap;
use rizzdb_index::json_bitmap::{JsonBitmapIndex, JsonBitmapStats};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_log::{CatalogChange, CatalogRecord, MutationOp, Record};
use rizzdb_sync::sync::Arc;

use crate::catalog::IndexEntry;
use crate::registry::{MaintenancePurpose, PinKind, SnapshotRegistry};
use crate::sidecar::{
    BuildInstallOutcome, LiveSidecar, SidecarBudget, SidecarIndex, SidecarIndexStore,
    sweep_orphan_sidecars,
};
use crate::table::{Projection, RowIdRange};
use crate::txn::WriteOp;
use crate::{Engine, EngineInner};

/// File name of a persisted dynamic JSON path bitmap index in the database directory.
pub(crate) fn jbm_filename(id: IndexId) -> String {
    format!("jbm-{:08}.jbm", id.get())
}

/// One predicate evaluated against a live [`rizzdb_core::IndexKind::JsonBitmap`] index.
#[derive(Clone, Debug)]
pub enum JsonBitmapPred<'a> {
    /// Path equals any of `values` (OR).
    Values {
        /// Dot-separated JSON path (optional leading `"$."`).
        path: &'a str,
        /// Candidate scalar values.
        values: &'a [Value],
    },
    /// Path interpreted as `target_type` falls within `range`.
    Range {
        /// Dot-separated JSON path (optional leading `"$."`).
        path: &'a str,
        /// Target SQL scalar type (`Text`, `Int64`, `Float64`, `Bool`).
        target_type: DataType,
        /// Inclusive/exclusive range bounds.
        range: &'a ValueRange,
    },
}

/// Result of [`crate::Txn::json_bitmap_facet_counts`] (`ADR-0049`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsonFacetResult {
    /// Rows matching all base, range, and selection conditions.
    pub matched: usize,
    /// Per counted JSON path: `(value, count)` pairs in sorted `Value` order, excluding zeros.
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Number of committed rows fetched from storage for MVCC/overflow rechecks.
    pub rows_fetched: usize,
}

pub(crate) enum BufferedJbmOp {
    Delete(u32),
    Put { doc_id: u32, json: Option<Json> },
}

impl SidecarIndex for JsonBitmapIndex {
    type Meta = ColumnId;
    type Op = BufferedJbmOp;
    type Scratch = ();
    const REBASE_ON_PERSIST: bool = false;

    fn empty(max_index_bytes: usize) -> Self {
        Self::new().with_max_bytes(max_index_bytes)
    }

    fn filename(id: IndexId) -> String {
        jbm_filename(id)
    }

    fn configure_budget(&mut self, max_index_bytes: usize) {
        self.set_max_bytes(max_index_bytes);
    }

    fn touches_mutation(column: &ColumnId, op: &MutationOp) -> bool {
        match op {
            MutationOp::Patch { slots, .. } => slots.iter().any(|(c, _)| *c == *column),
            MutationOp::Put(_) | MutationOp::Delete => true,
        }
    }

    fn extract_op(
        column: &ColumnId,
        doc_id: u32,
        op: &MutationOp,
        post_image: Option<&Row>,
        _scratch: &mut (),
    ) -> Option<BufferedJbmOp> {
        match op {
            MutationOp::Delete => Some(BufferedJbmOp::Delete(doc_id)),
            MutationOp::Put(row) => {
                let json = match row.get(*column) {
                    Some(Value::Json(j)) => Some(j.clone()),
                    _ => None,
                };
                Some(BufferedJbmOp::Put { doc_id, json })
            }
            MutationOp::Patch { .. } => post_image.map(|row| {
                let json = match row.get(*column) {
                    Some(Value::Json(j)) => Some(j.clone()),
                    _ => None,
                };
                BufferedJbmOp::Put { doc_id, json }
            }),
        }
    }

    fn apply_live_mutation(
        &mut self,
        column: &ColumnId,
        doc_id: u32,
        op: &MutationOp,
        post_image: Option<&Row>,
        _scratch: &mut (),
        _persist_ops: Option<&mut Vec<BufferedJbmOp>>,
    ) -> Option<usize> {
        match op {
            MutationOp::Delete => {
                self.remove_doc(doc_id);
                Some(32)
            }
            MutationOp::Put(row) => {
                let json = match row.get(*column) {
                    Some(Value::Json(j)) => Some(j),
                    _ => None,
                };
                let hint = 64usize.saturating_add(json.map_or(0, |j| j.as_str().len()));
                self.insert_doc_json(doc_id, json);
                Some(hint)
            }
            MutationOp::Patch { .. } => {
                if let Some(row) = post_image {
                    let json = match row.get(*column) {
                        Some(Value::Json(j)) => Some(j),
                        _ => None,
                    };
                    let hint = 64usize.saturating_add(json.map_or(0, |j| j.as_str().len()));
                    self.insert_doc_json(doc_id, json);
                    Some(hint)
                } else {
                    None
                }
            }
        }
    }

    fn replay_op(&mut self, op: BufferedJbmOp, _scratch: &mut ()) -> u32 {
        match op {
            BufferedJbmOp::Delete(doc_id) => {
                self.remove_doc(doc_id);
                doc_id
            }
            BufferedJbmOp::Put { doc_id, json } => {
                self.insert_doc_json(doc_id, json.as_ref());
                doc_id
            }
        }
    }

    fn ops_bytes(ops: &[BufferedJbmOp]) -> usize {
        32 + ops
            .iter()
            .map(|op| match op {
                BufferedJbmOp::Delete(_) => 24,
                BufferedJbmOp::Put { json, .. } => {
                    48 + json.as_ref().map_or(0, |j| j.as_str().len())
                }
            })
            .sum::<usize>()
    }

    fn index_memory_bytes(&self) -> usize {
        self.stats().memory_bytes
    }

    fn eager_refresh_bytes(&self, _touched_docs: usize) -> bool {
        self.live_docs().len() <= 2_048
    }

    fn snapshot_for_persist(&self) -> Self {
        self.clone()
    }

    fn write_with_ts(
        &self,
        ts: u64,
        write_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.write_with_ts(ts, write_chunk)
    }
}

/// One live dynamic JSON path bitmap index managed by the engine (`ADR-0063`).
pub(crate) type LiveJsonBitmap = LiveSidecar<JsonBitmapIndex>;

/// Registry of all live [`rizzdb_core::IndexKind::JsonBitmap`] indexes on an [`EngineInner`]
/// (`ADR-0063`).
pub(crate) type JsonBitmapStore = SidecarIndexStore<JsonBitmapIndex>;

impl Default for JsonBitmapStore {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonBitmapStore {
    pub(crate) fn new() -> Self {
        Self::with_budget(
            usize::try_from(crate::LsmConfig::default().memory_budget).unwrap_or(usize::MAX),
        )
    }

    pub(crate) fn with_budget(memory_budget: usize) -> Self {
        let quarter = (memory_budget / 4).clamp(64 * 1024, 32 * 1024 * 1024);
        Self::with_sidecar_budget(SidecarBudget {
            max_buffer_bytes: quarter,
            max_index_bytes: quarter,
            max_resident_bytes: None,
        })
    }

    pub(crate) fn max_index_bytes(&self) -> usize {
        self.budget().max_index_bytes
    }
}

fn build_json_bitmap_from_groups(
    groups: &[(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)],
    slot_u16: u16,
    max_index_bytes: usize,
) -> Result<JsonBitmapIndex> {
    let mut idx = JsonBitmapIndex::new().with_max_bytes(max_index_bytes);
    let mut doc_ids: Vec<u32> = Vec::new();
    let mut non_null_buf: Vec<u32> = Vec::new();
    for (run, g_idx) in groups {
        let g = &run.groups()[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        if doc_ids.is_empty() {
            continue;
        }
        idx.add_live_docs(&doc_ids);
        let chunk = run.chunk_for_scan(*g_idx, rizzdb_lsm::group::ChunkId::Slot(slot_u16))?;
        let vc = chunk.slot();
        if let Some((subcols, residual)) = vc.shredded_parts() {
            let non_null_ids: &[u32] = if vc.has_nulls() {
                non_null_buf.clear();
                for (i, &id) in doc_ids.iter().enumerate() {
                    if vc.is_valid(i) {
                        non_null_buf.push(id);
                    }
                }
                &non_null_buf
            } else {
                &doc_ids
            };
            for sc in subcols {
                let col =
                    sc.chunk
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                idx.insert_shredded_column(sc.path, &col, non_null_ids);
            }
            if let Some(res_vc) = residual {
                let res_col =
                    res_vc
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                if let rizzdb_core::ColumnVec::Json(v) = res_col.data() {
                    for ((j_val, &valid), &id) in v
                        .iter()
                        .zip(res_col.validity().iter())
                        .zip(non_null_ids.iter())
                    {
                        if valid {
                            idx.insert_residual_json(id, j_val);
                        }
                    }
                }
            }
        } else {
            let col = vc
                .decode_all_column()
                .map_err(|reason| Error::StorageCorrupted {
                    file: run.name().to_owned(),
                    offset: 0,
                    reason,
                })?;
            if let rizzdb_core::ColumnVec::Json(v) = col.data() {
                for ((j_val, &valid), &id) in
                    v.iter().zip(col.validity().iter()).zip(doc_ids.iter())
                {
                    if valid {
                        idx.insert_residual_json(id, j_val);
                    }
                }
            }
        }
    }
    Ok(idx)
}

impl EngineInner {
    fn build_json_bitmap_from_table(
        &self,
        id: IndexId,
        table: TableId,
        column: ColumnId,
        ts: Timestamp,
    ) -> Result<(JsonBitmapIndex, bool)> {
        let cat = self.catalog_snapshot();
        let version = cat.catalog.catalog_version_at(ts);
        let table_def = cat.catalog.table_def(version, table)?.clone();
        let tbl = cat
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?
            .clone();
        let reader = tbl.reader.clone();
        drop(cat);

        let max_index_bytes = self.json_bitmaps.max_index_bytes();
        let slot = column.index();
        if let Some(lsm) = tbl.storage()
            && let Some(runs) = lsm.clean_column_runs_at(ts, &[slot])
            && let Ok(slot_u16) = u16::try_from(slot)
            && runs
                .iter()
                .all(|r| r.groups().iter().all(|g| g.last_seq <= u64::from(u32::MAX)))
        {
            let mut all_groups: Vec<(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
            for run in runs {
                for g_idx in 0..run.groups().len() {
                    all_groups.push((std::sync::Arc::clone(&run), g_idx));
                }
            }
            let executor = self.tasks.executor.as_deref();
            let workers = executor.map_or(0, crate::Executor::concurrent_workers);
            if workers >= 1 && all_groups.len() >= 4 {
                let num_shards = (1 + workers).min(4).min(all_groups.len() / 2);
                let total = all_groups.len();
                let mut tasks = Vec::with_capacity(num_shards);
                for s in 0..num_shards {
                    let start = (s * total) / num_shards;
                    let end = ((s + 1) * total) / num_shards;
                    let slice = all_groups[start..end].to_vec();
                    tasks.push(move || {
                        build_json_bitmap_from_groups(&slice, slot_u16, max_index_bytes)
                    });
                }
                let shards =
                    crate::executor::run_parallel(executor, crate::TaskName::Build(id), tasks)?;
                let mut iter = shards.into_iter();
                let mut merged = iter
                    .next()
                    .unwrap_or_else(|| JsonBitmapIndex::new().with_max_bytes(max_index_bytes));
                for shard in iter {
                    merged.merge_disjoint(shard);
                }
                return Ok((merged, false));
            }
            return Ok((
                build_json_bitmap_from_groups(&all_groups, slot_u16, max_index_bytes)?,
                false,
            ));
        }

        let mut idx = JsonBitmapIndex::new().with_max_bytes(max_index_bytes);
        let mut saw_u64 = false;
        let cols = [column];
        let mut cursor = reader.scan(
            ts,
            RowIdRange::all(),
            Projection::Columns {
                def: &table_def,
                columns: &cols,
            },
            &[],
        )?;
        loop {
            let chunk = cursor.next_chunk(4_096)?;
            let batch = chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch");
            let col = &batch.columns[0];
            let validity = col.validity();
            match col.data() {
                rizzdb_core::ColumnVec::Json(v) => {
                    for (j, row_id) in batch.row_ids.iter().enumerate() {
                        if let Ok(doc_id) = u32::try_from(row_id.sequence) {
                            let json = validity[j].then_some(&v[j]);
                            idx.insert_doc_json(doc_id, json);
                        } else {
                            saw_u64 = true;
                        }
                    }
                }
                _ => {
                    for row_id in &batch.row_ids {
                        if let Ok(doc_id) = u32::try_from(row_id.sequence) {
                            idx.insert_doc_json(doc_id, None);
                        } else {
                            saw_u64 = true;
                        }
                    }
                }
            }
            if !chunk.more {
                break;
            }
        }
        Ok((idx, saw_u64))
    }

    /// Called on `Engine::open()`: sweeps orphaned `jbm-*.jbm` / `jbm-*.jbm.tmp` files not
    /// belonging to a live JSON bitmap index in the recovered catalog, then loads every live
    /// [`rizzdb_core::IndexKind::JsonBitmap`] index directly from its persisted `jbm-{id:08}.jbm`
    /// file if present, CRC-valid, and `persisted_ts == visible_ts`; otherwise rebuilds it from
    /// the recovered table and persists it.
    pub(crate) fn load_or_rebuild_json_bitmaps(&self, dir_entries: &[String]) -> Result<()> {
        let cat = self.catalog_snapshot();
        let latest = cat.catalog.latest_catalog_version();
        let visible_ts = self.visible_ts();
        let mut defs: Vec<IndexDef> = Vec::new();
        for entry in &cat.catalog.indexes {
            if entry.def.is_json_bitmap()
                && !cat.catalog.index_dropped(latest, entry.def.id)
                && cat.catalog.table_def(latest, entry.def.table).is_ok()
            {
                defs.push(entry.def.clone());
            }
        }
        drop(cat);

        let live_names: HashSet<String> = defs.iter().map(|d| jbm_filename(d.id)).collect();
        sweep_orphan_sidecars(self.vfs.as_ref(), dir_entries, "jbm-", ".jbm", &live_names)?;

        for def in defs {
            let Some(col) = def.json_bitmap_column() else {
                continue;
            };
            let file_name = jbm_filename(def.id);
            let loaded = if self.vfs.exists(&file_name).unwrap_or(false) {
                // Exact equality `persisted_ts == visible_ts` rejects both stale sidecars and
                // future/uncommitted sidecars from a crash before WAL durability.
                const MAX_JBM_FILE_LEN: usize = 256 * 1024 * 1024;
                self.vfs
                    .open_read(&file_name)
                    .ok()
                    .and_then(|rf| {
                        let len = usize::try_from(rf.len().ok()?).ok()?;
                        if len > MAX_JBM_FILE_LEN {
                            return None;
                        }
                        rf.read_at(0, len).ok()
                    })
                    .and_then(|bytes| JsonBitmapIndex::decode_with_ts(&bytes).ok())
                    .filter(|(persisted_ts, _)| *persisted_ts == visible_ts.get())
            } else {
                None
            };

            if let Some((persisted_ts, idx)) = loaded {
                let has_u64 = self.committer_section().is_some_and(|s| {
                    s.durable
                        .meta()
                        .tables
                        .get(&def.table)
                        .is_some_and(|t| t.next_sequence > u64::from(u32::MAX) + 1)
                });
                self.json_bitmaps.register(
                    def.id,
                    def.table,
                    col,
                    idx,
                    false,
                    Timestamp::new(persisted_ts),
                    visible_ts,
                    has_u64,
                );
            } else {
                let (idx, saw_u64) =
                    self.build_json_bitmap_from_table(def.id, def.table, col, visible_ts)?;
                let live = self.json_bitmaps.register(
                    def.id, def.table, col, idx, true, visible_ts, visible_ts, saw_u64,
                );
                JsonBitmapStore::persist_one(&live, self.vfs.as_ref(), visible_ts, |t| {
                    self.lsm_env.make_durable(t)
                })?;
            }
        }
        self.reconcile_memory_budget();
        Ok(())
    }

    /// Commits `CREATE INDEX ... USING BITMAP (json_col)`, pins `commit_ts` and registers a
    /// `Building` commit buffer *before* dropping `CommitSection`, builds the dynamic JSON path
    /// bitmap index over existing rows at `commit_ts`, replays all concurrent commits that landed
    /// during the scan, and persists `jbm-{id:08}.jbm` to disk.
    pub(crate) fn create_json_bitmap_index_inner(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        let mut section = self.ddl_section()?;
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version) =
            {
                let store = section.catalog.clone();
                let latest = store.catalog.latest_catalog_version();
                let table_def = store.catalog.table_def(latest, table)?.clone();
                let id =
                    IndexId::new(u32::try_from(store.catalog.indexes.len()).map_err(|_| {
                        Error::InvalidSchema {
                            message: "too many indexes".to_owned(),
                        }
                    })?);
                let def = IndexDef::json_bitmap(id, name, table, column);
                def.validate(&table_def)?;
                if store.catalog.indexes.iter().any(|e| {
                    e.def.name == def.name && !store.catalog.index_dropped(latest, e.def.id)
                }) {
                    return Err(Error::TableExists { name: def.name });
                }
                (def, latest.next())
            };

        let create = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        self.ddl_append(&mut section, &create, "create_json_bitmap_index")?;
        section.push_history(&create);
        let _poison = crate::PoisonOnUnwind(&self.poisoned);

        let entry_def = def.clone();
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_index(IndexEntry {
                    commit_ts,
                    version,
                    def: entry_def,
                });
            },
            |section| section.publish(&create, &[]),
        );
        // Pin `commit_ts` and register the `Building` buffer while still holding `CommitSection`
        // so GC cannot prune `commit_ts` and no concurrent commit can slip past the backfill.
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), commit_ts, "published under CommitSection");
        let live = self
            .json_bitmaps
            .register_building(def.id, def.table, column, commit_ts);
        drop(section);
        drop(previous);

        // Catalog DDL is already durably committed in WAL and published at `commit_ts`;
        // post-commit backfill degrades to `scan_fallback` on transient read error rather than
        // returning a definite error to the caller.
        let _ = self.finish_staged_jbm_build(def.id, table, column, commit_ts, &live);
        drop(pin);
        Ok((def.id, commit_ts))
    }

    /// Runs the post-section JSON-bitmap backfill, buffered-commit catch-up, and persistence for a
    /// newly registered `Building` JSON-bitmap index (`ADR-0060`).
    pub(crate) fn finish_staged_jbm_build(
        &self,
        index_id: IndexId,
        table: TableId,
        column: ColumnId,
        commit_ts: Timestamp,
        live: &Arc<LiveJsonBitmap>,
    ) -> Result<()> {
        let Ok(_gate) = self.close.enter() else {
            return Ok(());
        };
        let built = self.build_json_bitmap_from_table(index_id, table, column, commit_ts);
        let (idx, saw_u64) = match built {
            Ok(v) => v,
            Err(e) => {
                live.fail_build();
                self.reconcile_memory_budget();
                return Err(e);
            }
        };

        if live.finish_build(idx, saw_u64, commit_ts, false) == BuildInstallOutcome::Aborted {
            self.reconcile_memory_budget();
            return Ok(());
        }

        if !live.is_dropped() {
            // The live index is already consistent in memory and the catalog DDL is durable in the
            // WAL; treat optional disk-cache write as best-effort so an I/O error leaves
            // `live.dirty = true` for the next checkpoint/close instead of evicting the live index.
            let _ = JsonBitmapStore::persist_one(live, self.vfs.as_ref(), self.visible_ts(), |t| {
                self.lsm_env.make_durable(t)
            });
        }
        self.reconcile_memory_budget();
        Ok(())
    }
}

impl Engine {
    /// Creates an engine-managed persistent [`rizzdb_core::IndexKind::JsonBitmap`] index over a `Json` column
    /// (`ADR-0049`).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `TableExists`, `InvalidSchema`, `Poisoned`, or VFS I/O errors.
    pub fn create_json_bitmap_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        self.inner
            .create_json_bitmap_index_inner(name, table, column)
    }

    /// Returns statistics (`doc_count`, `path_count`, `value_count`, `memory_bytes`) for a live
    /// dynamic JSON path bitmap index.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` / `UnknownIndex` if `index_name` is not a live JSON bitmap index.
    pub fn json_bitmap_stats(&self, index_name: &str) -> Result<JsonBitmapStats> {
        let ro = self.begin_read_only();
        let idx_id = ro.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown json bitmap index {index_name:?}"),
        })?;
        let live = self
            .inner
            .json_bitmaps
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        let state = live.read_state();
        Ok(state.index.stats())
    }
}

fn eval_json_scalar(val: &Value, path: &str) -> Option<Value> {
    let Value::Json(j) = val else {
        return None;
    };
    json_extract_scalar(j, path).ok().flatten()
}

fn match_json_values_row(val: &Value, path: &str, values: &[Value]) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    if let Some(sv) = eval_json_scalar(val, path) {
        return values.iter().any(|target| {
            if sv == *target {
                return true;
            }
            match target {
                Value::Float64(_) => coerce_shredded_scalar(&sv, DataType::Float64) == *target,
                Value::Text(_) => coerce_shredded_scalar(&sv, DataType::Text) == *target,
                _ => false,
            }
        });
    }
    values.iter().any(|target| {
        let Some(dt) = DataType::of_literal(target) else {
            return false;
        };
        json_extract_typed(j, path, dt).ok().as_ref() == Some(target)
    })
}

fn match_json_range_row(
    val: &Value,
    path: &str,
    target_type: DataType,
    range: &ValueRange,
) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    let Ok(extracted) = json_extract_typed(j, path, target_type) else {
        return false;
    };
    if extracted == Value::Null {
        return false;
    }
    let lo_ok = match &range.lower {
        Bound::Unbounded => true,
        Bound::Included(l) => extracted >= *l,
        Bound::Excluded(l) => extracted > *l,
    };
    if !lo_ok {
        return false;
    }
    match &range.upper {
        Bound::Unbounded => true,
        Bound::Included(u) => extracted <= *u,
        Bound::Excluded(u) => extracted < *u,
    }
}

impl crate::Txn<'_> {
    /// Collects own-write `(doc_id_bm, has_u64_row_ids, Option<Value>)` entries for `(table, column)`.
    fn own_json_writes(
        &self,
        table: TableId,
        column: ColumnId,
    ) -> (RoaringBitmap, bool, HashMap<u32, Option<Value>>) {
        let mut bm = RoaringBitmap::new();
        let mut has_u64 = false;
        let mut map = HashMap::new();
        for ((_, id), op) in self
            .writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
        {
            if let Ok(doc_id) = u32::try_from(id.sequence) {
                bm.insert(doc_id);
                let val = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        Some(
                            row.values()
                                .get(column.index())
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                    }
                    WriteOp::Delete(..) => None,
                };
                map.insert(doc_id, val);
            } else {
                has_u64 = true;
            }
        }
        (bm, has_u64, map)
    }

    /// Evaluates a conjunction of [`JsonBitmapPred`]s on `index` at the transaction's snapshot
    /// with uncommitted writes overlaid, returning exact matching [`Candidates`] (`ADR-0049`).
    ///
    /// # Errors
    ///
    /// `UnknownIndex`, `InvalidQuery`, `NotCovered`, `SnapshotTooOld`, or storage read errors.
    pub fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[JsonBitmapPred<'_>],
    ) -> Result<Candidates> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, index)?.clone();
        let Some(col) = def.json_bitmap_column() else {
            return Err(Error::InvalidQuery {
                message: format!("index {:?} is not a JSON bitmap index", def.name),
            });
        };
        let table = def.table;
        let read_ts = self.snapshot.read_ts;
        let staged_dropped = cat.index_dropped(version, index);
        self.guarded(Some(table), || {
            if staged_dropped || self.is_staged_index(index) {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let live = self
                .engine
                .json_bitmaps
                .get(index)
                .ok_or(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                })?;
            let (own_bm, own_has_u64, own_map) = self.own_json_writes(table, col);
            if own_has_u64 {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let (mut hits, uncertain, dirty) = {
                let state = live.read_state();
                if state.uses_scan_fallback() || state.has_u64_row_ids {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                }
                let Some(dirty) = state.dirty_after(read_ts.get()) else {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                };
                let mut unc = RoaringBitmap::new();
                let mut acc: Option<RoaringBitmap> = None;
                for pred in preds {
                    let (h, u) = match pred {
                        JsonBitmapPred::Values { path, values } => {
                            state.index.match_values(path, values)
                        }
                        JsonBitmapPred::Range {
                            path,
                            target_type,
                            range,
                        } => state.index.match_range(path, *target_type, range),
                    };
                    unc |= u;
                    acc = Some(match acc {
                        Some(prev) => prev & h,
                        None => h,
                    });
                }
                let hits = acc.unwrap_or_else(|| state.index.live_docs().clone());
                (hits, unc, dirty)
            };

            let mut recheck = dirty;
            recheck |= &own_bm;
            recheck |= &uncertain;

            if !recheck.is_empty() {
                hits -= &recheck;
                let to_fetch_bm = &recheck - &own_bm;
                if !to_fetch_bm.is_empty() {
                    let table_def = self.table_def_unguarded(table)?;
                    let authority = self.reader_of(table);
                    let mut chunk = Vec::with_capacity(4096.min(to_fetch_bm.len() as usize));
                    let mut iter = to_fetch_bm.iter();
                    loop {
                        chunk.clear();
                        for d in iter.by_ref().take(4096) {
                            chunk.push(RowId::new(u64::from(d)));
                        }
                        if chunk.is_empty() {
                            break;
                        }
                        rizzdb_core::check_query_cancel()?;
                        let batch = authority
                            .multi_get(
                                read_ts,
                                &chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &[col],
                                },
                            )?
                            .into_batch()
                            .expect("projected multi_get");
                        for (r, row_id) in batch.row_ids.iter().enumerate() {
                            let val = batch.columns[0].get(r);
                            let ok = preds.iter().all(|p| match p {
                                JsonBitmapPred::Values { path, values } => {
                                    match_json_values_row(&val, path, values)
                                }
                                JsonBitmapPred::Range {
                                    path,
                                    target_type,
                                    range,
                                } => match_json_range_row(&val, path, *target_type, range),
                            });
                            if ok && let Ok(d) = u32::try_from(row_id.sequence) {
                                hits.insert(d);
                            }
                        }
                    }
                }
                for (doc_id, opt_val) in own_map {
                    let Some(val) = opt_val else {
                        continue;
                    };
                    let ok = preds.iter().all(|p| match p {
                        JsonBitmapPred::Values { path, values } => {
                            match_json_values_row(&val, path, values)
                        }
                        JsonBitmapPred::Range {
                            path,
                            target_type,
                            range,
                        } => match_json_range_row(&val, path, *target_type, range),
                    });
                    if ok {
                        hits.insert(doc_id);
                    }
                }
            }

            Ok(Candidates::from_u32(&hits))
        })
    }

    /// Computes exact disjunctive JSON path facet counts and total matched rows over `index`
    /// restricted to optional scalar `base` rows (`ADR-0049`).
    ///
    /// Returns `(matched, json_columns, rows_fetched)` at the transaction's snapshot with
    /// uncommitted writes overlaid.
    ///
    /// # Errors
    ///
    /// `UnknownIndex`, `InvalidQuery`, `NotCovered`, `SnapshotTooOld`, or storage read errors.
    pub fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&Candidates>,
        base_not: Option<&Candidates>,
        ranges: &[(String, DataType, ValueRange)],
        selections: &[(String, Vec<Value>)],
        counts: &[String],
    ) -> Result<JsonFacetResult> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, index)?.clone();
        let Some(col) = def.json_bitmap_column() else {
            return Err(Error::InvalidQuery {
                message: format!("index {:?} is not a JSON bitmap index", def.name),
            });
        };
        let table = def.table;
        let read_ts = self.snapshot.read_ts;
        let staged_dropped = cat.index_dropped(version, index);
        self.guarded(Some(table), || {
            if staged_dropped || self.is_staged_index(index) {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let live = self
                .engine
                .json_bitmaps
                .get(index)
                .ok_or(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                })?;
            let (own_bm, own_has_u64, own_map) = self.own_json_writes(table, col);
            if own_has_u64 {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let base_u32 = base.map(Candidates::to_u32);
            let not_u32 = base_not.map(Candidates::to_u32);

            let (mut matched, mut count_maps, recheck) = {
                let state = live.read_state();
                if state.uses_scan_fallback() || state.has_u64_row_ids {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                }
                let Some(dirty) = state.dirty_after(read_ts.get()) else {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                };
                let mut uncertain = RoaringBitmap::new();
                let mut range_bms: Vec<RoaringBitmap> = Vec::with_capacity(ranges.len());
                for (path, ty, range) in ranges {
                    let (h, u) = state.index.match_range(path, *ty, range);
                    uncertain |= u;
                    range_bms.push(h);
                }
                let mut sel_bms: Vec<RoaringBitmap> = Vec::with_capacity(selections.len());
                for (path, values) in selections {
                    let (h, u) = state.index.match_values(path, values);
                    uncertain |= u;
                    sel_bms.push(h);
                }
                let mut live_or_base = match &base_u32 {
                    Some(b) => b.clone(),
                    None => state.index.live_docs().clone(),
                };
                if let Some(not) = &not_u32 {
                    live_or_base -= not;
                }
                // Also capture any overflow docs for counted paths up front.
                for path in counts {
                    let (_, u) = state.index.count_path(path, &live_or_base);
                    uncertain |= u;
                }

                let mut recheck = dirty;
                recheck |= &own_bm;
                recheck |= &uncertain;
                if let Some(b) = &base_u32 {
                    recheck &= b;
                }
                if let Some(not) = &not_u32 {
                    recheck -= not;
                }

                let mut clean_base = live_or_base;
                clean_base -= &recheck;
                for rbm in &range_bms {
                    clean_base &= rbm;
                }

                let mut all_matched = clean_base.clone();
                for sbm in &sel_bms {
                    all_matched &= sbm;
                }
                let matched = usize::try_from(all_matched.len()).unwrap_or(usize::MAX);

                let mut count_maps: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(counts.len());
                for path in counts {
                    let norm = path.strip_prefix("$.").unwrap_or(path);
                    let mut path_base = clean_base.clone();
                    for ((sel_path, _), sbm) in selections.iter().zip(&sel_bms) {
                        let sel_norm = sel_path.strip_prefix("$.").unwrap_or(sel_path);
                        if sel_norm != norm {
                            path_base &= sbm;
                        }
                    }
                    let (entries, _) = state.index.count_path(path, &path_base);
                    let mut m = BTreeMap::new();
                    for (v, n) in entries {
                        m.insert(v, n);
                    }
                    count_maps.push(m);
                }
                (matched, count_maps, recheck)
            };

            let mut rows_fetched = 0usize;
            if !recheck.is_empty() {
                let mut eval_row = |val: &Value| {
                    for (path, ty, range) in ranges {
                        if !match_json_range_row(val, path, *ty, range) {
                            return;
                        }
                    }
                    let meets: Vec<bool> = selections
                        .iter()
                        .map(|(path, vals)| match_json_values_row(val, path, vals))
                        .collect();
                    if meets.iter().all(|&m| m) {
                        matched += 1;
                    }
                    for (map, path) in count_maps.iter_mut().zip(counts) {
                        let norm = path.strip_prefix("$.").unwrap_or(path);
                        let meets_others = selections
                            .iter()
                            .zip(&meets)
                            .all(|((sp, _), &m)| m || sp.strip_prefix("$.").unwrap_or(sp) == norm);
                        if meets_others && let Some(sv) = eval_json_scalar(val, path) {
                            *map.entry(sv).or_default() += 1;
                        }
                    }
                };

                let to_fetch_bm = &recheck - &own_bm;
                if !to_fetch_bm.is_empty() {
                    let table_def = self.table_def_unguarded(table)?;
                    let authority = self.reader_of(table);
                    let mut chunk = Vec::with_capacity(4096.min(to_fetch_bm.len() as usize));
                    let mut iter = to_fetch_bm.iter();
                    loop {
                        chunk.clear();
                        for d in iter.by_ref().take(4096) {
                            chunk.push(RowId::new(u64::from(d)));
                        }
                        if chunk.is_empty() {
                            break;
                        }
                        rizzdb_core::check_query_cancel()?;
                        let batch = authority
                            .multi_get(
                                read_ts,
                                &chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &[col],
                                },
                            )?
                            .into_batch()
                            .expect("projected multi_get");
                        rows_fetched = rows_fetched.saturating_add(batch.row_ids.len());
                        for r in 0..batch.row_ids.len() {
                            let val = batch.columns[0].get(r);
                            eval_row(&val);
                        }
                    }
                }
                for (doc_id, opt_val) in own_map {
                    if !recheck.contains(doc_id) {
                        continue;
                    }
                    if let Some(val) = opt_val {
                        eval_row(&val);
                    }
                }
            }

            let out_cols = count_maps
                .into_iter()
                .map(|m| m.into_iter().filter(|(_, n)| *n > 0).collect())
                .collect();
            Ok(JsonFacetResult {
                matched,
                columns: out_cols,
                rows_fetched,
            })
        })
    }
}
