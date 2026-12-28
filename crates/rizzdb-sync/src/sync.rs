//! Synchronization primitives: `std` normally, `loom` under `--cfg loom`, `shuttle` under
//! `--cfg shuttle`.

// `doc(hidden)`: the switch re-exports `std`'s, `loom`'s, and `shuttle`'s types under their own
// names; hidden, rustc and rustdoc keep naming them by their own paths once this module is
// another crate's.
#[cfg(loom)]
#[doc(hidden)]
pub use loom::sync::{
    Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};
#[cfg(all(shuttle, not(loom)))]
#[doc(hidden)]
pub use shuttle::sync::{
    Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};
#[cfg(not(any(loom, shuttle)))]
#[doc(hidden)]
pub use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};

/// Engine-level mutex/condvar switched to `shuttle::sync` under `--cfg shuttle` while staying
/// `std::sync` in normal and `--cfg loom` builds (so `loom` models remain isolated).
#[cfg(all(shuttle, not(loom)))]
#[doc(hidden)]
pub use shuttle::sync::{
    Condvar as EngineCondvar, Mutex as EngineMutex, MutexGuard as EngineMutexGuard,
    WaitTimeoutResult,
};
#[cfg(not(all(shuttle, not(loom))))]
#[doc(hidden)]
pub use std::sync::{
    Condvar as EngineCondvar, Mutex as EngineMutex, MutexGuard as EngineMutexGuard,
    WaitTimeoutResult,
};

/// Locks a mutex, ignoring std poisoning (the protected data stays consistent; see the spec's
/// "Locks" section).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Locks an [`EngineMutex`], ignoring poisoning.
#[doc(hidden)]
pub fn engine_lock<T>(m: &EngineMutex<T>) -> EngineMutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Read-locks, ignoring std poisoning (unpublished versions are invisible; see "Locks").
pub fn read<T>(l: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write-locks, ignoring std poisoning.
pub fn write<T>(l: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs a `loom::model::Builder`, counting explored interleavings across branches, asserting at
/// least `min_permutations` were explored, and reporting the count to stderr when `LOOM_LOG` is
/// set (`ADR-0011`).
#[cfg(loom)]
#[doc(hidden)]
pub fn check_builder(
    name: &str,
    builder: loom::model::Builder,
    min_permutations: usize,
    f: impl Fn() + Sync + Send + 'static,
) -> usize {
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = std::sync::Arc::clone(&count);
    builder.check(move || {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        f();
    });
    let explored = count.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        explored >= min_permutations,
        "loom {name}: explored {explored} interleavings < expected minimum {min_permutations}"
    );
    if std::env::var_os("LOOM_LOG").is_some() {
        eprintln!("loom {name}: {explored} interleavings");
    }
    explored
}

/// Runs a `loom` model with default `preemption_bound = Some(3)` and counts explored
/// interleavings via [`check_builder`].
#[cfg(loom)]
#[doc(hidden)]
pub fn check_model(
    name: &str,
    min_permutations: usize,
    f: impl Fn() + Sync + Send + 'static,
) -> usize {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    check_builder(name, builder, min_permutations, f)
}

/// Runs a `shuttle` test under a deterministic PCT scheduler (ADR-0011).
///
/// The seed defaults to a stable hash of `name` and can be overridden with `RIZZDB_SEED`
/// (exact reproduction); `SHUTTLE_ITERATIONS` overrides `iterations`; `SHUTTLE_LOG` prints
/// the seed and iteration count to stderr.
#[cfg(all(shuttle, not(loom)))]
#[doc(hidden)]
pub fn check_pct(
    name: &str,
    depth: usize,
    iterations: usize,
    f: impl Fn() + Sync + Send + 'static,
) {
    let seed = std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            // FNV-1a 64-bit hash so every test name gets a distinct, deterministic default seed.
            let mut h = 0xcbf2_9ce4_8422_2325_u64;
            for b in name.as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        });
    let iters = std::env::var("SHUTTLE_ITERATIONS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(iterations);
    let mut config = shuttle::Config::new();
    config.stack_size = 2 * 1024 * 1024;
    let scheduler = shuttle::scheduler::PctScheduler::new_from_seed(seed, depth, iters);
    let runner = shuttle::Runner::new(scheduler, config);
    runner.run(f);
    if std::env::var_os("SHUTTLE_LOG").is_some() {
        eprintln!("shuttle {name}: {iters} PCT(depth={depth}) schedules (seed={seed})");
    }
}
