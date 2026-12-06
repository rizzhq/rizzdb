//! A decoded data block: the unit the block cache owns.

use std::cmp::Ordering;
use std::sync::Arc;

use rizzdb_core::{Column, Physical, Row, Timestamp, Value};
use rizzdb_log::codec::{Reader, append_walked_row_slots, skip_row};

use super::{RunValue, TRAILER_LEN, Tree, count_row_materialized, decode_value, get_bytes, u32_at};
use crate::colblock::ColumnSpec;
use crate::group::{CheckedChunk, CheckedGroup, GroupMeta};
use crate::key::{entry_cmp, row_key};

/// A decoded data block: what the block cache holds (rows decoded to `Row` once).
#[derive(Debug)]
pub struct Block {
    pub(super) keys: Box<[u8]>,
    pub(super) key_ends: Box<[u32]>,
    pub(super) ts: Box<[u64]>,
    pub(super) values: Values,
    pub(super) encoded_len: usize,
    /// Heap bytes of the block when decoded (the cache's charge at insert), see
    /// [`Block::charge`].
    pub(super) charge: u64,
    /// Heap bytes the lazy values decoded since (Phase 21 review of item 9: a lazy block is
    /// charged what it holds, so its charge grows with each first decode).
    pub(super) grown: std::sync::atomic::AtomicU64,
}

/// One lazily decoded put value of an entries-format block: the decode's result, kept.
type LazyCell = std::sync::OnceLock<std::result::Result<Option<RunValue>, String>>;

/// The values of a block: decoded at once (key-tree entries, 8-byte owners), decoded on
/// first access from the kept raw bytes (row-tree entries, Phase 21: the framing was walked
/// at decode, the value itself is checked when decoded), or materialized row by row from a
/// checked column block (Phase 15 decision 9: infallible after the whole-block check).
#[derive(Debug)]
pub(super) enum Values {
    Eager(Box<[Option<RunValue>]>),
    LazyEntries {
        raw: Box<[u8]>,
        /// Per entry, the put value's bytes in `raw` (`None`: a tombstone).
        ranges: Box<[Option<(u32, u32)>]>,
        cells: Box<[LazyCell]>,
        /// Counts the decodes ([`crate::cache::CacheStats::entry_values_decoded`]).
        decoded: Option<Arc<std::sync::atomic::AtomicU64>>,
    },
    Lazy {
        block: Box<CheckedGroup>,
        cells: Box<[std::sync::OnceLock<Option<RunValue>>]>,
    },
    /// Phase 25a item A5: a row group read by a row-read cursor through the chunk cache. Only
    /// the row keys are unpacked (8 bytes an entry, so the cursor's search and `key` work as
    /// for any block); the timestamps, kinds and slots are read in place from the cached
    /// checked chunks, and a row is built by the cursor when it is asked for
    /// ([`Block::build_row`]).
    Chunks {
        n: usize,
        ts: Arc<CheckedChunk>,
        kinds: Option<Arc<CheckedChunk>>,
        slots: Box<[Arc<CheckedChunk>]>,
    },
}

/// Heap bytes of an `Arc<str>` of `len` bytes (counts, then the bytes, padded to 8).
fn arc_str_bytes(len: usize) -> usize {
    (16 + len).next_multiple_of(8)
}

/// Heap bytes a decoded put value holds outside its slot: a row's `Arc<[Value]>` and the
/// `Arc<str>` of each text and JSON value.
fn value_heap_bytes(value: &RunValue) -> usize {
    match value {
        RunValue::Owner(_) => 0,
        RunValue::Row(row) => {
            16 + std::mem::size_of_val(row.values())
                + row
                    .values()
                    .iter()
                    .map(|v| match v.physical() {
                        Physical::Text(s) => arc_str_bytes(s.len()),
                        Physical::Json(j) => arc_str_bytes(j.as_str().len()),
                        Physical::Bytes(b) => arc_str_bytes(b.len()),
                        Physical::Null
                        | Physical::Bool(_)
                        | Physical::I64(_)
                        | Physical::F64(_) => 0,
                    })
                    .sum::<usize>()
        }
    }
}

/// The heap bytes every row of a checked group holds once materialized (13b's
/// `value_heap_bytes` per row: its `Arc<[Value]>`; text and JSON share the columns' `Arc<str>`).
fn materialized_heap(group: &CheckedGroup) -> usize {
    group.keys.puts.iter().filter(|p| **p).count()
        * (16 + std::mem::size_of::<Value>() * group.columns.len())
}

impl Block {
    /// Decodes a block of `tree` (trailer included): [`Block::decode_owned`] of a copy.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_owned`].
    pub fn decode(bytes: &[u8], tree: Tree) -> std::result::Result<Self, String> {
        Self::decode_owned(bytes.to_vec(), tree)
    }

    /// [`Block::decode_owned`] decoding every row-tree value at once (as key-tree values are),
    /// with every check, and charged in full: what a scan cursor loads, since it reads
    /// (almost) every value of its blocks (Phase 21 review of item 9). Point reads keep the
    /// lazy form.
    ///
    /// # Errors
    ///
    /// As [`Block::decode_owned`]; a value's own check (UTF-8, JSON) as well.
    pub fn decode_eager(bytes: Vec<u8>, tree: Tree) -> std::result::Result<Self, String> {
        Self::decode_mode(bytes, tree, true)
    }

    /// Decodes a block of `tree` (trailer included), keeping `bytes`: checks the CRC, the
    /// framing, the entry count, the entry order and the row-key lengths. Key-tree values are
    /// decoded at once; a row-tree value's framing is walked without allocating (type tags
    /// and lengths: no UTF-8 check, no JSON parse) and the value itself is decoded, with every
    /// check, on first access ([`Block::value`], Phase 21). Total on any input.
    ///
    /// # Errors
    ///
    /// The rule that failed.
    pub fn decode_owned(bytes: Vec<u8>, tree: Tree) -> std::result::Result<Self, String> {
        Self::decode_mode(bytes, tree, false)
    }

    fn decode_mode(bytes: Vec<u8>, tree: Tree, eager: bool) -> std::result::Result<Self, String> {
        let eager = eager || tree.is_key_form();
        if bytes.len() < TRAILER_LEN {
            return Err("block truncated".to_owned());
        }
        let body = bytes.len() - 4;
        if crate::sum::crc32c(&bytes[..body]) != u32_at(&bytes, body) {
            return Err("block CRC".to_owned());
        }
        let count = u32_at(&bytes, body - 4) as usize;
        let mut r = Reader::new(&bytes[..body - 4]);
        // Each entry takes at least 13 bytes, so the count bounds the allocations.
        if count == 0 || count.saturating_mul(13) > r.remaining() {
            return Err(format!("block entry count {count}"));
        }
        // A row key is 8 bytes; longer keys grow the buffer.
        let mut keys = Vec::with_capacity(count * 8);
        let mut key_ends = Vec::with_capacity(count);
        let mut ts = Vec::with_capacity(count);
        let mut values = Vec::with_capacity(if eager { count } else { 0 });
        let mut ranges = Vec::with_capacity(if eager { 0 } else { count });
        let mut prev: Option<(usize, Timestamp)> = None;
        let mut value_heap = 0;
        let base = bytes.as_ptr() as usize;
        for _ in 0..count {
            let key = get_bytes(&mut r)?;
            let t = Timestamp::new(r.u64()?);
            let value = match r.u8()? {
                0 => None,
                1 => Some(get_bytes(&mut r)?),
                k => return Err(format!("entry kind {k}")),
            };
            match eager {
                true => {
                    let v = value.map(|v| decode_value(tree, key, v)).transpose()?;
                    value_heap += v.as_ref().map_or(0, value_heap_bytes);
                    values.push(v);
                }
                false => {
                    let range = match value {
                        None => None,
                        Some(v) => {
                            if key.len() != 8 {
                                return Err(format!("row key of {} bytes", key.len()));
                            }
                            let mut vr = Reader::new(v);
                            let (_, heap) = skip_row(&mut vr)?;
                            vr.finish()?;
                            value_heap += heap;
                            let start = v.as_ptr() as usize - base;
                            let end = start + v.len();
                            Some((
                                u32::try_from(start).map_err(|_| "block too long")?,
                                u32::try_from(end).map_err(|_| "block too long")?,
                            ))
                        }
                    };
                    ranges.push(range);
                }
            }
            if let Some((start, pt)) = prev {
                let pk = &keys[start..];
                if entry_cmp((pk, pt), (key, t)) != Ordering::Less {
                    return Err("block entries out of order".to_owned());
                }
            }
            if tree == Tree::Rows && key.len() != 8 {
                return Err(format!("row key of {} bytes", key.len()));
            }
            if matches!(tree, Tree::Index(_)) && key.len() < 8 {
                return Err(format!("index entry of {} bytes", key.len()));
            }
            prev = Some((keys.len(), t));
            keys.extend_from_slice(key);
            key_ends.push(u32::try_from(keys.len()).map_err(|_| "block keys too long")?);
            ts.push(t.get());
        }
        r.finish()?;
        let encoded_len = bytes.len();
        // The cache holds an `Arc<Block>`: its counts and the struct, then the arrays and the
        // values' own allocations. A lazy block keeps its raw bytes instead and is charged
        // what it holds: no value yet (each first decode adds its value's heap to `grown`).
        let (values, per_entry, value_heap, raw) = if eager {
            (
                Values::Eager(values.into()),
                std::mem::size_of::<Option<RunValue>>(),
                value_heap,
                0,
            )
        } else {
            (
                Values::LazyEntries {
                    raw: bytes.into_boxed_slice(),
                    ranges: ranges.into(),
                    cells: (0..count).map(|_| LazyCell::new()).collect(),
                    decoded: None,
                },
                std::mem::size_of::<Option<(u32, u32)>>() + std::mem::size_of::<LazyCell>(),
                0,
                encoded_len,
            )
        };
        let charge = 16
            + std::mem::size_of::<Self>()
            + keys.len()
            + count * (4 + 8 + per_entry)
            + value_heap
            + raw;
        Ok(Self {
            keys: keys.into(),
            key_ends: key_ends.into(),
            ts: ts.into(),
            values,
            encoded_len,
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Decodes a row group (Phase 25a, run format 2) of a run of `specs` described by `meta`:
    /// checks it completely (keys and every slot, rules G1 and G3–G16 that need no run
    /// context), then keeps it with its keys and materializes rows on first access. The charge
    /// is fixed here as an upper bound of the group's heap at any time (decision 9).
    ///
    /// # Errors
    ///
    /// The violated rule.
    pub fn decode_group(
        bytes: Arc<[u8]>,
        specs: &[ColumnSpec],
        meta: &GroupMeta,
    ) -> std::result::Result<Self, String> {
        let group = CheckedGroup::check(bytes, specs, meta)?;
        let n = group.keys.sequences.len();
        let mut keys = Vec::with_capacity(8 * n);
        let mut key_ends = Vec::with_capacity(n);
        for seq in &group.keys.sequences {
            keys.extend_from_slice(&row_key(*seq));
            key_ends.push(u32::try_from(keys.len()).map_err(|_| "group keys too long")?);
        }
        let ts: Vec<u64> = group.keys.ts.iter().map(|t| t.get()).collect();
        let encoded_len = group.raw.encoded_len();
        let charge = 16
            + std::mem::size_of::<Self>()
            + std::mem::size_of::<CheckedGroup>()
            + encoded_len
            + keys.len()
            + n * (4
                + 8
                + 8
                + 8
                + 1
                + 4
                + std::mem::size_of::<std::sync::OnceLock<Option<RunValue>>>())
            + group.heap_bytes()
            + materialized_heap(&group);
        let cells = (0..n).map(|_| std::sync::OnceLock::new()).collect();
        Ok(Self {
            keys: keys.into(),
            key_ends: key_ends.into(),
            ts: ts.into(),
            encoded_len,
            values: Values::Lazy {
                block: Box::new(group),
                cells,
            },
            charge: charge as u64,
            grown: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The checked row group, for a column run's block (its raw bytes serve columnar scans).
    pub fn column_block(&self) -> Option<&CheckedGroup> {
        match &self.values {
            Values::Lazy { block, .. } => Some(block),
            Values::Eager(_) | Values::LazyEntries { .. } | Values::Chunks { .. } => None,
        }
    }

    /// Counts this block's lazy value decodes in `counter` (the run's cache's).
    pub fn count_decodes_in(&mut self, counter: Arc<std::sync::atomic::AtomicU64>) {
        if let Values::LazyEntries { decoded, .. } = &mut self.values {
            *decoded = Some(counter);
        }
    }

    /// Whether entry `i` is a put (not a tombstone), without decoding it.
    pub fn is_put(&self, i: usize) -> bool {
        match &self.values {
            Values::Eager(v) => v[i].is_some(),
            Values::LazyEntries { ranges, .. } => ranges[i].is_some(),
            Values::Lazy { block, .. } => block.is_put(i),
            Values::Chunks { kinds, .. } => kinds.as_ref().is_none_or(|k| k.kinds().is_put(i)),
        }
    }

    /// Entries in the block (at least one).
    #[inline]
    pub fn len(&self) -> usize {
        match &self.values {
            Values::Chunks { n, .. } => *n,
            _ => self.ts.len(),
        }
    }

    /// Whether the block holds eagerly decoded values (no lazy decode check needed per entry).
    #[inline]
    pub(super) fn is_eager(&self) -> bool {
        matches!(self.values, Values::Eager(_))
    }

    /// Whether the block is empty (never, for a decoded block).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The key of entry `i`.
    #[inline]
    pub fn key(&self, i: usize) -> &[u8] {
        if self.key_ends.is_empty() {
            // A block of cached chunks: fixed 8-byte row keys.
            return &self.keys[8 * i..8 * i + 8];
        }
        let start = if i == 0 {
            0
        } else {
            self.key_ends[i - 1] as usize
        };
        &self.keys[start..self.key_ends[i] as usize]
    }

    /// The commit timestamp of entry `i`.
    #[inline]
    pub fn ts(&self, i: usize) -> Timestamp {
        if let Values::Chunks { ts, .. } = &self.values {
            // A fully checked key chunk (G7: no `base + delta` overflows) reads every value.
            return Timestamp::new(
                ts.keys()
                    .get(i)
                    .expect("a fully checked timestamps chunk reads every value"),
            );
        }
        Timestamp::new(self.ts[i])
    }

    /// Phase 25a item A5: entry `i`'s value built from a block of cached chunks (`None`: a
    /// tombstone; a row-read cursor keeps the current one). For other blocks, the value
    /// [`Block::value`] holds, cloned.
    ///
    /// # Errors
    ///
    /// A value rule a chunk breaks (`ValueChunk::get`), as [`Block::value`].
    pub fn build_row(&self, i: usize) -> std::result::Result<Option<RunValue>, String> {
        let Values::Chunks { kinds, slots, .. } = &self.values else {
            return self.value(i).map(Option::<&RunValue>::cloned);
        };
        let j = match kinds {
            None => i,
            Some(k) if k.kinds().is_put(i) => k.kinds().rank(i),
            Some(_) => return Ok(None),
        };
        let values = slots
            .iter()
            .enumerate()
            .map(|(c, chunk)| chunk.slot().get(j).map_err(|e| format!("{e} (slot {c})")))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Some(RunValue::Row(Row::new(values))))
    }

    /// The stored bytes of put `i` of a row-tree entries block that keeps them (`None`: a
    /// tombstone, or a block decoded at once or of another form).
    pub fn put_bytes(&self, i: usize) -> Option<&[u8]> {
        match &self.values {
            Values::LazyEntries { raw, ranges, .. } => {
                ranges[i].map(|(start, end)| &raw[start as usize..end as usize])
            }
            _ => None,
        }
    }

    /// Checks put `i`'s stored bytes ([`Block::put_bytes`]) as its decode checks them
    /// ([`Block::value`]), building no row: a copy of bytes that pass is the encoding of the
    /// row they decode to (`rizzdb_log::codec::check_row`).
    ///
    /// # Errors
    ///
    /// The decode rule the value broke.
    pub fn check_put_bytes(&self, i: usize) -> std::result::Result<(), String> {
        let Some(bytes) = self.put_bytes(i) else {
            return Ok(());
        };
        if self.key(i).len() != 8 {
            return Err(format!("row key of {} bytes", self.key(i).len()));
        }
        let mut r = rizzdb_log::codec::Reader::new(bytes);
        rizzdb_log::codec::check_row(&mut r)?;
        r.finish()
    }

    /// The value of entry `i` (`None`: tombstone). A row-tree entries block decodes it on
    /// first access, with every check (UTF-8, JSON), and keeps the result; a column block
    /// materializes the row on first access.
    ///
    /// # Errors
    ///
    /// The decode rule a row-tree value broke (bytes under a valid CRC: a writer bug); the
    /// error is kept, so every access reports it.
    pub fn value(&self, i: usize) -> std::result::Result<Option<&RunValue>, String> {
        match &self.values {
            Values::Eager(v) => Ok(v[i].as_ref()),
            Values::LazyEntries {
                raw,
                ranges,
                cells,
                decoded,
            } => {
                let Some((start, end)) = ranges[i] else {
                    return Ok(None);
                };
                // Runs once per cell (the winner of a race), so each value's heap is added to
                // the block's charge exactly once.
                let cell = cells[i].get_or_init(|| {
                    if let Some(c) = decoded {
                        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    let v =
                        decode_value(Tree::Rows, self.key(i), &raw[start as usize..end as usize]);
                    if let Ok(v) = &v {
                        self.grown.fetch_add(
                            value_heap_bytes(v) as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    v.map(Some)
                });
                match cell {
                    Ok(v) => Ok(v.as_ref()),
                    Err(e) => Err(e.clone()),
                }
            }
            Values::Lazy { block, cells } => Ok(cells[i]
                .get_or_init(|| {
                    let row = block.row(i).map(RunValue::Row);
                    if row.is_some() {
                        count_row_materialized();
                    }
                    row
                })
                .as_ref()),
            // Built by its cursor (`Block::build_row`), which holds the current row.
            Values::Chunks { .. } => Err("a value of cached chunks is built by its cursor".into()),
        }
    }

    /// [`Block::value_columns`] into columns, for a put of a row-tree block whose row is
    /// not decoded yet: appends to `cols[c]` the value of stored slot `s` for every `(s, c)`
    /// of `wanted` (ascending by `s`) and to `missing` the columns of slots the row does not
    /// have. `false` (nothing appended) for any other entry: [`Block::value_columns`] reads it.
    ///
    /// # Errors
    ///
    /// As [`Block::value`]; the columns may then hold a part of the row.
    pub fn append_columns(
        &self,
        i: usize,
        wanted: &[(usize, usize)],
        cols: &mut [Column],
        missing: &mut Vec<usize>,
    ) -> std::result::Result<bool, String> {
        let Values::LazyEntries {
            raw,
            ranges,
            cells,
            decoded,
        } = &self.values
        else {
            return Ok(false);
        };
        let Some((start, end)) = ranges[i] else {
            return Ok(false);
        };
        if cells[i].get().is_some() {
            return Ok(false);
        }
        if let Some(c) = decoded {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The block's decode walked the whole row (`skip_row`).
        let mut r = Reader::new(&raw[start as usize..end as usize]);
        append_walked_row_slots(&mut r, wanted, cols, missing)?;
        Ok(true)
    }

    /// The values of `slots` of entry `i`'s row (`None` overall: a tombstone; `None` per slot:
    /// a slot the stored row does not have), decoding only those slots of a row-tree value not
    /// decoded yet (Phase 21, projected decode; it does not fill the whole-row cell).
    ///
    /// # Errors
    ///
    /// As [`Block::value`]; a key-tree entry is not a row.
    pub fn value_columns(
        &self,
        i: usize,
        slots: &[usize],
    ) -> std::result::Result<Option<Vec<Option<Value>>>, String> {
        let mut out = Vec::with_capacity(slots.len());
        if self.value_columns_into(i, slots, &mut out)? {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// Like [`Block::value_columns`], reusing `out` and returning `Ok(true)` for a put or
    /// `Ok(false)` for a tombstone.
    pub fn value_columns_into(
        &self,
        i: usize,
        slots: &[usize],
        out: &mut Vec<Option<Value>>,
    ) -> std::result::Result<bool, String> {
        let project = |row: &Row, out: &mut Vec<Option<Value>>| {
            out.clear();
            out.extend(slots.iter().map(|s| row.values().get(*s).cloned()));
        };
        if let Values::LazyEntries {
            raw,
            ranges,
            cells,
            decoded,
        } = &self.values
        {
            let Some((start, end)) = ranges[i] else {
                return Ok(false);
            };
            match cells[i].get() {
                Some(Ok(Some(RunValue::Row(row)))) => {
                    project(row, out);
                    return Ok(true);
                }
                Some(Ok(_)) => return Err("a row-tree value that is not a row".to_owned()),
                Some(Err(e)) => return Err(e.clone()),
                None => {}
            }
            if let Some(c) = decoded {
                c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let mut r = Reader::new(&raw[start as usize..end as usize]);
            // The block's decode walked the whole row (`skip_row`).
            rizzdb_log::codec::get_walked_row_slots_into(&mut r, slots, out)?;
            return Ok(true);
        }
        match self.value(i)? {
            None => Ok(false),
            Some(RunValue::Row(row)) => {
                project(row, out);
                Ok(true)
            }
            Some(RunValue::Owner(_)) => Err("value_columns of a key-tree entry".to_owned()),
        }
    }

    /// The first entry that is not `before` (`len()` if every entry is).
    pub(super) fn search(&self, before: &impl Fn(&[u8], Timestamp) -> bool) -> usize {
        self.search_from(0, before)
    }

    /// Like [`Block::search`], searching `[start, len())` (Phase 39: O(1) fast path when the
    /// next sorted key sits at `start` or `start + 1`).
    pub(super) fn search_from(
        &self,
        start: usize,
        before: &impl Fn(&[u8], Timestamp) -> bool,
    ) -> usize {
        let len = self.len();
        if start >= len {
            return len;
        }
        if !before(self.key(start), self.ts(start)) {
            return start;
        }
        let next = start + 1;
        if next < len && !before(self.key(next), self.ts(next)) {
            return next;
        }
        let (mut lo, mut hi) = (next.min(len), len);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if before(self.key(mid), self.ts(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// The block's length on disk, trailer included.
    pub fn encoded_len(&self) -> usize {
        self.encoded_len
    }

    /// The block's charge in the cache: the heap bytes it holds now, computed by
    /// [`Block::decode`] from the real sizes (the `Arc<Block>` and the struct, the key, offset,
    /// timestamp and value arrays, each row's `Arc<[Value]>` and its text and JSON
    /// `Arc<str>`s; no allocator overhead). Review of 13b items 2–3 (2026-11-03): twice the
    /// encoded length underestimated wide, NULL, bool and short-text rows about 4×.
    ///
    /// Phase 21 (review of item 9): a lazy entries block holds its raw bytes and the values
    /// decoded so far, so its charge starts without values and grows by each value's heap at
    /// its first decode (a projected decode keeps nothing and adds nothing). It never shrinks.
    /// Eager and column blocks keep the charge fixed at decode.
    pub fn charge(&self) -> u64 {
        self.charge + self.grown.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Raw encoded row bytes for entry `i` of a lazy row-tree block whose value has not been
    /// materialized into a `Row` yet (`None` for tombstones, eager/column blocks, or already
    /// materialized cells).
    #[inline]
    pub fn raw_put_bytes(&self, i: usize) -> Option<&[u8]> {
        let Values::LazyEntries {
            raw,
            ranges,
            cells,
            decoded,
        } = &self.values
        else {
            return None;
        };
        let (start, end) = ranges[i]?;
        if cells[i].get().is_some() {
            return None;
        }
        if let Some(c) = decoded {
            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Some(&raw[start as usize..end as usize])
    }
}

/// Reusable zero-copy decoded view of one uncached row-tree entries block: borrows its raw
/// bytes from the scan's span buffer without copying the block or allocating per-entry `OnceLock`
/// cells, while running the exact same CRC-32C, ordering, key-length and row-framing checks as
/// [`Block::decode_owned`].
#[derive(Default)]
pub struct RowBlockScratch {
    pub(crate) seqs: Vec<u64>,
    pub(crate) ts: Vec<u64>,
    /// Per entry, byte range `(start, end)` relative to the block slice (`None`: tombstone).
    pub(crate) values: Vec<Option<(u32, u32)>>,
    pub(crate) encoded_len: usize,
}

impl RowBlockScratch {
    /// Decodes and validates a row-tree entries block `bytes` into `self`, reusing its vectors.
    ///
    /// # Errors
    ///
    /// The check that failed (CRC, truncation, entry count, key length, entry order, row framing).
    pub fn decode_into(&mut self, bytes: &[u8]) -> std::result::Result<(), String> {
        if bytes.len() < TRAILER_LEN {
            return Err("block truncated".to_owned());
        }
        let body = bytes.len() - 4;
        if crate::sum::crc32c(&bytes[..body]) != u32_at(bytes, body) {
            return Err("block CRC".to_owned());
        }
        let count = u32_at(bytes, body - 4) as usize;
        let mut r = Reader::new(&bytes[..body - 4]);
        if count == 0 || count.saturating_mul(13) > r.remaining() {
            return Err(format!("block entry count {count}"));
        }
        self.seqs.clear();
        self.ts.clear();
        self.values.clear();
        self.seqs.reserve(count);
        self.ts.reserve(count);
        self.values.reserve(count);
        let base = bytes.as_ptr() as usize;
        let mut prev: Option<(u64, u64)> = None;
        for _ in 0..count {
            let key = get_bytes(&mut r)?;
            if key.len() != 8 {
                return Err(format!("row key of {} bytes", key.len()));
            }
            let seq = u64::from_be_bytes(key.try_into().expect("8 bytes"));
            let t = r.u64()?;
            let range = match r.u8()? {
                0 => None,
                1 => {
                    let v = get_bytes(&mut r)?;
                    let mut vr = Reader::new(v);
                    rizzdb_log::codec::skip_row_framing(&mut vr)?;
                    vr.finish()?;
                    let start = v.as_ptr() as usize - base;
                    let end = start + v.len();
                    Some((
                        u32::try_from(start).map_err(|_| "block too long")?,
                        u32::try_from(end).map_err(|_| "block too long")?,
                    ))
                }
                k => return Err(format!("entry kind {k}")),
            };
            if let Some((ps, pt)) = prev
                && (ps > seq || (ps == seq && pt <= t))
            {
                return Err("block entries out of order".to_owned());
            }
            prev = Some((seq, t));
            self.seqs.push(seq);
            self.ts.push(t);
            self.values.push(range);
        }
        r.finish()?;
        self.encoded_len = bytes.len();
        Ok(())
    }

    /// Number of entries in the decoded block.
    #[inline]
    pub fn len(&self) -> usize {
        self.seqs.len()
    }

    /// Whether the decoded block is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.seqs.is_empty()
    }

    /// Sequence slice of all entries in the decoded block.
    #[inline]
    pub fn seqs(&self) -> &[u64] {
        &self.seqs
    }

    /// Commit timestamp of entry `i`.
    #[inline]
    pub fn ts(&self, i: usize) -> Timestamp {
        Timestamp::new(self.ts[i])
    }

    /// Whether entry `i` is a put (vs tombstone).
    #[inline]
    pub fn is_put(&self, i: usize) -> bool {
        self.values[i].is_some()
    }

    /// Encoded row bytes of entry `i` within `block_bytes` (`None` for a tombstone).
    #[inline]
    pub fn put_bytes<'a>(&self, block_bytes: &'a [u8], i: usize) -> Option<&'a [u8]> {
        let (start, end) = self.values[i]?;
        Some(&block_bytes[start as usize..end as usize])
    }

    /// Encoded block length on disk, trailer included.
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.encoded_len
    }
}
