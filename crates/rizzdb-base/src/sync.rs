//! Synchronization primitives: `std` normally, `loom` under `--cfg loom`.

// `doc(hidden)`: the switch re-exports `std`'s and `loom`'s types under their own names; hidden,
// rustc and rustdoc keep naming them by their own paths once this module is another crate's.
#[cfg(loom)]
#[doc(hidden)]
pub use loom::sync::{
    Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};
#[cfg(not(loom))]
#[doc(hidden)]
pub use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
    atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
};

/// Locks a mutex, ignoring std poisoning (the protected data stays consistent; see the spec's
/// "Locks" section).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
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
