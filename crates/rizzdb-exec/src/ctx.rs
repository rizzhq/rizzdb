//! The query context (ADR-0080): one per statement execution, passed to every stage,
//! operator and storage call.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use rizzdb_core::ctx::{Resources, SharedResources};
use rizzdb_core::{Error, Result};

/// Shared query-execution budget backing [`QueryCtx`] and every [`rizzdb_core::TrackedVec`]
/// created from [`Resources::tracked_resources`].
struct QueryCtxBudget {
    limit: usize,
    used: AtomicUsize,
    cancelled: AtomicBool,
    statement: SharedResources,
    hash_seed: OnceLock<(u64, u64)>,
    micros: OnceLock<i64>,
    weak: Weak<Self>,
}

impl QueryCtxBudget {
    fn new(limit: usize, statement: SharedResources, micros: Option<i64>) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            limit,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            statement,
            hash_seed: OnceLock::new(),
            micros: micros.map_or_else(OnceLock::new, OnceLock::from),
            weak: weak.clone(),
        })
    }

    fn try_add_local(&self, bytes: usize) -> std::result::Result<(), usize> {
        if bytes == 0 {
            return Ok(());
        }
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let next = cur.checked_add(bytes).ok_or(usize::MAX)?;
            if next > self.limit {
                return Err(next);
            }
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn sub_local(&self, bytes: usize) -> usize {
        if bytes == 0 {
            return 0;
        }
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let take = cur.min(bytes);
            if take == 0 {
                return 0;
            }
            match self.used.compare_exchange_weak(
                cur,
                cur - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return take,
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Resources for QueryCtxBudget {
    fn check_cancel(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
        }
        self.statement.check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check_cancel()?;
        if let Err(used) = self.try_add_local(bytes) {
            return Err(Error::MemoryBudgetExceeded {
                used,
                budget: self.limit,
            });
        }
        if let Err(e) = self.statement.get().reserve(bytes) {
            let _ = self.sub_local(bytes);
            return Err(e);
        }
        Ok(())
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.check_cancel()?;
        if self.try_add_local(bytes).is_err() {
            return Ok(false);
        }
        match self.statement.get().try_reserve(bytes) {
            Ok(true) => Ok(true),
            Ok(false) => {
                let _ = self.sub_local(bytes);
                Ok(false)
            }
            Err(e) => {
                let _ = self.sub_local(bytes);
                Err(e)
            }
        }
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let _ = self.sub_local(bytes);
        self.statement.get().release(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        if self.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        if self.try_add_local(bytes).is_err() {
            return false;
        }
        if !self.statement.get().try_claim_lock_free(bytes) {
            let _ = self.sub_local(bytes);
            return false;
        }
        true
    }

    fn release_lock_free(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let _ = self.sub_local(bytes);
        self.statement.get().release_lock_free(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.statement.get().try_reclaim_for(bytes)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.statement.get().try_reclaim_and_retry(bytes, retry)
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.statement.get().oom_failpoint_trips()
    }

    fn metered(&self) -> bool {
        self.limit != usize::MAX || self.statement.get().metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        let own = (self.limit != usize::MAX)
            .then(|| self.limit.saturating_sub(self.used.load(Ordering::Relaxed)));
        match (own, self.statement.get().remaining_bytes()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn statement(&self) -> SharedResources {
        if self.statement.is_some() {
            self.statement.clone()
        } else {
            self.tracked_resources()
        }
    }

    fn tracked_resources(&self) -> SharedResources {
        match self.weak.upgrade() {
            Some(this) => SharedResources::new(this as Arc<dyn Resources + Send + Sync>),
            None => self.statement.clone(),
        }
    }

    fn statement_micros(&self) -> i64 {
        if let Some(&m) = self.micros.get() {
            m
        } else {
            self.statement.get().statement_micros()
        }
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        self.statement.get().time_zone()
    }

    fn enum_def(&self, id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.statement.get().enum_def(id)
    }

    fn sequence_def(&self, id: rizzdb_core::SequenceId) -> Option<Arc<rizzdb_core::SequenceDef>> {
        self.statement.get().sequence_def(id)
    }

    fn is_read_only(&self) -> bool {
        self.statement.get().is_read_only()
    }

    fn random_u64(&self) -> u64 {
        self.statement.get().random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.hash_seed
            .get()
            .copied()
            .unwrap_or_else(|| self.statement.get().hash_seed())
    }

    fn enter_speculative_raw(&self) {
        self.statement.get().enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.statement.get().exit_speculative_raw();
    }
}

/// A statement's memory account, cancel state and statement time.
pub struct QueryCtx {
    budget: Arc<QueryCtxBudget>,
    max_scan_batch: AtomicUsize,
    micros: OnceLock<i64>,
    /// Reads the statement time when there is no statement to ask.
    clock: Option<fn() -> i64>,
    /// The values of the functions that read the system catalog, as the snapshot sees it.
    catalog_funcs: Option<std::sync::Arc<CatalogFuncs>>,
}

/// The functions that read the system catalog ([`crate::funcs::CATALOG_FUNCTIONS`]): the value
/// of `name` on its arguments, `None` for another name.
pub type CatalogFuncs =
    dyn Fn(&str, &[rizzdb_core::Value]) -> Option<Result<rizzdb_core::Value>> + Send + Sync;

impl QueryCtx {
    /// A context allowing `limit` bytes of operator state, with the statement time `micros`.
    #[must_use]
    pub fn new(limit: usize, micros: i64) -> Self {
        Self {
            budget: QueryCtxBudget::new(limit, SharedResources::default(), Some(micros)),
            max_scan_batch: AtomicUsize::new(0),
            micros: OnceLock::from(micros),
            clock: None,
            catalog_funcs: None,
        }
    }

    /// A context of `statement`: its cancellation, memory account and time.
    #[must_use]
    pub fn over(statement: SharedResources) -> Self {
        Self {
            budget: QueryCtxBudget::new(usize::MAX, statement, None),
            max_scan_batch: AtomicUsize::new(0),
            micros: OnceLock::new(),
            clock: None,
            catalog_funcs: None,
        }
    }

    /// This context, keyed with an explicit 128-bit `seed` (primarily for tests).
    #[must_use]
    pub fn with_hash_seed(self, seed: (u64, u64)) -> Self {
        let _ = self.budget.hash_seed.set(seed);
        self
    }

    /// This context, reading the statement time from `clock` (once, when first asked) if it
    /// has no statement.
    #[must_use]
    pub fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = Some(clock);
        self
    }

    /// This context, answering the catalog functions with `funcs`.
    #[must_use]
    pub fn with_catalog_funcs(mut self, funcs: std::sync::Arc<CatalogFuncs>) -> Self {
        self.catalog_funcs = Some(funcs);
        self
    }

    /// The catalog functions of the statement, if it has them.
    #[must_use]
    pub fn catalog_funcs(&self) -> Option<&CatalogFuncs> {
        self.catalog_funcs.as_deref()
    }

    /// Cancels the statement: the next check fails.
    pub fn cancel(&self) {
        self.budget.cancelled.store(true, Ordering::Relaxed);
    }

    /// Bytes currently reserved.
    #[must_use]
    pub fn used(&self) -> usize {
        self.budget.used.load(Ordering::Relaxed)
    }
}

impl Resources for QueryCtx {
    fn check_cancel(&self) -> Result<()> {
        self.budget.check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.budget.reserve(bytes)
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.budget.try_reserve(bytes)
    }

    fn release(&self, bytes: usize) {
        self.budget.release(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        self.budget.try_claim_lock_free(bytes)
    }

    fn release_lock_free(&self, bytes: usize) {
        self.budget.release_lock_free(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.budget.try_reclaim_for(bytes)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.budget.try_reclaim_and_retry(bytes, retry)
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.budget.oom_failpoint_trips()
    }

    fn metered(&self) -> bool {
        self.budget.metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.budget.remaining_bytes()
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.max_scan_batch.fetch_max(bytes, Ordering::Relaxed);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.max_scan_batch.load(Ordering::Relaxed)
    }

    fn statement(&self) -> SharedResources {
        self.budget.statement()
    }

    fn tracked_resources(&self) -> SharedResources {
        SharedResources::new(Arc::clone(&self.budget) as Arc<dyn Resources + Send + Sync>)
    }

    fn statement_micros(&self) -> i64 {
        *self.micros.get_or_init(|| match self.clock {
            Some(clock) if !self.budget.statement.is_some() => clock(),
            _ => self.budget.statement.get().statement_micros(),
        })
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        self.budget.time_zone()
    }

    fn enum_def(&self, id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.budget.enum_def(id)
    }

    fn sequence_def(&self, id: rizzdb_core::SequenceId) -> Option<Arc<rizzdb_core::SequenceDef>> {
        self.budget.sequence_def(id)
    }

    fn is_read_only(&self) -> bool {
        self.budget.is_read_only()
    }

    fn random_u64(&self) -> u64 {
        self.budget.random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.budget.hash_seed()
    }

    fn enter_speculative_raw(&self) {
        self.budget.enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.budget.exit_speculative_raw();
    }
}

/// Non-latching [`Resources`] adapter for speculative pre-emit execution paths (such as
/// `PreAggJoin` before falling back to Grace hash join + spilled `HashAggregate`).
///
/// Routes [`Resources::reserve`] through [`Resources::try_reserve`] so hitting the memory budget
/// returns `Err(Error::MemoryBudgetExceeded)` without latching `exceeded` on the underlying
/// `Statement`, allowing the caller to drop speculative reservations and execute a spilling plan
/// on the same statement (`ADR-0080`).
pub(crate) struct SoftResources<'a>(pub(crate) &'a dyn Resources);

impl Resources for SoftResources<'_> {
    fn check_cancel(&self) -> Result<()> {
        self.0.check_cancel()
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        if self.0.try_reserve(bytes)? {
            Ok(())
        } else {
            Err(Error::MemoryBudgetExceeded {
                used: bytes,
                budget: self.0.remaining_bytes().unwrap_or(0),
            })
        }
    }

    fn try_reserve(&self, bytes: usize) -> Result<bool> {
        self.0.try_reserve(bytes)
    }

    fn release(&self, bytes: usize) {
        self.0.release(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        self.0.try_claim_lock_free(bytes)
    }

    fn release_lock_free(&self, bytes: usize) {
        self.0.release_lock_free(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.0.try_reclaim_for(bytes)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.0.try_reclaim_and_retry(bytes, retry)
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.0.oom_failpoint_trips()
    }

    fn metered(&self) -> bool {
        self.0.metered()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        self.0.remaining_bytes()
    }

    fn observe_scan_batch(&self, bytes: usize) {
        self.0.observe_scan_batch(bytes);
    }

    fn scan_batch_headroom(&self) -> usize {
        self.0.scan_batch_headroom()
    }

    fn statement(&self) -> SharedResources {
        self.0.statement()
    }

    fn tracked_resources(&self) -> SharedResources {
        self.0.tracked_resources()
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.0.as_any()
    }

    fn statement_micros(&self) -> i64 {
        self.0.statement_micros()
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        self.0.time_zone()
    }

    fn enum_def(&self, id: rizzdb_core::EnumTypeId) -> Option<Arc<rizzdb_core::EnumDef>> {
        self.0.enum_def(id)
    }

    fn sequence_def(&self, id: rizzdb_core::SequenceId) -> Option<Arc<rizzdb_core::SequenceDef>> {
        self.0.sequence_def(id)
    }

    fn is_read_only(&self) -> bool {
        self.0.is_read_only()
    }

    fn random_u64(&self) -> u64 {
        self.0.random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        self.0.hash_seed()
    }

    fn is_active_statement(&self) -> bool {
        self.0.is_active_statement()
    }

    fn enter_speculative_raw(&self) {
        self.0.enter_speculative_raw();
    }

    fn exit_speculative_raw(&self) {
        self.0.exit_speculative_raw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::TrackedVec;

    #[test]
    fn query_ctx_budget_and_soft_resources_contract() {
        let ctx = QueryCtx::new(256, 123_456);
        assert!(ctx.metered());
        assert_eq!(ctx.remaining_bytes(), Some(256));
        assert_eq!(ctx.statement_micros(), 123_456);

        // `QueryCtx::new().statement()` carries the local budget, micros, and cancel flag rather
        // than dropping back to an unmetered `SharedResources::default()`.
        let st = ctx.statement();
        assert!(st.is_some());
        assert!(st.get().metered());
        assert_eq!(st.get().remaining_bytes(), Some(256));
        assert_eq!(st.get().statement_micros(), 123_456);

        // Direct reserve/release round-trip through QueryCtx and QueryCtxBudget.
        ctx.reserve(100).unwrap();
        assert_eq!(ctx.used(), 100);
        assert_eq!(ctx.remaining_bytes(), Some(156));
        assert!(!ctx.try_reserve(200).unwrap());
        assert_eq!(ctx.used(), 100);

        // SoftResources routes reserve through try_reserve without latching failure.
        let soft = SoftResources(&ctx);
        assert!(soft.metered());
        assert_eq!(soft.remaining_bytes(), Some(156));
        assert_eq!(soft.statement_micros(), 123_456);
        assert!(matches!(
            soft.reserve(200),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        ctx.check_cancel().unwrap();
        soft.reserve(56).unwrap();
        assert_eq!(ctx.used(), 156);
        soft.release(56);
        assert_eq!(ctx.used(), 100);

        // Lock-free TrackedVec admission and release via QueryCtx::tracked_resources().
        {
            let mut tv: TrackedVec<u8> = TrackedVec::new_query(ctx.tracked_resources());
            tv.try_reserve_exact(64).unwrap();
            assert!(ctx.used() >= 164);
            assert!(tv.try_reserve_exact(512).is_err());
        }
        assert_eq!(ctx.used(), 100);
        ctx.release(100);
        assert_eq!(ctx.used(), 0);

        // Cancellation propagates through both QueryCtx, QueryCtxBudget (`statement()`), and SoftResources.
        ctx.cancel();
        assert!(matches!(
            ctx.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            st.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            soft.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(!ctx.try_claim_lock_free(8));
    }
}
