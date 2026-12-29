//! Pure `no_std` bitmapped slot-class accounting kernel for 128 KiB physical cache slabs
//! (`ADR-0122`).
//!
//! Each physical cache slab is formatted for one of five power-of-two slot size classes
//! (`4 KiB`, `8 KiB`, `16 KiB`, `32 KiB`, `64 KiB`), giving 32, 16, 8, 4, or 2 slots per
//! 128 KiB slab. Free slots are tracked in a single `u32` bitmap (`free_mask`), enabling O(1)
//! allocation (`trailing_zeros`) and O(1) slot reclamation with zero heap allocations and zero
//! compaction copies.
//!
//! This kernel is used directly inside `SizeClassSlabCache` and verified exhaustively by
//! unbounded mathematical induction in `crates/rizzdb-core/src/verify_kani.rs`.

/// Number of fixed power-of-two inline size classes per physical cache slab (`ADR-0122`).
pub const NUM_SIZE_CLASSES: usize = 5;

/// Fixed slot byte sizes for the five inline size classes (`4K`, `8K`, `16K`, `32K`, `64K`).
pub const SIZE_CLASS_BYTES: [usize; NUM_SIZE_CLASSES] =
    [4 * 1024, 8 * 1024, 16 * 1024, 32 * 1024, 64 * 1024];

/// Maximum slots tracked in one slab (`128 KiB / 4 KiB = 32`, fits in one `u32` bitmap).
pub const MAX_SLAB_SLOTS: usize = 32;

/// Sentinel index for an unoccupied slot or absent intrusive-list link.
pub const SLAB_NONE_IDX: u32 = u32::MAX;

/// Maps an entry payload length `len` to its smallest fitting inline size class (`0..5`), or
/// `None` if `len == 0` or `len > max_inline` (routing to the bounded `Large` tier).
#[inline]
#[must_use]
pub const fn size_class_for(len: usize, max_inline: usize) -> Option<usize> {
    if len == 0 || len > max_inline {
        return None;
    }
    let mut i = 0;
    while i < NUM_SIZE_CLASSES {
        if len <= SIZE_CLASS_BYTES[i] {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Computes the valid slot bitmask for `slots_total` (`1..=32`).
#[inline]
#[must_use]
pub const fn valid_slot_mask(slots_total: u8) -> u32 {
    if slots_total == 0 {
        0
    } else if slots_total >= 32 {
        u32::MAX
    } else {
        (1u32 << slots_total) - 1
    }
}

/// Pure `no_std` slot-bitmap and pin-count state machine for one formatted physical cache slab
/// (`ADR-0122`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlabSlotBitmap {
    /// Size class index (`0..NUM_SIZE_CLASSES`).
    class: u8,
    /// Number of fixed slots in this slab (`1..=MAX_SLAB_SLOTS`).
    slots_total: u8,
    /// Bit `i == 1` iff slot `i` (`0..slots_total`) is free.
    free_mask: u32,
    /// Number of currently occupied slots (`slots_total - free_mask.count_ones()`).
    live_count: u8,
    /// Number of active reader pins referencing entries inside this slab.
    pin_count: u32,
    /// Entry identifier occupying each slot (`SLAB_NONE_IDX` when free).
    occupants: [u32; MAX_SLAB_SLOTS],
}

impl SlabSlotBitmap {
    /// Creates a fresh empty bitmap formatted for `class` on a physical slab of `slab_bytes`.
    ///
    /// # Panics
    ///
    /// Panics if `class >= NUM_SIZE_CLASSES` or `slab_bytes < SIZE_CLASS_BYTES[class]`.
    #[must_use]
    pub const fn new(class: usize, slab_bytes: usize) -> Self {
        assert!(class < NUM_SIZE_CLASSES, "invalid slab size class");
        let slot_sz = SIZE_CLASS_BYTES[class];
        let count = slab_bytes / slot_sz;
        assert!(count >= 1, "slab_bytes too small for size class");
        let slots_total = if count > MAX_SLAB_SLOTS {
            MAX_SLAB_SLOTS as u8
        } else {
            count as u8
        };
        Self {
            class: class as u8,
            slots_total,
            free_mask: valid_slot_mask(slots_total),
            live_count: 0,
            pin_count: 0,
            occupants: [SLAB_NONE_IDX; MAX_SLAB_SLOTS],
        }
    }

    /// Constructs a raw [`SlabSlotBitmap`] state for unbounded Kani induction proofs.
    #[cfg(kani)]
    #[must_use]
    pub(crate) const fn from_raw_for_kani(
        class: u8,
        slots_total: u8,
        free_mask: u32,
        live_count: u8,
        pin_count: u32,
        occupants: [u32; MAX_SLAB_SLOTS],
    ) -> Self {
        Self {
            class,
            slots_total,
            free_mask,
            live_count,
            pin_count,
            occupants,
        }
    }

    /// Size class index (`0..NUM_SIZE_CLASSES`).
    #[inline]
    #[must_use]
    pub const fn class(&self) -> u8 {
        self.class
    }

    /// Number of fixed slots in this slab (`1..=MAX_SLAB_SLOTS`).
    #[inline]
    #[must_use]
    pub const fn slots_total(&self) -> u8 {
        self.slots_total
    }

    /// Bitmask where bit `i == 1` iff slot `i` (`0..slots_total`) is free.
    #[inline]
    #[must_use]
    pub const fn free_mask(&self) -> u32 {
        self.free_mask
    }

    /// Number of currently occupied slots.
    #[inline]
    #[must_use]
    pub const fn live_count(&self) -> u8 {
        self.live_count
    }

    /// Number of active reader pins referencing entries inside this slab.
    #[inline]
    #[must_use]
    pub const fn pin_count(&self) -> u32 {
        self.pin_count
    }

    /// Occupant entry identifiers across all slots (`SLAB_NONE_IDX` when free).
    #[inline]
    #[must_use]
    pub const fn occupants(&self) -> [u32; MAX_SLAB_SLOTS] {
        self.occupants
    }

    /// Reformats an empty, unpinned slab bitmap to a new `class` (`0..NUM_SIZE_CLASSES`).
    ///
    /// # Panics
    ///
    /// Panics if the slab is non-empty, pinned, or `class` / `slab_bytes` is invalid.
    pub fn reformat(&mut self, class: usize, slab_bytes: usize) {
        assert!(
            self.is_empty_unpinned(),
            "cannot reformat a non-empty or pinned slab"
        );
        *self = Self::new(class, slab_bytes);
    }

    /// Fixed byte size of each slot in this slab's current class.
    #[inline]
    #[must_use]
    pub const fn slot_bytes(&self) -> usize {
        SIZE_CLASS_BYTES[self.class as usize]
    }

    /// Byte offset of `slot_idx` inside the physical slab.
    #[inline]
    #[must_use]
    pub const fn slot_offset(&self, slot_idx: u8) -> usize {
        (slot_idx as usize) * self.slot_bytes()
    }

    /// Valid slot bitmask for `0..self.slots_total`.
    #[inline]
    #[must_use]
    pub const fn valid_mask(&self) -> u32 {
        valid_slot_mask(self.slots_total)
    }

    /// Whether at least one slot is free.
    #[inline]
    #[must_use]
    pub const fn has_free(&self) -> bool {
        self.free_mask != 0
    }

    /// Whether this slab has zero live entries and zero active reader pins.
    #[inline]
    #[must_use]
    pub const fn is_empty_unpinned(&self) -> bool {
        self.live_count == 0 && self.pin_count == 0
    }

    /// Total slot bytes currently occupied by live entries in this slab.
    #[inline]
    #[must_use]
    pub const fn live_slot_bytes(&self) -> usize {
        (self.live_count as usize) * self.slot_bytes()
    }

    /// Allocates one free slot in O(1) (`trailing_zeros`) and records `entry_id` (`!= SLAB_NONE_IDX`).
    ///
    /// # Panics
    ///
    /// Panics if `entry_id == SLAB_NONE_IDX`.
    #[inline]
    pub fn alloc_slot(&mut self, entry_id: u32) -> Option<u8> {
        assert_ne!(entry_id, SLAB_NONE_IDX, "occupant id must not be sentinel");
        if self.free_mask == 0 {
            return None;
        }
        let slot_idx = self.free_mask.trailing_zeros() as u8;
        self.free_mask &= !(1u32 << slot_idx);
        self.live_count += 1;
        self.occupants[slot_idx as usize] = entry_id;
        Some(slot_idx)
    }

    /// Frees occupied `slot_idx` in O(1) and returns its previous occupant `entry_id`.
    ///
    /// # Panics
    ///
    /// Panics if `slot_idx >= self.slots_total` or `slot_idx` is already free.
    #[inline]
    pub fn free_slot(&mut self, slot_idx: u8) -> u32 {
        assert!(slot_idx < self.slots_total, "slot_idx out of bounds");
        let bit = 1u32 << slot_idx;
        assert!((self.free_mask & bit) == 0, "double-free of slab slot");
        assert!(self.live_count > 0, "live_count underflow");
        self.free_mask |= bit;
        self.live_count -= 1;
        let prev = self.occupants[slot_idx as usize];
        self.occupants[slot_idx as usize] = SLAB_NONE_IDX;
        prev
    }

    /// Increments the slab's active reader pin count (checked against `u32::MAX`).
    ///
    /// # Panics
    ///
    /// Panics if `pin_count` overflows `u32::MAX`.
    #[inline]
    pub fn pin(&mut self) {
        self.pin_count = self
            .pin_count
            .checked_add(1)
            .expect("slab pin_count overflow");
    }

    /// Decrements the slab's active reader pin count.
    ///
    /// # Panics
    ///
    /// Panics if `pin_count == 0`.
    #[inline]
    pub fn unpin(&mut self) {
        self.pin_count = self
            .pin_count
            .checked_sub(1)
            .expect("slab pin_count underflow");
    }

    /// Returns `true` iff every bitmap, slot-count, and occupant invariant holds for `slab_bytes`.
    #[must_use]
    pub const fn invariants_hold(&self, slab_bytes: usize) -> bool {
        if (self.class as usize) >= NUM_SIZE_CLASSES {
            return false;
        }
        if self.slots_total == 0 || (self.slots_total as usize) > MAX_SLAB_SLOTS {
            return false;
        }
        if (self.slots_total as usize) * self.slot_bytes() > slab_bytes {
            return false;
        }
        let valid = self.valid_mask();
        if (self.free_mask & !valid) != 0 {
            return false;
        }
        let free_ones = self.free_mask.count_ones();
        if free_ones + (self.live_count as u32) != (self.slots_total as u32) {
            return false;
        }
        let mut i = 0usize;
        while i < MAX_SLAB_SLOTS {
            if i < (self.slots_total as usize) {
                let is_free = (self.free_mask & (1u32 << i)) != 0;
                if is_free && self.occupants[i] != SLAB_NONE_IDX {
                    return false;
                }
                if !is_free && self.occupants[i] == SLAB_NONE_IDX {
                    return false;
                }
            } else if self.occupants[i] != SLAB_NONE_IDX {
                return false;
            }
            i += 1;
        }
        true
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use crate::memory::DEFAULT_SLAB_BYTES;

    #[test]
    fn size_class_mapping_and_bitmap_roundtrip() {
        assert_eq!(size_class_for(0, 64 * 1024), None);
        assert_eq!(size_class_for(1, 64 * 1024), Some(0));
        assert_eq!(size_class_for(4096, 64 * 1024), Some(0));
        assert_eq!(size_class_for(4097, 64 * 1024), Some(1));
        assert_eq!(size_class_for(16384, 64 * 1024), Some(2));
        assert_eq!(size_class_for(32768, 64 * 1024), Some(3));
        assert_eq!(size_class_for(65536, 64 * 1024), Some(4));
        assert_eq!(size_class_for(65537, 64 * 1024), None);

        let mut bm = SlabSlotBitmap::new(0, DEFAULT_SLAB_BYTES);
        assert!(bm.invariants_hold(DEFAULT_SLAB_BYTES));
        assert_eq!(bm.slots_total, 32);
        let mut slots = [0u8; 32];
        for (i, slot) in slots.iter_mut().enumerate() {
            let s = bm.alloc_slot(i as u32).expect("free slot");
            *slot = s;
            assert!(bm.invariants_hold(DEFAULT_SLAB_BYTES));
        }
        assert!(!bm.has_free());
        assert_eq!(bm.alloc_slot(99), None);

        for (i, &s) in slots.iter().enumerate() {
            assert_eq!(bm.free_slot(s), i as u32);
            assert!(bm.invariants_hold(DEFAULT_SLAB_BYTES));
        }
        assert!(bm.is_empty_unpinned());
        bm.reformat(4, DEFAULT_SLAB_BYTES);
        assert_eq!(bm.slots_total, 2);
        assert_eq!(bm.slot_bytes(), 64 * 1024);
        assert!(bm.invariants_hold(DEFAULT_SLAB_BYTES));
    }
}
