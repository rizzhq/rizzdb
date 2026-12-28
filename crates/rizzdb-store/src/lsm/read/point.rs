//! Internal point-read, multi-get, and index-owner helpers for [`LsmAuthority`].

use std::ops::Bound;

use rizzdb_core::{ColumnId, Error, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp, Value};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::{
    Levels, MergeCursor, RunValue, Tree, multi_point_read_projected_with_cache, prefix_probe,
};

use crate::table::Fetched;
#[cfg(all(test, not(loom)))]
use crate::table::Projection;
use rizzdb_sync::sync::Ordering;

use super::{LsmAuthority, LsmRoot, SchemaSnapshot, StorageView, bound_key, row_id, std_lock};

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
    pub(super) fn row_in(root: &LsmRoot, seq: u64, ts: Timestamp) -> Result<Option<Row>> {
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
    pub(super) fn row_in_versioned(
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

    pub(super) fn row_in_projected(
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
    pub(super) fn walk_index_owners(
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
    pub(super) fn resume_index_key(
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

    /// Estimated reservation cost of resolving slot `c` of `row` (matching
    /// [`crate::blobs::resolve_slot_cow_budgeted`]).
    fn slot_charge_est(row: &Row, def: &TableDef, c: ColumnId) -> usize {
        if row.has_blobs()
            && !def.is_dropped(c)
            && let Some((_, bref)) = row.blob_at(c.index())
        {
            std::mem::size_of::<Value>()
                .saturating_add(usize::try_from(bref.len).unwrap_or(usize::MAX))
        } else {
            rizzdb_core::query_memory::value_bytes(row.slot(def, c))
        }
    }

    /// The rows of `seqs` (key order) as `columns`: those the row cache gave (`cached`, per
    /// seq) from it, the rest fetched as columns, optionally enforcing `soft_cap` bytes so
    /// [`ChunkSource::index_chunk_columns`] can shrink multi-row chunks without latching statement
    /// failure.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn columns_mixed_capped(
        &self,
        root: &LsmRoot,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        seqs: &[u64],
        cached: &[Option<(RowId, Timestamp, Row)>],
        res: Option<&rizzdb_core::ctx::SharedResources>,
        soft_cap: Option<usize>,
        mut reads_ok_out: Option<&mut usize>,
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
            let b = Self::columns_in_with_json_capped(
                root,
                &ids,
                ts,
                def,
                columns,
                &[],
                true,
                self.env.files.blob_reader(),
                res,
                soft_cap,
                reads_ok_out.as_deref_mut(),
            )?;
            Some(b)
        };
        let fetched_bytes = fetched
            .as_ref()
            .map_or(0, rizzdb_core::query_memory::batch_bytes);
        let mut out: Vec<rizzdb_core::Column> = columns
            .iter()
            .map(|c| {
                rizzdb_core::Column::with_capacity(def.columns[c.index()].data_type, seqs.len())
            })
            .collect();
        let mut row_ids = Vec::with_capacity(seqs.len());
        let blob_reader = self.env.files.blob_reader();
        let mut budget = rizzdb_core::ReadBudget::new(res.cloned().unwrap_or_default());
        let mut rows_ok = 0usize;
        for (seq, hit) in seqs.iter().zip(cached) {
            if let Some((id, _commit_ts, row)) = hit {
                if let Some(cap) = soft_cap {
                    let row_est: usize = columns
                        .iter()
                        .map(|c| Self::slot_charge_est(row, def, *c))
                        .fold(0usize, usize::saturating_add);
                    let next = fetched_bytes
                        .saturating_add(budget.held())
                        .saturating_add(row_est);
                    if next > cap {
                        if let Some(out_ok) = reads_ok_out.as_deref_mut() {
                            *out_ok = rows_ok;
                        }
                        return Err(Error::MemoryBudgetExceeded {
                            used: next,
                            budget: cap,
                        });
                    }
                }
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
                rows_ok += 1;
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
            rows_ok += 1;
        }
        Ok(rizzdb_core::Batch {
            row_ids,
            columns: out,
        })
    }

    /// The visible rows at `ts` among `ids` (`RowId` order) in `root`, by one batched point
    /// read of the row tree; with `slots`, run values are decoded projected.
    pub(super) fn rows_in(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        slots: Option<&[usize]>,
    ) -> Result<Vec<(RowId, Timestamp, Row)>> {
        Self::rows_in_with_cache(root, ids, ts, slots, true)
    }

    pub(super) fn rows_in_with_cache(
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
    pub(super) fn columns_in(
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
    pub(super) fn columns_in_with_json(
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
        Self::columns_in_with_json_capped(
            root,
            ids,
            ts,
            def,
            columns,
            json_projs,
            fill_cache,
            blob_reader,
            res,
            None,
            None,
        )
    }

    /// Like [`Self::columns_in_with_json`], optionally enforcing a `soft_cap` byte ceiling across
    /// both gathered column blobs and non-gathered row blob resolution so chunked index scans can
    /// shrink multi-row chunks to fit remaining statement headroom.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn columns_in_with_json_capped(
        root: &LsmRoot,
        ids: &[RowId],
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
        fill_cache: bool,
        blob_reader: std::sync::Arc<dyn rizzdb_core::BlobReader>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
        soft_cap: Option<usize>,
        mut reads_ok_out: Option<&mut usize>,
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
        let budgeted_blobs = match soft_cap {
            Some(cap) => Some(rizzdb_core::BudgetedBlobReader::with_soft_cap(
                std::sync::Arc::clone(&blob_reader),
                res.cloned().unwrap_or_default(),
                cap,
            )),
            None => res.map(|r| {
                rizzdb_core::BudgetedBlobReader::new(std::sync::Arc::clone(&blob_reader), r.clone())
            }),
        };
        let fetch_res = rizzdb_lsm::multi_point_read_columns_with_json_blobs_cache(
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
        );
        if let Some(out_ok) = reads_ok_out.as_deref_mut()
            && let Some(bb) = &budgeted_blobs
        {
            *out_ok = bb.reads_ok();
        }
        let fetch = fetch_res?;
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
        let gathered_blob_bytes = budgeted_blobs.as_ref().map_or(0, |b| b.reserved_bytes());
        let mut rows_ok = 0usize;
        for (k, id) in ids.iter().enumerate() {
            if fetch.gathered[k] {
                row_ids.push(*id);
                from.get_or_insert(next);
                next += 1;
                rows_ok += 1;
                for &i in &dropped {
                    out[i].push(&Value::Null);
                }
                continue;
            }
            flush(&mut out, &mut from, next);
            if let Some((_, _, value)) = read.next_if(|(j, ..)| *j == k)
                && let Some(RunValue::Row(row)) = value
            {
                if let Some(cap) = soft_cap {
                    let row_est: usize = columns
                        .iter()
                        .map(|c| Self::slot_charge_est(row, def, *c))
                        .chain(
                            json_projs
                                .iter()
                                .map(|jp| Self::slot_charge_est(row, def, jp.column)),
                        )
                        .fold(0usize, usize::saturating_add);
                    let total_used = gathered_blob_bytes
                        .saturating_add(budget.held())
                        .saturating_add(row_est);
                    if total_used > cap {
                        if let Some(out_ok) = reads_ok_out.as_deref_mut() {
                            *out_ok = rows_ok;
                        }
                        return Err(Error::MemoryBudgetExceeded {
                            used: total_used,
                            budget: cap,
                        });
                    }
                }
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
                rows_ok += 1;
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
    pub(super) fn index_owner_in(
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
    pub(super) fn missing_row(&self, ts: Timestamp, key: &Key, seq: u64) -> Error {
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

    pub(super) fn missing_row_seq(&self, ts: Timestamp, seq: u64) -> Error {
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
