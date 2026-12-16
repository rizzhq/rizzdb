//! Engine-managed persistent Full-Text Search indexes (`ADR-0046`).
//!
//! Each `IndexKind::Fulltext` index is maintained automatically on `INSERT`/`UPDATE`/`PATCH`/
//! `DELETE` commits, persisted as a CRC32C-checked `fts-{id:08}.fts` file via the engine's
//! [`Vfs`] on `CREATE FULLTEXT INDEX`, `checkpoint()`, and `close()` (only after WAL durability
//! reaches `persisted_ts`), and loaded directly from disk on `Engine::open()` when
//! `persisted_ts == visible_ts` (falling back to a full rebuild from the recovered table if
//! missing, stale, ahead of `visible_ts`, or corrupted).
//!
//! MVCC snapshot isolation and uncommitted write overlays are exact: `LiveFts` records the
//! row IDs mutated by each recent commit, so a query at `snapshot.read_ts` overlays rows mutated
//! after `read_ts` and uncommitted own writes (adjusting membership, `df`, `doc_count`,
//! `total_doc_len`, and top-K refill) and falls back to an exact snapshot scan while an index
//! build is in progress or for snapshots older than the retained commit history.

use std::collections::{HashMap, HashSet};

use rizzdb_core::{
    Column, ColumnId, ColumnVec, Error, IndexDef, IndexId, IndexKind, Json, Result, Row, RowId,
    TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::RoaringBitmap;
use rizzdb_index::fts::{FtsBulkBuilder, FtsIndex};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_log::{CatalogChange, CatalogRecord, MutationOp, Record, Vfs};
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
    /// Total matching documents at the read snapshot (including uncommitted own writes).
    pub total_hits: u64,
    /// Whether any query token used edit-distance-1 typo fallback.
    pub used_typo_fallback: bool,
    /// Table definition at the read snapshot (for column name lookup).
    pub table_def: TableDef,
    /// Up to `limit` visible `(bm25_score, row)` pairs in descending score order.
    pub rows: Vec<(f32, Row)>,
    /// Every matching document (64-bit row sequence), exact at the read snapshot.
    pub matched: Candidates,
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

pub(crate) enum BufferedFtsOp {
    Delete(u32),
    Put {
        doc_id: u32,
        title: String,
        body: String,
    },
}

#[derive(Default)]
pub(crate) struct FtsApplyScratch {
    title: String,
    body: String,
    insert: rizzdb_index::fts::FtsInsertScratch,
}

impl SidecarIndex for FtsIndex {
    type Meta = Vec<ColumnId>;
    type Op = BufferedFtsOp;
    type Scratch = FtsApplyScratch;
    const REBASE_ON_PERSIST: bool = true;

    fn empty(_max_index_bytes: usize) -> Self {
        Self::new()
    }

    fn filename(id: IndexId) -> String {
        fts_filename(id)
    }

    fn touches_mutation(columns: &Vec<ColumnId>, op: &MutationOp) -> bool {
        match op {
            MutationOp::Patch { slots, .. } => slots.iter().any(|(c, _)| columns.contains(c)),
            MutationOp::Put(_) | MutationOp::Delete => true,
        }
    }

    fn extract_op(
        columns: &Vec<ColumnId>,
        doc_id: u32,
        op: &MutationOp,
        post_image: Option<&Row>,
        scratch: &mut FtsApplyScratch,
    ) -> Option<BufferedFtsOp> {
        match op {
            MutationOp::Delete => Some(BufferedFtsOp::Delete(doc_id)),
            MutationOp::Put(row) => {
                extract_title_body_into(row, columns, &mut scratch.title, &mut scratch.body);
                Some(BufferedFtsOp::Put {
                    doc_id,
                    title: std::mem::take(&mut scratch.title),
                    body: std::mem::take(&mut scratch.body),
                })
            }
            MutationOp::Patch { .. } => post_image.map(|row| {
                extract_title_body_into(row, columns, &mut scratch.title, &mut scratch.body);
                BufferedFtsOp::Put {
                    doc_id,
                    title: std::mem::take(&mut scratch.title),
                    body: std::mem::take(&mut scratch.body),
                }
            }),
        }
    }

    fn apply_live_mutation(
        &mut self,
        columns: &Vec<ColumnId>,
        doc_id: u32,
        op: &MutationOp,
        post_image: Option<&Row>,
        scratch: &mut FtsApplyScratch,
        persist_ops: Option<&mut Vec<BufferedFtsOp>>,
    ) -> Option<usize> {
        match op {
            MutationOp::Delete => {
                self.remove_doc(doc_id);
                if let Some(ops) = persist_ops {
                    ops.push(BufferedFtsOp::Delete(doc_id));
                }
                Some(32)
            }
            MutationOp::Put(row) => {
                extract_title_body_into(row, columns, &mut scratch.title, &mut scratch.body);
                self.insert_doc_with_scratch(
                    doc_id,
                    &scratch.title,
                    &scratch.body,
                    &mut scratch.insert,
                );
                let hint = 64usize
                    .saturating_add(scratch.title.len())
                    .saturating_add(scratch.body.len());
                if let Some(ops) = persist_ops {
                    ops.push(BufferedFtsOp::Put {
                        doc_id,
                        title: scratch.title.clone(),
                        body: scratch.body.clone(),
                    });
                }
                Some(hint)
            }
            MutationOp::Patch { .. } => {
                if let Some(row) = post_image {
                    extract_title_body_into(row, columns, &mut scratch.title, &mut scratch.body);
                    self.insert_doc_with_scratch(
                        doc_id,
                        &scratch.title,
                        &scratch.body,
                        &mut scratch.insert,
                    );
                    let hint = 64usize
                        .saturating_add(scratch.title.len())
                        .saturating_add(scratch.body.len());
                    if let Some(ops) = persist_ops {
                        ops.push(BufferedFtsOp::Put {
                            doc_id,
                            title: scratch.title.clone(),
                            body: scratch.body.clone(),
                        });
                    }
                    Some(hint)
                } else {
                    None
                }
            }
        }
    }

    fn replay_op(&mut self, op: BufferedFtsOp, scratch: &mut FtsApplyScratch) -> u32 {
        match op {
            BufferedFtsOp::Delete(doc_id) => {
                self.remove_doc(doc_id);
                doc_id
            }
            BufferedFtsOp::Put {
                doc_id,
                title,
                body,
            } => {
                self.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch.insert);
                doc_id
            }
        }
    }

    fn ops_bytes(ops: &[BufferedFtsOp]) -> usize {
        32 + ops
            .iter()
            .map(|op| match op {
                BufferedFtsOp::Delete(_) => 24,
                BufferedFtsOp::Put { title, body, .. } => 56 + title.capacity() + body.capacity(),
            })
            .sum::<usize>()
    }

    fn index_memory_bytes(&self) -> usize {
        self.memory_bytes()
    }

    fn eager_refresh_bytes(&self, touched_docs: usize) -> bool {
        touched_docs >= 16 || self.vocab_size() <= 2_048
    }

    fn snapshot_for_persist(&self) -> Self {
        self.snapshot_for_persist()
    }

    fn write_with_ts(
        &self,
        ts: u64,
        write_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.write_with_ts(ts, write_chunk)
    }

    fn reopen_persisted(final_name: &str, vfs: &dyn Vfs) -> Option<Self> {
        vfs.open_read(final_name)
            .ok()
            .and_then(|rf| Self::open_reader(final_name, rf).ok())
            .map(|(_, idx)| idx)
    }
}

/// One live full-text index managed by the engine (`ADR-0063`).
pub(crate) type LiveFts = LiveSidecar<FtsIndex>;

/// Registry of all live [`IndexKind::Fulltext`] indexes on an [`EngineInner`] (`ADR-0063`).
pub(crate) type FtsStore = SidecarIndexStore<FtsIndex>;

impl Default for FtsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FtsStore {
    pub(crate) fn new() -> Self {
        Self::with_budget(
            usize::try_from(crate::LsmConfig::default().memory_budget).unwrap_or(usize::MAX),
        )
    }

    pub(crate) fn with_budget(memory_budget: usize) -> Self {
        let max_buffer_bytes = (memory_budget / 4).clamp(64 * 1024, 32 * 1024 * 1024);
        let max_build_bytes = (memory_budget / 2).clamp(256 * 1024, 64 * 1024 * 1024);
        Self::with_sidecar_budget(SidecarBudget {
            max_buffer_bytes,
            max_index_bytes: 0,
            max_resident_bytes: Some(max_build_bytes),
        })
    }

    pub(crate) fn max_build_bytes(&self) -> usize {
        self.budget().max_resident_bytes.unwrap_or(usize::MAX)
    }
}

/// Lazy per-chunk cache of interned FTS `term_id`s for each code of a dictionary-encoded text
/// column (`ColumnVec::Dict`), so repeated strings are tokenized and hashed once per dictionary
/// entry instead of once per row.
struct DictTerms {
    /// `(start, len)` into `pool`, or `(u32::MAX, 0)` until first observed on a valid row.
    ranges: Vec<(u32, u32)>,
    pool: Vec<(u32, u32)>,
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
    max_build_bytes: usize,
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
                let mut text_refs: Vec<(&str, &rizzdb_lsm::encoding::ValueChunk)> = subcols
                    .iter()
                    .filter(|sc| sc.data_type == rizzdb_core::DataType::Text)
                    .map(|sc| (sc.path, sc.chunk))
                    .collect();
                // Shredded subcolumns + non-empty residual can interleave keys in canonical JSON
                // order, which would scramble FTS phrase token positions if fed separately. Fall
                // back to full reconstructed JSON rows whenever both are present.
                if residual.is_some() && !text_refs.is_empty() {
                    let col = vc
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                    decoded.push(DecodedFtsCol::Regular(DecodedTextCol::from_column(col)));
                } else {
                    // Sort shredded text subcolumns by path-segment tuple so nested keys match
                    // canonical JSON depth-first traversal order (`json_for_each_scalar`).
                    text_refs.sort_by(|(a, _), (b, _)| a.split('.').cmp(b.split('.')));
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
                    let mut text_subcols = Vec::with_capacity(text_refs.len());
                    for (_, sc_chunk) in text_refs {
                        let col = sc_chunk.decode_all_column().map_err(|reason| {
                            Error::StorageCorrupted {
                                file: run.name().to_owned(),
                                offset: 0,
                                reason,
                            }
                        })?;
                        text_subcols.push(DecodedTextCol::from_column(col));
                    }
                    let res_col = match residual {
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
                }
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
        if builder.estimated_bytes() > max_build_bytes {
            return Err(Error::MemoryBudgetExceeded {
                used: builder.estimated_bytes(),
                budget: max_build_bytes,
            });
        }
    }
    Ok(builder.into_sorted_shard())
}

impl EngineInner {
    /// Builds one or more disjoint-document [`rizzdb_index::fts::SortedFtsShard`]s by scanning
    /// only the indexed columns of `table` at `ts`, parallelizing across the engine's
    /// [`crate::Executor`] when clean column runs and background workers are available (ADR-0011).
    /// Also returns whether any row with `row_id.sequence > u32::MAX` was encountered.
    fn build_fts_shards_from_table(
        &self,
        id: IndexId,
        table: TableId,
        columns: &[ColumnId],
        ts: Timestamp,
    ) -> Result<(Vec<rizzdb_index::fts::SortedFtsShard>, bool)> {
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

        let max_build_bytes = self.fts.max_build_bytes();
        let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
        let unique_slots: Vec<usize> = unique_cols.iter().map(|c| c.index()).collect();
        if let Some(lsm) = tbl.storage()
            && let Some(runs) = lsm.clean_column_runs_at(ts, &unique_slots)
            && unique_slots.iter().all(|&s| u16::try_from(s).is_ok())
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
                let per_shard_budget = (max_build_bytes / num_shards).max(64 * 1024);
                let total = all_groups.len();
                let mut tasks = Vec::with_capacity(num_shards);
                for s in 0..num_shards {
                    let start = (s * total) / num_shards;
                    let end = ((s + 1) * total) / num_shards;
                    let slice = all_groups[start..end].to_vec();
                    let slots = unique_slots.clone();
                    let p2c = pos_to_col.clone();
                    tasks.push(move || {
                        build_fts_shard_from_groups(&slice, &slots, &p2c, per_shard_budget)
                    });
                }
                let shards =
                    crate::executor::run_parallel(executor, crate::TaskName::Build(id), tasks)?;
                return Ok((shards, false));
            }
            return Ok((
                vec![build_fts_shard_from_groups(
                    &all_groups,
                    &unique_slots,
                    &pos_to_col,
                    max_build_bytes,
                )?],
                false,
            ));
        }

        let mut builder = FtsBulkBuilder::new();
        let mut saw_u64 = false;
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
                } else {
                    saw_u64 = true;
                }
            }
            if builder.estimated_bytes() > max_build_bytes {
                return Err(Error::MemoryBudgetExceeded {
                    used: builder.estimated_bytes(),
                    budget: max_build_bytes,
                });
            }
            if !chunk.more {
                break;
            }
        }
        Ok((vec![builder.into_sorted_shard()], saw_u64))
    }

    /// Bulk-builds a fulltext index at `ts`, ensures WAL durability up to `ts`, streams it
    /// directly to `fts-{id:08}.fts` via [`FtsBulkBuilder::write_merged_with_ts`] (freeing staging
    /// memory before reopening), and returns the lazy disk-backed [`FtsIndex`] plus whether any
    /// `RowId.sequence > u32::MAX` was encountered.
    fn build_and_persist_fts_from_table(
        &self,
        id: IndexId,
        table: TableId,
        columns: &[ColumnId],
        ts: Timestamp,
    ) -> Result<(FtsIndex, bool)> {
        let (shards, saw_u64) = self.build_fts_shards_from_table(id, table, columns, ts)?;
        self.lsm_env.make_durable(ts)?;
        let final_name = fts_filename(id);
        let tmp_name = format!("{final_name}.tmp");
        let _ = self.vfs.remove(&tmp_name);
        let write_res: Result<()> = (|| {
            let mut f = self.vfs.create(&tmp_name)?;
            FtsBulkBuilder::write_merged_with_ts(shards, ts.get(), |chunk| f.append(chunk))?;
            f.sync()?;
            self.vfs.rename(&tmp_name, &final_name)?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = self.vfs.remove(&tmp_name);
            return Err(e);
        }
        self.vfs.sync_dir()?;
        let rf = self.vfs.open_read(&final_name)?;
        let (_, disk_fts) = FtsIndex::open_reader(&final_name, rf)?;
        Ok((disk_fts, saw_u64))
    }

    /// Called on `Engine::open()`: sweeps orphaned `fts-*.fts` / `fts-*.fts.tmp` files not
    /// belonging to a live fulltext index in the recovered catalog, then loads every live
    /// [`IndexKind::Fulltext`] index directly from its persisted `fts-{id:08}.fts` file if
    /// present, CRC-valid, and `persisted_ts == visible_ts`; otherwise rebuilds it from the
    /// recovered table and persists it.
    pub(crate) fn load_or_rebuild_fts(&self, dir_entries: &[String]) -> Result<()> {
        let cat = self.catalog_snapshot();
        let latest = cat.catalog.latest_catalog_version();
        let visible_ts = self.visible_ts();
        let mut fulltext_defs: Vec<IndexDef> = Vec::new();
        for entry in &cat.catalog.indexes {
            if entry.def.is_fulltext()
                && !cat.catalog.index_dropped(latest, entry.def.id)
                && cat.catalog.table_def(latest, entry.def.table).is_ok()
            {
                fulltext_defs.push(entry.def.clone());
            }
        }
        drop(cat);

        let live_names: HashSet<String> =
            fulltext_defs.iter().map(|d| fts_filename(d.id)).collect();
        sweep_orphan_sidecars(self.vfs.as_ref(), dir_entries, "fts-", ".fts", &live_names)?;

        for def in fulltext_defs {
            let cols = def.fulltext_columns().to_vec();
            let file_name = fts_filename(def.id);
            let loaded = if self.vfs.exists(&file_name).unwrap_or(false) {
                // Lazy open: reads only header + footer + doc_lengths + sparse dict index;
                // dictionary blocks and posting bitmaps stay on disk until queried.
                // Exact equality `persisted_ts == visible_ts` rejects both stale sidecars and
                // future/uncommitted sidecars from a crash before WAL durability.
                self.vfs
                    .open_read(&file_name)
                    .ok()
                    .and_then(|rf| FtsIndex::open_reader(&file_name, rf).ok())
                    .filter(|(persisted_ts, _)| *persisted_ts == visible_ts.get())
            } else {
                None
            };

            if let Some((persisted_ts, fts)) = loaded {
                let has_u64 = self.committer_section().is_some_and(|s| {
                    s.durable
                        .meta()
                        .tables
                        .get(&def.table)
                        .is_some_and(|t| t.next_sequence > u64::from(u32::MAX) + 1)
                });
                self.fts.register(
                    def.id,
                    def.table,
                    cols,
                    fts,
                    false,
                    Timestamp::new(persisted_ts),
                    visible_ts,
                    has_u64,
                );
            } else {
                match self.build_and_persist_fts_from_table(def.id, def.table, &cols, visible_ts) {
                    Ok((fts, saw_u64)) => {
                        self.fts.register(
                            def.id, def.table, cols, fts, false, visible_ts, visible_ts, saw_u64,
                        );
                    }
                    Err(Error::MemoryBudgetExceeded { .. }) => {
                        // Rebuilding this FTS sidecar would exceed `LsmConfig::memory_budget`;
                        // keep `Engine::open()` non-failing and answer queries via exact scans.
                        self.fts
                            .register_scan_fallback(def.id, def.table, cols, visible_ts);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        self.reconcile_memory_budget();
        Ok(())
    }

    /// In-memory fallback used only when persisting the freshly built `.fts` sidecar to disk
    /// fails transiently after the catalog DDL has already committed.
    fn build_fts_in_memory_from_table(
        &self,
        id: IndexId,
        table: TableId,
        columns: &[ColumnId],
        ts: Timestamp,
    ) -> Result<(FtsIndex, bool)> {
        let max_build_bytes = self.fts.max_build_bytes();
        let (shards, saw_u64) = self.build_fts_shards_from_table(id, table, columns, ts)?;
        let mut buf = Vec::new();
        FtsBulkBuilder::write_merged_with_ts(shards, ts.get(), |chunk| {
            let next = buf.len().saturating_add(chunk.len());
            if next > max_build_bytes {
                return Err(Error::MemoryBudgetExceeded {
                    used: next,
                    budget: max_build_bytes,
                });
            }
            buf.extend_from_slice(chunk);
            Ok(())
        })?;
        let final_name = fts_filename(id);
        let (_, mem_fts) = FtsIndex::decode_with_ts(&final_name, &buf)?;
        Ok((mem_fts, saw_u64))
    }

    /// Commits `CREATE FULLTEXT INDEX`, pins `commit_ts` and registers a `Building` commit buffer
    /// *before* dropping `CommitSection`, builds the inverted roaring-bitmap index over existing
    /// rows at `commit_ts`, replays all concurrent commits that landed during the scan, and
    /// persists `fts-{id:08}.fts` to disk.
    pub(crate) fn create_fulltext_index_inner(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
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
            .fts
            .register_building(def.id, table, columns.clone(), commit_ts);
        drop(section);
        drop(previous);

        // Bulk-build over existing rows at `commit_ts` outside `CommitSection`. The catalog DDL is
        // already durable in the WAL; if a transient read/write fault degrades the sidecar to
        // scan-fallback, queries remain exact and the next reopen rebuilds the sidecar, so never
        // report a definite `Err` for a committed index.
        let _ = self.finish_staged_fts_build(def.id, table, &columns, commit_ts, &live);
        drop(pin);
        Ok((def.id, commit_ts))
    }

    /// Runs the post-section FTS backfill, buffered-commit catch-up, and persistence for a newly
    /// registered `Building` FTS index (`ADR-0060`).
    pub(crate) fn finish_staged_fts_build(
        &self,
        index_id: IndexId,
        table: TableId,
        columns: &[ColumnId],
        commit_ts: Timestamp,
        live: &Arc<LiveFts>,
    ) -> Result<()> {
        let Ok(_gate) = self.close.enter() else {
            return Ok(());
        };
        let (disk_fts, saw_u64, persisted_base) =
            match self.build_and_persist_fts_from_table(index_id, table, columns, commit_ts) {
                Ok((idx, u64_seen)) => (idx, u64_seen, true),
                Err(persist_err) => {
                    // The catalog DDL is already durable in the WAL. Fall back to an in-memory FTS
                    // build on transient disk-persist errors (not budget exhaustion) so the
                    // committed index remains live and consistent; degrade to scan-fallback if
                    // scanning or budget fails.
                    if matches!(persist_err, Error::MemoryBudgetExceeded { .. }) {
                        live.fail_build();
                        self.reconcile_memory_budget();
                        return Err(persist_err);
                    }
                    match self.build_fts_in_memory_from_table(index_id, table, columns, commit_ts) {
                        Ok((idx, u64_seen)) => (idx, u64_seen, false),
                        Err(_) => {
                            live.fail_build();
                            self.reconcile_memory_budget();
                            return Err(persist_err);
                        }
                    }
                }
            };

        // Install the built base and catch up every concurrent commit buffered during the scan.
        let replayed = match live.finish_build(disk_fts, saw_u64, commit_ts, persisted_base) {
            BuildInstallOutcome::Installed { replayed_commits } => replayed_commits,
            BuildInstallOutcome::Aborted => {
                let name = fts_filename(index_id);
                let _ = self.vfs.remove(&name);
                let _ = self.vfs.sync_dir();
                self.reconcile_memory_budget();
                return Ok(());
            }
        };

        if replayed > 0 && persisted_base && !live.is_dropped() {
            // The live index is already consistent in memory and the catalog DDL is durable in the
            // WAL; treat optional disk-cache refresh as best-effort so an I/O error leaves
            // `live.dirty = true` for the next checkpoint/close instead of evicting the live index.
            let _ = FtsStore::persist_one(live, self.vfs.as_ref(), self.visible_ts(), |t| {
                self.lsm_env.make_durable(t)
            });
            live.enforce_resident_budget();
        }
        self.reconcile_memory_budget();
        Ok(())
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
        let state = live.read_state();
        Ok(FtsStats {
            doc_count: state.index.doc_count(),
            vocab_size: state.index.vocab_size(),
            memory_bytes: state.index.memory_bytes(),
        })
    }
}

/// Deduplicates indexed column IDs into `(unique_cols, pos_to_col)`.
fn dedup_fts_columns(columns: &[ColumnId]) -> (Vec<ColumnId>, Vec<usize>) {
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
    (unique_cols, pos_to_col)
}

type FtsExecOutput = (u64, Candidates, Vec<(RowId, f32)>, bool);

impl crate::Txn<'_> {
    /// Collects own-write `(doc_id_bm, has_u64_row_ids, u32_write_map)` for `table`.
    fn own_fts_writes(&self, table: TableId) -> (RoaringBitmap, bool, HashMap<u32, Option<&Row>>) {
        let mut bm = RoaringBitmap::new();
        let mut has_u64 = false;
        let mut map = HashMap::new();
        for ((_, id), op) in self
            .writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
        {
            let row = match op {
                WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => Some(r),
                WriteOp::Delete(..) => None,
            };
            if let Ok(doc_id) = u32::try_from(id.sequence) {
                bm.insert(doc_id);
                map.insert(doc_id, row);
            } else {
                has_u64 = true;
            }
        }
        (bm, has_u64, map)
    }

    /// Evaluates an FTS query by scanning `table` at `self.snapshot.read_ts` with `self.writes`
    /// overlaid into a query-filtered, memory-bounded ephemeral [`FtsIndex`]. Used while an index
    /// build is in progress, when an index degraded to `scan_fallback`, for snapshots older than
    /// `LiveFts`'s commit history, or when rows exceed `u32::MAX`.
    #[allow(clippy::too_many_arguments)]
    fn fts_scan_fallback(
        &self,
        table: TableId,
        table_def: &TableDef,
        columns: &[ColumnId],
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        need_matched: bool,
        include_ties: bool,
    ) -> Result<FtsExecOutput> {
        let filter = rizzdb_index::fts::FtsQueryFilter::from_query(query);
        if filter.is_empty() {
            return Ok((0, Candidates::new(), Vec::new(), false));
        }
        let max_bytes = self.engine.fts.max_build_bytes();
        let read_ts = self.snapshot.read_ts;
        let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
        let mut eph = FtsIndex::new();
        let mut scratch = rizzdb_index::fts::FtsInsertScratch::default();
        let mut approx_bytes: usize = 0;
        let mut title = String::new();
        let mut body = String::new();

        let reader = self.reader_of(table);
        let mut cursor = reader.scan(
            read_ts,
            RowIdRange::all(),
            Projection::Columns {
                def: table_def,
                columns: &unique_cols,
            },
            &[],
        )?;
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(4_096)?;
            let batch = chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch");
            for (j, &row_id) in batch.row_ids.iter().enumerate() {
                if (j & 0x3f) == 0 {
                    self.check_cancel()?;
                }
                if self.writes.contains_key(&(table, row_id)) {
                    continue;
                }
                let Ok(doc_id) = u32::try_from(row_id.sequence) else {
                    return self.fts_scan_fallback_u64(
                        table,
                        table_def,
                        columns,
                        query,
                        within,
                        limit,
                        include_ties,
                    );
                };
                title.clear();
                body.clear();
                if let Some(&col_idx) = pos_to_col.first() {
                    append_column_text(&batch.columns[col_idx], j, &mut title);
                }
                for &col_idx in pos_to_col.iter().skip(1) {
                    append_column_text(&batch.columns[col_idx], j, &mut body);
                }
                eph.insert_doc_for_query_bounded(
                    doc_id,
                    &title,
                    &body,
                    &filter,
                    &mut scratch,
                    &mut approx_bytes,
                    max_bytes,
                )?;
            }
            if !chunk.more {
                break;
            }
        }
        for (wi, ((_, id), op)) in self
            .writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
            .enumerate()
        {
            if (wi & 0x3f) == 0 {
                self.check_cancel()?;
            }
            let row = match op {
                WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => r,
                WriteOp::Delete(..) => continue,
            };
            let Ok(doc_id) = u32::try_from(id.sequence) else {
                return self.fts_scan_fallback_u64(
                    table,
                    table_def,
                    columns,
                    query,
                    within,
                    limit,
                    include_ties,
                );
            };
            extract_title_body_into(row, columns, &mut title, &mut body);
            eph.insert_doc_for_query_bounded(
                doc_id,
                &title,
                &body,
                &filter,
                &mut scratch,
                &mut approx_bytes,
                max_bytes,
            )?;
        }

        // All visible rows in `table` fit in `u32`, so projecting `within` to `u32` is exact.
        let within_u32 = within.map(Candidates::to_u32);
        if need_matched {
            let res = eph.search(query, within_u32.as_ref(), limit, self.statement().get())?;
            let top = res
                .top_docs
                .into_iter()
                .map(|(d, s)| (RowId::new(u64::from(d)), s))
                .collect();
            Ok((
                res.total_hits,
                Candidates::from_u32(&res.matched),
                top,
                res.used_typo_fallback,
            ))
        } else {
            let (total, top_docs, typo) = if include_ties {
                eph.search_top_k_with_ties(
                    query,
                    within_u32.as_ref(),
                    limit,
                    self.statement().get(),
                )?
            } else {
                eph.search_top_k(query, within_u32.as_ref(), limit, self.statement().get())?
            };
            let top = top_docs
                .into_iter()
                .map(|(d, s)| (RowId::new(u64::from(d)), s))
                .collect();
            Ok((total, Candidates::new(), top, typo))
        }
    }

    /// Snapshot-scan fallback supporting arbitrary 64-bit [`RowId`] sequences (`> u32::MAX`) via
    /// dense local document IDs assigned only to query-matching documents under `max_build_bytes`.
    #[allow(clippy::too_many_arguments)]
    fn fts_scan_fallback_u64(
        &self,
        table: TableId,
        table_def: &TableDef,
        columns: &[ColumnId],
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        include_ties: bool,
    ) -> Result<FtsExecOutput> {
        let filter = rizzdb_index::fts::FtsQueryFilter::from_query(query);
        if filter.is_empty() {
            return Ok((0, Candidates::new(), Vec::new(), false));
        }
        let max_bytes = self.engine.fts.max_build_bytes();
        let read_ts = self.snapshot.read_ts;
        let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
        let mut eph = FtsIndex::new();
        let mut scratch = rizzdb_index::fts::FtsInsertScratch::default();
        let mut approx_bytes: usize = 0;
        let mut title = String::new();
        let mut body = String::new();
        let mut local_to_row: Vec<RowId> = Vec::new();
        let mut local_filter = within.map(|_| RoaringBitmap::new());

        let mut push_doc = |row_id: RowId, t: &str, b: &str| -> Result<()> {
            let local_id = u32::try_from(local_to_row.len()).map_err(|_| Error::InvalidQuery {
                message: "snapshot FTS scan exceeded u32::MAX rows".to_owned(),
            })?;
            let matched = eph.insert_doc_for_query_bounded(
                local_id,
                t,
                b,
                &filter,
                &mut scratch,
                &mut approx_bytes,
                max_bytes,
            )?;
            if matched {
                approx_bytes = approx_bytes.saturating_add(std::mem::size_of::<RowId>() + 8);
                if approx_bytes > max_bytes {
                    return Err(Error::MemoryBudgetExceeded {
                        used: approx_bytes,
                        budget: max_bytes,
                    });
                }
                local_to_row.push(row_id);
                if let (Some(orig_within), Some(lf)) = (within, local_filter.as_mut())
                    && orig_within.contains(row_id.sequence)
                {
                    lf.insert(local_id);
                }
            }
            Ok(())
        };

        let reader = self.reader_of(table);
        let mut cursor = reader.scan(
            read_ts,
            RowIdRange::all(),
            Projection::Columns {
                def: table_def,
                columns: &unique_cols,
            },
            &[],
        )?;
        loop {
            self.check_cancel()?;
            let chunk = cursor.next_chunk(4_096)?;
            let batch = chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch");
            for (j, &row_id) in batch.row_ids.iter().enumerate() {
                if (j & 0x3f) == 0 {
                    self.check_cancel()?;
                }
                if self.writes.contains_key(&(table, row_id)) {
                    continue;
                }
                title.clear();
                body.clear();
                if let Some(&col_idx) = pos_to_col.first() {
                    append_column_text(&batch.columns[col_idx], j, &mut title);
                }
                for &col_idx in pos_to_col.iter().skip(1) {
                    append_column_text(&batch.columns[col_idx], j, &mut body);
                }
                push_doc(row_id, &title, &body)?;
            }
            if !chunk.more {
                break;
            }
        }
        for (wi, ((_, row_id), op)) in self
            .writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
            .enumerate()
        {
            if (wi & 0x3f) == 0 {
                self.check_cancel()?;
            }
            let row = match op {
                WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => r,
                WriteOp::Delete(..) => continue,
            };
            extract_title_body_into(row, columns, &mut title, &mut body);
            push_doc(*row_id, &title, &body)?;
        }

        if include_ties {
            let (total, top_docs, typo) = eph.search_top_k_with_ties(
                query,
                local_filter.as_ref(),
                limit,
                self.statement().get(),
            )?;
            let top = top_docs
                .into_iter()
                .map(|(local_id, s)| (local_to_row[local_id as usize], s))
                .collect();
            return Ok((total, Candidates::new(), top, typo));
        }

        let res = eph.search(query, local_filter.as_ref(), limit, self.statement().get())?;
        let mut matched = Candidates::new();
        for local_id in res.matched.iter() {
            matched.insert(local_to_row[local_id as usize].sequence);
        }
        let top = res
            .top_docs
            .into_iter()
            .map(|(local_id, s)| (local_to_row[local_id as usize], s))
            .collect();
        Ok((res.total_hits, matched, top, res.used_typo_fallback))
    }

    /// Executes an exact MVCC + own-writes FTS query against `live` (using the fast path when no
    /// commits landed after `read_ts` and no own writes exist, the incremental overlay when recent
    /// commits or own writes exist, or the snapshot-scan fallback while building / for ancient
    /// snapshots / > `u32::MAX` row IDs).
    #[allow(clippy::too_many_arguments)]
    fn fts_exec_snapshot(
        &self,
        live: Option<&Arc<LiveFts>>,
        table: TableId,
        table_def: &TableDef,
        columns: &[ColumnId],
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        need_matched: bool,
        include_ties: bool,
    ) -> Result<FtsExecOutput> {
        let Some(live) = live else {
            return self.fts_scan_fallback(
                table,
                table_def,
                columns,
                query,
                within,
                limit,
                need_matched,
                include_ties,
            );
        };
        let read_ts = self.snapshot.read_ts;
        let (own_bm, own_has_u64, own_map) = self.own_fts_writes(table);
        if own_has_u64 {
            return self.fts_scan_fallback(
                table,
                table_def,
                columns,
                query,
                within,
                limit,
                need_matched,
                include_ties,
            );
        }

        // Convert `within` to `u32` lazily only on the live `u32` index path (where
        // `!state.has_u64_row_ids && !own_has_u64` guarantees every table row fits in `u32`).
        let mut within_u32_cache: Option<Option<RoaringBitmap>> = None;
        let max_bytes = self.engine.fts.max_build_bytes();
        let mut approx_bytes: usize = 0;
        let mut affected = RoaringBitmap::new();
        let mut overlay = FtsIndex::new();
        let mut own_inserted = false;
        let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
        let mut scratch = rizzdb_index::fts::FtsInsertScratch::default();
        let mut title = String::new();
        let mut body = String::new();

        loop {
            self.check_cancel()?;
            let missing_dirty = {
                let state = live.read_state();
                if state.uses_scan_fallback() || state.has_u64_row_ids {
                    drop(state);
                    return self.fts_scan_fallback(
                        table,
                        table_def,
                        columns,
                        query,
                        within,
                        limit,
                        need_matched,
                        include_ties,
                    );
                }
                let Some(dirty) = state.dirty_after(read_ts.get()) else {
                    drop(state);
                    return self.fts_scan_fallback(
                        table,
                        table_def,
                        columns,
                        query,
                        within,
                        limit,
                        need_matched,
                        include_ties,
                    );
                };

                let within_u32 = within_u32_cache
                    .get_or_insert_with(|| within.map(Candidates::to_u32))
                    .as_ref();

                // Fast path: clean index with zero commits after `read_ts` and zero own writes.
                if dirty.is_empty() && own_bm.is_empty() {
                    if need_matched {
                        let res =
                            state
                                .index
                                .search(query, within_u32, limit, self.statement().get())?;
                        let top = res
                            .top_docs
                            .into_iter()
                            .map(|(d, s)| (RowId::new(u64::from(d)), s))
                            .collect();
                        return Ok((
                            res.total_hits,
                            Candidates::from_u32(&res.matched),
                            top,
                            res.used_typo_fallback,
                        ));
                    } else {
                        let (total, top_docs, typo) = if include_ties {
                            state.index.search_top_k_with_ties(
                                query,
                                within_u32,
                                limit,
                                self.statement().get(),
                            )?
                        } else {
                            state.index.search_top_k(
                                query,
                                within_u32,
                                limit,
                                self.statement().get(),
                            )?
                        };
                        let top = top_docs
                            .into_iter()
                            .map(|(d, s)| (RowId::new(u64::from(d)), s))
                            .collect();
                        return Ok((total, Candidates::new(), top, typo));
                    }
                }

                // Check if all dirty docs and own writes are already materialized in `overlay`.
                let mut needed = dirty;
                needed |= &own_bm;
                if own_inserted && needed.is_subset(&affected) {
                    if need_matched {
                        let res = state.index.search_with_overlay(
                            query,
                            within_u32,
                            limit,
                            &affected,
                            &overlay,
                            self.statement().get(),
                        )?;
                        let top = res
                            .top_docs
                            .into_iter()
                            .map(|(d, s)| (RowId::new(u64::from(d)), s))
                            .collect();
                        return Ok((
                            res.total_hits,
                            Candidates::from_u32(&res.matched),
                            top,
                            res.used_typo_fallback,
                        ));
                    } else {
                        let (total, top_docs, typo) = if include_ties {
                            state.index.search_top_k_with_ties_overlay(
                                query,
                                within_u32,
                                limit,
                                &affected,
                                &overlay,
                                self.statement().get(),
                            )?
                        } else {
                            state.index.search_top_k_with_overlay(
                                query,
                                within_u32,
                                limit,
                                &affected,
                                &overlay,
                                self.statement().get(),
                            )?
                        };
                        let top = top_docs
                            .into_iter()
                            .map(|(d, s)| (RowId::new(u64::from(d)), s))
                            .collect();
                        return Ok((total, Candidates::new(), top, typo));
                    }
                }

                // Compute newly dirty committed docs to fetch outside `live.inner` lock.
                let mut to_fetch_bm = &needed - &affected;
                to_fetch_bm -= &own_bm;
                affected |= &needed;
                to_fetch_bm
            };

            if !own_inserted {
                for (i, (&doc_id, opt_row)) in own_map.iter().enumerate() {
                    if (i & 0x3f) == 0 {
                        self.check_cancel()?;
                    }
                    if let Some(row) = opt_row {
                        extract_title_body_into(row, columns, &mut title, &mut body);
                        approx_bytes = approx_bytes
                            .saturating_add(title.len())
                            .saturating_add(body.len())
                            .saturating_add(128);
                        if approx_bytes > max_bytes {
                            return self.fts_scan_fallback(
                                table,
                                table_def,
                                columns,
                                query,
                                within,
                                limit,
                                need_matched,
                                include_ties,
                            );
                        }
                        overlay.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch);
                    }
                }
                own_inserted = true;
            }

            if !missing_dirty.is_empty() {
                let reader = self.reader_of(table);
                let mut chunk = Vec::with_capacity(1_024.min(missing_dirty.len() as usize));
                let mut iter = missing_dirty.iter();
                loop {
                    chunk.clear();
                    for d in iter.by_ref().take(1_024) {
                        chunk.push(RowId::new(u64::from(d)));
                    }
                    if chunk.is_empty() {
                        break;
                    }
                    self.check_cancel()?;
                    let batch = reader
                        .multi_get(
                            read_ts,
                            &chunk,
                            Projection::Columns {
                                def: table_def,
                                columns: &unique_cols,
                            },
                        )?
                        .into_batch()
                        .expect("projected multi_get");
                    for (j, &row_id) in batch.row_ids.iter().enumerate() {
                        if (j & 0x3f) == 0 {
                            self.check_cancel()?;
                        }
                        if let Ok(doc_id) = u32::try_from(row_id.sequence) {
                            title.clear();
                            body.clear();
                            if let Some(&col_idx) = pos_to_col.first() {
                                append_column_text(&batch.columns[col_idx], j, &mut title);
                            }
                            for &col_idx in pos_to_col.iter().skip(1) {
                                append_column_text(&batch.columns[col_idx], j, &mut body);
                            }
                            approx_bytes = approx_bytes
                                .saturating_add(title.len())
                                .saturating_add(body.len())
                                .saturating_add(128);
                            if approx_bytes > max_bytes {
                                return self.fts_scan_fallback(
                                    table,
                                    table_def,
                                    columns,
                                    query,
                                    within,
                                    limit,
                                    need_matched,
                                    include_ties,
                                );
                            }
                            overlay.insert_doc_with_scratch(doc_id, &title, &body, &mut scratch);
                        }
                    }
                }
            }
        }
    }

    /// Searches the `FULLTEXT` index `index_name` from a transaction: returns the exact match
    /// set and up to `limit` BM25-ranked rows visible at the snapshot (with uncommitted own
    /// writes overlaid and rows conformed to the snapshot's schema). With `within`, only those
    /// documents (64-bit row sequences) match: ranked search inside a facet query's rows.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `index_name` does not exist, `Unsupported` if it is not a fulltext
    /// index, `SnapshotTooOld` if the snapshot expired, `StorageCorrupted` if the persisted `.fts`
    /// segment is corrupted, and storage read errors.
    pub fn fts_search(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<FtsHits> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let version = self.effective_catalog_version();
        let def = self
            .catalog_view()
            .catalog
            .index_def(version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {index_name:?} is not a fulltext index"),
            });
        }
        let table = def.table;
        let columns = def.fulltext_columns().to_vec();
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let live = if self.is_staged_index(idx_id) {
                None
            } else {
                self.engine.fts.get(idx_id)
            };
            let (total_hits, matched, top_docs, used_typo_fallback) = self.fts_exec_snapshot(
                live.as_ref(),
                table,
                &table_def,
                &columns,
                query,
                within,
                limit,
                true,
                false,
            )?;

            let mut hits = FtsHits {
                total_hits,
                used_typo_fallback,
                table_def: std::sync::Arc::unwrap_or_clone(table_def),
                rows: Vec::new(),
                matched,
                ids: Vec::new(),
            };
            if top_docs.is_empty() {
                return Ok(hits);
            }

            // Hydrate top-K rows: prefer uncommitted own writes, batch-fetch committed rows and
            // conform them to the snapshot's schema (ADD/DROP COLUMN defaults).
            let mut sorted_ids: Vec<RowId> = top_docs
                .iter()
                .filter_map(|&(id, _)| (!self.writes.contains_key(&(table, id))).then_some(id))
                .collect();
            sorted_ids.sort_unstable();
            sorted_ids.dedup();
            let by_id: HashMap<RowId, Row> = if sorted_ids.is_empty() {
                HashMap::new()
            } else {
                let conform = self.conformer(table)?;
                self.reader_of(table)
                    .multi_get(self.snapshot().read_ts, &sorted_ids, Projection::Rows)?
                    .into_rows()
                    .into_iter()
                    .map(|(id, _ts, row)| (id, conform.row(row)))
                    .collect()
            };
            for (id, score) in top_docs {
                if let Some(op) = self.writes.get(&(table, id)) {
                    match op {
                        WriteOp::Insert(row)
                        | WriteOp::Update(row, _)
                        | WriteOp::Patch(row, ..) => {
                            hits.rows.push((score, row.clone()));
                            hits.ids.push(id);
                        }
                        WriteOp::Delete(..) => {}
                    }
                } else if let Some(row) = by_id.get(&id) {
                    hits.rows.push((score, row.clone()));
                    hits.ids.push(id);
                }
            }
            Ok(hits)
        })
    }

    /// Returns up to `limit` BM25-ranked `(RowId, score)` pairs from the `FULLTEXT` index
    /// `index_name` restricted to `within` at the transaction's snapshot (with uncommitted own
    /// writes overlaid), without fetching row payloads from table storage or cloning the full
    /// match bitmap on the clean path.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `index_name` does not exist, `Unsupported` if it is not a fulltext
    /// index, `SnapshotTooOld` if the snapshot expired, `StorageCorrupted` on corrupt `.fts`, and
    /// catalog/storage errors.
    pub fn fts_rank_scored(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.fts_rank_scored_inner(index_name, query, within, limit, false)
    }

    /// Like [`Self::fts_rank_scored`], retaining every row whose BM25 score ties the `limit`-th
    /// highest score so callers can resolve trailing `ORDER BY` tie-breakers without materializing
    /// lower-scoring matches.
    ///
    /// # Errors
    ///
    /// As [`Self::fts_rank_scored`].
    pub fn fts_rank_scored_with_ties(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.fts_rank_scored_inner(index_name, query, within, limit, true)
    }

    fn fts_rank_scored_inner(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        include_ties: bool,
    ) -> Result<Vec<(RowId, f32)>> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let version = self.effective_catalog_version();
        let def = self
            .catalog_view()
            .catalog
            .index_def(version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {index_name:?} is not a fulltext index"),
            });
        }
        let table = def.table;
        let columns = def.fulltext_columns().to_vec();
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let live = if self.is_staged_index(idx_id) {
                None
            } else {
                self.engine.fts.get(idx_id)
            };
            let (_, _, top_docs, _) = self.fts_exec_snapshot(
                live.as_ref(),
                table,
                &table_def,
                &columns,
                query,
                within,
                limit,
                false,
                include_ties,
            )?;
            Ok(top_docs)
        })
    }

    /// Returns up to `limit` BM25-ranked [`RowId`]s from the `FULLTEXT` index `index_name`
    /// restricted to `within`, without fetching row payloads from table storage.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` if `index_name` does not exist, `Unsupported` if it is not a fulltext
    /// index, `SnapshotTooOld`, and catalog/storage errors.
    pub fn fts_rank(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        Ok(self
            .fts_rank_scored(index_name, query, within, limit)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }
}
