//! The values a `DISTINCT` aggregate has seen (`COUNT(DISTINCT x)`, `SUM`, `AVG`): per
//! aggregate, the set of (group, value) pairs, so that only a pair's first row is folded.
//!
//! A value is a 64-bit key: an integer itself, any other value its number in the order of
//! first appearance (strings and other values are kept once, not once per group). When the
//! keys lie in a small span (small-range integers, or dictionary/value codes up to
//! `DENSE_MAX_SPAN`), each group marks seen keys in a dense bitset rather than hashing every
//! `(group, key)` pair; wider spans or larger group counts fall back transparently to a hash
//! set. The set's memory is charged to the query's budget as it grows.

use std::sync::Arc;

use rizzdb_core::{Column, ColumnVec, Value};

use rizzdb_core::FoldMap;

/// The bytes charged per (group, value) pair: its entry and the table's spare room.
const PAIR_BYTES: usize = 32;
/// The bytes charged per kept value besides its own: its entry in the value table.
const VALUE_BYTES: usize = 48;
/// Maximum key span kept in a per-group dense bitset (65 536 bits = 8 KiB per group).
const DENSE_MAX_SPAN: usize = 65_536;
/// Maximum total dense bitset bytes across all groups before falling back to the hash set.
const DENSE_MAX_BYTES: usize = 1 << 20;
/// Bias bit mapping signed `i64` order onto unsigned `u64` order.
const SIGN_BIT: u64 = 1 << 63;

#[inline(always)]
fn bias_i64(v: i64) -> u64 {
    v.cast_unsigned() ^ SIGN_BIT
}

#[inline(always)]
fn unbias_to_raw(biased: u64) -> u64 {
    biased ^ SIGN_BIT
}

/// Per-group dense bitset over biased keys `bbase .. bbase + span`.
struct DenseSeen {
    /// Biased lower bound (`bias_i64(min)` for `Int64`, `SIGN_BIT` for dense 0-based codes).
    bbase: u64,
    /// Number of addressable bits (`<= DENSE_MAX_SPAN`, multiple of 64).
    span: usize,
    /// Words (`u64`) per group (`span / 64`).
    words: usize,
    /// Per-group bitsets indexed by `group_id`.
    groups: Vec<Vec<u64>>,
    /// Bytes of bitset storage currently allocated across `groups`.
    alloc_bytes: usize,
    /// Bytes charged to `crate::budget` via `PAIR_BYTES` so far.
    charged_pairs: usize,
    /// Extra bytes charged to `crate::budget` when `alloc_bytes > charged_pairs`.
    charged_extra: usize,
}

impl DenseSeen {
    fn new(bbase: u64, span: usize) -> Self {
        let span = span.clamp(64, DENSE_MAX_SPAN).next_multiple_of(64);
        let words = span / 64;
        Self {
            bbase,
            span,
            words,
            groups: Vec::new(),
            alloc_bytes: 0,
            charged_pairs: 0,
            charged_extra: 0,
        }
    }

    /// Ensures group `g` exists in `self.groups`; returns `false` if allocating it would exceed
    /// `DENSE_MAX_BYTES` (caller should spill to `Hashed`).
    #[inline]
    fn ensure_group(&mut self, g: usize, mem: &crate::meter::Meter<'_>) -> bool {
        if g < self.groups.len() && !self.groups[g].is_empty() {
            return true;
        }
        let needed_groups = (g + 1).max(self.groups.len());
        let added = if g < self.groups.len() {
            self.words * 8
        } else {
            (needed_groups - self.groups.len()) * (self.words * 8)
        };
        if self.alloc_bytes.saturating_add(added) > DENSE_MAX_BYTES {
            return false;
        }
        if g >= self.groups.len() {
            // alloc-bounded: pre-checked self.alloc_bytes + added <= DENSE_MAX_BYTES
            self.groups.resize_with(g + 1, Vec::new);
        }
        if self.groups[g].is_empty() {
            // alloc-bounded: pre-checked self.alloc_bytes + added <= DENSE_MAX_BYTES
            self.groups[g] = vec![0u64; self.words];
            self.alloc_bytes += self.words * 8;
            self.charge_alloc(mem);
        }
        true
    }

    fn charge_alloc(&mut self, mem: &crate::meter::Meter<'_>) {
        let total_charged = self.charged_pairs + self.charged_extra;
        if self.alloc_bytes > total_charged {
            let delta = self.alloc_bytes - total_charged;
            mem.charge(delta);
            self.charged_extra += delta;
        }
    }

    #[inline]
    fn charge_pair(&mut self, mem: &crate::meter::Meter<'_>) {
        if self.charged_extra >= PAIR_BYTES {
            self.charged_extra -= PAIR_BYTES;
        } else {
            let rem = PAIR_BYTES - self.charged_extra;
            self.charged_extra = 0;
            mem.charge(rem);
        }
        self.charged_pairs += PAIR_BYTES;
    }

    /// Tries to expand `[bbase, bbase + span)` to cover `bkey`; returns `false` if doing so
    /// exceeds `DENSE_MAX_SPAN` or `DENSE_MAX_BYTES`.
    fn try_expand(&mut self, bkey: u64, mem: &crate::meter::Meter<'_>) -> bool {
        let old_end = u128::from(self.bbase) + self.span as u128;
        let (new_bbase, shift_bits, new_span_u128) = if bkey < self.bbase {
            let shift = self.bbase - bkey;
            let needed = (old_end - u128::from(bkey)).max(u128::from(shift) + 1);
            (bkey, shift, needed)
        } else {
            let needed = u128::from(bkey - self.bbase) + 1;
            (self.bbase, 0, needed)
        };
        if new_span_u128 > DENSE_MAX_SPAN as u128 {
            return false;
        }
        let new_span = (new_span_u128 as usize)
            .next_power_of_two()
            .clamp(64, DENSE_MAX_SPAN)
            .next_multiple_of(64);
        let new_words = new_span / 64;
        let active_groups = self.groups.iter().filter(|v| !v.is_empty()).count();
        let new_alloc = active_groups * new_words * 8;
        if new_alloc > DENSE_MAX_BYTES {
            return false;
        }
        let shift = shift_bits as usize;
        for bits in &mut self.groups {
            if bits.is_empty() {
                continue;
            }
            if shift == 0 {
                bits.resize(new_words, 0);
            } else {
                let mut shifted = vec![0u64; new_words];
                for (wi, &w) in bits.iter().enumerate() {
                    let mut m = w;
                    while m != 0 {
                        let bit = m.trailing_zeros() as usize;
                        let dst = wi * 64 + bit + shift;
                        shifted[dst >> 6] |= 1u64 << (dst & 63);
                        m &= m - 1;
                    }
                }
                *bits = shifted;
            }
        }
        self.bbase = new_bbase;
        self.span = new_span;
        self.words = new_words;
        self.alloc_bytes = new_alloc;
        self.charge_alloc(mem);
        true
    }

    /// Converts all currently marked `(group, key)` pairs into a hash set.
    fn into_hashed(self, seed: (u64, u64)) -> FoldMap<(u32, u64), ()> {
        let mut map = FoldMap::with_seed(seed);
        for (g, bits) in self.groups.into_iter().enumerate() {
            let g32 = g as u32;
            for (wi, mut w) in bits.into_iter().enumerate() {
                let word_base = (wi * 64) as u64;
                while w != 0 {
                    let bit = w.trailing_zeros() as u64;
                    let key = unbias_to_raw(self.bbase + word_base + bit);
                    map.insert((g32, key), ());
                    w &= w - 1;
                }
            }
        }
        map
    }
}

#[derive(Default)]
enum Seen {
    #[default]
    Empty,
    Dense(DenseSeen),
    Hashed(FoldMap<(u32, u64), ()>),
}

impl Seen {
    fn spill_to_hashed(&mut self, seed: (u64, u64), mem: &crate::meter::Meter<'_>) {
        let prev = std::mem::replace(self, Self::Hashed(FoldMap::with_seed(seed)));
        if let Self::Dense(dense) = prev {
            // Release any over-allocated dense bitset headroom beyond `charged_pairs` so the
            // hash set only carries exact `PAIR_BYTES * len` accounting (`ADR-0080`).
            mem.release(dense.charged_extra);
            *self = Self::Hashed(dense.into_hashed(seed));
        }
    }

    /// Inserts one `(g, bkey)` (biased key) into `self`, spilling from `Dense` to `Hashed` if
    /// needed; returns `true` iff `(g, bkey)` was not previously seen.
    #[inline]
    fn insert_biased(
        &mut self,
        g: u32,
        bkey: u64,
        seed: (u64, u64),
        mem: &crate::meter::Meter<'_>,
    ) -> bool {
        loop {
            match self {
                Self::Empty => {
                    *self = Self::Dense(DenseSeen::new(bkey, 64));
                }
                Self::Dense(d) => {
                    let g_idx = g as usize;
                    if !d.ensure_group(g_idx, mem) {
                        self.spill_to_hashed(seed, mem);
                        continue;
                    }
                    if let Some(off) = bkey.checked_sub(d.bbase)
                        && off < d.span as u64
                    {
                        let idx = off as usize;
                        let w = &mut d.groups[g_idx][idx >> 6];
                        let mask = 1u64 << (idx & 63);
                        if (*w & mask) == 0 {
                            *w |= mask;
                            d.charge_pair(mem);
                            return true;
                        }
                        return false;
                    }
                    if !d.try_expand(bkey, mem) {
                        self.spill_to_hashed(seed, mem);
                        continue;
                    }
                }
                Self::Hashed(map) => {
                    if map.insert((g, unbias_to_raw(bkey)), ()).is_none() {
                        mem.charge(PAIR_BYTES);
                        return true;
                    }
                    return false;
                }
            }
        }
    }
}

/// Cached dictionary-to-key mapping for consecutive `ColumnVec::Dict` batches sharing an `Arc`.
struct DictCache {
    dict: Arc<[Arc<str>]>,
    /// `0` = code not yet resolved into `Distinct::texts`, else `1 + key`.
    by_code: Vec<u64>,
    charged_bytes: usize,
}

/// One `DISTINCT` aggregate's seen values.
#[derive(Default)]
pub struct Distinct {
    /// Per-statement hash seed for keyed `FoldMap` tables (`ADR-0105`).
    seed: (u64, u64),
    /// The (group, value key) pairs seen (dense bitset when small span, else hash set).
    seen: Seen,
    /// The number of each string seen.
    texts: FoldMap<Arc<str>, u64>,
    /// Cached code -> `1 + text_key` map for the most recent `ColumnVec::Dict` dictionary.
    last_dict: Option<DictCache>,
    /// The number of each value seen that is neither an integer nor a string.
    values: FoldMap<Value, u64>,
}

impl Distinct {
    /// Creates an empty [`Distinct`] tracker keyed with `seed` (`ADR-0105`).
    #[must_use]
    pub fn with_seed(seed: (u64, u64)) -> Self {
        Self {
            seed,
            seen: Seen::Empty,
            texts: FoldMap::with_seed(seed),
            last_dict: None,
            values: FoldMap::with_seed(seed),
        }
    }
    /// Ensures `self.last_dict` holds a `by_code` mapping for `dict` (when `extra` is empty),
    /// reusing the existing mapping on `Arc::ptr_eq` or carrying over matching entries via a
    /// linear merge of the two sorted dictionaries.
    fn dict_by_code<'a>(
        last_dict: &'a mut Option<DictCache>,
        dict: &Arc<[Arc<str>]>,
        mem: &crate::meter::Meter<'_>,
    ) -> &'a mut [u64] {
        let same = last_dict
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(&c.dict, dict));
        if !same {
            let mut carried = vec![0u64; dict.len()];
            let prev_charged = if let Some(prev) = last_dict.as_ref() {
                let mut old = 0usize;
                let prev_len = prev.dict.len();
                for (code, s) in dict.iter().enumerate() {
                    while old < prev_len && prev.dict[old].as_ref() < s.as_ref() {
                        old += 1;
                    }
                    if old < prev_len && prev.dict[old].as_ref() == s.as_ref() {
                        carried[code] = prev.by_code[old];
                        old += 1;
                    }
                }
                prev.charged_bytes
            } else {
                0
            };
            let next_charged = carried
                .capacity()
                .saturating_mul(std::mem::size_of::<u64>());
            if next_charged > prev_charged {
                mem.charge(next_charged - prev_charged);
            } else if prev_charged > next_charged {
                mem.release(prev_charged - next_charged);
            }
            *last_dict = Some(DictCache {
                dict: Arc::clone(dict),
                by_code: carried,
                charged_bytes: next_charged,
            });
        }
        &mut last_dict.as_mut().expect("cached").by_code
    }

    fn first_rows_whole_int<T: Copy + Into<i64>>(
        &mut self,
        v: &[T],
        valid: &[bool],
        all_valid: bool,
        mem: &crate::meter::Meter<'_>,
    ) -> (Vec<usize>, Vec<u32>) {
        let mut out = (Vec::new(), Vec::new());
        if matches!(self.seen, Seen::Empty) {
            let (mut bmin, mut bmax) = (u64::MAX, 0u64);
            let mut any = false;
            if all_valid {
                for &x in v {
                    let b = bias_i64(x.into());
                    bmin = bmin.min(b);
                    bmax = bmax.max(b);
                }
                any = true;
            } else {
                for (r, &x) in v.iter().enumerate() {
                    if valid[r] {
                        let b = bias_i64(x.into());
                        bmin = bmin.min(b);
                        bmax = bmax.max(b);
                        any = true;
                    }
                }
            }
            if !any {
                return out;
            }
            let span = bmax - bmin;
            if span < DENSE_MAX_SPAN as u64 {
                self.seen = Seen::Dense(DenseSeen::new(bmin, (span as usize) + 1));
            } else {
                self.seen = Seen::Hashed(FoldMap::with_seed(self.seed));
            }
        }
        if let Seen::Dense(d) = &mut self.seen
            && d.ensure_group(0, mem)
        {
            let bbase = d.bbase;
            let span_u64 = d.span as u64;
            let bits = &mut d.groups[0];
            let mut new_pairs = 0usize;
            let mut fell_out_at: Option<usize> = None;
            if all_valid {
                for (r, &x) in v.iter().enumerate() {
                    let bkey = bias_i64(x.into());
                    if let Some(off) = bkey.checked_sub(bbase)
                        && off < span_u64
                    {
                        let idx = off as usize;
                        let w = &mut bits[idx >> 6];
                        let mask = 1u64 << (idx & 63);
                        if (*w & mask) == 0 {
                            *w |= mask;
                            new_pairs += 1;
                            out.0.push(r);
                            out.1.push(0);
                        }
                    } else {
                        fell_out_at = Some(r);
                        break;
                    }
                }
            } else {
                for (r, &x) in v.iter().enumerate() {
                    if !valid[r] {
                        continue;
                    }
                    let bkey = bias_i64(x.into());
                    if let Some(off) = bkey.checked_sub(bbase)
                        && off < span_u64
                    {
                        let idx = off as usize;
                        let w = &mut bits[idx >> 6];
                        let mask = 1u64 << (idx & 63);
                        if (*w & mask) == 0 {
                            *w |= mask;
                            new_pairs += 1;
                            out.0.push(r);
                            out.1.push(0);
                        }
                    } else {
                        fell_out_at = Some(r);
                        break;
                    }
                }
            }
            for _ in 0..new_pairs {
                d.charge_pair(mem);
            }
            if let Some(start) = fell_out_at {
                for (r, &x) in v.iter().enumerate().skip(start) {
                    if valid[r]
                        && self
                            .seen
                            .insert_biased(0, bias_i64(x.into()), self.seed, mem)
                    {
                        out.0.push(r);
                        out.1.push(0);
                    }
                }
            }
            return out;
        }
        for (r, &x) in v.iter().enumerate() {
            if valid[r]
                && self
                    .seen
                    .insert_biased(0, bias_i64(x.into()), self.seed, mem)
            {
                out.0.push(r);
                out.1.push(0);
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn first_rows_int<T: Copy + Into<i64>>(
        &mut self,
        v: &[T],
        valid: &[bool],
        rows: &[usize],
        group: &[u32],
        max_g: u32,
        single_g: Option<u32>,
        mem: &crate::meter::Meter<'_>,
    ) -> (Vec<usize>, Vec<u32>) {
        let mut out = (Vec::new(), Vec::new());
        if matches!(self.seen, Seen::Empty) {
            let (mut bmin, mut bmax) = (u64::MAX, 0u64);
            let mut any = false;
            for &r in rows {
                if valid[r] {
                    let b = bias_i64(v[r].into());
                    bmin = bmin.min(b);
                    bmax = bmax.max(b);
                    any = true;
                }
            }
            if !any {
                return out;
            }
            let span = bmax - bmin;
            if span < DENSE_MAX_SPAN as u64 {
                self.seen = Seen::Dense(DenseSeen::new(bmin, (span as usize) + 1));
            } else {
                self.seen = Seen::Hashed(FoldMap::with_seed(self.seed));
            }
        }
        if let Some(g0) = single_g
            && let Seen::Dense(d) = &mut self.seen
            && d.ensure_group(g0 as usize, mem)
        {
            let bbase = d.bbase;
            let span_u64 = d.span as u64;
            let bits = &mut d.groups[g0 as usize];
            let mut new_pairs = 0usize;
            let mut fell_out_at: Option<usize> = None;
            for (pos, &r) in rows.iter().enumerate() {
                if !valid[r] {
                    continue;
                }
                let bkey = bias_i64(v[r].into());
                if let Some(off) = bkey.checked_sub(bbase)
                    && off < span_u64
                {
                    let idx = off as usize;
                    let w = &mut bits[idx >> 6];
                    let mask = 1u64 << (idx & 63);
                    if (*w & mask) == 0 {
                        *w |= mask;
                        new_pairs += 1;
                        out.0.push(r);
                        out.1.push(g0);
                    }
                } else {
                    fell_out_at = Some(pos);
                    break;
                }
            }
            for _ in 0..new_pairs {
                d.charge_pair(mem);
            }
            if let Some(pos) = fell_out_at {
                for (&r, &g) in rows[pos..].iter().zip(&group[pos..]) {
                    if valid[r]
                        && self
                            .seen
                            .insert_biased(g, bias_i64(v[r].into()), self.seed, mem)
                    {
                        out.0.push(r);
                        out.1.push(g);
                    }
                }
            }
            return out;
        }
        if let Seen::Dense(d) = &mut self.seen
            && (0..=max_g as usize).all(|g| d.ensure_group(g, mem))
        {
            let bbase = d.bbase;
            let span_u64 = d.span as u64;
            let mut new_pairs = 0usize;
            let mut fell_out_at: Option<usize> = None;
            for (pos, (&r, &g)) in rows.iter().zip(group).enumerate() {
                if !valid[r] {
                    continue;
                }
                let bkey = bias_i64(v[r].into());
                if let Some(off) = bkey.checked_sub(bbase)
                    && off < span_u64
                {
                    let idx = off as usize;
                    let w = &mut d.groups[g as usize][idx >> 6];
                    let mask = 1u64 << (idx & 63);
                    if (*w & mask) == 0 {
                        *w |= mask;
                        new_pairs += 1;
                        out.0.push(r);
                        out.1.push(g);
                    }
                } else {
                    fell_out_at = Some(pos);
                    break;
                }
            }
            for _ in 0..new_pairs {
                d.charge_pair(mem);
            }
            if let Some(pos) = fell_out_at {
                for (&r, &g) in rows[pos..].iter().zip(&group[pos..]) {
                    if valid[r]
                        && self
                            .seen
                            .insert_biased(g, bias_i64(v[r].into()), self.seed, mem)
                    {
                        out.0.push(r);
                        out.1.push(g);
                    }
                }
            }
            return out;
        }
        for (&r, &g) in rows.iter().zip(group) {
            if valid[r]
                && self
                    .seen
                    .insert_biased(g, bias_i64(v[r].into()), self.seed, mem)
            {
                out.0.push(r);
                out.1.push(g);
            }
        }
        out
    }

    /// Fast path for ungrouped whole-batch `DISTINCT` (`0..col.len()`, all in group `0`),
    /// avoiding `rows` and `group_of` allocations.
    #[allow(clippy::too_many_lines)]
    pub fn first_rows_whole(
        &mut self,
        col: &Column,
        mem: &crate::meter::Meter<'_>,
    ) -> (Vec<usize>, Vec<u32>) {
        let n = col.len();
        if n == 0 {
            return (Vec::new(), Vec::new());
        }
        let valid = col.validity();
        let all_valid = valid.iter().all(|&b| b);
        let mut out = (Vec::new(), Vec::new());
        match col.data() {
            ColumnVec::Int16(v) => self.first_rows_whole_int(v, valid, all_valid, mem),
            ColumnVec::Int32(v) => self.first_rows_whole_int(v, valid, all_valid, mem),
            ColumnVec::Int64(v) => self.first_rows_whole_int(v, valid, all_valid, mem),
            ColumnVec::Dict(d) => {
                if matches!(self.seen, Seen::Empty) {
                    let hint = d.dict.len().clamp(64, DENSE_MAX_SPAN);
                    self.seen = Seen::Dense(DenseSeen::new(SIGN_BIT, hint));
                }
                let mut scratch_by_code = Vec::new();
                let by_code: &mut [u64] = if d.extra().is_empty() {
                    Self::dict_by_code(&mut self.last_dict, &d.dict, mem)
                } else {
                    scratch_by_code.resize(d.dict.len() + d.extra().len(), 0);
                    &mut scratch_by_code
                };
                if let Seen::Dense(dense) = &mut self.seen
                    && dense.bbase == SIGN_BIT
                    && dense.ensure_group(0, mem)
                {
                    let span_u64 = dense.span as u64;
                    let bits = &mut dense.groups[0];
                    let mut new_pairs = 0usize;
                    let mut fell_out_at: Option<usize> = None;
                    for (r, &code_u32) in d.codes.iter().enumerate() {
                        if !all_valid && !valid[r] {
                            continue;
                        }
                        let code = code_u32 as usize;
                        let known = &mut by_code[code];
                        if *known == 0 {
                            *known = 1 + text_key(&mut self.texts, d.string(code_u32), mem);
                        }
                        let key = *known - 1;
                        if key < span_u64 {
                            let idx = key as usize;
                            let w = &mut bits[idx >> 6];
                            let mask = 1u64 << (idx & 63);
                            if (*w & mask) == 0 {
                                *w |= mask;
                                new_pairs += 1;
                                out.0.push(r);
                                out.1.push(0);
                            }
                        } else {
                            fell_out_at = Some(r);
                            break;
                        }
                    }
                    for _ in 0..new_pairs {
                        dense.charge_pair(mem);
                    }
                    if let Some(start) = fell_out_at {
                        for (r, &code_u32) in d.codes.iter().enumerate().skip(start) {
                            if valid[r] {
                                let code = code_u32 as usize;
                                let known = &mut by_code[code];
                                if *known == 0 {
                                    *known = 1 + text_key(&mut self.texts, d.string(code_u32), mem);
                                }
                                let key = *known - 1;
                                if self.seen.insert_biased(0, SIGN_BIT + key, self.seed, mem) {
                                    out.0.push(r);
                                    out.1.push(0);
                                }
                            }
                        }
                    }
                    return out;
                }
                for (r, &code_u32) in d.codes.iter().enumerate() {
                    if valid[r] {
                        let code = code_u32 as usize;
                        let known = &mut by_code[code];
                        if *known == 0 {
                            *known = 1 + text_key(&mut self.texts, d.string(code_u32), mem);
                        }
                        let key = *known - 1;
                        if self.seen.insert_biased(0, SIGN_BIT + key, self.seed, mem) {
                            out.0.push(r);
                            out.1.push(0);
                        }
                    }
                }
                out
            }
            _ => {
                let rows: Vec<usize> = (0..n).collect();
                let groups = vec![0u32; n];
                self.first_rows(col, &rows, &groups, mem)
            }
        }
    }

    /// Of the selected `rows` of `col` and their groups, the rows that hold a (group, value)
    /// pair for the first time, in order, with their groups. NULL slots are left out.
    #[allow(clippy::too_many_lines)]
    pub fn first_rows(
        &mut self,
        col: &Column,
        rows: &[usize],
        group: &[u32],
        mem: &crate::meter::Meter<'_>,
    ) -> (Vec<usize>, Vec<u32>) {
        if rows.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let valid = col.validity();
        let mut out = (Vec::new(), Vec::new());
        let max_g = group.iter().copied().max().unwrap_or(0);
        let single_g = group
            .first()
            .copied()
            .filter(|&g0| max_g == g0 && group.iter().all(|&g| g == g0));

        match col.data() {
            ColumnVec::Int16(v) => {
                return self.first_rows_int(v, valid, rows, group, max_g, single_g, mem);
            }
            ColumnVec::Int32(v) => {
                return self.first_rows_int(v, valid, rows, group, max_g, single_g, mem);
            }
            ColumnVec::Int64(v) => {
                return self.first_rows_int(v, valid, rows, group, max_g, single_g, mem);
            }
            ColumnVec::Text(v) => {
                if matches!(self.seen, Seen::Empty) {
                    self.seen = Seen::Dense(DenseSeen::new(SIGN_BIT, 256));
                }
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        let key = text_key(&mut self.texts, &v[r], mem);
                        if self.seen.insert_biased(g, SIGN_BIT + key, self.seed, mem) {
                            out.0.push(r);
                            out.1.push(g);
                        }
                    }
                }
            }
            ColumnVec::Dict(d) => {
                if matches!(self.seen, Seen::Empty) {
                    let hint = d.dict.len().clamp(64, DENSE_MAX_SPAN);
                    self.seen = Seen::Dense(DenseSeen::new(SIGN_BIT, hint));
                }
                let mut scratch_by_code = Vec::new();
                let by_code: &mut [u64] = if d.extra().is_empty() {
                    Self::dict_by_code(&mut self.last_dict, &d.dict, mem)
                } else {
                    scratch_by_code.resize(d.dict.len() + d.extra().len(), 0);
                    &mut scratch_by_code
                };
                if let Some(g0) = single_g
                    && let Seen::Dense(dense) = &mut self.seen
                    && dense.bbase == SIGN_BIT
                    && dense.ensure_group(g0 as usize, mem)
                {
                    let span_u64 = dense.span as u64;
                    let bits = &mut dense.groups[g0 as usize];
                    let mut new_pairs = 0usize;
                    let mut fell_out_at: Option<usize> = None;
                    for (pos, &r) in rows.iter().enumerate() {
                        if !valid[r] {
                            continue;
                        }
                        let code = d.codes[r] as usize;
                        let known = &mut by_code[code];
                        if *known == 0 {
                            *known = 1 + text_key(&mut self.texts, d.string(d.codes[r]), mem);
                        }
                        let key = *known - 1;
                        if key < span_u64 {
                            let idx = key as usize;
                            let w = &mut bits[idx >> 6];
                            let mask = 1u64 << (idx & 63);
                            if (*w & mask) == 0 {
                                *w |= mask;
                                new_pairs += 1;
                                out.0.push(r);
                                out.1.push(g0);
                            }
                        } else {
                            fell_out_at = Some(pos);
                            break;
                        }
                    }
                    for _ in 0..new_pairs {
                        dense.charge_pair(mem);
                    }
                    if let Some(pos) = fell_out_at {
                        for (&r, &g) in rows[pos..].iter().zip(&group[pos..]) {
                            if valid[r] {
                                let code = d.codes[r] as usize;
                                let known = &mut by_code[code];
                                if *known == 0 {
                                    *known =
                                        1 + text_key(&mut self.texts, d.string(d.codes[r]), mem);
                                }
                                let key = *known - 1;
                                if self.seen.insert_biased(g, SIGN_BIT + key, self.seed, mem) {
                                    out.0.push(r);
                                    out.1.push(g);
                                }
                            }
                        }
                    }
                    return out;
                }
                if let Seen::Dense(dense) = &mut self.seen
                    && dense.bbase == SIGN_BIT
                    && (0..=max_g as usize).all(|g| dense.ensure_group(g, mem))
                {
                    let span_u64 = dense.span as u64;
                    let mut new_pairs = 0usize;
                    let mut fell_out_at: Option<usize> = None;
                    for (pos, (&r, &g)) in rows.iter().zip(group).enumerate() {
                        if !valid[r] {
                            continue;
                        }
                        let code = d.codes[r] as usize;
                        let known = &mut by_code[code];
                        if *known == 0 {
                            *known = 1 + text_key(&mut self.texts, d.string(d.codes[r]), mem);
                        }
                        let key = *known - 1;
                        if key < span_u64 {
                            let idx = key as usize;
                            let w = &mut dense.groups[g as usize][idx >> 6];
                            let mask = 1u64 << (idx & 63);
                            if (*w & mask) == 0 {
                                *w |= mask;
                                new_pairs += 1;
                                out.0.push(r);
                                out.1.push(g);
                            }
                        } else {
                            fell_out_at = Some(pos);
                            break;
                        }
                    }
                    for _ in 0..new_pairs {
                        dense.charge_pair(mem);
                    }
                    if let Some(pos) = fell_out_at {
                        for (&r, &g) in rows[pos..].iter().zip(&group[pos..]) {
                            if valid[r] {
                                let code = d.codes[r] as usize;
                                let known = &mut by_code[code];
                                if *known == 0 {
                                    *known =
                                        1 + text_key(&mut self.texts, d.string(d.codes[r]), mem);
                                }
                                let key = *known - 1;
                                if self.seen.insert_biased(g, SIGN_BIT + key, self.seed, mem) {
                                    out.0.push(r);
                                    out.1.push(g);
                                }
                            }
                        }
                    }
                    return out;
                }
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        let code = d.codes[r] as usize;
                        let known = &mut by_code[code];
                        if *known == 0 {
                            *known = 1 + text_key(&mut self.texts, d.string(d.codes[r]), mem);
                        }
                        let key = *known - 1;
                        if self.seen.insert_biased(g, SIGN_BIT + key, self.seed, mem) {
                            out.0.push(r);
                            out.1.push(g);
                        }
                    }
                }
            }
            _ => {
                if matches!(self.seen, Seen::Empty) {
                    self.seen = Seen::Dense(DenseSeen::new(SIGN_BIT, 256));
                }
                for (&r, &g) in rows.iter().zip(group) {
                    if valid[r] {
                        let next = self.values.len() as u64;
                        let key = *self.values.entry(col.get(r)).or_insert_with_key(|v| {
                            mem.charge(VALUE_BYTES + rizzdb_core::query_memory::value_bytes(v));
                            next
                        });
                        if self.seen.insert_biased(g, SIGN_BIT + key, self.seed, mem) {
                            out.0.push(r);
                            out.1.push(g);
                        }
                    }
                }
            }
        }
        out
    }
}

/// The number of string `s`, a new one if it is new.
fn text_key(
    texts: &mut FoldMap<Arc<str>, u64>,
    s: &Arc<str>,
    mem: &crate::meter::Meter<'_>,
) -> u64 {
    if let Some(key) = texts.get(s.as_ref()) {
        return *key;
    }
    let key = texts.len() as u64;
    mem.charge(VALUE_BYTES + s.len());
    texts.insert(s.clone(), key);
    key
}

#[cfg(test)]
mod tests {
    use rizzdb_core::FxSet;

    use rizzdb_core::{Column, DataType, Dict, Value};

    use super::*;

    fn reference_distinct(batches: &[(Column, Vec<u32>)]) -> Vec<(usize, usize, u32)> {
        let mut seen: FxSet<(u32, Value)> = FxSet::new();
        let mut out = Vec::new();
        for (bi, (col, groups)) in batches.iter().enumerate() {
            for (r, &g) in groups.iter().enumerate() {
                let v = col.get(r);
                if v != Value::Null && seen.insert((g, v)) {
                    out.push((bi, r, g));
                }
            }
        }
        out
    }

    fn run_distinct(batches: &[(Column, Vec<u32>)]) -> Vec<(usize, usize, u32)> {
        let mut d = Distinct::default();
        let mem = crate::meter::Meter::new(&rizzdb_core::ctx::Unmetered { micros: 0 });
        let mut out = Vec::new();
        for (bi, (col, groups)) in batches.iter().enumerate() {
            let rows: Vec<usize> = (0..col.len()).collect();
            let (kept_r, kept_g) = d.first_rows(col, &rows, groups, &mem);
            for (r, g) in kept_r.into_iter().zip(kept_g) {
                out.push((bi, r, g));
            }
        }
        out
    }

    #[test]
    fn dense_int_expand_negative_and_spill_to_hashed() {
        let mk = |vals: &[Option<i64>]| {
            let mut col = Column::with_capacity(DataType::Int64, vals.len());
            for v in vals {
                match v {
                    Some(x) => col.push(&Value::Int64(*x)),
                    None => col.push(&Value::Null),
                }
            }
            col
        };
        // Batch 1: small positive range -> Dense
        // Batch 2: negative values (shift base left, still Dense)
        // Batch 3: i64::MIN and i64::MAX (spills Dense -> Hashed without wraparound)
        let batches = vec![
            (
                mk(&[Some(10), None, Some(15), Some(10), Some(12)]),
                vec![0; 5],
            ),
            (mk(&[Some(-20), Some(12), Some(500), Some(-20)]), vec![0; 4]),
            (
                mk(&[
                    Some(i64::MIN),
                    Some(i64::MAX),
                    Some(10),
                    Some(i64::MIN),
                    Some(-20),
                ]),
                vec![0, 0, 0, 0, 1],
            ),
        ];
        assert_eq!(run_distinct(&batches), reference_distinct(&batches));
    }

    #[test]
    fn dense_dict_reuses_arc_and_handles_multiple_groups() {
        let entries: Arc<[Arc<str>]> =
            Arc::from([Arc::from("alpha"), Arc::from("beta"), Arc::from("gamma")]);
        let mut c1 = Column::new(ColumnVec::Dict(Dict::new(Arc::clone(&entries))), Vec::new());
        for v in ["alpha", "beta", "alpha", "gamma", "beta"] {
            c1.push(&Value::text(v));
        }
        c1.push(&Value::Null);
        let mut c2 = Column::new(ColumnVec::Dict(Dict::new(Arc::clone(&entries))), Vec::new());
        for v in ["gamma", "alpha", "beta", "gamma"] {
            c2.push(&Value::text(v));
        }
        let batches = vec![(c1, vec![0, 0, 0, 1, 1, 0]), (c2, vec![0, 1, 0, 1])];
        assert_eq!(run_distinct(&batches), reference_distinct(&batches));
    }

    #[test]
    fn dense_spills_when_many_groups_exceed_cap() {
        let mut col = Column::with_capacity(DataType::Int64, 300);
        let mut groups = Vec::with_capacity(300);
        for g in 0..150u32 {
            col.push(&Value::Int64(0));
            groups.push(g);
            col.push(&Value::Int64(60_000));
            groups.push(g);
        }
        let batches = vec![(col, groups)];
        assert_eq!(run_distinct(&batches), reference_distinct(&batches));
    }
}
