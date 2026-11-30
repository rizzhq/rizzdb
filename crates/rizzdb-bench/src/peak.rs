//! ADR 0028: the counting global allocator of `rizzdb-memory`. Every method delegates unchanged
//! to [`System`]; the allocator only counts live bytes and keeps their peak, resettable, so a
//! build's peak heap is exact (no polling thread). The accounting is `stats_alloc`'s
//! (allocated minus deallocated bytes, `realloc` growth and shrinkage included), so the
//! binary's other live-heap figures are what earlier phases measured. The only `unsafe` code
//! of the repository (`cargo xtask check-disallowed` checks it).
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// [`System`] with a live-byte count and a resettable peak.
#[derive(Debug, Default)]
pub struct CountingAlloc {
    live: AtomicUsize,
    peak: AtomicUsize,
}

impl CountingAlloc {
    /// An allocator with zero counts (for a `static`).
    pub const fn new() -> Self {
        Self {
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    /// Bytes allocated and not yet freed.
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// The highest [`CountingAlloc::live`] since the last [`CountingAlloc::reset_peak`].
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// Restarts the peak at the current live bytes.
    pub fn reset_peak(&self) {
        self.peak.store(self.live(), Ordering::Relaxed);
    }

    fn grew(&self, bytes: usize) {
        let now = self.live.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.peak.fetch_max(now, Ordering::Relaxed);
    }

    fn shrank(&self, bytes: usize) {
        self.live.fetch_sub(bytes, Ordering::Relaxed);
    }
}

// SAFETY: every method forwards its arguments unchanged to `System`, which implements the
// `GlobalAlloc` contract, and returns `System`'s result; the counting touches only atomics and
// never allocates.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract (a non-zero-sized layout), which is
        // the contract of `System.alloc`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            self.grew(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` was returned by this allocator, hence by `System`, for `layout` (the
        // caller's contract), which is what `System.dealloc` requires.
        unsafe { System.dealloc(ptr, layout) };
        self.shrank(layout.size());
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as `alloc`; `System`'s own zeroed allocation (lazily zeroed pages) is kept.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            self.grew(layout.size());
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `ptr` was returned by `System` for `layout` and `new_size` meets `realloc`'s
        // contract (the caller's), which is `System.realloc`'s; it may resize in place.
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            let old = layout.size();
            if new_size >= old {
                self.grew(new_size - old);
            } else {
                self.shrank(old - new_size);
            }
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_live_bytes_and_a_resettable_peak() {
        let a = CountingAlloc::new();
        let l = Layout::from_size_align(100, 8).expect("layout");
        // SAFETY: each pointer is freed once, with the layout (or size) it was allocated with.
        unsafe {
            let p = a.alloc(l);
            assert!(!p.is_null());
            assert_eq!((a.live(), a.peak()), (100, 100));
            let z = a.alloc_zeroed(l);
            assert_eq!(std::slice::from_raw_parts(z, 100), [0; 100].as_slice());
            assert_eq!((a.live(), a.peak()), (200, 200));
            let p = a.realloc(p, l, 300);
            assert_eq!((a.live(), a.peak()), (400, 400));
            let p = a.realloc(p, Layout::from_size_align(300, 8).expect("layout"), 50);
            assert_eq!((a.live(), a.peak()), (150, 400));
            a.reset_peak();
            assert_eq!(a.peak(), 150);
            a.dealloc(z, l);
            assert_eq!((a.live(), a.peak()), (50, 150));
            a.dealloc(p, Layout::from_size_align(50, 8).expect("layout"));
            assert_eq!((a.live(), a.peak()), (0, 150));
        }
    }
}
