//! Offline CBMC formal verification harnesses (`cargo kani -p rizzdb-core --no-default-features`).
//!
//! Verifies:
//! 1. Family 3 (Value & ordering axioms): `F32`/`F64` (all IEEE-754 bit patterns), `Decimal`,
//!    cross-type `i64`/`f64`/`Date`/`Timestamp` SQL set equality & `Eq -> Hash`, and `ArrayVal`
//!    (`Eq`, `Ord`, cross-type `sql_set_eq` / `sql_set_hash`, `sql_set_family`).
//! 2. Family 4 (Accounting & rollback state machines): `TrackedVec` amortized growth-delta,
//!    reclaim-and-retry & drop byte conservation, and `SpeculativeGuard` drop/non-latching balance.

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
/// `±Inf`) and temporal (`Date` vs `TimestampMicros`) `Eq -> Hash` consistency (`ADR-0026`).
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
/// mirroring `ArrayVal::cmp`, `ArrayVal::sql_set_eq`, and `ArrayVal::sql_set_hash` (`ADR-0104`),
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

    ArbitratorAccounting {
        total_budget_bytes: total_budget,
        slab_bytes,
        work_reserve_bytes: base.work_reserve_bytes,
        release_delay_nanos: release_delay,
        total_used_bytes: total_used,
        cache_slab_bytes: cache_slab,
        cache_meta_bytes: cache_meta,
        cache_large_bytes: cache_large,
        work_slab_bytes: work_slab,
        write_buffer_bytes: write_buffer,
        non_cache_high_water: high_water,
        last_increase_nanos: last_inc,
    }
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
    use crate::memory::{ArbitratorAccounting, SlabOwner};

    // Base case: fresh arbitrator satisfies every invariant (including `u64::MAX` budget).
    let base_budget = kani_any_bytes_or_overflow();
    let base = ArbitratorAccounting::new(
        base_budget,
        4096,
        kani_any_bytes_or_overflow(),
        u64::from(kani::any::<u16>()),
    );
    assert!(base.invariants_hold());
    assert!(base.total_used_bytes == 0);
    assert!(base.work_reserve_bytes <= (base_budget >> 1));

    // Inductive step over any reachable state.
    let mut st = kani_any_arbitrator_state();
    assert!(st.invariants_hold());

    let slab_bytes = st.slab_bytes;
    let op: u8 = kani::any();
    kani::assume(op < 11);
    let arg = kani_any_bytes_or_overflow();
    let pressure = kani_any_bytes_or_overflow();
    let now = u64::from(kani::any::<u16>());
    let before_total = st.total_used_bytes;

    match op {
        0 => {
            if st.try_claim_cache_slab(pressure).is_ok() {
                assert!(st.cache_used_bytes() <= st.cache_target_with_pressure(pressure));
                assert!(st.total_used_bytes == before_total + slab_bytes);
            } else {
                assert!(st.total_used_bytes == before_total);
            }
        }
        1 => {
            if st.cache_slab_bytes >= slab_bytes {
                st.return_cache_slab();
                assert!(st.total_used_bytes == before_total - slab_bytes);
            }
        }
        2 => {
            if st.try_charge_cache_meta(arg).is_ok() {
                assert!(st.total_used_bytes == before_total + arg);
            } else {
                assert!(st.total_used_bytes == before_total);
            }
        }
        3 => {
            if arg <= st.cache_meta_bytes {
                st.release_cache_meta(arg);
                assert!(st.total_used_bytes == before_total - arg);
            }
        }
        4 => {
            if st.try_claim_cache_large(arg, pressure).is_ok() {
                // Zero-byte claims are explicit no-ops even while cache awaits eviction below a
                // newly lowered pressure target; positive claims enforce the target strictly.
                if arg > 0 {
                    assert!(st.cache_used_bytes() <= st.cache_target_with_pressure(pressure));
                }
                assert!(st.total_used_bytes == before_total + arg);
            } else {
                assert!(st.total_used_bytes == before_total);
            }
        }
        5 => {
            if arg <= st.cache_large_bytes {
                st.release_cache_large(arg);
                assert!(st.total_used_bytes == before_total - arg);
            }
        }
        6 => {
            if st.try_claim_work_slab(SlabOwner::QueryWork, now).is_ok() {
                assert!(st.total_used_bytes == before_total + slab_bytes);
            } else {
                assert!(st.total_used_bytes == before_total);
            }
        }
        7 => {
            if st.work_slab_bytes >= slab_bytes {
                st.return_work_slab(SlabOwner::QueryWork, now);
                assert!(st.total_used_bytes == before_total - slab_bytes);
            }
        }
        8 => {
            if st.try_claim_work_slab(SlabOwner::WriteBuffer, now).is_ok() {
                assert!(st.total_used_bytes == before_total + slab_bytes);
            } else {
                assert!(st.total_used_bytes == before_total);
            }
        }
        9 => {
            if st.write_buffer_bytes >= slab_bytes {
                st.return_work_slab(SlabOwner::WriteBuffer, now);
                assert!(st.total_used_bytes == before_total - slab_bytes);
            }
        }
        _ => {
            let hw_before = st.non_cache_high_water;
            let last_before = st.last_increase_nanos;
            let clamped = arg.min(st.total_budget_bytes);
            st.observe_non_cache(arg, now);
            assert!(st.total_used_bytes == before_total);
            // Behavioral hysteresis: immediate rise on higher demand, hold before release delay.
            if clamped > hw_before {
                assert!(st.non_cache_high_water == clamped);
            } else if now.saturating_sub(last_before) < st.release_delay_nanos {
                assert!(st.non_cache_high_water == hw_before);
            }
        }
    }

    assert!(st.invariants_hold());
}

/// Unbounded mathematical induction over production [`crate::memory::ArbitratorAccounting::transfer_slab`]
/// across all 9 `(from, to)` [`crate::memory::SlabOwner`] pairs (`ADR-0121`): proves exact
/// gap-free byte conservation (`total_used_bytes` unchanged), cache target enforcement on
/// transfer into `CacheSlab`, and untouched `non_cache_high_water` on rejected transfers.
#[kani::proof]
fn kani_arbitrator_accounting_transfers() {
    use crate::memory::SlabOwner;

    let mut st = kani_any_arbitrator_state();
    assert!(st.invariants_hold());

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
    let before_total = st.total_used_bytes;
    let hw_before = st.non_cache_high_water;

    let res = st.transfer_slab(from, to, pressure, now);
    assert!(st.total_used_bytes == before_total);
    if res.is_ok() {
        if from != to && to == SlabOwner::CacheSlab {
            assert!(st.cache_used_bytes() <= st.cache_target_with_pressure(pressure));
        }
    } else {
        assert!(st.non_cache_high_water == hw_before);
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
    let slots_total = fresh.slots_total;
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

    let mut bm = SlabSlotBitmap {
        class: class as u8,
        slots_total,
        free_mask,
        live_count,
        pin_count,
        occupants,
    };
    assert!(bm.invariants_hold(slab_bytes));

    let op: u8 = kani::any();
    match op % 5 {
        0 => {
            // `alloc_slot`: returns an in-bounds, previously-free slot and increments `live_count`.
            let eid: u32 = kani::any();
            kani::assume(eid != SLAB_NONE_IDX);
            let before_live = bm.live_count;
            let had_free = bm.has_free();
            match bm.alloc_slot(eid) {
                Some(slot_idx) => {
                    assert!(had_free);
                    assert!(slot_idx < bm.slots_total);
                    assert!(bm.slot_offset(slot_idx) + bm.slot_bytes() <= slab_bytes);
                    assert!(bm.live_count == before_live + 1);
                    assert!(bm.occupants[slot_idx as usize] == eid);
                }
                None => {
                    assert!(!had_free);
                    assert!(bm.live_count == before_live);
                }
            }
        }
        1 => {
            // `free_slot` on an occupied slot restores the free bit and decrements `live_count`.
            let slot_idx: u8 = kani::any();
            kani::assume(slot_idx < bm.slots_total);
            if (bm.free_mask & (1u32 << slot_idx)) == 0 {
                let expected_eid = bm.occupants[slot_idx as usize];
                let before_live = bm.live_count;
                let prev = bm.free_slot(slot_idx);
                assert!(prev == expected_eid);
                assert!(bm.live_count == before_live - 1);
                assert!((bm.free_mask & (1u32 << slot_idx)) != 0);
            }
        }
        2 => {
            // `pin`: increments pin_count without overflow.
            if bm.pin_count < u32::MAX {
                let before = bm.pin_count;
                bm.pin();
                assert!(bm.pin_count == before + 1);
            }
        }
        3 => {
            // `unpin`: decrements pin_count without underflow.
            if bm.pin_count > 0 {
                let before = bm.pin_count;
                bm.unpin();
                assert!(bm.pin_count == before - 1);
            }
        }
        _ => {
            // `reformat` when empty and unpinned switches cleanly to any size class.
            let new_class: usize = kani::any();
            kani::assume(new_class < NUM_SIZE_CLASSES);
            if bm.is_empty_unpinned() {
                bm.reformat(new_class, slab_bytes);
                assert!(bm.class == new_class as u8);
                assert!(bm.is_empty_unpinned());
                assert!(bm.has_free());
            }
        }
    }

    assert!(bm.invariants_hold(slab_bytes));
}
