//! Synchronization primitives of the delta log: `std` normally, `loom` under `--cfg loom`.

#[cfg(loom)]
pub(crate) use loom::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU64, Ordering},
};
#[cfg(not(loom))]
pub(crate) use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU64, Ordering},
};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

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

/// A slot written at most once by the single writer, before the root that covers it is
/// published: `std::sync::OnceLock` normally, a mutex under loom. Public because the key log
/// also uses the delta log's discipline.
pub struct SetOnce<T> {
    #[cfg(not(loom))]
    cell: std::sync::OnceLock<T>,
    #[cfg(loom)]
    cell: loom::sync::Mutex<Option<T>>,
}

impl<T: Clone> Default for SetOnce<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> SetOnce<T> {
    /// An unset slot.
    pub fn new() -> Self {
        Self {
            #[cfg(not(loom))]
            cell: std::sync::OnceLock::new(),
            #[cfg(loom)]
            cell: loom::sync::Mutex::new(None),
        }
    }

    /// Sets the slot.
    ///
    /// # Panics
    ///
    /// Panics if the slot is already set (the writer sets each slot once).
    pub fn set(&self, value: T) {
        #[cfg(not(loom))]
        let fresh = self.cell.set(value).is_ok();
        #[cfg(loom)]
        let fresh = {
            let mut cell = self
                .cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let fresh = cell.is_none();
            *cell = Some(value);
            fresh
        };
        assert!(fresh, "a set-once slot is written once");
    }

    /// Calls `f` with the value, if set, without cloning it (used by the key log's tail scan to
    /// borrow entries instead of cloning each entry's `Arc`).
    pub fn with<R>(&self, f: impl FnOnce(Option<&T>) -> R) -> R {
        #[cfg(not(loom))]
        return f(self.cell.get());
        #[cfg(loom)]
        return f(self
            .cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref());
    }

    /// The value, if set.
    pub fn get(&self) -> Option<T> {
        #[cfg(not(loom))]
        return self.cell.get().cloned();
        #[cfg(loom)]
        return self
            .cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
    }
}
