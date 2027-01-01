//! Isolated Linux `io_uring` backend for closure-scoped multi-file batched reads (`ADR-0123`).
//!
//! This is the only module in `rizzdb-log` permitted `#![allow(unsafe_code)]` (`docs/internals/memory-and-io.md`
//! amendment). Every `unsafe` block is strictly confined to `io_uring` SQE submission (`sq.push`)
//! over caller-borrowed buffers pinned for the full closure scope, enforced by:
//!
//! - Exact-flag runtime capability probe (`IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN`
//!   -> basic ring -> one-shot transparent `pread` fallback on `EPERM`/`ENOSYS`/`EMFILE` or
//!   kernels lacking `IORING_FEAT_NODROP` or blocked `io_uring_enter`).
//! - 2-CQE cancel-and-drain RAII guard (`ActiveBatch::drop`) guaranteeing every in-flight read CQE
//!   and every `IORING_OP_ASYNC_CANCEL` CQE is reaped before returning or unwinding.
//! - Generation-tagged + poisoned `user_data` (`cancel_bit | batch_gen | slot_gen | slot_idx`).
//! - Infallible Phase A two-phase bounded CQE accounting (zero trait calls or panics while popped
//!   CQEs remain unaccounted) followed by Phase B EOF disambiguation (`res == 0` via `pread`) and
//!   callback delivery.
//! - `EINTR`/`EAGAIN`/`EBUSY` submission and CQE retry, short-read resubmission, batch > SQ-depth
//!   chunking, conditional `IOSQE_ASYNC`, and per-FD `FdDrainBarrier` accounting.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ops::ControlFlow;
use std::os::fd::AsRawFd;
use std::sync::OnceLock;

use io_uring::{IoUring, opcode, squeue, types};
use rizzdb_core::{Error, Result};
use rustix::io::Errno;

use super::batch::{
    IoBatchComplete, IoBatchSummary, IoReadSlot, IoUringFileRef, execute_sequential_batch,
};
use super::io_error;

/// Submission queue entries per thread-local ring (`CQ` defaults to `2 * RING_ENTRIES = 256`).
const RING_ENTRIES: u32 = 128;
/// Maximum concurrent in-flight read ops (`RING_ENTRIES / 2`), reserving guaranteed SQ and CQ
/// headroom for simultaneous `IORING_OP_ASYNC_CANCEL` SQEs and 2-CQE cancel-and-drain.
const MAX_IN_FLIGHT: usize = 64;
/// Bounded stack buffer size for two-phase CQE draining before invoking callbacks or resubmitting.
const CQE_DRAIN_BATCH: usize = 64;
/// Minimum single-read byte length that triggers `IOSQE_ASYNC` on buffered reads so large
/// page-cache copies parallelize across kernel workers without penalizing small `4–16 KiB`
/// inline page-cache hits (`ADR-0123`).
const ASYNC_SIZE_THRESHOLD: usize = 32 * 1024;

/// High bit marking `IORING_OP_ASYNC_CANCEL` CQEs.
const CANCEL_BIT: u64 = 1u64 << 63;
/// Poison sentinel written into stack CQE scratch buffers and never produced by valid encoding.
const POISON_USER_DATA: u64 = 0x5A5A_5A5A_5A5A_5A5A;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RingMode {
    DeferredSingleIssuer,
    Basic,
    Unavailable,
}

static PROBE_MODE: OnceLock<RingMode> = OnceLock::new();

fn build_ring_for_mode(mode: RingMode) -> std::io::Result<IoUring> {
    let ring = match mode {
        RingMode::DeferredSingleIssuer => IoUring::builder()
            .setup_single_issuer()
            .setup_defer_taskrun()
            .build(RING_ENTRIES)?,
        RingMode::Basic => IoUring::new(RING_ENTRIES)?,
        RingMode::Unavailable => {
            return Err(std::io::Error::from_raw_os_error(
                Errno::NOSYS.raw_os_error(),
            ));
        }
    };
    // Require IORING_FEAT_NODROP (Linux >= 5.5) so CQ overflow never silently drops CQEs.
    if !ring.params().is_feature_nodrop() {
        return Err(std::io::Error::from_raw_os_error(
            Errno::NOSYS.raw_os_error(),
        ));
    }
    Ok(ring)
}

/// Verifies that both `io_uring_setup` and `io_uring_enter` (via a single `Nop` SQE) succeed
/// under the host's kernel and seccomp policy.
fn probe_mode_with_nop(mode: RingMode) -> bool {
    let Ok(mut ring) = build_ring_for_mode(mode) else {
        return false;
    };
    let nop = opcode::Nop::new().build().user_data(1);
    // SAFETY: `Nop` references no user memory or file descriptors, and its single CQE is reaped
    // before `ring` drops below.
    let pushed = unsafe { ring.submission().push(&nop).is_ok() };
    if !pushed {
        return false;
    }
    loop {
        match ring.submit_and_wait(1) {
            Ok(_) => break,
            Err(e) if e.raw_os_error() == Some(Errno::INTR.raw_os_error()) => continue,
            Err(_) => return false,
        }
    }
    let mut saw_nop = false;
    for cqe in ring.completion() {
        if cqe.user_data() == 1 && cqe.result() == 0 {
            saw_nop = true;
        }
    }
    saw_nop
}

/// Exact-flag runtime capability probe cached once per process (`ADR-0123`).
fn probe_ring_mode() -> RingMode {
    *PROBE_MODE.get_or_init(|| {
        if probe_mode_with_nop(RingMode::DeferredSingleIssuer) {
            return RingMode::DeferredSingleIssuer;
        }
        if probe_mode_with_nop(RingMode::Basic) {
            return RingMode::Basic;
        }
        RingMode::Unavailable
    })
}

/// Returns `true` if Linux `io_uring` passed the exact-flag runtime capability probe in this
/// process.
#[must_use]
pub fn io_uring_available() -> bool {
    probe_ring_mode() != RingMode::Unavailable
}

struct ThreadRing {
    ring: Option<IoUring>,
    batch_gen: u32,
    disabled: bool,
}

impl ThreadRing {
    const fn new() -> Self {
        Self {
            ring: None,
            batch_gen: 0,
            disabled: false,
        }
    }

    fn next_batch_gen(&mut self) -> u32 {
        // 31-bit non-zero generation (bit 63 is reserved for CANCEL_BIT in user_data).
        let next = (self.batch_gen.wrapping_add(1)) & 0x7FFF_FFFF;
        self.batch_gen = if next == 0 { 1 } else { next };
        self.batch_gen
    }

    fn ensure_ring(&mut self) -> bool {
        if self.disabled {
            return false;
        }
        if self.ring.is_some() {
            return true;
        }
        let mode = probe_ring_mode();
        if mode == RingMode::Unavailable {
            self.disabled = true;
            return false;
        }
        match build_ring_for_mode(mode) {
            Ok(ring) => {
                self.ring = Some(ring);
                true
            }
            Err(_) => {
                // One-shot transparent fallback (e.g. EMFILE / ENOMEM on this thread).
                self.disabled = true;
                false
            }
        }
    }
}

// thread-local: reusable per-thread Linux io_uring descriptor holding zero per-statement state; every batch drains all CQEs before returning (ADR-0123).
thread_local! {
    static TLS_RING: RefCell<ThreadRing> = const { RefCell::new(ThreadRing::new()) };
}

#[inline]
const fn encode_ud(is_cancel: bool, batch_gen: u32, slot_gen: u16, slot_idx: usize) -> u64 {
    let cancel = if is_cancel { CANCEL_BIT } else { 0 };
    cancel
        | (((batch_gen & 0x7FFF_FFFF) as u64) << 32)
        | ((slot_gen as u64) << 16)
        | ((slot_idx as u64) & 0xFFFF)
}

#[inline]
const fn decode_ud(ud: u64) -> (bool, u32, u16, usize) {
    let is_cancel = (ud & CANCEL_BIT) != 0;
    let batch_gen = ((ud >> 32) & 0x7FFF_FFFF) as u32;
    let slot_gen = ((ud >> 16) & 0xFFFF) as u16;
    let slot_idx = (ud & 0xFFFF) as usize;
    (is_cancel, batch_gen, slot_gen, slot_idx)
}

#[inline]
fn is_retryable_errno(raw: i32) -> bool {
    raw == Errno::INTR.raw_os_error()
        || raw == Errno::AGAIN.raw_os_error()
        || raw == Errno::BUSY.raw_os_error()
}

#[derive(Clone, Copy)]
struct SlotState<'b> {
    active: bool,
    in_flight: bool,
    cancel_in_flight: bool,
    needs_resubmit: bool,
    op_idx: usize,
    filled: usize,
    slot_gen: u16,
    pending_user_data: u64,
    /// Cached once at slot admission so Phase A accounting and cancel-and-drain never re-invoke
    /// `&dyn VfsReadFile` trait methods (preventing debug panics or double-counting on wrappers).
    file_ref: Option<IoUringFileRef<'b>>,
}

impl<'b> SlotState<'b> {
    const EMPTY: Self = Self {
        active: false,
        in_flight: false,
        cancel_in_flight: false,
        needs_resubmit: false,
        op_idx: 0,
        filled: 0,
        slot_gen: 0,
        pending_user_data: POISON_USER_DATA,
        file_ref: None,
    };
}

/// Terminal or EOF-verify completion produced by infallible Phase A CQE accounting and delivered
/// in Phase B after every popped CQE in the batch has updated `pending_reads`/`FdDrainBarrier`.
enum ReadyCqe<'b> {
    Complete {
        op_idx: usize,
        filled: usize,
    },
    VerifyEof {
        op_idx: usize,
        filled: usize,
    },
    Error {
        op_idx: usize,
        errno: i32,
        name: &'b str,
    },
}

/// Outcome of attempting to push one read SQE onto the `io_uring` submission queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushOutcome {
    /// SQE pushed and marked in-flight.
    Submitted,
    /// Submission queue remained full (`EBUSY` with pending CQEs); keep `needs_resubmit = true`.
    DeferredSqFull,
    /// Request cannot be represented as an `io_uring` read SQE (e.g. `off >= i64::MAX` or no raw
    /// FD); complete synchronously via `read_into`.
    SyncFallback,
}

/// RAII guard owning an active closure-scoped `io_uring` batch (`ADR-0123`).
///
/// Guarantees that if the caller breaks early or panics inside `on_complete`, `Drop` issues
/// `IORING_OP_ASYNC_CANCEL` for every remaining in-flight read and drains every read CQE and
/// cancel CQE before returning or unwinding past `ops` (and its borrowed buffers / file handles).
struct ActiveBatch<'r, 'a, 'b> {
    ring_slot: &'r mut Option<IoUring>,
    thread_disabled: &'r mut bool,
    ops: &'a mut [IoReadSlot<'b>],
    slots: [SlotState<'b>; MAX_IN_FLIGHT],
    batch_gen: u32,
    pending_reads: usize,
    pending_cancels: usize,
    draining_cancel: bool,
    ring_corrupted: bool,
    summary: IoBatchSummary,
}

impl<'r, 'a, 'b> ActiveBatch<'r, 'a, 'b> {
    fn new(
        ring_slot: &'r mut Option<IoUring>,
        thread_disabled: &'r mut bool,
        ops: &'a mut [IoReadSlot<'b>],
        batch_gen: u32,
    ) -> Self {
        Self {
            ring_slot,
            thread_disabled,
            ops,
            slots: [SlotState::EMPTY; MAX_IN_FLIGHT],
            batch_gen,
            pending_reads: 0,
            pending_cancels: 0,
            draining_cancel: false,
            ring_corrupted: false,
            summary: IoBatchSummary {
                used_io_uring: true,
                ..IoBatchSummary::default()
            },
        }
    }

    fn ring_mut(&mut self) -> &mut IoUring {
        self.ring_slot
            .as_mut()
            .expect("ActiveBatch ring checked live")
    }

    fn find_free_slot(&self) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| !s.active && !s.in_flight && !s.cancel_in_flight && !s.needs_resubmit)
    }

    fn has_resubmits(&self) -> bool {
        self.slots.iter().any(|s| s.needs_resubmit)
    }

    fn count_resubmits(&self) -> usize {
        self.slots.iter().filter(|s| s.needs_resubmit).count()
    }

    /// Submits queued SQEs (and optionally waits for `wait_nr` CQEs), retrying `EINTR`/`EAGAIN`/
    /// `EBUSY`. When `EBUSY`/`EAGAIN` occurs and CQ already has ready completions, returns `Ok(0)`
    /// immediately regardless of `wait_nr` so the caller drains CQEs instead of livelocking.
    fn submit_and_wait_retry(&mut self, wait_nr: usize) -> std::result::Result<usize, i32> {
        loop {
            let res = {
                let ring = self.ring_mut();
                if wait_nr == 0 {
                    ring.submit()
                } else {
                    ring.submit_and_wait(wait_nr)
                }
            };
            match res {
                Ok(n) => return Ok(n),
                Err(e) => {
                    let raw = e.raw_os_error().unwrap_or(Errno::IO.raw_os_error());
                    if !is_retryable_errno(raw) {
                        return Err(raw);
                    }
                    self.summary.transient_retries += 1;
                    if raw != Errno::INTR.raw_os_error() {
                        if !self.ring_mut().completion().is_empty() {
                            return Ok(0);
                        }
                        std::thread::yield_now();
                    }
                }
            }
        }
    }

    /// Pushes one read SQE for `slot_idx` using its cached `IoUringFileRef`.
    fn push_read_sqe(&mut self, slot_idx: usize) -> std::result::Result<PushOutcome, i32> {
        let Some(fref) = self.slots[slot_idx].file_ref else {
            return Ok(PushOutcome::SyncFallback);
        };
        let op_idx = self.slots[slot_idx].op_idx;
        let filled = self.slots[slot_idx].filled;
        let buf_len = self.ops[op_idx].buf.len();
        let remaining = buf_len.saturating_sub(filled);
        if remaining == 0 {
            return Ok(PushOutcome::SyncFallback);
        }
        let Some(off) = self.ops[op_idx].offset.checked_add(filled as u64) else {
            return Ok(PushOutcome::SyncFallback);
        };
        if off >= i64::MAX as u64 {
            return Ok(PushOutcome::SyncFallback);
        }
        // Clamp transfer so `off + chunk <= i64::MAX` (preventing Linux rw_verify_area EINVAL)
        // and <= 0x7FFF_F000 (Linux single-read syscall cap).
        let max_to_i64_max = usize::try_from((i64::MAX as u64) - off).unwrap_or(usize::MAX);
        let chunk = remaining.min(max_to_i64_max).min(0x7FFF_F000);
        if chunk == 0 {
            return Ok(PushOutcome::SyncFallback);
        }

        // Flush SQ before deriving the raw buffer pointer so provenance stays minimal.
        if self.ring_mut().submission().is_full() {
            if let Err(errno) = self.submit_and_wait_retry(0) {
                self.ring_corrupted = true;
                return Err(errno);
            }
            if self.ring_mut().submission().is_full() {
                // SQ remained full due to EBUSY with pending CQEs; leave op pending for next cycle.
                return Ok(PushOutcome::DeferredSqFull);
            }
        }

        let slot_gen = self.slots[slot_idx].slot_gen.wrapping_add(1);
        let ud = encode_ud(false, self.batch_gen, slot_gen, slot_idx);
        let use_async = chunk >= ASYNC_SIZE_THRESHOLD;
        let ptr = self.ops[op_idx].buf[filled..filled + chunk].as_mut_ptr();

        let mut entry = opcode::Read::new(types::Fd(fref.fd.as_raw_fd()), ptr, chunk as u32)
            .offset(off)
            .build()
            .user_data(ud);
        if use_async {
            entry = entry.flags(squeue::Flags::ASYNC);
        }

        fref.barrier.enter();

        // SAFETY:
        // 1. `ptr` points into `self.ops[op_idx].buf[filled..filled + chunk]`, derived right
        //    before `sq.push`, borrowed mutably for the full lifetime of `ActiveBatch`, and never
        //    accessed by Rust code while `self.slots[slot_idx].in_flight` is true.
        // 2. `fref.fd` is borrowed from `self.ops[op_idx].file` for the full lifetime of
        //    `ActiveBatch` and protected by `fref.barrier.enter()` until the read CQE is reaped.
        // 3. `ActiveBatch::drop` guarantees 2-CQE cancel-and-drain (including on early exit or
        //    panic unwind) so the kernel releases both `ptr` and `fref.fd` before `ActiveBatch`
        //    leaves scope.
        let pushed = unsafe { self.ring_mut().submission().push(&entry).is_ok() };
        if !pushed {
            fref.barrier.exit();
            return Ok(PushOutcome::DeferredSqFull);
        }

        let slot = &mut self.slots[slot_idx];
        slot.slot_gen = slot_gen;
        slot.in_flight = true;
        slot.needs_resubmit = false;
        slot.pending_user_data = ud;
        self.pending_reads += 1;
        Ok(PushOutcome::Submitted)
    }

    /// Two-phase bounded CQE drain: copies up to `CQE_DRAIN_BATCH` CQEs out of the kernel ring
    /// and advances the CQ head before processing any entry.
    fn drain_cqe_batch(&mut self, buf: &mut [(u64, i32); CQE_DRAIN_BATCH]) -> usize {
        buf.fill((POISON_USER_DATA, 0));
        let mut count = 0usize;
        {
            let mut cq = self.ring_mut().completion();
            while count < CQE_DRAIN_BATCH {
                let Some(cqe) = cq.next() else {
                    break;
                };
                buf[count] = (cqe.user_data(), cqe.result());
                count += 1;
            }
        }
        count
    }

    /// Infallible Phase A CQE accounting: updates `pending_reads`, `pending_cancels`, slot state,
    /// and cached `FdDrainBarrier` without invoking any trait methods or panicking assertions, so
    /// every CQE popped by `drain_cqe_batch` is guaranteed to be accounted.
    fn account_cqe(&mut self, ud: u64, res: i32) -> Option<ReadyCqe<'b>> {
        if ud == POISON_USER_DATA {
            self.ring_corrupted = true;
            return None;
        }
        let (is_cancel, batch_gen, slot_gen, slot_idx) = decode_ud(ud);
        if batch_gen != self.batch_gen || slot_idx >= MAX_IN_FLIGHT {
            self.ring_corrupted = true;
            return None;
        }

        if is_cancel {
            let slot = &mut self.slots[slot_idx];
            if slot.cancel_in_flight && slot.slot_gen == slot_gen {
                slot.cancel_in_flight = false;
                self.pending_cancels -= 1;
                if !slot.in_flight {
                    slot.active = false;
                    slot.file_ref = None;
                    slot.pending_user_data = POISON_USER_DATA;
                }
            } else {
                self.ring_corrupted = true;
            }
            return None;
        }

        // Read completion CQE.
        let (op_idx, filled, cancel_pending, fref) = {
            let slot = &mut self.slots[slot_idx];
            if !slot.in_flight || slot.slot_gen != slot_gen {
                self.ring_corrupted = true;
                return None;
            }
            slot.in_flight = false;
            self.pending_reads -= 1;
            (
                slot.op_idx,
                slot.filled,
                slot.cancel_in_flight,
                slot.file_ref,
            )
        };

        if let Some(r) = fref {
            r.barrier.exit();
        }

        if self.draining_cancel {
            let slot = &mut self.slots[slot_idx];
            if !cancel_pending {
                slot.active = false;
                slot.file_ref = None;
                slot.pending_user_data = POISON_USER_DATA;
            }
            self.summary.cancelled += 1;
            return None;
        }

        if res < 0 {
            let errno = res.saturating_neg();
            if is_retryable_errno(errno) {
                self.summary.transient_retries += 1;
                self.slots[slot_idx].needs_resubmit = true;
                return None;
            }
            let name = fref.map_or("io_uring", |r| r.name);
            let slot = &mut self.slots[slot_idx];
            slot.active = false;
            slot.file_ref = None;
            slot.pending_user_data = POISON_USER_DATA;
            return Some(ReadyCqe::Error {
                op_idx,
                errno,
                name,
            });
        }

        if res == 0 {
            let slot = &mut self.slots[slot_idx];
            slot.active = false;
            slot.file_ref = None;
            slot.pending_user_data = POISON_USER_DATA;
            return Some(ReadyCqe::VerifyEof { op_idx, filled });
        }

        let target_len = self.ops[op_idx].buf.len();
        let n = (res as usize).min(target_len.saturating_sub(filled));
        let new_filled = filled + n;
        self.slots[slot_idx].filled = new_filled;
        if new_filled < target_len {
            self.summary.short_read_resubmits += 1;
            self.slots[slot_idx].needs_resubmit = true;
            return None;
        }

        let slot = &mut self.slots[slot_idx];
        slot.active = false;
        slot.file_ref = None;
        slot.pending_user_data = POISON_USER_DATA;
        Some(ReadyCqe::Complete {
            op_idx,
            filled: new_filled,
        })
    }

    /// Reaps all currently ready CQEs during cancel-and-drain (infallible Phase A only).
    fn reap_ready_for_cancel(&mut self, cqe_buf: &mut [(u64, i32); CQE_DRAIN_BATCH]) {
        loop {
            let n = self.drain_cqe_batch(cqe_buf);
            if n == 0 {
                break;
            }
            for &(ud, res) in &cqe_buf[..n] {
                let _ = self.account_cqe(ud, res);
            }
        }
    }

    /// Tears down the ring on an unrecoverable `io_uring_enter` error; aborts if kernel DMA read
    /// pointers are still unaccounted to prevent use-after-free.
    fn handle_fatal_ring_error(&mut self, errno: i32) {
        self.ring_corrupted = true;
        *self.thread_disabled = true;
        *self.ring_slot = None;
        self.pending_cancels = 0;
        if self.pending_reads > 0 {
            eprintln!(
                "fatal io_uring cancel-and-drain error (errno={errno}) with {} reads in flight; aborting to prevent DMA UAF",
                self.pending_reads
            );
            std::process::abort();
        }
    }

    /// 2-CQE cancel-and-drain barrier (`ADR-0123`).
    ///
    /// Issues `IORING_OP_ASYNC_CANCEL` for every remaining in-flight read and waits until both
    /// every read CQE and every cancel CQE have been reaped. Safe to call both on early
    /// `ControlFlow::Break(())` and from `Drop` during panic unwind.
    fn cancel_and_drain(&mut self) {
        self.draining_cancel = true;
        if self.ring_slot.is_none() {
            self.pending_cancels = 0;
            return;
        }
        let mut cqe_buf = [(POISON_USER_DATA, 0i32); CQE_DRAIN_BATCH];

        // 1. Reap any CQEs that already completed before issuing cancels.
        self.reap_ready_for_cancel(&mut cqe_buf);

        // 2. Push `IORING_OP_ASYNC_CANCEL` for every still-in-flight read SQE.
        for slot_idx in 0..MAX_IN_FLIGHT {
            if !self.slots[slot_idx].in_flight || self.slots[slot_idx].cancel_in_flight {
                continue;
            }
            let target_ud = self.slots[slot_idx].pending_user_data;
            let slot_gen = self.slots[slot_idx].slot_gen;
            let cancel_ud = encode_ud(true, self.batch_gen, slot_gen, slot_idx);
            let cancel_sqe = opcode::AsyncCancel::new(target_ud)
                .build()
                .user_data(cancel_ud);

            while self.ring_mut().submission().is_full() {
                self.reap_ready_for_cancel(&mut cqe_buf);
                if let Err(errno) = self.submit_and_wait_retry(0) {
                    self.handle_fatal_ring_error(errno);
                    return;
                }
            }

            // If reaping above already completed this read, no cancel is needed.
            if !self.slots[slot_idx].in_flight {
                continue;
            }

            // SAFETY: `AsyncCancel` carries no user buffer pointers; `cancel_ud` is uniquely
            // tagged with `CANCEL_BIT | batch_gen | slot_gen | slot_idx` and reaped below.
            let pushed = unsafe { self.ring_mut().submission().push(&cancel_sqe).is_ok() };
            if pushed {
                self.slots[slot_idx].cancel_in_flight = true;
                self.pending_cancels += 1;
            }
        }

        // 3. Submit cancels and drain EVERY read CQE + cancel CQE to zero.
        while self.pending_reads > 0 || self.pending_cancels > 0 {
            self.reap_ready_for_cancel(&mut cqe_buf);
            if self.pending_reads == 0 && self.pending_cancels == 0 {
                break;
            }
            if let Err(errno) = self.submit_and_wait_retry(1) {
                self.handle_fatal_ring_error(errno);
                return;
            }
        }
    }

    /// Single-authority early-break handler accounting unsubmitted ops, pending resubmits, and
    /// undelivered Phase B completions consistently across every break site.
    fn finish_break(&mut self, next_op: usize, undelivered_ready: usize) -> IoBatchSummary {
        let pending_resubmits = self.count_resubmits();
        let unsubmitted = self.ops.len().saturating_sub(next_op);
        self.cancel_and_drain();
        self.summary.cancelled += unsubmitted + pending_resubmits + undelivered_ready;
        self.summary
    }

    /// Executes a single slot synchronously via `read_into` (used for empty buffers, offsets
    /// `>= i64::MAX`, or non-OS handles in mixed batches) and delivers it to `on_complete`.
    fn run_sync_op(
        &mut self,
        op_idx: usize,
        filled: usize,
        on_complete: &mut IoBatchComplete<'_>,
    ) -> ControlFlow<()> {
        let outcome = {
            let op = &mut self.ops[op_idx];
            let off = op.offset.saturating_add(filled as u64);
            op.file.read_into(off, &mut op.buf[filled..])
        };
        self.summary.completed += 1;
        match outcome {
            Ok(n) => on_complete(op_idx, Ok(&self.ops[op_idx].buf[..filled + n])),
            Err(e) => on_complete(op_idx, Err(e)),
        }
    }

    /// Re-submits slots marked `needs_resubmit` (short reads or retryable completions).
    fn resubmit_slots(
        &mut self,
        next_op: usize,
        on_complete: &mut IoBatchComplete<'_>,
    ) -> std::result::Result<ControlFlow<IoBatchSummary>, i32> {
        for slot_idx in 0..MAX_IN_FLIGHT {
            if !self.slots[slot_idx].needs_resubmit {
                continue;
            }
            self.slots[slot_idx].needs_resubmit = false;
            match self.push_read_sqe(slot_idx)? {
                PushOutcome::Submitted => {}
                PushOutcome::DeferredSqFull => {
                    self.slots[slot_idx].needs_resubmit = true;
                }
                PushOutcome::SyncFallback => {
                    let op_idx = self.slots[slot_idx].op_idx;
                    let filled = self.slots[slot_idx].filled;
                    self.slots[slot_idx].active = false;
                    self.slots[slot_idx].file_ref = None;
                    if self.run_sync_op(op_idx, filled, on_complete).is_break() {
                        return Ok(ControlFlow::Break(self.finish_break(next_op, 0)));
                    }
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Enqueues new ops up to `MAX_IN_FLIGHT`, chunking batches larger than SQ depth.
    fn enqueue_ops(
        &mut self,
        next_op: &mut usize,
        on_complete: &mut IoBatchComplete<'_>,
    ) -> std::result::Result<ControlFlow<IoBatchSummary>, i32> {
        let total_ops = self.ops.len();
        while *next_op < total_ops {
            let Some(slot_idx) = self.find_free_slot() else {
                break;
            };
            let op_idx = *next_op;
            *next_op += 1;

            let force_sync =
                self.ops[op_idx].buf.is_empty() || self.ops[op_idx].offset >= i64::MAX as u64;
            if force_sync {
                if self.run_sync_op(op_idx, 0, on_complete).is_break() {
                    return Ok(ControlFlow::Break(self.finish_break(*next_op, 0)));
                }
                continue;
            }

            // Look up `IoUringFileRef` ONCE at slot admission (prevents double-counting on
            // wrappers like `CheckedReadFile` and avoids trait calls during CQE reaping).
            let Some(fref) = self.ops[op_idx].file.io_uring_file() else {
                if self.run_sync_op(op_idx, 0, on_complete).is_break() {
                    return Ok(ControlFlow::Break(self.finish_break(*next_op, 0)));
                }
                continue;
            };

            self.slots[slot_idx] = SlotState {
                active: true,
                in_flight: false,
                cancel_in_flight: false,
                needs_resubmit: false,
                op_idx,
                filled: 0,
                slot_gen: self.slots[slot_idx].slot_gen,
                pending_user_data: POISON_USER_DATA,
                file_ref: Some(fref),
            };
            match self.push_read_sqe(slot_idx)? {
                PushOutcome::Submitted => {}
                PushOutcome::DeferredSqFull => {
                    self.slots[slot_idx].needs_resubmit = true;
                }
                PushOutcome::SyncFallback => {
                    self.slots[slot_idx].active = false;
                    self.slots[slot_idx].file_ref = None;
                    if self.run_sync_op(op_idx, 0, on_complete).is_break() {
                        return Ok(ControlFlow::Break(self.finish_break(*next_op, 0)));
                    }
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Two-phase CQE drain and delivery: Phase A infallibly accounts every popped CQE; Phase B
    /// performs any `res == 0` EOF disambiguation via `read_into` and invokes `on_complete`.
    fn drain_and_deliver(
        &mut self,
        next_op: usize,
        cqe_buf: &mut [(u64, i32); CQE_DRAIN_BATCH],
        on_complete: &mut IoBatchComplete<'_>,
    ) -> Result<ControlFlow<IoBatchSummary>> {
        let drained = self.drain_cqe_batch(cqe_buf);
        let mut ready: [Option<ReadyCqe<'b>>; CQE_DRAIN_BATCH] = [const { None }; CQE_DRAIN_BATCH];
        let mut ready_len = 0usize;
        for &(ud, res) in &cqe_buf[..drained] {
            if let Some(done) = self.account_cqe(ud, res) {
                ready[ready_len] = Some(done);
                ready_len += 1;
            }
        }

        if self.ring_corrupted {
            debug_assert!(false, "io_uring received poisoned or stale CQE");
            self.cancel_and_drain();
            return Err(io_error(
                "read_batch",
                "io_uring",
                "corrupted or stale io_uring CQE user_data",
            ));
        }

        for (idx, ready_slot) in ready.iter_mut().enumerate().take(ready_len) {
            let item = ready_slot.take().expect("ready entry populated");
            let flow = match item {
                ReadyCqe::Complete { op_idx, filled } => {
                    self.summary.completed += 1;
                    on_complete(op_idx, Ok(&self.ops[op_idx].buf[..filled]))
                }
                ReadyCqe::VerifyEof { op_idx, filled } => {
                    // Disambiguate genuine EOF from spurious Linux io_uring 0-byte returns via
                    // synchronous `pread` fallback (`read_into`; `ADR-0123`).
                    self.run_sync_op(op_idx, filled, on_complete)
                }
                ReadyCqe::Error {
                    op_idx,
                    errno,
                    name,
                } => {
                    self.summary.completed += 1;
                    let err =
                        io_error("read_batch", name, std::io::Error::from_raw_os_error(errno));
                    on_complete(op_idx, Err(err))
                }
            };
            if flow.is_break() {
                let undelivered = ready_len - idx - 1;
                return Ok(ControlFlow::Break(self.finish_break(next_op, undelivered)));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn abort_with_errno(&mut self, errno: i32) -> Error {
        self.ring_corrupted = true;
        *self.thread_disabled = true;
        self.cancel_and_drain();
        io_error(
            "read_batch",
            "io_uring",
            std::io::Error::from_raw_os_error(errno),
        )
    }

    fn run(&mut self, on_complete: &mut IoBatchComplete<'_>) -> Result<IoBatchSummary> {
        let total_ops = self.ops.len();
        let mut next_op = 0usize;
        let mut cqe_buf = [(POISON_USER_DATA, 0i32); CQE_DRAIN_BATCH];

        while next_op < total_ops || self.pending_reads > 0 || self.has_resubmits() {
            match self.resubmit_slots(next_op, on_complete) {
                Ok(ControlFlow::Break(sum)) => return Ok(sum),
                Ok(ControlFlow::Continue(())) => {}
                Err(errno) => return Err(self.abort_with_errno(errno)),
            }

            match self.enqueue_ops(&mut next_op, on_complete) {
                Ok(ControlFlow::Break(sum)) => return Ok(sum),
                Ok(ControlFlow::Continue(())) => {}
                Err(errno) => return Err(self.abort_with_errno(errno)),
            }

            if self.pending_reads == 0 {
                continue;
            }

            let need_submit = !self.ring_mut().submission().is_empty();
            let cq_empty = self.ring_mut().completion().is_empty();
            if need_submit || cq_empty {
                let wait_nr = usize::from(cq_empty);
                if let Err(errno) = self.submit_and_wait_retry(wait_nr) {
                    return Err(self.abort_with_errno(errno));
                }
            }

            if let ControlFlow::Break(sum) =
                self.drain_and_deliver(next_op, &mut cqe_buf, on_complete)?
            {
                return Ok(sum);
            }
        }

        Ok(self.summary)
    }
}

impl Drop for ActiveBatch<'_, '_, '_> {
    fn drop(&mut self) {
        if self.ring_slot.is_some() && (self.pending_reads > 0 || self.pending_cancels > 0) {
            self.cancel_and_drain();
        }
        if self.ring_corrupted {
            *self.ring_slot = None;
        }
    }
}

/// Executes `ops` through the calling thread's Linux `io_uring` ring, falling back transparently
/// to [`execute_sequential_batch`] if `io_uring` is unavailable, disabled on this thread, or
/// entered re-entrantly (`ADR-0123`).
pub(crate) fn execute_io_uring_batch(
    ops: &mut [IoReadSlot<'_>],
    on_complete: &mut IoBatchComplete<'_>,
) -> Result<IoBatchSummary> {
    if ops.is_empty() {
        return Ok(IoBatchSummary {
            used_io_uring: io_uring_available(),
            ..IoBatchSummary::default()
        });
    }

    let fallback = TLS_RING.with(|cell| {
        let Ok(mut state) = cell.try_borrow_mut() else {
            return Some(());
        };
        if !state.ensure_ring() {
            return Some(());
        }
        None
    });
    if fallback.is_some() {
        return execute_sequential_batch(ops, on_complete);
    }

    TLS_RING.with(|cell| {
        let Ok(mut state) = cell.try_borrow_mut() else {
            return execute_sequential_batch(ops, on_complete);
        };
        if state.ring.is_none() {
            return execute_sequential_batch(ops, on_complete);
        }
        let batch_gen = state.next_batch_gen();
        let state_ref = &mut *state;
        let mut active =
            ActiveBatch::new(&mut state_ref.ring, &mut state_ref.disabled, ops, batch_gen);
        active.run(on_complete)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::batch::FdDrainBarrier;

    #[test]
    fn user_data_encoding_round_trips_and_never_matches_poison() {
        for &is_cancel in &[false, true] {
            for &batch_gen in &[1u32, 42, 0x7FFF_FFFF] {
                for &slot_gen in &[0u16, 1, 0xABCD, u16::MAX] {
                    for slot_idx in 0..MAX_IN_FLIGHT {
                        let ud = encode_ud(is_cancel, batch_gen, slot_gen, slot_idx);
                        assert_ne!(ud, POISON_USER_DATA);
                        assert_eq!(decode_ud(ud), (is_cancel, batch_gen, slot_gen, slot_idx));
                    }
                }
            }
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn fd_drain_barrier_waits_for_all_in_flight_ops() {
        let barrier = std::sync::Arc::new(FdDrainBarrier::new());
        barrier.enter();
        barrier.enter();
        assert_eq!(barrier.in_flight(), 2);

        let b2 = std::sync::Arc::clone(&barrier);
        let h = std::thread::spawn(move || {
            b2.exit();
            b2.exit();
        });
        barrier.wait_zero();
        assert_eq!(barrier.in_flight(), 0);
        h.join().expect("join barrier thread");
    }

    #[test]
    fn resubmit_slots_falls_back_on_i64_max_without_livelock() {
        use crate::vfs::Vfs;
        let dir = std::env::temp_dir().join(format!(
            "rizzdb_io_uring_i64max_{}_{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("t")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let vfs = crate::StdVfs::new(&dir).expect("std vfs");
        let mut f = vfs.create("eof_edge.dat").expect("create");
        f.append(&[0x5Au8; 64]).expect("append");
        f.sync().expect("sync");
        drop(f);

        let reader = vfs.open_read("eof_edge.dat").expect("open_read");
        let mut buf = [0u8; 16];
        let mut ops = [IoReadSlot {
            file: &*reader,
            offset: (i64::MAX as u64) - 4,
            buf: &mut buf,
        }];
        let mut delivered = 0usize;
        let mut on_complete = |_idx: usize, res: Result<&[u8]>| {
            delivered += 1;
            let slice = res.expect("boundary read should succeed at EOF");
            assert!(slice.is_empty());
            ControlFlow::Continue(())
        };
        let summary = execute_io_uring_batch(&mut ops, &mut on_complete).expect("batch ok");
        assert_eq!(delivered, 1);
        assert_eq!(summary.completed, 1);
        drop(reader);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
