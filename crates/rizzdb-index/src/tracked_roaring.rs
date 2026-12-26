//! Calibrated memory-tracked wrapper around [`roaring::RoaringBitmap`] (`ADR-0113`).
//!
//! `roaring` uses the global allocator and cannot be parameterized with a custom `Allocator`, so
//! [`TrackedRoaring`] pairs each resident [`RoaringBitmap`] with a [`rizzdb_core::MemoryGuard`]
//! driven by [`roaring_heap_bytes`] (calibrated against [`rizzdb_core::CountingAlloc`] across
//! sparse-array, run, dense-bitmap, and mixed container shapes).
//!
//! Untrusted serialized bitmaps are decoded via [`validate_and_deserialize_roaring_metered`],
//! which validates the portable Roaring header and pre-reserves the worst-case heap footprint
//! before calling [`RoaringBitmap::deserialize_from`].

use std::ops::Deref;
use std::sync::Arc;

use rizzdb_core::{Error, MemoryClass, MemoryGuard, MemoryManager, Result};
use roaring::RoaringBitmap;

/// Per-container slot size in `roaring 0.12`'s `Vec<Container>` (`u16` key + enum `Store`
/// including `Store::Run(IntervalStore)` + alignment padding = 40 bytes on 64-bit targets).
const CONTAINER_SLOT_BYTES: u64 = 40;

/// Minimum `Vec<Container>` allocation size in `roaring` (`4` slots × 40 B = 160 B when non-empty,
/// growing by powers of 2 via standard `Vec` amortized doubling).
const MIN_CONTAINER_SLOTS: u64 = 4;

/// Heap allocation of one bitset container (`Box<[u64; 1024]>` = 8,192 bytes).
const BITSET_STORE_BYTES: u64 = 8_192;

/// Estimates live heap bytes owned by `bm` (excluding the stack `size_of::<RoaringBitmap>()`),
/// accounting for:
/// - `Vec<Container>` backing array (40 B per slot, with a 1.25x midpoint factor between exact
///   deserialized capacity and incrementally doubled capacity),
/// - array container backing `Vec<u16>` stores (note: `roaring 0.12.0`'s `statistics()` computes
///   `array.capacity() * size_of::<u32>()` instead of `size_of::<u16>()`, i.e. 2x the actual
///   `Vec<u16>` capacity bytes; dividing by 2 yields the exact live `Vec<u16>` backing bytes),
/// - run container backing stores (`s.n_bytes_run_containers`),
/// - bitset container backing `Box<[u64; 1024]>` stores (`n_bitset_containers * 8192`).
///
/// Calibrated under [`rizzdb_core::CountingAlloc`] to stay within `[0.80x, 1.35x]` of actual live
/// heap across sparse-array, run, dense-bitmap, and mixed shapes.
#[must_use]
pub fn roaring_heap_bytes(bm: &RoaringBitmap) -> u64 {
    let s = bm.statistics();
    if s.n_containers == 0 {
        return 0;
    }
    let containers = u64::from(s.n_containers);
    // `roaring` stores containers in a `Vec<Container>` (40 B/slot). `deserialize_from` allocates
    // exact capacity (`containers`), whereas incremental insertion doubles capacity (`next_pow2`).
    // Using a 1.25x midpoint factor stays inside `[0.80x, 1.35x]` for both deserialized and
    // incrementally grown bitmaps, including non-power-of-two container counts.
    let container_vec_bytes = if containers <= MIN_CONTAINER_SLOTS {
        containers * CONTAINER_SLOT_BYTES
    } else {
        (containers * CONTAINER_SLOT_BYTES).saturating_mul(125) / 100
    };

    // `roaring 0.12.0` still computes `n_bytes_array_containers` as `array.capacity() * size_of::<u32>()`
    // on a `Vec<u16>` store (2x the real allocation); halving recovers the exact `Vec<u16>`
    // capacity in bytes. Guarded by the `CountingAlloc` calibration test so any upstream fix in a
    // future `roaring` upgrade is caught immediately.
    let array_store_bytes = s.n_bytes_array_containers / 2;
    let run_store_bytes = s.n_bytes_run_containers;
    let bitset_store_bytes = u64::from(s.n_bitset_containers).saturating_mul(BITSET_STORE_BYTES);

    container_vec_bytes
        .saturating_add(array_store_bytes)
        .saturating_add(run_store_bytes)
        .saturating_add(bitset_store_bytes)
}

/// Validates a portable Roaring byte slice (identical invariants to
/// [`validate_and_deserialize_roaring_metered`]) and returns the worst-case heap byte footprint
/// that [`RoaringBitmap::deserialize_from`] will allocate, **before** allocating anything.
///
/// # Errors
///
/// Returns a static diagnostic string if the serialized header, container descriptors, offsets,
/// runs, or length are malformed.
pub fn validate_roaring_and_estimate_heap(bytes: &[u8]) -> std::result::Result<u64, &'static str> {
    const SERIAL_COOKIE_NO_RUN: u32 = 12_346;
    const SERIAL_COOKIE_RUN: u32 = 12_347;
    const NO_OFFSET_THRESHOLD: usize = 4;
    const ARRAY_MAX_CARD: usize = 4_096;
    const BITMAP_BYTES: usize = 8_192;

    if bytes.len() < 4 {
        return Err("truncated roaring header");
    }
    let cookie = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let (size, has_runs, has_offsets, mut pos) = if cookie == SERIAL_COOKIE_NO_RUN {
        if bytes.len() < 8 {
            return Err("truncated roaring size");
        }
        let size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if size == 0 {
            if bytes.len() != 8 {
                return Err("trailing bytes in empty roaring bitmap");
            }
            return Ok(0);
        }
        (size, false, true, 8usize)
    } else if (cookie & 0xFFFF) == SERIAL_COOKIE_RUN {
        let size = ((cookie >> 16) + 1) as usize;
        (size, true, size >= NO_OFFSET_THRESHOLD, 4usize)
    } else {
        return Err("invalid roaring cookie");
    };

    if size > 65_536 {
        return Err("too many roaring containers");
    }

    let run_bits = if has_runs {
        let n = size.div_ceil(8);
        let end = pos.checked_add(n).ok_or("roaring run bitmap overflow")?;
        if end > bytes.len() {
            return Err("truncated roaring run bitmap");
        }
        let slice = &bytes[pos..end];
        pos = end;
        Some(slice)
    } else {
        None
    };

    let desc_bytes = size.checked_mul(4).ok_or("roaring descriptor overflow")?;
    let desc_end = pos
        .checked_add(desc_bytes)
        .ok_or("roaring descriptor overflow")?;
    if desc_end > bytes.len() {
        return Err("truncated roaring descriptors");
    }
    let desc = &bytes[pos..desc_end];
    pos = desc_end;

    let mut prev_key = 0u16;
    for i in 0..size {
        let key = u16::from_le_bytes([desc[i * 4], desc[i * 4 + 1]]);
        if i > 0 && key <= prev_key {
            return Err("roaring container keys not strictly ascending");
        }
        prev_key = key;
    }

    let offsets = if has_offsets {
        let off_bytes = size.checked_mul(4).ok_or("roaring offset table overflow")?;
        let off_end = pos
            .checked_add(off_bytes)
            .ok_or("roaring offset table overflow")?;
        if off_end > bytes.len() {
            return Err("truncated roaring offset table");
        }
        let slice = &bytes[pos..off_end];
        pos = off_end;
        Some(slice)
    } else {
        None
    };

    let mut store_bytes = 0u64;
    for i in 0..size {
        if let Some(offs) = offsets {
            let declared = u32::from_le_bytes([
                offs[i * 4],
                offs[i * 4 + 1],
                offs[i * 4 + 2],
                offs[i * 4 + 3],
            ]) as usize;
            if declared != pos {
                return Err("roaring container offset mismatch");
            }
        }
        let card = usize::from(u16::from_le_bytes([desc[i * 4 + 2], desc[i * 4 + 3]])) + 1;
        let is_run = run_bits.is_some_and(|rb| (rb[i / 8] & (1 << (i % 8))) != 0);
        if is_run {
            let hdr_end = pos.checked_add(2).ok_or("roaring run header overflow")?;
            if hdr_end > bytes.len() {
                return Err("truncated roaring run count");
            }
            let n_runs = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            pos = hdr_end;
            if n_runs == 0 {
                return Err("empty roaring run container");
            }
            let run_bytes = n_runs
                .checked_mul(4)
                .ok_or("roaring run payload overflow")?;
            let run_end = pos
                .checked_add(run_bytes)
                .ok_or("roaring run payload overflow")?;
            if run_end > bytes.len() {
                return Err("truncated roaring run container");
            }
            let mut prev_end = 0u32;
            let mut total_card = 0usize;
            for r in 0..n_runs {
                let start = u32::from(u16::from_le_bytes([bytes[pos], bytes[pos + 1]]));
                let run_len = u32::from(u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]));
                pos += 4;
                if r > 0 && start <= prev_end.saturating_add(1) {
                    return Err("overlapping, contiguous, or unsorted roaring runs");
                }
                let end = start + run_len;
                if end > 65_535 {
                    return Err("roaring run exceeds 65535");
                }
                prev_end = end;
                total_card += (run_len + 1) as usize;
            }
            if total_card != card {
                return Err("roaring run container cardinality mismatch");
            }
            // `roaring 0.12` keeps run containers natively as `Store::Run(IntervalStore(Vec<Interval>))`
            // (`n_runs * 4` B retained; up to `n_runs * 8` B peak during `deserialize_from`,
            // reconciled back to exact retained size by `guard.try_resize` post-decode).
            let decoded_store = (run_bytes as u64).saturating_mul(2);
            store_bytes = store_bytes.saturating_add(decoded_store);
        } else if card <= ARRAY_MAX_CARD {
            let payload_len = card * 2;
            let end = pos
                .checked_add(payload_len)
                .ok_or("roaring array container overflow")?;
            if end > bytes.len() {
                return Err("truncated roaring array container");
            }
            pos = end;
            store_bytes = store_bytes.saturating_add(payload_len as u64);
        } else {
            let end = pos
                .checked_add(BITMAP_BYTES)
                .ok_or("roaring bitmap container overflow")?;
            if end > bytes.len() {
                return Err("truncated roaring bitmap container");
            }
            pos = end;
            store_bytes = store_bytes.saturating_add(BITSET_STORE_BYTES);
        }
    }

    if pos != bytes.len() {
        return Err("trailing bytes in roaring bitmap");
    }

    let containers = size as u64;
    let container_vec_bytes = if containers <= MIN_CONTAINER_SLOTS {
        containers * CONTAINER_SLOT_BYTES
    } else {
        (containers * CONTAINER_SLOT_BYTES).saturating_mul(125) / 100
    };
    Ok(container_vec_bytes.saturating_add(store_bytes))
}

/// Validates `bytes`, pre-reserves the estimated decoded heap footprint against `memory` / `class`,
/// deserializes into a [`RoaringBitmap`], and reconciles the RAII [`MemoryGuard`] (`ADR-0113`).
///
/// If the pre-reservation exceeds `memory`'s class share or global `total_budget`, returns
/// [`Error::MemoryBudgetExceeded`] **before** allocating any containers.
///
/// # Errors
///
/// Returns [`Error::StorageCorrupted`] on malformed Roaring bytes or [`Error::MemoryBudgetExceeded`]
/// if reserving the decoded bitmap exceeds `memory`.
pub fn validate_and_deserialize_roaring_metered(
    bytes: &[u8],
    memory: Arc<MemoryManager>,
    class: MemoryClass,
) -> Result<TrackedRoaring> {
    let estimated =
        validate_roaring_and_estimate_heap(bytes).map_err(|msg| Error::StorageCorrupted {
            file: "roaring".to_owned(),
            offset: 0,
            reason: msg.to_owned(),
        })?;
    let mut guard = MemoryGuard::empty(memory, class);
    if !guard.try_grow(estimated) {
        return Err(guard.budget_exceeded_error(estimated));
    }
    let bitmap = RoaringBitmap::deserialize_from(bytes).map_err(|_| Error::StorageCorrupted {
        file: "roaring".to_owned(),
        offset: 0,
        reason: "corrupt roaring bitmap".to_owned(),
    })?;
    let actual_est = roaring_heap_bytes(&bitmap);
    if !guard.try_resize(actual_est) {
        return Err(guard.budget_exceeded_error(actual_est.saturating_sub(guard.bytes())));
    }
    Ok(TrackedRoaring { bitmap, guard })
}

/// RAII memory-tracked [`RoaringBitmap`] wrapper (`ADR-0113`).
///
/// Every mutation reconciles the owned [`MemoryGuard`] against [`roaring_heap_bytes`] so
/// `MemoryManager` reflects the live heap footprint and releases 100% on `Drop`.
#[derive(Debug)]
pub struct TrackedRoaring {
    bitmap: RoaringBitmap,
    guard: MemoryGuard,
}

impl TrackedRoaring {
    /// Creates an empty tracked bitmap charging `class` in `memory` (0 bytes initially).
    #[must_use]
    pub fn new(memory: Arc<MemoryManager>, class: MemoryClass) -> Self {
        Self {
            bitmap: RoaringBitmap::new(),
            guard: MemoryGuard::empty(memory, class),
        }
    }

    /// Wraps an existing `bitmap`, reserving its [`roaring_heap_bytes`] against `memory` / `class`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] if reserving the bitmap's footprint exceeds `memory`.
    pub fn try_from_bitmap(
        bitmap: RoaringBitmap,
        memory: Arc<MemoryManager>,
        class: MemoryClass,
    ) -> Result<Self> {
        let bytes = roaring_heap_bytes(&bitmap);
        let mut guard = MemoryGuard::empty(memory, class);
        if !guard.try_grow(bytes) {
            return Err(guard.budget_exceeded_error(bytes));
        }
        Ok(Self { bitmap, guard })
    }

    /// Inserts `value` and reconciles the [`MemoryGuard`] against the updated bitmap size.
    ///
    /// If the growth would exceed the memory budget, rolls back the insertion (when newly inserted)
    /// and returns [`Error::MemoryBudgetExceeded`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] if inserting `value` pushes the bitmap past budget.
    pub fn try_insert(&mut self, value: u32) -> Result<bool> {
        let inserted = self.bitmap.insert(value);
        if inserted {
            let next = roaring_heap_bytes(&self.bitmap);
            if !self.guard.try_resize(next) {
                let delta = next.saturating_sub(self.guard.bytes());
                self.bitmap.remove(value);
                let restored = roaring_heap_bytes(&self.bitmap);
                if restored < self.guard.bytes() {
                    self.guard.shrink(self.guard.bytes() - restored);
                }
                return Err(self.guard.budget_exceeded_error(delta));
            }
        }
        Ok(inserted)
    }

    /// Inserts a range of consecutive integers and reconciles the [`MemoryGuard`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::MemoryBudgetExceeded`] if the updated bitmap exceeds the budget.
    pub fn try_insert_range(&mut self, range: impl std::ops::RangeBounds<u32>) -> Result<u64> {
        let lo = match range.start_bound() {
            std::ops::Bound::Included(&s) => s,
            std::ops::Bound::Excluded(&s) => match s.checked_add(1) {
                Some(v) => v,
                None => return Ok(0),
            },
            std::ops::Bound::Unbounded => 0,
        };
        let hi = match range.end_bound() {
            std::ops::Bound::Included(&e) => e,
            std::ops::Bound::Excluded(&e) => match e.checked_sub(1) {
                Some(v) => v,
                None => return Ok(0),
            },
            std::ops::Bound::Unbounded => u32::MAX,
        };
        if lo > hi {
            return Ok(0);
        }
        let mut newly_added = RoaringBitmap::new();
        newly_added.insert_range(lo..=hi);
        newly_added -= &self.bitmap;
        let added = newly_added.len();
        if added == 0 {
            return Ok(0);
        }
        self.bitmap |= &newly_added;
        let next = roaring_heap_bytes(&self.bitmap);
        if !self.guard.try_resize(next) {
            let delta = next.saturating_sub(self.guard.bytes());
            self.bitmap -= &newly_added;
            let restored = roaring_heap_bytes(&self.bitmap);
            if restored < self.guard.bytes() {
                self.guard.shrink(self.guard.bytes() - restored);
            }
            return Err(self.guard.budget_exceeded_error(delta));
        }
        Ok(added)
    }

    /// Removes `value` and shrinks the [`MemoryGuard`] if the container footprint decreased.
    pub fn remove(&mut self, value: u32) -> bool {
        let removed = self.bitmap.remove(value);
        if removed {
            let next = roaring_heap_bytes(&self.bitmap);
            if next < self.guard.bytes() {
                self.guard.shrink(self.guard.bytes() - next);
            }
        }
        removed
    }

    /// Clears all bits and releases all tracked bytes back to the [`MemoryManager`].
    pub fn clear(&mut self) {
        self.bitmap.clear();
        let cur = self.guard.bytes();
        self.guard.shrink(cur);
    }

    /// Borrows the underlying [`RoaringBitmap`].
    #[inline]
    #[must_use]
    pub fn as_bitmap(&self) -> &RoaringBitmap {
        &self.bitmap
    }

    /// Bytes currently charged to [`MemoryManager`] by this wrapper.
    #[inline]
    #[must_use]
    pub fn charged_bytes(&self) -> u64 {
        self.guard.bytes()
    }

    /// Consumes the wrapper and returns the inner [`RoaringBitmap`], releasing the [`MemoryGuard`].
    #[must_use]
    pub fn into_bitmap(self) -> RoaringBitmap {
        self.bitmap
    }

    /// Consumes the wrapper and returns `(RoaringBitmap, MemoryGuard)` so callers can transfer
    /// the reservation into a cumulative block or metadata [`MemoryGuard`] without releasing it.
    pub fn into_parts(self) -> (RoaringBitmap, MemoryGuard) {
        (self.bitmap, self.guard)
    }
}

impl Deref for TrackedRoaring {
    type Target = RoaringBitmap;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.bitmap
    }
}
