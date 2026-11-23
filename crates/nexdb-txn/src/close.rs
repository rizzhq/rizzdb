//! The engine's close (Phase 26 spec, "Close"; ADR 0039 decision 3): the `closed` flag and the
//! **storage gate**.
//!
//! `Engine::drop` sets `closed`, then takes the gate's exclusive side and releases it at once
//! ([`CloseState::close`], a barrier), then stops the tasks and seals the WAL. Every storage,
//! help, checkpoint and maintenance entry point holds the gate's shared side
//! ([`CloseState::enter`]) for its whole step, so a step that started before the close finishes
//! before the barrier passes (and so before the seal), and one that acquires after it re-reads
//! `closed` and leaves. Holding the exclusive side across `stop_tasks` would deadlock: a task
//! blocked on the shared side behind the waiting writer is joined there (round 3 H1).
//!
//! The gate is taken once per thread (round 3 M1): a thread-local depth counter marks a thread
//! that holds it, and a nested entry point (help → checkpoint, `maintain()` → storage step,
//! a checkpoint hook's commit with a help step) only counts. Re-acquiring would deadlock behind
//! a waiting writer (`std` read locks are writer-preferring), and the debug rank checker refuses
//! it. An outermost acquisition is ranked [`locks::rank::GATE`] (0), so debug builds check that
//! no engine lock is held when it is taken.

use std::cell::Cell;

use nexdb_core::{Error, Result};

use crate::locks;
use crate::sync::{AtomicBool, Ordering, RwLock, RwLockReadGuard, read, write};

#[cfg(not(loom))]
std::thread_local! {
    /// How many entry points this thread is inside (0: it does not hold the gate).
    static GATE_DEPTH: Cell<u32> = const { Cell::new(0) };
}
#[cfg(loom)]
loom::thread_local! {
    static GATE_DEPTH: Cell<u32> = Cell::new(0);
}

/// The close's state: the `closed` flag and the storage gate.
pub(crate) struct CloseState {
    /// Set once by `Engine::drop` (Release), before the barrier; read with Acquire.
    closed: AtomicBool,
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
    /// `Some` at the outermost entry point; dropped before the rank.
    _read: Option<RwLockReadGuard<'a, ()>>,
    _rank: Option<locks::RankGuard>,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        GATE_DEPTH.with(|d| d.set(d.get() - 1));
    }
}

impl Default for CloseState {
    fn default() -> Self {
        Self {
            closed: AtomicBool::new(false),
            gate: RwLock::new(()),
            #[cfg(test)]
            outermost: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl std::fmt::Debug for CloseState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloseState")
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl CloseState {
    /// Whether the engine was closed (Acquire).
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// `Err(Closed)` once the engine was closed.
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_closed() {
            Err(Error::Closed)
        } else {
            Ok(())
        }
    }

    /// Enters an entry point: `Err(Closed)` if the engine was closed. At the outermost entry
    /// point of this thread it reads `closed`, takes the gate's shared side (never with an
    /// engine lock held: rank 0) and reads `closed` again, so a step either finishes before
    /// the close's barrier passes or does not start. A nested entry point reads `closed` and
    /// only counts.
    pub(crate) fn enter(&self) -> Result<GateGuard<'_>> {
        self.check()?;
        if GATE_DEPTH.with(Cell::get) > 0 {
            GATE_DEPTH.with(|d| d.set(d.get() + 1));
            return Ok(GateGuard {
                _read: None,
                _rank: None,
            });
        }
        let rank = locks::ranked(locks::rank::GATE);
        let shared = read(&self.gate);
        if self.is_closed() {
            // The close's barrier may be waiting for this read lock: leave at once.
            drop(shared);
            drop(rank);
            return Err(Error::Closed);
        }
        GATE_DEPTH.with(|d| d.set(1));
        #[cfg(test)]
        self.outermost
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(GateGuard {
            _read: Some(shared),
            _rank: Some(rank),
        })
    }

    /// **Test only:** how often an outermost entry point took the shared side.
    #[cfg(test)]
    pub(crate) fn outermost_entries(&self) -> u64 {
        self.outermost.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// **Test only:** whether this thread holds the gate (is inside an entry point).
    #[cfg(test)]
    pub(crate) fn held_here() -> bool {
        GATE_DEPTH.with(Cell::get) > 0
    }

    /// The close (steps 1 and 2 of the algorithm): sets `closed`, then takes the gate's
    /// exclusive side and releases it at once. When it returns, every entry point that held
    /// the gate has left, and every later one sees `closed` and does nothing.
    pub(crate) fn close(&self) {
        debug_assert_eq!(
            GATE_DEPTH.with(Cell::get),
            0,
            "engine bug: the engine is closed from inside one of its entry points"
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
