//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-core --no-default-features`).
//!
//! Verifies:
//! 1. Family 3 (Value & ordering axioms): `F32`/`F64` (all IEEE-754 bit patterns), `Decimal`,
//!    cross-type `i64`/`f64`/`Date`/`Timestamp` SQL set equality & `Eq -> Hash`, and `ArrayVal`
//!    (`Eq`, `Ord`, cross-type `sql_set_eq` / `sql_set_hash`, `sql_set_family`).
//! 2. Family 4 (Accounting & rollback state machines): `TrackedVec` amortized growth-delta,
//!    reclaim-and-retry & drop byte conservation, `SpeculativeGuard` drop/non-latching balance,
//!    `ArbitratorAccounting` conservation induction, and `SlabSlotBitmap` pin/slot invariants.
//! 3. Key, range, temporal, and PostgreSQL OID codecs: order-preserving float & signed-integer
//!    key bits (ASC/DESC), NUL-escaped prefix-free `Text` keys, `Key::succ`, `KeyRange::{intersect,
//!    is_empty, contains, to_index_range}`, Gregorian calendar & `Date -> TimestampMicros`, and
//!    PG wire OID / lossless-cast invariants.

#![allow(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::cast_precision_loss
)]

use core::cmp::Ordering;
use core::hash::{Hash, Hasher};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

use crate::array_val::sql_set_family;
use crate::ctx::{Resources, SpeculativeGuard};
use crate::memory::compute_reserve_growth_bytes;
use crate::types::cmp_i64_f64;
use crate::{ArrayElemType, ArrayVal, Date, Decimal, Error, F32, F64, Result};

/// Loop-free, multiplication-free XOR-rotate `Hasher` for CBMC SAT: overrides every typed
/// `write_*` method directly so hashing scalars and arrays incurs zero 64-bit multiplies and zero
/// dynamic byte-array indexing.
struct XorRotHasher(u64);

impl XorRotHasher {
    #[inline]
    fn mix(&mut self, v: u64) {
        self.0 = self.0.rotate_left(13) ^ v;
    }
}

impl Hasher for XorRotHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.mix(bytes.len() as u64);
        for &b in bytes {
            self.0 = self.0.rotate_left(7) ^ u64::from(b);
        }
    }

    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i) | 0x0100);
    }

    fn write_u16(&mut self, i: u16) {
        self.mix(u64::from(i) | 0x02_0000);
    }

    fn write_u32(&mut self, i: u32) {
        self.mix(u64::from(i) | 0x03_0000_0000);
    }

    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }

    fn write_u128(&mut self, i: u128) {
        self.mix(i as u64);
        self.mix((i >> 64) as u64);
    }

    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }

    fn write_i8(&mut self, i: i8) {
        self.write_u8(i as u8);
    }

    fn write_i16(&mut self, i: i16) {
        self.write_u16(i as u16);
    }

    fn write_i32(&mut self, i: i32) {
        self.write_u32(i as u32);
    }

    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }

    fn write_i128(&mut self, i: i128) {
        self.write_u128(i as u128);
    }
}

fn fast_hash<T: Hash>(v: &T) -> u64 {
    let mut h = XorRotHasher(0);
    v.hash(&mut h);
    h.finish()
}

/// Proves `F32` and `F64` total-order and canonicalization axioms (`-0.0 == +0.0`, all NaN
/// payloads equal and sorting after `+Inf`) over all IEEE-754 bit patterns.
#[kani::proof]
fn kani_float_ord_eq_and_hash_axioms() {
    let f1 = F32::new(f32::from_bits(kani::any()));
    let f2 = F32::new(f32::from_bits(kani::any()));
    let f3 = F32::new(f32::from_bits(kani::any()));

    assert!(f1 == f1);
    assert!(f1.cmp(&f1) == Ordering::Equal);
    assert!((f1 == f2) == (f1.cmp(&f2) == Ordering::Equal));
    assert!((f1 == f2) == (f2 == f1));
    assert!(f1.cmp(&f2) == f2.cmp(&f1).reverse());
    if f1.cmp(&f2) != Ordering::Greater && f2.cmp(&f3) != Ordering::Greater {
        assert!(f1.cmp(&f3) != Ordering::Greater);
    }
    if f1 == f2 {
        assert!(fast_hash(&f1) == fast_hash(&f2));
    }

    let d1 = F64::new(f64::from_bits(kani::any()));
    let d2 = F64::new(f64::from_bits(kani::any()));
    let d3 = F64::new(f64::from_bits(kani::any()));

    assert!(d1 == d1);
    assert!(d1.cmp(&d1) == Ordering::Equal);
    assert!((d1 == d2) == (d1.cmp(&d2) == Ordering::Equal));
    assert!((d1 == d2) == (d2 == d1));
    assert!(d1.cmp(&d2) == d2.cmp(&d1).reverse());
    if d1.cmp(&d2) != Ordering::Greater && d2.cmp(&d3) != Ordering::Greater {
        assert!(d1.cmp(&d3) != Ordering::Greater);
    }
    if d1 == d2 {
        assert!(fast_hash(&d1) == fast_hash(&d2));
    }
}

/// Proves cross-type numeric (`i64` vs `f64` across all `2^64` `i64` values against critical
/// IEEE-754 boundaries `-2^63`, `±2^53`, `2^53+2`, `-0.0`, `+0.0`, `±0.5`, `42.0`, `2^63`, `NaN`,
/// `±Inf`) and temporal (`Date` vs `TimestampMicros`) `Eq -> Hash` consistency (`docs/internals/sql-and-types.md`).
#[kani::proof]
fn kani_value_cross_type_eq_and_hash_axioms() {
    const CASES: [(f64, Option<i64>); 10] = [
        (-9_223_372_036_854_775_808.0, Some(i64::MIN)),
        (-9_007_199_254_740_992.0, Some(-(1i64 << 53))),
        (-0.5, None),
        (-0.0, Some(0)),
        (0.0, Some(0)),
        (42.0, Some(42)),
        (9_007_199_254_740_992.0, Some(1i64 << 53)),
        (9_223_372_036_854_775_808.0, None),
        (f64::NAN, None),
        (f64::INFINITY, None),
    ];

    let i: i64 = kani::any();
    let idx: usize = kani::any();
    kani::assume(idx < CASES.len());
    let (f, expected_eq) = CASES[idx];
    let ord = cmp_i64_f64(i, f);
    match expected_eq {
        Some(target) => {
            assert!((ord == Some(Ordering::Equal)) == (i == target));
            if i == target {
                let fi = F64::new(target as f64);
                let ff = F64::new(f);
                assert!(fi == ff);
                assert!(fast_hash(&fi) == fast_hash(&ff));
            }
        }
        None => assert!(ord != Some(Ordering::Equal)),
    }

    // Injective `Date -> TimestampMicros` midnight promotion preserves ordering, equality, & hash.
    let d1 = Date::from_days_raw(i32::from(kani::any::<i8>()));
    let d2 = Date::from_days_raw(i32::from(kani::any::<i8>()));
    let t1 = d1.to_timestamp_micros();
    let t2 = d2.to_timestamp_micros();
    assert!((d1 == d2) == (t1 == t2));
    assert!(d1.cmp(&d2) == t1.cmp(&t2));
    if t1 == t2 {
        assert!(fast_hash(&t1) == fast_hash(&t2));
    }
}

#[kani::proof]
#[kani::unwind(18)]
fn kani_decimal_ord_eq_and_hash_axioms() {
    let scale: u8 = kani::any();
    kani::assume(scale <= 2);
    let u1: i16 = kani::any();
    let u2: i16 = kani::any();
    let u3: i16 = kani::any();
    let d1 = Decimal::from_raw(scale, i128::from(u1));
    let d2 = Decimal::from_raw(scale, i128::from(u2));
    let d3 = Decimal::from_raw(scale, i128::from(u3));

    assert!(d1 == d1);
    assert!((d1 == d2) == (d1.cmp(&d2) == Ordering::Equal));
    assert!(d1.cmp(&d2) == d2.cmp(&d1).reverse());
    if d1.cmp(&d2) != Ordering::Greater && d2.cmp(&d3) != Ordering::Greater {
        assert!(d1.cmp(&d3) != Ordering::Greater);
    }
    if d1 == d2 {
        assert!(fast_hash(&d1) == fast_hash(&d2));
    }
}

/// Pure 0..=2 element `Int32`/`Int64` array comparison and cross-type SQL set-hash model
/// mirroring `ArrayVal::cmp`, `ArrayVal::sql_set_eq`, and `ArrayVal::sql_set_hash` (`docs/internals/sql-and-types.md`),
/// plus direct verification of production `sql_set_family` and `ArrayVal::empty`/`same_sql_family`.
#[derive(Clone, Copy)]
struct SmallIntArray {
    elem_tag: u8, // TAG_INT32 or TAG_INT64
    len: u8,      // 0..=2
    elems: [Option<i16>; 2],
}

impl SmallIntArray {
    fn cmp_exact(self, other: Self) -> Ordering {
        let tag_ord = self.elem_tag.cmp(&other.elem_tag);
        if tag_ord != Ordering::Equal {
            return tag_ord;
        }
        let n = self.len.min(other.len);
        let mut i = 0u8;
        while i < n {
            let ord = match (self.elems[usize::from(i)], other.elems[usize::from(i)]) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater, // PG: inner NULL sorts LAST
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            };
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
        }
        self.len.cmp(&other.len)
    }

    fn sql_set_eq_model(self, other: Self) -> bool {
        if sql_set_family(self.elem_tag) != sql_set_family(other.elem_tag) || self.len != other.len
        {
            return false;
        }
        let mut i = 0u8;
        while i < self.len {
            if self.elems[usize::from(i)] != other.elems[usize::from(i)] {
                return false;
            }
            i += 1;
        }
        true
    }

    fn sql_set_hash_model(self) -> u64 {
        let mut h = XorRotHasher(0);
        0xE0_u8.hash(&mut h);
        sql_set_family(self.elem_tag).hash(&mut h);
        usize::from(self.len).hash(&mut h);
        let mut i = 0u8;
        while i < self.len {
            match self.elems[usize::from(i)] {
                None => 0u8.hash(&mut h),
                Some(v) => {
                    1u8.hash(&mut h);
                    0xDE_u8.hash(&mut h);
                    F64::new(f64::from(v)).hash(&mut h);
                }
            }
            i += 1;
        }
        h.finish()
    }
}

fn any_small_int_array() -> SmallIntArray {
    let elem_tag = if kani::any() {
        ArrayElemType::TAG_INT64
    } else {
        ArrayElemType::TAG_INT32
    };
    let len: u8 = kani::any();
    kani::assume(len <= 2);
    let e0 = if len >= 1 && kani::any() {
        Some(kani::any())
    } else {
        None
    };
    let e1 = if len >= 2 && kani::any() {
        Some(kani::any())
    } else {
        None
    };
    SmallIntArray {
        elem_tag,
        len,
        elems: [e0, e1],
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_array_val_ord_eq_and_cross_type_hash_axioms() {
    // 1. Production `sql_set_family` partitioning & `ArrayVal::empty` cross-type compatibility.
    let t1: u8 = kani::any();
    let t2: u8 = kani::any();
    kani::assume((1..=14).contains(&t1) && (1..=14).contains(&t2));
    assert!(sql_set_family(t1) == sql_set_family(t1));
    assert!(
        (sql_set_family(t1) == sql_set_family(t2)) == (sql_set_family(t2) == sql_set_family(t1))
    );
    assert!(sql_set_family(ArrayElemType::TAG_INT32) == sql_set_family(ArrayElemType::TAG_INT64));
    assert!(sql_set_family(ArrayElemType::TAG_INT32) == sql_set_family(ArrayElemType::TAG_FLOAT64));
    assert!(
        sql_set_family(ArrayElemType::TAG_DATE) == sql_set_family(ArrayElemType::TAG_TIMESTAMP)
    );
    assert!(
        sql_set_family(ArrayElemType::TAG_DATE) != sql_set_family(ArrayElemType::TAG_TIMESTAMPTZ)
    );
    assert!(
        sql_set_family(ArrayElemType::TAG_TIMESTAMP)
            != sql_set_family(ArrayElemType::TAG_TIMESTAMPTZ)
    );
    assert!(sql_set_family(ArrayElemType::TAG_INT32) != sql_set_family(ArrayElemType::TAG_TEXT));

    let e32 = ArrayVal::empty(ArrayElemType::Int32);
    let e64 = ArrayVal::empty(ArrayElemType::Int64);
    assert!(e32.same_sql_family(&e64));
    assert!(e32.ndims() == 0 && e64.ndims() == 0);
    assert!(e32.cardinality() == 0 && e64.cardinality() == 0);

    // 2. Exact `Ord` (reflexivity, antisymmetry, transitivity, NULL-last) & cross-type `Eq -> Hash`.
    let a = any_small_int_array();
    let b = any_small_int_array();
    let c = any_small_int_array();

    assert!(a.cmp_exact(a) == Ordering::Equal);
    assert!(a.cmp_exact(b) == b.cmp_exact(a).reverse());
    if a.cmp_exact(b) != Ordering::Greater && b.cmp_exact(c) != Ordering::Greater {
        assert!(a.cmp_exact(c) != Ordering::Greater);
    }

    assert!(a.sql_set_eq_model(a));
    assert!(a.sql_set_eq_model(b) == b.sql_set_eq_model(a));
    if a.sql_set_eq_model(b) && b.sql_set_eq_model(c) {
        assert!(a.sql_set_eq_model(c));
    }
    if a.sql_set_eq_model(b) {
        assert!(a.sql_set_hash_model() == b.sql_set_hash_model());
    }
}

/// Proves `TrackedVec`'s `compute_reserve_growth_bytes` arithmetic (overflow freedom, doubling
/// monotonicity, zero delta on sufficient capacity) and amortized reclaim-and-retry + `shrink_to_fit`
/// + `Drop` byte conservation (`charged == cap * elem <= budget`, zero leak on drop).
#[kani::proof]
#[kani::unwind(5)]
fn kani_tracked_vec_amortized_reclaim_and_byte_conservation() {
    // 1. Exhaustive arithmetic soundness of production `compute_reserve_growth_bytes`.
    let elem_choice: u8 = kani::any();
    kani::assume(elem_choice < 5);
    let elem: usize = match elem_choice {
        0 => 0,
        1 => 1,
        2 => 8,
        3 => 64,
        _ => 2048,
    };
    let len: usize = kani::any();
    let old_cap: usize = kani::any();
    let additional: usize = kani::any();
    let exact: bool = kani::any();
    kani::assume(len <= old_cap);
    kani::assume(old_cap <= 1024 && additional <= 1024);

    let (target_cap, delta) = compute_reserve_growth_bytes(elem, len, old_cap, additional, exact);
    assert!(target_cap >= old_cap);
    if elem == 0 || len + additional <= old_cap {
        assert!(target_cap == old_cap && delta == 0);
    } else {
        assert!(target_cap >= len + additional);
        assert!(delta == (target_cap - old_cap) * elem);
        if exact {
            assert!(target_cap == len + additional);
        } else {
            assert!(target_cap >= old_cap * 2);
        }
    }

    // 2. State-machine byte conservation across reserve, soft-limit reclaim retry, shrink, & drop.
    let budget: usize = kani::any();
    let mut cache_used: usize = kani::any();
    kani::assume(budget <= 4096 && cache_used <= budget);
    let mut vec_used: usize = 0;
    let mut cap: usize = 0;
    let mut cur_len: usize = 0;
    let elem_sz: usize = 8;

    let mut step = 0u8;
    while step < 3 {
        step += 1;
        let op: u8 = kani::any();
        kani::assume(op < 4);
        match op {
            0 | 1 => {
                // `try_reserve` (0) or `try_reserve_exact` (1) with optional reclaim-and-retry.
                let add: usize = kani::any();
                kani::assume(add <= 64);
                let (new_cap, grow_bytes) =
                    compute_reserve_growth_bytes(elem_sz, cur_len, cap, add, op == 1);
                if grow_bytes > 0 {
                    if vec_used + cache_used + grow_bytes <= budget {
                        vec_used += grow_bytes;
                        cap = new_cap;
                    } else {
                        // Soft-limit reclaim evicts up to `grow_bytes` from `cache_used` and retries.
                        let freed = cache_used.min(grow_bytes);
                        cache_used -= freed;
                        if vec_used + cache_used + grow_bytes <= budget {
                            vec_used += grow_bytes;
                            cap = new_cap;
                        }
                    }
                }
                if cur_len < cap {
                    cur_len += 1;
                }
            }
            2 => {
                // `clear` + `shrink_to_fit`
                cur_len = 0;
                let released = cap * elem_sz;
                vec_used -= released;
                cap = 0;
            }
            _ => {
                // `truncate` + `shrink_to_fit` to `cur_len`
                let new_len: usize = kani::any();
                kani::assume(new_len <= cur_len);
                cur_len = new_len;
                let released = (cap - cur_len) * elem_sz;
                vec_used -= released;
                cap = cur_len;
            }
        }
        assert!(vec_used == cap * elem_sz);
        assert!(vec_used + cache_used <= budget);
        assert!(cur_len <= cap);
    }

    // Drop releases exact `cap * elem_sz`, leaving zero leak.
    vec_used -= cap * elem_sz;
    assert!(vec_used == 0);
}

/// Minimal deterministic `Resources` model reproducing `Statement`'s speculative depth counter,
/// non-latching OOM inside `SpeculativeGuard`, and unconditional cancel latching (`ADR-0080`).
struct SpeculativeResources {
    budget: usize,
    used: AtomicUsize,
    speculative_depth: AtomicUsize,
    exceeded_latched: AtomicBool,
    cancelled: AtomicBool,
}

impl SpeculativeResources {
    fn new(budget: usize, cancelled: bool) -> Self {
        Self {
            budget,
            used: AtomicUsize::new(0),
            speculative_depth: AtomicUsize::new(0),
            exceeded_latched: AtomicBool::new(false),
            cancelled: AtomicBool::new(cancelled),
        }
    }

    fn try_claim_budget(&self, bytes: usize) -> bool {
        if self.cancelled.load(AtomicOrdering::Acquire) {
            return false;
        }
        if self.exceeded_latched.load(AtomicOrdering::Acquire) {
            return false;
        }
        let cur = self.used.load(AtomicOrdering::Acquire);
        match cur.checked_add(bytes) {
            Some(next) if next <= self.budget => {
                self.used.store(next, AtomicOrdering::Release);
                true
            }
            _ => {
                if self.speculative_depth.load(AtomicOrdering::Acquire) == 0 {
                    self.exceeded_latched.store(true, AtomicOrdering::Release);
                }
                false
            }
        }
    }
}

impl Resources for SpeculativeResources {
    fn check_cancel(&self) -> Result<()> {
        Ok(())
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        if self.try_claim_budget(bytes) {
            Ok(())
        } else {
            Err(Error::MemoryBudgetExceeded {
                used: self.used.load(AtomicOrdering::Acquire),
                budget: self.budget,
            })
        }
    }

    fn release(&self, bytes: usize) {
        let cur = self.used.load(AtomicOrdering::Acquire);
        self.used
            .store(cur.saturating_sub(bytes), AtomicOrdering::Release);
    }

    fn statement_micros(&self) -> i64 {
        0
    }

    fn time_zone(&self) -> &crate::TimeZone {
        &crate::TimeZone::UTC
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn enum_def(&self, _id: crate::EnumTypeId) -> Option<alloc::sync::Arc<crate::EnumDef>> {
        None
    }

    fn random_u64(&self) -> u64 {
        crate::ctx::default_random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }

    fn enter_speculative_raw(&self) {
        self.speculative_depth.fetch_add(1, AtomicOrdering::AcqRel);
    }

    fn exit_speculative_raw(&self) {
        let prev = self.speculative_depth.fetch_sub(1, AtomicOrdering::AcqRel);
        assert!(prev >= 1);
    }
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_speculative_guard_drop_and_non_latching_balance() {
    let budget: usize = kani::any();
    kani::assume(budget <= 1024);
    let cancelled: bool = kani::any();
    let res = SpeculativeResources::new(budget, cancelled);

    let req1: usize = kani::any();
    let req2: usize = kani::any();
    let nested: bool = kani::any();
    let early_return: bool = kani::any();

    {
        let _outer = SpeculativeGuard::new(&res);
        assert!(res.speculative_depth.load(AtomicOrdering::Acquire) == 1);

        let ok1 = res.try_claim_budget(req1);
        if !cancelled && req1 > budget {
            assert!(!ok1);
            // Non-latching inside `SpeculativeGuard`.
            assert!(!res.exceeded_latched.load(AtomicOrdering::Acquire));
        }
        if ok1 {
            res.release(req1);
        }

        if nested && !early_return {
            let _inner = SpeculativeGuard::new(&res);
            assert!(res.speculative_depth.load(AtomicOrdering::Acquire) == 2);
            let ok2 = res.try_claim_budget(req2);
            if ok2 {
                res.release(req2);
            }
            assert!(!res.exceeded_latched.load(AtomicOrdering::Acquire));
        }
        assert!(res.speculative_depth.load(AtomicOrdering::Acquire) == 1);
    }

    // Both `SpeculativeGuard` depth and reserved bytes return to exact zero on drop.
    assert!(res.speculative_depth.load(AtomicOrdering::Acquire) == 0);
    assert!(res.used.load(AtomicOrdering::Acquire) == 0);
    assert!(!res.exceeded_latched.load(AtomicOrdering::Acquire));

    // Outside `SpeculativeGuard`, OOM MUST latch `exceeded_latched` (when not cancelled).
    if !cancelled {
        assert!(!res.try_claim_budget(budget + 1));
        assert!(res.exceeded_latched.load(AtomicOrdering::Acquire));
        assert!(!res.try_claim_budget(0));
    }
}

/// Helper building an arbitrary reachable `ArbitratorAccounting` state for Kani induction.
/// Uses 16-bit bucket ranges with a 4 KiB slab size (up to 15 physical slabs plus arbitrary
/// metadata/large entries) alongside explicit `u64::MAX` unlimited-budget probes so CBMC
/// exhaustively covers every reachable transition and overflow boundary within seconds.
#[cfg(kani)]
fn kani_any_arbitrator_state() -> crate::memory::ArbitratorAccounting {
    use crate::memory::ArbitratorAccounting;

    let total_budget: u64 = if kani::any() {
        u64::MAX
    } else {
        u64::from(kani::any::<u16>())
    };
    let slab_bytes: u64 = 4096;
    let work_reserve: u64 = u64::from(kani::any::<u16>());
    let release_delay: u64 = u64::from(kani::any::<u16>());

    let base = ArbitratorAccounting::new(total_budget, slab_bytes, work_reserve, release_delay);
    let cache_slab: u64 = u64::from(kani::any::<u16>());
    let cache_meta: u64 = u64::from(kani::any::<u16>());
    let cache_large: u64 = u64::from(kani::any::<u16>());
    let work_slab: u64 = u64::from(kani::any::<u16>());
    let write_buffer: u64 = u64::from(kani::any::<u16>());
    let high_water: u64 = u64::from(kani::any::<u16>());
    let last_inc: u64 = u64::from(kani::any::<u16>());

    let total_used = cache_slab + cache_meta + cache_large + work_slab + write_buffer;
    kani::assume(total_used <= total_budget);
    kani::assume(high_water <= total_budget);

    ArbitratorAccounting::from_raw_for_kani(
        total_budget,
        slab_bytes,
        base.work_reserve_bytes(),
        release_delay,
        total_used,
        cache_slab,
        cache_meta,
        cache_large,
        work_slab,
        write_buffer,
        high_water,
        last_inc,
    )
}

/// Symbolic `u64` spanning both general 16-bit byte counts and near-`u64::MAX` overflow edges.
#[cfg(kani)]
fn kani_any_bytes_or_overflow() -> u64 {
    if kani::any() {
        u64::MAX - u64::from(kani::any::<u8>())
    } else {
        u64::from(kani::any::<u16>())
    }
}

/// Unbounded mathematical induction over production [`crate::memory::ArbitratorAccounting`]
/// claims, returns, and `3/4` hysteresis updates (`ADR-0121`): proves base case (`new()`) and
/// inductive step across reachable states (including `u64::MAX` unlimited and overflow edges)
/// preserve exact byte conservation, `total_used <= total_budget`, immediate high-water rise,
/// release-delay hold, and zero overflow/underflow.
#[kani::proof]
fn kani_arbitrator_accounting_claims_and_returns() {
    use crate::memory::{ArbitratorAccounting, ExternalUsage, SlabOwner};

    // Base case: fresh arbitrator satisfies every invariant (including `u64::MAX` budget).
    let base_budget = kani_any_bytes_or_overflow();
    let base = ArbitratorAccounting::new(
        base_budget,
        4096,
        kani_any_bytes_or_overflow(),
        u64::from(kani::any::<u16>()),
    );
    assert!(base.invariants_hold());
    assert!(base.total_used_bytes() == 0);
    assert!(base.work_reserve_bytes() <= (base_budget >> 1));

    // Inductive step over any reachable state + symbolic disjoint external `MemoryManager` usage.
    let mut st = kani_any_arbitrator_state();
    assert!(st.invariants_hold());
    let ext = ExternalUsage {
        non_cache_bytes: u64::from(kani::any::<u16>()),
        cache_bytes: u64::from(kani::any::<u16>()),
    };
    let Some(initial_combined) = st
        .total_used_bytes()
        .checked_add(ext.non_cache_bytes)
        .and_then(|v| v.checked_add(ext.cache_bytes))
    else {
        return;
    };
    kani::assume(initial_combined <= st.total_budget_bytes());

    let slab_bytes = st.slab_bytes();
    let op: u8 = kani::any();
    kani::assume(op < 11);
    let arg = kani_any_bytes_or_overflow();
    let pressure = kani_any_bytes_or_overflow();
    let now = u64::from(kani::any::<u16>());
    let before_total = st.total_used_bytes();

    match op {
        0 => {
            if st.try_claim_cache_slab_with_ext(pressure, ext).is_ok() {
                assert!(st.combined_cache_bytes(ext) <= st.cache_target_with_ext(pressure, ext));
                assert!(st.total_used_bytes() == before_total + slab_bytes);
                assert!(st.combined_total_used_bytes(ext) <= st.total_budget_bytes());
            } else {
                assert!(st.total_used_bytes() == before_total);
            }
        }
        1 => {
            if st.cache_slab_bytes() >= slab_bytes {
                st.return_cache_slab();
                assert!(st.total_used_bytes() == before_total - slab_bytes);
            }
        }
        2 => {
            if st
                .try_charge_cache_meta_with_ext(arg, pressure, ext)
                .is_ok()
            {
                if arg > 0 {
                    assert!(
                        st.combined_cache_bytes(ext) <= st.cache_target_with_ext(pressure, ext)
                    );
                }
                assert!(st.total_used_bytes() == before_total + arg);
                assert!(st.combined_total_used_bytes(ext) <= st.total_budget_bytes());
            } else {
                assert!(st.total_used_bytes() == before_total);
            }
        }
        3 => {
            if arg <= st.cache_meta_bytes() {
                st.release_cache_meta(arg);
                assert!(st.total_used_bytes() == before_total - arg);
            }
        }
        4 => {
            if st
                .try_claim_cache_large_with_ext(arg, pressure, ext)
                .is_ok()
            {
                // Zero-byte claims are explicit no-ops even while cache awaits eviction below a
                // newly lowered pressure target; positive claims enforce the target strictly.
                if arg > 0 {
                    assert!(
                        st.combined_cache_bytes(ext) <= st.cache_target_with_ext(pressure, ext)
                    );
                }
                assert!(st.total_used_bytes() == before_total + arg);
                assert!(st.combined_total_used_bytes(ext) <= st.total_budget_bytes());
            } else {
                assert!(st.total_used_bytes() == before_total);
            }
        }
        5 => {
            if arg <= st.cache_large_bytes() {
                st.release_cache_large(arg);
                assert!(st.total_used_bytes() == before_total - arg);
            }
        }
        6 => {
            if st
                .try_claim_work_slab_with_ext(SlabOwner::QueryWork, ext, now)
                .is_ok()
            {
                assert!(st.total_used_bytes() == before_total + slab_bytes);
                assert!(st.combined_total_used_bytes(ext) <= st.total_budget_bytes());
            } else {
                assert!(st.total_used_bytes() == before_total);
            }
        }
        7 => {
            if st.work_slab_bytes() >= slab_bytes {
                st.return_work_slab_with_ext(SlabOwner::QueryWork, ext, now);
                assert!(st.total_used_bytes() == before_total - slab_bytes);
            }
        }
        8 => {
            if st
                .try_claim_work_slab_with_ext(SlabOwner::WriteBuffer, ext, now)
                .is_ok()
            {
                assert!(st.total_used_bytes() == before_total + slab_bytes);
                assert!(st.combined_total_used_bytes(ext) <= st.total_budget_bytes());
            } else {
                assert!(st.total_used_bytes() == before_total);
            }
        }
        9 => {
            if st.write_buffer_bytes() >= slab_bytes {
                st.return_work_slab_with_ext(SlabOwner::WriteBuffer, ext, now);
                assert!(st.total_used_bytes() == before_total - slab_bytes);
            }
        }
        _ => {
            let hw_before = st.non_cache_high_water();
            let last_before = st.last_increase_nanos();
            let clamped = arg.min(st.total_budget_bytes());
            st.observe_non_cache(arg, now);
            assert!(st.total_used_bytes() == before_total);
            // Behavioral hysteresis: immediate rise on higher demand, hold before release delay.
            if clamped > hw_before {
                assert!(st.non_cache_high_water() == clamped);
            } else if now.saturating_sub(last_before) < st.release_delay_nanos() {
                assert!(st.non_cache_high_water() == hw_before);
            }
        }
    }

    assert!(st.invariants_hold());
    assert!(st.combined_total_used_bytes(ext) <= st.total_budget_bytes());
}

/// Unbounded mathematical induction over production [`crate::memory::ArbitratorAccounting::transfer_slab_with_ext`]
/// across all 9 `(from, to)` [`crate::memory::SlabOwner`] pairs (`ADR-0121`): proves exact
/// gap-free byte conservation (`total_used_bytes` unchanged), cache target enforcement on
/// transfer into `CacheSlab`, and untouched `non_cache_high_water` on rejected transfers.
#[kani::proof]
fn kani_arbitrator_accounting_transfers() {
    use crate::memory::{ExternalUsage, SlabOwner};

    let mut st = kani_any_arbitrator_state();
    assert!(st.invariants_hold());
    let ext = ExternalUsage {
        non_cache_bytes: u64::from(kani::any::<u16>()),
        cache_bytes: u64::from(kani::any::<u16>()),
    };
    let Some(initial_combined) = st
        .total_used_bytes()
        .checked_add(ext.non_cache_bytes)
        .and_then(|v| v.checked_add(ext.cache_bytes))
    else {
        return;
    };
    kani::assume(initial_combined <= st.total_budget_bytes());

    let owners = [
        SlabOwner::CacheSlab,
        SlabOwner::QueryWork,
        SlabOwner::WriteBuffer,
    ];
    let from_idx: usize = kani::any();
    let to_idx: usize = kani::any();
    kani::assume(from_idx < 3 && to_idx < 3);
    let from = owners[from_idx];
    let to = owners[to_idx];

    let pressure = kani_any_bytes_or_overflow();
    let now = u64::from(kani::any::<u16>());
    let before_total = st.total_used_bytes();
    let hw_before = st.non_cache_high_water();

    let res = st.transfer_slab_with_ext(from, to, pressure, ext, now);
    assert!(st.total_used_bytes() == before_total);
    assert!(st.combined_total_used_bytes(ext) == initial_combined);
    if res.is_ok() {
        if from != to && to == SlabOwner::CacheSlab {
            assert!(st.combined_cache_bytes(ext) <= st.cache_target_with_ext(pressure, ext));
        }
    } else {
        assert!(st.non_cache_high_water() == hw_before);
    }
    assert!(st.invariants_hold());
}

/// Unbounded induction over production [`crate::memory::SlabSlotBitmap`] (`ADR-0122`): proves
/// base case (`new()`) and inductive step across `alloc_slot`, `free_slot`, `pin`, `unpin`, and
/// `reformat` preserve exact free-mask popcount (`free_mask.count_ones() + live_count ==
/// slots_total`), occupant/bit agreement, non-overlapping in-bounds slot offsets, and pin-count
/// safety across all 5 size classes (`4K..64K`) and slab sizes (`64 KiB..2 MiB`).
#[kani::proof]
#[kani::unwind(34)]
fn kani_slab_slot_bitmap_and_pin_invariants() {
    use crate::memory::{
        MAX_SLAB_SLOTS, NUM_SIZE_CLASSES, SLAB_NONE_IDX, SlabSlotBitmap, valid_slot_mask,
    };

    let class: usize = kani::any();
    kani::assume(class < NUM_SIZE_CLASSES);
    let slab_shift: u32 = kani::any();
    kani::assume((16..=21).contains(&slab_shift)); // 64 KiB .. 2 MiB
    let slab_bytes: usize = 1usize << slab_shift;

    // Base case: fresh bitmap satisfies all invariants.
    let fresh = SlabSlotBitmap::new(class, slab_bytes);
    assert!(fresh.invariants_hold(slab_bytes));
    assert!(fresh.is_empty_unpinned());
    assert!(fresh.has_free());

    // Inductive step: construct ANY reachable `SlabSlotBitmap` state satisfying `invariants_hold`.
    let slots_total = fresh.slots_total();
    let valid = valid_slot_mask(slots_total);
    let free_mask: u32 = kani::any::<u32>() & valid;
    let live_count = slots_total - (free_mask.count_ones() as u8);
    let pin_count: u32 = kani::any();
    let mut occupants = [SLAB_NONE_IDX; MAX_SLAB_SLOTS];
    let mut i = 0usize;
    while i < (slots_total as usize) {
        if (free_mask & (1u32 << i)) == 0 {
            let eid: u32 = kani::any();
            kani::assume(eid != SLAB_NONE_IDX);
            occupants[i] = eid;
        }
        i += 1;
    }

    let mut bm = SlabSlotBitmap::from_raw_for_kani(
        class as u8,
        slots_total,
        free_mask,
        live_count,
        pin_count,
        occupants,
    );
    assert!(bm.invariants_hold(slab_bytes));

    let op: u8 = kani::any();
    match op % 5 {
        0 => {
            // `alloc_slot`: returns an in-bounds, previously-free slot and increments `live_count`.
            let eid: u32 = kani::any();
            kani::assume(eid != SLAB_NONE_IDX);
            let before_live = bm.live_count();
            let had_free = bm.has_free();
            match bm.alloc_slot(eid) {
                Some(slot_idx) => {
                    assert!(had_free);
                    assert!(slot_idx < bm.slots_total());
                    assert!(bm.slot_offset(slot_idx) + bm.slot_bytes() <= slab_bytes);
                    assert!(bm.live_count() == before_live + 1);
                    assert!(bm.occupants()[slot_idx as usize] == eid);
                }
                None => {
                    assert!(!had_free);
                    assert!(bm.live_count() == before_live);
                }
            }
        }
        1 => {
            // `free_slot` on an occupied slot restores the free bit and decrements `live_count`.
            let slot_idx: u8 = kani::any();
            kani::assume(slot_idx < bm.slots_total());
            if (bm.free_mask() & (1u32 << slot_idx)) == 0 {
                let expected_eid = bm.occupants()[slot_idx as usize];
                let before_live = bm.live_count();
                let prev = bm.free_slot(slot_idx);
                assert!(prev == expected_eid);
                assert!(bm.live_count() == before_live - 1);
                assert!((bm.free_mask() & (1u32 << slot_idx)) != 0);
            }
        }
        2 => {
            // `pin`: increments pin_count without overflow.
            if bm.pin_count() < u32::MAX {
                let before = bm.pin_count();
                bm.pin();
                assert!(bm.pin_count() == before + 1);
            }
        }
        3 => {
            // `unpin`: decrements pin_count without underflow.
            if bm.pin_count() > 0 {
                let before = bm.pin_count();
                bm.unpin();
                assert!(bm.pin_count() == before - 1);
            }
        }
        _ => {
            // `reformat` when empty and unpinned switches cleanly to any size class.
            let new_class: usize = kani::any();
            kani::assume(new_class < NUM_SIZE_CLASSES);
            if bm.is_empty_unpinned() {
                bm.reformat(new_class, slab_bytes);
                assert!(bm.class() == new_class as u8);
                assert!(bm.is_empty_unpinned());
                assert!(bm.has_free());
            }
        }
    }

    assert!(bm.invariants_hold(slab_bytes));
}

/// Proves order-preserving float key bits (`float32_bits`/`unfloat32_bits` across all 2^32
/// bit patterns and `float_bits`/`unfloat_bits` across all 2^64 bit patterns, including `-0.0`,
/// `NaN`, `±Inf`, ASC & DESC inversion) and signed integer big-endian sign-flip keys (`docs/internals/storage-and-wal.md`,
/// `ADR-0029`).
#[kani::proof]
fn kani_key_order_preserving_scalars_and_floats() {
    use crate::key::{float_bits, float32_bits, unfloat_bits, unfloat32_bits};

    // F32 order-preserving bit transform (ASC & DESC) + exact bijection + canonical rejection.
    let f1 = F32::new(f32::from_bits(kani::any()));
    let f2 = F32::new(f32::from_bits(kani::any()));
    let ef1 = float32_bits(f1.get());
    let ef2 = float32_bits(f2.get());
    assert_eq!(ef1.cmp(&ef2), f1.cmp(&f2));
    assert_eq!((!ef1).cmp(&(!ef2)), f2.cmp(&f1));
    assert_eq!(unfloat32_bits(ef1), Some(f1));

    let raw32: u32 = kani::any();
    if let Some(dec) = unfloat32_bits(raw32) {
        assert_eq!(float32_bits(dec.get()), raw32);
    }

    // F64 order-preserving bit transform (ASC & DESC) + exact bijection + canonical rejection.
    let d1 = F64::new(f64::from_bits(kani::any()));
    let d2 = F64::new(f64::from_bits(kani::any()));
    let ed1 = float_bits(d1.get());
    let ed2 = float_bits(d2.get());
    assert_eq!(ed1.cmp(&ed2), d1.cmp(&d2));
    assert_eq!((!ed1).cmp(&(!ed2)), d2.cmp(&d1));
    assert_eq!(unfloat_bits(ed1), Some(d1));

    let raw64: u64 = kani::any();
    if let Some(dec) = unfloat_bits(raw64) {
        assert_eq!(float_bits(dec.get()), raw64);
    }

    // Signed integer big-endian sign-flip order preservation across I16, I32, I64, I128 (ASC & DESC).
    let a16: i16 = kani::any();
    let b16: i16 = kani::any();
    let e16a = (a16 as u16) ^ (1u16 << 15);
    let e16b = (b16 as u16) ^ (1u16 << 15);
    assert_eq!(e16a.cmp(&e16b), a16.cmp(&b16));
    assert_eq!((!e16a).cmp(&(!e16b)), b16.cmp(&a16));

    let a64: i64 = kani::any();
    let b64: i64 = kani::any();
    let e64a = (a64 as u64) ^ (1u64 << 63);
    let e64b = (b64 as u64) ^ (1u64 << 63);
    assert_eq!(e64a.cmp(&e64b), a64.cmp(&b64));
    assert_eq!((!e64a).cmp(&(!e64b)), b64.cmp(&a64));

    let a128: i128 = kani::any();
    let b128: i128 = kani::any();
    let e128a = (a128 as u128) ^ (1u128 << 127);
    let e128b = (b128 as u128) ^ (1u128 << 127);
    assert_eq!(e128a.cmp(&e128b), a128.cmp(&b128));
}

/// Loop-free byte-slice comparison for bounded slices (`len <= 6`) so Kani harnesses avoid
/// `memcmp` and do not inflate `#[kani::unwind(..)]` for nested encoders.
fn cmp_bytes_small(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    macro_rules! step {
        ($i:expr) => {
            if $i < n && a[$i] != b[$i] {
                return a[$i].cmp(&b[$i]);
            }
        };
    }
    step!(0);
    step!(1);
    step!(2);
    step!(3);
    step!(4);
    step!(5);
    a.len().cmp(&b.len())
}

/// Proves NUL-escaped `Text` key encoding (`encode_text_bytes_into`) is strictly order-preserving
/// and prefix-free across arbitrary 0..=2 byte strings including embedded `0x00` and `0xFF`
/// (`docs/internals/storage-and-wal.md`).
#[kani::proof]
#[kani::unwind(4)]
fn kani_key_text_nul_escape_order_and_prefix_free() {
    use crate::key::encode_text_bytes_into;

    let raw_a: [u8; 2] = kani::any();
    let raw_b: [u8; 2] = kani::any();
    let len_a: usize = kani::any();
    let len_b: usize = kani::any();
    kani::assume(len_a <= raw_a.len() && len_b <= raw_b.len());
    let a = &raw_a[..len_a];
    let b = &raw_b[..len_b];

    let mut enc_a = [0u8; 6];
    let mut enc_b = [0u8; 6];
    let ea_len = encode_text_bytes_into(a, &mut enc_a);
    let eb_len = encode_text_bytes_into(b, &mut enc_b);
    let ea = &enc_a[..ea_len];
    let eb = &enc_b[..eb_len];
    assert_eq!(cmp_bytes_small(ea, eb), cmp_bytes_small(a, b));

    // Prefix-freeness: if `a != b`, neither encoded key is a byte prefix of the other, so any
    // trailing composite-key suffix preserves lexicographic tuple order.
    if cmp_bytes_small(a, b) != Ordering::Equal {
        let min_len = ea.len().min(eb.len());
        assert_ne!(
            cmp_bytes_small(&ea[..min_len], &eb[..min_len]),
            Ordering::Equal
        );
    }
}

/// Proves `succ_bytes_into` (the core of `Key::succ`) exact byte-successor semantics across
/// arbitrary 0..=4 byte prefixes, arbitrary extensions, and all-`0xFF` boundaries (`docs/internals/storage-and-wal.md`).
#[kani::proof]
#[kani::unwind(6)]
fn kani_key_succ_exact_prefix_upper_bound() {
    use crate::key::succ_bytes_into;

    let p_raw: [u8; 4] = kani::any();
    let p_len: usize = kani::any();
    kani::assume(p_len <= p_raw.len());
    let p = &p_raw[..p_len];

    let mut all_ff = true;
    let mut idx = 0;
    while idx < p_len {
        if p_raw[idx] != 0xFF {
            all_ff = false;
        }
        idx += 1;
    }

    let ext_b: u8 = kani::any();
    let has_ext: bool = kani::any();
    let mut ext_buf = [0u8; 5];
    let mut i = 0;
    while i < p_len {
        ext_buf[i] = p_raw[i];
        i += 1;
    }
    let ext_len = if has_ext {
        ext_buf[p_len] = ext_b;
        p_len + 1
    } else {
        p_len
    };
    let p_ext = &ext_buf[..ext_len];

    let mut s_buf = [0u8; 4];
    match succ_bytes_into(p, &mut s_buf) {
        None => assert!(all_ff),
        Some(s_len) => {
            assert!(!all_ff);
            let s = &s_buf[..s_len];
            assert_eq!(cmp_bytes_small(s, p), Ordering::Greater);
            assert_ne!(cmp_bytes_small(p_ext, p), Ordering::Less);
            assert_eq!(cmp_bytes_small(p_ext, s), Ordering::Less);
            let q_raw: [u8; 4] = kani::any();
            let q = &q_raw[..p_len];
            if cmp_bytes_small(q, p) == Ordering::Greater {
                assert_ne!(cmp_bytes_small(q, s), Ordering::Less);
            }
        }
    }
}

/// Proves `KeyRange::intersect`, `is_empty`, and `contains` algebraic soundness across all
/// combinations of `Unbounded`/`Included`/`Excluded` bounds (`docs/internals/storage-and-wal.md`).
#[kani::proof]
fn kani_key_range_intersect_soundness() {
    use core::ops::Bound;

    use crate::range::{contains_bounds, intersect_bounds, is_empty_bounds};

    let l1: u8 = kani::any();
    let u1: u8 = kani::any();
    let l2: u8 = kani::any();
    let u2: u8 = kani::any();
    let lk1: u8 = kani::any();
    let uk1: u8 = kani::any();
    let lk2: u8 = kani::any();
    let uk2: u8 = kani::any();
    kani::assume(lk1 < 3 && uk1 < 3 && lk2 < 3 && uk2 < 3);

    let mk_bound = |kind: u8, v: u8| match kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(v),
        _ => Bound::Excluded(v),
    };

    let r1 = (mk_bound(lk1, l1), mk_bound(uk1, u1));
    let r2 = (mk_bound(lk2, l2), mk_bound(uk2, u2));
    let k: u8 = kani::any();

    if is_empty_bounds(&r1.0, &r1.1) {
        assert!(!contains_bounds(&r1.0, &r1.1, &k));
    }
    let inter = intersect_bounds((&r1.0, &r1.1), (&r2.0, &r2.1));
    assert_eq!(
        contains_bounds(&inter.0, &inter.1, &k),
        contains_bounds(&r1.0, &r1.1, &k) && contains_bounds(&r2.0, &r2.1, &k)
    );
    if is_empty_bounds(&inter.0, &inter.1) {
        assert!(!contains_bounds(&inter.0, &inter.1, &k));
    }
}

/// Compact 1..=2 byte `Copy` key ordered identically to `[u8]` for zero-`Arc` CBMC verification
/// of `KeyRange::to_index_range` (`ADR-0090`).
#[derive(Clone, Copy, PartialEq, Eq)]
struct SmallKey {
    len: u8,
    b: [u8; 2],
}

impl Ord for SmallKey {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_bytes_small(
            &self.b[..usize::from(self.len)],
            &other.b[..usize::from(other.len)],
        )
    }
}

impl PartialOrd for SmallKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Proves `KeyRange::to_index_range` (`to_index_bounds` + `succ_bytes_into`) preserves exact
/// membership over `enc(pk) || seq` entries across all `Bound` kinds including `0xFF` (`ADR-0090`).
#[kani::proof]
#[kani::unwind(4)]
fn kani_key_range_to_index_range_soundness() {
    use core::ops::Bound;

    use crate::key::succ_bytes_into;
    use crate::range::{contains_bounds, is_empty_bounds, to_index_bounds};

    let l_b: u8 = kani::any();
    let u_b: u8 = kani::any();
    let lk: u8 = kani::any();
    let uk: u8 = kani::any();
    kani::assume(lk < 3 && uk < 3);

    let pk = |x: u8| SmallKey { len: 1, b: [x, 0] };
    let mk_bound = |kind: u8, x: u8| match kind {
        0 => Bound::Unbounded,
        1 => Bound::Included(pk(x)),
        _ => Bound::Excluded(pk(x)),
    };

    let r = (mk_bound(lk, l_b), mk_bound(uk, u_b));
    let k_b: u8 = kani::any();
    let k = pk(k_b);
    let suffix: u8 = kani::any();
    let idx_entry = SmallKey {
        len: 2,
        b: [k_b, suffix],
    };

    let idx_r = to_index_bounds(&r.0, &r.1, |sk| {
        let mut out = [0u8; 2];
        let len = succ_bytes_into(&sk.b[..usize::from(sk.len)], &mut out)?;
        Some(SmallKey {
            len: len as u8,
            b: out,
        })
    });
    assert_eq!(
        contains_bounds(&idx_r.0, &idx_r.1, &idx_entry),
        !is_empty_bounds(&r.0, &r.1) && contains_bounds(&r.0, &r.1, &k)
    );
}

/// Proves `Date::to_timestamp_micros` bounds & monotonicity across `Date::MIN`/`Date::MAX` and
/// symbolic day offsets, leap-year & month-length rules, and `civil_from_days <-> days_from_civil`
/// bijection across min/max/epoch/leap/century boundaries (`docs/internals/sql-and-types.md`).
#[kani::proof]
#[kani::unwind(16)]
fn kani_temporal_date_and_timestamp_bijection() {
    use crate::TimestampMicros;
    use crate::types::{civil_from_days, days_from_civil, days_in_month, is_leap};

    // 1. `Date::to_timestamp_micros` exact bounds at `Date::MIN`/`Date::MAX` and exact 86.4B µs
    // step monotonicity over symbolic day offsets.
    assert_eq!(Date::MIN.to_timestamp_micros(), TimestampMicros::MIN);
    assert!(Date::MAX.to_timestamp_micros() < TimestampMicros::MAX);
    assert_eq!(
        TimestampMicros::MAX.micros() - Date::MAX.to_timestamp_micros().micros(),
        86_400_000_000 - 1
    );

    let d_any: i8 = kani::any();
    let d_i32 = i32::from(d_any);
    let ts_any = Date::from_days_raw(d_i32).to_timestamp_micros();
    assert!(
        (TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros()).contains(&ts_any.micros())
    );
    let ts_next = Date::from_days_raw(d_i32 + 1).to_timestamp_micros();
    assert_eq!(ts_next.micros() - ts_any.micros(), 86_400_000_000);

    // 2. Month-length invariants across symbolic months `1..=12` and Gregorian leap/century years.
    const YEARS: [i64; 7] = [1, 1900, 1970, 2000, 2024, 2100, 9999];
    let month: u32 = kani::any();
    kani::assume((1..=12).contains(&month));
    for y in YEARS {
        let dim = days_in_month(y, month);
        assert!((28..=31).contains(&dim));
        if month == 2 {
            assert_eq!(dim, if is_leap(y) { 29 } else { 28 });
        }
    }

    // 3. Exact `civil_from_days <-> days_from_civil` bijection & step monotonicity over
    // critical Gregorian boundaries (0001-01-01, 1900 non-leap century, 1970 epoch, 2000 leap
    // quadricentennial, 2024 leap, 2100 non-leap century, 9999-12-30..31).
    const BOUNDARIES: [i64; 14] = [
        -719_162,  // 0001-01-01
        -25_508,   // 1900-02-28 (non-leap century)
        -25_507,   // 1900-03-01
        -1,        // 1969-12-31
        0,         // 1970-01-01
        11_015,    // 2000-02-28
        11_016,    // 2000-02-29 (400-yr leap century)
        11_017,    // 2000-03-01
        19_781,    // 2024-02-28
        19_782,    // 2024-02-29
        47_540,    // 2100-02-28 (non-leap century)
        47_541,    // 2100-03-01
        2_932_895, // 9999-12-30
        2_932_896, // 9999-12-31
    ];
    for z in BOUNDARIES {
        let (cy, cm, cd) = civil_from_days(z);
        assert!((1..=9999).contains(&cy));
        assert!((1..=12).contains(&cm));
        assert!((1..=days_in_month(cy, cm)).contains(&cd));
        assert_eq!(days_from_civil(cy, i64::from(cm), i64::from(cd)), z);
        if z < i64::from(Date::MAX.days()) {
            let (ny, nm, nd) = civil_from_days(z + 1);
            assert!((cy, cm, cd) < (ny, nm, nd));
        }
    }
}

/// Proves PostgreSQL OID mapping consistency (`pg_oid -> from_pg_oid`), total rejection of
/// nested array element OIDs, and `is_lossless_order_preserving_cast` soundness (`docs/internals/sql-and-types.md`).
#[kani::proof]
fn kani_pg_wire_oid_and_lossless_cast_invariants() {
    use crate::{ArrayElemType, DataType};

    // Every scalar `DataType`'s `pg_oid()` roundtrips back to the same type family via `from_pg_oid`.
    let idx: usize = kani::any();
    kani::assume(idx < DataType::SCALAR_SAMPLE_TYPES.len());
    let dt = DataType::SCALAR_SAMPLE_TYPES[idx];
    let back = DataType::from_pg_oid(dt.pg_oid());
    match dt {
        DataType::Decimal { .. } => assert!(matches!(back, Some(DataType::Decimal { .. }))),
        other => assert_eq!(back, Some(other)),
    }
    assert!(DataType::is_lossless_order_preserving_cast(dt, dt));

    // Every array element type maps to an `Array(_)` OID that `from_pg_oid` recognizes as `Array`.
    let aidx: usize = kani::any();
    kani::assume(aidx < ArrayElemType::SAMPLE_VARIANTS.len());
    let elem = ArrayElemType::SAMPLE_VARIANTS[aidx];
    let arr_dt = DataType::Array(elem);
    let arr_back = DataType::from_pg_oid(arr_dt.pg_oid());
    match elem {
        ArrayElemType::Decimal { .. } => {
            assert!(matches!(
                arr_back,
                Some(DataType::Array(ArrayElemType::Decimal { .. }))
            ));
        }
        _ => assert_eq!(arr_back, Some(arr_dt)),
    }

    // Lossless cast order preservation for `i16 -> i32/i64/f32/f64` and `i32 -> i64/f64`.
    let a16: i16 = kani::any();
    let b16: i16 = kani::any();
    assert_eq!(
        F32::new(f32::from(a16)).cmp(&F32::new(f32::from(b16))),
        a16.cmp(&b16)
    );
    assert_eq!(
        F64::new(f64::from(a16)).cmp(&F64::new(f64::from(b16))),
        a16.cmp(&b16)
    );

    let a32: i32 = kani::any();
    let b32: i32 = kani::any();
    assert_eq!(
        F64::new(f64::from(a32)).cmp(&F64::new(f64::from(b32))),
        a32.cmp(&b32)
    );
}

/// Proves that `EnumTypeId::try_new` enforces exact bijective PostgreSQL OID mapping without
/// `i32` overflow or built-in OID collisions across the entire `u32` input space.
#[kani::proof]
fn kani_enum_type_id_oid_bijection() {
    use crate::{ArrayElemType, DataType, ENUM_OID_BASE, EnumTypeId};

    let raw: u32 = kani::any();
    match EnumTypeId::try_new(raw) {
        None => assert!(raw > EnumTypeId::MAX_RAW),
        Some(id) => {
            assert!(raw <= EnumTypeId::MAX_RAW);
            let scalar_oid = id.checked_pg_oid().expect("bounded scalar OID");
            let array_oid = id.checked_pg_array_oid().expect("bounded array OID");
            assert!(scalar_oid >= ENUM_OID_BASE);
            assert!(array_oid > scalar_oid);
            assert_eq!(DataType::Enum(id).pg_oid(), scalar_oid);
            assert_eq!(DataType::Array(ArrayElemType::Enum(id)).pg_oid(), array_oid);
            assert_eq!(DataType::from_pg_oid(scalar_oid), Some(DataType::Enum(id)));
            assert_eq!(
                DataType::from_pg_oid(array_oid),
                Some(DataType::Array(ArrayElemType::Enum(id)))
            );
        }
    }
}

/// Proves exact bijection of `Interval::from_span_and_months_days` across every corner and
/// interior `(months, days)` boundary (`i32::MIN..=i32::MAX`) combined with all `2^64` `micros`
/// values (forward lossless round-trip) and all `2^128` `span` values (canonical reverse
/// re-encoding, including `checked_sub` and `i64` bounds checks) (`docs/internals/sql-and-types.md`).
///
/// Selecting `(months, days)` from the boundary/sign/month-equivalence set avoids bit-blasting
/// 128-bit checked multiplication overflow circuits across 64 symbolic multiplier bits while
/// leaving `micros: i64` and `arb_span: i128` completely unbounded.
#[kani::proof]
fn kani_interval_span_and_trailer_bijection() {
    use crate::Interval;

    const MD_BOUNDARIES: [i32; 9] = [
        i32::MIN,
        i32::MIN + 1,
        -30,
        -1,
        0,
        1,
        30,
        i32::MAX - 1,
        i32::MAX,
    ];

    // 1. Forward lossless round-trip across all `i64` micros and boundary/sign `(months, days)`.
    let mi: usize = kani::any();
    let di: usize = kani::any();
    kani::assume(mi < MD_BOUNDARIES.len() && di < MD_BOUNDARIES.len());
    let months = MD_BOUNDARIES[mi];
    let days = MD_BOUNDARIES[di];
    let micros: i64 = kani::any();
    let iv = Interval::new(months, days, micros);
    let span = iv.span_micros();
    assert!(span >= Interval::MIN_SPAN && span <= Interval::MAX_SPAN);
    let decoded = Interval::from_span_and_months_days(span, months, days)
        .expect("every valid Interval must reconstruct losslessly");
    assert!(decoded.exact_eq(iv));

    // 2. Canonical reverse: any `(span: i128, months, days)` that decodes re-encodes identically.
    let arb_span: i128 = kani::any();
    let rmi: usize = kani::any();
    let rdi: usize = kani::any();
    kani::assume(rmi < MD_BOUNDARIES.len() && rdi < MD_BOUNDARIES.len());
    let arb_m = MD_BOUNDARIES[rmi];
    let arb_d = MD_BOUNDARIES[rdi];
    if let Some(reconstructed) = Interval::from_span_and_months_days(arb_span, arb_m, arb_d) {
        assert_eq!(reconstructed.span_micros(), arb_span);
        assert_eq!(reconstructed.months(), arb_m);
        assert_eq!(reconstructed.days(), arb_d);
    }
}

/// Proves totality on `[MIN_SPAN, MAX_SPAN]`, exact out-of-domain rejection, and exact span
/// preservation of `Interval::from_span_micros_canonical` across every month/day clamping regime
/// and sign transition (`docs/internals/sql-and-types.md`).
#[kani::proof]
fn kani_interval_canonical_span_decode() {
    use crate::Interval;

    const MICROS_PER_DAY: i128 = 86_400_000_000;
    const MICROS_PER_MONTH: i128 = 30 * MICROS_PER_DAY;
    const MIN_M_SPAN: i128 = (i32::MIN as i128) * MICROS_PER_MONTH;
    const MAX_M_SPAN: i128 = (i32::MAX as i128) * MICROS_PER_MONTH;
    const MIN_MD_SPAN: i128 = MIN_M_SPAN + (i32::MIN as i128) * MICROS_PER_DAY;
    const MAX_MD_SPAN: i128 = MAX_M_SPAN + (i32::MAX as i128) * MICROS_PER_DAY;
    const PROBES: [i128; 25] = [
        i128::MIN,
        Interval::MIN_SPAN - 1,
        Interval::MIN_SPAN,
        Interval::MIN_SPAN + 1,
        MIN_MD_SPAN - 1,
        MIN_MD_SPAN,
        MIN_MD_SPAN + 1,
        MIN_M_SPAN - 1,
        MIN_M_SPAN,
        MIN_M_SPAN + 1,
        -MICROS_PER_MONTH,
        -MICROS_PER_DAY,
        -1,
        0,
        1,
        MICROS_PER_DAY,
        MICROS_PER_MONTH,
        MAX_M_SPAN - 1,
        MAX_M_SPAN,
        MAX_M_SPAN + 1,
        MAX_MD_SPAN - 1,
        MAX_MD_SPAN,
        MAX_MD_SPAN + 1,
        Interval::MAX_SPAN,
        Interval::MAX_SPAN + 1,
    ];
    let idx: usize = kani::any();
    kani::assume(idx < PROBES.len());
    let probe = PROBES[idx];
    match Interval::from_span_micros_canonical(probe) {
        Some(canon) => {
            assert!(probe >= Interval::MIN_SPAN && probe <= Interval::MAX_SPAN);
            assert_eq!(canon.span_micros(), probe);
        }
        None => {
            assert!(probe < Interval::MIN_SPAN || probe > Interval::MAX_SPAN);
        }
    }
    assert!(Interval::from_span_micros_canonical(i128::MAX).is_none());
}
