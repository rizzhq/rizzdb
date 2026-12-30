//! Ordering, top-N selection, key hashing, and columnar `GroupTable` kernels.

use super::*;

/// Group keys (one `Vec<Value>` per group, in first-seen order) and the group of each
/// selected row. Each key column is grouped typed (`assign`: `Dict` codes, `Int64`, `Text`)
/// and several columns' groups are combined pairwise, so a key is built once per group, not per
/// row.
/// How the output columns were built: `moved + gathered` is the number of output columns for
/// a non-empty result and 0 for an empty one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moves {
    /// Columns moved whole.
    pub moved: u32,
    /// Columns gathered row by row.
    pub gathered: u32,
}

/// `sel` stably sorted by the sort keys (output position → `outputs[position]`) with the typed
/// slot comparator; unchanged without keys. Ties keep their order in `sel` (`RowId` order, or
/// group-key order for aggregates).
pub fn order_rows(
    outputs: &[&Column],
    order_by: &[(usize, Order)],
    mut sel: Vec<usize>,
) -> Vec<usize> {
    if order_by.is_empty() {
        return sel;
    }
    let keys: Vec<(&Column, Order)> = order_by.iter().map(|(p, o)| (outputs[*p], *o)).collect();
    sel.sort_by(|&a, &b| {
        for (col, order) in &keys {
            let o = cmp_slots_order(col, a, b, *order);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    sel
}

/// The first `limit` of `rows` (`limit < rows.len()`) in the order of the sort keys, ties
/// by `tie` (a total order of the rows), found by selection instead of a sort of every row.
pub fn top_rows_by(
    outputs: &[&Column],
    order_by: &[(usize, Order)],
    mut rows: Vec<usize>,
    limit: usize,
    tie: impl Fn(&usize, &usize) -> Ordering,
) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    let keys: Vec<(&Column, Order)> = order_by.iter().map(|(p, o)| (outputs[*p], *o)).collect();
    // Many rows for few: with a first key of integers without a NULL, the rows whose key is
    // at least as good as the `limit`-th best are found on the integers alone; the full
    // order is then taken among those.
    if let Some((col, order)) = keys.first()
        && let ColumnVec::Int64(v) = col.data()
        && rows.len() >= 1024
        && rows.len() / 8 >= limit
        && all_valid(col.validity())
    {
        let desc = order.is_desc();
        let mut firsts: Vec<i64> = rows.iter().map(|r| v[*r]).collect();
        let (_, bound, _) = if desc {
            firsts.select_nth_unstable_by(limit - 1, |a, b| b.cmp(a))
        } else {
            firsts.select_nth_unstable(limit - 1)
        };
        let bound = *bound;
        rows.retain(|r| if desc { v[*r] >= bound } else { v[*r] <= bound });
    }
    let cmp = |x: &usize, y: &usize| {
        for (col, order) in &keys {
            let o = cmp_slots_order(col, *x, *y, *order);
            if o != Ordering::Equal {
                return o;
            }
        }
        tie(x, y)
    };
    if rows.len() > limit {
        rows.select_nth_unstable_by(limit - 1, cmp);
        rows.truncate(limit);
    }
    rows.sort_unstable_by(cmp);
    rows
}

/// The output batch: `columns[positions[k]]` for every output position `k`, at the rows of
/// `order`. When `order` is the identity over all `len` rows the columns are moved (no copy),
/// otherwise each is gathered once; no batch if `order` is empty.
pub fn emit(
    mut columns: Vec<Column>,
    len: usize,
    positions: &[usize],
    order: &[usize],
) -> (Option<ResultBatch>, Moves) {
    if order.is_empty() {
        return (None, Moves::default());
    }
    let n = u32::try_from(positions.len()).expect("output columns fit in u32");
    let identity = order.len() == len && order.iter().enumerate().all(|(i, &r)| i == r);
    if identity {
        // SQL queries may project the same input column more than once (`SELECT a, a`).
        // Move each column on its last use and clone on earlier uses so `ResultBatch::new`
        // never receives a drained placeholder column.
        let mut remaining = vec![0usize; columns.len()];
        for &p in positions {
            remaining[p] += 1;
        }
        let mut moved = 0u32;
        let mut gathered = 0u32;
        let out = positions
            .iter()
            .map(|&p| {
                remaining[p] -= 1;
                if remaining[p] == 0 {
                    moved += 1;
                    std::mem::replace(&mut columns[p], Column::empty(DataType::Bool))
                } else {
                    gathered += 1;
                    columns[p].clone()
                }
            })
            .collect();
        (Some(ResultBatch::new(out)), Moves { moved, gathered })
    } else {
        let out = positions
            .iter()
            .map(|&p| columns[p].gather(order))
            .collect();
        (
            Some(ResultBatch::new(out)),
            Moves {
                moved: 0,
                gathered: n,
            },
        )
    }
}

#[cfg(test)]
pub(super) fn group(columns: &[&Column], rows: &[usize]) -> (Vec<Vec<Value>>, Vec<u32>) {
    if columns.is_empty() {
        return group_values(columns, rows);
    }
    let unmetered = rizzdb_core::ctx::Unmetered { micros: 0 };
    let (firsts, group_of) =
        group_firsts(columns, rows, &unmetered).expect("unmetered group_firsts");
    let keys: Vec<Vec<Value>> = firsts
        .iter()
        .map(|r| columns.iter().map(|c| c.get(*r)).collect())
        .collect();
    count_group_keys(keys.len());
    (keys, group_of)
}

/// `group` without the keys: the first selected row of each group (first-seen order) and
/// the group of each selected row, for at least one key column.
///
/// Uses per-statement keyed `FoldMap` and polls `rc.check_cancel()` periodically (`ADR-0105`).
pub fn group_firsts(
    columns: &[&Column],
    rows: &[usize],
    rc: &dyn rizzdb_core::ctx::Resources,
) -> rizzdb_core::Result<(Vec<usize>, Vec<u32>)> {
    let (first, rest) = columns.split_first().expect("a key column");
    let (mut firsts, mut group_of) = assign(first, rows, rc)?;
    let seed = rc.hash_seed();
    for col in rest {
        let (more, other) = assign(col, rows, rc)?;
        let width = more.len() as u64;
        // The pair of two local groups as one number; small products index an array.
        let pairs = firsts.len() as u64 * width;
        let mut dense = if pairs <= 1 << 16 {
            vec![u32::MAX; usize::try_from(pairs).expect("at most 65536").min(1 << 16)]
        } else {
            Vec::new()
        };
        let mut sparse: rizzdb_core::FoldMap<u64, u32> = rizzdb_core::FoldMap::with_seed(seed);
        let mut combined = Vec::new();
        for (j, (g, o)) in group_of.iter_mut().zip(&other).enumerate() {
            if (j & 0xff) == 0 {
                rc.check_cancel()?;
            }
            let pair = u64::from(*g) * width + u64::from(*o);
            let next = u32::try_from(combined.len()).expect("groups fit in u32");
            let slot = if dense.is_empty() {
                sparse.entry(pair).or_insert(next)
            } else {
                let slot = &mut dense[usize::try_from(pair).expect("below 65536")];
                if *slot == u32::MAX {
                    *slot = next;
                }
                slot
            };
            if *slot == next {
                combined.push(rows[j]);
            }
            *g = *slot;
        }
        firsts = combined;
    }
    Ok((firsts, group_of))
}

/// The value of slot `r` as it is stored, without a copy of a text (`Physical::Null` for a
/// NULL slot); `None` for a representation only [`Column::get`] reads.
#[inline]
pub(super) fn slot_physical(col: &Column, r: usize) -> Option<Physical<'_>> {
    if !col.validity()[r] {
        return Some(Physical::Null);
    }
    Some(match col.data() {
        ColumnVec::Int16(v) => Physical::I16(v[r]),
        ColumnVec::Int32(v) => Physical::I32(v[r]),
        ColumnVec::Int64(v) => Physical::I64(v[r]),
        ColumnVec::Int128(v) => Physical::I128(v[r]),
        ColumnVec::Interval(v) => Physical::Interval(v[r]),
        ColumnVec::Float32(v) => Physical::F32(v[r]),
        ColumnVec::Float64(v) => Physical::F64(v[r]),
        ColumnVec::Bool(v) => Physical::Bool(v[r]),
        ColumnVec::Text(v) => Physical::Text(&v[r]),
        ColumnVec::Dict(d) => Physical::Text(d.string(d.codes[r])),
        _ => return None,
    })
}

/// What a NULL adds to a key's hash.
pub(super) const NULL_HASH: u64 = 0x6e75_6c6c;

#[inline]
fn i64_part(x: i64, seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    h.write_u64(x as u64);
    h.finish()
}

/// One value's part of a key's hash, whatever the values before it: a dictionary column's
/// parts are computed once a code ([`rows_hash`]).
pub(super) fn value_hash(p: Physical<'_>, seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    match p {
        Physical::Null => return NULL_HASH,
        Physical::I16(x) => return i64_part(i64::from(x), seed),
        Physical::I32(x) => return i64_part(i64::from(x), seed),
        Physical::I64(x) => return i64_part(x, seed),
        Physical::I128(x) => {
            if let Ok(n) = i64::try_from(x) {
                return i64_part(n, seed);
            }
            x.hash(&mut h);
        }
        Physical::Interval(iv) => iv.hash(&mut h),
        Physical::Bool(b) => h.write_u8(u8::from(b) + 2),
        Physical::F32(x) => x.hash(&mut h),
        Physical::F64(x) => x.hash(&mut h),
        Physical::Text(s) => {
            h.write(s.as_bytes());
        }
        Physical::Json(j) => j.hash(&mut h),
        Physical::Bytes(b) => {
            h.write(b);
        }
        Physical::Array(a) => a.hash(&mut h),
    }
    h.finish()
}

pub(super) fn hash_physical(h: &mut rizzdb_core::FoldHasher, p: Physical<'_>, seed: (u64, u64)) {
    h.write_u64(value_hash(p, seed));
}

/// `value_hash` of a text.
pub fn text_hash(s: &str, seed: (u64, u64)) -> u64 {
    value_hash(Physical::Text(s), seed)
}

/// [`key_hash`] of a single non-NULL `Text` key, without allocating a `Vec<Value>`.
#[inline]
pub fn single_text_key_hash(s: &str, seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    h.write_u64(value_hash(Physical::Text(s), seed));
    h.finish()
}

/// [`key_hash`] of a single non-NULL `I64` key, without allocating a `Vec<Value>`.
#[inline]
pub fn single_i64_key_hash(x: i64, seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    h.write_u64(i64_part(x, seed));
    h.finish()
}

/// [`key_hash`] of a non-NULL `(Text, I64)` (when `text_first`) or `(I64, Text)` pair given the
/// precomputed [`text_hash`] of the text key, without allocating a `Vec<Value>`.
#[inline]
pub fn pair_text_i64_key_hash(th: u64, x: i64, text_first: bool, seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    let ih = i64_part(x, seed);
    if text_first {
        h.write_u64(th);
        h.write_u64(ih);
    } else {
        h.write_u64(ih);
        h.write_u64(th);
    }
    h.finish()
}

/// [`key_hash`] of a single `NULL` key, without allocating a `Vec<Value>`.
#[inline]
pub fn single_null_key_hash(seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    h.write_u64(NULL_HASH);
    h.finish()
}

/// [`slots_hash`] of each of `rows`, a key column at a time: integers from their slice, a
/// column of dictionary codes from `of_code[k]` where the caller has its codes' hashes
/// ([`text_hash`], for every code of a valid row).
pub fn rows_hash(
    columns: &[&Column],
    rows: &[usize],
    of_code: &[Option<&[u64]>],
    seed: (u64, u64),
) -> Vec<u64> {
    let mut hashes = vec![rizzdb_core::FoldHasher::with_seed(seed); rows.len()];
    for (col, of_code) in columns.iter().zip(of_code) {
        let valid = col.validity();
        match (col.data(), of_code) {
            (ColumnVec::Int64(v), _) => {
                for (h, &r) in hashes.iter_mut().zip(rows) {
                    h.write_u64(if valid[r] {
                        i64_part(v[r], seed)
                    } else {
                        NULL_HASH
                    });
                }
            }
            (ColumnVec::Dict(d), Some(of_code)) => {
                for (h, &r) in hashes.iter_mut().zip(rows) {
                    h.write_u64(if valid[r] {
                        of_code[d.codes[r] as usize]
                    } else {
                        NULL_HASH
                    });
                }
            }
            _ => {
                for (h, &r) in hashes.iter_mut().zip(rows) {
                    match slot_physical(col, r) {
                        Some(p) => hash_physical(h, p, seed),
                        None => hash_physical(h, col.get(r).physical(), seed),
                    }
                }
            }
        }
    }
    hashes.iter().map(Hasher::finish).collect()
}

/// The groups of an aggregation by their keys' hashes: open addressing over slots of a
/// hash's upper half and a group, so a probe reads one slot before it reads a key, and the
/// table grows from the groups' stored hashes without reading a key.
pub struct GroupTable {
    /// `0`: empty; else the hash's upper 32 bits above the group's number plus one.
    pub(super) slots: rizzdb_core::TrackedVec<u64>,
    /// Each group's hash, in group order.
    pub(super) hashes: rizzdb_core::TrackedVec<u64>,
}

impl Default for GroupTable {
    fn default() -> Self {
        Self::new(rizzdb_core::ctx::SharedResources::default())
    }
}

impl GroupTable {
    /// Creates an empty group hash table charging its `slots` and `hashes` buffers against `res`.
    #[must_use]
    pub fn new(res: rizzdb_core::ctx::SharedResources) -> Self {
        Self {
            slots: rizzdb_core::TrackedVec::new_query(res.clone()),
            hashes: rizzdb_core::TrackedVec::new_query(res),
        }
    }

    /// The group with `hash` that `is_key` accepts.
    #[inline]
    pub fn find(&self, hash: u64, mut is_key: impl FnMut(usize) -> bool) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let tag = hash >> 32;
        // Below the table's length.
        #[allow(clippy::cast_possible_truncation)]
        let mut i = hash as usize & mask;
        loop {
            let slot = self.slots[i];
            if slot == 0 {
                return None;
            }
            if slot >> 32 == tag {
                // The lower half: the group plus one.
                #[allow(clippy::cast_possible_truncation)]
                let g = slot as u32 - 1;
                if is_key(g as usize) {
                    return Some(g);
                }
            }
            i = (i + 1) & mask;
        }
    }

    /// Reads the first slot each of `hashes` probes, so the lookups that follow find them in
    /// the processor's cache: the reads do not depend on one another and overlap, where a
    /// lookup after a lookup waits for each slot in turn.
    #[inline]
    pub fn touch(&self, hashes: &[u64]) {
        if self.slots.len() < 1 << 15 {
            return; // a table that small is in the cache
        }
        let mask = self.slots.len() - 1;
        let mut seen = 0;
        for hash in hashes {
            #[allow(clippy::cast_possible_truncation)]
            let i = *hash as usize & mask;
            seen ^= self.slots[i];
        }
        std::hint::black_box(seen);
    }

    /// A new group with `hash`: its number, the count of groups before it.
    ///
    /// # Errors
    ///
    /// Returns `MemoryBudgetExceeded` or `QueryCancelled` if growing `hashes` or rehashing `slots`
    /// exceeds the statement budget or cancels mid-rehash (leaving `self` unchanged).
    pub fn try_insert(&mut self, hash: u64) -> rizzdb_core::Result<u32> {
        let g = u32::try_from(self.hashes.len())
            .ok()
            .filter(|g| *g < u32::MAX)
            .expect("groups fit in u32");
        self.hashes.try_reserve(1)?;
        let next_len = self.hashes.len() + 1;
        // At most half full.
        if next_len * 2 > self.slots.len() {
            let len = (self.slots.len() * 2).max(16);
            let mut next_slots = self.slots.new_empty_like();
            next_slots.try_resize(len, 0)?;
            for (existing_g, existing_hash) in self.hashes.iter().enumerate() {
                if (existing_g & 0x3ff) == 0 {
                    // Check cancel through the underlying query allocator before swapping slots.
                    let mut probe = next_slots.new_empty_like();
                    probe.try_reserve(0)?;
                }
                // Checked above for the last group.
                #[allow(clippy::cast_possible_truncation)]
                Self::place(&mut next_slots, *existing_hash, existing_g as u32);
            }
            Self::place(&mut next_slots, hash, g);
            self.slots = next_slots;
            self.hashes.try_push(hash)?;
        } else {
            self.hashes.try_push(hash)?;
            Self::place(&mut self.slots, hash, g);
        }
        Ok(g)
    }

    pub(super) fn place(slots: &mut [u64], hash: u64, g: u32) {
        let mask = slots.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut i = hash as usize & mask;
        while slots[i] != 0 {
            i = (i + 1) & mask;
        }
        slots[i] = (hash >> 32) << 32 | u64::from(g + 1);
    }
}

/// The hash of a group key: the same for the key's values ([`key_hash`]) and for the slots
/// of key columns that hold them ([`slots_hash`]).
pub fn key_hash(key: &[Value], seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    for v in key {
        hash_physical(&mut h, v.physical(), seed);
    }
    h.finish()
}

/// [`key_hash`] of row `r` of the key `columns`.
pub fn slots_hash(columns: &[&Column], r: usize, seed: (u64, u64)) -> u64 {
    let mut h = rizzdb_core::FoldHasher::with_seed(seed);
    for col in columns {
        match slot_physical(col, r) {
            Some(p) => hash_physical(&mut h, p, seed),
            None => hash_physical(&mut h, col.get(r).physical(), seed),
        }
    }
    h.finish()
}

/// Whether slot `r` of `col` holds `v`.
#[inline]
pub fn slot_is(col: &Column, r: usize, v: &Value) -> bool {
    match slot_physical(col, r) {
        Some(p) => p == v.physical_for(col.data_type()),
        None => col.get(r) == *v,
    }
}

/// Whether slot `i` of `a` and slot `j` of `b` hold one value (columns of one type, in any
/// representation: a text and a dictionary code alike).
#[inline]
pub fn slots_same(a: &Column, i: usize, b: &Column, j: usize) -> bool {
    if let (ColumnVec::Int64(x), ColumnVec::Int64(y)) = (a.data(), b.data()) {
        let (valid, other) = (a.validity()[i], b.validity()[j]);
        return valid == other && (!valid || x[i] == y[j]);
    }
    match (slot_physical(a, i), slot_physical(b, j)) {
        // One shared string (a key copied from the rows of another batch): equal without
        // reading it.
        (Some(Physical::Text(x)), Some(Physical::Text(y))) => {
            (x.as_ptr() == y.as_ptr() && x.len() == y.len()) || x == y
        }
        (Some(x), Some(y)) => x == y,
        _ => a.get(i) == b.get(j),
    }
}

/// One key column: the first selected row of each of its groups (first-seen order) and the
/// group of each selected row. NULL is one group of its own.
pub(super) fn assign(
    col: &Column,
    rows: &[usize],
    rc: &dyn rizzdb_core::ctx::Resources,
) -> rizzdb_core::Result<(Vec<usize>, Vec<u32>)> {
    match col.data() {
        ColumnVec::Dict(d) if d.code_count() <= 2 * rows.len() + 64 => {
            // alloc-bounded: guard above enforces d.code_count() <= 2 * rows.len() + 64
            let mut slots = vec![u32::MAX; d.code_count()];
            assign_by(
                col,
                rows,
                rc,
                |r| d.codes[r],
                |code, next| {
                    let slot = &mut slots[code as usize];
                    if *slot == u32::MAX {
                        *slot = next;
                    }
                    *slot
                },
            )
        }
        ColumnVec::Dict(d) => assign_hashed(col, rows, |r| d.codes[r], rc),
        ColumnVec::Int16(v) => assign_hashed(col, rows, |r| v[r], rc),
        ColumnVec::Int32(v) => assign_hashed(col, rows, |r| v[r], rc),
        ColumnVec::Int64(v) => assign_hashed(col, rows, |r| v[r], rc),
        ColumnVec::Text(v) => assign_hashed(col, rows, |r| v[r].as_ref(), rc),
        ColumnVec::Float32(v) => assign_hashed(col, rows, |r| v[r], rc),
        ColumnVec::Float64(v) => assign_hashed(col, rows, |r| v[r], rc),
        ColumnVec::Bool(v) => assign_hashed(col, rows, |r| v[r], rc),
        _ => assign_hashed(col, rows, |r| col.get(r), rc),
    }
}

pub(super) fn assign_hashed<K: Eq + Hash>(
    col: &Column,
    rows: &[usize],
    key: impl Fn(usize) -> K,
    rc: &dyn rizzdb_core::ctx::Resources,
) -> rizzdb_core::Result<(Vec<usize>, Vec<u32>)> {
    let mut map: rizzdb_core::FoldMap<K, u32> = rizzdb_core::FoldMap::with_seed(rc.hash_seed());
    assign_by(col, rows, rc, key, |k, next| *map.entry(k).or_insert(next))
}

/// [`assign`] with the column's key of a row and `slot(key, next)`, which returns the key's
/// group, `next` if it is new.
pub(super) fn assign_by<K>(
    col: &Column,
    rows: &[usize],
    rc: &dyn rizzdb_core::ctx::Resources,
    key: impl Fn(usize) -> K,
    mut slot: impl FnMut(K, u32) -> u32,
) -> rizzdb_core::Result<(Vec<usize>, Vec<u32>)> {
    let mut firsts = Vec::new();
    let mut null = None;
    let mut group_of = Vec::with_capacity(rows.len());
    for (idx, &r) in rows.iter().enumerate() {
        if (idx & 0xff) == 0 {
            rc.check_cancel()?;
        }
        let next = u32::try_from(firsts.len()).expect("groups fit in u32");
        let g = if col.validity()[r] {
            slot(key(r), next)
        } else {
            *null.get_or_insert(next)
        };
        if g == next {
            firsts.push(r);
        }
        group_of.push(g);
    }
    Ok((firsts, group_of))
}

#[cfg(feature = "testing")]
thread_local! {
    /// The `Vec<Value>` group keys this thread's aggregations built (test-only reading,
    /// `group_key_values`). A batch builds one per local group (one per row for several key
    /// columns), and the aggregator one more per new global group.
    static GROUP_KEY_VALUES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "testing")]
thread_local! {
    /// The rows this thread's aggregations folded by the typed kernel
    /// (test and measurement reading, `kernel_rows`).
    static KERNEL_ROWS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts `n` rows folded by the kernel (`KERNEL_ROWS`; a no-op without the `testing`
/// feature).
#[inline]
pub fn count_kernel_rows(n: usize) {
    #[cfg(feature = "testing")]
    KERNEL_ROWS.with(|c| c.set(c.get() + n as u64));
    #[cfg(not(feature = "testing"))]
    let _ = n;
}

/// **Test and measurement only:** the rows the calling thread's aggregations folded by the
/// typed kernel so far.
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn kernel_rows() -> u64 {
    KERNEL_ROWS.with(std::cell::Cell::get)
}

/// Counts `n` group keys built (`GROUP_KEY_VALUES`; a no-op without the `testing` feature).
#[inline]
pub fn count_group_keys(n: usize) {
    #[cfg(feature = "testing")]
    GROUP_KEY_VALUES.with(|c| c.set(c.get() + n as u64));
    #[cfg(not(feature = "testing"))]
    let _ = n;
}

/// **Test and measurement only:** the `Vec<Value>` group keys the calling thread's
/// aggregations have built so far (`GROUP_KEY_VALUES`).
#[cfg(feature = "testing")]
#[doc(hidden)]
pub fn group_key_values() -> u64 {
    GROUP_KEY_VALUES.with(std::cell::Cell::get)
}

/// Any columns: one `Vec<Value>` key per row (no key column: one group; the oracle of
/// [`group`] in tests).
#[cfg(test)]
pub(super) fn group_values(columns: &[&Column], rows: &[usize]) -> (Vec<Vec<Value>>, Vec<u32>) {
    let mut index: FxMap<Vec<Value>, u32> = FxMap::default();
    let mut keys = Vec::new();
    let mut group_of = Vec::with_capacity(rows.len());
    for &r in rows {
        let key: Vec<Value> = columns.iter().map(|c| c.get(r)).collect();
        count_group_keys(1);
        let g = match index.get(&key) {
            Some(g) => *g,
            None => {
                let g = u32::try_from(keys.len()).expect("groups fit in u32");
                index.insert(key.clone(), g);
                keys.push(key);
                g
            }
        };
        group_of.push(g);
    }
    (keys, group_of)
}
