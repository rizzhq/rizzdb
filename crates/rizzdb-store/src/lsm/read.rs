//! The read side of the LSM table: `impl TableReader`, the row scan, `impl ChunkSource` and
//! the column-scan adapter, which read the published root (a column scan opens with one
//! `schema` lock for the row-tree format); the schema snapshot and `schema()`, which takes the
//! `schema` mutex; `storage_view`, which reads the published root and takes the `durability`
//! mutex; and the merge-all scan hook (tests).

use std::ops::Bound;

use rizzdb_core::{
    ColumnId, Error, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp, Value, ValueRange,
};
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::colscan;
use rizzdb_lsm::colscan::ColumnChunks;
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::memtable::MemSchema;
use rizzdb_lsm::{
    Levels, MergeCursor, RevMergeCursor, RunValue, Tree, multi_point_read_projected_with_cache,
    multi_prefix_probe, prefix_probe,
};

use crate::authority::assert_outside_commit_section;
use crate::table::{ChunkedRead, Fetched, Projection, ReadChunk, RowIdRange, TableReader};
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, LsmRoot, std_lock};

/// Runs `f` with this thread's table-columns scans on the merge-all oracle (tests).
#[cfg(feature = "testing")]
pub fn with_merge_all_scan<R>(f: impl FnOnce() -> R) -> R {
    with_merge_all(f)
}

#[cfg(feature = "testing")]
thread_local! {
    /// Test hook: this thread's table-columns scans use the merge-all oracle
    /// ([`colscan::MergeAllScan`]).
    static MERGE_ALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// **Test only:** runs `f` with this thread's table-columns scans on the merge-all oracle.
#[cfg(feature = "testing")]
fn with_merge_all<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            MERGE_ALL.with(|m| m.set(self.0));
        }
    }
    let _reset = Reset(MERGE_ALL.with(|m| m.replace(true)));
    f()
}

/// Whether this thread's scans use the oracle.
#[cfg(feature = "testing")]
fn merge_all_forced() -> bool {
    MERGE_ALL.with(std::cell::Cell::get)
}

/// Releases a per-chunk [`rizzdb_core::BudgetedBlobReader`] reservation at chunk exit (both `Ok`
/// and `Err`), preventing cumulative reservation growth across already-yielded scan chunks.
struct ReleaseBlobBudget<'a>(Option<&'a rizzdb_core::BudgetedBlobReader>);

impl Drop for ReleaseBlobBudget<'_> {
    fn drop(&mut self) {
        if let Some(b) = self.0 {
            b.release_all();
        }
    }
}

/// A column scan as the engine's table-read contract: its batch as
/// `Fetched::Columns`.
struct ColumnRead<S: ColumnChunks> {
    scan: S,
    budgeted_blobs: Option<std::sync::Arc<rizzdb_core::BudgetedBlobReader>>,
}

impl<S: ColumnChunks> ChunkedRead for ColumnRead<S> {
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk> {
        let _release = ReleaseBlobBudget(self.budgeted_blobs.as_deref());
        let byte_limit = self
            .budgeted_blobs
            .as_ref()
            .and_then(|b| {
                b.resources()
                    .is_some()
                    .then(|| b.resources().get().remaining_bytes())
                    .flatten()
            })
            .map_or(usize::MAX, |rem| (rem / 2).max(1));
        let chunk = self.scan.next_chunk_bounded(max, byte_limit)?;
        Ok(ReadChunk {
            fetched: Fetched::Columns(chunk.batch),
            examined_through: chunk.examined_through,
            examined_key: None,
            more: chunk.more,
        })
    }
}

/// The row tree's block format of `def`: columns for a column-primary table.
pub fn block_format(def: &TableDef) -> BlockFormat {
    match def.storage {
        rizzdb_core::TableStorage::Column => BlockFormat::Columns(
            def.columns
                .iter()
                .enumerate()
                .map(|(i, c)| ColumnSpec {
                    data_type: c.data_type,
                    // A dropped slot holds `Null` in rows written after the drop.
                    nullable: def
                        .accepts_null(ColumnId::new(u16::try_from(i).expect("slots fit u16"))),
                })
                .collect(),
        ),
        _ => BlockFormat::Entries,
    }
}

/// What the storage rules read of one table (one root load; `LsmAuthority::storage_view`).
#[derive(Clone, Copy, Debug)]
pub struct StorageView {
    /// Frozen memtables.
    pub frozen: usize,
    /// Heap bytes of the active memtable.
    pub active_bytes: usize,
    /// Heap bytes of the active and frozen memtables.
    pub memtable_bytes: usize,
    /// The WAL append counter when the active memtable's oldest entry was applied (the
    /// WAL-retention rule; ADR-0037 decision 1; `Durable::appended_counter`).
    pub active_wal_from: Option<u64>,
    /// The tree with the highest level-0 run count among trees holding at least `l0_stop` runs
    /// (tie-broken by list order).
    pub l0_full: Option<Tree>,
    /// When no tree reaches `l0_stop`, the tree with the highest level-0 run count among trees at
    /// or above `effective_l0_slowdown()`, with its run count (tie-broken by list order).
    pub l0_slowdown: Option<(Tree, usize)>,
    /// Whether compactions can run (an entry and no uninstalled runs).
    pub compactable: bool,
    /// Flushes installed in memory only.
    pub uninstalled: usize,
    /// Whether the table has a manifest entry.
    pub has_entry: bool,
    /// Whether a tree's compaction met corrupt data.
    pub corrupt: bool,
    /// Whether the current definition is newer than the durable system file (flush installs
    /// stay in memory until a checkpoint).
    pub schema_pending: bool,
}

/// One definition of an LSM table with what its storage derives from it.
#[derive(Debug)]
pub(crate) struct SchemaSnapshot {
    /// The definition.
    pub(crate) def: TableDef,
    /// The row tree's block format: entries for an LSM table, columns for a column-primary
    /// table, one spec per slot, dropped slots nullable.
    pub(crate) format: BlockFormat,
    /// The definition's column types: what a memtable generation's `DeltaWriter` is built
    /// over.
    pub(crate) mem_schema: std::sync::Arc<MemSchema>,
    /// The commit timestamp of the DDL that produced it (0 for the definition at creation or
    /// open, durable by construction).
    pub(crate) changed_at: Timestamp,
}

impl SchemaSnapshot {
    pub(super) fn new(def: &TableDef, changed_at: Timestamp) -> Self {
        let types: Vec<_> = def.columns.iter().map(|c| c.data_type).collect();
        Self {
            def: def.clone(),
            format: block_format(def),
            mem_schema: std::sync::Arc::new(MemSchema::new(&types)),
            changed_at,
        }
    }

    /// The definition's slot count (a run's `schema_columns`).
    pub(crate) fn slot_count(&self) -> u32 {
        u32::try_from(self.def.columns.len()).unwrap_or(u32::MAX)
    }
}

pub(super) fn row_id(sequence: u64) -> RowId {
    RowId::new(sequence)
}

/// A key-range bound as key-tree bytes: the key tree's keys are `Key` bytes (ADR-0025), so a
/// range of encoded keys is a range of tree keys as it is.
fn bound_key(b: Bound<&Key>) -> Bound<&[u8]> {
    match b {
        Bound::Included(k) => Bound::Included(k.as_bytes()),
        Bound::Excluded(k) => Bound::Excluded(k.as_bytes()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

fn in_upper_bound(upper: &Bound<Key>, key: &[u8]) -> bool {
    match upper {
        Bound::Unbounded => true,
        Bound::Included(u) => key <= u.as_bytes(),
        Bound::Excluded(u) => key < u.as_bytes(),
    }
}

fn in_lower_bound(lower: &Bound<Key>, key: &[u8]) -> bool {
    match lower {
        Bound::Unbounded => true,
        Bound::Included(l) => key >= l.as_bytes(),
        Bound::Excluded(l) => key > l.as_bytes(),
    }
}

impl LsmAuthority {
    /// Keys walked per root load in `scan_key_range` (tests lower it).
    pub fn with_batch(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// The current schema snapshot.
    pub(crate) fn schema(&self) -> std::sync::Arc<SchemaSnapshot> {
        std_lock(&self.schema).clone()
    }

    /// What the storage rules read from the published root (one root load).
    pub fn storage_view(&self) -> StorageView {
        let root = self.load();
        let has_entry = std_lock(&self.durability).component.is_some();
        let compactable = root.uninstalled == 0 && has_entry;
        let stop = self.config.l0_stop.max(1);
        let slowdown = self.config.effective_l0_slowdown();
        let l0_full = root
            .version
            .trees()
            .iter()
            .enumerate()
            .filter(|(_, t)| t.level(0).len() >= stop)
            .max_by_key(|(idx, t)| (t.level(0).len(), std::cmp::Reverse(*idx)))
            .map(|(_, t)| Levels::tree(t));
        let l0_slowdown = if l0_full.is_none()
            && let Some(s) = slowdown
        {
            let ccfg = self.config.compaction();
            root.version
                .trees()
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    if t.level(0).len() < s {
                        return false;
                    }
                    let (sizes, overlap) = rizzdb_lsm::compact::level0_shape(t);
                    rizzdb_lsm::compact::level0_rule(&sizes, overlap, &ccfg).is_some()
                })
                .max_by_key(|(idx, t)| (t.level(0).len(), std::cmp::Reverse(*idx)))
                .map(|(_, t)| (Levels::tree(t), t.level(0).len()))
        } else {
            None
        };
        StorageView {
            frozen: root.frozen.len(),
            active_bytes: root.mem.bytes,
            memtable_bytes: Self::memtables_of(&root),
            active_wal_from: root.mem.first_wal,
            l0_full,
            l0_slowdown,
            compactable,
            uninstalled: root.uninstalled,
            has_entry,
            corrupt: self.any_corrupt.load(Ordering::Acquire),
            schema_pending: self.schema_changed_at.load(Ordering::Acquire)
                > self.durable_through.load(Ordering::Acquire),
        }
    }

    /// The row of `seq` visible at `ts` in `root`, without its version's timestamp (so a clean
    /// format-2 group reads no timestamps).
    fn row_in(root: &LsmRoot, seq: u64, ts: Timestamp) -> Result<Option<Row>> {
        let rk = row_key(seq);
        let found = if root.frozen.is_empty() {
            let mem = [rizzdb_lsm::Mem::Rows(&root.mem.rows)];
            rizzdb_lsm::point_read_value(&mem, root.version.rows(), &rk, ts)?
        } else {
            rizzdb_lsm::point_read_value(&root.row_mems(), root.version.rows(), &rk, ts)?
        };
        Ok(match found {
            Some(Some(RunValue::Row(row))) => Some(row),
            _ => None,
        })
    }

    /// Like [`Self::row_in`], also returning the visible version's commit timestamp (used when
    /// populating `RowCache` so `index_chunk` hits return the true version `commit_ts`).
    fn row_in_versioned(
        root: &LsmRoot,
        seq: u64,
        ts: Timestamp,
    ) -> Result<Option<(Timestamp, Row)>> {
        let rk = row_key(seq);
        let found = if root.frozen.is_empty() {
            let mem = [rizzdb_lsm::Mem::Rows(&root.mem.rows)];
            rizzdb_lsm::point_read(&mem, root.version.rows(), &rk, ts)?
        } else {
            rizzdb_lsm::point_read(&root.row_mems(), root.version.rows(), &rk, ts)?
        };
        Ok(match found {
            Some((commit_ts, Some(RunValue::Row(row)))) => Some((commit_ts, row)),
            _ => None,
        })
    }

    fn row_in_projected(
        root: &LsmRoot,
        seq: u64,
        ts: Timestamp,
        slots: &[usize],
    ) -> Result<Option<Row>> {
        let rk = row_key(seq);
        let found = if root.frozen.is_empty() {
            let mem = [rizzdb_lsm::Mem::Rows(&root.mem.rows)];
            rizzdb_lsm::point_read_value_projected(&mem, root.version.rows(), &rk, ts, slots)?
        } else {
            rizzdb_lsm::point_read_value_projected(
                &root.row_mems(),
                root.version.rows(),
                &rk,
                ts,
                slots,
            )?
        };
        Ok(match found {
            Some(Some(RunValue::Row(row))) => Some(row),
            _ => None,
        })
    }

    /// Walks at most `max` entries of `range` after `after` (exclusive) in ordered index tree
    /// `index` of `root`, giving each visible entry key and its owner's sequence to `owner`.
    /// Returns the last entry key walked when entries of the range may remain (`None`: the range
    /// is done).
    fn walk_index_owners(
        root: &LsmRoot,
        index: rizzdb_core::IndexId,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        mut owner: impl FnMut(&[u8], u64),
    ) -> Result<Option<Vec<u8>>> {
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(None);
        }
        let upper = bound_key(range.upper.as_ref());
        let below_upper = |k: &[u8]| match upper {
            Bound::Included(u) => k <= u,
            Bound::Excluded(u) => k < u,
            Bound::Unbounded => true,
        };
        let from = match after {
            Some(key) => Bound::Excluded(key.as_bytes()),
            None => bound_key(range.lower.as_ref()),
        };
        let mut cursor = if root.frozen.is_empty() {
            if let Some(log) = root.mem.log(tree) {
                let mem = [rizzdb_lsm::Mem::Keys(log)];
                MergeCursor::with_bounds(&mem, levels, from, upper)?
            } else {
                MergeCursor::with_bounds(&[], levels, from, upper)?
            }
        } else {
            MergeCursor::with_bounds(&root.log_mems(tree), levels, from, upper)?
        };
        let mut walked = 0;
        let mut key_buf: Vec<u8> = Vec::with_capacity(40);
        while walked < max {
            let Some(version) = cursor.next_key_into(ts, &mut key_buf)? else {
                return Ok(None);
            };
            if !below_upper(&key_buf) {
                return Ok(None);
            }
            walked += 1;
            if let Some((_, Some(RunValue::Owner(seq)))) = version {
                owner(&key_buf, seq);
            }
        }
        Ok(Some(key_buf))
    }

    /// The entry key a chunk resumes after, from [`LsmAuthority::walk_index_owners`]' last key.
    fn resume_index_key(
        &self,
        index: rizzdb_core::IndexId,
        last_key: Option<Vec<u8>>,
    ) -> Result<Option<Key>> {
        let Some(last_key) = last_key.filter(|k| !k.is_empty()) else {
            return Ok(None);
        };
        if last_key.len() < 8 {
            return Err(Error::StorageCorrupted {
                file: format!("table {}", self.def.id),
                offset: 0,
                reason: format!("index {} entry shorter than 8-byte row suffix", index.get()),
            });
        }
        if self.def.primary_key_index == Some(index) {
            let pk = Key::from_bytes(&last_key[..last_key.len() - 8]);
            if pk.decode(&self.def).is_none() {
                return Err(Error::StorageCorrupted {
                    file: format!("table {}", self.def.id),
                    offset: 0,
                    reason: "an undecodable primary key in the primary-key index".to_owned(),
                });
            }
        }
        Ok(Some(Key::from_bytes(&last_key)))
    }

    /// The rows of `seqs` (key order) as `columns`: those the row cache gave (`cached`, per
    /// seq) from it, the rest fetched as columns.
    #[allow(clippy::too_many_arguments)]
    fn columns_mixed(
        &self,
        root: &LsmRoot,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        seqs: &[u64],
        cached: &[Option<(RowId, Timestamp, Row)>],
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<rizzdb_core::Batch> {
        let mut misses: Vec<u64> = seqs
            .iter()
            .zip(cached)
            .filter(|(_, c)| c.is_none())
            .map(|(s, _)| *s)
            .collect();
        misses.sort_unstable();
        misses.dedup();
        let ids: Vec<RowId> = misses.iter().map(|s| row_id(*s)).collect();
        let fetched = if ids.is_empty() {
            None
        } else {
            let Fetched::Columns(b) = Self::columns_in(
                root,
                &ids,
                ts,
                def,
                columns,
                true,
                self.env.files.blob_reader(),
                res,
            )?
            else {
                unreachable!("columns_in gives columns")
            };
            Some(b)
        };
        let mut out: Vec<rizzdb_core::Column> = columns
            .iter()
            .map(|c| {
                rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, seqs.len())
            })
            .collect();
        let mut row_ids = Vec::with_capacity(seqs.len());
        let blob_reader = self.env.files.blob_reader();
        let mut budget = rizzdb_core::ReadBudget::new(res.cloned().unwrap_or_default());
        for (seq, hit) in seqs.iter().zip(cached) {
            if let Some((id, _commit_ts, row)) = hit {
                row_ids.push(*id);
                for (col, c) in out.iter_mut().zip(columns) {
                    let v = crate::blobs::resolve_slot_cow_budgeted(
                        row,
                        def,
                        *c,
                        blob_reader.as_ref(),
                        &mut budget,
                    )?;
                    col.push(&v);
                }
                continue;
            }
            let found = fetched.as_ref().and_then(|b| {
                Some((
                    b,
                    b.row_ids.binary_search_by_key(seq, |id| id.sequence).ok()?,
                ))
            });
            let Some((b, j)) = found else {
                return Err(self.missing_row_seq(ts, *seq));
            };
            row_ids.push(b.row_ids[j]);
            for (col, src) in out.iter_mut().zip(&b.columns) {
                col.push_from(src, j);
            }
        }
        Ok(rizzdb_core::Batch {
            row_ids,
            columns: out,
        })
    }

    /// The visible rows at `ts` among `ids` (`RowId` order) in `root`, by one batched point
    /// read of the row tree; with `slots`, run values are decoded projected.
    fn rows_in(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        slots: Option<&[usize]>,
    ) -> Result<Vec<(RowId, Timestamp, Row)>> {
        Self::rows_in_with_cache(root, ids, ts, slots, true)
    }

    fn rows_in_with_cache(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        slots: Option<&[usize]>,
        fill_cache: bool,
    ) -> Result<Vec<(RowId, Timestamp, Row)>> {
        let keys: Vec<[u8; 8]> = ids.iter().map(|id| row_key(id.sequence)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let mut found = Vec::with_capacity(ids.len());
        if root.frozen.is_empty() {
            let mem = [rizzdb_lsm::Mem::Rows(&root.mem.rows)];
            multi_point_read_projected_with_cache(
                &mem,
                root.version.rows(),
                &refs,
                ts,
                slots,
                fill_cache,
                &mut found,
            )?;
        } else {
            multi_point_read_projected_with_cache(
                &root.row_mems(),
                root.version.rows(),
                &refs,
                ts,
                slots,
                fill_cache,
                &mut found,
            )?;
        }
        Ok(ids
            .iter()
            .zip(found)
            .filter_map(|(id, f)| match f {
                Some((t, Some(RunValue::Row(row)))) => Some((*id, t, row)),
                _ => None,
            })
            .collect())
    }

    /// The visible rows at `ts` among `ids` (`RowId` order) in `root`,
    /// projected to `columns` of `def` as a batch: the newest versions in clean, dense groups
    /// gathered typed per touched group (`multi_point_read_columns`), every other row read per
    /// key and its slots pushed as `Row::slot` reads them (a short row's default); a slot
    /// `def` drops reads NULL. No `Row` is built for a gathered row.
    #[allow(clippy::too_many_arguments)]
    fn columns_in(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        fill_cache: bool,
        blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Fetched> {
        Self::columns_in_with_json(
            root,
            ids,
            ts,
            def,
            columns,
            &[],
            fill_cache,
            blob_reader,
            res,
        )
        .map(Fetched::Columns)
    }

    /// Like [`Self::columns_in`], also pushing typed JSON path projections (`json_projs`) down to
    /// [`rizzdb_lsm::multi_point_read_columns_with_json_blobs_cache`] so dense column groups gather
    /// shredded subcolumns directly without reconstructing full JSON documents.
    #[allow(clippy::too_many_arguments)]
    fn columns_in_with_json(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
        fill_cache: bool,
        blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<rizzdb_core::Batch> {
        // The slots read from storage: the columns `def` does not drop.
        let stored: Vec<usize> = columns
            .iter()
            .filter(|c| !def.is_dropped(**c))
            .map(|c| c.index())
            .collect();
        let types: Vec<rizzdb_core::DataType> =
            stored.iter().map(|c| def.columns[*c].data_type).collect();
        let stored_projs: Vec<(usize, &rizzdb_core::JsonPathProj)> = json_projs
            .iter()
            .filter(|jp| !def.is_dropped(jp.column))
            .map(|jp| (jp.column.index(), jp))
            .collect();
        let seqs: Vec<u64> = ids.iter().map(|id| id.sequence).collect();
        let budgeted_blobs = res.map(|r| {
            rizzdb_core::BudgetedBlobReader::new(std::sync::Arc::clone(&blob_reader), r.clone())
        });
        let fetch = rizzdb_lsm::multi_point_read_columns_with_json_blobs_cache(
            &root.row_mems(),
            root.version.rows(),
            &seqs,
            ts,
            &stored,
            &types,
            &stored_projs,
            fill_cache,
            budgeted_blobs
                .as_ref()
                .map(|b| b as &dyn rizzdb_core::BlobReader),
        )?;
        if fetch.read.is_empty()
            && fetch.gathered.iter().all(|g| *g)
            && stored.len() == columns.len()
            && stored_projs.len() == json_projs.len()
        {
            return Ok(rizzdb_core::Batch {
                row_ids: ids.to_vec(),
                columns: fetch.columns,
            });
        }
        let mut row_ids = Vec::with_capacity(ids.len());
        let mut out: Vec<rizzdb_core::Column> = columns
            .iter()
            .map(|c| {
                rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, ids.len())
            })
            .chain(
                json_projs
                    .iter()
                    .map(|jp| rizzdb_core::Column::with_capacity(jp.target_type, ids.len())),
            )
            .collect();
        // `out`'s column of each stored slot and stored JSON projection, in `fetch.columns` order.
        let at_out: Vec<usize> = (0..columns.len())
            .filter(|i| !def.is_dropped(columns[*i]))
            .chain(
                (0..json_projs.len())
                    .filter(|i| !def.is_dropped(json_projs[*i].column))
                    .map(|i| columns.len() + i),
            )
            .collect();
        let dropped: Vec<usize> = (0..columns.len())
            .filter(|i| def.is_dropped(columns[*i]))
            .chain(
                (0..json_projs.len())
                    .filter(|i| def.is_dropped(json_projs[*i].column))
                    .map(|i| columns.len() + i),
            )
            .collect();
        // The gathered keys from `from` to `to` (exclusive) of `fetch.columns`, appended.
        let flush = |out: &mut [rizzdb_core::Column], from: &mut Option<usize>, to: usize| {
            if let Some(f) = from.take() {
                for (s, &o) in at_out.iter().enumerate() {
                    out[o].append(&fetch.columns[s], f..to);
                }
            }
        };
        let mut read = fetch.read.iter().peekable();
        let (mut next, mut from) = (0, None);
        let mut budget = rizzdb_core::ReadBudget::new(res.cloned().unwrap_or_default());
        for (k, id) in ids.iter().enumerate() {
            if fetch.gathered[k] {
                row_ids.push(*id);
                from.get_or_insert(next);
                next += 1;
                for &i in &dropped {
                    out[i].push(&Value::Null);
                }
                continue;
            }
            flush(&mut out, &mut from, next);
            if let Some((_, _, value)) = read.next_if(|(j, ..)| *j == k)
                && let Some(RunValue::Row(row)) = value
            {
                row_ids.push(*id);
                for (col, c) in out[..columns.len()].iter_mut().zip(columns) {
                    let v = crate::blobs::resolve_slot_cow_budgeted(
                        row,
                        def,
                        *c,
                        blob_reader.as_ref(),
                        &mut budget,
                    )?;
                    col.push(&v);
                }
                for (col, jp) in out[columns.len()..].iter_mut().zip(json_projs) {
                    let v = crate::blobs::resolve_slot_cow_budgeted(
                        row,
                        def,
                        jp.column,
                        blob_reader.as_ref(),
                        &mut budget,
                    )?;
                    let extracted = jp.eval(&v)?;
                    col.push(&extracted);
                }
            }
        }
        flush(&mut out, &mut from, next);
        Ok(rizzdb_core::Batch {
            row_ids,
            columns: out,
        })
    }

    /// **Test oracle** (item A10c): `multi_get`'s answer by the per-key path
    /// (`multi_point_read_projected`, then `chunked::shape`), the path before the gather.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn multi_get_per_key(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
    ) -> Result<Fetched> {
        let slots = crate::chunked::projected_slots(projection)?;
        let root = self.load();
        let rows = Self::rows_in(&root, ids, ts, slots.as_deref())?;
        Ok(crate::chunked::shape(rows, projection, &[]))
    }

    /// The owner of `prefix` in ordered index `index` visible at `ts` in `root`, via fast
    /// zero-cursor [`prefix_probe`].
    fn index_owner_in(
        root: &LsmRoot,
        index: rizzdb_core::IndexId,
        prefix: &[u8],
        ts: Timestamp,
    ) -> Result<Option<u64>> {
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if root.frozen.is_empty() {
            if let Some(log) = root.mem.log(tree) {
                let mem = [rizzdb_lsm::Mem::Keys(log)];
                prefix_probe(&mem, levels, prefix, ts)
            } else {
                prefix_probe(&[], levels, prefix, ts)
            }
        } else {
            prefix_probe(&root.log_mems(tree), levels, prefix, ts)
        }
    }

    /// An index entry without its row at `ts`: `SnapshotTooOld` if the reader is below the
    /// horizon loaded **after** the miss (its pin was excluded; review 13b-2.7), else
    /// corruption.
    fn missing_row(&self, ts: Timestamp, key: &Key, seq: u64) -> Error {
        let horizon = Timestamp::new(self.lower.load(Ordering::Acquire));
        if ts < horizon {
            return Error::SnapshotTooOld {
                requested: ts,
                horizon,
            };
        }
        Error::StorageCorrupted {
            file: format!("table {}", self.def.name),
            offset: 0,
            reason: format!(
                "key {} names row {seq}, which has no row at {ts}",
                key.display(&self.def)
            ),
        }
    }

    fn missing_row_seq(&self, ts: Timestamp, seq: u64) -> Error {
        let horizon = Timestamp::new(self.lower.load(Ordering::Acquire));
        if ts < horizon {
            return Error::SnapshotTooOld {
                requested: ts,
                horizon,
            };
        }
        Error::StorageCorrupted {
            file: format!("table {}", self.def.name),
            offset: 0,
            reason: format!("index tree names row {seq}, which has no row at {ts}"),
        }
    }
}

impl TableReader for LsmAuthority {
    fn estimate(&self, req: crate::table::EstimateRequest<'_>) -> Option<u64> {
        match req {
            crate::table::EstimateRequest::RunRows => {
                let root = self.load();
                let levels = root.version.get(Tree::Rows)?;
                Some(levels.runs().map(|(_, r)| r.props().distinct_keys).sum())
            }
            crate::table::EstimateRequest::MemtableRows => Some(
                self.load()
                    .row_mems()
                    .iter()
                    .map(|m| match m {
                        rizzdb_lsm::Mem::Rows(d) => d.len() as u64,
                        _ => 0,
                    })
                    .sum(),
            ),
            crate::table::EstimateRequest::IndexEntries { index, range } => {
                if range.is_empty() {
                    return Some(0);
                }
                let root = self.load();
                let levels = root.version.get(Tree::Index(index))?;
                Some(levels.estimate_entries(
                    bound_key(range.lower.as_ref()),
                    bound_key(range.upper.as_ref()),
                ))
            }
        }
    }

    fn lower(&self) -> Timestamp {
        Timestamp::new(self.lower.load(Ordering::Acquire))
    }

    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        assert_outside_commit_section();
        let root = self.load();
        Self::row_in(&root, id.sequence, ts)
    }

    fn index_get(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        prefix: &Key,
        slots: Option<&[usize]>,
    ) -> Result<Option<(RowId, Row)>> {
        assert_outside_commit_section();
        let is_pk = self.def.primary_key_index == Some(index);
        let key_bytes = prefix.as_bytes();
        // A RowCache hit returns the Arc-backed Row in O(1) with zero decoding.
        if is_pk && let Some(hit) = self.row_cache.get(key_bytes, ts) {
            return Ok(Some(hit));
        }
        let wgen = if is_pk {
            self.write_gen.load(Ordering::Acquire)
        } else {
            0
        };
        // One root for both trees.
        let root = self.load();
        let Some(seq) = Self::index_owner_in(&root, index, key_bytes, ts)? else {
            return Ok(None);
        };
        match slots {
            None => {
                let will_cache = is_pk && self.row_cache.enabled() && (wgen & 1) == 0;
                let applied = if will_cache {
                    Timestamp::new(self.applied.load(Ordering::Acquire))
                } else {
                    Timestamp::ZERO
                };
                if will_cache && ts >= applied {
                    match Self::row_in_versioned(&root, seq, ts)? {
                        Some((commit_ts, row)) => {
                            let rid = row_id(seq);
                            {
                                let _pause = rizzdb_core::QueryAllocScope::pause();
                                self.row_cache.insert_if_clean(
                                    key_bytes,
                                    applied,
                                    commit_ts,
                                    rid,
                                    row.clone(),
                                    &self.write_gen,
                                    wgen,
                                );
                            }
                            Ok(Some((rid, row)))
                        }
                        None => Err(self.missing_row(ts, prefix, seq)),
                    }
                } else {
                    match Self::row_in(&root, seq, ts)? {
                        Some(row) => Ok(Some((row_id(seq), row))),
                        None => Err(self.missing_row(ts, prefix, seq)),
                    }
                }
            }
            Some(slots) => {
                // When RowCache is enabled and this is a current-snapshot read on a row-primary
                // table (or a full-row read on a column-primary table), load the full row once so
                // subsequent reads hit the O(1) RowCache. For partial projections on a
                // column-primary table, read only the requested column chunks instead of every
                // column.
                let fills_row_cache = is_pk
                    && (self.def.storage != rizzdb_core::TableStorage::Column
                        || self
                            .def
                            .live_columns()
                            .all(|(c, _)| slots.contains(&c.index())));
                if fills_row_cache && self.row_cache.enabled() && (wgen & 1) == 0 {
                    let applied = Timestamp::new(self.applied.load(Ordering::Acquire));
                    if ts >= applied {
                        return match Self::row_in_versioned(&root, seq, ts)? {
                            Some((commit_ts, row)) => {
                                let rid = row_id(seq);
                                {
                                    let _pause = rizzdb_core::QueryAllocScope::pause();
                                    self.row_cache.insert_if_clean(
                                        key_bytes,
                                        applied,
                                        commit_ts,
                                        rid,
                                        row.clone(),
                                        &self.write_gen,
                                        wgen,
                                    );
                                }
                                Ok(Some((rid, row)))
                            }
                            None => Err(self.missing_row(ts, prefix, seq)),
                        };
                    }
                }
                match Self::row_in_projected(&root, seq, ts, slots)? {
                    Some(row) => Ok(Some((row_id(seq), row))),
                    None => Err(self.missing_row(ts, prefix, seq)),
                }
            }
        }
    }

    fn index_probes(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        prefixes: &[Key],
        out: &mut [Option<RowId>],
    ) -> Result<()> {
        assert_outside_commit_section();
        debug_assert_eq!(out.len(), prefixes.len());
        let is_pk = self.def.primary_key_index == Some(index);
        if prefixes.is_empty() {
            let root = self.load();
            if root.version.get(Tree::Index(index)).is_none() {
                return Err(Error::UnknownIndex { index });
            }
            return Ok(());
        }
        if prefixes.len() == 1 {
            let key_bytes = prefixes[0].as_bytes();
            if is_pk && let Some((id, _)) = self.row_cache.get(key_bytes, ts) {
                out[0] = Some(id);
                return Ok(());
            }
            let root = self.load();
            out[0] = Self::index_owner_in(&root, index, key_bytes, ts)?.map(row_id);
            return Ok(());
        }
        out.fill(None);
        let mut misses = Vec::with_capacity(prefixes.len());
        if is_pk {
            for (i, key) in prefixes.iter().enumerate() {
                if let Some((id, _)) = self.row_cache.get(key.as_bytes(), ts) {
                    out[i] = Some(id);
                } else {
                    misses.push(i);
                }
            }
        } else {
            misses.extend(0..prefixes.len());
        }
        if misses.is_empty() {
            return Ok(());
        }
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if misses.len() == 1 {
            let idx = misses[0];
            out[idx] =
                Self::index_owner_in(&root, index, prefixes[idx].as_bytes(), ts)?.map(row_id);
            return Ok(());
        }
        misses.sort_unstable_by(|&a, &b| prefixes[a].as_bytes().cmp(prefixes[b].as_bytes()));
        let mut unique: Vec<&[u8]> = Vec::with_capacity(misses.len());
        let mut group_of: Vec<usize> = Vec::with_capacity(misses.len());
        for &m in &misses {
            let kb = prefixes[m].as_bytes();
            if unique.last().copied() != Some(kb) {
                unique.push(kb);
            }
            group_of.push(unique.len() - 1);
        }
        let mut found = Vec::new();
        if root.frozen.is_empty() {
            if let Some(log) = root.mem.log(tree) {
                let mem = [rizzdb_lsm::Mem::Keys(log)];
                multi_prefix_probe(&mem, levels, &unique, ts, &mut found)?;
            } else {
                multi_prefix_probe(&[], levels, &unique, ts, &mut found)?;
            }
        } else {
            multi_prefix_probe(&root.log_mems(tree), levels, &unique, ts, &mut found)?;
        }
        for (m, u) in misses.into_iter().zip(group_of) {
            if let Some(seq) = found[u] {
                out[m] = Some(row_id(seq));
            }
        }
        Ok(())
    }

    /// One root; at most `max` keys of the merged index tree walked from `resume` (or the range's
    /// start/end) in `dir` order, the visible ones kept.
    fn index_entries(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
        resume: Option<&Key>,
        dir: crate::table::ScanDir,
        max: usize,
    ) -> Result<crate::table::IndexChunk> {
        assert_outside_commit_section();
        let mut chunk = crate::table::IndexChunk::default();
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(chunk);
        }
        let limit = max.max(1);
        match dir {
            crate::table::ScanDir::Forward => {
                let from = match resume {
                    Some(key) => Bound::Excluded(key.as_bytes()),
                    None => bound_key(range.lower.as_ref()),
                };
                let upper = bound_key(range.upper.as_ref());
                let mut cursor =
                    MergeCursor::with_bounds(&root.log_mems(tree), levels, from, upper)?;
                let mut key_buf = Vec::new();
                let mut last_key_buf = Vec::new();
                let mut walked = 0;
                while let Some(version) = cursor.next_key_into(ts, &mut key_buf)? {
                    if !in_upper_bound(&range.upper, &key_buf) {
                        break; // past the upper bound (the walk starts inside the range)
                    }
                    walked += 1;
                    if let Some((_, Some(RunValue::Owner(seq)))) = version {
                        chunk.entries.push((Key::from_bytes(&key_buf), row_id(seq)));
                    }
                    std::mem::swap(&mut last_key_buf, &mut key_buf);
                    if walked == limit {
                        chunk.more = true;
                        break;
                    }
                }
                if walked > 0 {
                    chunk.last = Some(Key::from_bytes(&last_key_buf));
                }
            }
            crate::table::ScanDir::Reverse => {
                let lower = bound_key(range.lower.as_ref());
                let upper = match resume {
                    Some(key) => Bound::Excluded(key.as_bytes()),
                    None => bound_key(range.upper.as_ref()),
                };
                let mut cursor = RevMergeCursor::new(&root.log_mems(tree), levels, lower, upper)?;
                let mut key_buf = Vec::new();
                let mut last_key_buf = Vec::new();
                let mut walked = 0;
                while let Some(version) = cursor.prev_key_into(ts, &mut key_buf)? {
                    if !in_lower_bound(&range.lower, &key_buf) {
                        break; // below the lower bound (the walk starts inside the range)
                    }
                    walked += 1;
                    if let Some((_, Some(RunValue::Owner(seq)))) = version {
                        chunk.entries.push((Key::from_bytes(&key_buf), row_id(seq)));
                    }
                    std::mem::swap(&mut last_key_buf, &mut key_buf);
                    if walked == limit {
                        chunk.more = true;
                        break;
                    }
                }
                if walked > 0 {
                    chunk.last = Some(Key::from_bytes(&last_key_buf));
                }
            }
        }
        Ok(chunk)
    }

    /// Counts visible entries of ordered index `index` in `range` at `ts` in a single merged
    /// cursor pass without allocating `Key` or `RowId` vectors.
    fn index_entries_count(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &rizzdb_core::KeyRange,
        shadowed: Option<&rizzdb_core::FxSet<RowId>>,
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<u64> {
        assert_outside_commit_section();
        let root = self.load();
        let tree = Tree::Index(index);
        let levels = root
            .version
            .get(tree)
            .ok_or(Error::UnknownIndex { index })?;
        if range.is_empty() {
            return Ok(0);
        }
        let from = bound_key(range.lower.as_ref());
        let upper = bound_key(range.upper.as_ref());
        let mut cursor = MergeCursor::with_bounds(&root.log_mems(tree), levels, from, upper)?;
        let mut key_buf = Vec::new();
        let mut count = 0u64;
        let mut steps = 0u64;
        while let Some(version) = cursor.next_key_into(ts, &mut key_buf)? {
            if steps & 0x3ff == 0 {
                res.check_cancel()?;
            }
            steps = steps.wrapping_add(1);
            if !in_upper_bound(&range.upper, &key_buf) {
                break;
            }
            if let Some((_, Some(RunValue::Owner(seq)))) = version
                && shadowed.is_none_or(|s| !s.contains(&row_id(seq)))
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// One root for the call and one batched point read of the row tree
    /// (`multi_point_read`; the table holds no lock, so no work bound splits it), projected
    /// for `Projection::Columns`.
    fn multi_get(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
        cache: crate::table::ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Fetched> {
        assert_outside_commit_section();
        // A real check: one pass, cheaper than sorting.
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "multi_get ids strictly ascending"
        );
        let slots = crate::chunked::projected_slots(projection)?;
        let root = self.load();
        let fill_cache = cache == crate::table::ReadCache::Fill;
        if let Projection::Columns { def, columns } = projection {
            return Self::columns_in(
                &root,
                ids,
                ts,
                def,
                columns,
                fill_cache,
                self.env.files.blob_reader(),
                res,
            );
        }
        let rows = Self::rows_in_with_cache(&root, ids, ts, slots.as_deref(), fill_cache)?;
        Ok(crate::chunked::shape(rows, projection, &[]))
    }

    fn multi_get_columns_with_json(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
        cache: crate::table::ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<rizzdb_core::Batch> {
        assert_outside_commit_section();
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "multi_get ids strictly ascending"
        );
        let _ = crate::chunked::projected_slots(Projection::Columns { def, columns })?;
        for jp in json_projs {
            if jp.column.index() >= def.columns.len() {
                return Err(Error::UnknownColumnName {
                    name: format!("#{}", jp.column.index()),
                });
            }
        }
        let root = self.load();
        Self::columns_in_with_json(
            &root,
            ids,
            ts,
            def,
            columns,
            json_projs,
            cache == crate::table::ReadCache::Fill,
            self.env.files.blob_reader(),
            res,
        )
    }

    /// `Projection::Columns` over the whole table uses the columnar merge over the memtables
    /// and runs of one root (`colscan`), for column-format runs and entries runs alike;
    /// `Projection::FilteredRows` over the whole table uses `LsmFilteredRowScan`; every
    /// other shape walks the row tree with one merge cursor of one root (`LsmRowScan`).
    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        req: crate::table::ScanRequest<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        assert_outside_commit_section();
        let has_extra = !req.text_filters.is_empty()
            || !req.json_filters.is_empty()
            || !req.json_projs.is_empty();
        match req.projection {
            Projection::FilteredRows { def } => {
                if has_extra {
                    return Err(Error::Unsupported {
                        message: "text/JSON filter pushdown on a whole-row scan".to_owned(),
                    });
                }
                if req.range != RowIdRange::all() {
                    return LsmRowScan::open(
                        self,
                        ts,
                        req.range,
                        req.projection,
                        req.filter,
                        req.resources.as_ref(),
                    );
                }
                LsmFilteredRowScan::open(self, ts, def, req.filter, req.resources.as_ref())
            }
            Projection::Rows => {
                if has_extra {
                    return Err(Error::Unsupported {
                        message: "a filtered read of whole rows (the filter needs a projection's \
                                  definition)"
                            .to_owned(),
                    });
                }
                LsmRowScan::open(
                    self,
                    ts,
                    req.range,
                    req.projection,
                    req.filter,
                    req.resources.as_ref(),
                )
            }
            Projection::Columns { def, columns } => {
                if req.range != RowIdRange::all() {
                    if has_extra {
                        return Err(Error::Unsupported {
                            message: "text/JSON filter pushdown on a row-id range scan".to_owned(),
                        });
                    }
                    return LsmRowScan::open(
                        self,
                        ts,
                        req.range,
                        req.projection,
                        req.filter,
                        req.resources.as_ref(),
                    );
                }
                let positions = crate::chunked::column_positions(def, columns, req.filter)?;
                crate::chunked::validate_text_filters(def, req.text_filters)?;
                crate::chunked::validate_json_pushdown(def, req.json_filters, req.json_projs)?;
                let counters = self.env.counters.clone();
                let sink = Box::new(move |s: colscan::ColumnScanStats| {
                    use std::sync::atomic::Ordering::Relaxed;
                    counters
                        .column_blocks_read
                        .fetch_add(s.blocks_read, Relaxed);
                    counters.column_bytes_read.fetch_add(s.bytes_read, Relaxed);
                    counters
                        .column_values_decoded
                        .fetch_add(s.values_decoded, Relaxed);
                    counters
                        .column_values_skipped
                        .fetch_add(s.values_skipped, Relaxed);
                    counters.scan.add(&s.scan);
                });
                let filter: Vec<(usize, ValueRange)> = req
                    .filter
                    .iter()
                    .map(|f| (f.column.index(), f.clone()))
                    .collect();
                let text_filters_vec: Vec<(usize, rizzdb_core::TextFilter)> = req
                    .text_filters
                    .iter()
                    .map(|f| (f.column.index(), f.clone()))
                    .collect();
                let json_filters_vec: Vec<(usize, rizzdb_core::JsonPathFilter)> = req
                    .json_filters
                    .iter()
                    .map(|f| (f.column.index(), f.clone()))
                    .collect();
                let json_projs_vec: Vec<(usize, rizzdb_core::JsonPathProj)> = req
                    .json_projs
                    .iter()
                    .map(|p| (p.column.index(), p.clone()))
                    .collect();
                let budgeted_blobs = req.resources.map(|r| {
                    std::sync::Arc::new(rizzdb_core::BudgetedBlobReader::new(
                        self.env.files.blob_reader(),
                        r,
                    ))
                });
                let scan_blobs: std::sync::Arc<dyn rizzdb_core::BlobReader> = match &budgeted_blobs
                {
                    Some(b) => {
                        std::sync::Arc::clone(b) as std::sync::Arc<dyn rizzdb_core::BlobReader>
                    }
                    None => self.env.files.blob_reader(),
                };
                #[cfg(feature = "testing")]
                if merge_all_forced()
                    && text_filters_vec.is_empty()
                    && json_filters_vec.is_empty()
                    && json_projs_vec.is_empty()
                {
                    // The merge-all oracle for the columnar scan (tests only).
                    return Ok(Box::new(ColumnRead {
                        scan: colscan::LsmColumnScan::merge_all(
                            LsmRoot::column_scan_input(self.load()).with_blobs(scan_blobs),
                            ts,
                            &self.schema().format,
                            def,
                            &positions,
                            filter,
                            sink,
                        )?,
                        budgeted_blobs,
                    }));
                }
                Ok(Box::new(ColumnRead {
                    scan: colscan::LsmColumnScan::new_with_json(
                        LsmRoot::column_scan_input(self.load()).with_blobs(scan_blobs),
                        ts,
                        &self.schema().format,
                        def,
                        &positions,
                        filter,
                        text_filters_vec,
                        json_filters_vec,
                        json_projs_vec,
                        sink,
                    )?,
                    budgeted_blobs,
                }))
            }
        }
    }

    fn scan_columns_owned(
        &self,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Box<dyn ChunkedRead + Send>> {
        assert_outside_commit_section();
        let positions = crate::chunked::column_positions(def, columns, &[])?;
        // A build's read: not counted among the queries' scans.
        let sink = Box::new(|_: colscan::ColumnScanStats| {});
        Ok(Box::new(ColumnRead {
            scan: colscan::LsmColumnScan::new(
                LsmRoot::column_scan_input(self.load()).with_blobs(self.env.files.blob_reader()),
                ts,
                &self.schema().format,
                def,
                &positions,
                Vec::new(),
                sink,
            )?,
            budgeted_blobs: None,
        }))
    }

    fn index_range<'a>(
        &'a self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &'a KeyRange,
        projection: Projection<'a>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        let cursor = crate::chunked::index_range(self, ts, index, range, projection, res)?;
        if self.load().version.get(Tree::Index(index)).is_none() {
            return Err(Error::UnknownIndex { index });
        }
        Ok(cursor)
    }
}

/// Walks at most `max ≥ 1` keys of `cursor` (the row tree) at `ts`, stopping after `until`;
/// `pending` holds a key read but not yet taken (the first key of the next chunk).
fn walk_rows(
    cursor: &mut MergeCursor,
    pending: &mut Option<rizzdb_lsm::KeyVersion>,
    ts: Timestamp,
    until: Option<RowId>,
    max: usize,
) -> Result<crate::chunked::RowsChunk> {
    let mut chunk = crate::chunked::RowsChunk::default();
    let mut bytes = crate::chunked::ChunkBytes::default();
    let mut visited = 0;
    loop {
        let kv = match pending.take() {
            Some(kv) => kv,
            None => match cursor.next_key(ts)? {
                Some(kv) => kv,
                None => return Ok(chunk), // the end of the tree: `more` stays false
            },
        };
        let seq =
            rizzdb_lsm::key::row_sequence(&kv.key).ok_or_else(|| Error::StorageCorrupted {
                file: "lsm-row-tree".to_owned(),
                offset: 0,
                reason: format!("row key length {} != 8", kv.key.len()),
            })?;
        if until.is_some_and(|u| seq > u.sequence) {
            return Ok(chunk);
        }
        if visited == max {
            *pending = Some(kv);
            chunk.more = true;
            return Ok(chunk);
        }
        visited += 1;
        chunk.last = Some(row_id(seq));
        if let Some((t, Some(RunValue::Row(row)))) = kv.version {
            let full = bytes.add(&row);
            chunk.rows.push((row_id(seq), t, row));
            if full {
                chunk.more = true;
                return Ok(chunk);
            }
        }
    }
}

/// One-pass whole-row scan over an LSM row tree reading blocks outside the cache and checking
/// pushed [`ValueRange`] predicates on projected slots before decoding non-matching rows.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct LsmFilteredRowScan<'a> {
    _root: rizzdb_sync::sync::Arc<LsmRoot>,
    blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    budgeted_blobs: Option<std::sync::Arc<rizzdb_core::BudgetedBlobReader>>,
    cursor: MergeCursor,
    ts: Timestamp,
    table_id: rizzdb_core::TableId,
    slots: Vec<usize>,
    checks: Vec<(usize, &'a ValueRange, &'a Value)>,
    vals_buf: Vec<Option<Value>>,
    key_buf: Vec<u8>,
    done: bool,
}

impl<'a> LsmFilteredRowScan<'a> {
    fn open(
        table: &LsmAuthority,
        ts: Timestamp,
        def: &'a TableDef,
        filter: &'a [ValueRange],
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        crate::chunked::check_read(Projection::FilteredRows { def }, filter)?;
        let mut slots = Vec::new();
        let mut checks = Vec::with_capacity(filter.len());
        let mut empty = false;
        for range in filter {
            if def.is_dropped(range.column) {
                empty = true;
                break;
            }
            let slot = range.column.index();
            let pos = match slots.iter().position(|&s| s == slot) {
                Some(p) => p,
                None => {
                    let p = slots.len();
                    slots.push(slot);
                    p
                }
            };
            checks.push((pos, range, def.default_of(range.column)));
        }
        let root = table.load();
        let cursor = MergeCursor::new_lazy(&root.row_mems(), root.version.rows())?;
        let vals_buf = Vec::with_capacity(slots.len());
        let budgeted_blobs = res.map(|r| {
            std::sync::Arc::new(rizzdb_core::BudgetedBlobReader::new(
                table.env.files.blob_reader(),
                r.clone(),
            ))
        });
        let blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader> = match &budgeted_blobs {
            Some(b) => std::sync::Arc::clone(b) as std::sync::Arc<dyn rizzdb_core::BlobReader>,
            None => table.env.files.blob_reader(),
        };
        Ok(Box::new(Self {
            _root: root,
            blob_reader,
            budgeted_blobs,
            cursor,
            ts,
            table_id: table.def.id,
            slots,
            checks,
            vals_buf,
            key_buf: Vec::with_capacity(8),
            done: empty,
        }))
    }
}

impl ChunkedRead for LsmFilteredRowScan<'_> {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        assert_outside_commit_section();
        let _release = ReleaseBlobBudget(self.budgeted_blobs.as_deref());
        if self.done {
            return Ok(crate::table::ReadChunk {
                fetched: Fetched::Rows(Vec::new()),
                examined_through: None,
                examined_key: None,
                more: false,
            });
        }
        let mut rows = Vec::new();
        let mut bytes = crate::chunked::ChunkBytes::default();
        let mut last = None;
        let mut visited = 0;
        let slots = &self.slots;
        let checks = &self.checks;
        let vals_buf = &mut self.vals_buf;
        let table_id = self.table_id;
        let blob_reader = self.blob_reader.as_ref();
        while visited < max {
            let next = self
                .cursor
                .next_key_filtered_row(self.ts, &mut self.key_buf, |e| {
                    if checks.is_empty() {
                        return Ok(true);
                    }
                    let is_put = e
                        .value_columns_into_with_blobs(slots, vals_buf, Some(blob_reader))
                        .map_err(|err| {
                            err.into_error(|reason| Error::StorageCorrupted {
                                file: format!("table {table_id}"),
                                offset: 0,
                                reason,
                            })
                        })?;
                    if !is_put {
                        return Ok(false);
                    }
                    for &(pos, range, default) in checks {
                        let v = vals_buf[pos].as_ref().unwrap_or(default);
                        if !range.matches(v) {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
            let Some(matched) = next else {
                self.done = true;
                return Ok(crate::table::ReadChunk {
                    fetched: Fetched::Rows(rows),
                    examined_through: last,
                    examined_key: None,
                    more: false,
                });
            };
            let seq = rizzdb_lsm::key::row_sequence(&self.key_buf).ok_or_else(|| {
                Error::StorageCorrupted {
                    file: format!("table {table_id}"),
                    offset: 0,
                    reason: format!("row key length {} != 8", self.key_buf.len()),
                }
            })?;
            visited += 1;
            last = Some(row_id(seq));
            if let Some((t, row)) = matched {
                let full = bytes.add(&row);
                rows.push((row_id(seq), t, row));
                if full {
                    break;
                }
            }
        }
        Ok(crate::table::ReadChunk {
            fetched: Fetched::Rows(rows),
            examined_through: last,
            examined_key: None,
            more: true,
        })
    }
}

/// A row-tree scan of an LSM table: one root and one merge
/// cursor for the read's life, so a stream keeps its position (and the root's runs) between
/// chunks instead of loading a root and seeking a new cursor per chunk.
struct LsmRowScan<'a> {
    _root: rizzdb_sync::sync::Arc<LsmRoot>,
    blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
    res: Option<rizzdb_core::ctx::SharedResources>,
    cursor: MergeCursor,
    /// The key read past the previous chunk's end.
    pending: Option<rizzdb_lsm::KeyVersion>,
    ts: Timestamp,
    until: Option<RowId>,
    projection: Projection<'a>,
    filter: &'a [ValueRange],
    done: bool,
}

impl<'a> LsmRowScan<'a> {
    fn open(
        table: &LsmAuthority,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        crate::chunked::check_read(projection, filter)?;
        let root = table.load();
        let from = range.after.map(|id| row_key(id.sequence));
        let bound = from
            .as_ref()
            .map_or(Bound::Unbounded, |k| Bound::Excluded(&k[..]));
        let cursor = MergeCursor::new(&root.row_mems(), root.version.rows(), bound)?;
        Ok(Box::new(LsmRowScan {
            _root: root,
            blob_reader: table.env.files.blob_reader(),
            res: res.cloned(),
            cursor,
            pending: None,
            ts,
            until: range.until,
            projection,
            filter,
            done: false,
        }))
    }
}

impl ChunkedRead for LsmRowScan<'_> {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        assert_outside_commit_section();
        if self.done {
            return Ok(crate::table::ReadChunk {
                fetched: crate::chunked::shape(Vec::new(), self.projection, &[]),
                examined_through: None,
                examined_key: None,
                more: false,
            });
        }
        let chunk = walk_rows(
            &mut self.cursor,
            &mut self.pending,
            self.ts,
            self.until,
            max,
        )?;
        self.done = !chunk.more;
        Ok(crate::table::ReadChunk {
            fetched: crate::chunked::shape_with_blobs(
                chunk.rows,
                self.projection,
                self.filter,
                Some(self.blob_reader.as_ref()),
                self.res.as_ref(),
            )?,
            examined_through: chunk.last,
            examined_key: None,
            more: chunk.more,
        })
    }
}

/// The hold primitives of the LSM table (batching the point reads of `key_chunk` and
/// `ids_chunk`): one root load each, no table lock.
impl crate::chunked::ChunkSource for LsmAuthority {
    #[cfg(feature = "testing")]
    fn row_chunk(
        &self,
        ts: Timestamp,
        range: RowIdRange,
        max: usize,
    ) -> Result<crate::chunked::RowsChunk> {
        assert_outside_commit_section();
        crate::chunked::check_chunk_max(max)?;
        let root = self.load();
        let from = range.after.map(|id| row_key(id.sequence));
        let bound = from
            .as_ref()
            .map_or(Bound::Unbounded, |k| Bound::Excluded(&k[..]));
        let mut cursor = MergeCursor::new(&root.row_mems(), root.version.rows(), bound)?;
        walk_rows(&mut cursor, &mut None, ts, range.until, max)
    }

    fn index_chunk(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        slots: Option<&[usize]>,
    ) -> Result<crate::chunked::KeysChunk> {
        assert_outside_commit_section();
        crate::chunked::check_chunk_max(max)?;
        // One root for both trees (review 13b-6).
        let root = self.load();
        let mut chunk = crate::chunked::KeysChunk::default();
        // Walk index entries into a reusable buffer (zero Box<[u8]> allocations per entry),
        // satisfy warm PK hits via a single shard-batched, scan-resistant RowCache::get_batch call
        // without touching row_tree, and batch-fetch only misses.
        let use_cache = self.def.primary_key_index == Some(index) && !self.row_cache.is_empty();
        let mut keys_arena: Vec<u8> = Vec::new();
        let mut key_specs: Vec<(usize, usize, u64)> = Vec::new();
        let mut miss_seqs: Vec<u64> = Vec::new();
        let mut ascending = true;
        let mut prev_seq: Option<u64> = None;
        let last_key = Self::walk_index_owners(&root, index, ts, range, after, max, |key, seq| {
            if use_cache && key.len() >= 8 {
                let prefix = &key[..key.len() - 8];
                let start = keys_arena.len();
                let len = prefix.len();
                keys_arena.extend_from_slice(prefix);
                key_specs.push((start, len, seq));
            } else {
                if let Some(p) = prev_seq
                    && seq <= p
                {
                    ascending = false;
                }
                prev_seq = Some(seq);
                miss_seqs.push(seq);
            }
        })?;
        if !use_cache {
            if !miss_seqs.is_empty() {
                if ascending {
                    let ids: Vec<RowId> = miss_seqs.iter().map(|s| row_id(*s)).collect();
                    let rows = Self::rows_in(&root, &ids, ts, slots)?;
                    if rows.len() == miss_seqs.len() {
                        chunk.rows = rows;
                    } else {
                        let missing_seq = miss_seqs
                            .iter()
                            .copied()
                            .find(|s| {
                                rows.binary_search_by_key(s, |(id, _, _)| id.sequence)
                                    .is_err()
                            })
                            .unwrap_or(miss_seqs[0]);
                        return Err(self.missing_row_seq(ts, missing_seq));
                    }
                } else {
                    let mut seqs = miss_seqs.clone();
                    seqs.sort_unstable();
                    seqs.dedup();
                    let ids: Vec<RowId> = seqs.iter().map(|s| row_id(*s)).collect();
                    let rows = Self::rows_in(&root, &ids, ts, slots)?;
                    let mut row_iter = rows.into_iter().peekable();
                    let mut slots_out: Vec<Option<(RowId, Timestamp, Row)>> =
                        Vec::with_capacity(ids.len());
                    for id in &ids {
                        if let Some(item) = row_iter.next_if(|(rid, _, _)| *rid == *id) {
                            slots_out.push(Some(item));
                        } else {
                            slots_out.push(None);
                        }
                    }
                    chunk.rows.reserve(miss_seqs.len());
                    for seq in miss_seqs {
                        match ids.binary_search_by_key(&seq, |id| id.sequence) {
                            Ok(i) => {
                                if let Some(item) = slots_out[i].take() {
                                    chunk.rows.push(item);
                                } else {
                                    return Err(self.missing_row_seq(ts, seq));
                                }
                            }
                            Err(_) => return Err(self.missing_row_seq(ts, seq)),
                        }
                    }
                }
            }
        } else if !key_specs.is_empty() {
            let mut cache_out: Vec<Option<(RowId, Timestamp, Row)>> = vec![None; key_specs.len()];
            let hits = self
                .row_cache
                .get_batch(&keys_arena, &key_specs, ts, &mut cache_out);
            if hits == key_specs.len() {
                // 100% RowCache hit path: zero row_tree lookups.
                chunk.rows.reserve(key_specs.len());
                for hit in cache_out.into_iter().flatten() {
                    chunk.rows.push(hit);
                }
            } else {
                for (i, &(_, _, seq)) in key_specs.iter().enumerate() {
                    if cache_out[i].is_none() {
                        if let Some(p) = prev_seq
                            && seq <= p
                        {
                            ascending = false;
                        }
                        prev_seq = Some(seq);
                        miss_seqs.push(seq);
                    }
                }
                let ids: Vec<RowId> = if ascending {
                    miss_seqs.iter().map(|s| row_id(*s)).collect()
                } else {
                    let mut seqs = miss_seqs.clone();
                    seqs.sort_unstable();
                    seqs.dedup();
                    seqs.into_iter().map(row_id).collect()
                };
                let rows = Self::rows_in(&root, &ids, ts, slots)?;
                let mut row_iter = rows.into_iter().peekable();
                let mut fetched: Vec<Option<(RowId, Timestamp, Row)>> =
                    Vec::with_capacity(ids.len());
                for id in &ids {
                    if let Some(item) = row_iter.next_if(|(rid, _, _)| *rid == *id) {
                        fetched.push(Some(item));
                    } else {
                        fetched.push(None);
                    }
                }
                chunk.rows.reserve(key_specs.len());
                let mut asc_cursor = 0;
                for (i, hit) in cache_out.into_iter().enumerate() {
                    if let Some(row) = hit {
                        chunk.rows.push(row);
                    } else {
                        let seq = key_specs[i].2;
                        let idx = if ascending {
                            let pos = asc_cursor;
                            asc_cursor += 1;
                            Some(pos)
                        } else {
                            ids.binary_search_by_key(&seq, |id| id.sequence).ok()
                        };
                        match idx.and_then(|j| fetched.get_mut(j).and_then(Option::take)) {
                            Some(row) => chunk.rows.push(row),
                            None => return Err(self.missing_row_seq(ts, seq)),
                        }
                    }
                }
            }
        }
        chunk.resume = self.resume_index_key(index, last_key)?;
        Ok(chunk)
    }

    fn index_chunk_columns(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        def: &TableDef,
        columns: &[ColumnId],
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Option<(rizzdb_core::Batch, Option<Key>)>> {
        assert_outside_commit_section();
        crate::chunked::check_chunk_max(max)?;
        let root = self.load();
        let mut seqs: Vec<u64> = Vec::new();
        // The PK prefixes, for the row cache (as `index_chunk` reads it), when it holds rows.
        let cached_rows = self.row_cache.len();
        let use_cache =
            self.def.primary_key_index == Some(index) && !columns.is_empty() && cached_rows > 0;
        let mut keys_arena: Vec<u8> = Vec::new();
        let mut key_specs: Vec<(usize, usize, u64)> = Vec::new();
        let last_key = Self::walk_index_owners(&root, index, ts, range, after, max, |key, seq| {
            if use_cache && key.len() >= 8 {
                let prefix = &key[..key.len() - 8];
                key_specs.push((keys_arena.len(), prefix.len(), seq));
                keys_arena.extend_from_slice(prefix);
            }
            seqs.push(seq);
        })?;
        if columns.is_empty() {
            let batch = rizzdb_core::Batch {
                row_ids: seqs.into_iter().map(row_id).collect(),
                columns: Vec::new(),
            };
            return Ok(Some((batch, self.resume_index_key(index, last_key)?)));
        }
        let mut cached: Vec<Option<(RowId, Timestamp, Row)>> = vec![None; key_specs.len()];
        // Mostly hits: cached rows skip the row tree. Mostly misses: one columnar fetch of all
        // is cheaper than pushing the misses value by value among the hits. A cache holding
        // fewer rows than half the keys cannot make the hits, so it is not asked.
        if use_cache
            && key_specs.len() == seqs.len()
            && cached_rows.saturating_mul(2) >= seqs.len()
            && self
                .row_cache
                .get_batch(&keys_arena, &key_specs, ts, &mut cached)
                .saturating_mul(2)
                >= seqs.len()
        {
            let batch = self.columns_mixed(&root, ts, def, columns, &seqs, &cached, res)?;
            return Ok(Some((batch, self.resume_index_key(index, last_key)?)));
        }
        // The fetch is by ascending row id; the keys' owners need not ascend.
        let ascending = seqs.windows(2).all(|w| w[0] < w[1]);
        let ids: Vec<RowId> = if ascending {
            seqs.iter().map(|s| row_id(*s)).collect()
        } else {
            let mut sorted = seqs.clone();
            sorted.sort_unstable();
            sorted.dedup();
            sorted.into_iter().map(row_id).collect()
        };
        let Fetched::Columns(batch) = Self::columns_in(
            &root,
            &ids,
            ts,
            def,
            columns,
            true,
            self.env.files.blob_reader(),
            res,
        )?
        else {
            unreachable!("columns_in gives columns")
        };
        if batch.row_ids.len() != ids.len() {
            let missing = ids
                .iter()
                .find(|id| batch.row_ids.binary_search(id).is_err())
                .map_or(seqs[0], |id| id.sequence);
            return Err(self.missing_row_seq(ts, missing));
        }
        let batch = if ascending {
            batch
        } else {
            // Back into key order.
            let rows: Vec<usize> = seqs
                .iter()
                .map(|s| {
                    ids.binary_search_by_key(s, |id| id.sequence)
                        .expect("every owner was fetched")
                })
                .collect();
            rizzdb_core::Batch {
                row_ids: rows.iter().map(|i| batch.row_ids[*i]).collect(),
                columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
            }
        };
        Ok(Some((batch, self.resume_index_key(index, last_key)?)))
    }

    #[cfg(feature = "testing")]
    fn ids_chunk(&self, ts: Timestamp, ids: &[RowId]) -> Result<Vec<(RowId, Timestamp, Row)>> {
        assert_outside_commit_section();
        Self::rows_in(&self.load(), ids, ts, None)
    }

    #[cfg(feature = "testing")]
    fn batch(&self) -> usize {
        self.batch
    }

    fn blob_reader(&self) -> Option<std::sync::Arc<dyn rizzdb_core::BlobReader>> {
        Some(self.env.files.blob_reader())
    }
}

impl LsmAuthority {
    /// If this column-primary table's visible state at `ts` is held exclusively in non-overlapping,
    /// clean format-2 row groups (empty memtables, single non-overlapping level, every group clean
    /// with `max_ts <= ts`, `last_seq <= u32::MAX`, and containing every slot in `slots`), returns
    /// those runs in ascending row-sequence order so bulk index builders can read shredded
    /// subcolumns and dictionaries directly without reconstructing rows or JSON strings (`ADR-0049`).
    pub fn clean_column_runs_at(
        &self,
        ts: Timestamp,
        slots: &[usize],
    ) -> Option<Vec<std::sync::Arc<rizzdb_lsm::RunHandle>>> {
        let root = self.load();
        if root.mem.rows.version_count() > 0 || !root.frozen.is_empty() {
            return None;
        }
        let tree = root.version.tree(Tree::Rows);
        let mut active_level: Option<usize> = None;
        for lvl in 0..rizzdb_lsm::LEVELS {
            if !tree.level(lvl).is_empty() {
                if active_level.is_some() {
                    return None;
                }
                active_level = Some(lvl);
            }
        }
        let Some(lvl) = active_level else {
            return Some(Vec::new());
        };
        let runs = tree.level(lvl);
        // Level 0 runs can overlap; only accept a single run at L0.
        if lvl == 0 && runs.len() > 1 {
            return None;
        }
        for run in runs {
            if !run.is_grouped() || !run.blob_ids().is_empty() {
                return None;
            }
            let Ok(groups) = run.groups() else {
                return None;
            };
            for g in groups.as_slice() {
                if !g.clean
                    || g.continues
                    || g.continued
                    || g.max_ts > ts
                    || g.last_seq > u64::from(u32::MAX)
                    || slots.iter().any(|&s| s >= usize::from(g.slots))
                {
                    return None;
                }
            }
        }
        Some(runs.to_vec())
    }
}

/// Fills `out` with the `u32` document IDs (row sequences) of a clean format-2 group (`g.clean`
/// and `g.last_seq <= u32::MAX`), reading no sequences chunk when the group is dense.
pub fn clean_group_doc_ids(
    run: &rizzdb_lsm::RunHandle,
    g_idx: usize,
    g: &rizzdb_lsm::group::GroupMeta,
    out: &mut Vec<u32>,
) -> Result<()> {
    out.clear();
    let n = g.puts as usize;
    if n == 0 {
        return Ok(());
    }
    if g.last_seq.saturating_sub(g.first_seq) + 1 == u64::from(g.puts) {
        let start = g.first_seq as u32;
        let end = g.last_seq as u32;
        out.extend(start..=end);
        return Ok(());
    }
    let chunk = run.chunk_for_scan(g_idx, rizzdb_lsm::group::ChunkId::Sequences)?;
    let seqs = chunk
        .keys()
        .to_vec()
        .map_err(|reason| Error::StorageCorrupted {
            file: run.name().to_owned(),
            offset: 0,
            reason,
        })?;
    out.reserve(seqs.len());
    for s in seqs {
        out.push(s as u32);
    }
    Ok(())
}
