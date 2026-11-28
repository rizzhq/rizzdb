//! Synchronization primitives: `std` normally, `loom` under `--cfg loom` (Phase 2 spec, Q3).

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
