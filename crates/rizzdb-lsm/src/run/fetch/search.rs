//! Column-group binary/galloping search, row materialization, and sparse row helpers.

use std::sync::Arc;

use rizzdb_core::{Error, Result, Row, Timestamp, Value};

#[cfg(doc)]
use super::super::Block;
use super::super::{GroupDir, Index, RunHandle, RunValue};
#[cfg(debug_assertions)]
use super::ChunkMode;
use crate::group::{CheckedChunk, ChunkId, GroupMeta};

/// Groups the column gather of a fetch (`multi_point_read_columns`) hints ahead of the one it
/// reads ([`RunHandle::will_need`]); as deep as a scan's hints.
pub const FETCH_HINT_AHEAD: usize = 8;

/// How a fetch finds its keys' positions in a group that is not dense (test hook:
/// `galloping_and_linear_fetch_agree`).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchSearch {
    /// By the rule (`k_g < distinct / 16`: galloping, else linear).
    Auto,
    /// Always galloping in the sequences chunk.
    Gallop,
    /// Always one linear pass over the decoded sequences.
    Linear,
}

// The two test hooks below exist only with the `testing` feature; their call sites go through
// `fetch_search` and `count_row_materialized`, which without it return the rule and do nothing.
#[cfg(feature = "testing")]
thread_local! {
    static FETCH_SEARCH: std::cell::Cell<FetchSearch> = const {
        std::cell::Cell::new(FetchSearch::Auto)
    };
    static ROWS_MATERIALIZED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// **Test only:** forces this thread's fetches to one way of finding positions.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn set_fetch_search(mode: FetchSearch) {
    FETCH_SEARCH.with(|m| m.set(mode));
}

/// **Test only:** rows this thread materialized from decoded row groups (run cursors'
/// `EntryRef::value`; `compaction_copies_values_without_rows`).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn rows_materialized() -> u64 {
    ROWS_MATERIALIZED.with(std::cell::Cell::get)
}

/// This thread's way of finding positions: [`FetchSearch::Auto`] unless a test forced one.
#[inline]
fn fetch_search() -> FetchSearch {
    #[cfg(feature = "testing")]
    return FETCH_SEARCH.with(std::cell::Cell::get);
    #[cfg(not(feature = "testing"))]
    FetchSearch::Auto
}

/// Counts a row materialized from a decoded row group (a no-op without `testing`).
#[inline]
pub(in crate::run) fn count_row_materialized() {
    #[cfg(feature = "testing")]
    ROWS_MATERIALIZED.with(|n| n.set(n.get() + 1));
}

/// One group touched by a point read or a fetch: the chunks it has needed so far, read once
/// each and held while the group serves its keys, and the search position.
pub(super) struct Touched<'a> {
    run: &'a RunHandle,
    index: &'a Index,
    dir: &'a GroupDir,
    pub(super) g: usize,
    fill_cache: bool,
    /// Whether positions are found by one linear pass (`linear`) or by galloping.
    linear_wanted: bool,
    linear: Option<Vec<u64>>,
    seqs: Option<Arc<CheckedChunk>>,
    ts: Option<Arc<CheckedChunk>>,
    kinds: Option<Arc<CheckedChunk>>,
    slots: Vec<Option<Arc<CheckedChunk>>>,
    /// The previous key's position (galloping and the linear pass start there).
    from: usize,
    #[cfg(debug_assertions)]
    dense_checked: bool,
}

impl<'a> Touched<'a> {
    /// Group `g` of `run`, which is to serve about `k_g` keys.
    pub(super) fn new(
        run: &'a RunHandle,
        index: &'a Index,
        dir: &'a GroupDir,
        g: usize,
        k_g: usize,
        fill_cache: bool,
    ) -> Self {
        let m = &dir[g];
        let linear_wanted = match fetch_search() {
            FetchSearch::Auto => k_g >= (m.distinct as usize) / 16 && k_g > 1,
            FetchSearch::Gallop => false,
            FetchSearch::Linear => true,
        };
        Self {
            run,
            index,
            dir,
            g,
            fill_cache,
            linear_wanted,
            linear: None,
            seqs: None,
            ts: None,
            kinds: None,
            // alloc-bounded: O(schema) u16 column slot count
            slots: vec![None; usize::from(m.slots)],
            from: 0,
            #[cfg(debug_assertions)]
            dense_checked: false,
        }
    }

    fn meta(&self) -> &'a GroupMeta {
        &self.dir[self.g]
    }

    fn corrupt(&self, reason: impl std::fmt::Display) -> Error {
        self.run.corrupt_at(self.index.entry(self.g).offset, reason)
    }

    fn held(
        run: &RunHandle,
        index: &Index,
        dir: &GroupDir,
        g: usize,
        fill_cache: bool,
        cell: &mut Option<Arc<CheckedChunk>>,
        c: ChunkId,
    ) -> Result<Arc<CheckedChunk>> {
        if let Some(chunk) = cell {
            return Ok(chunk.clone());
        }
        let chunk = run.chunk_as_with_cache(g, c, true, fill_cache, index, dir)?;
        *cell = Some(chunk.clone());
        Ok(chunk)
    }

    fn seqs(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.seqs,
            ChunkId::Sequences,
        )
    }

    fn ts(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.ts,
            ChunkId::Timestamps,
        )
    }

    fn kinds(&mut self) -> Result<Arc<CheckedChunk>> {
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.kinds,
            ChunkId::Kinds,
        )
    }

    fn slot(&mut self, c: usize) -> Result<Arc<CheckedChunk>> {
        let id = ChunkId::Slot(u16::try_from(c).expect("slots fit"));
        Self::held(
            self.run,
            self.index,
            self.dir,
            self.g,
            self.fill_cache,
            &mut self.slots[c],
            id,
        )
    }

    /// The sequence at entry `i`.
    pub(super) fn seq_at(&mut self, i: usize) -> Result<u64> {
        let m = self.meta();
        if m.dense() {
            return Ok(m.first_seq + i as u64);
        }
        if let Some(v) = &self.linear {
            return Ok(v[i]);
        }
        let seqs = self.seqs()?;
        seqs.keys().get(i).map_err(|r| self.corrupt(r))
    }

    /// The first entry at or after the previous key's position whose sequence is `≥ s`.
    fn position(&mut self, s: u64) -> Result<usize> {
        if self.linear_wanted && self.linear.is_none() {
            let seqs = self.seqs()?;
            let k = seqs.keys();
            let v = (0..k.len())
                .map(|i| k.get(i))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|r| self.corrupt(r))?;
            self.linear = Some(v);
        }
        let from = self.from;
        if let Some(v) = &self.linear {
            let mut p = from;
            while p < v.len() && v[p] < s {
                p += 1;
            }
            return Ok(p);
        }
        let seqs = self.seqs()?;
        seqs.keys().gallop(from, s).map_err(|r| self.corrupt(r))
    }

    /// Debug builds (G15): a dense group's sequences are `first_seq + i`, checked once
    /// per touched group by an unaccounted read of its sequences chunk (G3 with `distinct =
    /// entries` and the ends implies it).
    #[cfg(debug_assertions)]
    fn check_dense(&mut self) -> Result<()> {
        if !self.dense_checked {
            self.run.read_chunk_with(
                self.g,
                ChunkId::Sequences,
                ChunkMode::Unaccounted,
                self.index,
                self.dir,
            )?;
            self.dense_checked = true;
        }
        Ok(())
    }

    /// The first entry of sequence `s` in this group, if it holds one: its computed position
    /// in a dense group, else found from the previous key's position.
    pub(super) fn locate(&mut self, s: u64) -> Result<Option<usize>> {
        let m = self.meta();
        if s < m.first_seq || s > m.last_seq {
            return Ok(None);
        }
        if m.dense() {
            #[cfg(debug_assertions)]
            self.check_dense()?;
            return Ok(Some(
                usize::try_from(s - m.first_seq).expect("within the group"),
            ));
        }
        let p = self.position(s)?;
        self.from = p;
        Ok((p < m.entries as usize && self.seq_at(p)? == s).then_some(p))
    }

    /// Entry `i`'s timestamp, from the timestamps chunk.
    pub(super) fn ts_at(&mut self, i: usize) -> Result<Timestamp> {
        let ts = self.ts()?;
        ts.keys()
            .get(i)
            .map(Timestamp::new)
            .map_err(|r| self.corrupt(r))
    }

    /// The entry of sequence `s` deciding a read at `at` in this group, with its timestamp:
    /// the first of `s`'s entries with `ts ≤ at`. A clean group with `max_ts ≤ at` reads no
    /// timestamps and no kinds; its timestamp is then `max_ts` unless `need_ts` asks for the
    /// entry's own and `min_ts < max_ts` (a projected read does not use it).
    pub(super) fn find(
        &mut self,
        s: u64,
        at: Timestamp,
        need_ts: bool,
    ) -> Result<Option<(usize, Timestamp)>> {
        let Some(p) = self.locate(s)? else {
            return Ok(None);
        };
        let m = self.meta();
        if m.clean {
            if m.max_ts <= at {
                let t = if need_ts && m.min_ts != m.max_ts {
                    self.ts_at(p)?
                } else {
                    m.max_ts
                };
                return Ok(Some((p, t)));
            }
            let t = self.ts_at(p)?;
            return Ok((t <= at).then_some((p, t)));
        }
        let n = m.entries as usize;
        let mut i = p;
        while i < n && self.seq_at(i)? == s {
            let t = self.ts_at(i)?;
            if t <= at {
                return Ok(Some((i, t)));
            }
            i += 1;
        }
        Ok(None)
    }

    /// Entry `i`'s value: `None` for a tombstone; else its row of the group's slots, or with
    /// `slots` those slots packed by [`sparse_row`] (a slot at or beyond the group's reads as
    /// absent: the default). Each value is decoded and checked as it is handed out
    /// (`ValueChunk::get`), and counted in `CacheStats::column_values_decoded`.
    pub(super) fn value(&mut self, i: usize, slots: Option<&[usize]>) -> Result<Option<RunValue>> {
        let m = self.meta();
        let j = if m.clean {
            i
        } else {
            let kinds = self.kinds()?;
            let k = kinds.kinds();
            if !k.is_put(i) {
                return Ok(None);
            }
            k.rank(i)
        };
        let width = usize::from(m.slots);
        // The held chunk read in place (no `Arc` clone per value): preserve out-of-row `BlobRef`s
        // without reading `.blb` files (`ADR-0089`) so `update_columns` patches and `RowCache`
        // avoid unnecessary blob I/O and resolve only at the public `Txn` read boundary.
        let get =
            |t: &mut Self,
             c: usize|
             -> Result<(Value, Option<(rizzdb_core::BlobKind, rizzdb_core::BlobRef)>)> {
                if t.slots[c].is_none() {
                    t.slot(c)?;
                }
                let chunk = t.slots[c].as_ref().expect("held above");
                let vc = chunk.slot();
                if let Some(b) = vc.blob_ref_at(j) {
                    return Ok((Value::Null, Some(b)));
                }
                let v = vc
                    .get(j)
                    .map_err(|r| t.corrupt(format!("{r} (slot {c})")))?;
                Ok((v, None))
            };
        // A group of a cluster holds each column's chunk in another place: the chunks this
        // row still needs are hinted together, so a latency-bound disk has them in flight
        // while they are read one after another (docs/internals/storage-and-wal.md, amendment of 2026-12-04).
        if !self.dir.group_is_contiguous(self.g) && self.slots.iter().any(Option::is_none) {
            let all: Vec<usize> = match slots {
                None => (0..width).collect(),
                Some(slots) => slots.iter().copied().filter(|c| *c < width).collect(),
            };
            let wanted: Vec<ChunkId> = all
                .into_iter()
                .filter(|c| self.slots[*c].is_none())
                .map(|c| ChunkId::Slot(u16::try_from(c).expect("slots fit")))
                .collect();
            if wanted.len() > 1 {
                self.run
                    .will_need_with(self.index, self.dir, self.g, &wanted);
            }
        }
        let (row, decoded) = match slots {
            None => {
                let mut values = Vec::with_capacity(width.min(4096));
                let mut blobs = Vec::new();
                for c in 0..width {
                    let (v, b) = get(self, c)?;
                    values.push(v);
                    if let Some((kind, bref)) = b {
                        blobs.push((u16::try_from(c).expect("slots fit"), kind, bref));
                    }
                }
                let row = if blobs.is_empty() {
                    Row::new(values)
                } else {
                    Row::with_blobs(values, blobs)
                };
                (row, width)
            }
            // The sparse row built in place (one allocation): as wide as the group's slots
            // allow up to the first slot past them, `sparse_row`'s rule.
            Some(slots) => {
                let row_width = slots
                    .iter()
                    .filter(|c| **c >= width)
                    .min()
                    .copied()
                    .unwrap_or_else(|| slots.iter().max().map_or(0, |m| m + 1));
                let mut row = vec![Value::Null; row_width];
                let mut blobs = Vec::new();
                let mut decoded = 0;
                for &c in slots {
                    if c < width {
                        let (v, b) = get(self, c)?;
                        if c < row_width {
                            row[c] = v;
                            if let Some((kind, bref)) = b {
                                blobs.push((u16::try_from(c).expect("slots fit"), kind, bref));
                            }
                        }
                        decoded += 1;
                    }
                }
                let row = if blobs.is_empty() {
                    Row::new(row)
                } else {
                    Row::with_blobs(row, blobs)
                };
                (row, decoded)
            }
        };
        if let Some(cache) = &self.run.cache {
            cache.count_column_values(decoded as u64);
        }
        Ok(Some(RunValue::Row(row)))
    }
}

/// A row holding the projected `values` of `slots` ([`Block::value_columns`]: `None` past the
/// stored row's width) such that [`Row::slot`](rizzdb_core::Row::slot) reads every requested
/// slot as it would on the whole row: the row is as wide as the stored one up to the first
/// slot past it (those read the default), and slots not requested hold `Null`.
pub fn sparse_row(slots: &[usize], values: Vec<Option<Value>>) -> Row {
    let width = slots
        .iter()
        .zip(&values)
        .filter(|(_, v)| v.is_none())
        .map(|(s, _)| *s)
        .min()
        .unwrap_or_else(|| slots.iter().max().map_or(0, |m| m + 1));
    let mut row = vec![Value::Null; width];
    for (s, v) in slots.iter().zip(values) {
        if let Some(v) = v
            && *s < width
        {
            row[*s] = v;
        }
    }
    Row::new(row)
}
