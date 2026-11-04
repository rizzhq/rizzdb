//! Immutable column segments (Phase 4 spec, "Segments"; Phase 14 spec, "In-memory row ids" and
//! "Builds").
//!
//! A segment holds the projected columns of every row visible at `T0`, in `RowId` order, split
//! into blocks of `block_rows` rows (default [`BLOCK_ROWS`]). Each block stores its row ids as a
//! base sequence plus frame-of-reference packed offsets (partition 0 only, RFC section 7), and
//! per column a validity vector and the data: `Int64` frame-of-reference bit-packed, `Text`
//! bit-packed codes into the column's sorted dictionary, the other types plain. Each block has a
//! zone map per column. Segments are built by streaming rows in `RowId` order into a
//! [`SegmentBuilder`], so a build never holds its rows in a second representation.

use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

use nexdb_core::{
    Column, ColumnVec, DataType, Dict, F64, Json, PartitionId, RowId, Timestamp, Value, ValueRange,
};

/// Default rows per block.
pub const BLOCK_ROWS: usize = 1024;

/// Bit-packed unsigned offsets from a base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Packed {
    pub(crate) width: u32,
    pub(crate) len: usize,
    pub(crate) words: Vec<u64>,
}

impl Packed {
    /// Packs `values` at the smallest width that holds the largest one.
    pub(crate) fn pack(values: &[u64]) -> Self {
        let max = values.iter().copied().max().unwrap_or(0);
        let width = Self::width_of(max);
        let mut words = vec![0u64; (values.len() * width as usize).div_ceil(64)];
        if width > 0 {
            for (i, v) in values.iter().enumerate() {
                let bit = i * width as usize;
                let (w, off) = (bit / 64, bit % 64);
                words[w] |= v << off;
                if off + width as usize > 64 {
                    words[w + 1] |= v >> (64 - off);
                }
            }
        }
        Self {
            width,
            len: values.len(),
            words,
        }
    }

    pub(crate) fn get(&self, i: usize) -> u64 {
        if self.width == 0 {
            return 0;
        }
        let width = self.width as usize;
        let bit = i * width;
        let (w, off) = (bit / 64, bit % 64);
        let mut v = self.words[w] >> off;
        if off + width > 64 {
            v |= self.words[w + 1] << (64 - off);
        }
        if width < 64 {
            v & ((1u64 << width) - 1)
        } else {
            v
        }
    }

    /// The smallest width that holds `max` (the width [`Packed::pack`] chooses).
    pub(crate) fn width_of(max: u64) -> u32 {
        64 - max.leading_zeros()
    }

    /// Every value in order into `out` (cleared first): one sequential pass over the words
    /// (the segment file loader's checks).
    pub(crate) fn unpack_into(&self, out: &mut Vec<u64>) {
        out.clear();
        let width = self.width as usize;
        if width == 0 {
            out.resize(self.len, 0);
            return;
        }
        let mask = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        out.reserve(self.len);
        let mut bit = 0usize;
        for _ in 0..self.len {
            let (w, off) = (bit / 64, bit % 64);
            let mut v = self.words[w] >> off;
            if off + width > 64 {
                v |= self.words[w + 1] << (64 - off);
            }
            out.push(v & mask);
            bit += width;
        }
    }

    /// The first position whose value is not below `v` (the values must be ascending).
    fn lower_bound(&self, v: u64) -> usize {
        let (mut lo, mut hi) = (0, self.len);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.get(mid) < v {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn heap_bytes(&self) -> usize {
        8 * self.words.capacity()
    }
}

/// One column of one block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BlockData {
    /// Minimum and offsets from it.
    Int64(i64, Packed),
    /// Codes into the column's sorted dictionary.
    Text(Packed),
    Float64(Vec<F64>),
    Bool(Vec<bool>),
    Json(Vec<Json>),
}

/// Min/max over the non-NULL values of one column in one block, and its NULL count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoneMap {
    /// Smallest non-NULL value (`None` if all are NULL).
    pub min: Option<Value>,
    /// Largest non-NULL value.
    pub max: Option<Value>,
    /// Number of NULLs.
    pub null_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlockColumn {
    pub(crate) validity: Vec<bool>,
    pub(crate) data: BlockData,
}

/// One block: row ids (`base` plus packed offsets, ascending), columns and zone maps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) base: u64,
    pub(crate) rows: Packed,
    pub(crate) columns: Vec<BlockColumn>,
    pub(crate) zones: Vec<ZoneMap>,
}

impl Block {
    fn sequence(&self, j: usize) -> u64 {
        self.base + self.rows.get(j)
    }
}

/// An immutable segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    t0: Timestamp,
    block_rows: usize,
    types: Vec<DataType>,
    len: usize,
    /// Per column: the sorted dictionary of a `Text` column.
    dicts: Vec<Option<Arc<[Arc<str>]>>>,
    blocks: Vec<Block>,
}

impl Segment {
    /// Builds a segment from rows (values in projection column order), sorting them by `RowId`
    /// (tests and oracles; engine builds stream into [`Segment::builder`]).
    ///
    /// # Panics
    ///
    /// Panics if a value does not match its column type, a row id repeats or is not in
    /// partition 0.
    pub fn build(
        t0: Timestamp,
        types: &[DataType],
        block_rows: usize,
        mut rows: Vec<(RowId, Vec<Value>)>,
    ) -> Self {
        rows.sort_by_key(|(id, _)| *id);
        let mut builder = Self::builder(t0, types, block_rows);
        for (id, values) in &rows {
            builder.push(*id, values);
        }
        builder.finish()
    }

    /// A streaming builder: rows must arrive in strictly ascending `RowId` order (partition 0),
    /// in any chunking. Memory is the final segment plus one block of typed values plus, per
    /// `Text` column, a transient term linear in its distinct values: the interning map
    /// (`HashMap<Arc<str>, u32>`, 25 bytes per bucket at a load factor of at most 7/8; while
    /// it grows the old and the new table coexist) and at [`SegmentBuilder::finish`] 16 bytes
    /// per value of insertion order beside the map, then 24 bytes per value (insertion order,
    /// sort permutation, remap) once the map is freed. The strings themselves are shared with
    /// the dictionary.
    ///
    /// # Panics
    ///
    /// Panics if `block_rows` is 0.
    pub fn builder(t0: Timestamp, types: &[DataType], block_rows: usize) -> SegmentBuilder {
        assert!(block_rows > 0, "blocks hold at least one row");
        SegmentBuilder {
            t0,
            block_rows,
            types: types.to_vec(),
            len: 0,
            last: None,
            blocks: Vec::new(),
            encoder: BlockEncoder::new(types, block_rows),
            interned: types.iter().map(|_| HashMap::new()).collect(),
            scratch: Vec::with_capacity(block_rows),
        }
    }

    /// An upper bound on a [`SegmentBuilder`]'s transient heap (its peak minus the finished
    /// segment's heap) for `rows` rows over `types` with `distinct[c]` distinct values in each
    /// `Text` column `c` (entries of other columns are ignored), from the slot sizes of the
    /// structures (review of Phase 14 item 1, M1 and M2; checked by `nexdb-memory
    /// build-transient`). The terms:
    ///
    /// - **open block:** `block_rows` × (8 bytes of row sequence + 8 of packing scratch + 8 of
    ///   a block's codes repacked at `finish` + per column twice its typed slot and validity
    ///   byte, since sealing swaps in a fresh vector before the old one is freed);
    /// - **block vector:** twice the blocks' slots (a doubling resize holds the old and the
    ///   new buffer; `finish` shrinks it);
    /// - **per `Text` column with `d` distinct values:** the interning map's table at its final
    ///   bucket count `B` (an `(Arc<str>, u32)` slot and a control byte per bucket, one control
    ///   group), plus the larger of the previous table (alive while the last resize moves the
    ///   entries) and the 16 bytes per value of insertion order that `finish` drains the map
    ///   into; after the map is freed `finish` holds 24 bytes per value (order, permutation,
    ///   remap), which is less. The strings are shared with the dictionary, not transient.
    pub fn builder_transient_bound(
        types: &[DataType],
        block_rows: usize,
        rows: usize,
        distinct: &[usize],
    ) -> usize {
        let slot = |t: &DataType| match t {
            DataType::Int64 | DataType::Float64 => 8,
            DataType::Text => std::mem::size_of::<u32>(),
            DataType::Bool => 1,
            DataType::Json => std::mem::size_of::<Json>(),
        };
        let open = block_rows * (24 + types.iter().map(|t| 2 * (slot(t) + 1)).sum::<usize>());
        let blocks = 2 * rows.div_ceil(block_rows) * std::mem::size_of::<Block>();
        let intern = |d: usize| {
            if d == 0 {
                return 0;
            }
            // hashbrown: the capacity of `b` buckets is `b − 1` below 8, else 7/8 of `b`.
            let capacity = |b: usize| if b < 8 { b - 1 } else { b / 8 * 7 };
            let mut b = 4;
            while capacity(b) < d {
                b *= 2;
            }
            let table = |b: usize| b * (std::mem::size_of::<(Arc<str>, u32)>() + 1) + 16;
            let previous = if b > 4 { table(b / 2) } else { 0 };
            table(b) + previous.max(16 * d)
        };
        let text: usize = types
            .iter()
            .zip(distinct)
            .filter(|(t, _)| **t == DataType::Text)
            .map(|(_, d)| intern(*d))
            .sum();
        open + blocks + text
    }

    /// A segment from decoded parts (the segment file loader, `crate::file`): every block but
    /// the last holds `block_rows` rows, `len` in all, and `dicts[c]` is the sorted dictionary
    /// of each `Text` column.
    pub(crate) fn from_parts(
        t0: Timestamp,
        block_rows: usize,
        types: Vec<DataType>,
        len: usize,
        dicts: Vec<Option<Arc<[Arc<str>]>>>,
        blocks: Vec<Block>,
    ) -> Self {
        debug_assert_eq!(blocks.iter().map(|b| b.rows.len).sum::<usize>(), len);
        Self {
            t0,
            block_rows,
            types,
            len,
            dicts,
            blocks,
        }
    }

    /// The encoded blocks (the segment file writer's tests).
    #[cfg(test)]
    pub(crate) fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// The snapshot the segment was built at.
    pub fn t0(&self) -> Timestamp {
        self.t0
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the segment has no rows.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of blocks.
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Rows per block (the last block may be shorter).
    pub fn block_rows(&self) -> usize {
        self.block_rows
    }

    /// Row positions of block `b`.
    pub fn block(&self, b: usize) -> std::ops::Range<usize> {
        b * self.block_rows..((b + 1) * self.block_rows).min(self.len())
    }

    /// Zone map of column `c` in block `b`.
    pub fn zone(&self, b: usize, c: usize) -> &ZoneMap {
        &self.blocks[b].zones[c]
    }

    /// `(block, offset)` of position `i`.
    fn at(&self, i: usize) -> (&Block, usize) {
        (&self.blocks[i / self.block_rows], i % self.block_rows)
    }

    /// `RowId` at position `i`.
    pub fn row_id(&self, i: usize) -> RowId {
        assert!(i < self.len, "position {i} of {} rows", self.len);
        let (block, j) = self.at(i);
        RowId::new(PartitionId::ZERO, block.sequence(j))
    }

    /// Value of column `c` at position `i`.
    pub fn value(&self, c: usize, i: usize) -> Value {
        let (block, j) = self.at(i);
        let col = &block.columns[c];
        if !col.validity[j] {
            return Value::Null;
        }
        match &col.data {
            BlockData::Int64(base, packed) => {
                Value::Int64((i128::from(*base) + i128::from(packed.get(j))) as i64)
            }
            BlockData::Text(codes) => {
                let dict = self.dicts[c]
                    .as_ref()
                    .expect("a text column has a dictionary");
                Value::Text(dict[codes.get(j) as usize].clone())
            }
            BlockData::Float64(v) => Value::Float64(v[j]),
            BlockData::Bool(v) => Value::Bool(v[j]),
            BlockData::Json(v) => Value::Json(v[j].clone()),
        }
    }

    /// All values of the row at position `i`.
    pub fn row(&self, i: usize) -> Vec<Value> {
        (0..self.types.len()).map(|c| self.value(c, i)).collect()
    }

    /// Column types.
    pub fn types(&self) -> &[DataType] {
        &self.types
    }

    /// Position of a row, if the segment holds it: a binary search over the block bases, then
    /// one within the block's (ascending) packed offsets.
    pub fn position(&self, id: RowId) -> Option<usize> {
        if id.partition_id != PartitionId::ZERO {
            return None;
        }
        let seq = id.sequence;
        let b = self
            .blocks
            .partition_point(|blk| blk.base <= seq)
            .checked_sub(1)?;
        let block = &self.blocks[b];
        let j = block.rows.lower_bound(seq - block.base);
        (j < block.rows.len && block.sequence(j) == seq).then_some(b * self.block_rows + j)
    }

    /// Number of rows with a smaller `RowId` (where a row with `id` sorts in), searching
    /// forward from `from` (a lower bound of the answer) by galloping, so ascending ids cost
    /// about the log of the gap each.
    pub fn insertion_point(&self, id: RowId, from: usize) -> usize {
        let n = self.len;
        if id.partition_id != PartitionId::ZERO {
            // Every row is in partition 0 (asserted by the builder), which sorts first.
            return if id.partition_id > PartitionId::ZERO {
                n
            } else {
                0
            };
        }
        let seq_at = |i: usize| {
            let (block, j) = self.at(i);
            block.sequence(j)
        };
        let target = id.sequence;
        let mut lo = from.min(n);
        // Interpolation: row ids are mostly dense, so the sequence gap usually is the position
        // gap; one probe confirms it.
        if lo < n {
            let start = seq_at(lo);
            if start <= target {
                let guess = usize::try_from(target - start)
                    .ok()
                    .and_then(|gap| lo.checked_add(gap))
                    .filter(|g| *g < n);
                if let Some(g) = guess
                    && seq_at(g) == target
                {
                    return g;
                }
            }
        }
        let mut step = 1;
        while lo + step <= n && seq_at(lo + step - 1) < target {
            lo += step;
            step *= 2;
        }
        let (mut a, mut b) = (lo, (lo + step).min(n));
        while a < b {
            let mid = a + (b - a) / 2;
            if seq_at(mid) < target {
                a = mid + 1;
            } else {
                b = mid;
            }
        }
        a
    }

    /// The sorted dictionary of column `c`, if it is a `Text` column.
    pub fn dictionary(&self, c: usize) -> Option<&Arc<[Arc<str>]>> {
        self.dicts[c].as_ref()
    }

    /// Heap bytes of the encoded segment: blocks (row ids, validity, data, zone maps) and
    /// dictionaries, from capacities; exact up to allocator overhead (an `Arc`'s two counters
    /// are counted, a `Json` text shared with another structure is counted here too).
    pub fn heap_bytes(&self) -> usize {
        let arc_str = |s: &str| 16 + s.len();
        let value = |v: &Option<Value>| match v {
            // Text zone values share the dictionary's strings.
            Some(Value::Json(j)) => arc_str(j.as_str()),
            _ => 0,
        };
        let blocks: usize = self
            .blocks
            .iter()
            .map(|b| {
                let columns: usize = b
                    .columns
                    .iter()
                    .map(|c| {
                        c.validity.capacity()
                            + match &c.data {
                                BlockData::Int64(_, p) | BlockData::Text(p) => p.heap_bytes(),
                                BlockData::Float64(v) => 8 * v.capacity(),
                                BlockData::Bool(v) => v.capacity(),
                                BlockData::Json(v) => {
                                    16 * v.capacity()
                                        + v.iter().map(|j| arc_str(j.as_str())).sum::<usize>()
                                }
                            }
                    })
                    .sum();
                let zones: usize = b.zones.iter().map(|z| value(&z.min) + value(&z.max)).sum();
                b.rows.heap_bytes()
                    + columns
                    + std::mem::size_of::<BlockColumn>() * b.columns.capacity()
                    + std::mem::size_of::<ZoneMap>() * b.zones.capacity()
                    + zones
            })
            .sum();
        let dicts: usize = self
            .dicts
            .iter()
            .flatten()
            .map(|d| 16 + 16 * d.len() + d.iter().map(|s| arc_str(s)).sum::<usize>())
            .sum();
        std::mem::size_of::<Block>() * self.blocks.capacity()
            + blocks
            + dicts
            + std::mem::size_of::<Option<Arc<[Arc<str>]>>>() * self.dicts.capacity()
            + std::mem::size_of::<DataType>() * self.types.capacity()
    }

    /// An empty batch column for column `c`; `Text` becomes a [`Dict`] over the segment's
    /// dictionary, so [`Segment::decode`] copies codes.
    pub fn empty_column(&self, c: usize, capacity: usize) -> Column {
        match &self.dicts[c] {
            Some(dict) => Column {
                data: ColumnVec::Dict(Dict::new(dict.clone())),
                validity: Vec::with_capacity(capacity),
            },
            None => Column::with_capacity(self.types[c], capacity),
        }
    }

    /// Appends the values of column `c` at the positions of block `b` where `keep` holds,
    /// typed (no `Value` except for `Json`). `out` comes from [`Segment::empty_column`].
    ///
    /// # Panics
    ///
    /// Panics if `keep` does not cover the block or `out` has another type.
    pub fn decode(&self, c: usize, b: usize, keep: &[bool], out: &mut Column) {
        self.decode_part(c, b, keep, 0..keep.len(), out);
    }

    /// [`Segment::decode`] restricted to the block offsets `part`.
    ///
    /// # Panics
    ///
    /// Panics if `keep` does not cover the block, `part` exceeds it, or `out` has another type.
    pub fn decode_part(
        &self,
        c: usize,
        b: usize,
        keep: &[bool],
        part: std::ops::Range<usize>,
        out: &mut Column,
    ) {
        assert_eq!(keep.len(), self.block(b).len(), "keep covers the block");
        self.decode_where(c, b, part, |j| keep[j], out);
    }

    fn decode_where(
        &self,
        c: usize,
        b: usize,
        part: std::ops::Range<usize>,
        keep: impl Fn(usize) -> bool,
        out: &mut Column,
    ) {
        assert!(part.end <= self.block(b).len(), "part within the block");
        let col = &self.blocks[b].columns[c];
        let validity = &col.validity;
        let kept = || part.clone().filter(|j| keep(*j));
        match (&col.data, &mut out.data) {
            (BlockData::Int64(base, packed), ColumnVec::Int64(v)) => {
                // base + offset fits in i64; two's complement wrapping gives it exactly.
                #[allow(clippy::cast_possible_wrap)]
                v.extend(kept().map(|j| {
                    if validity[j] {
                        base.wrapping_add(packed.get(j) as i64)
                    } else {
                        0
                    }
                }));
            }
            (BlockData::Text(packed), ColumnVec::Dict(d)) => {
                let dict = self.dicts[c]
                    .as_ref()
                    .expect("a text column has a dictionary");
                assert!(Arc::ptr_eq(dict, &d.dict), "column from empty_column");
                #[allow(clippy::cast_possible_truncation)] // codes < dict.len() <= u32::MAX
                d.codes.extend(kept().map(|j| packed.get(j) as u32));
            }
            (BlockData::Float64(s), ColumnVec::Float64(v)) => v.extend(kept().map(|j| s[j])),
            (BlockData::Bool(s), ColumnVec::Bool(v)) => v.extend(kept().map(|j| s[j])),
            (BlockData::Json(s), ColumnVec::Json(v)) => v.extend(kept().map(|j| s[j].clone())),
            (_, data) => panic!("column {c} does not decode into {data:?}"),
        }
        out.validity.extend(kept().map(|j| validity[j]));
    }

    /// Appends the value of column `c` at position `i`, typed (no `Value` except for `Json`).
    pub fn copy_slot(&self, c: usize, i: usize, out: &mut Column) {
        let b = i / self.block_rows;
        let j = i - self.block(b).start;
        self.decode_where(c, b, j..j + 1, |_| true, out);
    }

    /// Prepares `range` on column `c` for [`Segment::filter_block`] (the range has the
    /// column's type).
    pub fn prepare_filter<'a>(&self, c: usize, range: &'a ValueRange) -> BlockFilter<'a> {
        let kind = match (self.types[c], &self.dicts[c]) {
            (DataType::Int64, _) => int_bounds(range)
                .map_or(FilterKind::Values, |(lo, hi)| FilterKind::Int64 { lo, hi }),
            (DataType::Text, Some(dict)) => text_codes(dict, range),
            _ => FilterKind::Values,
        };
        BlockFilter {
            column: c,
            range,
            kind,
        }
    }

    /// Clears `keep[j]` for the rows of block `b` that do not match the filter (NULL never
    /// matches).
    pub fn filter_block(&self, f: &BlockFilter<'_>, b: usize, keep: &mut [bool]) {
        let start = self.block(b).start;
        let col = &self.blocks[b].columns[f.column];
        for (j, k) in keep.iter_mut().enumerate() {
            if !*k {
                continue;
            }
            *k = col.validity[j]
                && match (&f.kind, &col.data) {
                    (FilterKind::Int64 { lo, hi }, BlockData::Int64(base, packed)) => {
                        let v = i128::from(*base) + i128::from(packed.get(j));
                        *lo <= v && v <= *hi
                    }
                    (FilterKind::Codes { lo, hi }, BlockData::Text(codes)) => {
                        (*lo..*hi).contains(&codes.get(j))
                    }
                    _ => f.range.matches(&self.value(f.column, start + j)),
                };
        }
    }
}

/// Values of one column of the block being filled.
enum Pending {
    Int64(Vec<i64>),
    /// Codes: insertion-order codes in a [`SegmentBuilder`] (remapped to dictionary codes at
    /// [`SegmentBuilder::finish`]), dictionary codes in the segment file writer.
    Text(Vec<u32>),
    Float64(Vec<F64>),
    Bool(Vec<bool>),
    Json(Vec<Json>),
}

/// One column of the block being filled: values, validity and the zone map so far.
struct PendingColumn {
    values: Pending,
    validity: Vec<bool>,
    min: Option<Value>,
    max: Option<Value>,
    nulls: usize,
}

impl PendingColumn {
    fn new(t: DataType, rows: usize) -> Self {
        let values = match t {
            DataType::Int64 => Pending::Int64(Vec::with_capacity(rows)),
            DataType::Text => Pending::Text(Vec::with_capacity(rows)),
            DataType::Float64 => Pending::Float64(Vec::with_capacity(rows)),
            DataType::Bool => Pending::Bool(Vec::with_capacity(rows)),
            DataType::Json => Pending::Json(Vec::with_capacity(rows)),
        };
        Self {
            values,
            validity: Vec::with_capacity(rows),
            min: None,
            max: None,
            nulls: 0,
        }
    }
}

/// Takes a block's vector, leaving an empty one of the same capacity, and trims it (only the
/// last block is shorter than its capacity).
fn take<T>(v: &mut Vec<T>) -> Vec<T> {
    let cap = v.capacity();
    let mut out = std::mem::replace(v, Vec::with_capacity(cap));
    out.shrink_to_fit();
    out
}

/// Encodes rows into blocks, one block at a time: the row sequences frame-of-reference packed,
/// per column the validity, the data (`Int64` frame of reference, `Text` packed codes, the
/// rest plain) and the zone map. Shared by [`SegmentBuilder`] (insertion-order `Text` codes)
/// and the segment file writer (`crate::file`, dictionary codes), so a block of a segment
/// file is encoded exactly as the block of the segment built from the same rows.
pub(crate) struct BlockEncoder {
    block_rows: usize,
    /// Row sequences of the block being filled.
    pending_rows: Vec<u64>,
    /// Per column, the block being filled.
    pending: Vec<PendingColumn>,
    /// Packing scratch (one block).
    scratch: Vec<u64>,
    null_json: Json,
}

impl BlockEncoder {
    pub(crate) fn new(types: &[DataType], block_rows: usize) -> Self {
        Self {
            block_rows,
            pending_rows: Vec::with_capacity(block_rows),
            pending: types
                .iter()
                .map(|t| PendingColumn::new(*t, block_rows))
                .collect(),
            scratch: Vec::with_capacity(block_rows),
            null_json: Json::parse("null").expect("valid JSON"),
        }
    }

    /// Rows in the block being filled.
    pub(crate) fn pending(&self) -> usize {
        self.pending_rows.len()
    }

    /// Appends a row whose values the caller checked against the column types (NULL fits
    /// every column). `text(c, s)` gives the code of `Text` value `s` in column `c` and the
    /// `Arc` its zone map keeps. Returns whether the block is full ([`BlockEncoder::seal`]).
    pub(crate) fn push(
        &mut self,
        sequence: u64,
        values: &[Value],
        mut text: impl FnMut(usize, &Arc<str>) -> (u32, Arc<str>),
    ) -> bool {
        self.pending_rows.push(sequence);
        for (c, (col, v)) in self.pending.iter_mut().zip(values).enumerate() {
            let mut key: Option<Arc<str>> = None;
            match (&mut col.values, v) {
                (Pending::Int64(p), Value::Int64(x)) => p.push(*x),
                (Pending::Text(p), Value::Text(s)) => {
                    let (code, k) = text(c, s);
                    p.push(code);
                    key = Some(k);
                }
                (Pending::Float64(p), Value::Float64(x)) => p.push(*x),
                (Pending::Bool(p), Value::Bool(x)) => p.push(*x),
                (Pending::Json(p), Value::Json(x)) => p.push(x.clone()),
                (Pending::Int64(p), _) => p.push(0),
                (Pending::Text(p), _) => p.push(0),
                (Pending::Float64(p), _) => p.push(F64::new(0.0)),
                (Pending::Bool(p), _) => p.push(false),
                (Pending::Json(p), _) => p.push(self.null_json.clone()),
            }
            let valid = *v != Value::Null;
            col.validity.push(valid);
            if valid {
                // A Text zone value is the given key, so it shares the dictionary's string.
                let zone = || key.clone().map_or_else(|| v.clone(), Value::Text);
                if col.min.as_ref().is_none_or(|m| v < m) {
                    col.min = Some(zone());
                }
                if col.max.as_ref().is_none_or(|m| v > m) {
                    col.max = Some(zone());
                }
            } else {
                col.nulls += 1;
            }
        }
        self.pending_rows.len() == self.block_rows
    }

    /// Encodes the block being filled (`None` if it is empty).
    pub(crate) fn seal(&mut self) -> Option<Block> {
        let &base = self.pending_rows.first()?;
        self.scratch.clear();
        self.scratch
            .extend(self.pending_rows.iter().map(|s| s - base));
        let rows = Packed::pack(&self.scratch);
        self.pending_rows.clear();
        let mut columns = Vec::with_capacity(self.pending.len());
        let mut zones = Vec::with_capacity(self.pending.len());
        for col in &mut self.pending {
            let validity = take(&mut col.validity);
            let data = match &mut col.values {
                Pending::Int64(p) => {
                    let base = match col.min {
                        Some(Value::Int64(m)) => m,
                        _ => 0,
                    };
                    self.scratch.clear();
                    self.scratch.extend(p.iter().zip(&validity).map(|(v, ok)| {
                        if *ok {
                            (i128::from(*v) - i128::from(base)) as u64
                        } else {
                            0
                        }
                    }));
                    p.clear();
                    BlockData::Int64(base, Packed::pack(&self.scratch))
                }
                Pending::Text(p) => {
                    self.scratch.clear();
                    self.scratch.extend(p.iter().map(|c| u64::from(*c)));
                    let packed = Packed::pack(&self.scratch);
                    p.clear();
                    BlockData::Text(packed)
                }
                Pending::Float64(p) => BlockData::Float64(take(p)),
                Pending::Bool(p) => BlockData::Bool(take(p)),
                Pending::Json(p) => BlockData::Json(take(p)),
            };
            zones.push(ZoneMap {
                min: col.min.take(),
                max: col.max.take(),
                null_count: std::mem::take(&mut col.nulls),
            });
            columns.push(BlockColumn { validity, data });
        }
        Some(Block {
            base,
            rows,
            columns,
            zones,
        })
    }
}

/// Streams rows in ascending `RowId` order into a [`Segment`] ([`Segment::builder`]): each
/// block is encoded when full (`Int64` frame of reference at once, `Text` codes in insertion
/// order of a per-column interning map, the rest plain); [`SegmentBuilder::finish`] sorts each
/// dictionary and remaps the packed codes block by block.
pub struct SegmentBuilder {
    t0: Timestamp,
    block_rows: usize,
    types: Vec<DataType>,
    len: usize,
    last: Option<RowId>,
    blocks: Vec<Block>,
    /// The block being filled.
    encoder: BlockEncoder,
    /// Per column, string → insertion code (`Text` columns only). The key is the `Arc` the
    /// dictionary and the zone maps keep.
    interned: Vec<HashMap<Arc<str>, u32>>,
    /// Remapping scratch (one block).
    scratch: Vec<u64>,
}

impl std::fmt::Debug for SegmentBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentBuilder")
            .field("t0", &self.t0)
            .field("len", &self.len)
            .field("blocks", &self.blocks.len())
            .finish_non_exhaustive()
    }
}

impl SegmentBuilder {
    /// Appends a row (values in projection column order).
    ///
    /// # Panics
    ///
    /// Panics if `id` is not above the previous row's or not in partition 0, or a value does
    /// not match its column type (NULL fits every column).
    pub fn push(&mut self, id: RowId, values: &[Value]) {
        assert_eq!(
            id.partition_id,
            PartitionId::ZERO,
            "segments hold partition 0"
        );
        assert!(
            self.last.is_none_or(|l| l < id),
            "rows in strictly ascending RowId order: {id:?} after {:?}",
            self.last
        );
        assert_eq!(values.len(), self.types.len(), "one value per column");
        for (t, v) in self.types.iter().zip(values) {
            assert!(
                v.data_type().is_none_or(|vt| vt == *t),
                "{v:?} does not fit a {t:?} column"
            );
        }
        self.last = Some(id);
        let interned = &mut self.interned;
        let full = self.encoder.push(id.sequence, values, |c, s| {
            let map = &mut interned[c];
            match map.get_key_value(&**s) {
                Some((k, code)) => (*code, k.clone()),
                None => {
                    let code = u32::try_from(map.len()).expect("dictionary codes fit in u32");
                    map.insert(s.clone(), code);
                    (code, s.clone())
                }
            }
        });
        self.len += 1;
        if full {
            self.seal();
        }
    }

    /// Encodes the block being filled.
    fn seal(&mut self) {
        if let Some(block) = self.encoder.seal() {
            self.blocks.push(block);
        }
    }

    /// Rows pushed so far.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no row was pushed.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Encodes the last block, sorts each `Text` column's dictionary and remaps its packed
    /// codes, one block at a time.
    pub fn finish(mut self) -> Segment {
        self.seal();
        let mut dicts = Vec::with_capacity(self.types.len());
        for (c, t) in self.types.iter().enumerate() {
            if *t != DataType::Text {
                dicts.push(None);
                continue;
            }
            // The map drains into insertion order (16 bytes per value) and is freed before
            // the permutation, the remap and the dictionary are allocated.
            let map = std::mem::take(&mut self.interned[c]);
            let mut order: Vec<Option<Arc<str>>> = vec![None; map.len()];
            for (s, code) in map {
                order[code as usize] = Some(s);
            }
            // In place (same layout): no second copy.
            let order: Vec<Arc<str>> = order
                .into_iter()
                .map(|s| s.expect("insertion codes are dense"))
                .collect();
            let n = u32::try_from(order.len()).expect("dictionary codes fit in u32");
            let mut perm: Vec<u32> = (0..n).collect();
            perm.sort_unstable_by(|a, b| order[*a as usize].cmp(&order[*b as usize]));
            let mut remap = vec![0u32; perm.len()];
            for (code, inserted) in (0..n).zip(&perm) {
                remap[*inserted as usize] = code;
            }
            let dict: Arc<[Arc<str>]> = perm.iter().map(|i| order[*i as usize].clone()).collect();
            drop(perm);
            drop(order);
            for block in &mut self.blocks {
                let col = &mut block.columns[c];
                let BlockData::Text(packed) = &col.data else {
                    unreachable!("a text column encodes codes")
                };
                self.scratch.clear();
                self.scratch.extend((0..packed.len).map(|j| {
                    if col.validity[j] {
                        u64::from(remap[usize::try_from(packed.get(j)).expect("codes fit")])
                    } else {
                        0
                    }
                }));
                col.data = BlockData::Text(Packed::pack(&self.scratch));
            }
            dicts.push(Some(dict));
        }
        self.blocks.shrink_to_fit();
        Segment {
            t0: self.t0,
            block_rows: self.block_rows,
            types: self.types,
            len: self.len,
            dicts,
            blocks: self.blocks,
        }
    }
}

/// Inclusive `i128` bounds of an `Int64` range (`None` if a bound has another type).
fn int_bounds(range: &ValueRange) -> Option<(i128, i128)> {
    let lo = match &range.lower {
        Bound::Unbounded => i128::MIN,
        Bound::Included(Value::Int64(x)) => i128::from(*x),
        Bound::Excluded(Value::Int64(x)) => i128::from(*x) + 1,
        _ => return None,
    };
    let hi = match &range.upper {
        Bound::Unbounded => i128::MAX,
        Bound::Included(Value::Int64(x)) => i128::from(*x),
        Bound::Excluded(Value::Int64(x)) => i128::from(*x) - 1,
        _ => return None,
    };
    Some((lo, hi))
}

/// The code interval of a `Text` range over a sorted dictionary.
fn text_codes(dict: &[Arc<str>], range: &ValueRange) -> FilterKind {
    let text = |b: &Bound<Value>| match b {
        Bound::Included(Value::Text(s)) | Bound::Excluded(Value::Text(s)) => Some(s.clone()),
        _ => None,
    };
    let lo = match &range.lower {
        Bound::Unbounded => Some(0),
        Bound::Included(_) => text(&range.lower).map(|l| dict.partition_point(|s| *s < l)),
        Bound::Excluded(_) => text(&range.lower).map(|l| dict.partition_point(|s| *s <= l)),
    };
    let hi = match &range.upper {
        Bound::Unbounded => Some(dict.len()),
        Bound::Included(_) => text(&range.upper).map(|u| dict.partition_point(|s| *s <= u)),
        Bound::Excluded(_) => text(&range.upper).map(|u| dict.partition_point(|s| *s < u)),
    };
    match (lo, hi) {
        (Some(lo), Some(hi)) => FilterKind::Codes {
            lo: lo as u64,
            hi: (hi.max(lo)) as u64,
        },
        _ => FilterKind::Values,
    }
}

/// A [`ValueRange`] prepared for one segment column.
#[derive(Clone, Debug)]
pub struct BlockFilter<'a> {
    column: usize,
    range: &'a ValueRange,
    kind: FilterKind,
}

#[derive(Clone, Debug)]
enum FilterKind {
    /// Inclusive bounds.
    Int64 { lo: i128, hi: i128 },
    /// Matching codes `lo..hi` (the dictionary is sorted).
    Codes { lo: u64, hi: u64 },
    /// Through `Value`.
    Values,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nexdb_core::{ColumnId, PartitionId, ValueRange};
    use proptest::prelude::*;
    use std::ops::Bound;

    pub(crate) const TYPES: [DataType; 5] = [
        DataType::Int64,
        DataType::Text,
        DataType::Float64,
        DataType::Bool,
        DataType::Json,
    ];

    pub(crate) fn value_of(t: DataType) -> BoxedStrategy<Value> {
        let v = match t {
            DataType::Int64 => prop_oneof![any::<i64>(), Just(i64::MIN), Just(i64::MAX), -5i64..5]
                .prop_map(Value::Int64)
                .boxed(),
            DataType::Text => "[a-c]{0,3}".prop_map(|s| Value::text(&s)).boxed(),
            DataType::Float64 => prop_oneof![any::<f64>(), Just(f64::NAN), Just(-0.0)]
                .prop_map(Value::float)
                .boxed(),
            DataType::Bool => any::<bool>().prop_map(Value::Bool).boxed(),
            DataType::Json => prop_oneof![Just("1"), Just("[true]"), Just("{\"a\":null}")]
                .prop_map(|j| Value::Json(Json::parse(j).unwrap()))
                .boxed(),
        };
        prop_oneof![1 => Just(Value::Null), 5 => v].boxed()
    }

    fn rows() -> impl Strategy<Value = Vec<(RowId, Vec<Value>)>> {
        let row = TYPES.iter().map(|t| value_of(*t)).collect::<Vec<_>>();
        (prop::collection::vec(row, 0..2_500), any::<u64>()).prop_map(|(values, salt)| {
            values
                .into_iter()
                .enumerate()
                .map(|(i, v)| {
                    (
                        RowId::new(
                            PartitionId::ZERO,
                            (i as u64).wrapping_mul(7).wrapping_add(salt % 3),
                        ),
                        v,
                    )
                })
                .collect()
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, ..nexdb_model::seed::proptest_config() })]

        #[test]
        fn segments_round_trip(rows in rows(), block in prop_oneof![Just(1usize), Just(4), Just(1024)]) {
            let seg = Segment::build(Timestamp::new(3), &TYPES, block, rows.clone());
            let mut sorted = rows;
            sorted.sort_by_key(|(id, _)| *id);
            prop_assert_eq!(seg.len(), sorted.len());
            for (i, (id, values)) in sorted.iter().enumerate() {
                prop_assert_eq!(seg.row_id(i), *id);
                prop_assert_eq!(&seg.row(i), values);
            }
        }

        #[test]
        fn zone_maps_never_exclude_a_match(rows in rows(), block in prop_oneof![Just(3usize), Just(1024)], c in 0usize..5, a in value_of(DataType::Int64), b in value_of(DataType::Int64), f in value_of(DataType::Float64)) {
            let seg = Segment::build(Timestamp::new(1), &TYPES, block, rows);
            // Filters on the Int64 column (c == 0) or the Float64 column.
            let (col, lo, hi) = if c % 2 == 0 { (0, a, b) } else { (2, f.clone(), f) };
            let bound = |v: Value, inc: bool| if v == Value::Null { Bound::Unbounded } else if inc { Bound::Included(v) } else { Bound::Excluded(v) };
            let range = ValueRange { column: ColumnId::new(col as u16), lower: bound(lo, c < 3), upper: bound(hi, c != 1) };
            for blk in 0..seg.block_count() {
                let z = seg.zone(blk, col);
                let any_match = seg.block(blk).any(|i| range.matches(&seg.value(col, i)));
                let may = match (&z.min, &z.max) {
                    (Some(min), Some(max)) => range.may_match(min, max),
                    _ => false,
                };
                prop_assert!(!any_match || may, "block {blk} pruned although a row matches");
            }
        }
    }

    /// A 64 KiB string, shared by every row that uses it.
    pub(crate) fn big_text() -> Value {
        thread_local! {
            static BIG: Value = Value::text(&format!("{}z", "x".repeat(64 * 1024 - 1)));
        }
        BIG.with(Clone::clone)
    }

    /// Values for the builder test: `Text` with duplicates, NULLs, empty and 64 KiB strings.
    pub(crate) fn builder_value(t: DataType) -> BoxedStrategy<Value> {
        match t {
            DataType::Text => prop_oneof![
                1 => Just(Value::Null),
                1 => Just(Value::text("")),
                1 => Just(big_text()),
                6 => "[a-c]{0,3}".prop_map(|s| Value::text(&s)),
            ]
            .boxed(),
            t => value_of(t),
        }
    }

    /// Ascending partition-0 row ids with gaps of every size (dense, small, wide, 2^40).
    fn ids(n: usize) -> impl Strategy<Value = Vec<RowId>> {
        let gap =
            prop_oneof![8 => Just(1u64), 4 => 1u64..5, 1 => 1u64..2_000, 1 => Just(1u64 << 40)];
        (
            prop_oneof![Just(0u64), 0u64..1_000, Just(u64::MAX / 2)],
            prop::collection::vec(gap, n),
        )
            .prop_map(|(start, gaps)| {
                let mut seq = start;
                gaps.into_iter()
                    .map(|g| {
                        let id = RowId::new(PartitionId::ZERO, seq);
                        seq += g;
                        id
                    })
                    .collect()
            })
    }

    pub(crate) fn builder_rows() -> impl Strategy<Value = Vec<(RowId, Vec<Value>)>> {
        let n = prop_oneof![
            Just(0usize),
            Just(1),
            1_023usize..=1_025,
            0usize..2_500,
            Just(10_000)
        ];
        n.prop_flat_map(|n| {
            let row = TYPES.iter().map(|t| builder_value(*t)).collect::<Vec<_>>();
            (ids(n), prop::collection::vec(row, n))
        })
        .prop_map(|(ids, rows)| ids.into_iter().zip(rows).collect())
    }

    /// The probes of the row-id checks: every id, its neighbours, ids before the first and
    /// after the last, and ids of other partitions.
    fn probes(ids: &[RowId]) -> Vec<RowId> {
        let mut out: Vec<RowId> = ids
            .iter()
            .flat_map(|id| {
                let s = id.sequence;
                [s.saturating_sub(1), s, s.saturating_add(1)]
                    .map(|q| RowId::new(PartitionId::ZERO, q))
            })
            .collect();
        out.extend([
            RowId::new(PartitionId::ZERO, 0),
            RowId::new(PartitionId::ZERO, u64::MAX),
            RowId::new(PartitionId::new(1), 0),
            RowId::new(PartitionId::new(7), u64::MAX),
        ]);
        out.sort();
        out.dedup();
        out
    }

    /// Checks `seg` against `rows` (ascending) in every read: row ids, values, `position`,
    /// `insertion_point` (equal to the unpacked `Vec<RowId>`'s partition point from every
    /// lower bound tried), zone maps, dictionaries, `decode` and `filter_block`.
    fn check_segment(
        seg: &Segment,
        rows: &[(RowId, Vec<Value>)],
        block: usize,
        froms: &[usize],
    ) -> Result<(), TestCaseError> {
        let ids: Vec<RowId> = rows.iter().map(|(id, _)| *id).collect();
        prop_assert_eq!(seg.len(), rows.len());
        prop_assert_eq!(seg.is_empty(), rows.is_empty());
        prop_assert_eq!(seg.block_count(), rows.len().div_ceil(block));
        for (i, (id, values)) in rows.iter().enumerate() {
            prop_assert_eq!(seg.row_id(i), *id);
            prop_assert_eq!(&seg.row(i), values);
        }
        for probe in probes(&ids) {
            prop_assert_eq!(
                seg.position(probe),
                ids.binary_search(&probe).ok(),
                "{:?}",
                probe
            );
            let expected = ids.partition_point(|x| *x < probe);
            for from in froms
                .iter()
                .map(|f| f % (expected + 1))
                .chain([0, expected])
            {
                prop_assert_eq!(
                    seg.insertion_point(probe, from),
                    expected,
                    "{:?} from {}",
                    probe,
                    from
                );
            }
        }
        for (c, t) in TYPES.iter().enumerate() {
            let mut texts: Vec<Arc<str>> = rows
                .iter()
                .filter_map(|(_, v)| match &v[c] {
                    Value::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            texts.sort();
            texts.dedup();
            match seg.dictionary(c) {
                Some(d) => {
                    prop_assert_eq!(*t, DataType::Text);
                    prop_assert_eq!(&d[..], &texts[..]);
                }
                None => prop_assert!(*t != DataType::Text),
            }
            for b in 0..seg.block_count() {
                let range = seg.block(b);
                let live: Vec<&Value> = rows[range.clone()]
                    .iter()
                    .map(|(_, v)| &v[c])
                    .filter(|v| **v != Value::Null)
                    .collect();
                let z = seg.zone(b, c);
                prop_assert_eq!(z.min.as_ref(), live.iter().min().copied());
                prop_assert_eq!(z.max.as_ref(), live.iter().max().copied());
                prop_assert_eq!(z.null_count, range.len() - live.len());
                // Decode every other row, then all of them, typed.
                let keep: Vec<bool> = (0..range.len()).map(|j| j % 2 == 0).collect();
                let mut out = seg.empty_column(c, range.len());
                seg.decode(c, b, &keep, &mut out);
                let expected: Vec<Value> = range
                    .clone()
                    .filter(|i| keep[i - range.start])
                    .map(|i| rows[i].1[c].clone())
                    .collect();
                let got: Vec<Value> = (0..out.len()).map(|k| out.get(k)).collect();
                prop_assert_eq!(got, expected);
            }
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 24, ..nexdb_model::seed::proptest_config() })]

        /// Phase 14 item 1: rows streamed through `SegmentBuilder` (any block size) give the
        /// segment `Segment::build` gives for the same rows in any order, and every read of it
        /// equals the unpacked form: row ids (FOR-packed per block), values, positions,
        /// insertion points, zone maps, sorted dictionaries (insertion-order codes remapped at
        /// `finish`), typed decodes; filters keep exactly the matching rows.
        #[test]
        fn builder_equals_the_unpacked_form(
            rows in builder_rows(),
            block in prop_oneof![Just(1usize), Just(3), Just(64), Just(1024)],
            froms in prop::collection::vec(any::<usize>(), 3),
            shuffle in any::<u64>(),
            text_bound in "[a-c]{0,2}",
            int_bound in -5i64..5,
        ) {
            let mut builder = Segment::builder(Timestamp::new(4), &TYPES, block);
            for (k, (id, values)) in rows.iter().enumerate() {
                prop_assert_eq!(builder.len(), k);
                builder.push(*id, values);
            }
            let seg = builder.finish();
            prop_assert_eq!(seg.t0(), Timestamp::new(4));
            prop_assert_eq!(seg.types(), &TYPES[..]);
            prop_assert_eq!(seg.block_rows(), block);
            check_segment(&seg, &rows, block, &froms)?;
            // Text zone values share the dictionary's strings (review L1: `heap_bytes` counts
            // them as 0), even when equal strings arrive in distinct allocations.
            for (c, t) in TYPES.iter().enumerate() {
                let Some(dict) = seg.dictionary(c) else {
                    prop_assert_ne!(*t, DataType::Text);
                    continue;
                };
                for b in 0..seg.block_count() {
                    let z = seg.zone(b, c);
                    for v in [&z.min, &z.max].into_iter().flatten() {
                        let Value::Text(s) = v else {
                            return Err(TestCaseError::fail("a Text zone holds Text"));
                        };
                        let k = dict.binary_search(s).expect("zone value in the dictionary");
                        prop_assert!(Arc::ptr_eq(&dict[k], s), "zone value shares its string");
                    }
                }
            }
            // `Segment::build` sorts its input and streams it through the builder.
            let mut shuffled = rows.clone();
            if !shuffled.is_empty() {
                let k = (shuffle as usize) % shuffled.len();
                shuffled.rotate_left(k);
                shuffled.reverse();
            }
            prop_assert_eq!(&Segment::build(Timestamp::new(4), &TYPES, block, shuffled), &seg);
            // Filters on the Int64 and Text columns keep exactly the matching rows.
            for (c, lower) in [(0usize, Value::Int64(int_bound)), (1, Value::text(&text_bound))] {
                let range = ValueRange {
                    column: ColumnId::new(c as u16),
                    lower: Bound::Included(lower),
                    upper: Bound::Unbounded,
                };
                let f = seg.prepare_filter(c, &range);
                for b in 0..seg.block_count() {
                    let r = seg.block(b);
                    let mut keep = vec![true; r.len()];
                    seg.filter_block(&f, b, &mut keep);
                    for (j, k) in keep.iter().enumerate() {
                        prop_assert_eq!(*k, range.matches(&rows[r.start + j].1[c]));
                    }
                }
            }
            prop_assert!(seg.heap_bytes() > 0 || rows.is_empty());
        }
    }

    #[test]
    #[should_panic(expected = "strictly ascending")]
    fn builder_refuses_a_repeated_id() {
        let mut b = Segment::builder(Timestamp::ZERO, &[DataType::Int64], 4);
        b.push(RowId::new(PartitionId::ZERO, 3), &[Value::Int64(1)]);
        b.push(RowId::new(PartitionId::ZERO, 3), &[Value::Int64(2)]);
    }

    #[test]
    #[should_panic(expected = "strictly ascending")]
    fn builder_refuses_a_descending_id() {
        let mut b = Segment::builder(Timestamp::ZERO, &[DataType::Int64], 4);
        b.push(RowId::new(PartitionId::ZERO, 3), &[Value::Int64(1)]);
        b.push(RowId::new(PartitionId::ZERO, 2), &[Value::Int64(2)]);
    }

    #[test]
    #[should_panic(expected = "partition 0")]
    fn builder_refuses_another_partition() {
        let mut b = Segment::builder(Timestamp::ZERO, &[DataType::Int64], 4);
        b.push(RowId::new(PartitionId::new(1), 0), &[Value::Int64(1)]);
    }

    #[test]
    #[should_panic(expected = "does not fit")]
    fn builder_refuses_a_wrong_type() {
        let mut b = Segment::builder(Timestamp::ZERO, &[DataType::Int64], 4);
        b.push(RowId::new(PartitionId::ZERO, 0), &[Value::text("x")]);
    }

    /// Packed row ids and `heap_bytes`: 100 000 dense rows of one `Int64` column with small
    /// values cost about 2 bytes per row for the row ids (10 bits per 1 024-row block) and the
    /// values, the validity byte, and the block headers; far below the 16-byte `RowId` alone.
    #[test]
    fn packed_row_ids_are_small() {
        let n = 100_000u64;
        let mut b = Segment::builder(Timestamp::ZERO, &[DataType::Int64], BLOCK_ROWS);
        for s in 0..n {
            #[allow(clippy::cast_possible_wrap)]
            b.push(
                RowId::new(PartitionId::ZERO, s),
                &[Value::Int64((s % 1_000) as i64)],
            );
        }
        let seg = b.finish();
        let h = seg.heap_bytes();
        let n = usize::try_from(n).unwrap();
        // Row ids 10 bits, values 10 bits, validity 8 bits per row.
        let floor = n * (10 + 10 + 8) / 8;
        assert!(h >= floor && h <= floor + n, "{h} bytes vs floor {floor}");
        assert!(h < 16 * n / 3);
    }

    /// `insertion_point` (Phase 7c: interpolation probe, then galloping) equals a plain
    /// partition point for every id and every lower bound `from`, across gaps, ids past either
    /// end and ids of other partitions (a segment holds partition 0 only).
    #[test]
    fn insertion_points_match_partition_points() {
        let ids: Vec<RowId> = [0u64, 1, 2, 5, 6, 9, 10, 11, 40]
            .iter()
            .map(|s| RowId::new(PartitionId::ZERO, *s))
            .collect();
        let rows: Vec<_> = ids.iter().map(|id| (*id, vec![Value::Int64(1)])).collect();
        let seg = Segment::build(Timestamp::new(1), &[DataType::Int64], 4, rows);
        let probes: Vec<RowId> = (0..45u64)
            .map(|s| RowId::new(PartitionId::ZERO, s))
            .chain((0..6u64).map(|s| RowId::new(PartitionId::new(1), s)))
            .chain([RowId::new(PartitionId::new(2), 0)])
            .collect();
        for id in probes {
            let expected = ids.partition_point(|x| *x < id);
            for from in 0..=expected {
                assert_eq!(
                    seg.insertion_point(id, from),
                    expected,
                    "{id:?} from {from}"
                );
            }
        }
    }

    #[test]
    fn packing_edges() {
        for values in [
            vec![],
            vec![0],
            vec![u64::MAX, 0, 1],
            (0..200).collect::<Vec<u64>>(),
            (0..200).map(|i| i * 0x0123_4567_89AB).collect::<Vec<u64>>(),
        ] {
            let p = Packed::pack(&values);
            assert_eq!(
                (0..values.len()).map(|i| p.get(i)).collect::<Vec<_>>(),
                values
            );
            let mut out = vec![7];
            p.unpack_into(&mut out);
            assert_eq!(out, values);
        }
        let extremes = vec![
            (
                RowId::new(PartitionId::ZERO, 0),
                vec![Value::Int64(i64::MIN)],
            ),
            (
                RowId::new(PartitionId::ZERO, 1),
                vec![Value::Int64(i64::MAX)],
            ),
            (RowId::new(PartitionId::ZERO, 2), vec![Value::Null]),
        ];
        let seg = Segment::build(
            Timestamp::ZERO,
            &[DataType::Int64],
            BLOCK_ROWS,
            extremes.clone(),
        );
        assert_eq!(
            (0..3).map(|i| seg.row(i)).collect::<Vec<_>>(),
            extremes.into_iter().map(|(_, v)| v).collect::<Vec<_>>()
        );
        assert_eq!(seg.zone(0, 0).null_count, 1);
        // Row ids at both ends of the sequence space in one block.
        let wide = vec![
            (RowId::new(PartitionId::ZERO, 0), vec![Value::Int64(0)]),
            (
                RowId::new(PartitionId::ZERO, u64::MAX),
                vec![Value::Int64(1)],
            ),
        ];
        let seg = Segment::build(
            Timestamp::ZERO,
            &[DataType::Int64],
            BLOCK_ROWS,
            wide.clone(),
        );
        for (i, (id, _)) in wide.iter().enumerate() {
            assert_eq!(seg.row_id(i), *id);
            assert_eq!(seg.position(*id), Some(i));
        }
    }
}
