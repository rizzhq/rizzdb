//! The engine's close (ADR-0039 decision 3): the `closed` flag and the **storage gate**.
//!
//! `Engine::drop` sets `closed`, then takes the gate's exclusive side and releases it at once
//! ([`CloseState::close`], a barrier), then stops the tasks and seals the WAL. Every storage,
//! help, checkpoint and maintenance entry point holds the gate's shared side
//! ([`CloseState::enter`]) for its whole step, so a step that started before the close finishes
//! before the barrier passes (and so before the seal), and one that acquires after it re-reads
//! `closed` and leaves. Holding the exclusive side across `stop_tasks` would deadlock: a task
//! blocked on the shared side behind the waiting writer is joined there.
//!
//! The gate is taken once per thread and engine: a thread-local depth counter per
//! `CloseState` (keyed by its address) marks a thread that holds that engine's gate, and a
//! nested entry point of the same engine (help → checkpoint, `maintain()` → storage step, a
//! checkpoint hook's commit with a help step) only counts. Re-acquiring would deadlock behind a
//! waiting writer (`std` read locks are writer-preferring), and the debug rank checker refuses
//! it. An entry point of **another** engine reached from inside a step takes that engine's
//! gate, so that engine's close waits for it too. An outermost acquisition is ranked
//! [`locks::rank::GATE`] (0), so debug builds check that no engine lock is held when it is
//! taken (another engine's gate, also rank 0, is allowed).

use std::cell::RefCell;

use rizzdb_core::{Error, Result};

use crate::locks;
use rizzdb_sync::locks::{RankGuard, ranked};
use rizzdb_sync::sync::{AtomicBool, Ordering, RwLock, RwLockReadGuard, read, write};

/// Per engine whose gate this thread holds (its `CloseState`'s address), how many of its entry
/// points the thread is inside; an engine with none has no entry. Short: a thread is inside at
/// most a few engines' steps at once.
type Depths = Vec<(usize, u32)>;

#[cfg(not(any(loom, shuttle)))]
// thread-local: the engine gates this thread holds (a property of the thread).
std::thread_local! {
    static GATE_DEPTH: RefCell<Depths> = const { RefCell::new(Vec::new()) };
}
#[cfg(loom)]
// thread-local: the engine gates this thread holds (a property of the thread).
loom::thread_local! {
    static GATE_DEPTH: RefCell<Depths> = RefCell::new(Vec::new());
}
#[cfg(all(shuttle, not(loom)))]
// thread-local: the engine gates this thread holds (a property of the thread).
shuttle::thread_local! {
    static GATE_DEPTH: RefCell<Depths> = const { RefCell::new(Vec::new()) };
}

/// This thread's depth in the engine keyed `key` (0: it does not hold that gate).
fn depth(key: usize) -> u32 {
    GATE_DEPTH.with(|d| {
        d.borrow()
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(0, |e| e.1)
    })
}

/// Adds one entry point of the engine keyed `key` to this thread's depths.
fn push(key: usize) {
    GATE_DEPTH.with(|d| {
        let mut d = d.borrow_mut();
        match d.iter_mut().find(|(k, _)| *k == key) {
            Some(e) => e.1 += 1,
            None => d.push((key, 1)),
        }
    });
}

/// Leaves one entry point of the engine keyed `key`.
fn pop(key: usize) {
    // `try_with`: a guard dropped during thread teardown records nothing.
    let _ = GATE_DEPTH.try_with(|d| {
        let mut d = d.borrow_mut();
        if let Some(i) = d.iter().position(|(k, _)| *k == key) {
            d[i].1 -= 1;
            if d[i].1 == 0 {
                d.swap_remove(i);
            }
        }
    });
}

/// The engine's lifecycle state: the `poisoned` flag, the `closed` flag, and the storage gate.
pub(crate) struct CloseState {
    /// Set once on an unrecoverable durability/commit failure (Release); read with Acquire.
    poisoned: AtomicBool,
    /// Set once by `Engine::drop` (Release), before the barrier; read with Acquire.
    closed: std::sync::Arc<AtomicBool>,
    /// The storage gate: shared by entry points, exclusive only for the close's barrier.
    gate: RwLock<()>,
    /// **Test only:** outermost acquisitions of the shared side.
    #[cfg(test)]
    outermost: std::sync::atomic::AtomicU64,
}

/// One entry point's hold of the storage gate: the shared side at the outermost entry point
/// of this thread, nothing (a depth count) at a nested one. Released when dropped.
#[must_use]
pub(crate) struct GateGuard<'a> {
    /// The engine's key (its `CloseState`'s address).
    key: usize,
    /// `Some` at the outermost entry point; dropped before the rank.
    _read: Option<RwLockReadGuard<'a, ()>>,
    _rank: Option<RankGuard>,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        pop(self.key);
    }
}

impl Default for CloseState {
    fn default() -> Self {
        Self {
            poisoned: AtomicBool::new(false),
            closed: std::sync::Arc::new(AtomicBool::new(false)),
            gate: RwLock::new(()),
            #[cfg(test)]
            outermost: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl std::fmt::Debug for CloseState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloseState")
            .field("poisoned", &self.is_poisoned())
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl CloseState {
    /// Whether the engine was poisoned (Acquire).
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// Marks the engine poisoned (Release).
    pub(crate) fn poison(&self) {
        self.poisoned.store(true, Ordering::Release);
    }

    /// Underlying poison flag for `PoisonOnUnwind` and `pipeline::Marks`.
    pub(crate) fn poison_flag(&self) -> &AtomicBool {
        &self.poisoned
    }

    /// Shared handle to the `closed` flag for `'static` background worker tasks.
    pub(crate) fn closed_flag(&self) -> std::sync::Arc<AtomicBool> {
        std::sync::Arc::clone(&self.closed)
    }

    /// Whether the engine was closed (Acquire).
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// This engine's key in the thread-local depths: its address, stable while a guard
    /// borrows it.
    fn key(&self) -> usize {
        std::ptr::from_ref(self) as usize
    }

    /// `Err(Closed)` once the engine was closed.
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_closed() {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    /// `Err(Poisoned)` if the engine was poisoned, `Err(Closed)` if it was closed.
    pub(crate) fn check_live(&self) -> Result<()> {
        if self.is_poisoned() {
            Err(Error::Poisoned)
        } else {
            self.check()
        }
    }

    /// Enters an entry point: `Err(Closed)` if the engine was closed. At this thread's
    /// outermost entry point of this engine it reads `closed`, takes the gate's shared side
    /// (never with an engine lock held: rank 0) and reads `closed` again, so a step either
    /// finishes before the close's barrier passes or does not start. A nested entry point of
    /// the same engine reads `closed` and only counts.
    pub(crate) fn enter(&self) -> Result<GateGuard<'_>> {
        self.check()?;
        let key = self.key();
        if depth(key) > 0 {
            push(key);
            return Ok(GateGuard {
                key,
                _read: None,
                _rank: None,
            });
        }
        let rank = ranked(locks::rank::GATE);
        let shared = read(&self.gate);
        if self.is_closed() {
            // The close's barrier may be waiting for this read lock: leave at once.
            drop(shared);
            drop(rank);
            return Err(Error::Closed);
        }
        push(key);
        #[cfg(test)]
        self.outermost
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(GateGuard {
            key,
            _read: Some(shared),
            _rank: Some(rank),
        })
    }

    /// **Test only:** how often an outermost entry point took the shared side.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn outermost_entries(&self) -> u64 {
        self.outermost.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the calling thread currently holds this engine's close gate.
    pub(crate) fn is_held_here(&self) -> bool {
        depth(self.key()) > 0
    }

    /// **Test only:** whether this thread holds this engine's gate (is inside one of its entry
    /// points).
    #[cfg(all(test, not(loom)))]
    pub(crate) fn held_here(&self) -> bool {
        self.is_held_here()
    }

    /// Asserts that the calling thread does not currently hold this engine's close gate.
    /// Calling `TaskHandle::stop()` while holding the shared side of the writer-preferring
    /// `RwLock` can 3-way deadlock with `Engine::close()` (waiting for the exclusive side) and
    /// a running task attempting to call `CloseState::enter()`.
    pub(crate) fn assert_not_held(&self) {
        debug_assert_eq!(
            depth(self.key()),
            0,
            "engine bug: TaskHandle::stop() called while holding CloseState::gate"
        );
    }

    /// The close (steps 1 and 2 of the algorithm): sets `closed`, then takes the gate's
    /// exclusive side and releases it at once. When it returns, every entry point that held
    /// the gate has left, and every later one sees `closed` and does nothing.
    pub(crate) fn close(&self) {
        debug_assert_eq!(
            depth(self.key()),
            0,
            "engine bug: the engine is closed from inside one of its own entry points"
        );
        self.closed.store(true, Ordering::Release);
        drop(write(&self.gate));
    }
}

#[cfg(all(test, loom))]
#[path = "close_loom.rs"]
mod loom_tests;

#[cfg(all(test, not(loom)))]
#[allow(clippy::unwrap_used, clippy::disallowed_methods)] // real threads race the close
#[path = "close_tests.rs"]
mod tests;
