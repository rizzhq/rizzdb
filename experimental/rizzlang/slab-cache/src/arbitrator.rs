//! Lock-free pull-based `MemoryArbitrator` and physical fixed-size `Slab` pool (Track 1 v2).
//!
//! Additions in v2:
//! - Dedicated 1-slab compaction scratch loan (`borrow_compaction_slab` / `return_compaction_slab`)
//!   accounted inside `total_budget_bytes`, so 2-into-1 LSA slab merging can always run even at
//!   100% cache occupancy without OOM or temporary heap allocations.
//! - Transparent free-list byte reporting (`free_list_bytes`) and `write_buffer_bytes` class
//!   for 3-way `Cache <-> Query <-> WriteBuffer` arbitration.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Default physical slab size: 128 KiB (works cleanly even on 16 MiB embedded DB budgets
/// across 16 shards, unlike 2 MiB-per-shard slabs).
pub const DEFAULT_SLAB_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory;

/// A fixed-size physical memory slab (`Box<[u8]>` allocated once at exact `slab_bytes` length
/// and never resized).
pub struct Slab {
    bytes: Box<[u8]>,
}

impl Slab {
    fn allocate(slab_bytes: usize) -> Self {
        Self {
            bytes: vec![0u8; slab_bytes].into_boxed_slice(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

/// Snapshot of live arbitrator accounting across all memory consumers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArbitratorSnapshot {
    pub total_budget_bytes: u64,
    pub slab_bytes: usize,
    pub total_used_bytes: u64,
    pub cache_slab_bytes: u64,
    pub cache_meta_bytes: u64,
    pub cache_large_bytes: u64,
    pub work_slab_bytes: u64,
    pub write_buffer_bytes: u64,
    pub free_list_slabs: usize,
    pub free_list_bytes: u64,
    pub slabs_allocated_from_os: u64,
    pub slabs_reused_from_freelist: u64,
}

/// Lock-free pull-based physical memory arbitrator.
pub struct MemoryArbitrator {
    total_budget_bytes: u64,
    slab_bytes: usize,
    /// Minimum headroom reserved for working memory / emergency reserve.
    work_reserve_bytes: u64,
    total_used_bytes: AtomicU64,
    cache_slab_bytes: AtomicU64,
    cache_meta_bytes: AtomicU64,
    cache_large_bytes: AtomicU64,
    work_slab_bytes: AtomicU64,
    write_buffer_bytes: AtomicU64,
    /// Leaf free-list lock (never calls out while held).
    free_slabs: Mutex<Vec<Slab>>,
    free_list_count: AtomicUsize,
    slabs_allocated_from_os: AtomicU64,
    slabs_reused_from_freelist: AtomicU64,
}

impl MemoryArbitrator {
    /// Creates an arbitrator with hard physical ceiling `total_budget_bytes` and fixed
    /// `slab_bytes` (power of two >= 4 KiB).
    pub fn new(total_budget_bytes: u64, slab_bytes: usize, work_reserve_bytes: u64) -> Arc<Self> {
        assert!(
            slab_bytes >= 4096 && slab_bytes.is_power_of_two(),
            "slab_bytes must be a power of two >= 4 KiB"
        );
        let reserve = work_reserve_bytes.min(total_budget_bytes / 2);
        Arc::new(Self {
            total_budget_bytes,
            slab_bytes,
            work_reserve_bytes: reserve,
            total_used_bytes: AtomicU64::new(0),
            cache_slab_bytes: AtomicU64::new(0),
            cache_meta_bytes: AtomicU64::new(0),
            cache_large_bytes: AtomicU64::new(0),
            work_slab_bytes: AtomicU64::new(0),
            write_buffer_bytes: AtomicU64::new(0),
            free_slabs: Mutex::new(Vec::new()),
            free_list_count: AtomicUsize::new(0),
            slabs_allocated_from_os: AtomicU64::new(0),
            slabs_reused_from_freelist: AtomicU64::new(0),
        })
    }

    #[inline]
    pub fn slab_bytes(&self) -> usize {
        self.slab_bytes
    }

    #[inline]
    pub fn total_budget_bytes(&self) -> u64 {
        self.total_budget_bytes
    }

    /// Lock-free dynamic target for `SlabCache`: expands to fill idle RAM up to
    /// `total_budget - max(work_reserve, work_slab_bytes + write_buffer_bytes)` and shrinks
    /// automatically as queries or write buffers claim physical slabs.
    #[inline]
    pub fn cache_target_bytes(&self) -> u64 {
        let non_cache = self.work_slab_bytes.load(Ordering::Acquire)
            + self.write_buffer_bytes.load(Ordering::Acquire);
        let reserved = non_cache.max(self.work_reserve_bytes);
        self.total_budget_bytes.saturating_sub(reserved)
    }

    #[inline]
    pub fn cache_shard_target_bytes(&self, shards: usize) -> u64 {
        let s = shards.max(1) as u64;
        self.cache_target_bytes() / s
    }

    fn try_claim_budget(&self, bytes: u64) -> Result<(), OutOfMemory> {
        if bytes == 0 {
            return Ok(());
        }
        let mut cur = self.total_used_bytes.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(bytes).ok_or(OutOfMemory)?;
            if next > self.total_budget_bytes {
                return Err(OutOfMemory);
            }
            match self.total_used_bytes.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_budget(&self, bytes: u64) {
        if bytes > 0 {
            self.total_used_bytes.fetch_sub(bytes, Ordering::AcqRel);
        }
    }

    fn pop_or_alloc_slab(&self) -> Slab {
        let popped = {
            let mut guard = self.free_slabs.lock().unwrap_or_else(|e| e.into_inner());
            let s = guard.pop();
            if s.is_some() {
                self.free_list_count.store(guard.len(), Ordering::Release);
            }
            s
        };
        match popped {
            Some(slab) => {
                self.slabs_reused_from_freelist
                    .fetch_add(1, Ordering::Relaxed);
                slab
            }
            None => {
                self.slabs_allocated_from_os.fetch_add(1, Ordering::Relaxed);
                Slab::allocate(self.slab_bytes)
            }
        }
    }

    fn push_free_slab(&self, slab: Slab) {
        let max_cached_free = ((self.total_budget_bytes as usize) / self.slab_bytes).max(4);
        let mut guard = self.free_slabs.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < max_cached_free {
            guard.push(slab);
            self.free_list_count.store(guard.len(), Ordering::Release);
        }
    }

    /// Borrows a temporary physical slab solely for 2-into-1 LSA compaction (the caller MUST
    /// immediately return 2 emptied slabs via `return_compaction_slab` + `return_cache_slab`,
    /// resulting in net `-1` slab used!).
    pub fn borrow_compaction_slab(&self) -> Slab {
        self.pop_or_alloc_slab()
    }

    /// Returns a temporary compaction slab to the free-list without touching budget counters.
    pub fn return_compaction_slab(&self, slab: Slab) {
        self.push_free_slab(slab);
    }

    pub fn try_claim_cache_slab(&self) -> Result<Slab, OutOfMemory> {
        let sz = self.slab_bytes as u64;
        if self.cache_used_bytes().saturating_add(sz) > self.cache_target_bytes() {
            return Err(OutOfMemory);
        }
        self.try_claim_budget(sz)?;
        self.cache_slab_bytes.fetch_add(sz, Ordering::AcqRel);
        Ok(self.pop_or_alloc_slab())
    }

    pub fn return_cache_slab(&self, slab: Slab) {
        let sz = slab.len() as u64;
        self.push_free_slab(slab);
        self.cache_slab_bytes.fetch_sub(sz, Ordering::AcqRel);
        self.release_budget(sz);
    }

    pub fn try_charge_cache_meta(&self, delta: u64) -> Result<(), OutOfMemory> {
        self.try_claim_budget(delta)?;
        self.cache_meta_bytes.fetch_add(delta, Ordering::AcqRel);
        Ok(())
    }

    pub fn release_cache_meta(&self, delta: u64) {
        if delta > 0 {
            self.cache_meta_bytes.fetch_sub(delta, Ordering::AcqRel);
            self.release_budget(delta);
        }
    }

    pub fn try_claim_cache_large(&self, bytes: u64) -> Result<(), OutOfMemory> {
        if self.cache_used_bytes().saturating_add(bytes) > self.cache_target_bytes() {
            return Err(OutOfMemory);
        }
        self.try_claim_budget(bytes)?;
        self.cache_large_bytes.fetch_add(bytes, Ordering::AcqRel);
        Ok(())
    }

    pub fn release_cache_large(&self, bytes: u64) {
        if bytes > 0 {
            self.cache_large_bytes.fetch_sub(bytes, Ordering::AcqRel);
            self.release_budget(bytes);
        }
    }

    /// Claims one working slab for a `Query` operator.
    pub fn try_claim_work_slab(self: &Arc<Self>) -> Result<WorkSlab, OutOfMemory> {
        let sz = self.slab_bytes as u64;
        self.try_claim_budget(sz)?;
        self.work_slab_bytes.fetch_add(sz, Ordering::AcqRel);
        Ok(WorkSlab {
            arb: Arc::clone(self),
            slab: Some(self.pop_or_alloc_slab()),
            is_write_buffer: false,
        })
    }

    /// Claims one physical slab for a `WriteBuffer` (memtable / flush buffer).
    pub fn try_claim_write_buffer_slab(self: &Arc<Self>) -> Result<WorkSlab, OutOfMemory> {
        let sz = self.slab_bytes as u64;
        self.try_claim_budget(sz)?;
        self.write_buffer_bytes.fetch_add(sz, Ordering::AcqRel);
        Ok(WorkSlab {
            arb: Arc::clone(self),
            slab: Some(self.pop_or_alloc_slab()),
            is_write_buffer: true,
        })
    }

    pub fn reserve_work_pressure(self: &Arc<Self>, bytes: u64) -> WorkPressureGuard {
        self.work_slab_bytes.fetch_add(bytes, Ordering::AcqRel);
        WorkPressureGuard {
            arb: Arc::clone(self),
            bytes,
        }
    }

    pub fn trim_free_list(&self) {
        let mut guard = self.free_slabs.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        guard.shrink_to_fit();
        self.free_list_count.store(0, Ordering::Release);
    }

    #[inline]
    pub fn cache_used_bytes(&self) -> u64 {
        self.cache_slab_bytes.load(Ordering::Acquire)
            + self.cache_meta_bytes.load(Ordering::Acquire)
            + self.cache_large_bytes.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> ArbitratorSnapshot {
        let free_slabs = self.free_list_count.load(Ordering::Acquire);
        ArbitratorSnapshot {
            total_budget_bytes: self.total_budget_bytes,
            slab_bytes: self.slab_bytes,
            total_used_bytes: self.total_used_bytes.load(Ordering::Acquire),
            cache_slab_bytes: self.cache_slab_bytes.load(Ordering::Acquire),
            cache_meta_bytes: self.cache_meta_bytes.load(Ordering::Acquire),
            cache_large_bytes: self.cache_large_bytes.load(Ordering::Acquire),
            work_slab_bytes: self.work_slab_bytes.load(Ordering::Acquire),
            write_buffer_bytes: self.write_buffer_bytes.load(Ordering::Acquire),
            free_list_slabs: free_slabs,
            free_list_bytes: (free_slabs as u64) * (self.slab_bytes as u64),
            slabs_allocated_from_os: self.slabs_allocated_from_os.load(Ordering::Relaxed),
            slabs_reused_from_freelist: self.slabs_reused_from_freelist.load(Ordering::Relaxed),
        }
    }
}

/// RAII working slab owned by a `Query` or `WriteBuffer` consumer; returns its physical 128 KiB
/// slab to the arbitrator free-list on drop.
pub struct WorkSlab {
    arb: Arc<MemoryArbitrator>,
    slab: Option<Slab>,
    is_write_buffer: bool,
}

impl WorkSlab {
    #[inline]
    pub fn len(&self) -> usize {
        self.slab.as_ref().expect("WorkSlab live").len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        self.slab.as_ref().expect("WorkSlab live").as_slice()
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.slab.as_mut().expect("WorkSlab live").as_mut_slice()
    }
}

impl Drop for WorkSlab {
    fn drop(&mut self) {
        if let Some(slab) = self.slab.take() {
            let sz = slab.len() as u64;
            self.arb.push_free_slab(slab);
            if self.is_write_buffer {
                self.arb.write_buffer_bytes.fetch_sub(sz, Ordering::AcqRel);
            } else {
                self.arb.work_slab_bytes.fetch_sub(sz, Ordering::AcqRel);
            }
            self.arb.release_budget(sz);
        }
    }
}

pub struct WorkPressureGuard {
    arb: Arc<MemoryArbitrator>,
    bytes: u64,
}

impl Drop for WorkPressureGuard {
    fn drop(&mut self) {
        self.arb
            .work_slab_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
