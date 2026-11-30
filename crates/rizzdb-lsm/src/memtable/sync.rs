//! Synchronization primitives of the delta log: `std` normally, `loom` under `--cfg loom`
//! (Phase 11 spec, "Delta log").

#[cfg(loom)]
pub(super) use loom::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(loom))]
pub(super) use std::sync::atomic::{AtomicU64, Ordering};

/// A slot written at most once by the single writer, before the root that covers it is
/// published: `std::sync::OnceLock` normally, a mutex under loom. Public since Phase 13b (the
/// key log of `rizzdb-lsm` uses the delta log's discipline).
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

    /// `f` of the value, if set, without cloning it (Phase 23 item 13b: the key log's tail
    /// scan of a point read borrowed instead of cloning each entry's `Arc`).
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
