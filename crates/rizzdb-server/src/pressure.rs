//! Server-level memory-pressure watchdog, active-query memory registry, and typed cancellation
//! reasons (`ADR-0120`).
//!
//! Combines live allocator usage (`CountingAlloc` or `MemoryManager::total_used`) with
//! non-reclaimable OS/cgroup working-set bytes (`memory.current - inactive_file` on cgroup v2,
//! `memory.usage_in_bytes - total_inactive_file` on cgroup v1, or `RssAnon` fallback) across
//! three hysteresis-guarded degradation tiers:
//! 1. **Soft** (`>= 80%` of soft limit): reclaim caches + trim arbitrator free-list.
//! 2. **High** (`>= 90%` of soft limit): reject new queries with SQLSTATE `53200` while letting
//!    `COMMIT`/`ROLLBACK`/`DISCARD`/`DEALLOCATE` control commands release session state.
//! 3. **Critical** (`>= 100%` of soft limit): cancel the single heaviest active query whose live
//!    memory is at least `min_cancel_bytes` with SQLSTATE `53200`, rate-limited by a cooldown so
//!    one victim unwinds before another is selected and retained allocator arenas over tiny/idle
//!    queries can never trigger a cancellation spiral.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rizzdb_core::{Error, FxMap, MemoryManager, QueryAllocScope, QueryAllocStats};
use rizzdb_query::Statement;

use crate::system::SystemTelemetry;

/// Typed reason explaining why a connection's active statement was cancelled (`ADR-0120`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CancelReason {
    /// No cancellation active.
    #[default]
    None = 0,
    /// PostgreSQL `CancelRequest` or server shutdown (`57014`).
    UserRequest = 1,
    /// Statement exceeded `statement_timeout` (`57014`).
    StatementTimeout = 2,
    /// Memory-pressure watchdog cancelled the heaviest active query (`53200`).
    MemoryPressure = 3,
}

impl CancelReason {
    /// Decodes a [`CancelReason`] from its `u8` representation (unknown values map to `None`).
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::UserRequest,
            2 => Self::StatementTimeout,
            3 => Self::MemoryPressure,
            _ => Self::None,
        }
    }

    /// PostgreSQL SQLSTATE corresponding to this cancellation reason.
    #[must_use]
    pub const fn sqlstate(self) -> &'static str {
        match self {
            Self::MemoryPressure => "53200",
            Self::None | Self::UserRequest | Self::StatementTimeout => "57014",
        }
    }

    /// User-facing PostgreSQL error message for this cancellation reason.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MemoryPressure => "canceling statement due to server memory pressure",
            Self::StatementTimeout => "canceling statement due to statement timeout",
            Self::None | Self::UserRequest => "canceling statement due to user request",
        }
    }

    /// Converts this server [`CancelReason`] into the shared [`rizzdb_core::CancelKind`].
    #[must_use]
    pub const fn to_cancel_kind(self) -> rizzdb_core::CancelKind {
        match self {
            Self::MemoryPressure => rizzdb_core::CancelKind::MemoryPressure,
            Self::StatementTimeout => rizzdb_core::CancelKind::StatementTimeout,
            Self::None | Self::UserRequest => rizzdb_core::CancelKind::UserRequest,
        }
    }

    /// Builds a typed [`Error::QueryCancelled`] carrying both the kind and message.
    #[must_use]
    pub fn to_error(self) -> Error {
        Error::QueryCancelled {
            kind: self.to_cancel_kind(),
            reason: self.message().to_owned(),
        }
    }
}

/// Shared cancellation flag paired with a synchronized [`CancelReason`] and optional wake hook so
/// `CancelRequest`, `statement_timeout`, and the memory-pressure watchdog preserve exact SQLSTATEs
/// and can wake suspended streaming portals immediately.
#[derive(Clone)]
pub(crate) struct CancelSlot {
    flag: Arc<AtomicBool>,
    // lock: leaf — synchronizes reason + flag updates so trigger() and reset() never diverge
    reason: Arc<Mutex<CancelReason>>,
    on_cancel: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl std::fmt::Debug for CancelSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelSlot")
            .field("is_set", &self.is_set())
            .field("reason", &self.reason())
            .field("has_hook", &self.on_cancel.is_some())
            .finish()
    }
}

impl CancelSlot {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            // lock: leaf — synchronizes reason + flag updates
            reason: Arc::new(Mutex::new(CancelReason::None)),
            on_cancel: None,
        }
    }

    #[must_use]
    pub(crate) fn with_on_cancel(hook: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            // lock: leaf — synchronizes reason + flag updates
            reason: Arc::new(Mutex::new(CancelReason::None)),
            on_cancel: Some(hook),
        }
    }

    /// Underlying `AtomicBool` wired into `rizzdb_query::Statement::with_cancel_flag`.
    #[must_use]
    pub(crate) fn flag(&self) -> &Arc<AtomicBool> {
        &self.flag
    }

    /// Returns `true` if cancellation has been requested.
    #[must_use]
    pub(crate) fn is_set(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Returns the first recorded [`CancelReason`].
    #[must_use]
    pub(crate) fn reason(&self) -> CancelReason {
        *self.reason.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Atomically records `reason` (first non-`None` wins) and sets `flag = true`, returning any
    /// wake hook to invoke outside caller locks.
    pub(crate) fn mark_triggered(
        &self,
        reason: CancelReason,
    ) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let mut guard = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == CancelReason::None {
            *guard = reason;
        }
        self.flag.store(true, Ordering::Release);
        drop(guard);
        self.on_cancel.clone()
    }

    /// Triggers cancellation with `reason` (first non-`None` reason wins) and runs any wake hook.
    pub(crate) fn trigger(&self, reason: CancelReason) {
        if let Some(hook) = self.mark_triggered(reason) {
            hook();
        }
    }

    /// Atomically clears cancellation state between protocol requests.
    pub(crate) fn reset(&self) {
        let mut guard = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        *guard = CancelReason::None;
        self.flag.store(false, Ordering::Release);
    }
}

/// Discrete memory-pressure degradation tier (`ADR-0120`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PressureLevel {
    /// Working set and live heap are comfortably below soft threshold.
    #[default]
    Normal = 0,
    /// Soft pressure (`>= 80%` enter / `< 75%` exit): reclaim caches and trim free-list.
    Soft = 1,
    /// High pressure (`>= 90%` enter / `< 85%` exit): reject new non-control queries (`53200`).
    High = 2,
    /// Critical pressure (`>= 100%` enter / `< 95%` exit): cancel heaviest active query (`53200`).
    Critical = 3,
}

impl PressureLevel {
    /// Decodes a [`PressureLevel`] from its `u8` representation (unknown values map to `Normal`).
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Soft,
            2 => Self::High,
            3 => Self::Critical,
            _ => Self::Normal,
        }
    }

    /// Stable lowercase label for `/metrics.json` and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Soft => "soft",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// One memory-pressure observation combining live allocator bytes and non-reclaimable OS/cgroup
/// working-set bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryPressureSample {
    /// Live allocated heap bytes (`CountingAlloc::live()` or `MemoryManager::total_used()`).
    pub live_allocated_bytes: u64,
    /// Non-reclaimable OS/cgroup working-set bytes (`memory.current - inactive_file`,
    /// `memory.usage_in_bytes - total_inactive_file`, or `RssAnon`).
    pub os_working_set_bytes: u64,
}

impl MemoryPressureSample {
    /// Effective pressure (`max(live_allocated_bytes, os_working_set_bytes)`).
    #[must_use]
    pub const fn effective_bytes(self) -> u64 {
        if self.live_allocated_bytes >= self.os_working_set_bytes {
            self.live_allocated_bytes
        } else {
            self.os_working_set_bytes
        }
    }
}

/// Injectable pressure sampler hook for deterministic testing of the watchdog state machine.
pub type PressureSampleProvider = Arc<dyn Fn() -> MemoryPressureSample + Send + Sync>;

/// Configuration for the `rizzdb-server` background memory-pressure watchdog (`ADR-0120`).
#[derive(Clone)]
pub struct MemoryPressureConfig {
    /// Soft memory ceiling (Critical enters at `100%`, High at `90%`, Soft at `80%`, with a 5%
    /// downward hysteresis band on every tier).
    pub soft_limit_bytes: u64,
    /// Minimum live query memory required before a query is eligible for Critical-tier
    /// cancellation (prevents cancelling idle/tiny queries when retained allocator arenas keep
    /// OS working-set elevated).
    pub min_cancel_bytes: u64,
    /// Minimum interval between consecutive Critical-tier query cancellations so one victim
    /// unwinds and releases memory before another is selected.
    pub cancel_cooldown: Duration,
    /// Minimum interval between consecutive Soft-tier cache-reclaim / free-list-trim passes.
    pub evict_cooldown: Duration,
    /// Watchdog polling period.
    pub poll_interval: Duration,
    /// Optional deterministic sample provider overriding OS/allocator probes (tests).
    pub sample_provider: Option<PressureSampleProvider>,
}

impl std::fmt::Debug for MemoryPressureConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryPressureConfig")
            .field("soft_limit_bytes", &self.soft_limit_bytes)
            .field("min_cancel_bytes", &self.min_cancel_bytes)
            .field("cancel_cooldown", &self.cancel_cooldown)
            .field("evict_cooldown", &self.evict_cooldown)
            .field("poll_interval", &self.poll_interval)
            .field("has_sample_provider", &self.sample_provider.is_some())
            .finish()
    }
}

impl MemoryPressureConfig {
    /// Derives conservative production defaults anchored to `soft_limit_bytes`.
    #[must_use]
    pub fn from_soft_limit(soft_limit_bytes: u64) -> Self {
        let sixteenth = soft_limit_bytes / 16;
        let min_cancel_bytes = sixteenth
            .min(1024 * 1024)
            .max((64 * 1024).min(soft_limit_bytes));
        Self {
            soft_limit_bytes,
            min_cancel_bytes,
            cancel_cooldown: Duration::from_millis(250),
            evict_cooldown: Duration::from_millis(100),
            poll_interval: Duration::from_millis(50),
            sample_provider: None,
        }
    }

    fn pct(&self, num: u64) -> u64 {
        ((self.soft_limit_bytes as u128 * num as u128) / 100) as u64
    }

    fn soft_exit_bytes(&self) -> u64 {
        self.pct(75)
    }

    /// Computes the next [`PressureLevel`] from `current` and `effective_bytes` using a 5%
    /// downward hysteresis band on every tier boundary.
    #[must_use]
    pub fn next_level(&self, current: PressureLevel, effective_bytes: u64) -> PressureLevel {
        if self.soft_limit_bytes == 0 || effective_bytes == 0 {
            return PressureLevel::Normal;
        }
        let soft_enter = self.pct(80);
        let soft_exit = self.pct(75);
        let high_enter = self.pct(90);
        let high_exit = self.pct(85);
        let crit_enter = self.soft_limit_bytes;
        let crit_exit = self.pct(95);

        if effective_bytes >= crit_enter {
            return PressureLevel::Critical;
        }
        if current == PressureLevel::Critical && effective_bytes >= crit_exit {
            return PressureLevel::Critical;
        }
        if effective_bytes >= high_enter {
            return PressureLevel::High;
        }
        if current >= PressureLevel::High && effective_bytes >= high_exit {
            return PressureLevel::High;
        }
        if effective_bytes >= soft_enter {
            return PressureLevel::Soft;
        }
        if current >= PressureLevel::Soft && effective_bytes >= soft_exit {
            return PressureLevel::Soft;
        }
        PressureLevel::Normal
    }
}

/// Snapshot of watchdog state and monotonic counters for `/metrics`, `/metrics.json`, and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryPressureSnapshot {
    /// Latest observed non-reclaimable working-set bytes (or `0` when unavailable).
    pub working_set_bytes: u64,
    /// Current pressure tier.
    pub level: PressureLevel,
    /// Number of currently executing queries registered with the watchdog.
    pub active_queries: usize,
    /// Cumulative Soft/High/Critical cache eviction + free-list trim passes.
    pub evictions_total: u64,
    /// Cumulative new-query admission rejections under High/Critical pressure (`53200`).
    pub rejections_total: u64,
    /// Cumulative heaviest-query cancellations under Critical pressure (`53200`).
    pub cancellations_total: u64,
}

struct ActiveQueryEntry {
    pid: u32,
    cancel: CancelSlot,
    statement: Arc<Statement>,
    alloc_stats: Arc<QueryAllocStats>,
    /// Dynamic extra bytes attributed to this active execution (e.g., retained `StreamingPortal`
    /// output batch held on the connection thread after the producer drains).
    extra_bytes: Arc<AtomicU64>,
}

impl ActiveQueryEntry {
    fn live_bytes(&self) -> u64 {
        let pool_live = self.statement.charged() as u64;
        let alloc_live = self.alloc_stats.snapshot().live_bytes.max(0) as u64;
        pool_live
            .max(alloc_live)
            .saturating_add(self.extra_bytes.load(Ordering::Acquire))
    }
}

/// Registry of currently executing queries keyed by monotonic query ID, enabling O(active queries)
/// heaviest-query selection without touching the engine core (`ADR-0120`).
#[derive(Default)]
pub(crate) struct ActiveQueryRegistry {
    next_id: AtomicU64,
    // lock: leaf — active executing query map (query_id -> live memory attribution + cancel slot)
    entries: Mutex<FxMap<u64, ActiveQueryEntry>>,
}

impl ActiveQueryRegistry {
    pub(crate) fn register(
        &self,
        pid: u32,
        cancel: CancelSlot,
        statement: Arc<Statement>,
        alloc_stats: Arc<QueryAllocStats>,
        extra_bytes: Arc<AtomicU64>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            id,
            ActiveQueryEntry {
                pid,
                cancel,
                statement,
                alloc_stats,
                extra_bytes,
            },
        );
        id
    }

    pub(crate) fn unregister(&self, query_id: u64) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&query_id);
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Atomically selects and triggers cancellation on the single heaviest non-cancelled active
    /// query with `live_bytes >= min_cancel_bytes` while holding `entries`, preventing stale
    /// triggers after a query unregisters and resets its connection slot.
    pub(crate) fn cancel_heaviest(
        &self,
        min_cancel_bytes: u64,
        reason: CancelReason,
    ) -> Option<(u32, u64)> {
        let (pid, live, hook) = {
            let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mut best: Option<(u64, u32, u64, &CancelSlot)> = None;
            for (&qid, entry) in map.iter() {
                if entry.cancel.is_set() {
                    continue;
                }
                let live = entry.live_bytes();
                if live < min_cancel_bytes {
                    continue;
                }
                let replace = match best {
                    None => true,
                    Some((best_qid, _, best_live, _)) => {
                        live > best_live || (live == best_live && qid > best_qid)
                    }
                };
                if replace {
                    best = Some((qid, entry.pid, live, &entry.cancel));
                }
            }
            let (_, pid, live, slot) = best?;
            let hook = slot.mark_triggered(reason);
            (pid, live, hook)
        };
        if let Some(hook) = hook {
            hook();
        }
        Some((pid, live))
    }
}

/// RAII guard binding both a thread-local [`QueryAllocScope`] and an [`ActiveQueryRegistry`]
/// entry for the exact lifetime of one executing statement.
pub(crate) struct ActiveQueryGuard {
    controller: Arc<MemoryPressureController>,
    query_id: u64,
    _alloc_scope: QueryAllocScope,
}

impl Drop for ActiveQueryGuard {
    fn drop(&mut self) {
        self.controller.active_queries.unregister(self.query_id);
    }
}

#[derive(Default)]
struct WatchdogTiming {
    last_evict: Option<Instant>,
    last_cancel: Option<Instant>,
}

/// Shared memory-pressure controller owned by `ServerRuntime` (`ADR-0120`).
pub(crate) struct MemoryPressureController {
    config: Option<MemoryPressureConfig>,
    pub(crate) active_queries: ActiveQueryRegistry,
    working_set_bytes: AtomicU64,
    effective_bytes: AtomicU64,
    level: AtomicU8,
    evictions_total: AtomicU64,
    rejections_total: AtomicU64,
    cancellations_total: AtomicU64,
    // lock: leaf — cooldown timestamps touched only by watchdog tick
    timing: Mutex<WatchdogTiming>,
}

impl MemoryPressureController {
    #[must_use]
    pub(crate) fn new(config: Option<MemoryPressureConfig>) -> Arc<Self> {
        Arc::new(Self {
            config,
            active_queries: ActiveQueryRegistry::default(),
            working_set_bytes: AtomicU64::new(0),
            effective_bytes: AtomicU64::new(0),
            level: AtomicU8::new(PressureLevel::Normal as u8),
            evictions_total: AtomicU64::new(0),
            rejections_total: AtomicU64::new(0),
            cancellations_total: AtomicU64::new(0),
            // lock: leaf — cooldown timestamps touched only by watchdog tick
            timing: Mutex::new(WatchdogTiming::default()),
        })
    }

    #[must_use]
    pub(crate) fn is_enabled(&self) -> bool {
        self.config.as_ref().is_some_and(|c| c.soft_limit_bytes > 0)
    }

    #[must_use]
    pub(crate) fn config(&self) -> Option<&MemoryPressureConfig> {
        self.config.as_ref()
    }

    /// Registers an active statement in the watchdog's query registry and enters a per-query
    /// [`QueryAllocScope`] for live heap attribution until the returned guard drops.
    pub(crate) fn enter_query(
        self: &Arc<Self>,
        pid: u32,
        cancel: CancelSlot,
        statement: Arc<Statement>,
        extra_bytes: u64,
    ) -> ActiveQueryGuard {
        let stats = QueryAllocStats::new();
        self.enter_query_with_stats(
            pid,
            cancel,
            statement,
            stats,
            Arc::new(AtomicU64::new(extra_bytes)),
        )
    }

    /// Variant of [`Self::enter_query`] sharing caller-owned [`QueryAllocStats`] and dynamic
    /// `extra_bytes` handles so cross-thread producers/consumers (e.g. `StreamingPortal`) balance
    /// deallocations and reflect retained suspended output batches accurately.
    pub(crate) fn enter_query_with_stats(
        self: &Arc<Self>,
        pid: u32,
        cancel: CancelSlot,
        statement: Arc<Statement>,
        stats: Arc<QueryAllocStats>,
        extra_bytes: Arc<AtomicU64>,
    ) -> ActiveQueryGuard {
        let scope = QueryAllocScope::enter(Arc::clone(&stats));
        let query_id = self
            .active_queries
            .register(pid, cancel, statement, stats, extra_bytes);
        ActiveQueryGuard {
            controller: Arc::clone(self),
            query_id,
            _alloc_scope: scope,
        }
    }

    #[must_use]
    pub(crate) fn level(&self) -> PressureLevel {
        PressureLevel::from_u8(self.level.load(Ordering::Acquire))
    }

    /// Checks High/Critical admission control for a newly arriving non-control query.
    ///
    /// Returns `Err(Error::MemoryBudgetExceeded)` (SQLSTATE `53200`) and increments
    /// `rizzdb_memory_pressure_rejections_total` when the server is under High or Critical
    /// pressure; returns `Ok(())` otherwise.
    pub(crate) fn admit_query(&self) -> rizzdb_core::Result<()> {
        if self.level() >= PressureLevel::High {
            self.rejections_total.fetch_add(1, Ordering::Relaxed);
            let used = self.effective_bytes.load(Ordering::Relaxed) as usize;
            let budget = self
                .config
                .as_ref()
                .map_or(0, |c| c.soft_limit_bytes as usize);
            return Err(Error::MemoryBudgetExceeded { used, budget });
        }
        Ok(())
    }

    /// Evaluates one watchdog tick at `now` against `sample`, applying tiered degradation with
    /// hysteresis and cooldowns.
    pub(crate) fn evaluate_at(
        &self,
        now: Instant,
        sample: MemoryPressureSample,
        mem_mgr: &MemoryManager,
    ) -> PressureLevel {
        let effective = sample.effective_bytes();
        self.working_set_bytes
            .store(sample.os_working_set_bytes, Ordering::Release);
        self.effective_bytes.store(effective, Ordering::Release);
        let Some(cfg) = &self.config else {
            return PressureLevel::Normal;
        };
        if cfg.soft_limit_bytes == 0 {
            return PressureLevel::Normal;
        }

        let prev = self.level();
        let next = cfg.next_level(prev, effective);
        self.level.store(next as u8, Ordering::Release);

        // Tier 1 (Soft+): shed warm caches toward `soft_exit_bytes` and trim arbitrator free-list
        // with cooldown. If eviction/trim actually freed memory on this tick, defer Tier 3
        // cancellation to the next poll tick so re-sampling observes the freed headroom first.
        let mut freed_by_evict = 0u64;
        if prev >= PressureLevel::Soft && next == PressureLevel::Normal {
            // Restore cache `effective_capacity` after a prior Tier 1 shed pass once pressure
            // subsides below the Soft exit band.
            mem_mgr.reclaim();
        }
        if next >= PressureLevel::Soft {
            let should_evict = {
                let mut t = self.timing.lock().unwrap_or_else(|e| e.into_inner());
                match t.last_evict {
                    None => {
                        t.last_evict = Some(now);
                        true
                    }
                    Some(prev_ts)
                        if now.saturating_duration_since(prev_ts) >= cfg.evict_cooldown =>
                    {
                        t.last_evict = Some(now);
                        true
                    }
                    _ => false,
                }
            };
            if should_evict {
                let shed_bytes = effective.saturating_sub(cfg.soft_exit_bytes()).max(1);
                let before = mem_mgr.total_used();
                mem_mgr.reclaim_cache_bytes(shed_bytes);
                let trimmed = mem_mgr.arbitrator().trim_free_list() as u64;
                freed_by_evict = before
                    .saturating_sub(mem_mgr.total_used())
                    .saturating_add(trimmed);
                if freed_by_evict > 0 {
                    self.evictions_total.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        // Tier 3 (Critical): cancel the single heaviest active query >= min_cancel_bytes,
        // guarded by `cancel_cooldown` so one victim unwinds before another is chosen.
        if next >= PressureLevel::Critical && freed_by_evict == 0 {
            let can_cancel = {
                let t = self.timing.lock().unwrap_or_else(|e| e.into_inner());
                match t.last_cancel {
                    None => true,
                    Some(prev_ts) => now.saturating_duration_since(prev_ts) >= cfg.cancel_cooldown,
                }
            };
            if can_cancel
                && let Some((pid, live_bytes)) = self
                    .active_queries
                    .cancel_heaviest(cfg.min_cancel_bytes, CancelReason::MemoryPressure)
            {
                let mut t = self.timing.lock().unwrap_or_else(|e| e.into_inner());
                t.last_cancel = Some(now);
                self.cancellations_total.fetch_add(1, Ordering::Relaxed);
                eprintln!(
                    "rizzdb-server event=memory_pressure_cancel pid={pid} query_live_bytes={live_bytes} effective_bytes={effective} soft_limit_bytes={}",
                    cfg.soft_limit_bytes
                );
            }
        }

        next
    }

    /// Reads a live [`MemoryPressureSample`] from the configured provider or OS/allocator probes.
    pub(crate) fn sample_now(
        &self,
        mem_mgr: &MemoryManager,
        system: &SystemTelemetry,
    ) -> MemoryPressureSample {
        if let Some(cfg) = &self.config
            && let Some(provider) = &cfg.sample_provider
        {
            return provider();
        }
        let live_allocated_bytes = mem_mgr
            .process_allocated_bytes()
            .unwrap_or_else(|| mem_mgr.total_used());
        let os_working_set_bytes = self
            .config
            .as_ref()
            .and_then(|c| system.effective_working_set_bytes(c.soft_limit_bytes))
            .or_else(|| system.working_set_bytes())
            .unwrap_or(0);
        MemoryPressureSample {
            live_allocated_bytes,
            os_working_set_bytes,
        }
    }

    #[must_use]
    pub(crate) fn snapshot(&self, system: &SystemTelemetry) -> MemoryPressureSnapshot {
        let recorded_ws = self.working_set_bytes.load(Ordering::Acquire);
        let working_set_bytes = if recorded_ws > 0 || self.is_enabled() {
            recorded_ws
        } else {
            system.working_set_bytes().unwrap_or(0)
        };
        MemoryPressureSnapshot {
            working_set_bytes,
            level: self.level(),
            active_queries: self.active_queries.len(),
            evictions_total: self.evictions_total.load(Ordering::Relaxed),
            rejections_total: self.rejections_total.load(Ordering::Relaxed),
            cancellations_total: self.cancellations_total.load(Ordering::Relaxed),
        }
    }

    /// Appends Prometheus exposition lines for the memory-pressure watchdog gauges and counters.
    pub(crate) fn write_prometheus(&self, out: &mut String, system: &SystemTelemetry) {
        let s = self.snapshot(system);
        let mut add = |name: &str, kind: &str, help: &str, val: u64| {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} {kind}");
            let _ = writeln!(out, "{name} {val}");
        };
        add(
            "rizzdb_memory_working_set_bytes",
            "gauge",
            "Non-reclaimable OS/cgroup working-set memory in bytes (excludes inactive file cache).",
            s.working_set_bytes,
        );
        add(
            "rizzdb_memory_pressure_level",
            "gauge",
            "Current memory pressure degradation level (0=normal, 1=soft, 2=high, 3=critical).",
            s.level as u64,
        );
        add(
            "rizzdb_memory_pressure_evictions_total",
            "counter",
            "Cumulative cache reclaim and free-list trim passes triggered by memory pressure.",
            s.evictions_total,
        );
        add(
            "rizzdb_memory_pressure_rejections_total",
            "counter",
            "Cumulative new queries rejected with SQLSTATE 53200 due to high memory pressure.",
            s.rejections_total,
        );
        add(
            "rizzdb_memory_pressure_cancellations_total",
            "counter",
            "Cumulative heaviest active queries cancelled with SQLSTATE 53200 due to critical memory pressure.",
            s.cancellations_total,
        );
    }

    /// Formats `,"memory_pressure":{...}` JSON fragment for `/metrics.json`.
    #[must_use]
    pub(crate) fn render_json_field(&self, system: &SystemTelemetry) -> String {
        let s = self.snapshot(system);
        format!(
            ",\"memory_pressure\":{{\"working_set_bytes\":{},\"level\":\"{}\",\"level_code\":{},\"active_queries\":{},\"evictions_total\":{},\"rejections_total\":{},\"cancellations_total\":{}}}",
            s.working_set_bytes,
            s.level.as_str(),
            s.level as u8,
            s.active_queries,
            s.evictions_total,
            s.rejections_total,
            s.cancellations_total,
        )
    }
}

/// Handle to the background memory-pressure watchdog thread, joined immediately on server
/// shutdown without waiting for `poll_interval`.
pub(crate) struct WatchdogThread {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl WatchdogThread {
    #[allow(clippy::disallowed_methods)] // Server background watchdog outside deterministic core (ADR-0011)
    pub(crate) fn spawn(
        controller: Arc<MemoryPressureController>,
        mem_mgr: Arc<MemoryManager>,
        system: Arc<SystemTelemetry>,
        shutdown: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        let poll = controller
            .config()
            .map_or(Duration::from_millis(50), |c| c.poll_interval)
            .max(Duration::from_millis(5));
        // lock: leaf — condvar mutex signaling watchdog stop
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("rizzdb-mem-watchdog".to_owned())
            .spawn(move || {
                let (mu, cv) = &*stop_bg;
                loop {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let sample = controller.sample_now(&mem_mgr, &system);
                            controller.evaluate_at(crate::clock::now(), sample, &mem_mgr);
                        }))
                    {
                        let msg = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unknown panic");
                        eprintln!("rizzdb-server event=memory_pressure_watchdog_panic error={msg}");
                    }
                    let guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard || shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = cv.wait_timeout(guard, poll);
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub(crate) fn stop_and_join(&mut self) {
        let (mu, cv) = &*self.stop;
        if let Ok(mut guard) = mu.lock() {
            *guard = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WatchdogThread {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::ResourceLimits;
    use rizzdb_core::MemoryClass;
    use rizzdb_query::QueryMemoryPool;

    #[test]
    fn pressure_state_machine_hysteresis_cooldown_and_no_spiral() {
        let mgr = MemoryManager::new(16 << 20);
        // Seed 210 B of warm cache and attach a reconcile hook matching `LsmEnv::reconcile_caches`.
        mgr.add_bytes(MemoryClass::Cache, 210);
        {
            let weak = Arc::downgrade(&mgr);
            mgr.set_reclaim_hook(Arc::new(move || {
                if let Some(m) = weak.upgrade() {
                    let cur = m.used(MemoryClass::Cache);
                    let target = m.cache_target(8 << 20, 0);
                    if cur > target {
                        m.sub_bytes(MemoryClass::Cache, cur - target);
                    }
                }
            }));
        }
        let sys = SystemTelemetry::new(ResourceLimits::unknown(), None);
        let mut cfg = MemoryPressureConfig::from_soft_limit(1000);
        cfg.min_cancel_bytes = 200;
        cfg.cancel_cooldown = Duration::from_millis(200);
        cfg.evict_cooldown = Duration::from_millis(100);
        let ctrl = MemoryPressureController::new(Some(cfg));
        let t0 = Instant::now();

        // Below 80% -> Normal.
        assert_eq!(
            ctrl.evaluate_at(
                t0,
                MemoryPressureSample {
                    live_allocated_bytes: 790,
                    os_working_set_bytes: 500,
                },
                &mgr
            ),
            PressureLevel::Normal
        );
        assert!(ctrl.admit_query().is_ok());

        // Enter Soft at 800 (soft_exit=750) -> sheds 50 B from warm cache (210 -> 160).
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(10),
                MemoryPressureSample {
                    live_allocated_bytes: 800,
                    os_working_set_bytes: 0,
                },
                &mgr
            ),
            PressureLevel::Soft
        );
        assert_eq!(mgr.used(MemoryClass::Cache), 160);
        assert_eq!(ctrl.snapshot(&sys).evictions_total, 1);

        // Hysteresis: dropping to 770 (>= 75% exit band) stays Soft without flapping.
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(20),
                MemoryPressureSample {
                    live_allocated_bytes: 770,
                    os_working_set_bytes: 0,
                },
                &mgr
            ),
            PressureLevel::Soft
        );
        // Cooldown prevents redundant eviction within 100ms.
        assert_eq!(ctrl.snapshot(&sys).evictions_total, 1);

        // Dropping below 75% returns to Normal.
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(30),
                MemoryPressureSample {
                    live_allocated_bytes: 740,
                    os_working_set_bytes: 0,
                },
                &mgr
            ),
            PressureLevel::Normal
        );

        // Enter High at 910 (via OS working set while CountingAlloc is low) -> sheds remaining
        // 160 B from cache (160 -> 0) and admit_query rejects with 53200.
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(120),
                MemoryPressureSample {
                    live_allocated_bytes: 100,
                    os_working_set_bytes: 910,
                },
                &mgr
            ),
            PressureLevel::High
        );
        let err = ctrl
            .admit_query()
            .expect_err("High pressure must reject new queries");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert_eq!(mgr.used(MemoryClass::Cache), 0);
        assert_eq!(ctrl.snapshot(&sys).rejections_total, 1);
        assert_eq!(ctrl.snapshot(&sys).evictions_total, 2);

        // Hysteresis: 860 stays High (>= 85%).
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(130),
                MemoryPressureSample {
                    live_allocated_bytes: 100,
                    os_working_set_bytes: 860,
                },
                &mgr
            ),
            PressureLevel::High
        );

        // Register 3 active queries: tiny (50 B < min_cancel), medium (300 B), heavy (600 B).
        let qp = QueryMemoryPool::with_manager(4 << 20, Arc::clone(&mgr));
        let tiny_cancel = CancelSlot::new();
        let med_cancel = CancelSlot::new();
        let heavy_cancel = CancelSlot::new();
        let stmt_tiny = Statement::new().metered(Some(&qp)).into_arc();
        let stmt_med = Statement::new().metered(Some(&qp)).into_arc();
        let stmt_heavy = Statement::new().metered(Some(&qp)).into_arc();
        let _g_tiny = ctrl.enter_query(1, tiny_cancel.clone(), stmt_tiny, 50);
        let _g_med = ctrl.enter_query(2, med_cancel.clone(), stmt_med, 300);
        let _g_heavy = ctrl.enter_query(3, heavy_cancel.clone(), stmt_heavy, 600);

        // Enter Critical (1050 >= 1000): cancels ONLY the single heaviest query (pid=3) with MemoryPressure.
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(250),
                MemoryPressureSample {
                    live_allocated_bytes: 1050,
                    os_working_set_bytes: 1050,
                },
                &mgr
            ),
            PressureLevel::Critical
        );
        assert!(heavy_cancel.is_set());
        assert_eq!(heavy_cancel.reason(), CancelReason::MemoryPressure);
        assert_eq!(heavy_cancel.reason().sqlstate(), "53200");
        assert!(
            !med_cancel.is_set(),
            "medium query must survive first cancel"
        );
        assert!(!tiny_cancel.is_set(), "tiny query must survive");
        assert_eq!(ctrl.snapshot(&sys).cancellations_total, 1);

        // Within cancel_cooldown (200ms): even if pressure stays Critical, second victim is NOT cancelled yet.
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(350),
                MemoryPressureSample {
                    live_allocated_bytes: 1050,
                    os_working_set_bytes: 1050,
                },
                &mgr
            ),
            PressureLevel::Critical
        );
        assert!(
            !med_cancel.is_set(),
            "cooldown must let first victim unwind"
        );
        assert_eq!(ctrl.snapshot(&sys).cancellations_total, 1);

        // After cancel_cooldown elapses and pressure is STILL Critical, medium query (300 >= 200) is cancelled.
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(500),
                MemoryPressureSample {
                    live_allocated_bytes: 1050,
                    os_working_set_bytes: 1050,
                },
                &mgr
            ),
            PressureLevel::Critical
        );
        assert!(med_cancel.is_set());
        assert_eq!(med_cancel.reason(), CancelReason::MemoryPressure);
        assert_eq!(ctrl.snapshot(&sys).cancellations_total, 2);

        // Even after another cooldown, tiny query (50 B < min_cancel_bytes 200 B) is NEVER cancelled
        // (prevents glibc-RSS cancellation death spiral on idle/tiny queries).
        assert_eq!(
            ctrl.evaluate_at(
                t0 + Duration::from_millis(900),
                MemoryPressureSample {
                    live_allocated_bytes: 100,
                    os_working_set_bytes: 1050,
                },
                &mgr
            ),
            PressureLevel::Critical
        );
        assert!(
            !tiny_cancel.is_set(),
            "tiny query below min_cancel_bytes must never be cancelled"
        );
        assert_eq!(ctrl.snapshot(&sys).cancellations_total, 2);
        assert_eq!(mgr.used(MemoryClass::Query), 0);

        // Edge cases: soft_limit == 1 never triggers High/Critical at 0 bytes; admit_query reports
        // effective_bytes when driven purely by live_allocated_bytes (os_working_set_bytes == 0);
        // CancelSlot wake hook fires on cancellation.
        let tiny_cfg = MemoryPressureConfig::from_soft_limit(1);
        assert_eq!(
            tiny_cfg.next_level(PressureLevel::Normal, 0),
            PressureLevel::Normal
        );

        let mut live_only_cfg = MemoryPressureConfig::from_soft_limit(1000);
        live_only_cfg.min_cancel_bytes = 100;
        let live_only_ctrl = MemoryPressureController::new(Some(live_only_cfg));
        live_only_ctrl.evaluate_at(
            t0,
            MemoryPressureSample {
                live_allocated_bytes: 950,
                os_working_set_bytes: 0,
            },
            &mgr,
        );
        match live_only_ctrl.admit_query() {
            Err(Error::MemoryBudgetExceeded { used, budget }) => {
                assert_eq!(used, 950);
                assert_eq!(budget, 1000);
            }
            other => {
                panic!("expected MemoryBudgetExceeded {{ used: 950, budget: 1000 }}, got {other:?}")
            }
        }

        let woke = Arc::new(AtomicBool::new(false));
        let woke_bg = Arc::clone(&woke);
        let hooked = CancelSlot::with_on_cancel(Arc::new(move || {
            woke_bg.store(true, Ordering::Release);
        }));
        let stmt_hook = Statement::new().metered(Some(&qp)).into_arc();
        let _g_hook = live_only_ctrl.enter_query(99, hooked.clone(), stmt_hook, 200);
        live_only_ctrl.evaluate_at(
            t0 + Duration::from_secs(1),
            MemoryPressureSample {
                live_allocated_bytes: 1050,
                os_working_set_bytes: 0,
            },
            &mgr,
        );
        assert!(hooked.is_set());
        assert_eq!(hooked.reason(), CancelReason::MemoryPressure);
        assert!(
            woke.load(Ordering::Acquire),
            "CancelSlot wake hook must run"
        );
    }
}
