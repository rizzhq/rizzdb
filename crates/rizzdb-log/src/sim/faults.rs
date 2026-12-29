//! Fault-injection configuration and name-matching helpers for [`SimVfs`] (`ADR-0011`).

use std::ops::Range;
use std::time::Duration;

use super::{DebugDelayHook, ExtraFaults, IoDelayHook, SimVfs};

/// Deterministic filename filter for targeted [`SimVfs`] fault injection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NameMatch {
    Prefix(String),
    Suffix(String),
    Contains(String),
}

impl NameMatch {
    pub(super) fn matches(&self, name: &str) -> bool {
        match self {
            Self::Prefix(p) => name.starts_with(p.as_str()),
            Self::Suffix(s) => name.ends_with(s.as_str()),
            Self::Contains(c) => name.contains(c.as_str()),
        }
    }
}

impl SimVfs {
    /// Makes `append` fail with probability `p` (after writing a random prefix).
    pub fn fail_writes(&self, p: f64) {
        self.state().fail_writes = p;
    }

    /// Makes `sync` and `sync_dir` fail with probability `p`.
    pub fn fail_syncs(&self, p: f64) {
        self.state().fail_syncs = p;
    }

    /// Makes every `sync` of a file whose current name starts with `prefix` fail (test helper).
    pub fn fail_syncs_matching(&self, prefix: &str) {
        self.state().fail_sync_match = Some(NameMatch::Prefix(prefix.to_owned()));
    }

    /// Makes every `sync` of a file whose current name ends with `suffix` fail.
    pub fn fail_syncs_matching_suffix(&self, suffix: &str) {
        self.state().fail_sync_match = Some(NameMatch::Suffix(suffix.to_owned()));
    }

    /// Makes every `sync` of a file whose current name contains `needle` fail.
    pub fn fail_syncs_containing(&self, needle: &str) {
        self.state().fail_sync_match = Some(NameMatch::Contains(needle.to_owned()));
    }

    /// Makes `sync`, `sync_data`, and `sync_dir` fail with probability `p` while still persisting
    /// the written bytes / pending directory operations to durable state ("sync failed, data
    /// survived"; `ADR-0011`).
    pub fn fail_syncs_survived(&self, p: f64) {
        self.state().extra.fail_syncs_survived = p;
    }

    /// Makes every `sync` / `sync_data` of a file whose current name starts with `prefix` fail
    /// while still persisting the written bytes to durable state ("sync failed, data survived").
    pub fn fail_syncs_survived_matching(&self, prefix: &str) {
        self.state().extra.fail_sync_survived_match = Some(NameMatch::Prefix(prefix.to_owned()));
    }

    /// Makes every `sync` / `sync_data` of a file whose current name ends with `suffix` fail
    /// while still persisting the written bytes to durable state.
    pub fn fail_syncs_survived_matching_suffix(&self, suffix: &str) {
        self.state().extra.fail_sync_survived_match = Some(NameMatch::Suffix(suffix.to_owned()));
    }

    /// Makes every `sync` / `sync_data` of a file whose current name contains `needle` fail
    /// while still persisting the written bytes to durable state.
    pub fn fail_syncs_survived_containing(&self, needle: &str) {
        self.state().extra.fail_sync_survived_match = Some(NameMatch::Contains(needle.to_owned()));
    }

    /// Simulates persistent `ENOSPC`: while `on`, every `create`, `create_preallocated`, and
    /// `append` fails with `Error::Io` writing zero bytes until space is restored (`ADR-0011`).
    pub fn set_enospc(&self, on: bool) {
        self.state().extra.enospc = on;
    }

    /// Sets an optional hard byte quota across all live file objects' current contents; writes
    /// or preallocations exceeding `limit` fail cleanly with `ENOSPC` writing zero bytes.
    pub fn set_max_bytes(&self, limit: Option<usize>) {
        self.state().extra.max_bytes = limit;
    }

    /// Makes `create` fail with probability `p`.
    pub fn fail_creates(&self, p: f64) {
        self.state().extra.fail_creates = p;
    }

    /// Makes every `create` whose name starts with `prefix` fail.
    pub fn fail_creates_matching(&self, prefix: &str) {
        self.state().extra.fail_create_match = Some(NameMatch::Prefix(prefix.to_owned()));
    }

    /// Makes every `create` whose name ends with `suffix` fail (e.g. `".seg"`).
    pub fn fail_creates_matching_suffix(&self, suffix: &str) {
        self.state().extra.fail_create_match = Some(NameMatch::Suffix(suffix.to_owned()));
    }

    /// Makes every `create` whose name contains `needle` fail.
    pub fn fail_creates_containing(&self, needle: &str) {
        self.state().extra.fail_create_match = Some(NameMatch::Contains(needle.to_owned()));
    }

    /// Makes `rename` fail with probability `p`.
    pub fn fail_renames(&self, p: f64) {
        self.state().extra.fail_renames = p;
    }

    /// Makes every `rename` where `from` or `to` starts with `prefix` fail.
    pub fn fail_renames_matching(&self, prefix: &str) {
        self.state().extra.fail_rename_match = Some(NameMatch::Prefix(prefix.to_owned()));
    }

    /// Makes every `rename` where `from` or `to` ends with `suffix` fail.
    pub fn fail_renames_matching_suffix(&self, suffix: &str) {
        self.state().extra.fail_rename_match = Some(NameMatch::Suffix(suffix.to_owned()));
    }

    /// Makes every `rename` where `from` or `to` contains `needle` fail.
    pub fn fail_renames_containing(&self, needle: &str) {
        self.state().extra.fail_rename_match = Some(NameMatch::Contains(needle.to_owned()));
    }

    /// Makes `read_all`, `read_at`, and `read_into` fail with probability `p`.
    pub fn fail_reads(&self, p: f64) {
        self.state().extra.fail_reads = p;
    }

    /// Makes every read of a file whose current name starts with `prefix` fail.
    pub fn fail_reads_matching(&self, prefix: &str) {
        self.state().extra.fail_read_match = Some(NameMatch::Prefix(prefix.to_owned()));
    }

    /// Makes every read of a file whose current name ends with `suffix` fail.
    pub fn fail_reads_matching_suffix(&self, suffix: &str) {
        self.state().extra.fail_read_match = Some(NameMatch::Suffix(suffix.to_owned()));
    }

    /// Makes every read of a file whose current name contains `needle` fail.
    pub fn fail_reads_containing(&self, needle: &str) {
        self.state().extra.fail_read_match = Some(NameMatch::Contains(needle.to_owned()));
    }

    /// Makes `open` and `open_read` fail with probability `p`.
    pub fn fail_opens(&self, p: f64) {
        self.state().extra.fail_opens = p;
    }

    /// Makes every `open` / `open_read` of a file whose name starts with `prefix` fail.
    pub fn fail_opens_matching(&self, prefix: &str) {
        self.state().extra.fail_open_match = Some(NameMatch::Prefix(prefix.to_owned()));
    }

    /// Makes every `open` / `open_read` of a file whose name ends with `suffix` fail.
    pub fn fail_opens_matching_suffix(&self, suffix: &str) {
        self.state().extra.fail_open_match = Some(NameMatch::Suffix(suffix.to_owned()));
    }

    /// Makes every `open` / `open_read` of a file whose name contains `needle` fail.
    pub fn fail_opens_containing(&self, needle: &str) {
        self.state().extra.fail_open_match = Some(NameMatch::Contains(needle.to_owned()));
    }

    /// Flips bit `bit & 7` at `byte_offset` in the synced (`durable` and matching `current`)
    /// content of `name` without changing its length (deterministic resting bit rot; `ADR-0011`).
    /// Returns `false` if `name` does not exist or `byte_offset >= durable.len()`.
    pub fn corrupt_synced_bit(&self, name: &str, byte_offset: usize, bit: u8) -> bool {
        let mut inner = self.state();
        let Some(&id) = inner.current.get(name).or_else(|| inner.durable.get(name)) else {
            return false;
        };
        let Some(file) = inner.files.get_mut(&id) else {
            return false;
        };
        if byte_offset >= file.durable.len() {
            return false;
        }
        let mask = 1u8 << (bit & 7);
        let mut dbyte = file.durable.read(byte_offset, byte_offset + 1);
        dbyte[0] ^= mask;
        file.durable.write_at(byte_offset, &dbyte);
        if byte_offset < file.current.len() {
            let mut cbyte = file.current.read(byte_offset, byte_offset + 1);
            cbyte[0] ^= mask;
            file.current.write_at(byte_offset, &cbyte);
        }
        true
    }

    /// Deterministically picks a byte in `range` (clamped to `durable.len()`) and a bit `0..8`
    /// from the file system's seeded RNG and flips it in `name`'s synced content.
    pub fn corrupt_random_synced_bit(
        &self,
        name: &str,
        range: Range<usize>,
    ) -> Option<(usize, u8)> {
        let (offset, bit) = {
            let mut inner = self.state();
            let &id = inner
                .current
                .get(name)
                .or_else(|| inner.durable.get(name))?;
            let len = inner.files.get(&id)?.durable.len();
            let end = range.end.min(len);
            if range.start >= end {
                return None;
            }
            let offset = range.start + inner.rng.random_usize_below(end - range.start);
            let bit = u8::try_from(inner.rng.random_usize_below(8)).unwrap_or(0);
            (offset, bit)
        };
        self.corrupt_synced_bit(name, offset, bit)
            .then_some((offset, bit))
    }

    /// Caps the total number of simultaneously open handles across all files; once reached,
    /// `create`, `open`, `open_read`, and `sync_handle` return `Error::Io` (`EMFILE`).
    pub fn set_max_open_handles(&self, limit: Option<usize>) {
        self.state().extra.max_open_handles = limit;
    }

    /// Total number of simultaneously open file/read/sync handles across the entire `SimVfs`.
    pub fn open_handles_total(&self) -> usize {
        self.state().handles.values().sum()
    }

    /// Injects a fixed per-operation I/O delay recorded in [`Self::injected_delay`] and reported
    /// to [`Self::set_io_delay_hook`] (if installed) outside the `SimVfs` mutex (`ADR-0011`).
    pub fn set_io_delay(&self, delay: Duration) {
        self.state().extra.io_delay = delay;
    }

    /// Injects an extra I/O stall delay on operations targeting files whose name starts with
    /// `prefix` (empty `prefix` matches all files).
    pub fn set_io_stall_matching(&self, prefix: &str, delay: Duration) {
        let mut inner = self.state();
        inner.extra.io_stall_prefix = if delay.is_zero() {
            None
        } else {
            Some(prefix.to_owned())
        };
        inner.extra.io_stall_delay = delay;
    }

    /// Installs (or clears) the callback invoked outside the `SimVfs` mutex when an injected I/O
    /// delay or stall fires (e.g. advancing a `SimClock` deterministically without sleeping).
    pub fn set_io_delay_hook(&self, hook: Option<IoDelayHook>) {
        self.state().extra.io_delay_hook = hook.map(DebugDelayHook);
    }

    /// Cumulative simulated I/O latency injected since the last [`Self::clear_faults`].
    pub fn injected_delay(&self) -> Duration {
        self.state().extra.total_injected_delay
    }

    /// Turns off all fault injection.
    pub fn clear_faults(&self) {
        let mut inner = self.state();
        inner.fail_writes = 0.0;
        inner.fail_syncs = 0.0;
        inner.fail_sync_match = None;
        inner.extra = ExtraFaults::default();
    }

    /// Number of `Vfs`/`VfsFile` calls so far.
    pub fn ops(&self) -> u64 {
        self.state().ops
    }

    /// Lets `n` more calls succeed (counted from now); every later call fails as halted.
    pub fn halt_after(&self, n: u64) {
        let mut inner = self.state();
        inner.extra.halt_trigger = None;
        inner.halt_after = Some(inner.ops + n);
    }

    /// Arms a deterministic halt on the next operation matching `op` whose target file starts
    /// with `file_prefix` (empty `op` matches any op; empty `file_prefix` matches any file).
    /// When triggered, that call and every subsequent call fail as `"halted"` without depending
    /// on intervening VFS operation counts (`ADR-0011`).
    pub fn halt_on_next(&self, op: &'static str, file_prefix: &str) {
        let mut inner = self.state();
        inner.halt_after = None;
        inner.extra.halt_trigger = Some((op, file_prefix.to_owned()));
    }

    /// Configures deterministic `IoBatch` fault simulation (reordered completion delivery,
    /// short-read chunking + resubmission, and transient `EAGAIN`/`EINTR` retries; `ADR-0123`).
    pub fn set_batch_faults(&self, faults: SimBatchFaults) {
        self.state().extra.batch_faults = faults;
    }

    /// Deterministic [`crate::VfsReadFile::read_batch_unordered`] simulation driven by this
    /// `SimVfs`'s seeded RNG (`ADR-0123`).
    pub(super) fn sim_read_batch_unordered(
        &self,
        ops: &mut [crate::vfs::IoReadSlot<'_>],
        on_complete: &mut crate::vfs::IoBatchComplete<'_>,
    ) -> rizzdb_core::Result<crate::vfs::IoBatchSummary> {
        let mut summary = crate::vfs::IoBatchSummary::default();
        if ops.is_empty() {
            return Ok(summary);
        }

        // Snapshot deterministic delivery order and per-op fault decisions under the SimVfs lock
        // once, then execute reads and callbacks outside the lock.
        let (mut queue, mut remaining_retries, short_reads) = {
            let mut inner = self.state();
            let cfg = inner.extra.batch_faults;
            let mut order: Vec<usize> = (0..ops.len()).collect();
            if cfg.reorder && order.len() > 1 {
                for i in (1..order.len()).rev() {
                    let j = inner.rng.random_usize_below(i + 1);
                    order.swap(i, j);
                }
            }
            let mut retries_vec = Vec::with_capacity(ops.len());
            let mut short_vec = Vec::with_capacity(ops.len());
            for op in ops.iter() {
                let mut retries = 0usize;
                if !op.buf.is_empty() && cfg.retry_prob > 0.0 {
                    while retries < 3 && inner.rng.random_bool(cfg.retry_prob) {
                        retries += 1;
                    }
                }
                let short_read = !op.buf.is_empty()
                    && cfg.short_read_prob > 0.0
                    && inner.rng.random_bool(cfg.short_read_prob);
                let split_seed = if short_read {
                    inner.rng.random_usize_below(64) + 1
                } else {
                    0
                };
                retries_vec.push(retries);
                short_vec.push((short_read, split_seed));
            }
            (
                std::collections::VecDeque::from(order),
                retries_vec,
                short_vec,
            )
        };

        while let Some(op_idx) = queue.pop_front() {
            if remaining_retries[op_idx] > 0 {
                remaining_retries[op_idx] -= 1;
                summary.transient_retries += 1;
                // Simulate genuine EAGAIN/EINTR deferral by pushing to the back of the queue.
                queue.push_back(op_idx);
                continue;
            }

            let (short_read, split_seed) = short_reads[op_idx];
            let op = &mut ops[op_idx];
            let outcome = if short_read && op.buf.len() > 1 {
                let first_len = (op.buf.len() / 2)
                    .min(split_seed.max(1))
                    .max(1)
                    .min(op.buf.len() - 1);
                let mut filled = 0usize;
                let mut err = None;
                let mut target_chunk = first_len;
                while filled < op.buf.len() {
                    let end = (filled + target_chunk).min(op.buf.len());
                    let off = op.offset.saturating_add(filled as u64);
                    match op.file.read_into(off, &mut op.buf[filled..end]) {
                        Ok(0) => break,
                        Ok(n) => {
                            filled += n;
                            if filled < op.buf.len() {
                                summary.short_read_resubmits += 1;
                                // Second chunk completes the remainder (or hits EOF).
                                target_chunk = op.buf.len() - filled;
                            }
                        }
                        Err(e) => {
                            err = Some(e);
                            break;
                        }
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => Ok(filled),
                }
            } else {
                // Always invoke `read_into` (including on empty buffers) so SimVfs accounting and
                // CheckedReadFile checks run uniformly.
                op.file.read_into(op.offset, op.buf)
            };

            summary.completed += 1;
            let flow = match outcome {
                Ok(n) => on_complete(op_idx, Ok(&op.buf[..n])),
                Err(e) => on_complete(op_idx, Err(e)),
            };
            if flow.is_break() {
                summary.cancelled = queue.len();
                break;
            }
        }

        Ok(summary)
    }
}

/// Deterministic `IoBatch` fault-injection configuration for [`SimVfs`] (`ADR-0123`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SimBatchFaults {
    /// When `true`, deterministically shuffles completion delivery order via `SimVfs`'s RNG.
    pub reorder: bool,
    /// Probability (`0.0..=1.0`) of splitting an op into multiple short reads before completion.
    pub short_read_prob: f64,
    /// Probability (`0.0..=1.0`) of simulating transient `EAGAIN`/`EINTR` retries before read.
    pub retry_prob: f64,
}
