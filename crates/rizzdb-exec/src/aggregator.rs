//! Grouped and ungrouped aggregation (`Aggregator`, dense direct-indexed caches, and compact
//! sparse integer groups) over column batches: the kernels both engines fold with.

use std::cmp::Ordering;

use rizzdb_core::ast::{AggFunc, BoundQuery};
use rizzdb_core::{
    Batch, Column, ColumnId, ColumnVec, DataType, F64, PhysicalType, Result, ResultBatch, Value,
};

use crate::distinct::Distinct;
use crate::kernels::{Extremes, Kernel, Layout, SlotTotals, Step, Sums, accumulate, cmp_slots};
use crate::kernels::{Moves, emit, order_rows, top_rows_by};

/// A typed `Int64` output column; NULL where `validity` is false.
fn int_column(values: Vec<i64>, validity: Vec<bool>) -> Column {
    Column::new(ColumnVec::Int64(values), validity)
}

/// A typed `Float64` output column; NULL where `validity` is false.
fn float_column(values: impl Iterator<Item = f64>, validity: Vec<bool>) -> Column {
    Column::new(ColumnVec::Float64(values.map(F64::new).collect()), validity)
}

/// Whether `p` is one of the 64-bit-widening signed integer physical types (`I16`, `I32`, `I64`).
#[inline]
fn is_int_physical(p: PhysicalType) -> bool {
    matches!(p, PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64)
}

/// Whether `col` stores an `Int16`, `Int32`, or `Int64` vector.
#[inline]
fn is_int_col(col: &Column) -> bool {
    matches!(
        col.data(),
        ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_)
    )
}

/// Whether slot `g` of an integer column `col` equals `x`.
#[inline]
fn int_slot_eq(col: &Column, g: usize, x: i64) -> bool {
    match col.data() {
        ColumnVec::Int16(v) => i64::from(v[g]) == x,
        ColumnVec::Int32(v) => i64::from(v[g]) == x,
        ColumnVec::Int64(v) => v[g] == x,
        _ => false,
    }
}

/// Constructs a typed [`Value`] for an `I16`, `I32`, or `I64` column key from widened `i64`.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn int_key_value(dt: DataType, x: i64) -> Value {
    match dt.physical() {
        PhysicalType::I16 => Value::from_physical(dt, rizzdb_core::Physical::I16(x as i16)),
        PhysicalType::I32 => Value::from_physical(dt, rizzdb_core::Physical::I32(x as i32)),
        _ => Value::from_physical(dt, rizzdb_core::Physical::I64(x)),
    }
}

/// Appends a non-NULL integer key `x` to an `Int16`, `Int32`, or `Int64` key column.
#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_int_key(col: &mut Column, x: i64) {
    match col.data_type().physical() {
        PhysicalType::I16 | PhysicalType::I32 => col.push(&int_key_value(col.data_type(), x)),
        _ => col.push_i64(x),
    }
}

/// Borrows `&[i64]` directly for `Int64` or widens `Int16`/`Int32` into reusable L1-hot `scratch`.
#[inline]
fn borrow_or_widen_int<'a>(col: &'a Column, scratch: &'a mut Vec<i64>) -> Option<&'a [i64]> {
    match col.data() {
        ColumnVec::Int64(v) => Some(v.as_slice()),
        ColumnVec::Int32(v) => {
            scratch.clear();
            scratch.extend(v.iter().map(|&x| i64::from(x)));
            Some(scratch.as_slice())
        }
        ColumnVec::Int16(v) => {
            scratch.clear();
            scratch.extend(v.iter().map(|&x| i64::from(x)));
            Some(scratch.as_slice())
        }
        _ => None,
    }
}

/// A dictionary column's entries (`Dict::dict`).
pub type DictEntries = std::sync::Arc<[std::sync::Arc<str>]>;

/// A dictionary's codes as key texts: per code seen in a valid row, its part of a key's hash
/// and its one string ([`Aggregator::strings`]).
#[derive(Clone)]
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct CodeTexts {
    dict: DictEntries,
    hashes: Vec<u64>,
    strings: Vec<Option<std::sync::Arc<str>>>,
}

/// Maximum flat table size for dense group-ID lookup caches (`<= 256 KiB` of `u32`s).
const DENSE_GROUP_MAX: usize = 65_536;

/// Dense direct-indexed group cache for one integer key column (when `Kernel` does not apply,
/// such as grouped `MIN`/`MAX` or `Float64` `SUM`/`AVG`).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct DenseIntGroups {
    base: i64,
    groups: Vec<u32>,
}

/// Dense 2D direct-indexed group cache for a `(Int, Dict)` or `(Dict, Int)` key pair.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct DensePairGroups {
    base: i64,
    int_span: usize,
    dict: DictEntries,
    groups: Vec<u32>,
}

/// Dense 2D direct-indexed group cache for an `(Int, Int)` key pair.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct DenseIntPairGroups {
    base0: i64,
    span0: usize,
    base1: i64,
    span1: usize,
    groups: Vec<u32>,
}

/// At most one dense direct-indexed group lookup cache is active for a given `GROUP BY` shape.
#[derive(Default)]
enum DenseGroups {
    #[default]
    None,
    /// One dictionary key column: last batch's dictionary (sorted and distinct) and per-code group.
    Dict(DictEntries, Vec<u32>),
    /// One integer key column (`Int16`, `Int32`, or `Int64`).
    Int(DenseIntGroups),
    /// Two-key `(Int, Dict)` or `(Dict, Int)`.
    IntDict(DensePairGroups),
    /// Two-key `(Int, Int)`.
    IntInt(DenseIntPairGroups),
}

/// The state of an aggregation folded batch by batch: per group (keyed by its `GROUP BY`
/// values; one group without `GROUP BY`) the row count, per aggregate the typed sums and the
/// running `MIN`/`MAX`. Folding the batches of a scan in order equals aggregating their
/// concatenation in one batch: sums add in row order, and the running extremes keep the first
/// minimum and the last maximum, as `Iterator::min`/`max` do.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub struct Aggregator<'q> {
    q: &'q BoundQuery,
    mem: &'q crate::meter::Meter<'q>,
    /// The groups by the hash of their keys ([`crate::kernels::key_hash`]). Group indexes
    /// are in first-seen order.
    table: crate::kernels::GroupTable,
    /// One string for each text a key column of dictionary codes has given
    /// ([`Aggregator::groups_by_hash`]): keys pushed from there hold these, so a row's key
    /// and a group's are one text when they are one pointer, without reading the text.
    strings: std::collections::HashSet<
        std::sync::Arc<str>,
        std::hash::BuildHasherDefault<crate::kernels::FxHasher>,
    >,
    /// Per key column, what `groups_by_hash` knows of the codes of the last dictionary it
    /// saw there, kept while batches bring that dictionary.
    code_texts: Vec<Option<CodeTexts>>,
    /// The last batch grouped on its own held mostly groups of one row: the rows of the
    /// batches after it are looked up in `table` one by one, without the batch's grouping.
    direct: bool,
    /// Dense direct-indexed group lookup cache for the query's `GROUP BY` key shape.
    dense: DenseGroups,
    /// Reusable per-batch group-index scratch buffer to avoid per-batch allocation.
    group_buf: Vec<u32>,
    /// Reusable per-batch `i64` widening buffers for `Int16`/`Int32` key columns.
    key_i64_buf: [Vec<i64>; 2],
    /// Reusable per-batch `i64` widening buffers for `Int16`/`Int32` summed kernel inputs.
    sum_i64_bufs: Vec<Vec<i64>>,
    /// Per `GROUP BY` column, the groups' keys (a slot per group, the output's type).
    keys: Vec<Column>,
    counts: Vec<usize>,
    /// Per aggregate, per group (`COUNT(col)`, `SUM`, `AVG`).
    sums: Vec<Vec<Sums>>,
    /// Per aggregate, per group (`MIN`, `MAX`, typed per input column).
    extremes: Vec<Extremes>,
    /// Per aggregate: the values a `DISTINCT` one has seen (empty for another).
    distinct: Vec<Distinct>,
    /// The typed kernel, when the query's shape allows it (no key or one integer key;
    /// only `COUNT`, and `SUM`/`AVG` of integer inputs), merged at `finish`.
    kernel: Option<Kernel>,
    /// The aggregates the kernel sums (`SUM`, `AVG`), in kernel order.
    summed: Vec<usize>,
    /// The kernel's columns, fixed per query (no per-batch setup): the
    /// summed inputs in kernel order, and every aggregated column once (its NULL check).
    summed_columns: Vec<ColumnId>,
    counted_columns: Vec<ColumnId>,
    /// The kernel's shape for keys beyond its span ([`SparseGroups`]).
    sparse: SparseGroups,
}

/// Multiplicative mix hash of one `i64` key for [`SparseGroups`].
#[inline]
fn sparse_hash(key: i64) -> usize {
    let mut h = key as u64;
    h ^= h >> 32;
    h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= h >> 32;
    #[allow(clippy::cast_possible_truncation)]
    let out = h as usize;
    out
}

/// 16-byte single-cache-line group entry for `COUNT`-only sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot).
#[derive(Clone, Copy, Default)]
struct SparseSlot0 {
    key: i64,
    rows: u64,
}

/// 32-byte single-cache-line group entry for 1-sum sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot; two entries share one 64-byte cache line).
#[derive(Clone, Copy, Default)]
struct SparseSlot1 {
    key: i64,
    rows: u64,
    sum: i128,
}

/// 48-byte single-cache-line group entry for 2-sum sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot).
#[derive(Clone, Copy, Default)]
struct SparseSlot2 {
    key: i64,
    rows: u64,
    sums: [i128; 2],
}

/// Typed groups for one `I64` key whose values span more than the kernel's dense window
/// ([`MAX_SPAN`]). For 0, 1, or 2 summed columns, key, row count, and exact `i128` sums live
/// together in one 16-, 32-, or 48-byte flat open-addressing slot (`rows == 0` empty sentinel) so
/// each input row touches a single cache line with 64-ahead prefetch.
#[derive(Default)]
enum SparseGroups {
    #[default]
    Empty,
    Zero {
        slots: Vec<SparseSlot0>,
        len: usize,
        charged: usize,
    },
    One {
        slots: Vec<SparseSlot1>,
        len: usize,
        charged: usize,
    },
    Two {
        slots: Vec<SparseSlot2>,
        len: usize,
        charged: usize,
    },
    Many {
        slot_of: std::collections::HashMap<i64, u32, std::hash::BuildHasherDefault<KeyHasher>>,
        keys: Vec<i64>,
        rows: Vec<u64>,
        sums: Vec<Vec<i128>>,
        charged: usize,
    },
}

/// A multiplicative hash of one `i64` key (`SparseGroups::Many`; order is never read).
#[derive(Default)]
struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_i64(&mut self, v: i64) {
        self.0 = (v as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl SparseGroups {
    /// Bytes already charged to `crate::budget` by this sparse table.
    fn charged(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Zero { charged, .. }
            | Self::One { charged, .. }
            | Self::Two { charged, .. }
            | Self::Many { charged, .. } => *charged,
        }
    }

    /// Raises `*charged` to at least `target` via `crate::budget::charge`; returns `false` if the
    /// query's memory pool has been exceeded so callers stop allocating immediately.
    #[inline]
    fn charge_to(mem: &crate::meter::Meter<'_>, charged: &mut usize, target: usize) -> bool {
        if target > *charged {
            let delta = target - *charged;
            mem.charge(delta);
            *charged = target;
            return mem.check().is_ok();
        }
        true
    }

    fn grow_zero(
        mem: &crate::meter::Meter<'_>,
        slots: &mut Vec<SparseSlot0>,
        charged: &mut usize,
    ) -> bool {
        let cap = (slots.len() * 2).max(1024);
        if !Self::charge_to(
            mem,
            charged,
            cap.saturating_mul(std::mem::size_of::<SparseSlot0>()),
        ) {
            return false;
        }
        let mask = cap - 1;
        let mut next = vec![SparseSlot0::default(); cap];
        for s in slots.iter() {
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
        true
    }

    fn grow_one(
        mem: &crate::meter::Meter<'_>,
        slots: &mut Vec<SparseSlot1>,
        charged: &mut usize,
    ) -> bool {
        let cap = (slots.len() * 2).max(1024);
        if !Self::charge_to(
            mem,
            charged,
            cap.saturating_mul(std::mem::size_of::<SparseSlot1>()),
        ) {
            return false;
        }
        let mask = cap - 1;
        let mut next = vec![SparseSlot1::default(); cap];
        for s in slots.iter() {
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
        true
    }

    fn grow_two(
        mem: &crate::meter::Meter<'_>,
        slots: &mut Vec<SparseSlot2>,
        charged: &mut usize,
    ) -> bool {
        let cap = (slots.len() * 2).max(1024);
        if !Self::charge_to(
            mem,
            charged,
            cap.saturating_mul(std::mem::size_of::<SparseSlot2>()),
        ) {
            return false;
        }
        let mask = cap - 1;
        let mut next = vec![SparseSlot2::default(); cap];
        for s in slots.iter() {
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
        true
    }

    fn merge_zero(
        mem: &crate::meter::Meter<'_>,
        slots: &mut Vec<SparseSlot0>,
        len: &mut usize,
        charged: &mut usize,
        key: i64,
        rows: u64,
    ) -> bool {
        if (*len + 1) * 2 >= slots.len() && !Self::grow_zero(mem, slots, charged) {
            return false;
        }
        let mask = slots.len() - 1;
        let mut idx = sparse_hash(key) & mask;
        loop {
            let s = &mut slots[idx];
            if s.rows == 0 {
                s.key = key;
                s.rows = rows;
                *len += 1;
                return Self::charge_to(
                    mem,
                    charged,
                    (*len).saturating_mul(crate::meter::GROUP_BYTES),
                );
            }
            if s.key == key {
                s.rows += rows;
                return true;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn merge_one(
        mem: &crate::meter::Meter<'_>,
        slots: &mut Vec<SparseSlot1>,
        len: &mut usize,
        charged: &mut usize,
        key: i64,
        rows: u64,
        sum: i128,
    ) -> bool {
        if (*len + 1) * 2 >= slots.len() && !Self::grow_one(mem, slots, charged) {
            return false;
        }
        let mask = slots.len() - 1;
        let mut idx = sparse_hash(key) & mask;
        loop {
            let s = &mut slots[idx];
            if s.rows == 0 {
                s.key = key;
                s.rows = rows;
                s.sum = sum;
                *len += 1;
                return Self::charge_to(
                    mem,
                    charged,
                    (*len).saturating_mul(crate::meter::GROUP_BYTES),
                );
            }
            if s.key == key {
                s.rows += rows;
                s.sum += sum;
                return true;
            }
            idx = (idx + 1) & mask;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_two(
        mem: &crate::meter::Meter<'_>,
        slots: &mut Vec<SparseSlot2>,
        len: &mut usize,
        charged: &mut usize,
        key: i64,
        rows: u64,
        sum0: i128,
        sum1: i128,
    ) -> bool {
        if (*len + 1) * 2 >= slots.len() && !Self::grow_two(mem, slots, charged) {
            return false;
        }
        let mask = slots.len() - 1;
        let mut idx = sparse_hash(key) & mask;
        loop {
            let s = &mut slots[idx];
            if s.rows == 0 {
                s.key = key;
                s.rows = rows;
                s.sums = [sum0, sum1];
                *len += 1;
                return Self::charge_to(
                    mem,
                    charged,
                    (*len).saturating_mul(crate::meter::GROUP_BYTES),
                );
            }
            if s.key == key {
                s.rows += rows;
                s.sums[0] += sum0;
                s.sums[1] += sum1;
                return true;
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Folds rows `from..` of `keys` and the summed columns `inputs`.
    fn fold(
        &mut self,
        mem: &crate::meter::Meter<'_>,
        keys: &[i64],
        inputs: &[&[i64]],
        from: usize,
    ) {
        let tail = &keys[from..];
        if tail.is_empty() {
            return;
        }
        if matches!(self, Self::Empty) {
            *self = match inputs.len() {
                0 => {
                    let mut charged = 0;
                    if !Self::charge_to(
                        mem,
                        &mut charged,
                        1024 * std::mem::size_of::<SparseSlot0>(),
                    ) {
                        return;
                    }
                    Self::Zero {
                        slots: vec![SparseSlot0::default(); 1024],
                        len: 0,
                        charged,
                    }
                }
                1 => {
                    let mut charged = 0;
                    if !Self::charge_to(
                        mem,
                        &mut charged,
                        1024 * std::mem::size_of::<SparseSlot1>(),
                    ) {
                        return;
                    }
                    Self::One {
                        slots: vec![SparseSlot1::default(); 1024],
                        len: 0,
                        charged,
                    }
                }
                2 => {
                    let mut charged = 0;
                    if !Self::charge_to(
                        mem,
                        &mut charged,
                        1024 * std::mem::size_of::<SparseSlot2>(),
                    ) {
                        return;
                    }
                    Self::Two {
                        slots: vec![SparseSlot2::default(); 1024],
                        len: 0,
                        charged,
                    }
                }
                k => Self::Many {
                    slot_of: Default::default(),
                    keys: Vec::new(),
                    rows: Vec::new(),
                    sums: vec![Vec::new(); k],
                    charged: 0,
                },
            };
        }
        match self {
            Self::Empty => unreachable!(),
            Self::Zero {
                slots,
                len,
                charged,
            } => {
                let mut hashes = [0usize; 64];
                for chunk in tail.chunks(64) {
                    if (*len + chunk.len()) * 2 >= slots.len()
                        && !Self::grow_zero(mem, slots, charged)
                    {
                        return;
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(chunk) {
                        *h = sparse_hash(key) & mask;
                    }
                    if slots.len() >= 1 << 14 {
                        let mut seen = 0u64;
                        for &h in &hashes[..chunk.len()] {
                            seen ^= slots[h].rows;
                        }
                        std::hint::black_box(seen);
                    }
                    for (&key, &h) in chunk.iter().zip(&hashes[..chunk.len()]) {
                        let mut idx = h;
                        loop {
                            let s = &mut slots[idx];
                            if s.rows == 0 {
                                s.key = key;
                                s.rows = 1;
                                *len += 1;
                                break;
                            }
                            if s.key == key {
                                s.rows += 1;
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                    }
                    if !Self::charge_to(
                        mem,
                        charged,
                        (*len).saturating_mul(crate::meter::GROUP_BYTES),
                    ) {
                        return;
                    }
                }
            }
            Self::One {
                slots,
                len,
                charged,
            } => {
                let vals = &inputs[0][from..];
                let mut hashes = [0usize; 64];
                for (kchunk, vchunk) in tail.chunks(64).zip(vals.chunks(64)) {
                    if (*len + kchunk.len()) * 2 >= slots.len()
                        && !Self::grow_one(mem, slots, charged)
                    {
                        return;
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(kchunk) {
                        *h = sparse_hash(key) & mask;
                    }
                    if slots.len() >= 1 << 13 {
                        let mut seen = 0u64;
                        for &h in &hashes[..kchunk.len()] {
                            seen ^= slots[h].rows;
                        }
                        std::hint::black_box(seen);
                    }
                    for ((&key, &val), &h) in kchunk.iter().zip(vchunk).zip(&hashes[..kchunk.len()])
                    {
                        let mut idx = h;
                        loop {
                            let s = &mut slots[idx];
                            if s.rows == 0 {
                                s.key = key;
                                s.rows = 1;
                                s.sum = i128::from(val);
                                *len += 1;
                                break;
                            }
                            if s.key == key {
                                s.rows += 1;
                                s.sum += i128::from(val);
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                    }
                    if !Self::charge_to(
                        mem,
                        charged,
                        (*len).saturating_mul(crate::meter::GROUP_BYTES),
                    ) {
                        return;
                    }
                }
            }
            Self::Two {
                slots,
                len,
                charged,
            } => {
                let vals0 = &inputs[0][from..];
                let vals1 = &inputs[1][from..];
                let mut hashes = [0usize; 64];
                for ((kchunk, v0chunk), v1chunk) in
                    tail.chunks(64).zip(vals0.chunks(64)).zip(vals1.chunks(64))
                {
                    if (*len + kchunk.len()) * 2 >= slots.len()
                        && !Self::grow_two(mem, slots, charged)
                    {
                        return;
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(kchunk) {
                        *h = sparse_hash(key) & mask;
                    }
                    if slots.len() >= 1 << 12 {
                        let mut seen = 0u64;
                        for &h in &hashes[..kchunk.len()] {
                            seen ^= slots[h].rows;
                        }
                        std::hint::black_box(seen);
                    }
                    for (((&key, &v0), &v1), &h) in kchunk
                        .iter()
                        .zip(v0chunk)
                        .zip(v1chunk)
                        .zip(&hashes[..kchunk.len()])
                    {
                        let mut idx = h;
                        loop {
                            let s = &mut slots[idx];
                            if s.rows == 0 {
                                s.key = key;
                                s.rows = 1;
                                s.sums = [i128::from(v0), i128::from(v1)];
                                *len += 1;
                                break;
                            }
                            if s.key == key {
                                s.rows += 1;
                                s.sums[0] += i128::from(v0);
                                s.sums[1] += i128::from(v1);
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                    }
                    if !Self::charge_to(
                        mem,
                        charged,
                        (*len).saturating_mul(crate::meter::GROUP_BYTES),
                    ) {
                        return;
                    }
                }
            }
            Self::Many {
                slot_of,
                keys: gkeys,
                rows,
                sums,
                charged,
            } => {
                sums.resize_with(inputs.len(), Vec::new);
                let per_group = crate::meter::GROUP_BYTES
                    .max(32usize.saturating_add(sums.len().saturating_mul(16)));
                for (j, &key) in tail.iter().enumerate() {
                    let slot = if let Some(&existing) = slot_of.get(&key) {
                        existing as usize
                    } else {
                        let next_len = gkeys.len() + 1;
                        if !Self::charge_to(mem, charged, next_len.saturating_mul(per_group)) {
                            return;
                        }
                        let next = u32::try_from(gkeys.len()).expect("groups fit in u32");
                        slot_of.insert(key, next);
                        gkeys.push(key);
                        rows.push(0);
                        for s in sums.iter_mut() {
                            s.push(0);
                        }
                        next as usize
                    };
                    rows[slot] += 1;
                    for (s, v) in sums.iter_mut().zip(inputs) {
                        s[slot] += i128::from(v[from + j]);
                    }
                }
            }
        }
    }

    /// The slots' totals.
    fn totals(self) -> Vec<SlotTotals> {
        match self {
            Self::Empty => Vec::new(),
            Self::Zero { slots, len, .. } => {
                let mut out = Vec::with_capacity(len.min(slots.len()));
                for s in slots {
                    if s.rows > 0 {
                        out.push(SlotTotals {
                            key: s.key,
                            rows: s.rows,
                            sums: Vec::new(),
                        });
                    }
                }
                out
            }
            Self::One { slots, len, .. } => {
                let mut out = Vec::with_capacity(len.min(slots.len()));
                for s in slots {
                    if s.rows > 0 {
                        out.push(SlotTotals {
                            key: s.key,
                            rows: s.rows,
                            sums: vec![s.sum],
                        });
                    }
                }
                out
            }
            Self::Two { slots, len, .. } => {
                let mut out = Vec::with_capacity(len.min(slots.len()));
                for s in slots {
                    if s.rows > 0 {
                        out.push(SlotTotals {
                            key: s.key,
                            rows: s.rows,
                            sums: s.sums.to_vec(),
                        });
                    }
                }
                out
            }
            Self::Many {
                keys, rows, sums, ..
            } => (0..keys.len())
                .map(|slot| SlotTotals {
                    key: keys[slot],
                    rows: rows[slot],
                    sums: sums.iter().map(|s| s[slot]).collect(),
                })
                .collect(),
        }
    }
}

impl<'q> Aggregator<'q> {
    /// **Tests only:** folds every row without the typed kernel (the oracle of the kernel).
    #[doc(hidden)]
    pub fn without_kernel(&mut self) {
        self.kernel = None;
    }

    /// The aggregation of `q`, its memory counted on `mem`.
    pub fn new(q: &'q BoundQuery, mem: &'q crate::meter::Meter<'q>) -> Self {
        let mut a = Self {
            q,
            mem,
            table: crate::kernels::GroupTable::new(mem.tracked_resources()),
            direct: false,
            strings: Default::default(),
            code_texts: vec![None; q.group_by.len()],
            dense: DenseGroups::None,
            group_buf: Vec::new(),
            key_i64_buf: [Vec::new(), Vec::new()],
            sum_i64_bufs: Vec::new(),
            keys: (0..q.group_by.len())
                .map(|k| Column::empty(q.output[k].1))
                .collect(),
            counts: Vec::new(),
            sums: vec![Vec::new(); q.aggs.len()],
            extremes: q
                .aggs
                .iter()
                .map(|agg| Extremes::new(agg.input, agg.func == AggFunc::Min))
                .collect(),
            distinct: q.aggs.iter().map(|_| Distinct::default()).collect(),
            kernel: None,
            summed: Vec::new(),
            summed_columns: Vec::new(),
            counted_columns: Vec::new(),
            sparse: SparseGroups::default(),
        };
        if q.group_by.is_empty() {
            a.group_index(Vec::new());
        }
        // The kernel's shape: no key or one integer key (`I16`/`I32`/`I64`); `COUNT` of anything,
        // `SUM` and `AVG` of integer inputs (`F64` sums keep today's row order; MIN/MAX use typed `Extremes`).
        let key_ok = match q.group_by.as_slice() {
            [] => true,
            [_] => is_int_physical(q.output[0].1.physical()),
            _ => false,
        };
        let aggs_ok = q.aggs.iter().all(|agg| match (agg.func, agg.column) {
            (AggFunc::Count, _) => true,
            (AggFunc::Sum | AggFunc::Avg, Some(_)) => is_int_physical(agg.input.physical()),
            _ => false,
        });
        if key_ok && aggs_ok {
            a.summed = (0..q.aggs.len())
                .filter(|i| matches!(q.aggs[*i].func, AggFunc::Sum | AggFunc::Avg))
                .collect();
            a.summed_columns = a
                .summed
                .iter()
                .map(|i| q.aggs[*i].column.expect("a summed column"))
                .collect();
            a.sum_i64_bufs = vec![Vec::new(); a.summed_columns.len()];
            a.counted_columns = q.aggs.iter().filter_map(|agg| agg.column).collect();
            a.counted_columns.sort_unstable();
            a.counted_columns.dedup();
            a.kernel = Some(Kernel::new(a.mem, !q.group_by.is_empty(), a.summed.len()));
        }
        a
    }

    /// The group with a key of hash `hash` that `is_key` accepts (by the group's slot in
    /// the key columns).
    fn find_group(&self, hash: u64, is_key: impl Fn(&[Column], usize) -> bool) -> Option<u32> {
        self.table.find(hash, |g| is_key(&self.keys, g))
    }

    fn group_index(&mut self, key: Vec<Value>) -> u32 {
        let hash = crate::kernels::key_hash(&key);
        let found = self.find_group(hash, |keys, g| {
            keys.iter()
                .zip(&key)
                .all(|(col, v)| crate::kernels::slot_is(col, g, v))
        });
        match found {
            Some(g) => g,
            None => {
                for (col, v) in self.keys.iter_mut().zip(&key) {
                    col.push(v);
                }
                self.new_group(hash)
            }
        }
    }

    /// The group of row `r` of the key `columns`, found by the row's stored values: no key
    /// of values is built.
    fn group_index_at(&mut self, columns: &[&Column], r: usize) -> u32 {
        let hash = crate::kernels::slots_hash(columns, r);
        let found = self.find_group(hash, |keys, g| {
            keys.iter()
                .zip(columns)
                .all(|(key, col)| crate::kernels::slots_same(col, r, key, g))
        });
        match found {
            Some(g) => g,
            None => {
                for (key, col) in self.keys.iter_mut().zip(columns) {
                    key.push_from(col, r);
                }
                self.new_group(hash)
            }
        }
    }

    /// The group of each of `rows` by one lookup a row, the rows' hashes computed a column
    /// at a time: for batches whose rows are mostly groups of their own.
    fn groups_by_hash(&mut self, columns: &[&Column], rows: &[usize]) -> Vec<u32> {
        // Per key column of dictionary codes without strings outside the dictionary: each
        // code's hash and one string, filled for the codes of this batch's rows.
        for (k, col) in columns.iter().enumerate() {
            let ColumnVec::Dict(d) = col.data() else {
                self.code_texts[k] = None;
                continue;
            };
            let kept = d.extra().is_empty()
                && self.code_texts[k]
                    .as_ref()
                    .is_some_and(|t| std::sync::Arc::ptr_eq(&t.dict, &d.dict));
            if !kept {
                // A dictionary far larger than the batch is not worth its table.
                let fits = d.extra().is_empty() && d.dict.len() <= 16 * rows.len() + 64;
                self.code_texts[k] = fits.then(|| CodeTexts {
                    dict: d.dict.clone(),
                    hashes: vec![0; d.dict.len()],
                    strings: vec![None; d.dict.len()],
                });
            }
            let Some(texts) = &mut self.code_texts[k] else {
                continue;
            };
            let valid = col.validity();
            for &r in rows {
                let code = d.codes[r] as usize;
                if valid[r] && texts.strings[code].is_none() {
                    let s = &d.dict[code];
                    let one = match self.strings.get(&**s) {
                        Some(one) => one.clone(),
                        None => {
                            self.strings.insert(s.clone());
                            s.clone()
                        }
                    };
                    texts.hashes[code] = crate::kernels::text_hash(&one);
                    texts.strings[code] = Some(one);
                }
            }
        }
        let texts = std::mem::take(&mut self.code_texts);
        let of_code: Vec<Option<&[u64]>> = texts
            .iter()
            .map(|t| t.as_ref().map(|t| &t.hashes[..]))
            .collect();
        let hashes = crate::kernels::rows_hash(columns, rows, &of_code);
        // The row's text of a column of codes (`None`: NULL, or another column).
        let text_at = |k: usize, r: usize| -> Option<&std::sync::Arc<str>> {
            let t = texts[k].as_ref()?;
            let ColumnVec::Dict(d) = columns[k].data() else {
                return None;
            };
            t.strings[d.codes[r] as usize]
                .as_ref()
                .filter(|_| columns[k].validity()[r])
        };
        let mut group_of = Vec::with_capacity(rows.len());
        for (rows, hashes) in rows.chunks(64).zip(hashes.chunks(64)) {
            self.table.touch(hashes);
            for (&r, &hash) in rows.iter().zip(hashes) {
                let found = self.find_group(hash, |keys, g| {
                    keys.iter().zip(columns).enumerate().all(|(k, (key, col))| {
                        match (text_at(k, r), key.data()) {
                            (Some(s), ColumnVec::Text(v)) if key.validity()[g] => {
                                std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                            }
                            _ => crate::kernels::slots_same(col, r, key, g),
                        }
                    })
                });
                group_of.push(match found {
                    Some(g) => g,
                    None => {
                        for (k, (key, col)) in self.keys.iter_mut().zip(columns).enumerate() {
                            match text_at(k, r) {
                                Some(s) => key.push(&Value::Text(s.clone())),
                                None => key.push_from(col, r),
                            }
                        }
                        self.new_group(hash)
                    }
                });
            }
        }
        self.code_texts = texts;
        group_of
    }

    /// The group whose key the caller has just pushed onto the key columns.
    fn new_group(&mut self, hash: u64) -> u32 {
        let existing = self.counts.len();
        if self.mem.is_refused() && existing > 0 {
            for col in &mut self.keys {
                col.truncate(existing);
            }
            return 0;
        }
        let g = u32::try_from(existing).expect("groups fit in u32");
        let gi = g as usize;
        let mut key_bytes = 0usize;
        for col in &self.keys {
            if col.validity()[gi] {
                match col.data() {
                    ColumnVec::Text(v) => key_bytes = key_bytes.saturating_add(v[gi].len()),
                    ColumnVec::Json(v) => {
                        key_bytes = key_bytes.saturating_add(v[gi].as_str().len());
                    }
                    ColumnVec::Bytes(v) => key_bytes = key_bytes.saturating_add(v[gi].len()),
                    ColumnVec::Array(v) => key_bytes = key_bytes.saturating_add(v[gi].byte_len()),
                    _ => {}
                }
            }
        }
        crate::kernels::count_group_keys(1);
        // `GroupTable`'s `slots` and `hashes` are metered directly by `TrackedVec<u64>`, so
        // `Meter` charges the remaining per-group state beyond the hash table spine.
        self.mem.charge(
            crate::meter::GROUP_BYTES
                .saturating_sub(32)
                .saturating_add(key_bytes),
        );
        if self.mem.is_refused() {
            if existing > 0 {
                for col in &mut self.keys {
                    col.truncate(existing);
                }
                return 0;
            }
        } else {
            match self.table.try_insert(hash) {
                Ok(made) => debug_assert_eq!(made, g),
                Err(err) => {
                    self.mem.record_refusal(err);
                    if existing > 0 {
                        for col in &mut self.keys {
                            col.truncate(existing);
                        }
                        return 0;
                    }
                }
            }
        }
        self.counts.push(0);
        // A slot only where the aggregate reads one: sums of a column, extremes of MIN/MAX.
        for ((s, e), agg) in self
            .sums
            .iter_mut()
            .zip(&mut self.extremes)
            .zip(&self.q.aggs)
        {
            if agg.column.is_some() {
                s.push(Sums::default());
            }
            if matches!(agg.func, AggFunc::Min | AggFunc::Max) {
                e.push_group();
            }
        }
        g
    }

    /// Folds the selected `rows` of `batch`: by the typed kernel when every row is selected
    /// and the key and aggregated columns hold no NULL (spec "Executor": one NULL rule),
    /// otherwise by today's per-row fold ([`Aggregator::fold_rows`]).
    pub fn fold(&mut self, layout: &Layout<'_>, batch: &Batch, rows: &[usize]) {
        if rows.len() == batch.len() {
            self.fold_all(layout, batch);
        } else {
            self.fold_rows(layout, batch, rows);
        }
    }

    /// Folds every row of `batch` (no residual filter): the kernel, then today's fold for the
    /// rows it left (a NULL, another type, a key beyond the typed array's span).
    pub fn fold_all(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let n = batch.len();
        let mut flushed: Vec<Vec<SlotTotals>> = Vec::new();
        let mut done = 0;
        if let Some(kernel) = &mut self.kernel
            && n > 0
        {
            let q = self.q;
            let no_nulls = |c| crate::kernels::all_valid(layout.column(batch, c).validity());
            let key = q.group_by.first().copied();
            // Each aggregated column once (`COUNT(v)` and `SUM(v)` read one column).
            let counted_ok = self.counted_columns.iter().copied().all(no_nulls);
            if counted_ok && key.is_none_or(no_nulls) {
                let keys = key.map(|c| {
                    borrow_or_widen_int(layout.column(batch, c), &mut self.key_i64_buf[0])
                });
                let inputs: Option<Vec<&[i64]>> = self
                    .summed_columns
                    .iter()
                    .zip(&mut self.sum_i64_bufs)
                    .map(|(c, buf)| borrow_or_widen_int(layout.column(batch, *c), buf))
                    .collect();
                match (keys, inputs) {
                    (Some(None), _) | (_, None) => {}
                    (keys, Some(inputs)) => {
                        let keys = keys.flatten();
                        let mut from = 0;
                        done = loop {
                            match kernel.fold(self.mem, keys, &inputs, n, from) {
                                Step::Done => break n,
                                Step::Rest { from } => break from,
                                Step::Rebase { from: at, lo, hi } => {
                                    // The window's integer totals go to the groups (as at
                                    // `finish`), and new slots cover the rest of the batch.
                                    let totals = kernel.take_totals();
                                    flushed.push(totals);
                                    if !kernel.rebase(self.mem, lo, hi) {
                                        break at;
                                    }
                                    from = at;
                                }
                            }
                        };
                        crate::kernels::count_kernel_rows(done);
                        if self.mem.is_refused() {
                            return;
                        }
                        // Fold the rows beyond the kernel's span, still typed.
                        if let Some(keys) = keys
                            && done < n
                        {
                            self.sparse.fold(self.mem, keys, &inputs, done);
                            done = n;
                        }
                    }
                }
            }
        }
        if self.mem.is_refused() {
            return;
        }
        for totals in flushed {
            self.merge_totals(totals);
        }
        if self.mem.is_refused() {
            return;
        }
        if done < n {
            if done == 0 && self.q.group_by.is_empty() {
                self.fold_whole_ungrouped(layout, batch);
            } else if done == 0 {
                self.fold_whole_grouped(layout, batch);
            } else {
                let rest: Vec<usize> = (done..n).collect();
                self.fold_rows(layout, batch, &rest);
            }
        }
    }

    /// Whole-batch ungrouped fold (`0..batch.len()`, group `0`), avoiding `(0..n)` and `group_of`
    /// allocations on every batch.
    fn fold_whole_ungrouped(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let q = self.q;
        let n = batch.len();
        self.counts[0] += n;
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue;
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    if !self.extremes[a].accumulate_all(src, is_min) {
                        let zeros = vec![0; n];
                        self.extremes[a].accumulate_whole(src, &zeros, is_min, self.mem);
                    }
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    crate::kernels::accumulate_all(src, &mut self.sums[a][0]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let (rows, group_of) = self.distinct[a].first_rows_whole(src, self.mem);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::BoolAnd
                | AggFunc::BoolOr
                | AggFunc::ArrayAgg
                | AggFunc::ArrayAggDistinct
                | AggFunc::StringAgg
                | AggFunc::StringAggDistinct => {}
            }
        }
    }

    /// Whole-batch grouped fold (`0..batch.len()`), avoiding `(0..n)` and per-batch `group_of`
    /// allocations whenever a dense key lookup applies, and using whole-batch typed loops for
    /// `Extremes` and `Sums`.
    fn fold_whole_grouped(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let q = self.q;
        let n = batch.len();
        let columns: Vec<&Column> = q
            .group_by
            .iter()
            .map(|c| layout.column(batch, *c))
            .collect();
        let mut group_of = std::mem::take(&mut self.group_buf);
        let dense = self.dense_group_of_whole(&columns, &mut group_of);
        if !dense {
            self.group_buf = group_of;
            let rest: Vec<usize> = (0..n).collect();
            self.fold_rows(layout, batch, &rest);
            return;
        }
        debug_assert_eq!(group_of.len(), n);
        for &g in &group_of {
            self.counts[g as usize] += 1;
        }
        let mut rows_scratch: Option<Vec<usize>> = None;
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue;
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    self.extremes[a].accumulate_whole(src, &group_of, is_min, self.mem);
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    crate::kernels::accumulate_whole(src, &group_of, &mut self.sums[a]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let rows = rows_scratch.get_or_insert_with(|| (0..n).collect());
                    let (r, g) = self.distinct[a].first_rows(src, rows, &group_of, self.mem);
                    accumulate(src, &r, &g, &mut self.sums[a]);
                }
                AggFunc::BoolAnd
                | AggFunc::BoolOr
                | AggFunc::ArrayAgg
                | AggFunc::ArrayAggDistinct
                | AggFunc::StringAgg
                | AggFunc::StringAggDistinct => {}
            }
        }
        self.group_buf = group_of;
    }

    /// Computes `(lo, span)` of `xs` when `hi - lo + 1 <= max_span`, stopping early otherwise.
    fn int_span_within(xs: &[i64], max_span: usize) -> Option<(i64, usize)> {
        if xs.is_empty() || max_span == 0 {
            return None;
        }
        let mut lo = i64::MAX;
        let mut hi = i64::MIN;
        for &x in xs {
            lo = lo.min(x);
            hi = hi.max(x);
            if i128::from(hi) - i128::from(lo) >= max_span as i128 {
                return None;
            }
        }
        let span = usize::try_from(i128::from(hi) - i128::from(lo) + 1).ok()?;
        Some((lo, span))
    }

    /// Resolves every row `0..batch.len()` of `columns` into `out` via a direct-indexed cache
    /// (1-key `Dict`, narrow 1-key `I64`, 2-key `(I64, Dict)`/`(Dict, I64)`, or 2-key `(I64, I64)`)
    /// or a whole-batch typed hash lookup (1-key `Text`, wide-span/nullable 1-key `I64`).
    /// Returns `false` if the keys do not qualify (unsupported type, dict extras, >2 keys).
    fn dense_group_of_whole(&mut self, columns: &[&Column], out: &mut Vec<u32>) -> bool {
        match columns {
            [col] => match col.data() {
                ColumnVec::Dict(_) => self.dict_group_of_whole(col, out),
                ColumnVec::Int64(xs) => {
                    self.int_group_of_whole(col, xs, out)
                        || self.int_hash_group_of_whole(col, xs, out)
                }
                ColumnVec::Int16(_) | ColumnVec::Int32(_) => {
                    let mut buf = std::mem::take(&mut self.key_i64_buf[0]);
                    let ok = if let Some(xs) = borrow_or_widen_int(col, &mut buf) {
                        self.int_group_of_whole(col, xs, out)
                            || self.int_hash_group_of_whole(col, xs, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = buf;
                    ok
                }
                ColumnVec::Text(xs) => self.text_group_of_whole(col, xs, out),
                _ => false,
            },
            [c0, c1] => match (c0.data(), c1.data()) {
                (ColumnVec::Int64(xs), ColumnVec::Dict(d)) => {
                    self.int_dict_pair_group_of_whole(c0, xs, c1, d, false, out)
                        || self.int_dict_hash_pair_group_of_whole(c0, xs, c1, d, false, out)
                }
                (ColumnVec::Int16(_) | ColumnVec::Int32(_), ColumnVec::Dict(d)) => {
                    let mut buf = std::mem::take(&mut self.key_i64_buf[0]);
                    let ok = if let Some(xs) = borrow_or_widen_int(c0, &mut buf) {
                        self.int_dict_pair_group_of_whole(c0, xs, c1, d, false, out)
                            || self.int_dict_hash_pair_group_of_whole(c0, xs, c1, d, false, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = buf;
                    ok
                }
                (ColumnVec::Dict(d), ColumnVec::Int64(xs)) => {
                    self.int_dict_pair_group_of_whole(c1, xs, c0, d, true, out)
                        || self.int_dict_hash_pair_group_of_whole(c1, xs, c0, d, true, out)
                }
                (ColumnVec::Dict(d), ColumnVec::Int16(_) | ColumnVec::Int32(_)) => {
                    let mut buf = std::mem::take(&mut self.key_i64_buf[0]);
                    let ok = if let Some(xs) = borrow_or_widen_int(c1, &mut buf) {
                        self.int_dict_pair_group_of_whole(c1, xs, c0, d, true, out)
                            || self.int_dict_hash_pair_group_of_whole(c1, xs, c0, d, true, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = buf;
                    ok
                }
                (ColumnVec::Int64(x0), ColumnVec::Int64(x1)) => {
                    self.int_int_pair_group_of_whole(c0, x0, c1, x1, out)
                }
                (
                    ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
                    ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_),
                ) => {
                    let mut b0 = std::mem::take(&mut self.key_i64_buf[0]);
                    let mut b1 = std::mem::take(&mut self.key_i64_buf[1]);
                    let ok = if let (Some(x0), Some(x1)) = (
                        borrow_or_widen_int(c0, &mut b0),
                        borrow_or_widen_int(c1, &mut b1),
                    ) {
                        self.int_int_pair_group_of_whole(c0, x0, c1, x1, out)
                    } else {
                        false
                    };
                    self.key_i64_buf[0] = b0;
                    self.key_i64_buf[1] = b1;
                    ok
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Finds or inserts a single non-NULL `Text` key directly without allocating a `Vec<Value>`.
    #[inline]
    fn find_or_insert_text(&mut self, s: &std::sync::Arc<str>, hash: u64) -> u32 {
        let found = self.table.find(hash, |g| {
            self.keys[0].validity()[g]
                && matches!(
                    self.keys[0].data(),
                    ColumnVec::Text(v) if std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                )
        });
        match found {
            Some(g) => g,
            None => {
                self.keys[0].push_arc_str(std::sync::Arc::clone(s));
                self.new_group(hash)
            }
        }
    }

    /// Finds or inserts a single non-NULL integer key (`Int16`, `Int32`, or `Int64`) directly
    /// without allocating a `Vec<Value>`.
    #[inline]
    fn find_or_insert_i64(&mut self, x: i64, hash: u64) -> u32 {
        let found = self.table.find(hash, |g| {
            self.keys[0].validity()[g] && int_slot_eq(&self.keys[0], g, x)
        });
        match found {
            Some(g) => g,
            None => {
                push_int_key(&mut self.keys[0], x);
                self.new_group(hash)
            }
        }
    }

    /// Finds or inserts the single-column `NULL` group without allocating a `Vec<Value>`.
    #[inline]
    fn find_or_insert_null(&mut self) -> u32 {
        let hash = crate::kernels::single_null_key_hash();
        match self.table.find(hash, |g| !self.keys[0].validity()[g]) {
            Some(g) => g,
            None => {
                self.keys[0].push_null();
                self.new_group(hash)
            }
        }
    }

    /// Whole-batch 1-key `Text` typed hash lookup into `out`: skips repeated adjacent keys in
    /// O(1), batches 64-way `GroupTable::touch` prefetches on the stack, and avoids `Vec<Value>`
    /// and `(0..n)` allocations.
    fn text_group_of_whole(
        &mut self,
        col: &Column,
        xs: &[std::sync::Arc<str>],
        out: &mut Vec<u32>,
    ) -> bool {
        if !matches!(self.keys[0].data(), ColumnVec::Text(_)) {
            return false;
        }
        out.clear();
        out.reserve(xs.len());
        let valid = col.validity();
        let all_ok = crate::kernels::all_valid(valid);
        let mut null_group: Option<u32> = None;
        let mut last_key: Option<(&std::sync::Arc<str>, u32)> = None;
        let mut hashes = [0u64; 64];
        let mut is_repeat = [false; 64];
        let mut base = 0usize;
        while base < xs.len() {
            let chunk_len = (xs.len() - base).min(64);
            let mut nh = 0usize;
            let mut prev_str: Option<&std::sync::Arc<str>> = last_key.map(|(s, _)| s);
            for (k, rep) in is_repeat.iter_mut().enumerate().take(chunk_len) {
                let r = base + k;
                if !all_ok && !valid[r] {
                    *rep = false;
                    continue;
                }
                let s = &xs[r];
                let same_as_prev =
                    prev_str.is_some_and(|prev| std::sync::Arc::ptr_eq(s, prev) || **s == **prev);
                *rep = same_as_prev;
                if !same_as_prev {
                    hashes[nh] = crate::kernels::single_text_key_hash(s);
                    nh += 1;
                    prev_str = Some(s);
                }
            }
            if nh > 0 {
                self.table.touch(&hashes[..nh]);
            }
            let mut hi = 0usize;
            for (k, &rep) in is_repeat.iter().enumerate().take(chunk_len) {
                let r = base + k;
                let g = if !all_ok && !valid[r] {
                    match null_group {
                        Some(g) => g,
                        None => *null_group.insert(self.find_or_insert_null()),
                    }
                } else if rep {
                    last_key.expect("repeat implies previous valid key").1
                } else {
                    let h = hashes[hi];
                    hi += 1;
                    let s = &xs[r];
                    let g = self.find_or_insert_text(s, h);
                    last_key = Some((s, g));
                    g
                };
                out.push(g);
            }
            base += chunk_len;
        }
        true
    }

    /// Whole-batch 1-key `I64` typed hash lookup into `out` when the span exceeds
    /// `DENSE_GROUP_MAX` or contains NULLs.
    fn int_hash_group_of_whole(&mut self, col: &Column, xs: &[i64], out: &mut Vec<u32>) -> bool {
        if !is_int_col(&self.keys[0]) {
            return false;
        }
        out.clear();
        out.reserve(xs.len());
        let valid = col.validity();
        let all_ok = crate::kernels::all_valid(valid);
        let mut null_group: Option<u32> = None;
        let mut last_key: Option<(i64, u32)> = None;
        let mut hashes = [0u64; 64];
        let mut is_repeat = [false; 64];
        let mut base = 0usize;
        while base < xs.len() {
            let chunk_len = (xs.len() - base).min(64);
            let mut nh = 0usize;
            let mut prev_x: Option<i64> = last_key.map(|(x, _)| x);
            for (k, rep) in is_repeat.iter_mut().enumerate().take(chunk_len) {
                let r = base + k;
                if !all_ok && !valid[r] {
                    *rep = false;
                    continue;
                }
                let x = xs[r];
                let same_as_prev = prev_x == Some(x);
                *rep = same_as_prev;
                if !same_as_prev {
                    hashes[nh] = crate::kernels::single_i64_key_hash(x);
                    nh += 1;
                    prev_x = Some(x);
                }
            }
            if nh > 0 {
                self.table.touch(&hashes[..nh]);
            }
            let mut hi = 0usize;
            for (k, &rep) in is_repeat.iter().enumerate().take(chunk_len) {
                let r = base + k;
                let g = if !all_ok && !valid[r] {
                    match null_group {
                        Some(g) => g,
                        None => *null_group.insert(self.find_or_insert_null()),
                    }
                } else if rep {
                    last_key.expect("repeat implies previous valid key").1
                } else {
                    let h = hashes[hi];
                    hi += 1;
                    let x = xs[r];
                    let g = self.find_or_insert_i64(x, h);
                    last_key = Some((x, g));
                    g
                };
                out.push(g);
            }
            base += chunk_len;
        }
        true
    }

    /// Takes the cached per-code group vector for `next_dict`, carrying over matching strings
    /// via a linear merge if the dictionary changed between row groups.
    fn take_dict_groups(&mut self, next_dict: &DictEntries) -> Vec<u32> {
        match std::mem::take(&mut self.dense) {
            DenseGroups::Dict(dict, groups) if std::sync::Arc::ptr_eq(&dict, next_dict) => groups,
            DenseGroups::Dict(dict, groups) => {
                let mut carried = vec![u32::MAX; next_dict.len()];
                let mut old = 0;
                for (code, s) in next_dict.iter().enumerate() {
                    while old < dict.len() && dict[old].as_ref() < s.as_ref() {
                        old += 1;
                    }
                    if old < dict.len() && dict[old] == *s {
                        carried[code] = groups[old];
                    }
                }
                carried
            }
            _ => vec![u32::MAX; next_dict.len()],
        }
    }

    /// Whole-batch 1-key `Dict` direct group lookup into `out`.
    fn dict_group_of_whole(&mut self, col: &Column, out: &mut Vec<u32>) -> bool {
        let ColumnVec::Dict(d) = col.data() else {
            return false;
        };
        if !d.extra().is_empty() || !matches!(self.keys[0].data(), ColumnVec::Text(_)) {
            return false;
        }
        let mut groups = self.take_dict_groups(&d.dict);
        out.clear();
        out.reserve(d.codes.len());
        if crate::kernels::all_valid(col.validity()) {
            for &code in &d.codes {
                let code = code as usize;
                if groups[code] == u32::MAX {
                    let s = &d.dict[code];
                    let h = crate::kernels::single_text_key_hash(s);
                    groups[code] = self.find_or_insert_text(s, h);
                }
                out.push(groups[code]);
            }
        } else {
            let mut null = None;
            for (&code, &ok) in d.codes.iter().zip(col.validity()) {
                let g = if ok {
                    let code = code as usize;
                    if groups[code] == u32::MAX {
                        let s = &d.dict[code];
                        let h = crate::kernels::single_text_key_hash(s);
                        groups[code] = self.find_or_insert_text(s, h);
                    }
                    groups[code]
                } else {
                    match null {
                        Some(g) => g,
                        None => *null.insert(self.find_or_insert_null()),
                    }
                };
                out.push(g);
            }
        }
        self.dense = DenseGroups::Dict(d.dict.clone(), groups);
        true
    }

    /// Whole-batch 1-key `I64` direct group lookup into `out` (all non-NULL, span <= `DENSE_GROUP_MAX`).
    fn int_group_of_whole(&mut self, col: &Column, xs: &[i64], out: &mut Vec<u32>) -> bool {
        if !crate::kernels::all_valid(col.validity()) || !is_int_col(&self.keys[0]) {
            return false;
        }
        let mut cache = match std::mem::take(&mut self.dense) {
            DenseGroups::Int(c) => c,
            _ => {
                let Some((lo, span)) = Self::int_span_within(xs, DENSE_GROUP_MAX) else {
                    return false;
                };
                DenseIntGroups {
                    base: lo,
                    groups: vec![u32::MAX; span],
                }
            }
        };
        out.clear();
        out.reserve(xs.len());
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            let off = (x as u64).wrapping_sub(cache.base as u64);
            if off >= cache.groups.len() as u64 {
                let Some((b_lo, b_span)) = Self::int_span_within(&xs[i..], DENSE_GROUP_MAX) else {
                    self.dense = DenseGroups::Int(cache);
                    return false;
                };
                let b_hi = i128::from(b_lo) + b_span as i128 - 1;
                let old_lo = i128::from(cache.base);
                let old_hi = old_lo + cache.groups.len() as i128 - 1;
                let new_lo = old_lo.min(i128::from(b_lo));
                let new_hi = old_hi.max(b_hi);
                let new_span = new_hi - new_lo + 1;
                if new_span > DENSE_GROUP_MAX as i128 {
                    self.dense = DenseGroups::Int(cache);
                    return false;
                }
                let new_span = usize::try_from(new_span).expect("fits");
                let shift = usize::try_from(old_lo - new_lo).expect("fits");
                let mut grown = vec![u32::MAX; new_span];
                grown[shift..shift + cache.groups.len()].copy_from_slice(&cache.groups);
                cache.base = i64::try_from(new_lo).expect("fits");
                cache.groups = grown;
                continue;
            }
            let slot = off as usize;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                let h = crate::kernels::single_i64_key_hash(x);
                g = self.find_or_insert_i64(x, h);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.dense = DenseGroups::Int(cache);
        true
    }

    /// Whole-batch 2-key `(I64, Dict)` (`dict_first == false`) or `(Dict, I64)` (`dict_first == true`)
    /// direct 2D group lookup into `out` (`int_span * dict.len() <= DENSE_PAIR_MAX`). Larger
    /// products fall through to [`Self::int_dict_hash_pair_group_of_whole`] so multi-group scans
    /// with distinct per-group dictionaries do not repeatedly copy a large sparse 2D table.
    fn int_dict_pair_group_of_whole(
        &mut self,
        int_col: &Column,
        xs: &[i64],
        dict_col: &Column,
        d: &rizzdb_core::Dict,
        dict_first: bool,
        out: &mut Vec<u32>,
    ) -> bool {
        const DENSE_PAIR_MAX: usize = 4_096;
        let dict_len = d.dict.len();
        if dict_len == 0
            || !d.extra().is_empty()
            || dict_len > DENSE_PAIR_MAX
            || !crate::kernels::all_valid(int_col.validity())
            || !crate::kernels::all_valid(dict_col.validity())
        {
            return false;
        }
        let max_int_span = DENSE_PAIR_MAX / dict_len;
        let mut cache = match std::mem::take(&mut self.dense) {
            DenseGroups::IntDict(c) if std::sync::Arc::ptr_eq(&c.dict, &d.dict) => c,
            DenseGroups::IntDict(c) => {
                if c.int_span > max_int_span {
                    return false;
                }
                let mut carried = vec![u32::MAX; c.int_span * dict_len];
                let old_dict_len = c.dict.len();
                let mut old_c = 0;
                for (new_c, s) in d.dict.iter().enumerate() {
                    while old_c < old_dict_len && c.dict[old_c].as_ref() < s.as_ref() {
                        old_c += 1;
                    }
                    if old_c < old_dict_len && c.dict[old_c] == *s {
                        for row in 0..c.int_span {
                            carried[row * dict_len + new_c] = c.groups[row * old_dict_len + old_c];
                        }
                    }
                }
                DensePairGroups {
                    base: c.base,
                    int_span: c.int_span,
                    dict: d.dict.clone(),
                    groups: carried,
                }
            }
            _ => {
                let Some((lo, span)) = Self::int_span_within(xs, max_int_span) else {
                    return false;
                };
                DensePairGroups {
                    base: lo,
                    int_span: span,
                    dict: d.dict.clone(),
                    groups: vec![u32::MAX; span * dict_len],
                }
            }
        };
        let int_type = self.q.output[usize::from(dict_first)].1;
        out.clear();
        out.reserve(xs.len());
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            let off = (x as u64).wrapping_sub(cache.base as u64);
            if off >= cache.int_span as u64 {
                let Some((b_lo, b_span)) = Self::int_span_within(&xs[i..], max_int_span) else {
                    self.dense = DenseGroups::IntDict(cache);
                    return false;
                };
                let b_hi = i128::from(b_lo) + b_span as i128 - 1;
                let old_lo = i128::from(cache.base);
                let old_hi = old_lo + cache.int_span as i128 - 1;
                let new_lo = old_lo.min(i128::from(b_lo));
                let new_hi = old_hi.max(b_hi);
                let new_span = new_hi - new_lo + 1;
                if new_span > max_int_span as i128 {
                    self.dense = DenseGroups::IntDict(cache);
                    return false;
                }
                let new_span = usize::try_from(new_span).expect("fits");
                let shift = usize::try_from(old_lo - new_lo).expect("fits");
                let mut grown = vec![u32::MAX; new_span * dict_len];
                grown[shift * dict_len..(shift + cache.int_span) * dict_len]
                    .copy_from_slice(&cache.groups);
                cache.base = i64::try_from(new_lo).expect("fits");
                cache.int_span = new_span;
                cache.groups = grown;
                continue;
            }
            let code = d.codes[i] as usize;
            let slot = off as usize * dict_len + code;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                let iv = int_key_value(int_type, x);
                let tv = Value::Text(d.dict[code].clone());
                let key = if dict_first {
                    vec![tv, iv]
                } else {
                    vec![iv, tv]
                };
                g = self.group_index(key);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.dense = DenseGroups::IntDict(cache);
        true
    }

    /// Whole-batch 2-key `(I64, Dict)` / `(Dict, I64)` typed hash lookup into `out` when the
    /// 2D dense cache would exceed `DENSE_PAIR_MAX`: pre-hashes each batch dictionary entry once,
    /// batches 64-way `GroupTable::touch` prefetches, and avoids `Vec<Value>` allocations.
    fn int_dict_hash_pair_group_of_whole(
        &mut self,
        int_col: &Column,
        xs: &[i64],
        dict_col: &Column,
        d: &rizzdb_core::Dict,
        dict_first: bool,
        out: &mut Vec<u32>,
    ) -> bool {
        let dict_idx = usize::from(!dict_first);
        let int_idx = usize::from(dict_first);
        if d.dict.is_empty()
            || !d.extra().is_empty()
            || !crate::kernels::all_valid(int_col.validity())
            || !crate::kernels::all_valid(dict_col.validity())
            || !matches!(self.keys[dict_idx].data(), ColumnVec::Text(_))
            || !is_int_col(&self.keys[int_idx])
        {
            return false;
        }
        let dict_hashes: Vec<u64> = d
            .dict
            .iter()
            .map(|s| crate::kernels::text_hash(s))
            .collect();
        out.clear();
        out.reserve(xs.len());
        let mut last_key: Option<(u32, i64, u32)> = None;
        let mut hashes = [0u64; 64];
        let mut is_repeat = [false; 64];
        let mut base = 0usize;
        while base < xs.len() {
            let chunk_len = (xs.len() - base).min(64);
            let mut nh = 0usize;
            let mut prev = last_key.map(|(c, x, _)| (c, x));
            for (k, rep) in is_repeat.iter_mut().enumerate().take(chunk_len) {
                let r = base + k;
                let code = d.codes[r];
                let x = xs[r];
                let same = prev == Some((code, x));
                *rep = same;
                if !same {
                    hashes[nh] = crate::kernels::pair_text_i64_key_hash(
                        dict_hashes[code as usize],
                        x,
                        dict_first,
                    );
                    nh += 1;
                    prev = Some((code, x));
                }
            }
            if nh > 0 {
                self.table.touch(&hashes[..nh]);
            }
            let mut hi = 0usize;
            for (k, &rep) in is_repeat.iter().enumerate().take(chunk_len) {
                let r = base + k;
                let g = if rep {
                    last_key.expect("repeat implies previous key").2
                } else {
                    let h = hashes[hi];
                    hi += 1;
                    let code = d.codes[r];
                    let x = xs[r];
                    let s = &d.dict[code as usize];
                    let found = self.table.find(h, |g| {
                        self.keys[int_idx].validity()[g]
                            && self.keys[dict_idx].validity()[g]
                            && int_slot_eq(&self.keys[int_idx], g, x)
                            && matches!(
                                self.keys[dict_idx].data(),
                                ColumnVec::Text(v) if std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                            )
                    });
                    let g = match found {
                        Some(g) => g,
                        None => {
                            self.keys[dict_idx].push_arc_str(std::sync::Arc::clone(s));
                            push_int_key(&mut self.keys[int_idx], x);
                            self.new_group(h)
                        }
                    };
                    last_key = Some((code, x, g));
                    g
                };
                out.push(g);
            }
            base += chunk_len;
        }
        true
    }

    /// Whole-batch 2-key `(I64, I64)` direct 2D group lookup into `out`
    /// (`span0 * span1 <= DENSE_GROUP_MAX`).
    fn int_int_pair_group_of_whole(
        &mut self,
        c0: &Column,
        x0: &[i64],
        c1: &Column,
        x1: &[i64],
        out: &mut Vec<u32>,
    ) -> bool {
        if !crate::kernels::all_valid(c0.validity()) || !crate::kernels::all_valid(c1.validity()) {
            return false;
        }
        let mut cache = match std::mem::take(&mut self.dense) {
            DenseGroups::IntInt(c) => c,
            _ => {
                let Some((lo0, span0)) = Self::int_span_within(x0, DENSE_GROUP_MAX) else {
                    return false;
                };
                let max1 = DENSE_GROUP_MAX / span0;
                let Some((lo1, span1)) = Self::int_span_within(x1, max1) else {
                    return false;
                };
                DenseIntPairGroups {
                    base0: lo0,
                    span0,
                    base1: lo1,
                    span1,
                    groups: vec![u32::MAX; span0 * span1],
                }
            }
        };
        let t0 = self.q.output[0].1;
        let t1 = self.q.output[1].1;
        out.clear();
        out.reserve(x0.len());
        let mut i = 0;
        while i < x0.len() {
            let v0 = x0[i];
            let v1 = x1[i];
            let off0 = (v0 as u64).wrapping_sub(cache.base0 as u64);
            let off1 = (v1 as u64).wrapping_sub(cache.base1 as u64);
            if off0 >= cache.span0 as u64 || off1 >= cache.span1 as u64 {
                let Some((b0, s0)) = Self::int_span_within(&x0[i..], DENSE_GROUP_MAX) else {
                    self.dense = DenseGroups::IntInt(cache);
                    return false;
                };
                let new_lo0 = i128::from(cache.base0).min(i128::from(b0));
                let new_hi0 = (i128::from(cache.base0) + cache.span0 as i128 - 1)
                    .max(i128::from(b0) + s0 as i128 - 1);
                let new_span0 = new_hi0 - new_lo0 + 1;
                if new_span0 > DENSE_GROUP_MAX as i128 {
                    self.dense = DenseGroups::IntInt(cache);
                    return false;
                }
                let new_span0 = usize::try_from(new_span0).expect("fits");
                let max1 = DENSE_GROUP_MAX / new_span0;
                let Some((b1, s1)) = Self::int_span_within(&x1[i..], max1) else {
                    self.dense = DenseGroups::IntInt(cache);
                    return false;
                };
                let new_lo1 = i128::from(cache.base1).min(i128::from(b1));
                let new_hi1 = (i128::from(cache.base1) + cache.span1 as i128 - 1)
                    .max(i128::from(b1) + s1 as i128 - 1);
                let new_span1 = new_hi1 - new_lo1 + 1;
                if new_span1 > max1 as i128 {
                    self.dense = DenseGroups::IntInt(cache);
                    return false;
                }
                let new_span1 = usize::try_from(new_span1).expect("fits");
                let shift0 = usize::try_from(i128::from(cache.base0) - new_lo0).expect("fits");
                let shift1 = usize::try_from(i128::from(cache.base1) - new_lo1).expect("fits");
                let mut grown = vec![u32::MAX; new_span0 * new_span1];
                for r0 in 0..cache.span0 {
                    let dst = (r0 + shift0) * new_span1 + shift1;
                    let src = r0 * cache.span1;
                    grown[dst..dst + cache.span1]
                        .copy_from_slice(&cache.groups[src..src + cache.span1]);
                }
                cache.base0 = i64::try_from(new_lo0).expect("fits");
                cache.span0 = new_span0;
                cache.base1 = i64::try_from(new_lo1).expect("fits");
                cache.span1 = new_span1;
                cache.groups = grown;
                continue;
            }
            let slot = off0 as usize * cache.span1 + off1 as usize;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                g = self.group_index(vec![int_key_value(t0, v0), int_key_value(t1, v1)]);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.dense = DenseGroups::IntInt(cache);
        true
    }

    /// Today's per-row fold of the selected `rows` of `batch` (the kernel's oracle).
    #[doc(hidden)]
    pub fn fold_rows(&mut self, layout: &Layout<'_>, batch: &Batch, rows: &[usize]) {
        let q = self.q;
        // Every row of the batch into the one group of a query without GROUP BY: the columns
        // folded in place.
        let whole = q.group_by.is_empty() && !rows.is_empty() && rows.len() == batch.len();
        let group_of: Vec<u32> = if whole {
            self.counts[0] += rows.len();
            Vec::new()
        } else if q.group_by.is_empty() {
            vec![0; rows.len()]
        } else {
            let columns: Vec<&Column> = q
                .group_by
                .iter()
                .map(|c| layout.column(batch, *c))
                .collect();
            match self.dict_group_of(&columns, rows) {
                Some(group_of) => group_of,
                None if self.direct => {
                    let group_of = self.groups_by_hash(&columns, rows);
                    // Few groups in all: the next batch is grouped on its own again.
                    self.direct = self.counts.len() * 4 > rows.len();
                    group_of
                }
                None => {
                    let (firsts, local) = crate::kernels::group_firsts(&columns, rows);
                    self.direct = rows.len() >= 64 && firsts.len() * 4 > rows.len();
                    let global: Vec<u32> = firsts
                        .iter()
                        .map(|r| self.group_index_at(&columns, *r))
                        .collect();
                    local.iter().map(|l| global[*l as usize]).collect()
                }
            }
        };
        for g in &group_of {
            self.counts[*g as usize] += 1;
        }
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue; // COUNT(*): the counts
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    if !(whole && self.extremes[a].accumulate_all(src, is_min)) {
                        // Any other column (a text) row by row, each into group 0.
                        let zeros;
                        let groups = if group_of.len() == rows.len() {
                            &group_of
                        } else {
                            zeros = vec![0; rows.len()];
                            &zeros
                        };
                        self.extremes[a].accumulate(src, rows, groups, is_min, self.mem);
                    }
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg if whole => {
                    crate::kernels::accumulate_all(src, &mut self.sums[a][0]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct if whole => {
                    let (rows, group_of) = self.distinct[a].first_rows_whole(src, self.mem);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let (rows, group_of) =
                        self.distinct[a].first_rows(src, rows, &group_of, self.mem);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    accumulate(src, rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::BoolAnd
                | AggFunc::BoolOr
                | AggFunc::ArrayAgg
                | AggFunc::ArrayAggDistinct
                | AggFunc::StringAgg
                | AggFunc::StringAggDistinct => {}
            }
        }
    }

    /// The groups of `rows` for one key column of dictionary codes without strings outside
    /// its dictionary: each code's group from the table kept across the batches of one
    /// dictionary ([`DenseGroups::Dict`]), found through the key index at its first row. `None`
    /// for any other key.
    fn dict_group_of(&mut self, columns: &[&Column], rows: &[usize]) -> Option<Vec<u32>> {
        let [col] = columns else {
            return None;
        };
        let ColumnVec::Dict(d) = col.data() else {
            return None;
        };
        if !d.extra().is_empty() {
            return None;
        }
        let mut groups = self.take_dict_groups(&d.dict);
        let mut null = None;
        let mut group_of = Vec::with_capacity(rows.len());
        // Every row (the rows ascend) of a column without a NULL: the codes in place.
        if rows.len() == d.codes.len() && crate::kernels::all_valid(col.validity()) {
            for code in &d.codes {
                let code = *code as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                group_of.push(groups[code]);
            }
            self.dense = DenseGroups::Dict(d.dict.clone(), groups);
            return Some(group_of);
        }
        for &r in rows {
            let g = if col.validity()[r] {
                let code = d.codes[r] as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                groups[code]
            } else {
                match null {
                    Some(g) => g,
                    None => *null.insert(self.group_index(vec![Value::Null])),
                }
            };
            group_of.push(g);
        }
        self.dense = DenseGroups::Dict(d.dict.clone(), groups);
        Some(group_of)
    }

    /// Adds the kernel's slots to their groups (each typed key becomes a `Value` once, here).
    fn merge_kernel(&mut self) {
        let kernel = match self.kernel.take() {
            Some(kernel) => {
                let totals = kernel.totals();
                let charged = kernel.charged_bytes();
                drop(kernel);
                self.mem.release(charged);
                totals
            }
            None => Vec::new(),
        };
        let sparse = std::mem::take(&mut self.sparse);
        if self.q.group_by.is_empty() || !self.counts.is_empty() {
            self.merge_totals(kernel);
            self.merge_totals(sparse.totals());
            return;
        }
        let sparse_len = match &sparse {
            SparseGroups::Empty => 0,
            SparseGroups::Zero { len, .. }
            | SparseGroups::One { len, .. }
            | SparseGroups::Two { len, .. } => *len,
            SparseGroups::Many { keys, .. } => keys.len(),
        };
        let sparse_charged = sparse.charged();
        let n = kernel.len() + sparse_len;
        let target = n.saturating_mul(crate::meter::GROUP_BYTES);
        self.mem.charge(target.saturating_sub(sparse_charged));
        if self.mem.check().is_err() {
            return;
        }
        if n > 0 {
            self.keys[0] = Column::with_capacity(self.q.output[0].1, n);
            self.counts.reserve(n);
            for (s, agg) in self.sums.iter_mut().zip(&self.q.aggs) {
                if agg.column.is_some() {
                    s.reserve(n);
                }
            }
        }
        let mut kernel = kernel.into_iter().peekable();
        match sparse {
            SparseGroups::Empty => {}
            SparseGroups::Zero { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let extra_rows = kernel.next_if(|t| t.key == s.key).map_or(0, |t| t.rows);
                    self.push_group(s.key, s.rows + extra_rows, |_| 0);
                }
            }
            SparseGroups::One { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == s.key);
                    let (extra_rows, extra_sum) = match &both {
                        Some(t) => (t.rows, t.sums[0]),
                        None => (0, 0),
                    };
                    self.push_group(s.key, s.rows + extra_rows, |_| s.sum + extra_sum);
                }
            }
            SparseGroups::Two { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == s.key);
                    let (extra_rows, extra0, extra1) = match &both {
                        Some(t) => (t.rows, t.sums[0], t.sums[1]),
                        None => (0, 0, 0),
                    };
                    let totals = [s.sums[0] + extra0, s.sums[1] + extra1];
                    self.push_group(s.key, s.rows + extra_rows, |a| totals[a]);
                }
            }
            SparseGroups::Many {
                keys, rows, sums, ..
            } => {
                let mut order: Vec<u32> = (0..u32::try_from(keys.len()).expect("fits")).collect();
                order.sort_unstable_by_key(|s| keys[*s as usize]);
                for slot in order {
                    let slot = slot as usize;
                    let key = keys[slot];
                    while let Some(t) = kernel.next_if(|t| t.key < key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == key);
                    let (krows, more) = match &both {
                        Some(t) => (t.rows, Some(&t.sums)),
                        None => (0, None),
                    };
                    self.push_group(key, rows[slot] + krows, |a| {
                        sums[a][slot] + more.map_or(0, |m| m[a])
                    });
                }
            }
        }
        for t in kernel {
            self.push_group(t.key, t.rows, |a| t.sums[a]);
        }
    }

    /// A new group of key `key` with `rows` rows and the summed aggregates' sums `sum_at`
    /// (by kernel order), without the key index: only for the last groups made
    /// ([`Aggregator::merge_kernel`]), distinct keys.
    fn push_group(&mut self, key: i64, rows: u64, sum_at: impl Fn(usize) -> i128) {
        let q = self.q;
        crate::kernels::count_group_keys(1);
        push_int_key(&mut self.keys[0], key);
        self.counts
            .push(usize::try_from(rows).expect("rows fit usize"));
        let rows = i64::try_from(rows).expect("rows fit i64");
        let mut summed = 0;
        for (a, agg) in q.aggs.iter().enumerate() {
            if agg.column.is_some() {
                let mut s = Sums {
                    non_null: rows,
                    ..Sums::default()
                };
                if matches!(agg.func, AggFunc::Sum | AggFunc::Avg) {
                    s.add_i128_only(sum_at(summed));
                    summed += 1;
                }
                self.sums[a].push(s);
            }
        }
    }

    /// Adds kernel slot totals to their groups (at `finish`, and at a re-base's flush).
    fn merge_totals(&mut self, totals: Vec<SlotTotals>) {
        let q = self.q;
        for t in totals {
            let g = if q.group_by.is_empty() {
                0
            } else {
                let key = int_key_value(q.output[0].1, t.key);
                self.group_index(vec![key])
            } as usize;
            let rows = i64::try_from(t.rows).expect("rows fit i64");
            self.counts[g] += usize::try_from(t.rows).expect("rows fit usize");
            let mut summed = t.sums.iter();
            for (a, agg) in q.aggs.iter().enumerate() {
                if agg.column.is_none() {
                    continue;
                }
                let s = &mut self.sums[a][g];
                s.non_null += rows;
                if matches!(agg.func, AggFunc::Sum | AggFunc::Avg) {
                    s.add_i128_only(*summed.next().expect("a summed aggregate"));
                }
            }
        }
    }

    /// Builds output columns directly from any non-empty [`SparseGroups`] variant
    /// (folding any remaining kernel slots into it) without allocating intermediate `counts` /
    /// `sums` tables or sorting keys ahead of `top_rows_by` / `order_rows`.
    fn finish_sparse_columns(&mut self) -> Result<(Vec<Column>, usize)> {
        let q = self.q;
        let kernel = match self.kernel.take() {
            Some(kernel) => kernel.totals(),
            None => Vec::new(),
        };
        let sparse = std::mem::take(&mut self.sparse);
        match sparse {
            SparseGroups::Zero {
                mut slots,
                mut len,
                mut charged,
            } => {
                for t in kernel {
                    if !SparseGroups::merge_zero(
                        self.mem,
                        &mut slots,
                        &mut len,
                        &mut charged,
                        t.key,
                        t.rows,
                    ) {
                        self.mem.check()?;
                    }
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                SparseGroups::charge_to(
                    self.mem,
                    &mut charged,
                    n.saturating_mul(crate::meter::GROUP_BYTES),
                );
                self.mem.check()?;
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    push_int_key(&mut key_col, s.key);
                }
                columns.push(key_col);
                for (a, agg) in q.aggs.iter().enumerate() {
                    debug_assert_eq!(agg.func, AggFunc::Count);
                    let col = int_column(
                        slots
                            .iter()
                            .map(|s| i64::try_from(s.rows).expect("fits"))
                            .collect(),
                        vec![true; n],
                    );
                    debug_assert_eq!(col.data_type(), q.output[1 + a].1);
                    columns.push(col);
                }
                Ok((columns, n))
            }
            SparseGroups::One {
                mut slots,
                mut len,
                mut charged,
            } => {
                for t in kernel {
                    if !SparseGroups::merge_one(
                        self.mem,
                        &mut slots,
                        &mut len,
                        &mut charged,
                        t.key,
                        t.rows,
                        t.sums[0],
                    ) {
                        self.mem.check()?;
                    }
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                SparseGroups::charge_to(
                    self.mem,
                    &mut charged,
                    n.saturating_mul(crate::meter::GROUP_BYTES),
                );
                self.mem.check()?;
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    push_int_key(&mut key_col, s.key);
                }
                columns.push(key_col);
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            slots
                                .iter()
                                .map(|s| i64::try_from(s.rows).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if out_type.is_decimal() => {
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&out_type.sum_finish(s.sum)?);
                            }
                            col
                        }
                        AggFunc::Sum if agg.input.is_integer() => {
                            let mut vals = Vec::with_capacity(n);
                            for s in &slots {
                                vals.push(
                                    i64::try_from(s.sum)
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&agg.input.sum_finish(s.sum)?);
                            }
                            col
                        }
                        AggFunc::Avg => agg
                            .input
                            .avg_finish_column_i128(slots.iter().map(|s| (s.sum, s.rows)))?,
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type().kind(), out_type.kind());
                    columns.push(col);
                }
                Ok((columns, n))
            }
            SparseGroups::Two {
                mut slots,
                mut len,
                mut charged,
            } => {
                for t in kernel {
                    if !SparseGroups::merge_two(
                        self.mem,
                        &mut slots,
                        &mut len,
                        &mut charged,
                        t.key,
                        t.rows,
                        t.sums[0],
                        t.sums[1],
                    ) {
                        self.mem.check()?;
                    }
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                SparseGroups::charge_to(
                    self.mem,
                    &mut charged,
                    n.saturating_mul(crate::meter::GROUP_BYTES),
                );
                self.mem.check()?;
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    push_int_key(&mut key_col, s.key);
                }
                columns.push(key_col);
                let mut summed = 0usize;
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            slots
                                .iter()
                                .map(|s| i64::try_from(s.rows).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if out_type.is_decimal() => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&out_type.sum_finish(s.sums[si])?);
                            }
                            col
                        }
                        AggFunc::Sum if agg.input.is_integer() => {
                            let si = summed;
                            summed += 1;
                            let mut vals = Vec::with_capacity(n);
                            for s in &slots {
                                vals.push(
                                    i64::try_from(s.sums[si])
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&agg.input.sum_finish(s.sums[si])?);
                            }
                            col
                        }
                        AggFunc::Avg => {
                            let si = summed;
                            summed += 1;
                            agg.input.avg_finish_column_i128(
                                slots.iter().map(|s| (s.sums[si], s.rows)),
                            )?
                        }
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type().kind(), out_type.kind());
                    columns.push(col);
                }
                Ok((columns, n))
            }
            SparseGroups::Many {
                mut slot_of,
                mut keys,
                mut rows,
                mut sums,
                mut charged,
            } => {
                let per_group = crate::meter::GROUP_BYTES
                    .max(32usize.saturating_add(sums.len().saturating_mul(16)));
                for t in kernel {
                    let slot = if let Some(&existing) = slot_of.get(&t.key) {
                        existing as usize
                    } else {
                        let next_len = keys.len() + 1;
                        if !SparseGroups::charge_to(
                            self.mem,
                            &mut charged,
                            next_len.saturating_mul(per_group),
                        ) {
                            self.mem.check()?;
                        }
                        let next = u32::try_from(keys.len()).expect("groups fit in u32");
                        slot_of.insert(t.key, next);
                        keys.push(t.key);
                        rows.push(0);
                        for s in sums.iter_mut() {
                            s.push(0);
                        }
                        next as usize
                    };
                    rows[slot] += t.rows;
                    for (s, &v) in sums.iter_mut().zip(&t.sums) {
                        s[slot] += v;
                    }
                }
                drop(slot_of);
                let n = keys.len();
                crate::kernels::count_group_keys(n);
                SparseGroups::charge_to(
                    self.mem,
                    &mut charged,
                    n.saturating_mul(crate::meter::GROUP_BYTES),
                );
                self.mem.check()?;
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for &k in &keys {
                    push_int_key(&mut key_col, k);
                }
                columns.push(key_col);
                let mut summed = 0usize;
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            rows.iter()
                                .map(|&r| i64::try_from(r).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if out_type.is_decimal() => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for &v in &sums[si] {
                                col.push(&out_type.sum_finish(v)?);
                            }
                            col
                        }
                        AggFunc::Sum if agg.input.is_integer() => {
                            let si = summed;
                            summed += 1;
                            let mut vals = Vec::with_capacity(n);
                            for &v in &sums[si] {
                                vals.push(
                                    i64::try_from(v)
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let si = summed;
                            summed += 1;
                            let mut col = Column::with_capacity(out_type, n);
                            for &v in &sums[si] {
                                col.push(&agg.input.sum_finish(v)?);
                            }
                            col
                        }
                        AggFunc::Avg => {
                            let si = summed;
                            summed += 1;
                            agg.input.avg_finish_column_i128(
                                sums[si].iter().zip(&rows).map(|(&v, &r)| (v, r)),
                            )?
                        }
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type().kind(), out_type.kind());
                    columns.push(col);
                }
                Ok((columns, n))
            }
            SparseGroups::Empty => unreachable!("finish_sparse_columns called only when non-empty"),
        }
    }

    /// The output: groups in key order, then `ORDER BY` and `LIMIT`; one slot per group.
    pub fn finish(mut self) -> Result<(Option<ResultBatch>, Moves)> {
        self.mem.check()?;
        let q = self.q;
        let (columns, n) = if self.counts.is_empty()
            && !q.group_by.is_empty()
            && !matches!(self.sparse, SparseGroups::Empty)
        {
            self.finish_sparse_columns()?
        } else {
            self.merge_kernel();
            self.mem.check()?;
            let n = self.counts.len();
            // Output columns in output order: group keys (per group, not per row), then aggregates.
            let mut columns: Vec<Column> = Vec::with_capacity(q.output.len());
            columns.append(&mut self.keys);
            for (a, (agg, ext)) in q.aggs.iter().zip(self.extremes).enumerate() {
                let out_type = q.output[q.group_by.len() + a].1;
                let col = match (agg.func, agg.column) {
                    (AggFunc::Count, None) => int_column(
                        self.counts
                            .iter()
                            .map(|c| i64::try_from(*c).expect("fits"))
                            .collect(),
                        vec![true; n],
                    ),
                    (AggFunc::Min | AggFunc::Max, Some(_)) => ext.into_column(out_type),
                    (func, Some(_)) => {
                        // A distinct aggregate's sums hold each value's first row only.
                        let func = func.plain().0;
                        let sums = &self.sums[a];
                        // NULL when no input was non-NULL (SUM/AVG); COUNT is never NULL.
                        let some: Vec<bool> = sums.iter().map(|s| s.non_null > 0).collect();
                        match func {
                            AggFunc::Count => {
                                int_column(sums.iter().map(|s| s.non_null).collect(), vec![true; n])
                            }
                            // ADR-0026 / ADR-0058: integer inputs (`Int16`, `Int32`, `Int64`)
                            // sum exactly in `i128` and finish as `Int64` with checked overflow
                            // (or `Decimal(38, 0)` when widened for partial `AVG` pre-aggregation).
                            AggFunc::Sum if agg.input.is_integer() => {
                                let mut col = Column::with_capacity(out_type, n);
                                for s in sums {
                                    if s.non_null == 0 {
                                        col.push_null();
                                    } else {
                                        let sum = s
                                            .exact_i128()
                                            .ok_or(rizzdb_core::Error::NumericOverflow)?;
                                        if out_type.is_decimal() {
                                            col.push(&out_type.sum_finish(sum)?);
                                        } else {
                                            let x = i64::try_from(sum)
                                                .map_err(|_| rizzdb_core::Error::NumericOverflow)?;
                                            col.push_i64(x);
                                        }
                                    }
                                }
                                col
                            }
                            AggFunc::Sum
                                if matches!(
                                    agg.input.physical(),
                                    PhysicalType::I64 | PhysicalType::I128
                                ) =>
                            {
                                let mut col = Column::with_capacity(out_type, n);
                                for s in sums {
                                    col.push(&if s.non_null == 0 {
                                        Value::Null
                                    } else {
                                        let sum = s
                                            .exact_i128()
                                            .ok_or(rizzdb_core::Error::NumericOverflow)?;
                                        if out_type.is_decimal() {
                                            out_type.sum_finish(sum)?
                                        } else {
                                            agg.input.sum_finish(sum)?
                                        }
                                    });
                                }
                                col
                            }
                            AggFunc::Sum if agg.input == DataType::Float32 => Column::new(
                                ColumnVec::Float32(
                                    sums.iter()
                                        .map(|s| rizzdb_core::F32::new(s.float32))
                                        .collect(),
                                ),
                                some,
                            ),
                            AggFunc::Sum => float_column(sums.iter().map(|s| s.float), some),
                            // ADR-0026: exact 192-bit sum divided once via `select_div_scale`
                            // for `Decimal` and single rounding to `f64` for integer types.
                            AggFunc::Avg
                                if matches!(
                                    agg.input.physical(),
                                    PhysicalType::I16
                                        | PhysicalType::I32
                                        | PhysicalType::I64
                                        | PhysicalType::I128
                                ) =>
                            {
                                agg.input.avg_finish_column_i192(sums.iter().map(|s| {
                                    let valid = s.non_null > 0;
                                    let count = s.non_null.max(1).unsigned_abs();
                                    (s.int_lo, s.int_hi, count, valid)
                                }))?
                            }
                            #[allow(clippy::cast_precision_loss)]
                            AggFunc::Avg => float_column(
                                sums.iter().map(|s| s.float / s.non_null.max(1) as f64),
                                some,
                            ),
                            _ => {
                                unreachable!("MIN and MAX are handled above, DISTINCT is taken off")
                            }
                        }
                    }
                    (_, None) => unreachable!("only COUNT(*) has no column"),
                };
                debug_assert_eq!(col.data_type().kind(), out_type.kind());
                columns.push(col);
            }
            (columns, n)
        };
        // Groups in key order (the order of the keys' values, column by column), then
        // stably by ORDER BY on the outputs. Keys are distinct, so no two compare equal.
        let key_columns = &columns[..q.group_by.len()];
        let by_key = |a: &usize, b: &usize| {
            key_columns
                .iter()
                .map(|col| cmp_slots(col, *a, *b))
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        };
        let mut perm: Vec<usize> = (0..n).collect();
        let mut perm = {
            let outputs: Vec<&Column> = columns.iter().collect();
            match q.limit {
                // Select the first `limit` groups of the order (ties in key order), not a
                // sort of every group.
                Some(limit) if limit < n && !q.order_by.is_empty() => {
                    top_rows_by(&outputs, &q.order_by, perm, limit, by_key)
                }
                _ => {
                    perm.sort_unstable_by(by_key);
                    order_rows(&outputs, &q.order_by, perm)
                }
            }
        };
        if let Some(limit) = q.limit {
            perm.truncate(limit);
        }
        let positions: Vec<usize> = (0..columns.len()).collect();
        Ok(emit(columns, n, &positions, &perm))
    }
}
