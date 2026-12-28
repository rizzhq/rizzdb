//! Batched point reads and columnar multi-point gather over memtables and LSM runs.

use std::sync::Arc;

use rizzdb_core::{Result, Timestamp};

use crate::bloom::key_hash;
use crate::key::row_key;
use crate::run::{RunHandle, RunValue};
use crate::version::{LEVELS, Levels};

use super::Mem;

/// The batched point read at `at` of `keys` (strictly ascending) over `mems` (newest first)
/// and `levels`: `out` gets one entry per key, as [`super::point_read`] of that key would return it.
/// One pass over the sources, newest first; each source is asked only for the keys not yet
/// resolved; a run touches each block it needs once ([`Levels::get_sorted`]).
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
#[allow(clippy::type_complexity)]
pub fn multi_point_read(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    multi_point_read_projected(mems, levels, keys, at, None, out)
}

/// [`multi_point_read`] decoding run values of the row tree projected to `slots`
/// ([`crate::Block::value_columns`]): a found row holds the requested slots as
/// [`crate::run::sparse_row`] packs them (memtable rows are whole). `None`: whole values.
///
/// With `slots`, a row found in a clean format-2 group with `max_ts ≤ at` reports the group's
/// `max_ts` as its timestamp (no timestamps chunk is read): an upper bound, not the version's
/// own. A projected read (`Projection::Columns`) drops it.
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
#[allow(clippy::type_complexity)]
pub fn multi_point_read_projected(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    slots: Option<&[usize]>,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    multi_point_read_projected_with_cache(mems, levels, keys, at, slots, true, out)
}

/// Like [`multi_point_read_projected`], skipping `BlockCache` insertion on misses when
/// `fill_cache` is `false` (still reading warm cached blocks).
///
/// # Errors
///
/// A block's `StorageCorrupted` or `Io`.
#[allow(clippy::type_complexity)]
pub fn multi_point_read_projected_with_cache(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    slots: Option<&[usize]>,
    fill_cache: bool,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    multi_point_read_projected_with_cache_blobs(
        mems, levels, keys, at, slots, fill_cache, None, out,
    )
}

/// Like [`multi_point_read_projected_with_cache`], resolving projected out-of-row `.blb` values
/// through `blobs_override` when provided (`ADR-0089`).
///
/// # Errors
///
/// A block's `StorageCorrupted`, `Io`, `MemoryBudgetExceeded`, or `QueryCancelled`.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
pub fn multi_point_read_projected_with_cache_blobs(
    mems: &[Mem<'_>],
    levels: &Levels,
    keys: &[&[u8]],
    at: Timestamp,
    slots: Option<&[usize]>,
    fill_cache: bool,
    blobs_override: Option<&dyn rizzdb_core::BlobReader>,
    out: &mut Vec<Option<(Timestamp, Option<RunValue>)>>,
) -> Result<()> {
    // Always assert ordering: one pass is cheaper than sorting, and a batched read of unsorted
    // keys would return wrong results silently.
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "multi_point_read keys strictly ascending"
    );
    out.clear();
    out.resize(keys.len(), None);
    for m in mems {
        debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
        if m.is_empty() {
            continue;
        }
        for (k, key) in keys.iter().enumerate() {
            if out[k].is_none() {
                out[k] = m.newest_at(key, at);
            }
        }
    }
    if out.iter().all(Option::is_some) {
        return Ok(());
    }
    let hashes: Vec<u64> = keys
        .iter()
        .map(|k| key_hash(levels.tree().filter_key(k)))
        .collect();
    levels.get_sorted_with_cache_blobs(keys, &hashes, at, slots, fill_cache, blobs_override, out)
}

/// The answer of [`multi_point_read_columns`].
#[derive(Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct ColumnFetch {
    /// Per key: whether its put was gathered into [`ColumnFetch::columns`].
    pub gathered: Vec<bool>,
    /// The other keys a memtable or the per-key path ([`multi_point_read_projected`]) found
    /// an entry of at `at`: the key's index, the entry's timestamp and value (`None`: a
    /// tombstone), in key order. A key neither gathered nor here has no entry at `at`.
    pub read: Vec<(usize, Timestamp, Option<RunValue>)>,
    /// One per requested slot: the gathered keys' values, in key order.
    pub columns: Vec<rizzdb_core::Column>,
}

/// Where a key's newest version at `at` lies, as far as the gather decides it.
enum Probe {
    /// At position `p` of group `g` of the run: dense (so clean), `max_ts ≤ at`, every
    /// requested slot within the group's.
    Gather(usize, u32),
    /// Not in this source: the next one decides.
    Absent,
    /// The per-key path decides.
    PerKey,
}

/// `k` against the row key of `s` (`row_key`, big-endian: an 8-byte key compares as its
/// number, without a byte comparison).
pub(super) fn cmp_row_key(k: &[u8], s: u64) -> std::cmp::Ordering {
    match <[u8; 8]>::try_from(k) {
        Ok(k) => u64::from_be_bytes(k).cmp(&s),
        Err(_) => k.cmp(&row_key(s)[..]),
    }
}

/// Probes `run` for sequence `s` from its group cursor `g` (advanced; the keys ascend), lazily
/// loading and reusing `dir_slot` once per touched run.
fn probe(
    run: &RunHandle,
    dir_slot: &mut Option<Arc<crate::run::GroupDir>>,
    g: &mut usize,
    s: u64,
    at: Timestamp,
    slots: &[usize],
    fill_cache: bool,
) -> Result<Probe> {
    if !run.is_grouped() {
        // A run without groups (entries-format): use the per-key path.
        return Ok(Probe::PerKey);
    }
    if cmp_row_key(&run.props().min_key, s).is_gt() || cmp_row_key(&run.props().max_key, s).is_lt()
    {
        return Ok(Probe::Absent);
    }
    let groups = match dir_slot {
        Some(dir) => dir,
        None => dir_slot.insert(run.load_dir_as(fill_cache)?),
    };
    while *g < groups.len() && groups[*g].last_seq < s {
        *g += 1;
    }
    // A sequence between two groups' ranges, or past the last, has no entry in the run.
    let Some(m) = groups.get(*g).filter(|m| m.first_seq <= s) else {
        return Ok(Probe::Absent);
    };
    // Dense implies clean (one put per sequence, no continuation).
    if m.dense() && m.max_ts <= at && slots.iter().all(|c| *c < usize::from(m.slots)) {
        let p = u32::try_from(s - m.first_seq).expect("a group's entries fit u32");
        Ok(Probe::Gather(*g, p))
    } else {
        Ok(Probe::PerKey)
    }
}

/// The newest put of each of `seqs` (row-tree sequences, strictly ascending) visible at `at`,
/// projected to `slots` (each of type `types[i]`), answered by one typed gather per touched
/// group where the newest version lies in a clean, dense group with `max_ts ≤ at` holding every
/// requested slot, and by [`multi_point_read_projected`] for every other key (a memtable entry,
/// a run without groups, an unclean or non-dense group, `max_ts > at`, a slot past the group's).
/// Sources are probed newest first (memtables, level 0's runs, then each deeper level's covering
/// run); a key whose sequence no group's range holds is absent from that source. Each gathered
/// value is checked as the per-key path checks it (`ValueChunk::gather`), each touched group's
/// slot chunk is read once (counted in `CacheStats::chunks_read`), and the gathered values are
/// counted in `CacheStats::column_values_decoded`. Debug builds check a gathered group's density
/// once (G15, as the per-key path does).
///
/// # Errors
///
/// A chunk's `StorageCorrupted` or `Io`.
///
/// # Panics
///
/// If `seqs` is not strictly ascending, or `types` and `slots` differ in length.
pub fn multi_point_read_columns(
    mems: &[Mem<'_>],
    levels: &Levels,
    seqs: &[u64],
    at: Timestamp,
    slots: &[usize],
    types: &[rizzdb_core::DataType],
) -> Result<ColumnFetch> {
    multi_point_read_columns_with_json(mems, levels, seqs, at, slots, types, &[])
}

/// Like [`multi_point_read_columns`], also gathering typed JSON path projections (`json_projs`,
/// each `(json_slot, proj)`) directly from shredded JSON subcolumns on clean, dense column groups
/// (`ValueChunk::gather_json_subcolumn`) without reconstructing full JSON documents.
///
/// Output `columns` holds `slots` followed by `json_projs` (each typed as `proj.target_type`).
/// Keys answered through memtables, entries-format runs, or per-key fallbacks are returned in
/// `read` with all regular and JSON source slots projected so the caller can resolve blobs and
/// evaluate `JsonPathProj::eval`.
///
/// # Errors
///
/// A chunk's `StorageCorrupted` or `Io`.
///
/// # Panics
///
/// If `seqs` is not strictly ascending, or `types` and `slots` differ in length.
pub fn multi_point_read_columns_with_json(
    mems: &[Mem<'_>],
    levels: &Levels,
    seqs: &[u64],
    at: Timestamp,
    slots: &[usize],
    types: &[rizzdb_core::DataType],
    json_projs: &[(usize, &rizzdb_core::JsonPathProj)],
) -> Result<ColumnFetch> {
    multi_point_read_columns_with_json_blobs(mems, levels, seqs, at, slots, types, json_projs, None)
}

/// Like [`multi_point_read_columns_with_json`], overriding the out-of-row [`rizzdb_core::BlobReader`]
/// for this call (so statement `ReadBudget` and cancellation apply prior to VFS reads without
/// mutating cached chunks; `ADR-0089`).
#[allow(clippy::too_many_arguments)]
pub fn multi_point_read_columns_with_json_blobs(
    mems: &[Mem<'_>],
    levels: &Levels,
    seqs: &[u64],
    at: Timestamp,
    slots: &[usize],
    types: &[rizzdb_core::DataType],
    json_projs: &[(usize, &rizzdb_core::JsonPathProj)],
    blobs: Option<&dyn rizzdb_core::BlobReader>,
) -> Result<ColumnFetch> {
    multi_point_read_columns_with_json_blobs_cache(
        mems, levels, seqs, at, slots, types, json_projs, true, blobs,
    )
}

/// Like [`multi_point_read_columns_with_json_blobs`], skipping `BlockCache` insertion on misses
/// when `fill_cache` is `false` (still reading warm cached blocks/chunks).
#[allow(clippy::too_many_arguments)]
pub fn multi_point_read_columns_with_json_blobs_cache(
    mems: &[Mem<'_>],
    levels: &Levels,
    seqs: &[u64],
    at: Timestamp,
    slots: &[usize],
    types: &[rizzdb_core::DataType],
    json_projs: &[(usize, &rizzdb_core::JsonPathProj)],
    fill_cache: bool,
    blobs: Option<&dyn rizzdb_core::BlobReader>,
) -> Result<ColumnFetch> {
    use crate::group::ChunkId;
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "multi_point_read_columns sequences strictly ascending"
    );
    assert_eq!(slots.len(), types.len(), "a type per slot");
    let mut unique_slots: Vec<usize> = Vec::with_capacity(slots.len() + json_projs.len());
    let mut slot_chunk_idx: Vec<usize> = Vec::with_capacity(slots.len());
    for &c in slots {
        let idx = unique_slots
            .iter()
            .position(|&u| u == c)
            .unwrap_or_else(|| {
                unique_slots.push(c);
                unique_slots.len() - 1
            });
        slot_chunk_idx.push(idx);
    }
    let mut proj_chunk_idx: Vec<usize> = Vec::with_capacity(json_projs.len());
    for &(c, _) in json_projs {
        let idx = unique_slots
            .iter()
            .position(|&u| u == c)
            .unwrap_or_else(|| {
                unique_slots.push(c);
                unique_slots.len() - 1
            });
        proj_chunk_idx.push(idx);
    }
    let all_types: Vec<rizzdb_core::DataType> = types
        .iter()
        .copied()
        .chain(json_projs.iter().map(|(_, jp)| jp.target_type))
        .collect();
    if !levels.runs().any(|(_, r)| r.is_grouped()) {
        let keys: Vec<[u8; 8]> = seqs.iter().map(|s| row_key(*s)).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        if !json_projs.is_empty() {
            // Entries runs (or memtables only) do not store shredded JSON subcolumns: fetch the
            // projected rows so the caller resolves blobs and evaluates `JsonPathProj::eval`.
            let mut found = Vec::with_capacity(seqs.len());
            multi_point_read_projected_with_cache_blobs(
                mems,
                levels,
                &refs,
                at,
                Some(&unique_slots),
                fill_cache,
                blobs,
                &mut found,
            )?;
            let read: Vec<_> = found
                .into_iter()
                .enumerate()
                .filter_map(|(k, f)| f.map(|(t, v)| (k, t, v)))
                .collect();
            let columns = all_types
                .iter()
                .map(|t| rizzdb_core::Column::empty(*t))
                .collect();
            return Ok(ColumnFetch {
                gathered: vec![false; seqs.len()],
                read,
                columns,
            });
        }
        // Entries runs (or memtables only): append projected columns directly from lazy row
        // bytes without materializing an intermediate `Row` per hit.
        let mut resolved = vec![false; seqs.len()];
        let mut is_gathered = vec![false; seqs.len()];
        let mut read = Vec::new();
        for m in mems {
            debug_assert!(m.matches_tree(levels.tree()), "sources of one tree");
            if m.is_empty() {
                continue;
            }
            for (k, key) in refs.iter().enumerate() {
                if !resolved[k]
                    && let Some((t, v)) = m.newest_at(key, at)
                {
                    resolved[k] = true;
                    read.push((k, t, v));
                }
            }
        }
        let mut columns: Vec<rizzdb_core::Column> = types
            .iter()
            .map(|t| rizzdb_core::Column::with_capacity(*t, seqs.len()))
            .collect();
        let mut gathered_keys = Vec::with_capacity(seqs.len());
        if !resolved.iter().all(|&r| r) {
            let mut wanted: Vec<(usize, usize)> =
                slots.iter().enumerate().map(|(c, &s)| (s, c)).collect();
            wanted.sort_unstable();
            let hashes: Vec<u64> = refs.iter().map(|k| key_hash(k)).collect();
            levels.get_sorted_entries_columns(
                &refs,
                &hashes,
                at,
                slots,
                &wanted,
                fill_cache,
                &mut resolved,
                &mut is_gathered,
                &mut gathered_keys,
                &mut columns,
                &mut read,
                blobs,
            )?;
        }
        if !gathered_keys.windows(2).all(|w| w[0] < w[1]) && !columns.is_empty() {
            let mut order: Vec<usize> = (0..gathered_keys.len()).collect();
            order.sort_unstable_by_key(|&pos| gathered_keys[pos]);
            let mut ordered: Vec<rizzdb_core::Column> = types
                .iter()
                .map(|t| rizzdb_core::Column::with_capacity(*t, order.len()))
                .collect();
            let mut i = 0;
            while i < order.len() {
                let start = order[i];
                let mut j = i + 1;
                while j < order.len() && order[j] == start + (j - i) {
                    j += 1;
                }
                let end = start + (j - i);
                for (dst, src) in ordered.iter_mut().zip(&columns) {
                    dst.append(src, start..end);
                }
                i = j;
            }
            columns = ordered;
        }
        read.sort_unstable_by_key(|(k, ..)| *k);
        return Ok(ColumnFetch {
            gathered: is_gathered,
            read,
            columns,
        });
    }
    let mems: Vec<&Mem<'_>> = mems.iter().filter(|m| !m.is_empty()).collect();
    let l0 = levels.level(0);
    let mut l0_groups = vec![0usize; l0.len()];
    let mut l0_dirs: Vec<Option<Arc<crate::run::GroupDir>>> = vec![None; l0.len()];
    // Per deeper level: the covering run's index, its group cursor, and its hoisted directory.
    let mut deep = [(0usize, 0usize); LEVELS];
    let mut deep_dirs: [Option<Arc<crate::run::GroupDir>>; LEVELS] = std::array::from_fn(|_| None);
    let mut is_gathered = vec![false; seqs.len()];
    // The entries found per key (memtables, then the per-key path), by key index.
    let mut found_at: Vec<(usize, Timestamp, Option<RunValue>)> = Vec::new();
    // The touched groups (run, group, the keys' positions), in first-touch order.
    let mut batches: Vec<(&Arc<RunHandle>, usize, Vec<u32>)> = Vec::new();
    // Per source (level 0's runs, then each deeper level), the batch of its current group:
    // group cursors only advance, so a group's batch is the last one its source opened.
    let mut l0_batch: Vec<Option<(usize, usize)>> = vec![None; l0.len()];
    let mut deep_batch: [Option<(usize, usize, usize)>; LEVELS] = [None; LEVELS];
    // Each gathered key's batch.
    let mut gathered: Vec<usize> = Vec::new();
    let mut per_key: Vec<usize> = Vec::new();
    for (k, &s) in seqs.iter().enumerate() {
        let key = row_key(s);
        if let Some(found) = mems.iter().find_map(|m| m.newest_at(&key, at)) {
            found_at.push((k, found.0, found.1));
            continue;
        }
        // The deciding run, its probe, and its source (`None`: level 0's run `r`; else the
        // deeper level and its run's index).
        let mut decided: Option<(&Arc<RunHandle>, Probe, usize, Option<usize>)> = None;
        for (r, run) in l0.iter().enumerate() {
            match probe(
                run,
                &mut l0_dirs[r],
                &mut l0_groups[r],
                s,
                at,
                &unique_slots,
                fill_cache,
            )? {
                Probe::Absent => {}
                other => {
                    decided = Some((run, other, r, None));
                    break;
                }
            }
        }
        if decided.is_none() {
            for (l, cursor) in deep.iter_mut().enumerate().skip(1) {
                let runs = levels.level(l);
                let (ri, gi) = cursor;
                let before = *ri;
                while *ri < runs.len() && cmp_row_key(&runs[*ri].props().max_key, s).is_lt() {
                    *ri += 1;
                }
                if *ri != before {
                    *gi = 0;
                    deep_dirs[l] = None;
                }
                let Some(run) = runs.get(*ri) else {
                    continue;
                };
                if cmp_row_key(&run.props().min_key, s).is_gt() {
                    continue;
                }
                match probe(run, &mut deep_dirs[l], gi, s, at, &unique_slots, fill_cache)? {
                    Probe::Absent => {}
                    other => {
                        decided = Some((run, other, l, Some(*ri)));
                        break;
                    }
                }
            }
        }
        match decided {
            None => {}
            Some((_, Probe::PerKey, ..)) => {
                per_key.push(k);
            }
            Some((run, Probe::Gather(g, p), src, ri)) => {
                let open = match ri {
                    None => l0_batch[src].filter(|(bg, _)| *bg == g).map(|(_, b)| b),
                    Some(ri) => deep_batch[src]
                        .filter(|(br, bg, _)| (*br, *bg) == (ri, g))
                        .map(|(.., b)| b),
                };
                let b = open.unwrap_or_else(|| {
                    batches.push((run, g, Vec::new()));
                    let b = batches.len() - 1;
                    match ri {
                        None => l0_batch[src] = Some((g, b)),
                        Some(ri) => deep_batch[src] = Some((ri, g, b)),
                    }
                    b
                });
                batches[b].2.push(p);
                gathered.push(b);
                is_gathered[k] = true;
            }
            Some((_, Probe::Absent, ..)) => unreachable!("absent sources are passed over"),
        }
    }
    // The per-key keys, in one batched point read.
    if !per_key.is_empty() {
        let keys: Vec<[u8; 8]> = per_key.iter().map(|k| row_key(seqs[*k])).collect();
        let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
        let all: Vec<Mem<'_>> = Vec::new();
        let mut found = Vec::new();
        // The memtables held none of these keys at `at` (probed above).
        multi_point_read_projected_with_cache_blobs(
            &all,
            levels,
            &refs,
            at,
            Some(&unique_slots),
            fill_cache,
            blobs,
            &mut found,
        )?;
        for (k, f) in per_key.into_iter().zip(found) {
            if let Some((t, v)) = f {
                found_at.push((k, t, v));
            }
        }
        found_at.sort_unstable_by_key(|(k, ..)| *k);
    }
    // One gather per touched group and slot. Batches are numbered in first-touch order, so
    // when no group's keys are interleaved with another's (`gathered` non-decreasing: the
    // usual case) each batch is gathered straight into the output, in key order; otherwise
    // each into its own columns, then appended stretch by stretch.
    let in_order = gathered.windows(2).all(|w| w[0] <= w[1]);
    let new_columns = |n: usize| -> Vec<rizzdb_core::Column> {
        all_types
            .iter()
            .map(|t| rizzdb_core::Column::with_capacity(*t, n))
            .collect()
    };
    let mut columns = new_columns(gathered.len());
    let mut parts: Vec<Vec<rizzdb_core::Column>> = Vec::new();
    let ids: Vec<ChunkId> = unique_slots
        .iter()
        .map(|&c| ChunkId::Slot(u16::try_from(c).expect("slots fit")))
        .collect();
    #[allow(clippy::too_many_arguments)]
    fn gather_group<'a>(
        run: &Arc<RunHandle>,
        g: usize,
        positions: &[u32],
        slots: &[usize],
        slot_chunk_idx: &[usize],
        json_projs: &[(usize, &rizzdb_core::JsonPathProj)],
        proj_chunk_idx: &[usize],
        outs: &mut [rizzdb_core::Column],
        blobs: Option<&dyn rizzdb_core::BlobReader>,
        get_vc: impl Fn(usize) -> &'a crate::encoding::ValueChunk,
    ) -> Result<()> {
        for (i, (&c, &ci)) in slots.iter().zip(slot_chunk_idx).enumerate() {
            get_vc(ci)
                .gather_with_blobs(positions, &mut outs[i], blobs)
                .map_err(|r| {
                    run.decode_err_block(g, r.map_corrupt(|m| format!("{m} (chunk Slot({c}))")))
                })?;
        }
        for (j, (&(c, jp), &ci)) in json_projs.iter().zip(proj_chunk_idx).enumerate() {
            get_vc(ci)
                .gather_json_subcolumn_with_blobs(
                    &jp.path,
                    jp.target_type,
                    positions,
                    &mut outs[slots.len() + j],
                    blobs,
                )
                .map_err(|r| {
                    run.decode_err_block(g, r.map_corrupt(|m| format!("{m} (chunk Slot({c}))")))
                })?;
        }
        Ok(())
    }
    let total_out_cols = slots.len() + json_projs.len();
    let use_parallel = batches.len() >= 2
        && !ids.is_empty()
        && batches
            .iter()
            .any(|(run, ..)| run.supports_parallel_reads());
    if use_parallel {
        type RunChunks<'a> = (&'a Arc<RunHandle>, Vec<(usize, ChunkId)>);
        for window in batches.chunks(crate::run::PARALLEL_PREFETCH_GROUPS) {
            let mut per_run: Vec<RunChunks<'_>> = Vec::new();
            for (run, g, _) in window {
                if !run.supports_parallel_reads() {
                    run.will_need(*g, &ids);
                    continue;
                }
                let entry = match per_run.iter_mut().find(|(r, _)| r.id() == run.id()) {
                    Some((_, items)) => items,
                    None => {
                        per_run.push((run, Vec::with_capacity(ids.len())));
                        &mut per_run.last_mut().expect("pushed above").1
                    }
                };
                for &c in &ids {
                    entry.push((*g, c));
                }
            }
            let prefetched =
                RunHandle::prefetch_runs_group_chunks_with_cache(&per_run, fill_cache)?;
            for (run, g, positions) in window {
                #[cfg(debug_assertions)]
                run.read_chunk_unaccounted(*g, ChunkId::Sequences)?;
                let mut part = if in_order {
                    Vec::new()
                } else {
                    new_columns(positions.len())
                };
                let outs = if in_order { &mut columns } else { &mut part };
                if let Some((_, map)) = prefetched.iter().find(|(id, _)| *id == run.id()) {
                    gather_group(
                        run,
                        *g,
                        positions,
                        slots,
                        &slot_chunk_idx,
                        json_projs,
                        &proj_chunk_idx,
                        outs,
                        blobs,
                        |ci| map[&(*g, ids[ci])].slot(),
                    )?;
                } else {
                    let chunks = run.chunks_with_cache(*g, &ids, fill_cache)?;
                    gather_group(
                        run,
                        *g,
                        positions,
                        slots,
                        &slot_chunk_idx,
                        json_projs,
                        &proj_chunk_idx,
                        outs,
                        blobs,
                        |ci| chunks[ci].slot(),
                    )?;
                }
                run.count_column_values((positions.len() * total_out_cols) as u64);
                if !in_order {
                    parts.push(part);
                }
            }
        }
    } else {
        // The touched groups' chunks hinted a few groups ahead of the gather (reads in flight
        // together on a latency-bound disk: `RunHandle::will_need`). Skip hints on handles
        // whose `read_many` already parallelizes the chunks directly.
        let hint = |b: Option<&(&Arc<RunHandle>, usize, Vec<u32>)>| {
            if let Some((run, g, _)) = b
                && !run.supports_parallel_reads()
            {
                run.will_need(*g, &ids);
            }
        };
        for b in batches.iter().take(crate::run::FETCH_HINT_AHEAD) {
            hint(Some(b));
        }
        for (i, (run, g, positions)) in batches.iter().enumerate() {
            hint(batches.get(i + crate::run::FETCH_HINT_AHEAD));
            #[cfg(debug_assertions)]
            run.read_chunk_unaccounted(*g, ChunkId::Sequences)?;
            let mut part = if in_order {
                Vec::new()
            } else {
                new_columns(positions.len())
            };
            let outs = if in_order { &mut columns } else { &mut part };
            let chunks = run.chunks_with_cache(*g, &ids, fill_cache)?;
            gather_group(
                run,
                *g,
                positions,
                slots,
                &slot_chunk_idx,
                json_projs,
                &proj_chunk_idx,
                outs,
                blobs,
                |ci| chunks[ci].slot(),
            )?;
            run.count_column_values((positions.len() * total_out_cols) as u64);
            if !in_order {
                parts.push(part);
            }
        }
    }
    if !in_order {
        // The gathered values in key order: a stretch of keys from one batch is one append.
        let mut next = vec![0usize; batches.len()];
        let mut i = 0;
        while i < gathered.len() {
            let b = gathered[i];
            let mut j = i + 1;
            while j < gathered.len() && gathered[j] == b {
                j += 1;
            }
            let from = next[b];
            let to = from + (j - i);
            for (out, part) in columns.iter_mut().zip(&parts[b]) {
                out.append(part, from..to);
            }
            next[b] = to;
            i = j;
        }
    }
    Ok(ColumnFetch {
        gathered: is_gathered,
        read: found_at,
        columns,
    })
}
