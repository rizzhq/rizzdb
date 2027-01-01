//! Budget-scaled global and per-connection server session memory pool (`ADR-0113`, `docs/internals/memory-and-io.md`).
//!
//! Bounds aggregate idle-session state across all open connections (prepared statements, portal
//! parameters/detached ASTs, suspended portal results, and in-flight wire frame buffers) so
//! `max_connections` cannot multiply per-connection ceilings above the engine memory budget.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rizzdb_core::memory::MemoryManager;
use rizzdb_core::{Error, Result};
use rizzdb_query::{MemoryReservation, QueryMemoryPool};

use crate::protocol::session::{
    MAX_PORTAL_PARAMS_BYTES_PER_CONN, MAX_PORTAL_RESULT_BYTES_PER_CONN, MAX_PREPARED_BYTES_PER_CONN,
};
use crate::wire::MAX_MESSAGE_LEN;

/// Lower floor for auto-scaled global and per-connection session memory caps (64 KiB) so small
/// tight-budget tests still permit normal `Parse`/`Bind` handshakes.
pub(crate) const MIN_SESSION_POOL_BYTES: usize = 64 * 1024;

/// Upper ceiling for auto-scaled global session memory cap (256 MiB) on large hosts.
pub(crate) const MAX_AUTO_SESSION_POOL_BYTES: usize = 256 * 1024 * 1024;

/// Derived session memory ceilings computed from the engine budget and optional explicit limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionLimits {
    pub(crate) global_limit: usize,
    pub(crate) per_conn_limit: usize,
    pub(crate) max_message_len: usize,
}

/// Computes budget-scaled global session cap, per-connection cap, and wire frame ceiling.
///
/// - Auto global cap = `min(query_cap / 2, total_budget / 8)` (or `min(query_cap, total_budget / 8)`
///   on single-connection servers where `max_connections == Some(1)`) clamped to `[64 KiB, 256 MiB]`
///   and never exceeding `query_cap`.
/// - Explicit `session_memory_limit` overrides the auto cap (clamped to `[1, query_cap]`).
/// - Per-connection cap = `global_limit / max_connections.clamp(1, 4)` (4 when `max_connections`
///   is `None` or `>= 4`), clamped to `[min(64 KiB, global_limit), global_limit]`, and individual
///   per-category constants (`4 MiB` prepared, `16 MiB` params/results) are further clamped to
///   `per_conn_limit`.
/// - Wire frame ceiling = `min(MAX_MESSAGE_LEN, global_limit)`.
pub(crate) fn compute_session_limits(
    total_budget: usize,
    query_share: usize,
    query_pool_limit: Option<usize>,
    explicit_session_limit: Option<usize>,
    max_connections: Option<usize>,
) -> SessionLimits {
    let query_cap = query_pool_limit
        .map_or(query_share, |l| l.min(query_share))
        .max(1);
    let single_conn = max_connections == Some(1);
    let global_limit = match explicit_session_limit {
        Some(explicit) => explicit.max(1).min(query_cap),
        None => {
            let share_cap = if single_conn {
                query_cap
            } else {
                query_cap / 2
            };
            let auto = share_cap
                .min(total_budget / 8)
                .clamp(MIN_SESSION_POOL_BYTES, MAX_AUTO_SESSION_POOL_BYTES);
            auto.min(query_cap)
        }
    };
    let conn_divisor = max_connections.map_or(4, |n| n.clamp(1, 4));
    let per_conn_limit = (global_limit / conn_divisor)
        .max(MIN_SESSION_POOL_BYTES)
        .min(global_limit);
    let max_message_len = MAX_MESSAGE_LEN.min(global_limit);
    SessionLimits {
        global_limit,
        per_conn_limit,
        max_message_len,
    }
}

/// Shared budget-scaled session memory pool enforcing global and per-connection caps while
/// accounting live bytes into `MemoryManager(MemoryClass::Query)` via its backing `QueryMemoryPool`.
pub(crate) struct SessionMemoryPool {
    used: AtomicUsize,
    limits: SessionLimits,
    /// Equals the server's `query_pool` when configured, or a dedicated manager-backed
    /// `QueryMemoryPool` when `query_pool` is `None`.
    backing: Arc<QueryMemoryPool>,
}

impl SessionMemoryPool {
    /// Creates a new [`SessionMemoryPool`] derived from `mem_mgr`, optional `query_pool`,
    /// optional explicit `session_memory_limit`, and `max_connections`.
    pub(crate) fn new(
        mem_mgr: Arc<MemoryManager>,
        query_pool: Option<Arc<QueryMemoryPool>>,
        explicit_session_limit: Option<usize>,
        max_connections: Option<usize>,
    ) -> Arc<Self> {
        let total_budget = usize::try_from(mem_mgr.total_budget()).unwrap_or(usize::MAX);
        let query_share = usize::try_from(mem_mgr.shares().query).unwrap_or(usize::MAX);
        let limits = compute_session_limits(
            total_budget,
            query_share,
            query_pool.as_ref().map(|p| p.limit()),
            explicit_session_limit,
            max_connections,
        );
        let backing = match query_pool {
            Some(pool) => pool,
            None => QueryMemoryPool::with_manager(limits.global_limit, mem_mgr),
        };
        Arc::new(Self {
            used: AtomicUsize::new(0),
            limits,
            backing,
        })
    }

    #[inline]
    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn limit(&self) -> usize {
        self.limits.global_limit
    }

    #[inline]
    pub(crate) fn remaining(&self) -> usize {
        self.limits.global_limit.saturating_sub(self.used())
    }

    #[inline]
    pub(crate) fn per_conn_limit(&self) -> usize {
        self.limits.per_conn_limit
    }

    #[inline]
    pub(crate) fn max_prepared_bytes_per_conn(&self) -> usize {
        MAX_PREPARED_BYTES_PER_CONN.min(self.limits.per_conn_limit)
    }

    #[inline]
    pub(crate) fn max_portal_params_bytes_per_conn(&self) -> usize {
        MAX_PORTAL_PARAMS_BYTES_PER_CONN.min(self.limits.per_conn_limit)
    }

    #[inline]
    pub(crate) fn max_portal_result_bytes_per_conn(&self) -> usize {
        MAX_PORTAL_RESULT_BYTES_PER_CONN.min(self.limits.per_conn_limit)
    }

    #[inline]
    pub(crate) fn max_message_len(&self) -> usize {
        self.limits.max_message_len
    }

    #[inline]
    pub(crate) fn backing(&self) -> &Arc<QueryMemoryPool> {
        &self.backing
    }

    /// Atomically reserves `bytes` against `self.used` / `self.limits.global_limit` ONLY
    /// (without touching `backing`). Used for structures like `WireFrame` whose `TrackedBuf`
    /// already charges `self.backing()` directly.
    pub(crate) fn reserve_slot(self: &Arc<Self>, bytes: usize) -> Result<SessionPoolSlot> {
        if bytes > 0 {
            self.try_add_used(bytes)?;
        }
        Ok(SessionPoolSlot {
            pool: Arc::clone(self),
            bytes,
        })
    }

    /// Reserves `bytes` against both the global session cap and the backing `QueryMemoryPool`
    /// (`MemoryClass::Query`). Rolls back cleanly on any error.
    pub(crate) fn reserve(self: &Arc<Self>, bytes: usize) -> Result<SessionReservation> {
        let slot = self.reserve_slot(bytes)?;
        let backing = if bytes > 0 {
            Some(self.backing.reserve(bytes)?)
        } else {
            None
        };
        Ok(SessionReservation { slot, backing })
    }

    /// Adopts an existing `backing` [`MemoryReservation`] (for example from a query `ResultSet`
    /// transitioning into a suspended portal) into a [`SessionReservation`] without double-charging
    /// `QueryMemoryPool`, or allocates a fresh backing reservation when `existing` is `None`.
    pub(crate) fn adopt_or_reserve(
        self: &Arc<Self>,
        existing: Option<MemoryReservation>,
        bytes: usize,
    ) -> Result<SessionReservation> {
        let slot = self.reserve_slot(bytes)?;
        let backing = match existing {
            Some(mut mem) => {
                mem.resize(bytes)?;
                Some(mem)
            }
            None if bytes > 0 => Some(self.backing.reserve(bytes)?),
            None => None,
        };
        Ok(SessionReservation { slot, backing })
    }

    fn try_add_used(&self, delta: usize) -> Result<()> {
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            let next = match cur.checked_add(delta) {
                Some(n) if n <= self.limits.global_limit => n,
                _ => {
                    return Err(Error::MemoryBudgetExceeded {
                        used: cur.saturating_add(delta),
                        budget: self.limits.global_limit,
                    });
                }
            };
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn sub_used(&self, delta: usize) {
        if delta > 0 {
            self.used.fetch_sub(delta, Ordering::AcqRel);
        }
    }
}

/// RAII reservation tracking `bytes` against [`SessionMemoryPool::used`] only (for callers whose
/// payload buffer already charges [`SessionMemoryPool::backing`] directly, e.g. `TrackedBuf`).
pub(crate) struct SessionPoolSlot {
    pool: Arc<SessionMemoryPool>,
    bytes: usize,
}

impl SessionPoolSlot {
    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Atomically adjusts this slot's reserved bytes up or down against `global_limit`.
    pub(crate) fn resize(&mut self, new_bytes: usize) -> Result<()> {
        if new_bytes > self.bytes {
            let delta = new_bytes - self.bytes;
            self.pool.try_add_used(delta)?;
            self.bytes = new_bytes;
        } else if new_bytes < self.bytes {
            let delta = self.bytes - new_bytes;
            self.pool.sub_used(delta);
            self.bytes = new_bytes;
        }
        Ok(())
    }
}

impl Drop for SessionPoolSlot {
    fn drop(&mut self) {
        self.pool.sub_used(self.bytes);
        self.bytes = 0;
    }
}

/// Full RAII session reservation enforcing both [`SessionMemoryPool`] global cap and
/// `MemoryClass::Query` accounting via the pool's backing [`QueryMemoryPool`].
pub(crate) struct SessionReservation {
    slot: SessionPoolSlot,
    backing: Option<MemoryReservation>,
}

impl SessionReservation {
    #[inline]
    pub(crate) fn bytes(&self) -> usize {
        self.slot.bytes()
    }

    /// Resizes both the session slot and the backing `QueryMemoryPool` reservation atomically
    /// (rolling back on error so neither counter leaks or diverges).
    pub(crate) fn resize(&mut self, new_bytes: usize) -> Result<()> {
        let old_bytes = self.slot.bytes;
        if new_bytes == old_bytes {
            return Ok(());
        }
        if new_bytes > old_bytes {
            self.slot.resize(new_bytes)?;
            let backing_res = match self.backing.as_mut() {
                Some(mem) => mem.resize(new_bytes),
                None => match self.slot.pool.backing.reserve(new_bytes) {
                    Ok(mem) => {
                        self.backing = Some(mem);
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
            };
            if let Err(err) = backing_res {
                let _ = self.slot.resize(old_bytes);
                return Err(err);
            }
        } else {
            let _ = self.slot.resize(new_bytes);
            if new_bytes == 0 {
                self.backing = None;
            } else if let Some(mem) = self.backing.as_mut() {
                let _ = mem.resize(new_bytes);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_limits_scale_across_container_and_host_budgets() {
        // Default 256 MiB engine budget (32 MiB query share, 32 MiB query pool).
        let def = compute_session_limits(256 << 20, 32 << 20, Some(32 << 20), None, Some(128));
        assert_eq!(def.global_limit, 16 << 20);
        assert_eq!(def.per_conn_limit, 4 << 20);
        assert_eq!(def.max_message_len, 16 << 20);

        // Tight 64 MiB container budget (8 MiB query share).
        let small = compute_session_limits(64 << 20, 8 << 20, Some(8 << 20), None, Some(128));
        assert_eq!(small.global_limit, 4 << 20);
        assert_eq!(small.per_conn_limit, 1 << 20);
        assert_eq!(small.max_message_len, 4 << 20);

        // Tiny tight-budget test (16 MiB engine, 96 KiB query pool).
        let tiny = compute_session_limits(16 << 20, 2 << 20, Some(96 << 10), None, Some(128));
        assert_eq!(tiny.global_limit, 64 << 10);
        assert_eq!(tiny.per_conn_limit, 64 << 10);
        assert_eq!(tiny.max_message_len, 64 << 10);

        // Very tight query pool below 64 KiB floor still never exceeds query_cap.
        let micro = compute_session_limits(16 << 20, 2 << 20, Some(32 << 10), None, Some(128));
        assert_eq!(micro.global_limit, 32 << 10);
        assert_eq!(micro.per_conn_limit, 32 << 10);
        assert_eq!(micro.max_message_len, 32 << 10);

        // Single-connection server uses full query_cap without 1/4 artificial division.
        let single = compute_session_limits(256 << 20, 32 << 20, Some(512 << 10), None, Some(1));
        assert_eq!(single.global_limit, 512 << 10);
        assert_eq!(single.per_conn_limit, 512 << 10);

        // Large 16 GiB host caps auto global session pool at 256 MiB and frame at 16 MiB.
        let large = compute_session_limits(16 << 30, 2 << 30, Some(2 << 30), None, Some(128));
        assert_eq!(large.global_limit, MAX_AUTO_SESSION_POOL_BYTES);
        assert_eq!(large.per_conn_limit, 64 << 20);
        assert_eq!(large.max_message_len, MAX_MESSAGE_LEN);

        // Explicit override clamps to query_cap.
        let ovr = compute_session_limits(
            256 << 20,
            32 << 20,
            Some(4 << 20),
            Some(256 << 10),
            Some(128),
        );
        assert_eq!(ovr.global_limit, 256 << 10);
        assert_eq!(ovr.per_conn_limit, 64 << 10);
        assert_eq!(ovr.max_message_len, 256 << 10);
    }

    #[test]
    fn session_reservation_enforces_global_cap_and_rolls_back_on_error() {
        let mgr = MemoryManager::new(16 << 20);
        let qp = QueryMemoryPool::with_manager(256 << 10, Arc::clone(&mgr));
        let sp = SessionMemoryPool::new(
            Arc::clone(&mgr),
            Some(Arc::clone(&qp)),
            Some(128 << 10),
            Some(128),
        );

        let mut r1 = sp.reserve(80 << 10).unwrap();
        assert_eq!(sp.used(), 80 << 10);
        assert_eq!(qp.used(), 80 << 10);

        // Second reservation exceeding global_limit (80 + 64 = 144 > 128) rejects cleanly.
        let err = sp.reserve(64 << 10).err().expect("must fail");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(sp.used(), 80 << 10);
        assert_eq!(qp.used(), 80 << 10);

        // Resize rollback when backing query pool is exhausted by an active query.
        let _active_query = qp.reserve(160 << 10).unwrap(); // qp now at 240 KiB / 256 KiB
        let err = r1.resize(120 << 10).expect_err("backing must fail");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(r1.bytes(), 80 << 10);
        assert_eq!(sp.used(), 80 << 10);
        assert_eq!(qp.used(), 240 << 10);

        drop(_active_query);
        r1.resize(120 << 10).unwrap();
        assert_eq!(sp.used(), 120 << 10);
        assert_eq!(qp.used(), 120 << 10);

        // Adopt existing query reservation without double-charging `qp`.
        let q_res = qp.reserve(8 << 10).unwrap();
        assert_eq!(qp.used(), 128 << 10);
        let adopted = sp.adopt_or_reserve(Some(q_res), 8 << 10).unwrap();
        assert_eq!(sp.used(), 128 << 10);
        assert_eq!(qp.used(), 128 << 10);

        drop(adopted);
        drop(r1);
        assert_eq!(sp.used(), 0);
        assert_eq!(qp.used(), 0);
    }
}
