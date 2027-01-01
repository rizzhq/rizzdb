//! [`crate::chunked::ChunkSource`] implementation and clean column-run helpers for [`LsmAuthority`].

#[cfg(feature = "testing")]
use std::ops::Bound;

use rizzdb_core::{ColumnId, Error, Key, KeyRange, Result, Row, RowId, TableDef, Timestamp};
#[cfg(feature = "testing")]
use rizzdb_lsm::MergeCursor;
use rizzdb_lsm::Tree;
#[cfg(feature = "testing")]
use rizzdb_lsm::key::row_key;

use crate::authority::assert_outside_commit_section;
#[cfg(feature = "testing")]
use crate::table::RowIdRange;

#[cfg(feature = "testing")]
use super::scan::walk_rows;
use super::{LsmAuthority, row_id};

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
        walk_rows(
            &mut cursor,
            &mut None,
            ts,
            range.until,
            max,
            crate::chunked::CHUNK_BYTES,
        )
    }

    fn index_chunk(
        &self,
        ts: Timestamp,
        index: rizzdb_core::IndexId,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
        slots: Option<&[usize]>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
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
        let mut entry_key_spans: Vec<(usize, usize)> = Vec::new();
        let mut key_specs: Vec<(usize, usize, u64)> = Vec::new();
        let mut miss_seqs: Vec<u64> = Vec::new();
        let mut ascending = true;
        let mut prev_seq: Option<u64> = None;
        let mut last_key =
            Self::walk_index_owners(&root, index, ts, range, after, max, |key, seq| {
                let start = keys_arena.len();
                keys_arena.extend_from_slice(key);
                entry_key_spans.push((start, key.len()));
                if use_cache && key.len() >= 8 {
                    key_specs.push((start, key.len() - 8, seq));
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
        // Cap materialized row + projected out-of-row blob size to remaining statement headroom
        // before downstream `shape_with_blobs` resolves `.blb` payloads, keeping at least 1 row.
        if chunk.rows.len() > 1 && chunk.rows.len() == entry_key_spans.len() {
            let cap = crate::chunked::chunk_byte_cap(res);
            let mut held = crate::chunked::row_projected_bytes(&chunk.rows[0].2, slots);
            for i in 1..chunk.rows.len() {
                let row_bytes = crate::chunked::row_projected_bytes(&chunk.rows[i].2, slots);
                if held.saturating_add(row_bytes) > cap {
                    chunk.rows.truncate(i);
                    let (start, len) = entry_key_spans[i - 1];
                    last_key = Some(keys_arena[start..start + len].to_vec());
                    break;
                }
                held = held.saturating_add(row_bytes);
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
        let mut entry_key_spans: Vec<(usize, usize)> = Vec::new();
        let mut key_specs: Vec<(usize, usize, u64)> = Vec::new();
        let last_key = Self::walk_index_owners(&root, index, ts, range, after, max, |key, seq| {
            let start = keys_arena.len();
            keys_arena.extend_from_slice(key);
            entry_key_spans.push((start, key.len()));
            if use_cache && key.len() >= 8 {
                key_specs.push((start, key.len() - 8, seq));
            }
            seqs.push(seq);
        })?;
        if columns.is_empty() || seqs.is_empty() {
            let batch = rizzdb_core::Batch {
                row_ids: seqs.into_iter().map(row_id).collect(),
                columns: columns
                    .iter()
                    .map(|c| rizzdb_core::Column::empty(def.columns[c.index()].data_type))
                    .collect(),
            };
            return Ok(Some((batch, self.resume_index_key(index, last_key)?)));
        }
        let mut cached: Vec<Option<(RowId, Timestamp, Row)>> = vec![None; key_specs.len()];
        // Mostly hits: cached rows skip the row tree. Mostly misses: one columnar fetch of all
        // is cheaper than pushing the misses value by value among the hits. A cache holding
        // fewer rows than half the keys cannot make the hits, so it is not asked.
        let use_mixed = use_cache
            && key_specs.len() == seqs.len()
            && cached_rows.saturating_mul(2) >= seqs.len()
            && self
                .row_cache
                .get_batch(&keys_arena, &key_specs, ts, &mut cached)
                .saturating_mul(2)
                >= seqs.len();

        let cap = crate::chunked::chunk_byte_cap(res);
        let total = seqs.len();
        let mut k = total;
        loop {
            let speculative = k > 1;
            let soft_cap = speculative.then_some(cap);
            let _spec_guard = if speculative {
                res.filter(|r| r.is_some())
                    .map(|r| rizzdb_core::ctx::SpeculativeGuard::new(r.get()))
            } else {
                None
            };
            let mut reads_ok = 0usize;
            let seqs_k = &seqs[..k];
            let attempt: Result<rizzdb_core::Batch> = if use_mixed {
                self.columns_mixed_capped(
                    &root,
                    ts,
                    def,
                    columns,
                    seqs_k,
                    &cached[..k],
                    res,
                    soft_cap,
                    Some(&mut reads_ok),
                )
            } else {
                // The fetch is by ascending row id; the keys' owners need not ascend.
                let ascending = seqs_k.windows(2).all(|w| w[0] < w[1]);
                let ids: Vec<RowId> = if ascending {
                    seqs_k.iter().map(|s| row_id(*s)).collect()
                } else {
                    let mut sorted = seqs_k.to_vec();
                    sorted.sort_unstable();
                    sorted.dedup();
                    sorted.into_iter().map(row_id).collect()
                };
                Self::columns_in_with_json_capped(
                    &root,
                    &ids,
                    ts,
                    def,
                    columns,
                    &[],
                    true,
                    self.env.files.blob_reader(),
                    res,
                    soft_cap,
                    Some(&mut reads_ok),
                )
                .and_then(|batch| {
                    if batch.row_ids.len() != ids.len() {
                        let missing = ids
                            .iter()
                            .find(|id| batch.row_ids.binary_search(id).is_err())
                            .map_or(seqs_k[0], |id| id.sequence);
                        return Err(self.missing_row_seq(ts, missing));
                    }
                    if ascending {
                        Ok(batch)
                    } else {
                        // Back into key order.
                        let rows: Vec<usize> = seqs_k
                            .iter()
                            .map(|s| {
                                ids.binary_search_by_key(s, |id| id.sequence)
                                    .expect("every owner was fetched")
                            })
                            .collect();
                        Ok(rizzdb_core::Batch {
                            row_ids: rows.iter().map(|i| batch.row_ids[*i]).collect(),
                            columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
                        })
                    }
                })
            };
            drop(_spec_guard);
            match attempt {
                Ok(mut batch) => {
                    let mut emitted = k;
                    if emitted > 1 {
                        let bbytes = rizzdb_core::query_memory::batch_bytes(&batch);
                        if bbytes > cap {
                            let target = ((emitted as u128).saturating_mul(cap as u128)
                                / (bbytes as u128).max(1))
                            .clamp(1, (emitted - 1) as u128)
                                as usize;
                            let keep: Vec<usize> = (0..target).collect();
                            batch = rizzdb_core::Batch {
                                row_ids: batch.row_ids[..target].to_vec(),
                                columns: batch.columns.iter().map(|c| c.gather(&keep)).collect(),
                            };
                            emitted = target;
                        }
                    }
                    let resume_raw = if emitted < total {
                        let (start, len) = entry_key_spans[emitted - 1];
                        Some(keys_arena[start..start + len].to_vec())
                    } else {
                        last_key
                    };
                    return Ok(Some((batch, self.resume_index_key(index, resume_raw)?)));
                }
                Err(Error::MemoryBudgetExceeded { .. }) if speculative => {
                    k = if reads_ok >= 1 && reads_ok < k {
                        reads_ok
                    } else {
                        (k / 2).max(1)
                    };
                }
                Err(e) => return Err(e),
            }
        }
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
    /// subcolumns and dictionaries directly without reconstructing rows or JSON strings (`docs/internals/indexes-and-segments.md`).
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
        .map_err(|reason| Error::storage_corrupted(run.name().to_owned(), 0, reason.to_string()))?;
    out.reserve(seqs.len());
    for s in seqs {
        out.push(s as u32);
    }
    Ok(())
}
