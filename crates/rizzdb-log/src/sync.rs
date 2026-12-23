//! Synchronization primitives for `rizzdb-log`: `std` normally, `loom` under `--cfg loom`,
//! `shuttle` under `--cfg shuttle`.

#[cfg(loom)]
pub(crate) use loom::sync::{
    Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
#[cfg(all(shuttle, not(loom)))]
pub(crate) use shuttle::sync::{
    Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
#[cfg(not(any(loom, shuttle)))]
pub(crate) use std::sync::{
    Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

#[cfg(all(test, loom))]
pub(crate) fn check_model(
    name: &str,
    preemption_bound: usize,
    min_permutations: usize,
    f: impl Fn() + Sync + Send + 'static,
) -> usize {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(preemption_bound);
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
