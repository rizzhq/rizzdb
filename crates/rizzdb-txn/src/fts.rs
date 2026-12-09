//! Engine-managed persistent Full-Text Search indexes.
//!
//! Each `IndexKind::Fulltext` index is maintained automatically on `INSERT`/`UPDATE`/`PATCH`/
//! `DELETE` commits, persisted as a CRC32C-checked `fts-{id:08}.fts` file via the engine's
//! [`Vfs`] on `CREATE FULLTEXT INDEX`, `checkpoint()`, and `close()`, and loaded directly from
//! disk on `Engine::open()` when `persisted_ts >= visible_ts` (falling back to a full rebuild
//! from the recovered table if missing, stale after a crash, or corrupted).

use std::collections::HashMap;

use rizzdb_base::sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, RwLock, lock, read, write};
use rizzdb_core::{
    Column, ColumnId, ColumnVec, Error, IndexDef, IndexId, IndexKind, Json, Result, Row, RowId,
    TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::fts::{FtsBulkBuilder, FtsIndex};
use rizzdb_log::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, Vfs};

use crate::catalog::IndexEntry;
use crate::table::{Projection, RowIdRange};
use crate::{Engine, EngineInner, anatomy};

/// Summary statistics for a live [`IndexKind::Fulltext`] index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FtsStats {
    /// Number of indexed live documents.
    pub doc_count: u64,
    /// Number of distinct normalized terms in the vocabulary.
    pub vocab_size: usize,
    /// Approximate heap memory footprint in bytes.
    pub memory_bytes: usize,
}

/// Result of [`Engine::fts_search`]: BM25-ranked visible rows at the read snapshot.
#[derive(Clone, Debug)]
pub struct FtsHits {
    /// Total matching documents in the inverted roaring bitmap.
    pub total_hits: u64,
    /// Whether any query token used edit-distance-1 typo fallback.
    pub used_typo_fallback: bool,
    /// Table definition at the read snapshot (for column name lookup).
    pub table_def: TableDef,
    /// Up to `limit` visible `(bm25_score, row)` pairs in descending score order.
    pub rows: Vec<(f32, Row)>,
    /// Every matching document (row sequence), exact (latest committed state).
    pub matched: rizzdb_index::RoaringBitmap,
    /// The row of each of `rows`, in the same order.
    pub ids: Vec<RowId>,
}

/// File name of a persisted full-text index in the database directory.
pub(crate) fn fts_filename(id: IndexId) -> String {
    format!("fts-{:08}.fts", id.get())
}

#[inline]
fn append_nonempty_str(s: &str, out: &mut String) {
    if !s.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(s);
    }
}

#[inline]
fn append_json_text(j: &Json, out: &mut String) {
    let _ =
        rizzdb_core::json_for_each_scalar(j, rizzdb_core::MAX_JSON_FLATTEN_DEPTH, |_path, sv| {
            if let rizzdb_core::JsonScalarRef::Text(s) = sv {
                append_nonempty_str(s, out);
            }
        });
}

/// Appends text extracted from `val` into `out` (space-separated).
/// For `Value::Json`, appends all leaf string values flattened up to `MAX_JSON_FLATTEN_DEPTH`
/// (`ADR-0049`).
fn append_value_text(val: &Value, out: &mut String) {
    match val {
        Value::Text(s) => append_nonempty_str(s, out),
        Value::Json(j) => append_json_text(j, out),
        _ => {}
    }
}

/// Zero-copy equivalent of [`append_value_text`] directly over a projected [`Column`] batch slot.
#[inline]
fn append_column_text(col: &Column, row: usize, out: &mut String) {
    if !col.validity()[row] {
        return;
    }
    match col.data() {
        ColumnVec::Text(v) => append_nonempty_str(&v[row], out),
        ColumnVec::Dict(d) => append_nonempty_str(d.string(d.codes[row]), out),
        ColumnVec::Json(v) => append_json_text(&v[row], out),
        _ => {}
    }
}

/// Appends text extracted from column `c` of `row` into `out` (space-separated).
fn append_col_text(row: &Row, c: ColumnId, out: &mut String) {
    if let Some(val) = row.get(c) {
        append_value_text(val, out);
    }
}

/// Extracts `(title, body)` text from `row` into reusable `title` and `body` buffers
/// (`columns[0]` = title, `columns[1..]` = body).
fn extract_title_body_into(row: &Row, columns: &[ColumnId], title: &mut String, body: &mut String) {
    title.clear();
    body.clear();
    if let Some(&c) = columns.first() {
        append_col_text(row, c, title);
    }
    for &c in columns.iter().skip(1) {
        append_col_text(row, c, body);
    }
}

/// One live full-text index managed by the engine.
pub(crate) struct LiveFts {
    pub(crate) id: IndexId,
    pub(crate) table: TableId,
    pub(crate) columns: Vec<ColumnId>,
    pub(crate) inner: RwLock<FtsIndex>,
    pub(crate) dirty: AtomicBool,
    pub(crate) last_ts: AtomicU64,
    pub(crate) persist_lock: Mutex<()>,
}

/// Registry of all live [`IndexKind::Fulltext`] indexes on an [`EngineInner`].
pub(crate) struct FtsStore {
    /// Fast-path count so commits on databases without fulltext indexes take zero locks.
    count: AtomicU64,
    by_index: RwLock<HashMap<IndexId, Arc<LiveFts>>>,
    by_table: RwLock<HashMap<TableId, Vec<Arc<LiveFts>>>>,
}

impl Default for FtsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FtsStore {
    pub(crate) fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            by_index: RwLock::new(HashMap::new()),
            by_table: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn register(
        &self,
        id: IndexId,
        table: TableId,
        columns: Vec<ColumnId>,
        index: FtsIndex,
        dirty: bool,
        ts: Timestamp,
    ) -> Arc<LiveFts> {
        let live = Arc::new(LiveFts {
            id,
            table,
            columns,
            inner: RwLock::new(index),
            dirty: AtomicBool::new(dirty),
            last_ts: AtomicU64::new(ts.get()),
            persist_lock: Mutex::new(()),
        });
        {
            let mut map = write(&self.by_index);
            map.insert(id, Arc::clone(&live));
            self.count.store(map.len() as u64, Ordering::Release);
        }
        {
            let mut by_t = write(&self.by_table);
            let list = by_t.entry(table).or_default();
            list.retain(|x| x.id != id);
            list.push(Arc::clone(&live));
        }
        live
    }

    pub(crate) fn get(&self, id: IndexId) -> Option<Arc<LiveFts>> {
        read(&self.by_index).get(&id).cloned()
    }

    pub(crate) fn remove_index(&self, id: IndexId, vfs: &dyn Vfs) {
        let removed = {
            let mut map = write(&self.by_index);
            let r = map.remove(&id);
            self.count.store(map.len() as u64, Ordering::Release);
            r
        };
        if let Some(live) = removed {
            let mut by_t = write(&self.by_table);
            if let Some(list) = by_t.get_mut(&live.table) {
                list.retain(|x| x.id != id);
                if list.is_empty() {
                    by_t.remove(&live.table);
                }
            }
        }
        let name = fts_filename(id);
        let _ = vfs.remove(&name);
    }

    /// Applies committed row mutations to any fulltext indexes on the touched tables.
    pub(crate) fn apply_commit(&self, commit: &CommitRecord, images: &[Option<Row>]) {
        if self.count.load(Ordering::Acquire) == 0 || commit.mutations.is_empty() {
            return;
        }
        let by_t = read(&self.by_table);
        if by_t.is_empty() {
            return;
        }
        let mut title = String::new();
        let mut body = String::new();
        let mut scratch = rizzdb_index::fts::FtsInsertScratch::default();
        let commit_ts = commit.commit_ts.get();

        // Common fast path: all mutations in the commit target a single table (e.g. batched
        // inserts), so lock each live full-text index once for the entire commit.
        let first_table = commit.mutations[0].table;
        if commit.mutations.iter().all(|m| m.table == first_table) {
            let Some(indexes) = by_t.get(&first_table) else {
                return;
            };
            for live in indexes {
                let mut fts = write(&live.inner);
                let mut touched = false;
                for (m, img) in commit.mutations.iter().zip(images.iter()) {
                    let Ok(doc_id) = u32::try_from(m.row_id.sequence) else {
                        continue;
                    };
                    if let MutationOp::Patch { slots, .. } = &m.op
                        && !slots.iter().any(|(c, _)| live.columns.contains(c))
                    {
                        continue;
                    }
                    match &m.op {
                        MutationOp::Delete => {
                            fts.remove_doc(doc_id);
                        }
                        MutationOp::Put(row) => {
                            extract_title_body_into(row, &live.columns, &mut title, &mut body);
                            fts.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch);
                        }
                        MutationOp::Patch { .. } => {
                            if let Some(row) = img {
                                extract_title_body_into(row, &live.columns, &mut title, &mut body);
                                fts.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch);
                            }
                        }
                    }
                    touched = true;
                }
                if touched {
                    live.dirty.store(true, Ordering::Release);
                    live.last_ts.fetch_max(commit_ts, Ordering::AcqRel);
                }
            }
            return;
        }

        for (m, img) in commit.mutations.iter().zip(images.iter()) {
            let Some(indexes) = by_t.get(&m.table) else {
                continue;
            };
            let Ok(doc_id) = u32::try_from(m.row_id.sequence) else {
                continue;
            };
            for live in indexes {
                if let MutationOp::Patch { slots, .. } = &m.op
                    && !slots.iter().any(|(c, _)| live.columns.contains(c))
                {
                    continue;
                }
                let mut fts = write(&live.inner);
                match &m.op {
                    MutationOp::Delete => {
                        fts.remove_doc(doc_id);
                    }
                    MutationOp::Put(row) => {
                        extract_title_body_into(row, &live.columns, &mut title, &mut body);
                        fts.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch);
                    }
                    MutationOp::Patch { .. } => {
                        if let Some(row) = img {
                            extract_title_body_into(row, &live.columns, &mut title, &mut body);
                            fts.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch);
                        }
                    }
                }
                live.dirty.store(true, Ordering::Release);
                live.last_ts.fetch_max(commit_ts, Ordering::AcqRel);
            }
        }
    }

    /// Atomically persists a single [`LiveFts`] to `fts-{id:08}.fts` via `vfs` using a streaming
    /// single-pass write (no giant intermediate buffer), then swaps the live index to a lazy
    /// disk-backed segment if no new commits landed concurrently.
    pub(crate) fn persist_one(live: &LiveFts, vfs: &dyn Vfs, through_ts: Timestamp) -> Result<()> {
        let _persist_guard = lock(&live.persist_lock);
        let snap_ts = live.last_ts.load(Ordering::Acquire);
        let ts = through_ts.get().max(snap_ts);
        let final_name = fts_filename(live.id);
        let tmp_name = format!("{final_name}.tmp");
        let _ = vfs.remove(&tmp_name);
        {
            let mut f = vfs.create(&tmp_name)?;
            {
                let fts = read(&live.inner);
                fts.write_with_ts(ts, |chunk| f.append(chunk))?;
            }
            f.sync()?;
        }
        vfs.rename(&tmp_name, &final_name)?;
        vfs.sync_dir()?;

        // Swap the live in-memory build/delta to the freshly persisted lazy disk-backed segment
        // so heap memory is released immediately after CREATE FULLTEXT INDEX / checkpoint.
        if let Ok(rf) = vfs.open_read(&final_name)
            && let Ok((_, disk_fts)) = FtsIndex::open_reader(&final_name, rf)
        {
            let mut fts = write(&live.inner);
            if live.last_ts.load(Ordering::Acquire) == snap_ts {
                *fts = disk_fts;
                live.dirty.store(false, Ordering::Release);
            }
        } else if live.last_ts.load(Ordering::Acquire) == snap_ts {
            live.dirty.store(false, Ordering::Release);
        }
        live.last_ts.fetch_max(ts, Ordering::AcqRel);
        Ok(())
    }

    /// Persists all dirty (or behind-`through_ts`) fulltext indexes to disk (called on
    /// `checkpoint()` and `close()`), so clean reopens always hit the O(1) `.fts` fast path.
    pub(crate) fn persist_dirty(&self, vfs: &dyn Vfs, through_ts: Timestamp) -> Result<()> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let all: Vec<Arc<LiveFts>> = read(&self.by_index).values().cloned().collect();
        for live in all {
            if live.dirty.load(Ordering::Acquire)
                || live.last_ts.load(Ordering::Acquire) < through_ts.get()
            {
                Self::persist_one(&live, vfs, through_ts)?;
            }
        }
        Ok(())
    }
}

/// Lazy per-chunk cache of interned FTS `term_id`s for each code of a dictionary-encoded text
/// column (`ColumnVec::Dict`), so repeated strings are tokenized and hashed once per dictionary
/// entry instead of once per row.
struct DictTerms {
    /// `(start, len)` into `pool`, or `(u32::MAX, 0)` until first observed on a valid row.
    ranges: Vec<(u32, u32)>,
    pool: Vec<u32>,
}

impl DictTerms {
    const UNINIT: u32 = u32::MAX;

    fn new(n_codes: usize) -> Self {
        Self {
            ranges: vec![(Self::UNINIT, 0); n_codes],
            pool: Vec::new(),
        }
    }

    #[inline]
    fn feed(&mut self, code: u32, text: &str, is_title: bool, builder: &mut FtsBulkBuilder) {
        let idx = code as usize;
        let (mut start, mut len) = self.ranges[idx];
        if start == Self::UNINIT {
            start = self.pool.len() as u32;
            builder.intern_text_into(text, &mut self.pool);
            len = (self.pool.len() as u32) - start;
            self.ranges[idx] = (start, len);
        }
        if len > 0 {
            let s = start as usize;
            builder.add_interned_terms(&self.pool[s..s + len as usize], is_title);
        }
    }
}

enum DecodedTextCol {
    Dict { col: Column, cache: DictTerms },
    Other(Column),
}

impl DecodedTextCol {
    fn from_column(col: Column) -> Self {
        if let ColumnVec::Dict(d) = col.data() {
            let n = d.code_count();
            Self::Dict {
                col,
                cache: DictTerms::new(n),
            }
        } else {
            Self::Other(col)
        }
    }

    #[inline]
    fn feed_row(&mut self, row: usize, is_title: bool, builder: &mut FtsBulkBuilder) {
        match self {
            Self::Dict { col, cache } => {
                if !col.validity()[row] {
                    return;
                }
                if let ColumnVec::Dict(d) = col.data() {
                    let code = d.codes[row];
                    cache.feed(code, d.string(code), is_title, builder);
                }
            }
            Self::Other(col) => {
                if !col.validity()[row] {
                    return;
                }
                match col.data() {
                    ColumnVec::Text(v) => builder.add_text_field(&v[row], is_title),
                    ColumnVec::Json(v) => {
                        let _ = rizzdb_core::json_for_each_scalar(
                            &v[row],
                            rizzdb_core::MAX_JSON_FLATTEN_DEPTH,
                            |_path, sv| {
                                if let rizzdb_core::JsonScalarRef::Text(s) = sv {
                                    builder.add_text_field(s, is_title);
                                }
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

enum DecodedFtsCol {
    Regular(DecodedTextCol),
    Shredded {
        /// Maps row position `j` to non-NULL parent JSON position `0..q` (or `u32::MAX` for NULL).
        /// `None` when the parent JSON column has no NULLs (`q_idx == j`).
        parent_q_idx: Option<Vec<u32>>,
        text_subcols: Vec<DecodedTextCol>,
        residual: Option<Column>,
    },
}

impl DecodedFtsCol {
    #[inline]
    fn feed_row(&mut self, row: usize, is_title: bool, builder: &mut FtsBulkBuilder) {
        match self {
            Self::Regular(col) => col.feed_row(row, is_title, builder),
            Self::Shredded {
                parent_q_idx,
                text_subcols,
                residual,
            } => {
                let q_idx = match parent_q_idx {
                    None => row,
                    Some(map) => {
                        let q = map[row];
                        if q == u32::MAX {
                            return;
                        }
                        q as usize
                    }
                };
                for sc in text_subcols.iter_mut() {
                    sc.feed_row(q_idx, is_title, builder);
                }
                if let Some(res_col) = residual
                    && res_col.validity()[q_idx]
                    && let ColumnVec::Json(v) = res_col.data()
                {
                    let _ = rizzdb_core::json_for_each_scalar(
                        &v[q_idx],
                        rizzdb_core::MAX_JSON_FLATTEN_DEPTH,
                        |_path, sv| {
                            if let rizzdb_core::JsonScalarRef::Text(s) = sv {
                                builder.add_text_field(s, is_title);
                            }
                        },
                    );
                }
            }
        }
    }
}

fn build_fts_shard_from_groups(
    groups: &[(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)],
    unique_slots: &[usize],
    pos_to_col: &[usize],
) -> Result<rizzdb_index::fts::SortedFtsShard> {
    let mut builder = FtsBulkBuilder::new();
    let mut doc_ids: Vec<u32> = Vec::new();
    for (run, g_idx) in groups {
        let g = &run.groups()[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        if doc_ids.is_empty() {
            continue;
        }
        let mut decoded: Vec<DecodedFtsCol> = Vec::with_capacity(unique_slots.len());
        for &slot in unique_slots {
            let chunk =
                run.chunk_for_scan(*g_idx, rizzdb_lsm::group::ChunkId::Slot(slot as u16))?;
            let vc = chunk.slot();
            if let Some((subcols, residual)) = vc.shredded_parts() {
                let parent_q_idx = if vc.has_nulls() {
                    let mut map = Vec::with_capacity(doc_ids.len());
                    let mut q = 0u32;
                    for i in 0..doc_ids.len() {
                        if vc.is_valid(i) {
                            map.push(q);
                            q += 1;
                        } else {
                            map.push(u32::MAX);
                        }
                    }
                    Some(map)
                } else {
                    None
                };
                let mut text_subcols = Vec::new();
                for sc in subcols {
                    if sc.data_type == rizzdb_core::DataType::Text {
                        let col = sc.chunk.decode_all_column().map_err(|reason| {
                            Error::StorageCorrupted {
                                file: run.name().to_owned(),
                                offset: 0,
                                reason,
                            }
                        })?;
                        text_subcols.push(DecodedTextCol::from_column(col));
                    }
                }
                let res_col =
                    match residual {
                        Some(r) => Some(r.decode_all_column().map_err(|reason| {
                            Error::StorageCorrupted {
                                file: run.name().to_owned(),
                                offset: 0,
                                reason,
                            }
                        })?),
                        None => None,
                    };
                decoded.push(DecodedFtsCol::Shredded {
                    parent_q_idx,
                    text_subcols,
                    residual: res_col,
                });
            } else {
                let col = vc
                    .decode_all_column()
                    .map_err(|reason| Error::StorageCorrupted {
                        file: run.name().to_owned(),
                        offset: 0,
                        reason,
                    })?;
                decoded.push(DecodedFtsCol::Regular(DecodedTextCol::from_column(col)));
            }
        }

        for (j, &doc_id) in doc_ids.iter().enumerate() {
            builder.begin_doc();
            for (pos, &col_idx) in pos_to_col.iter().enumerate() {
                decoded[col_idx].feed_row(j, pos == 0, &mut builder);
            }
            builder.finish_doc(doc_id);
        }
    }
    Ok(builder.into_sorted_shard())
}

impl EngineInner {
    /// Builds one or more disjoint-document [`rizzdb_index::fts::SortedFtsShard`]s by scanning
    /// only the indexed columns of `table` at `ts`, parallelizing across the engine's
    /// [`crate::Executor`] when clean column runs and background workers are available (ADR-0011).
    fn build_fts_shards_from_table(
        &self,
        id: IndexId,
        table: TableId,
        columns: &[ColumnId],
        ts: Timestamp,
    ) -> Result<Vec<rizzdb_index::fts::SortedFtsShard>> {
        let cat = self.catalog_snapshot();
        let version = cat.catalog.catalog_version_at(ts);
        let table_def = cat.catalog.table_def(version, table)?.clone();
        let tbl = cat.table(table).clone();
        let reader = tbl.reader.clone();
        drop(cat);

        let mut unique_cols: Vec<ColumnId> = Vec::with_capacity(columns.len());
        let mut pos_to_col: Vec<usize> = Vec::with_capacity(columns.len());
        for &c in columns {
            if let Some(idx) = unique_cols.iter().position(|&u| u == c) {
                pos_to_col.push(idx);
            } else {
                pos_to_col.push(unique_cols.len());
                unique_cols.push(c);
            }
        }

        let unique_slots: Vec<usize> = unique_cols.iter().map(|c| c.index()).collect();
        if let Some(lsm) = tbl.storage()
            && let Some(runs) = lsm.clean_column_runs_at(ts, &unique_slots)
            && unique_slots.iter().all(|&s| u16::try_from(s).is_ok())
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
                    let slots = unique_slots.clone();
                    let p2c = pos_to_col.clone();
                    tasks.push(move || build_fts_shard_from_groups(&slice, &slots, &p2c));
                }
                return crate::executor::run_parallel(executor, crate::TaskName::Build(id), tasks);
            }
            return Ok(vec![build_fts_shard_from_groups(
                &all_groups,
                &unique_slots,
                &pos_to_col,
            )?]);
        }

        let mut builder = FtsBulkBuilder::new();
        let mut cursor = reader.scan(
            ts,
            RowIdRange::all(),
            Projection::Columns {
                def: &table_def,
                columns: &unique_cols,
            },
            &[],
        )?;
        let mut title = String::new();
        let mut body = String::new();
        loop {
            let chunk = cursor.next_chunk(4_096)?;
            let batch = chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch");
            for (j, row_id) in batch.row_ids.iter().enumerate() {
                if let Ok(doc_id) = u32::try_from(row_id.sequence) {
                    title.clear();
                    body.clear();
                    if let Some(&col_idx) = pos_to_col.first() {
                        append_column_text(&batch.columns[col_idx], j, &mut title);
                    }
                    for &col_idx in pos_to_col.iter().skip(1) {
                        append_column_text(&batch.columns[col_idx], j, &mut body);
                    }
                    builder.add_doc(doc_id, &title, &body);
                }
            }
            if !chunk.more {
                break;
            }
        }
        Ok(vec![builder.into_sorted_shard()])
    }

    /// Bulk-builds a fulltext index at `ts`, streams it directly to `fts-{id:08}.fts` via
    /// [`FtsBulkBuilder::write_merged_with_ts`] (freeing staging memory before reopening), and
    /// returns the lazy disk-backed [`FtsIndex`].
    fn build_and_persist_fts_from_table(
        &self,
        id: IndexId,
        table: TableId,
        columns: &[ColumnId],
        ts: Timestamp,
    ) -> Result<FtsIndex> {
        let shards = self.build_fts_shards_from_table(id, table, columns, ts)?;
        let final_name = fts_filename(id);
        let tmp_name = format!("{final_name}.tmp");
        let _ = self.vfs.remove(&tmp_name);
        {
            let mut f = self.vfs.create(&tmp_name)?;
            FtsBulkBuilder::write_merged_with_ts(shards, ts.get(), |chunk| f.append(chunk))?;
            f.sync()?;
        }
        self.vfs.rename(&tmp_name, &final_name)?;
        self.vfs.sync_dir()?;
        let rf = self.vfs.open_read(&final_name)?;
        let (_, disk_fts) = FtsIndex::open_reader(&final_name, rf)?;
        Ok(disk_fts)
    }

    /// Called on `Engine::open()`: loads every live [`IndexKind::Fulltext`] index directly from
    /// its persisted `fts-{id:08}.fts` file if present, CRC-valid, and `persisted_ts >= visible_ts`;
    /// otherwise rebuilds it from the recovered table and persists it.
    pub(crate) fn load_or_rebuild_fts(&self) -> Result<()> {
        let cat = self.catalog_snapshot();
        let latest = cat.catalog.latest_catalog_version();
        let visible_ts = self.visible_ts();
        let mut fulltext_defs: Vec<IndexDef> = Vec::new();
        for entry in &cat.catalog.indexes {
            if entry.def.is_fulltext() && !cat.catalog.index_dropped(latest, entry.def.id) {
                fulltext_defs.push(entry.def.clone());
            }
        }
        drop(cat);

        for def in fulltext_defs {
            let cols = def.fulltext_columns().to_vec();
            let file_name = fts_filename(def.id);
            let loaded = if self.vfs.exists(&file_name).unwrap_or(false) {
                // Lazy open: reads only header + footer + doc_lengths + sparse dict index;
                // dictionary blocks and posting bitmaps stay on disk until queried.
                self.vfs
                    .open_read(&file_name)
                    .ok()
                    .and_then(|rf| FtsIndex::open_reader(&file_name, rf).ok())
                    .filter(|(persisted_ts, _)| *persisted_ts >= visible_ts.get())
            } else {
                None
            };

            if let Some((persisted_ts, fts)) = loaded {
                self.fts.register(
                    def.id,
                    def.table,
                    cols,
                    fts,
                    false,
                    Timestamp::new(persisted_ts),
                );
            } else {
                let fts =
                    self.build_and_persist_fts_from_table(def.id, def.table, &cols, visible_ts)?;
                self.fts
                    .register(def.id, def.table, cols, fts, false, visible_ts);
            }
        }
        Ok(())
    }

    /// Commits `CREATE FULLTEXT INDEX`, builds the inverted roaring-bitmap index over existing
    /// rows, and persists `fts-{id:08}.fts` to disk.
    pub(crate) fn create_fulltext_index_inner(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(IndexId, Timestamp)> {
        let Some(mut section) = self.committer_section() else {
            return Err(Error::Poisoned);
        };
        section.set_kind(anatomy::SectionKind::Ddl);
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::Poisoned);
        }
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
                let def = IndexDef {
                    id,
                    name: name.to_owned(),
                    table,
                    kind: IndexKind::Fulltext {
                        columns: columns.clone(),
                    },
                };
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
        self.ddl_append(&mut section, &create, "create_fulltext_index")?;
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
        drop(section);
        drop(previous);

        // Bulk-build over existing rows at `commit_ts`, stream directly to disk, and register
        // the lazy disk-backed index.
        let fts = self.build_and_persist_fts_from_table(def.id, table, &columns, commit_ts)?;
        self.fts
            .register(def.id, table, columns, fts, false, commit_ts);
        Ok((def.id, commit_ts))
    }
}

impl Engine {
    /// Creates an engine-managed persistent [`IndexKind::Fulltext`] index over `columns` of
    /// `table` (`columns[0]` receives 2× title boost in BM25).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `TableExists`, `InvalidSchema`, `Poisoned`, or VFS I/O errors.
    pub fn create_fulltext_index(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(IndexId, Timestamp)> {
        self.inner.create_fulltext_index_inner(name, table, columns)
    }

    /// Searches a live [`IndexKind::Fulltext`] index by name, returning up to `limit` BM25-ranked
    /// visible rows at a consistent read-only MVCC snapshot.
    ///
    /// # Errors
    ///
    /// `UnknownIndex` if `index_name` does not exist or is not a fulltext index.
    pub fn fts_search(&self, index_name: &str, query: &str, limit: usize) -> Result<FtsHits> {
        self.begin_read_only()
            .fts_search(index_name, query, None, limit)
    }

    /// Returns statistics (`doc_count`, `vocab_size`, `memory_bytes`) for a live fulltext index.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` / `UnknownIndex` if `index_name` is not a live fulltext index.
    pub fn fts_stats(&self, index_name: &str) -> Result<FtsStats> {
        let ro = self.begin_read_only();
        let idx_id = ro.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let live = self
            .inner
            .fts
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        let fts = read(&live.inner);
        Ok(FtsStats {
            doc_count: fts.doc_count(),
            vocab_size: fts.vocab_size(),
            memory_bytes: fts.memory_bytes(),
        })
    }
}

impl crate::Txn<'_> {
    /// Searches the `FULLTEXT` index `index_name` from a transaction: returns the exact match
    /// set and up to `limit` BM25-ranked rows visible at the snapshot. With `within`, only
    /// those documents (row sequences) match: ranked search inside a facet query's rows.
    ///
    /// The index holds the latest committed state, not the snapshot's: `matched` and
    /// `total_hits` may include a row committed after the snapshot or miss one deleted after
    /// it; the returned rows are read at the snapshot. The write set is not searched.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `index_name` does not exist, `Unsupported` if it is not a fulltext
    /// index, and the read's errors.
    pub fn fts_search(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&rizzdb_index::RoaringBitmap>,
        limit: usize,
    ) -> Result<FtsHits> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let def = self
            .catalog
            .catalog
            .index_def(self.snapshot().catalog_version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {index_name:?} is not a fulltext index"),
            });
        }
        let table_def = self.table_def(def.table)?;
        let live = self
            .engine
            .fts
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        let search_res = {
            let fts = read(&live.inner);
            fts.search(query, within, limit)
        };
        let mut hits = FtsHits {
            total_hits: search_res.total_hits,
            used_typo_fallback: search_res.used_typo_fallback,
            table_def,
            rows: Vec::new(),
            matched: search_res.matched,
            ids: Vec::new(),
        };
        if search_res.top_docs.is_empty() {
            return Ok(hits);
        }
        // Batched sorted multi_get for exact MVCC snapshot visibility.
        let mut sorted_ids: Vec<RowId> = search_res
            .top_docs
            .iter()
            .map(|(doc_id, _)| RowId::new(u64::from(*doc_id)))
            .collect();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        let fetched = self.reader_of(def.table).multi_get(
            self.snapshot().read_ts,
            &sorted_ids,
            Projection::Rows,
        )?;
        let by_id: HashMap<RowId, Row> = fetched
            .into_rows()
            .into_iter()
            .map(|(id, _ts, row)| (id, row))
            .collect();
        for (doc_id, score) in search_res.top_docs {
            let id = RowId::new(u64::from(doc_id));
            if let Some(row) = by_id.get(&id) {
                hits.rows.push((score, row.clone()));
                hits.ids.push(id);
            }
        }
        Ok(hits)
    }

    /// Returns up to `limit` BM25-ranked `(RowId, score)` pairs from the `FULLTEXT` index
    /// `index_name` restricted to `within`, without fetching row payloads from table storage or
    /// cloning the full match bitmap.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `index_name` does not exist, `Unsupported` if it is not a fulltext index,
    /// and catalog lookup errors.
    pub fn fts_rank_scored(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&rizzdb_index::RoaringBitmap>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let def = self
            .catalog
            .catalog
            .index_def(self.snapshot().catalog_version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {index_name:?} is not a fulltext index"),
            });
        }
        let live = self
            .engine
            .fts
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        let (_, top_docs, _) = {
            let fts = read(&live.inner);
            fts.search_top_k(query, within, limit)
        };
        Ok(top_docs
            .into_iter()
            .map(|(doc_id, score)| (RowId::new(u64::from(doc_id)), score))
            .collect())
    }

    /// Returns up to `limit` BM25-ranked [`RowId`]s from the `FULLTEXT` index `index_name`
    /// restricted to `within`, without fetching row payloads from table storage.
    ///
    /// Callers that already filtered `within` to visible snapshot rows (e.g. `facet_rows`) can
    /// fetch only the projected page columns directly instead of decoding full `Projection::Rows`.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `index_name` does not exist, `Unsupported` if it is not a fulltext index,
    /// and catalog lookup errors.
    pub fn fts_rank(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&rizzdb_index::RoaringBitmap>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        Ok(self
            .fts_rank_scored(index_name, query, within, limit)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }
}
