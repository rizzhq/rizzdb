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
mod finish;
mod fold;

pub(super) fn int_column(values: Vec<i64>, validity: Vec<bool>) -> Column {
    Column::new(ColumnVec::Int64(values), validity)
}

/// A typed `Float64` output column; NULL where `validity` is false.
pub(super) fn float_column(values: impl Iterator<Item = f64>, validity: Vec<bool>) -> Column {
    Column::new(ColumnVec::Float64(values.map(F64::new).collect()), validity)
}

/// Whether `p` is one of the 64-bit-widening signed integer physical types (`I16`, `I32`, `I64`).
#[inline]
pub(super) fn is_int_physical(p: PhysicalType) -> bool {
    matches!(p, PhysicalType::I16 | PhysicalType::I32 | PhysicalType::I64)
}

/// Whether `col` stores an `Int16`, `Int32`, or `Int64` vector.
#[inline]
pub(super) fn is_int_col(col: &Column) -> bool {
    matches!(
        col.data(),
        ColumnVec::Int16(_) | ColumnVec::Int32(_) | ColumnVec::Int64(_)
    )
}

/// Whether slot `g` of an integer column `col` equals `x`.
#[inline]
pub(super) fn int_slot_eq(col: &Column, g: usize, x: i64) -> bool {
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
pub(super) fn int_key_value(dt: DataType, x: i64) -> Value {
    match dt.physical() {
        PhysicalType::I16 => Value::from_physical(dt, rizzdb_core::Physical::I16(x as i16)),
        PhysicalType::I32 => Value::from_physical(dt, rizzdb_core::Physical::I32(x as i32)),
        _ => Value::from_physical(dt, rizzdb_core::Physical::I64(x)),
    }
}

/// Appends a non-NULL integer key `x` to an `Int16`, `Int32`, or `Int64` key column.
#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(super) fn push_int_key(col: &mut Column, x: i64) {
    match col.data_type().physical() {
        PhysicalType::I16 | PhysicalType::I32 => col.push(&int_key_value(col.data_type(), x)),
        _ => col.push_i64(x),
    }
}

/// Borrows `&[i64]` directly for `Int64` or widens `Int16`/`Int32` into reusable L1-hot `scratch`.
#[inline]
pub(super) fn borrow_or_widen_int<'a>(
    col: &'a Column,
    scratch: &'a mut Vec<i64>,
) -> Option<&'a [i64]> {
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
pub(super) struct CodeTexts {
    pub(super) dict: DictEntries,
    pub(super) hashes: Vec<u64>,
    pub(super) strings: Vec<Option<std::sync::Arc<str>>>,
}

impl CodeTexts {
    #[inline]
    pub(super) fn approx_bytes(&self) -> usize {
        self.hashes
            .capacity()
            .saturating_mul(std::mem::size_of::<u64>())
            .saturating_add(
                self.strings
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Option<std::sync::Arc<str>>>()),
            )
    }
}

/// Maximum flat table size for dense group-ID lookup caches (`<= 256 KiB` of `u32`s).
pub(super) const DENSE_GROUP_MAX: usize = 65_536;

/// Dense direct-indexed group cache for one integer key column (when `Kernel` does not apply,
/// such as grouped `MIN`/`MAX` or `Float64` `SUM`/`AVG`).
pub(super) struct DenseIntGroups {
    pub(super) base: i64,
    pub(super) groups: Vec<u32>,
}

/// Dense 2D direct-indexed group cache for a `(Int, Dict)` or `(Dict, Int)` key pair.
pub(super) struct DensePairGroups {
    pub(super) base: i64,
    pub(super) int_span: usize,
    pub(super) dict: DictEntries,
    pub(super) groups: Vec<u32>,
}

/// Dense 2D direct-indexed group cache for an `(Int, Int)` key pair.
pub(super) struct DenseIntPairGroups {
    pub(super) base0: i64,
    pub(super) span0: usize,
    pub(super) base1: i64,
    pub(super) span1: usize,
    pub(super) groups: Vec<u32>,
}

/// At most one dense direct-indexed group lookup cache is active for a given `GROUP BY` shape.
#[derive(Default)]
pub(super) enum DenseGroups {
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

impl DenseGroups {
    #[inline]
    pub(super) fn approx_bytes(&self) -> usize {
        let cap = match self {
            Self::None => 0,
            Self::Dict(_, g) => g.capacity(),
            Self::Int(c) => c.groups.capacity(),
            Self::IntDict(c) => c.groups.capacity(),
            Self::IntInt(c) => c.groups.capacity(),
        };
        cap.saturating_mul(std::mem::size_of::<u32>())
    }
}

/// The state of an aggregation folded batch by batch: per group (keyed by its `GROUP BY`
/// values; one group without `GROUP BY`) the row count, per aggregate the typed sums and the
/// running `MIN`/`MAX`. Folding the batches of a scan in order equals aggregating their
/// concatenation in one batch: sums add in row order, and the running extremes keep the first
/// minimum and the last maximum, as `Iterator::min`/`max` do.
pub struct Aggregator<'q> {
    pub(super) q: &'q BoundQuery,
    pub(super) mem: &'q crate::meter::Meter<'q>,
    /// The groups by the hash of their keys ([`crate::kernels::key_hash`]). Group indexes
    /// are in first-seen order.
    pub(super) table: crate::kernels::GroupTable,
    /// One string for each text a key column of dictionary codes has given
    /// ([`Aggregator::groups_by_hash`]): keys pushed from there hold these, so a row's key
    /// and a group's are one text when they are one pointer, without reading the text.
    pub(super) strings: rizzdb_core::FoldSet<std::sync::Arc<str>>,
    /// Per key column, what `groups_by_hash` knows of the codes of the last dictionary it
    /// saw there, kept while batches bring that dictionary.
    pub(super) code_texts: Vec<Option<CodeTexts>>,
    /// Bytes currently charged to `self.mem` for `self.code_texts[k]`.
    pub(super) code_texts_charged: Vec<usize>,
    /// The last batch grouped on its own held mostly groups of one row: the rows of the
    /// batches after it are looked up in `table` one by one, without the batch's grouping.
    pub(super) direct: bool,
    /// Dense direct-indexed group lookup cache for the query's `GROUP BY` key shape.
    pub(super) dense: DenseGroups,
    /// Bytes currently charged to `self.mem` for `self.dense`.
    pub(super) dense_charged: usize,
    /// Reusable per-batch group-index scratch buffer to avoid per-batch allocation.
    pub(super) group_buf: Vec<u32>,
    /// Reusable per-batch `i64` widening buffers for `Int16`/`Int32` key columns.
    pub(super) key_i64_buf: [Vec<i64>; 2],
    /// Reusable per-batch `i64` widening buffers for `Int16`/`Int32` summed kernel inputs.
    pub(super) sum_i64_bufs: Vec<Vec<i64>>,
    /// Per `GROUP BY` column, the groups' keys (a slot per group, the output's type).
    pub(super) keys: Vec<Column>,
    pub(super) counts: Vec<usize>,
    /// Per aggregate, per group (`COUNT(col)`, `SUM`, `AVG`).
    pub(super) sums: Vec<Vec<Sums>>,
    /// Per aggregate, per group (`MIN`, `MAX`, typed per input column).
    pub(super) extremes: Vec<Extremes>,
    /// Per aggregate: the values a `DISTINCT` one has seen (empty for another).
    pub(super) distinct: Vec<Distinct>,
    /// The typed kernel, when the query's shape allows it (no key or one integer key;
    /// only `COUNT`, and `SUM`/`AVG` of integer inputs), merged at `finish`.
    pub(super) kernel: Option<Kernel>,
    /// The aggregates the kernel sums (`SUM`, `AVG`), in kernel order.
    pub(super) summed: Vec<usize>,
    /// The kernel's columns, fixed per query (no per-batch setup): the
    /// summed inputs in kernel order, and every aggregated column once (its NULL check).
    pub(super) summed_columns: Vec<ColumnId>,
    pub(super) counted_columns: Vec<ColumnId>,
    /// The kernel's shape for keys beyond its span ([`SparseGroups`]).
    pub(super) sparse: SparseGroups,
}

/// Keyed folded-multiply hash of one `i64` key for [`SparseGroups`] (`ADR-0105`).
#[inline]
pub(crate) fn sparse_hash(key: i64, seed: (u64, u64)) -> usize {
    let (init, mult) = rizzdb_core::fold_seed_pair(seed);
    let h = rizzdb_core::folded_mul((key as u64) ^ init, mult);
    #[allow(clippy::cast_possible_truncation)]
    let out = h as usize;
    out
}

/// 16-byte single-cache-line group entry for `COUNT`-only sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot).
#[derive(Clone, Copy, Default)]
pub(super) struct SparseSlot0 {
    pub(super) key: i64,
    pub(super) rows: u64,
}

/// 32-byte single-cache-line group entry for 1-sum sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot; two entries share one 64-byte cache line).
#[derive(Clone, Copy, Default)]
pub(super) struct SparseSlot1 {
    pub(super) key: i64,
    pub(super) rows: u64,
    pub(super) sum: i128,
}

/// 48-byte single-cache-line group entry for 2-sum sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot).
#[derive(Clone, Copy, Default)]
pub(super) struct SparseSlot2 {
    pub(super) key: i64,
    pub(super) rows: u64,
    pub(super) sums: [i128; 2],
}

/// Typed groups for one `I64` key whose values span more than the kernel's dense window
/// ([`MAX_SPAN`]). For 0, 1, or 2 summed columns, key, row count, and exact `i128` sums live
/// together in one 16-, 32-, or 48-byte flat open-addressing slot (`rows == 0` empty sentinel) so
/// each input row touches a single cache line with 64-ahead prefetch.
#[derive(Default)]
pub(super) enum SparseGroups {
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
        slot_of: rizzdb_core::FoldMap<i64, u32>,
        keys: Vec<i64>,
        rows: Vec<u64>,
        sums: Vec<Vec<i128>>,
        charged: usize,
    },
}

impl SparseGroups {
    /// Bytes already charged to `crate::budget` by this sparse table.
    pub(super) fn charged(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Zero { charged, .. }
            | Self::One { charged, .. }
            | Self::Two { charged, .. }
            | Self::Many { charged, .. } => *charged,
        }
    }

    /// Raises `*charged` to at least `target` via `mem`; returns `false` if the query's memory
    /// pool has been exceeded so callers stop allocating immediately without drifting `*charged`.
    #[inline]
    pub(super) fn charge_to(
        mem: &crate::meter::Meter<'_>,
        charged: &mut usize,
        target: usize,
    ) -> bool {
        if target > *charged {
            let delta = target - *charged;
            if !mem.try_charge(delta) {
                return false;
            }
            *charged = target;
            return mem.check().is_ok();
        }
        true
    }

    /// Lowers `*charged` down to `target` when sparse backing buffers are dropped or shrunk.
    #[inline]
    pub(super) fn release_to(mem: &crate::meter::Meter<'_>, charged: &mut usize, target: usize) {
        if *charged > target {
            let give = *charged - target;
            mem.release(give);
            *charged = target;
        }
    }

    pub(super) fn grow_zero(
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
        let seed = mem.hash_seed();
        let mask = cap - 1;
        let mut next = vec![SparseSlot0::default(); cap];
        for (slot_idx, s) in slots.iter().enumerate() {
            if (slot_idx & 0x3ff) == 0
                && let Err(e) = mem.check_cancel()
            {
                mem.record_refusal(e);
                return false;
            }
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key, seed) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
        true
    }

    pub(super) fn grow_one(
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
        let seed = mem.hash_seed();
        let mask = cap - 1;
        let mut next = vec![SparseSlot1::default(); cap];
        for (slot_idx, s) in slots.iter().enumerate() {
            if (slot_idx & 0x3ff) == 0
                && let Err(e) = mem.check_cancel()
            {
                mem.record_refusal(e);
                return false;
            }
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key, seed) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
        true
    }

    pub(super) fn grow_two(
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
        let seed = mem.hash_seed();
        let mask = cap - 1;
        let mut next = vec![SparseSlot2::default(); cap];
        for (slot_idx, s) in slots.iter().enumerate() {
            if (slot_idx & 0x3ff) == 0
                && let Err(e) = mem.check_cancel()
            {
                mem.record_refusal(e);
                return false;
            }
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key, seed) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
        true
    }

    pub(super) fn merge_zero(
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
        let mut idx = sparse_hash(key, mem.hash_seed()) & mask;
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

    pub(super) fn merge_one(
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
        let mut idx = sparse_hash(key, mem.hash_seed()) & mask;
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
    pub(super) fn merge_two(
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
        let mut idx = sparse_hash(key, mem.hash_seed()) & mask;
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
    pub(super) fn fold(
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
        let seed = mem.hash_seed();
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
                    slot_of: rizzdb_core::FoldMap::with_seed(seed),
                    keys: Vec::new(),
                    rows: Vec::new(),
                    // alloc-bounded: O(schema) aggregate expression count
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
                    if let Err(e) = mem.check_cancel() {
                        mem.record_refusal(e);
                        return;
                    }
                    if (*len + chunk.len()) * 2 >= slots.len()
                        && !Self::grow_zero(mem, slots, charged)
                    {
                        return;
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(chunk) {
                        *h = sparse_hash(key, seed) & mask;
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
                    if let Err(e) = mem.check_cancel() {
                        mem.record_refusal(e);
                        return;
                    }
                    if (*len + kchunk.len()) * 2 >= slots.len()
                        && !Self::grow_one(mem, slots, charged)
                    {
                        return;
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(kchunk) {
                        *h = sparse_hash(key, seed) & mask;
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
                    if let Err(e) = mem.check_cancel() {
                        mem.record_refusal(e);
                        return;
                    }
                    if (*len + kchunk.len()) * 2 >= slots.len()
                        && !Self::grow_two(mem, slots, charged)
                    {
                        return;
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(kchunk) {
                        *h = sparse_hash(key, seed) & mask;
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
                    if (j & 0xff) == 0
                        && let Err(e) = mem.check_cancel()
                    {
                        mem.record_refusal(e);
                        return;
                    }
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
    pub(super) fn totals(self) -> Vec<SlotTotals> {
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
