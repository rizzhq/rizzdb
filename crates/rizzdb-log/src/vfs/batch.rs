//! Closure-scoped multi-file batched reads (`IoBatch`) over caller-borrowed buffers and
//! pre-reserved [`rizzdb_core::WorkSlab`]s (`ADR-0123`).

use std::ops::ControlFlow;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{Condvar, Mutex};

use rizzdb_core::{Result, WorkSlab};

use super::VfsReadFile;

/// Maximum requests packed into a single zero-allocation stack wave by [`read_batch_into_slabs`].
/// Matches the `io_uring` in-flight window (`MAX_IN_FLIGHT = 64`) so each wave fills the ring
/// without heap allocation.
pub const MAX_SLAB_BATCH_WAVE: usize = 64;

/// One caller-borrowed read request in a closure-scoped [`VfsReadFile::read_batch_unordered`]
/// batch (`ADR-0123`).
///
/// Rust's borrow checker keeps both `file` (and its underlying OS descriptor) and `buf` pinned
/// for the entire duration of the batch call, including through any early break or panic unwind.
pub struct IoReadSlot<'a> {
    /// Target read-only file handle.
    pub file: &'a dyn VfsReadFile,
    /// Starting byte offset within `file`.
    pub offset: u64,
    /// Destination buffer filled by the batch read (shortened at EOF).
    pub buf: &'a mut [u8],
}

impl<'a> IoReadSlot<'a> {
    /// Builds one read slot targeting `(file, offset)` into `buf`.
    #[inline]
    pub fn new(file: &'a dyn VfsReadFile, offset: u64, buf: &'a mut [u8]) -> Self {
        Self { file, offset, buf }
    }
}

/// Execution telemetry returned by [`VfsReadFile::read_batch_unordered`] and
/// [`read_batch_into_slabs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoBatchSummary {
    /// Number of operations delivered to `on_complete`.
    pub completed: usize,
    /// Number of operations cancelled or skipped after `ControlFlow::Break(())`.
    pub cancelled: usize,
    /// Number of partial short reads that required resubmission.
    pub short_read_resubmits: usize,
    /// Number of transient `EINTR` / `EAGAIN` / `EBUSY` retries performed.
    pub transient_retries: usize,
    /// Whether the batch executed through the Linux `io_uring` backend (vs. `pread` / `SimVfs`).
    pub used_io_uring: bool,
}

/// Per-file in-flight I/O barrier ensuring an OS file descriptor is never closed while an
/// asynchronous `io_uring` read SQE (especially with `IOSQE_ASYNC`) still references it
/// (`ADR-0123`).
#[cfg(unix)]
pub(crate) struct FdDrainBarrier {
    active: AtomicUsize,
    mu: Mutex<()>,
    cv: Condvar,
}

#[cfg(unix)]
impl FdDrainBarrier {
    pub(crate) fn new() -> Self {
        Self {
            active: AtomicUsize::new(0),
            // lock: leaf (FdDrainBarrier close wait)
            mu: Mutex::new(()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    pub(crate) fn enter(&self) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }

    #[inline]
    pub(crate) fn exit(&self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _g = self
                .mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.cv.notify_all();
        }
    }

    /// Blocks until every in-flight `io_uring` SQE referencing this file has been reaped.
    pub(crate) fn wait_zero(&self) {
        if self.active.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut g = self
            .mu
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while self.active.load(Ordering::Acquire) > 0 {
            g = self
                .cv
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

/// Lifetime-bound OS file descriptor + filename + `FdDrainBarrier` borrowed from a
/// [`VfsReadFile`] for the duration of a Linux `io_uring` [`VfsReadFile::read_batch_unordered`]
/// call (`ADR-0123`).
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub struct IoUringFileRef<'a> {
    pub(crate) fd: std::os::fd::BorrowedFd<'a>,
    pub(crate) name: &'a str,
    pub(crate) barrier: &'a FdDrainBarrier,
}

#[cfg(target_os = "linux")]
impl<'a> IoUringFileRef<'a> {
    #[inline]
    pub(crate) fn new(
        fd: std::os::fd::BorrowedFd<'a>,
        name: &'a str,
        barrier: &'a FdDrainBarrier,
    ) -> Self {
        Self { fd, name, barrier }
    }
}

/// Completion callback invoked out of order for each finished operation in
/// [`VfsReadFile::read_batch_unordered`] (`ADR-0123`).
pub type IoBatchComplete<'a> = dyn FnMut(usize, Result<&[u8]>) -> ControlFlow<()> + 'a;

/// Sequential `pread` / `read_into` fallback for [`VfsReadFile::read_batch_unordered`].
///
/// Used automatically by non-Linux targets, in-memory VFSs, re-entrant calls, and Linux kernels
/// where `io_uring_setup` is unavailable (`EPERM` / `ENOSYS` / `EMFILE`).
pub fn execute_sequential_batch(
    ops: &mut [IoReadSlot<'_>],
    on_complete: &mut IoBatchComplete<'_>,
) -> Result<IoBatchSummary> {
    let mut summary = IoBatchSummary::default();
    for (idx, op) in ops.iter_mut().enumerate() {
        // Always call `op.file.read_into` (even on empty buffers) so wrappers such as
        // `CheckedReadFile` and `SimVfs` record/validate every op.
        let outcome = match op.file.read_into(op.offset, op.buf) {
            Ok(n) => Ok(&op.buf[..n]),
            Err(e) => Err(e),
        };
        summary.completed += 1;
        if on_complete(idx, outcome).is_break() {
            summary.cancelled = ops.len() - idx - 1;
            break;
        }
    }
    Ok(summary)
}

/// Executes multi-file reads packed into caller-owned [`WorkSlab`]s with zero per-read heap
/// allocations (`ADR-0123`).
///
/// Requests are packed contiguously into `slabs` in waves of up to [`MAX_SLAB_BATCH_WAVE`] ops
/// and dispatched through [`VfsReadFile::read_batch_unordered`]. Completions may arrive out of
/// order within each wave; `on_complete` receives the original request index `0..requests.len()`
/// and the exact read slice (short at EOF). Returning `ControlFlow::Break(())` cancels remaining
/// in-flight reads in the active wave and stops before starting subsequent waves.
///
/// Any single request whose length exceeds the largest slab in `slabs` (or when `slabs` is empty)
/// falls back transparently to `file.read_at(offset, len)`.
pub fn read_batch_into_slabs<F>(
    requests: &[(&dyn VfsReadFile, u64, usize)],
    slabs: &mut [WorkSlab],
    mut on_complete: F,
) -> Result<IoBatchSummary>
where
    F: FnMut(usize, Result<&[u8]>) -> ControlFlow<()>,
{
    let mut total = IoBatchSummary::default();
    if requests.is_empty() {
        return Ok(total);
    }

    let max_slab_len = slabs.iter().map(WorkSlab::len).max().unwrap_or(0);
    let mut cursor = 0usize;

    while cursor < requests.len() {
        let (file, offset, len) = requests[cursor];
        if len > max_slab_len {
            let res = file.read_at(offset, len);
            total.completed += 1;
            let flow = match &res {
                Ok(bytes) => on_complete(cursor, Ok(bytes.as_slice())),
                Err(e) => on_complete(cursor, Err(e.clone())),
            };
            cursor += 1;
            if flow.is_break() {
                total.cancelled += requests.len() - cursor;
                break;
            }
            continue;
        }

        // Pack as many consecutive requests (up to MAX_SLAB_BATCH_WAVE) as fit into `slabs`
        // without allocating any temporary Vecs.
        let wave_start = cursor;
        let mut wave_len = 0usize;
        let mut broke = false;

        let wave_summary = {
            let mut wave_slots: [IoReadSlot<'_>; MAX_SLAB_BATCH_WAVE] =
                std::array::from_fn(|_| IoReadSlot {
                    file: requests[wave_start].0,
                    offset: 0,
                    buf: &mut [],
                });

            let mut slab_iter = slabs.iter_mut();
            let mut cur_rem: &mut [u8] = slab_iter.next().map_or(&mut [], WorkSlab::as_mut_slice);

            while cursor < requests.len() && wave_len < MAX_SLAB_BATCH_WAVE {
                let (req_file, req_off, req_len) = requests[cursor];
                if req_len > max_slab_len {
                    break;
                }
                while cur_rem.len() < req_len {
                    match slab_iter.next() {
                        Some(next_slab) => cur_rem = next_slab.as_mut_slice(),
                        None => {
                            cur_rem = &mut [];
                            break;
                        }
                    }
                }
                if cur_rem.len() < req_len {
                    break;
                }
                let (dst, rest) = cur_rem.split_at_mut(req_len);
                cur_rem = rest;
                wave_slots[wave_len] = IoReadSlot {
                    file: req_file,
                    offset: req_off,
                    buf: dst,
                };
                wave_len += 1;
                cursor += 1;
            }

            debug_assert!(wave_len > 0, "request <= max_slab_len must fit in slabs");
            // Prefer a batch-capable handle in mixed waves (e.g. ReadOnlyOverlayVfs mixing
            // OverlayReadFile with StdFile/SimFile) so native batching is not silently disabled.
            let driver = wave_slots[..wave_len]
                .iter()
                .find(|s| s.file.supports_batch_reads())
                .map_or(wave_slots[0].file, |s| s.file);
            driver.read_batch_unordered(&mut wave_slots[..wave_len], &mut |slot_i, res| {
                let flow = on_complete(wave_start + slot_i, res);
                if flow.is_break() {
                    broke = true;
                }
                flow
            })?
        };

        total.completed += wave_summary.completed;
        total.cancelled += wave_summary.cancelled;
        total.short_read_resubmits += wave_summary.short_read_resubmits;
        total.transient_retries += wave_summary.transient_retries;
        total.used_io_uring |= wave_summary.used_io_uring;

        if broke {
            total.cancelled += requests.len() - cursor;
            break;
        }
    }

    Ok(total)
}
