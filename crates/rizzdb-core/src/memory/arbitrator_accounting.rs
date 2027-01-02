//! Pure `no_std` physical slab accounting kernel and hysteresis state machine (`ADR-0121`).
//!
//! Shared directly between [`super::arbitrator::MemoryArbitrator`] and the unbounded `cargo kani`
//! induction proofs in `crates/rizzdb-core/src/verify_kani.rs`.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

#[cfg(all(doc, feature = "std"))]
use super::arbitrator::MemoryArbitrator;
use ::alloc::boxed::Box;
use ::alloc::sync::Arc;

/// Default physical slab size: 128 KiB (works cleanly even on 16 MiB embedded budgets across
/// 16 cache shards while avoiding multi-MiB per-shard waste; `ADR-0121`).
pub const DEFAULT_SLAB_BYTES: usize = 128 * 1024;

/// Default monotonic release delay before relaxing a fallen non-cache high-water mark (50 ms).
pub const DEFAULT_RELEASE_DELAY_NANOS: u64 = 50_000_000;

/// Callback returning a monotonic timestamp in nanoseconds (wired to `Clock` / `SimClock` by the
/// engine so hysteresis release delay is deterministic in simulation; `ADR-0011`, `ADR-0121`).
#[cfg(feature = "std")]
pub type MonotonicNanosHook = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Error returned when a physical slab or budget claim cannot be satisfied within the arbitrator's
/// hard ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory;

/// Consumer class owning a physical [`Slab`] accounted in [`MemoryArbitrator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SlabOwner {
    /// Physical slab owned by an evictable slab cache (`SizeClassSlabCache`).
    CacheSlab,
    /// Working slab owned by a SQL query operator, sort/spill buffer, or `IoBatch` reader.
    QueryWork,
    /// Working slab owned by an LSM write buffer / memtable / flush pipeline.
    WriteBuffer,
}

/// Fixed-size physical memory slab (`Box<[u8]>` allocated once at exact `slab_bytes` length and
/// never resized; `ADR-0121`).
#[derive(Debug)]
pub struct Slab {
    bytes: Box<[u8]>,
}

impl Slab {
    /// Fallibly allocates a zero-initialized physical slab of `slab_bytes` bytes so OS or
    /// fault-injected allocator OOM surfaces as `Err(OutOfMemory)` instead of aborting.
    #[cfg(feature = "std")]
    pub(crate) fn try_allocate(slab_bytes: usize) -> Result<Self, OutOfMemory> {
        let mut buf = Vec::new();
        if buf.try_reserve_exact(slab_bytes).is_err() {
            return Err(OutOfMemory);
        }
        buf.resize(slab_bytes, 0);
        Ok(Self {
            bytes: buf.into_boxed_slice(),
        })
    }

    /// Length of the slab in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Always `false` for valid slabs (`slab_bytes >= 4096`).
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Read-only view of the full slab.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Mutable view of the full slab.
    #[inline]
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Debug-only poisoning fill (`0xFF`) used when recycling or dropping sensitive slab slots
    /// to catch use-after-recycle bugs early.
    #[inline]
    pub fn debug_poison(&mut self) {
        #[cfg(debug_assertions)]
        self.bytes.fill(0xFF);
    }
}

/// Refcounted zero-copy byte slice inside a shared physical [`Slab`] (`ADR-0121`).
///
/// Allows readers (`SizeClassSlabCache`, `IoBatch`) to hold pinned read views outside shard locks
/// without copying or allocating per-read buffers.
#[derive(Clone, Debug)]
pub struct SlabSlice {
    slab: Arc<Slab>,
    offset: usize,
    len: usize,
}

impl SlabSlice {
    /// Creates a zero-copy slice `slab[offset..offset + len]`.
    ///
    /// # Panics
    ///
    /// Panics if `offset + len > slab.len()`.
    #[must_use]
    pub fn new(slab: Arc<Slab>, offset: usize, len: usize) -> Self {
        let end = offset.checked_add(len).expect("SlabSlice range overflow");
        assert!(
            end <= slab.len(),
            "SlabSlice range {offset}..{end} out of bounds for slab len {}",
            slab.len()
        );
        Self { slab, offset, len }
    }

    /// Borrows the slice bytes.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.slab.as_slice()[self.offset..self.offset + self.len]
    }

    /// Length of the slice in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the slice is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Underlying refcounted slab handle.
    #[inline]
    #[must_use]
    pub fn slab(&self) -> &Arc<Slab> {
        &self.slab
    }
}

impl core::ops::Deref for SlabSlice {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for SlabSlice {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

/// Pure `3/4` hysteresis + monotonic release-delay predicate (`ADR-0121`).
///
/// Uses `actual + unit <= high_water` rather than `actual <= high_water - unit` to avoid unsigned
/// underflow, and allows release down to `0` once `release_delay_nanos` elapses even when
/// `high_water < 4` (where `(high_water / 4) * 3 == 0`).
#[inline]
#[must_use]
pub const fn can_release_hysteresis(
    actual_non_cache: u64,
    high_water: u64,
    unit_bytes: u64,
    last_increase_nanos: u64,
    now_nanos: u64,
    release_delay_nanos: u64,
) -> bool {
    if actual_non_cache >= high_water {
        return false;
    }
    if now_nanos.saturating_sub(last_increase_nanos) < release_delay_nanos {
        return false;
    }
    if actual_non_cache == 0 {
        return true;
    }
    let q = high_water >> 2;
    let three_quarters = q + (q << 1);
    if actual_non_cache >= three_quarters {
        return false;
    }
    match actual_non_cache.checked_add(unit_bytes) {
        Some(sum) => sum <= high_water,
        None => false,
    }
}

/// Computes the default working reserve (`10%` of `total_budget`, or `0` for unlimited budgets),
/// giving idle caches `90%` of engine memory (`ADR-0121`).
#[inline]
#[must_use]
pub const fn default_work_reserve(total_budget: u64) -> u64 {
    if total_budget == u64::MAX {
        0
    } else {
        total_budget / 10
    }
}

/// Computes the default idle cache ceiling (`total_budget - default_work_reserve(total_budget)`).
#[inline]
#[must_use]
pub const fn default_cache_ceiling(total_budget: u64) -> u64 {
    if total_budget == u64::MAX {
        u64::MAX
    } else {
        total_budget.saturating_sub(default_work_reserve(total_budget))
    }
}

/// Pure `no_std` hysteresis state machine tracking a smoothed high-water mark over one non-cache
/// accounting domain (`ADR-0121`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HysteresisState {
    /// Smoothed non-cache high-water mark in bytes (`<= total_budget`).
    pub high_water: u64,
    /// Monotonic timestamp (ns) of the most recent upward jump in `high_water`.
    pub last_increase_nanos: u64,
}

impl HysteresisState {
    /// Updates `high_water` and `last_increase_nanos` for `actual_non_cache` at `now_nanos`
    /// (clamped to `total_budget`) and returns the updated `high_water`.
    pub fn observe(
        &mut self,
        actual_non_cache: u64,
        total_budget: u64,
        unit_bytes: u64,
        release_delay_nanos: u64,
        now_nanos: u64,
    ) -> u64 {
        let clamped = actual_non_cache.min(total_budget);
        if clamped > self.high_water {
            self.high_water = clamped;
            if now_nanos > self.last_increase_nanos {
                self.last_increase_nanos = now_nanos;
            }
        } else if can_release_hysteresis(
            clamped,
            self.high_water,
            unit_bytes,
            self.last_increase_nanos,
            now_nanos,
            release_delay_nanos,
        ) {
            self.high_water = clamped;
        }
        self.high_water
    }
}

/// Disjoint byte usage outside [`ArbitratorAccounting`]'s five buckets observed via
/// `SharedMemoryLedger` (`ADR-0088`, `ADR-0121`):
/// - `non_cache_bytes`: live `MemoryManager` non-cache class bytes (`sum_{c != Cache} used[c]`).
/// - `cache_bytes`: live non-arbitrator cache bytes (`BlockCache` `LruIndex` + `RowCache`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExternalUsage {
    /// Disjoint non-cache bytes outside `WorkSlab` / `WriteBuffer` physical slabs.
    pub non_cache_bytes: u64,
    /// Disjoint cache bytes outside `CacheSlab` / `CacheMeta` / `CacheLarge`.
    pub cache_bytes: u64,
}

/// Pure `no_std` accounting and hysteresis transition kernel for [`MemoryArbitrator`] (`ADR-0121`).
///
/// Used directly inside [`MemoryArbitrator`] under an O(1) leaf mutex AND directly verified by
/// unbounded `cargo kani` induction in `crates/rizzdb-core/src/verify_kani.rs`, ensuring zero
/// divergence between production accounting and formal verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArbitratorAccounting {
    /// Hard total byte ceiling.
    pub(super) total_budget_bytes: u64,
    /// Fixed slab size in bytes (`>= 4096`, power of two).
    pub(super) slab_bytes: u64,
    /// Minimum non-cache working reserve (`<= total_budget_bytes / 2`).
    pub(super) work_reserve_bytes: u64,
    /// Monotonic release delay before lowering `non_cache_high_water`.
    pub(super) release_delay_nanos: u64,
    /// Sum of all five live accounted buckets.
    pub(super) total_used_bytes: u64,
    /// Live cache physical slab bytes.
    pub(super) cache_slab_bytes: u64,
    /// Live cache metadata bytes.
    pub(super) cache_meta_bytes: u64,
    /// Live cache large-entry bytes.
    pub(super) cache_large_bytes: u64,
    /// Live query working slab bytes.
    pub(super) work_slab_bytes: u64,
    /// Live write-buffer slab bytes.
    pub(super) write_buffer_bytes: u64,
    /// Smoothed high-water mark of non-cache slab usage governing `cache_target_bytes`.
    pub(super) non_cache_high_water: u64,
    /// Monotonic timestamp (ns) of the most recent rise in `non_cache_high_water`.
    pub(super) last_increase_nanos: u64,
}

impl ArbitratorAccounting {
    /// Initializes a zero-usage accounting state (clamping `work_reserve_bytes` to
    /// `<= total_budget_bytes / 2`).
    #[must_use]
    pub const fn new(
        total_budget_bytes: u64,
        slab_bytes: u64,
        work_reserve_bytes: u64,
        release_delay_nanos: u64,
    ) -> Self {
        let clamped = if total_budget_bytes == u64::MAX {
            0
        } else {
            let half = total_budget_bytes / 2;
            if work_reserve_bytes > half {
                half
            } else {
                work_reserve_bytes
            }
        };
        Self::with_exact_reserve(total_budget_bytes, slab_bytes, clamped, release_delay_nanos)
    }

    /// Initializes a zero-usage accounting state with an exact working reserve (clamped only to
    /// `<= total_budget_bytes`), used when [`super::MemoryManager`] explicitly configures
    /// `MemoryShares::cache` (including `0`).
    #[must_use]
    pub(super) const fn with_exact_reserve(
        total_budget_bytes: u64,
        slab_bytes: u64,
        work_reserve_bytes: u64,
        release_delay_nanos: u64,
    ) -> Self {
        let reserve = if total_budget_bytes == u64::MAX {
            0
        } else if work_reserve_bytes > total_budget_bytes {
            total_budget_bytes
        } else {
            work_reserve_bytes
        };
        Self {
            total_budget_bytes,
            slab_bytes,
            work_reserve_bytes: reserve,
            release_delay_nanos,
            total_used_bytes: 0,
            cache_slab_bytes: 0,
            cache_meta_bytes: 0,
            cache_large_bytes: 0,
            work_slab_bytes: 0,
            write_buffer_bytes: 0,
            non_cache_high_water: 0,
            last_increase_nanos: 0,
        }
    }

    /// Constructs a raw [`ArbitratorAccounting`] state for unbounded Kani induction proofs.
    #[cfg(kani)]
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub(crate) const fn from_raw_for_kani(
        total_budget_bytes: u64,
        slab_bytes: u64,
        work_reserve_bytes: u64,
        release_delay_nanos: u64,
        total_used_bytes: u64,
        cache_slab_bytes: u64,
        cache_meta_bytes: u64,
        cache_large_bytes: u64,
        work_slab_bytes: u64,
        write_buffer_bytes: u64,
        non_cache_high_water: u64,
        last_increase_nanos: u64,
    ) -> Self {
        Self {
            total_budget_bytes,
            slab_bytes,
            work_reserve_bytes,
            release_delay_nanos,
            total_used_bytes,
            cache_slab_bytes,
            cache_meta_bytes,
            cache_large_bytes,
            work_slab_bytes,
            write_buffer_bytes,
            non_cache_high_water,
            last_increase_nanos,
        }
    }

    /// Hard total byte ceiling.
    #[inline]
    #[must_use]
    pub const fn total_budget_bytes(&self) -> u64 {
        self.total_budget_bytes
    }

    /// Fixed slab size in bytes.
    #[inline]
    #[must_use]
    pub const fn slab_bytes(&self) -> u64 {
        self.slab_bytes
    }

    /// Minimum non-cache working reserve in bytes.
    #[inline]
    #[must_use]
    pub const fn work_reserve_bytes(&self) -> u64 {
        self.work_reserve_bytes
    }

    /// Configured monotonic release delay in nanoseconds.
    #[inline]
    #[must_use]
    pub const fn release_delay_nanos(&self) -> u64 {
        self.release_delay_nanos
    }

    /// Sum of all five live accounted buckets.
    #[inline]
    #[must_use]
    pub const fn total_used_bytes(&self) -> u64 {
        self.total_used_bytes
    }

    /// Live cache physical slab bytes.
    #[inline]
    #[must_use]
    pub const fn cache_slab_bytes(&self) -> u64 {
        self.cache_slab_bytes
    }

    /// Live cache metadata bytes.
    #[inline]
    #[must_use]
    pub const fn cache_meta_bytes(&self) -> u64 {
        self.cache_meta_bytes
    }

    /// Live cache large-entry bytes.
    #[inline]
    #[must_use]
    pub const fn cache_large_bytes(&self) -> u64 {
        self.cache_large_bytes
    }

    /// Live query working slab bytes.
    #[inline]
    #[must_use]
    pub const fn work_slab_bytes(&self) -> u64 {
        self.work_slab_bytes
    }

    /// Live write-buffer slab bytes.
    #[inline]
    #[must_use]
    pub const fn write_buffer_bytes(&self) -> u64 {
        self.write_buffer_bytes
    }

    /// Smoothed high-water mark of non-cache usage governing `cache_target_bytes`.
    #[inline]
    #[must_use]
    pub const fn non_cache_high_water(&self) -> u64 {
        self.non_cache_high_water
    }

    /// Monotonic timestamp (ns) of the most recent rise in `non_cache_high_water`.
    #[inline]
    #[must_use]
    pub const fn last_increase_nanos(&self) -> u64 {
        self.last_increase_nanos
    }

    /// Sum of all cache buckets (`cache_slab + cache_meta + cache_large`).
    #[inline]
    #[must_use]
    pub const fn cache_used_bytes(&self) -> u64 {
        self.cache_slab_bytes
            .saturating_add(self.cache_meta_bytes)
            .saturating_add(self.cache_large_bytes)
    }

    /// Sum of non-cache slab buckets (`work_slab + write_buffer`).
    #[inline]
    #[must_use]
    pub const fn non_cache_used_bytes(&self) -> u64 {
        self.work_slab_bytes.saturating_add(self.write_buffer_bytes)
    }

    /// Exact disjoint sum of arbitrator non-cache slabs and external `MemoryManager` non-cache
    /// classes (`work_slab + write_buffer + ext.non_cache_bytes`).
    #[inline]
    #[must_use]
    pub const fn combined_non_cache_bytes(&self, ext: ExternalUsage) -> u64 {
        self.non_cache_used_bytes()
            .saturating_add(ext.non_cache_bytes)
    }

    /// Exact disjoint sum of arbitrator cache buckets and external non-arbitrator caches
    /// (`cache_slab + cache_meta + cache_large + ext.cache_bytes`).
    #[inline]
    #[must_use]
    pub const fn combined_cache_bytes(&self, ext: ExternalUsage) -> u64 {
        self.cache_used_bytes().saturating_add(ext.cache_bytes)
    }

    /// Exact disjoint sum of all live bytes across both `ArbitratorAccounting` and `ext`.
    #[inline]
    #[must_use]
    pub const fn combined_total_used_bytes(&self, ext: ExternalUsage) -> u64 {
        self.total_used_bytes
            .saturating_add(ext.non_cache_bytes)
            .saturating_add(ext.cache_bytes)
    }

    /// Dynamic combined cache target derived from `non_cache_high_water`, `ext.non_cache_bytes`,
    /// `work_reserve_bytes`, and optional `transient_pressure` (which lowers the immediate target
    /// without latching `non_cache_high_water`).
    #[inline]
    #[must_use]
    pub const fn cache_target_with_ext(&self, transient_pressure: u64, ext: ExternalUsage) -> u64 {
        if self.total_budget_bytes == u64::MAX {
            return u64::MAX;
        }
        let non_cache = self.combined_non_cache_bytes(ext);
        let hw = if self.non_cache_high_water > non_cache {
            self.non_cache_high_water
        } else {
            non_cache
        };
        let with_pressure = hw.saturating_add(transient_pressure);
        let reserved = if with_pressure > self.work_reserve_bytes {
            with_pressure
        } else {
            self.work_reserve_bytes
        };
        self.total_budget_bytes.saturating_sub(reserved)
    }

    /// Dynamic cache target derived from `non_cache_high_water`, `work_reserve_bytes`, and
    /// optional `transient_pressure` (with zero external usage).
    #[inline]
    #[must_use]
    pub const fn cache_target_with_pressure(&self, transient_pressure: u64) -> u64 {
        self.cache_target_with_ext(
            transient_pressure,
            ExternalUsage {
                non_cache_bytes: 0,
                cache_bytes: 0,
            },
        )
    }

    /// Dynamic cache target without transient pressure.
    #[inline]
    #[must_use]
    pub const fn cache_target_bytes(&self) -> u64 {
        self.cache_target_with_pressure(0)
    }

    /// Updates hysteresis high-water state for observed `actual_non_cache` at `now_nanos`.
    pub fn observe_non_cache(&mut self, actual_non_cache: u64, now_nanos: u64) {
        let now_nanos = now_nanos.max(self.last_increase_nanos);
        let mut hs = HysteresisState {
            high_water: self.non_cache_high_water,
            last_increase_nanos: self.last_increase_nanos,
        };
        hs.observe(
            actual_non_cache,
            self.total_budget_bytes,
            self.slab_bytes,
            self.release_delay_nanos,
            now_nanos,
        );
        self.non_cache_high_water = hs.high_water;
        self.last_increase_nanos = hs.last_increase_nanos;
    }

    /// Attempts to claim one physical cache slab within both `cache_target_with_ext` and
    /// `total_budget_bytes` (accounting for disjoint `ext`).
    pub fn try_claim_cache_slab_with_ext(
        &mut self,
        transient_pressure: u64,
        ext: ExternalUsage,
    ) -> Result<(), OutOfMemory> {
        let sz = self.slab_bytes;
        let next_cache = self
            .combined_cache_bytes(ext)
            .checked_add(sz)
            .ok_or(OutOfMemory)?;
        if next_cache > self.cache_target_with_ext(transient_pressure, ext) {
            return Err(OutOfMemory);
        }
        let next_total = self.total_used_bytes.checked_add(sz).ok_or(OutOfMemory)?;
        let next_combined = next_total
            .checked_add(ext.non_cache_bytes)
            .and_then(|v| v.checked_add(ext.cache_bytes))
            .ok_or(OutOfMemory)?;
        if next_combined > self.total_budget_bytes {
            return Err(OutOfMemory);
        }
        self.cache_slab_bytes += sz;
        self.total_used_bytes = next_total;
        Ok(())
    }

    /// Attempts to claim one physical cache slab within both `cache_target_with_pressure` and
    /// `total_budget_bytes`.
    pub fn try_claim_cache_slab(&mut self, transient_pressure: u64) -> Result<(), OutOfMemory> {
        self.try_claim_cache_slab_with_ext(transient_pressure, ExternalUsage::default())
    }

    /// Releases one physical cache slab back to the budget.
    pub fn return_cache_slab(&mut self) {
        let sz = self.slab_bytes;
        debug_assert!(self.cache_slab_bytes >= sz);
        debug_assert!(self.total_used_bytes >= sz);
        self.cache_slab_bytes -= sz;
        self.total_used_bytes -= sz;
    }

    /// Attempts to charge `delta` bytes of cache metadata within both `cache_target_with_ext` and
    /// `total_budget_bytes`.
    pub fn try_charge_cache_meta_with_ext(
        &mut self,
        delta: u64,
        transient_pressure: u64,
        ext: ExternalUsage,
    ) -> Result<(), OutOfMemory> {
        if delta == 0 {
            return Ok(());
        }
        let next_cache = self
            .combined_cache_bytes(ext)
            .checked_add(delta)
            .ok_or(OutOfMemory)?;
        if next_cache > self.cache_target_with_ext(transient_pressure, ext) {
            return Err(OutOfMemory);
        }
        let next_total = self
            .total_used_bytes
            .checked_add(delta)
            .ok_or(OutOfMemory)?;
        let next_combined = next_total
            .checked_add(ext.non_cache_bytes)
            .and_then(|v| v.checked_add(ext.cache_bytes))
            .ok_or(OutOfMemory)?;
        if next_combined > self.total_budget_bytes {
            return Err(OutOfMemory);
        }
        self.cache_meta_bytes += delta;
        self.total_used_bytes = next_total;
        Ok(())
    }

    /// Attempts to charge `delta` bytes of cache metadata within `cache_target_bytes` and
    /// `total_budget_bytes`.
    pub fn try_charge_cache_meta(&mut self, delta: u64) -> Result<(), OutOfMemory> {
        self.try_charge_cache_meta_with_ext(delta, 0, ExternalUsage::default())
    }

    /// Releases `delta` bytes of cache metadata.
    pub fn release_cache_meta(&mut self, delta: u64) {
        if delta == 0 {
            return;
        }
        debug_assert!(self.cache_meta_bytes >= delta);
        debug_assert!(self.total_used_bytes >= delta);
        self.cache_meta_bytes -= delta;
        self.total_used_bytes -= delta;
    }

    /// Attempts to claim `bytes` for a large cache entry within `cache_target_with_ext` and
    /// `total_budget_bytes`.
    pub fn try_claim_cache_large_with_ext(
        &mut self,
        bytes: u64,
        transient_pressure: u64,
        ext: ExternalUsage,
    ) -> Result<(), OutOfMemory> {
        if bytes == 0 {
            return Ok(());
        }
        let next_cache = self
            .combined_cache_bytes(ext)
            .checked_add(bytes)
            .ok_or(OutOfMemory)?;
        if next_cache > self.cache_target_with_ext(transient_pressure, ext) {
            return Err(OutOfMemory);
        }
        let next_total = self
            .total_used_bytes
            .checked_add(bytes)
            .ok_or(OutOfMemory)?;
        let next_combined = next_total
            .checked_add(ext.non_cache_bytes)
            .and_then(|v| v.checked_add(ext.cache_bytes))
            .ok_or(OutOfMemory)?;
        if next_combined > self.total_budget_bytes {
            return Err(OutOfMemory);
        }
        self.cache_large_bytes += bytes;
        self.total_used_bytes = next_total;
        Ok(())
    }

    /// Attempts to claim `bytes` for a large cache entry within `cache_target_with_pressure` and
    /// `total_budget_bytes`.
    pub fn try_claim_cache_large(
        &mut self,
        bytes: u64,
        transient_pressure: u64,
    ) -> Result<(), OutOfMemory> {
        self.try_claim_cache_large_with_ext(bytes, transient_pressure, ExternalUsage::default())
    }

    /// Releases `bytes` from the large cache entry bucket.
    pub fn release_cache_large(&mut self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        debug_assert!(self.cache_large_bytes >= bytes);
        debug_assert!(self.total_used_bytes >= bytes);
        self.cache_large_bytes -= bytes;
        self.total_used_bytes -= bytes;
    }

    /// Claims one physical slab for `QueryWork` or `WriteBuffer` accounting for disjoint `ext` and
    /// updates hysteresis.
    pub fn try_claim_work_slab_with_ext(
        &mut self,
        owner: SlabOwner,
        ext: ExternalUsage,
        now_nanos: u64,
    ) -> Result<(), OutOfMemory> {
        match owner {
            SlabOwner::CacheSlab => self.try_claim_cache_slab_with_ext(0, ext),
            SlabOwner::QueryWork | SlabOwner::WriteBuffer => {
                let sz = self.slab_bytes;
                let next_total = self.total_used_bytes.checked_add(sz).ok_or(OutOfMemory)?;
                let next_combined = next_total
                    .checked_add(ext.non_cache_bytes)
                    .and_then(|v| v.checked_add(ext.cache_bytes))
                    .ok_or(OutOfMemory)?;
                if next_combined > self.total_budget_bytes {
                    return Err(OutOfMemory);
                }
                match owner {
                    SlabOwner::QueryWork => self.work_slab_bytes += sz,
                    SlabOwner::WriteBuffer => self.write_buffer_bytes += sz,
                    SlabOwner::CacheSlab => unreachable!(),
                }
                self.total_used_bytes = next_total;
                self.observe_non_cache(self.combined_non_cache_bytes(ext), now_nanos);
                Ok(())
            }
        }
    }

    /// Claims one physical slab for `QueryWork` or `WriteBuffer` and updates hysteresis.
    pub fn try_claim_work_slab(
        &mut self,
        owner: SlabOwner,
        now_nanos: u64,
    ) -> Result<(), OutOfMemory> {
        self.try_claim_work_slab_with_ext(owner, ExternalUsage::default(), now_nanos)
    }

    /// Releases one physical slab from `owner` and updates hysteresis.
    pub fn return_work_slab(&mut self, owner: SlabOwner, now_nanos: u64) {
        self.return_work_slab_with_ext(owner, ExternalUsage::default(), now_nanos);
    }

    /// Releases one physical slab from `owner` and updates hysteresis against the exact disjoint
    /// non-cache sum `non_cache_used_bytes + ext.non_cache_bytes`.
    pub fn return_work_slab_with_ext(
        &mut self,
        owner: SlabOwner,
        ext: ExternalUsage,
        now_nanos: u64,
    ) {
        match owner {
            SlabOwner::CacheSlab => self.return_cache_slab(),
            SlabOwner::QueryWork => {
                let sz = self.slab_bytes;
                debug_assert!(self.work_slab_bytes >= sz);
                debug_assert!(self.total_used_bytes >= sz);
                self.work_slab_bytes -= sz;
                self.total_used_bytes -= sz;
                let observed = self.combined_non_cache_bytes(ext);
                self.observe_non_cache(observed, now_nanos);
            }
            SlabOwner::WriteBuffer => {
                let sz = self.slab_bytes;
                debug_assert!(self.write_buffer_bytes >= sz);
                debug_assert!(self.total_used_bytes >= sz);
                self.write_buffer_bytes -= sz;
                self.total_used_bytes -= sz;
                let observed = self.combined_non_cache_bytes(ext);
                self.observe_non_cache(observed, now_nanos);
            }
        }
    }

    /// Gap-free atomic transfer of one physical slab from `from` to `to` without releasing bytes
    /// back into `total_used_bytes` (so contending consumers at 100% cap cannot steal the slab).
    /// On failure, state is untouched (no speculative `non_cache_high_water` mutation).
    pub fn transfer_slab(
        &mut self,
        from: SlabOwner,
        to: SlabOwner,
        transient_pressure: u64,
        now_nanos: u64,
    ) -> Result<(), OutOfMemory> {
        self.transfer_slab_with_ext(
            from,
            to,
            transient_pressure,
            ExternalUsage::default(),
            now_nanos,
        )
    }

    /// Like [`Self::transfer_slab`], accounting for disjoint external usage `ext` via exact
    /// addition in both cache-target admission and hysteresis updates.
    pub fn transfer_slab_with_ext(
        &mut self,
        from: SlabOwner,
        to: SlabOwner,
        transient_pressure: u64,
        ext: ExternalUsage,
        now_nanos: u64,
    ) -> Result<(), OutOfMemory> {
        if from == to {
            return Ok(());
        }
        let sz = self.slab_bytes;
        let from_bucket = match from {
            SlabOwner::CacheSlab => self.cache_slab_bytes,
            SlabOwner::QueryWork => self.work_slab_bytes,
            SlabOwner::WriteBuffer => self.write_buffer_bytes,
        };
        if from_bucket < sz {
            return Err(OutOfMemory);
        }
        if to == SlabOwner::CacheSlab {
            let next_non_cache = self
                .non_cache_used_bytes()
                .saturating_sub(sz)
                .saturating_add(ext.non_cache_bytes);
            let mut next_hs = HysteresisState {
                high_water: self.non_cache_high_water,
                last_increase_nanos: self.last_increase_nanos,
            };
            let next_hw = next_hs.observe(
                next_non_cache,
                self.total_budget_bytes,
                sz,
                self.release_delay_nanos,
                now_nanos,
            );
            let target = if self.total_budget_bytes == u64::MAX {
                u64::MAX
            } else {
                let reserved = next_hw
                    .max(next_non_cache)
                    .saturating_add(transient_pressure)
                    .max(self.work_reserve_bytes);
                self.total_budget_bytes.saturating_sub(reserved)
            };
            let next_cache = self
                .combined_cache_bytes(ext)
                .checked_add(sz)
                .ok_or(OutOfMemory)?;
            if next_cache > target {
                return Err(OutOfMemory);
            }
        }
        match from {
            SlabOwner::CacheSlab => self.cache_slab_bytes -= sz,
            SlabOwner::QueryWork => self.work_slab_bytes -= sz,
            SlabOwner::WriteBuffer => self.write_buffer_bytes -= sz,
        }
        match to {
            SlabOwner::CacheSlab => self.cache_slab_bytes += sz,
            SlabOwner::QueryWork => self.work_slab_bytes += sz,
            SlabOwner::WriteBuffer => self.write_buffer_bytes += sz,
        }
        let observed = self.combined_non_cache_bytes(ext);
        self.observe_non_cache(observed, now_nanos);
        Ok(())
    }

    /// Returns `true` iff all conservation, bound, and hysteresis invariants hold.
    #[must_use]
    pub const fn invariants_hold(&self) -> bool {
        let Some(c1) = self.cache_slab_bytes.checked_add(self.cache_meta_bytes) else {
            return false;
        };
        let Some(c2) = c1.checked_add(self.cache_large_bytes) else {
            return false;
        };
        let Some(c3) = c2.checked_add(self.work_slab_bytes) else {
            return false;
        };
        let Some(sum) = c3.checked_add(self.write_buffer_bytes) else {
            return false;
        };
        sum == self.total_used_bytes
            && self.total_used_bytes <= self.total_budget_bytes
            && self.non_cache_high_water <= self.total_budget_bytes
            && self.cache_target_bytes() <= self.total_budget_bytes
    }
}

/// Snapshot of live [`MemoryArbitrator`] accounting and free-list telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArbitratorSnapshot {
    /// Configured total physical byte ceiling (`u64::MAX` when unlimited).
    pub total_budget_bytes: u64,
    /// Fixed physical slab size in bytes.
    pub slab_bytes: usize,
    /// Live accounted bytes across all five arbitrator buckets.
    pub total_used_bytes: u64,
    /// Total live accounted bytes across the shared engine ledger (`MemoryManager` + `MemoryArbitrator`).
    pub ledger_total_used_bytes: u64,
    /// Live cache physical slab bytes.
    pub cache_slab_bytes: u64,
    /// Live cache metadata bytes.
    pub cache_meta_bytes: u64,
    /// Live cache large-entry bytes.
    pub cache_large_bytes: u64,
    /// Live query working slab bytes.
    pub work_slab_bytes: u64,
    /// Live write-buffer slab bytes.
    pub write_buffer_bytes: u64,
    /// Current smoothed non-cache high-water mark (bytes).
    pub non_cache_high_water_bytes: u64,
    /// Current dynamic combined cache target (bytes).
    pub cache_target_bytes: u64,
    /// Number of physical slabs cached in the free-list.
    pub free_list_slabs: usize,
    /// Total bytes held in the free-list (`free_list_slabs * slab_bytes`).
    pub free_list_bytes: u64,
    /// Cumulative slabs freshly allocated from the OS allocator.
    pub slabs_allocated_from_os: u64,
    /// Cumulative slabs satisfied from the free-list without OS allocation.
    pub slabs_reused_from_freelist: u64,
    /// Cumulative slabs returned to the OS via `trim_free_list` or free-list cap overflow.
    pub slabs_trimmed_to_os: u64,
}
