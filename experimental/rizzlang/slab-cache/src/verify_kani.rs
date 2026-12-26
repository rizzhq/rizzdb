//! Track 4: Offline Formal Verification Harnesses (`cargo kani`).
//!
//! Run with:
//! `cargo kani --manifest-path experimental/Cargo.toml -p rizzlang-slab-cache`
//!
//! Proves mathematical invariants over all possible symbolic inputs (via CBMC bit-precise model
//! checking) for the three pure database kernels identified in `PROTOTYPE_PLAN.md`:
//! 1. MVCC memtable drop rule (`should_keep_version`) — Snapshot Visibility Invariant 6 over all `u64`.
//! 2. `MemoryArbitrator` budget conservation — hard ceiling & zero drift across arbitrary op sequences.
//! 3. `wire::BloomView`, `RunHeader`, and `RunFooter` — 100% panic-freedom on arbitrary untrusted bytes
//!    plus exact no-false-negative proof for Bloom filters over all `u64` hash pairs.

use crate::wire::{BloomView, RunFooter, RunHeader, probes_for};

/// Pure MVCC memtable drop rule (identical to `crates/rizzdb-lsm/src/flush.rs` & `flush.rz`).
#[inline]
const fn should_keep_version(
    entry_ts: u64,
    horizon: u64,
    already_kept_at_or_below: bool,
) -> (bool, bool) {
    if entry_ts > horizon {
        (true, already_kept_at_or_below)
    } else if !already_kept_at_or_below {
        (true, true)
    } else {
        (false, true)
    }
}

/// Proof 1: For ANY strictly descending 3-version chain `ts0 > ts1 > ts2` of one key, ANY
/// `version_horizon`, ANY `freeze_ts`, and ANY active snapshot `snap_ts >= version_horizon`
/// (with `snap_ts <= freeze_ts` or `snap_ts > freeze_ts`): the newest entry with `ts <= snap_ts`
/// is ALWAYS kept by `should_keep_version` at `horizon = min(version_horizon, freeze_ts)`!
#[kani::proof]
fn kani_mvcc_drop_rule_preserves_every_active_snapshot() {
    let ts0: u64 = kani::any();
    let ts1: u64 = kani::any();
    let ts2: u64 = kani::any();
    kani::assume(ts0 > ts1 && ts1 > ts2);

    let version_horizon: u64 = kani::any();
    let freeze_ts: u64 = kani::any();
    let snap_ts: u64 = kani::any();
    // Every snapshot that can still read the frozen memtable is >= `version_horizon`.
    kani::assume(snap_ts >= version_horizon);

    let horizon = if version_horizon < freeze_ts {
        version_horizon
    } else {
        freeze_ts
    };

    let (keep0, flag0) = should_keep_version(ts0, horizon, false);
    let (keep1, flag1) = should_keep_version(ts1, horizon, flag0);
    let (keep2, _flag2) = should_keep_version(ts2, horizon, flag1);

    // Exact visible version before drop rule: newest `ts <= snap_ts`.
    let orig_visible = if ts0 <= snap_ts {
        Some(ts0)
    } else if ts1 <= snap_ts {
        Some(ts1)
    } else if ts2 <= snap_ts {
        Some(ts2)
    } else {
        None
    };

    // Exact visible version after drop rule.
    let kept_visible = if keep0 && ts0 <= snap_ts {
        Some(ts0)
    } else if keep1 && ts1 <= snap_ts {
        Some(ts1)
    } else if keep2 && ts2 <= snap_ts {
        Some(ts2)
    } else {
        None
    };

    // Note: snapshots strictly above `freeze_ts` also see `ts0` if `ts0 <= snap_ts`; in ALL
    // cases where `snap_ts >= version_horizon`, `kept_visible == orig_visible`!
    assert_eq!(kept_visible, orig_visible);
}

/// Pure sequential model of `MemoryArbitrator`'s atomic accounting counters.
struct BudgetModel {
    total_budget: u64,
    slab_bytes: u64,
    work_reserve: u64,
    total_used: u64,
    cache_slab: u64,
    cache_meta: u64,
    cache_large: u64,
    work_slab: u64,
    write_buffer: u64,
}

impl BudgetModel {
    fn cache_used(&self) -> u64 {
        self.cache_slab + self.cache_meta + self.cache_large
    }

    fn cache_target(&self) -> u64 {
        let non_cache = self.work_slab + self.write_buffer;
        let reserved = if non_cache > self.work_reserve {
            non_cache
        } else {
            self.work_reserve
        };
        self.total_budget.saturating_sub(reserved)
    }

    fn try_claim(&mut self, bytes: u64) -> bool {
        if let Some(next) = self.total_used.checked_add(bytes)
            && next <= self.total_budget
        {
            self.total_used = next;
            true
        } else {
            false
        }
    }

    fn assert_invariants(&self) {
        assert!(self.total_used <= self.total_budget);
        assert_eq!(
            self.cache_slab
                + self.cache_meta
                + self.cache_large
                + self.work_slab
                + self.write_buffer,
            self.total_used
        );
    }
}

/// Proof 2: Unbounded mathematical induction for `MemoryArbitrator` accounting conservation.
///
/// Proves BOTH base case (initial empty arbitrator) AND inductive step: from ANY valid reachable
/// state across the entire `u64` range (`total_used == sum(classes) <= total_budget`), executing
/// ANY of the 10 `MemoryArbitrator` operations NEVER overflows/underflows, NEVER exceeds
/// `total_budget`, and preserves exact byte conservation (`sum(classes) == total_used`) — holding
/// for ALL trace lengths `N >= 0`.
#[kani::proof]
fn kani_arbitrator_accounting_conservation() {
    let slab_shift: u32 = kani::any();
    kani::assume(slab_shift >= 12 && slab_shift <= 24); // 4 KiB ..= 16 MiB slabs
    let slab_bytes: u64 = 1u64 << slab_shift;

    let total_budget: u64 = kani::any();
    kani::assume(total_budget >= 2 * slab_bytes);
    let work_reserve: u64 = kani::any();
    kani::assume(work_reserve <= total_budget / 2);

    // Base case: empty initial state satisfies all invariants.
    let init = BudgetModel {
        total_budget,
        slab_bytes,
        work_reserve,
        total_used: 0,
        cache_slab: 0,
        cache_meta: 0,
        cache_large: 0,
        work_slab: 0,
        write_buffer: 0,
    };
    init.assert_invariants();

    // Inductive hypothesis: arbitrary valid reachable state over full `u64` space.
    let cache_slab: u64 = kani::any();
    let cache_meta: u64 = kani::any();
    let cache_large: u64 = kani::any();
    let work_slab: u64 = kani::any();
    let write_buffer: u64 = kani::any();

    let s1 = cache_slab.checked_add(cache_meta);
    let s2 = s1.and_then(|v| v.checked_add(cache_large));
    let s3 = s2.and_then(|v| v.checked_add(work_slab));
    let s4 = s3.and_then(|v| v.checked_add(write_buffer));
    kani::assume(s4.is_some());
    let total_used = s4.unwrap();
    kani::assume(total_used <= total_budget);

    let mut m = BudgetModel {
        total_budget,
        slab_bytes,
        work_reserve,
        total_used,
        cache_slab,
        cache_meta,
        cache_large,
        work_slab,
        write_buffer,
    };

    // Inductive step: apply ANY of the 10 arbitrator operations.
    let op: u8 = kani::any();
    kani::assume(op < 10);
    match op {
        0 => {
            // try_claim_cache_slab
            if m.cache_used().saturating_add(m.slab_bytes) <= m.cache_target()
                && m.try_claim(m.slab_bytes)
            {
                m.cache_slab += m.slab_bytes;
                assert!(m.cache_used() <= m.cache_target());
            }
        }
        1 => {
            // return_cache_slab
            if m.cache_slab >= m.slab_bytes {
                m.cache_slab -= m.slab_bytes;
                m.total_used -= m.slab_bytes;
            }
        }
        2 => {
            // try_charge_cache_meta
            let delta: u64 = kani::any();
            if m.try_claim(delta) {
                m.cache_meta += delta;
            }
        }
        3 => {
            // release_cache_meta
            let delta: u64 = kani::any();
            kani::assume(delta <= m.cache_meta);
            m.cache_meta -= delta;
            m.total_used -= delta;
        }
        4 => {
            // try_claim_cache_large
            let bytes: u64 = kani::any();
            kani::assume(bytes > 0);
            if m.cache_used().saturating_add(bytes) <= m.cache_target() && m.try_claim(bytes) {
                m.cache_large += bytes;
                assert!(m.cache_used() <= m.cache_target());
            }
        }
        5 => {
            // release_cache_large
            let bytes: u64 = kani::any();
            kani::assume(bytes <= m.cache_large);
            m.cache_large -= bytes;
            m.total_used -= bytes;
        }
        6 => {
            // try_claim_work_slab
            if m.try_claim(m.slab_bytes) {
                m.work_slab += m.slab_bytes;
            }
        }
        7 => {
            // release_work_slab
            if m.work_slab >= m.slab_bytes {
                m.work_slab -= m.slab_bytes;
                m.total_used -= m.slab_bytes;
            }
        }
        8 => {
            // try_claim_write_buffer_slab
            if m.try_claim(m.slab_bytes) {
                m.write_buffer += m.slab_bytes;
            }
        }
        _ => {
            // release_write_buffer_slab
            if m.write_buffer >= m.slab_bytes {
                m.write_buffer -= m.slab_bytes;
                m.total_used -= m.slab_bytes;
            }
        }
    }
    m.assert_invariants();
}

/// Proof 3: `BloomView::view` + `may_contain` NEVER panic on ANY arbitrary untrusted byte buffer
/// of length `0..=25` (covering truncated headers, malformed `k`/`bits`, and valid 64/128-bit
/// filters) and ANY `distinct_keys` / `hash`.
#[kani::proof]
#[kani::unwind(32)]
fn kani_bloom_view_total_panic_free() {
    let raw: [u8; 25] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let distinct_keys: u64 = kani::any();
    let hash: u64 = kani::any();

    if let Ok(view) = BloomView::view(&raw[..len], distinct_keys) {
        assert!(view.k() >= 1 && view.k() <= 30);
        assert!(view.bits() >= 64 && view.bits() % 64 == 0);
        assert!(view.bits() >= distinct_keys);
        let _ = view.may_contain(hash);
    }
}

/// Proof 4: `BloomView` has ZERO false negatives for ANY pair of `u64` hashes `(h_a, h_b)` and ANY
/// `bits_per_key` in `1..=12` (`k in 1..=8`, covering RizzDB's production `bpk = 10` / `k = 7`)
/// on a 128-bit filter (2 `u64` words, 25 encoded bytes).
#[kani::proof]
#[kani::unwind(10)]
fn kani_bloom_zero_false_negatives() {
    let bpk: u32 = kani::any();
    kani::assume(bpk >= 1 && bpk <= 12);
    let k = probes_for(bpk);
    assert!(k >= 1 && k <= 8);

    let bits: u64 = 128; // 2 u64 words (power of 2 -> fast bit-vector `% 128`)
    let mut words = [0u64; 2];

    let h_a: u64 = kani::any();
    let h_b: u64 = kani::any();
    for h in [h_a, h_b] {
        let mut pos = h & 0xFFFF_FFFF;
        let hi = (h >> 32) | 1;
        for _ in 0..k {
            let b = pos & (bits - 1);
            let w = (b / 64) as usize;
            words[w] |= 1u64 << (b & 63);
            pos = pos.wrapping_add(hi);
        }
    }

    let mut encoded = [0u8; 25];
    encoded[0] = k;
    encoded[1..9].copy_from_slice(&bits.to_le_bytes());
    encoded[9..17].copy_from_slice(&words[0].to_le_bytes());
    encoded[17..25].copy_from_slice(&words[1].to_le_bytes());

    let view = BloomView::view(&encoded, 2).expect("valid encoded filter");
    assert!(view.may_contain(h_a));
    assert!(view.may_contain(h_b));
}

/// Proof 5: `RunHeader::view` and `RunFooter::view_checked` NEVER panic or overflow on ANY
/// arbitrary 64-byte input, `file_id`, or `file_len`, and guarantee section bounds when `Ok`.
#[kani::proof]
fn kani_run_header_and_footer_total_panic_free() {
    let raw: [u8; 64] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= 64);
    let file_id: u64 = kani::any();
    let file_len: u64 = kani::any();

    if let Ok(hdr) = RunHeader::view(&raw[..len]) {
        assert_eq!(hdr.magic, *b"RZRUN\0\0\x01");
    }

    if let Ok(footer) = RunFooter::view_checked(&raw[..len], file_id, file_len) {
        assert!(file_len >= 96);
        assert_eq!(footer.magic, *b"RZRF");
        assert_eq!(footer.file_id.get(), file_id);
        let footer_off = file_len - 64;
        assert!(footer.index_off.get() + u64::from(footer.index_len.get()) <= footer_off);
        assert!(footer.filter_off.get() + u64::from(footer.filter_len.get()) <= footer_off);
        assert!(footer.props_off.get() + u64::from(footer.props_len.get()) <= footer_off);
    }
}
